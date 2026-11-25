//! RSS feed pipeline — the one seam for the home feed (ADR-0010): async network
//! fetch (`fetch`), sync cache apply (`apply_fetch`), the filtered read model
//! (`read_page`), and the dismissal/rule mutations. Callers sequence
//! fetch → apply → read; the split exists so no DB lock is held across the await.
//! The per-URL fetch throttle lives here too, so every long-lived surface shares it.
//! The feed ops come first: the window, dismissals, filter rules.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use clap::Args;
use junc_opt::{Delete, Insert, Select};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::models::{parse_feed_time, OkReceipt};
use crate::op::{register_op, Host, Op};
use crate::service::paper_ops::PaperSaved;
use crate::sources::reply::{Each, Lenient};
use crate::sources::{feed as src_feed, pdf_link, stored_id};
use crate::storage::queries::rss;
use crate::storage::query::DbStatement;

pub use crate::storage::queries::rss::{prune_dismissed, FilterAction, FilterField, FilterRule};

/// Fetch a feed URL (at most once per 5 minutes per URL), merge it into the cached window, return the filtered page.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/feed", verb = get, run = get, remote = Provider, alias(mcp = get_feed))]
pub struct FeedGet {
    /// Feed URL, http(s) only, e.g. https://rss.arxiv.org/rss/cs.LG.
    pub url: String,
}

/// Also the headless bin's poll pass. A failed fetch serves the cached window when there is one.
pub async fn get(host: Host, p: FeedGet) -> Result<FeedResponse> {
    let url = p.url.trim();
    if url.is_empty() {
        return Err(CoreError::Validation("url is required".into()));
    }
    let (due, mut title) = throttle_state(url);
    let settings = config::UserSettings::load().unwrap_or_default();
    let days = settings.rss_cache_retention_days();
    let mut fetch_err = None;
    if due {
        if let Err(e) = host.db.with(|c| prune_dismissed(c, days)) {
            eprintln!("[linxiv] feed: prune_dismissed failed: {e}");
        }
        // data_dir carries the shared rate-limit stamps. No throttle entry on
        // failure, so the next call retries instead of waiting out the TTL.
        match fetch(url, &config::data_dir()).await {
            Ok(f) => {
                host.db.with(|c| apply_fetch(c, url, &f.entries, days))?;
                record_fetched(url, &f.title);
                title = f.title;
            }
            Err(e) => {
                eprintln!("[linxiv] feed: fetch failed for {url}: {e}");
                fetch_err = Some(e);
            }
        }
    }
    let page = host.db.with(|c| read_page(c, url, days))?;
    page.into_response(title, fetch_err)
}

/// Hide a feed entry (this version), or block the whole paper with `permanent`.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/feed/dismiss", verb = dismiss, remote = Write, alias(mcp = dismiss_feed_entry),
     run = {
         dismiss(conn, &p.source_id, p.version, p.permanent)?;
         Ok(OkReceipt { ok: true })
     })]
pub struct FeedDismiss {
    /// The entry's `source_id`, e.g. arxiv:2204.12985; a bare id resolves.
    // `arxiv_id` is an alias for one release.
    #[serde(alias = "arxiv_id")]
    pub source_id: String,
    /// The entry's version.
    #[arg(long)]
    pub version: i64,
    /// Block every version of the paper, not just this one.
    #[arg(long)]
    #[serde(default)]
    #[ts(optional, as = "Option<bool>")]
    pub permanent: bool,
}

/// Undo a dismiss; takes the fields the dismiss sent.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/feed/undismiss", verb = undismiss, remote = Write,
     run = {
         let FeedDismiss { source_id, version, permanent } = &p.entry;
         let source_id = &*stored_id(source_id);
         match permanent {
             true => rss::RestoredRoot { source_id }.execute(conn)?,
             false => rss::RestoredVersion { source_id, version: *version }.execute(conn)?,
         };
         Ok(OkReceipt { ok: true })
     })]
pub struct FeedUndismiss {
    #[command(flatten)]
    #[serde(flatten)]
    pub entry: FeedDismiss,
}

/// List the feed auto-filter rules.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/feed/rules", noun = feed_rule, remote = Read, reply = FeedRulesResponse { rules },
     alias(feed, rules, list), alias(mcp = list_feed_rules))]
#[table("RSS_FILTER_RULE")]
#[row(FilterRule)]
#[order_by("RULE_ID")]
pub struct FeedRuleList {}

/// Add a feed auto-filter rule: keywords matched against a field, DENY (default) or ALLOW.
#[derive(Op, Insert, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/feed/rules", noun = feed_rule, remote = Write, check = p.keywords_given(),
     alias(feed, rules, add), alias(mcp = create_feed_rule))]
#[table("RSS_FILTER_RULE")]
#[row(CreatedFeedRule)]
pub struct FeedRuleCreate {
    /// Entry field the keywords match against.
    #[arg(long, value_enum)]
    pub field: FilterField,
    /// Comma-separated keywords.
    #[arg(long)]
    pub keywords: String,
    /// What to do with a matching entry.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    #[ts(optional, as = "Option<FilterAction>")]
    pub action: FilterAction,
}

impl FeedRuleCreate {
    fn keywords_given(&self) -> Result<()> {
        match self.keywords.trim() {
            "" => Err(CoreError::Validation("keywords is required".into())),
            _ => Ok(()),
        }
    }
}

/// Delete a feed auto-filter rule by id.
#[derive(Op, Delete, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/feed/rules/{rule_id}", noun = feed_rule, remote = Write,
     reply = OkReceipt { ok: true }, missing = CoreError::NotFound("no such rule".into()),
     alias(feed, rules, delete), alias(mcp = delete_feed_rule))]
#[table("RSS_FILTER_RULE")]
pub struct FeedRuleDelete {
    /// Numeric rule id.
    pub rule_id: i64,
}

/// Minimum gap between upstream fetches of the same URL.
const CACHE_TTL: Duration = Duration::from_secs(300);

// Throttle state: last-fetch time + channel title per URL (title isn't stored
// in the DB window, so a throttled request still needs it from here).
static LAST_FETCH: LazyLock<Mutex<HashMap<String, (Instant, String)>>> =
    LazyLock::new(Default::default);

/// Throttle probe: `(fetch is due, last fetched title)` for `url`. Never-fetched
/// URLs are due with an empty title.
pub fn throttle_state(url: &str) -> (bool, String) {
    let last = LAST_FETCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(url)
        .cloned();
    match last {
        Some((at, title)) => (at.elapsed() >= CACHE_TTL, title),
        None => (true, String::new()),
    }
}

/// Record a successful fetch of `url`; callers skip this on failure so the
/// next request retries instead of waiting out the TTL.
pub fn record_fetched(url: &str, title: &str) {
    LAST_FETCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(url.to_string(), (Instant::now(), title.to_string()));
}

/// A fetched feed reduced to what the cache window persists.
pub struct FetchedFeed {
    pub title: String,
    pub entries: Vec<rss::CacheEntry>,
}

/// The filtered feed page: up to 200 survivors of block/dismissal/rule filtering
/// (recorded as seen), plus which are already in the library. `window_was_empty`
/// reports the pre-filter DB window: "nothing cached" vs "everything filtered out".
pub struct FeedPage {
    pub entries: Vec<Value>,
    pub saved_source_ids: Vec<String>,
    pub window_was_empty: bool,
}

impl FeedPage {
    /// The wire envelope. A failed fetch only surfaces when there is no cached
    /// window to serve instead.
    pub fn into_response<E>(
        self,
        title: String,
        fetch_err: Option<E>,
    ) -> std::result::Result<FeedResponse, E> {
        match fetch_err {
            Some(e) if self.window_was_empty => Err(e),
            _ => Ok(FeedResponse {
                title,
                entries: self.entries,
                saved_arxiv_ids: self
                    .saved_source_ids
                    .iter()
                    .filter_map(|id| src_feed::arxiv_alias(id))
                    .collect(),
                saved_source_ids: self.saved_source_ids,
            }),
        }
    }
}

/// `GET /api/feed` envelope; `entries` are untyped cached blobs, typed by hand in api.ts.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct FeedResponse {
    pub title: String,
    pub entries: Vec<Value>,
    /// Stored ids of the entries already in the library.
    pub saved_source_ids: Vec<String>,
    /// Alias for one release: the arXiv ones, bare.
    pub saved_arxiv_ids: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, ts_rs::TS, junc_opt::FromRow)]
#[table("RSS_FILTER_RULE")]
pub struct CreatedFeedRule {
    pub rule_id: i64,
}

/// Build the DB row for a freshly-fetched entry. Dedup key is the
/// stored `id+version` when present (so v2 doesn't overwrite v1), else link, else
/// title. `None` if the entry has none of those to key by.
fn to_cache_entry(url: &str, entry: &src_feed::FeedEntry) -> Option<rss::CacheEntry> {
    let entry_json = serde_json::to_string(entry).ok()?;
    let source_id = entry.source_id.clone();
    let dedup_key = match (&source_id, entry.version) {
        (Some(sid), Some(v)) => format!("{sid}v{v}"),
        _ if !entry.link.is_empty() => entry.link.clone(),
        _ if !entry.title.is_empty() => entry.title.clone(),
        _ => return None,
    };
    Some(rss::CacheEntry {
        feed_url: url.into(),
        dedup_key,
        source_id,
        entry_json,
        published_at: parse_feed_time(&entry.published),
    })
}

/// Alias for one release: an entry cached before `source_id` has the old key alone.
#[derive(Serialize)]
struct OldKey {
    source_id: Option<String>,
}

/// Appends each `OldKey` field the entry lacks; a present key, even null, stays.
fn read_old_key(entry: &mut Value) {
    let source_id = Cached::of(entry).arxiv_id.0.map(|id| format!("arxiv:{id}"));
    if let (Some(entry), Ok(Value::Object(old))) = (
        entry.as_object_mut(),
        serde_json::to_value(OldKey { source_id }),
    ) {
        old.into_iter().for_each(|(k, v)| {
            entry.entry(k).or_insert(v);
        });
    }
}

/// What the page reads of a cached entry, which it serves as it is.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Cached {
    title: Lenient<String>,
    summary: Lenient<String>,
    authors: Each<String>,
    /// Stored id + version, when its link was a source's.
    source_id: Lenient<String>,
    version: Lenient<i64>,
    /// The old key, on an entry cached before `source_id`.
    arxiv_id: Lenient<String>,
}

impl Cached {
    fn of(entry: &Value) -> Self {
        Self::deserialize(entry).unwrap_or_default()
    }

    fn version(&self) -> Option<(&str, i64)> {
        Some((self.source_id.as_deref()?, (*self.version)?))
    }
}

/// Async phase: fetch the feed over the network and reduce it to cache rows.
/// No DB access — callers apply the result with `apply_fetch` under the lock.
pub async fn fetch(url: &str, data_dir: &Path) -> Result<FetchedFeed> {
    eprintln!("[linxiv] feed: fetching {url}");
    let feed = src_feed::fetch_feed(url, data_dir).await?;
    eprintln!(
        "[linxiv] feed: fetched {url} ({} entries)",
        feed.entries.len()
    );
    let entries = feed
        .entries
        .iter()
        .filter_map(|e| to_cache_entry(url, e))
        .collect();
    Ok(FetchedFeed {
        title: feed.title,
        entries,
    })
}

/// Sync phase: additively merge fetched rows into the per-URL window, then
/// prune rows that aged out of retention.
pub fn apply_fetch(
    conn: &mut Connection,
    url: &str,
    fresh: &[rss::CacheEntry],
    retention_days: i64,
) -> Result<()> {
    rss::merge_cache_entries(conn, fresh)?;
    rss::StaleEntries {
        feed_url: url,
        days: retention_days,
    }
    .execute(conn)?;
    Ok(())
}

/// The read model: the cached window with blocks, dismissals, and filter
/// rules applied, survivors recorded as seen, saved-to-library ids annotated.
pub fn read_page(conn: &mut Connection, url: &str, retention_days: i64) -> Result<FeedPage> {
    let mut entries = rss::load_cache_entries(conn, url, retention_days)?;
    entries.iter_mut().for_each(read_old_key);
    let window_was_empty = entries.is_empty();
    let saved_source_ids = annotate_and_filter(conn, &mut entries);
    entries.iter_mut().for_each(add_pdf_url);
    Ok(FeedPage {
        entries,
        saved_source_ids,
        window_was_empty,
    })
}

/// Computed on read: not part of what the cache holds.
fn add_pdf_url(entry: &mut Value) {
    let link = Cached::of(entry)
        .version()
        .and_then(|(id, v)| pdf_link(id, v));
    if let Some(entry) = entry.as_object_mut() {
        entry.insert("pdf_url".into(), link.into());
    }
}

/// Drops dismissed/rule-hidden entries, records survivors as seen, and
/// returns which of them are already saved to the library. Failures are
/// logged and degrade to an unfiltered page rather than failing the request.
fn annotate_and_filter(conn: &mut Connection, entries: &mut Vec<Value>) -> Vec<String> {
    // One transaction for the whole read+write batch.
    let tx = match conn.transaction() {
        Ok(tx) => tx,
        Err(e) => {
            eprintln!("[linxiv] feed annotate_and_filter: failed to start transaction: {e}");
            return Vec::new();
        }
    };
    let blocked = rss::BlockedRoots.scalars(&tx).unwrap_or_default();
    let blocked: HashSet<String> = blocked.into_iter().collect();
    let dismissed_versions = rss::DismissedVersions.rows(&tx).unwrap_or_default();
    let dismissed_versions: HashSet<_> = dismissed_versions.into_iter().collect();
    let rules = rss::compile_rules(FeedRuleList {}.rows(&tx).unwrap_or_default());

    entries.retain(|entry| {
        let e = Cached::of(entry);
        let title = e.title.as_deref().unwrap_or_default();
        let summary = e.summary.as_deref().unwrap_or_default();
        let authors: Vec<&str> = e.authors.each().map(String::as_str).collect();
        if e.source_id
            .as_ref()
            .is_some_and(|sid| blocked.contains(sid))
        {
            return false;
        }
        if let Some((sid, v)) = e.version() {
            if dismissed_versions.contains(&(sid.to_string(), v)) {
                return false;
            }
        }
        !rss::is_hidden(&rules, title, summary, &authors.join(", "))
    });
    // Truncate after filtering, not before, so hidden entries don't eat
    // into the 200 the client gets to see.
    entries.truncate(200);

    // Record each survivor as seen, separately from the (pure) filter above.
    let survivors: Vec<Cached> = entries.iter().map(Cached::of).collect();
    for e in &survivors {
        let title = e.title.as_deref().unwrap_or_default();
        if let Some((sid, v)) = e.version() {
            if let Err(e) = rss::upsert_seen(&tx, sid, v, title) {
                eprintln!("[linxiv] feed upsert_seen failed: source_id={sid}, error={e}");
            }
        }
    }

    let source_ids: Vec<String> = survivors
        .into_iter()
        .filter_map(|e| e.source_id.0)
        .collect();
    let asked = PaperSaved { source_ids };
    let stored: std::collections::HashSet<String> = match asked.scalars(&tx) {
        Ok(ids) => ids.into_iter().collect(),
        Err(e) => {
            eprintln!("[linxiv] feed saved-check failed: {e}");
            Default::default()
        }
    };
    let saved = asked
        .source_ids
        .into_iter()
        .filter(|id| stored.contains(id))
        .collect();

    if let Err(e) = tx.commit() {
        eprintln!("[linxiv] feed annotate_and_filter: commit failed: {e}");
    }
    saved
}

/// Hide an entry. `permanent` blocks the whole paper; otherwise dismisses
/// just this `version`.
pub fn dismiss(conn: &Connection, id: &str, version: i64, permanent: bool) -> Result<()> {
    if id.trim().is_empty() {
        return Err(CoreError::Validation("source_id is required".into()));
    }
    rss::dismiss(conn, &stored_id(id), version, permanent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::{Job, Op};
    use crate::storage::{init_db, open_in_memory};

    fn conn() -> Connection {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        conn
    }

    /// Wire-shape pin: a rules-list row exactly as `GET /api/feed/rules`
    /// serializes it.
    #[test]
    fn filter_rule_wire_shape() {
        assert_eq!(
            serde_json::to_string(&FilterRule {
                rule_id: 1,
                field: FilterField::Title,
                keywords: "llm".into(),
                action: FilterAction::Deny,
                enabled: true,
            })
            .unwrap(),
            r#"{"rule_id":1,"field":"TITLE","keywords":"llm","action":"DENY","enabled":true}"#
        );
    }

    /// Dismissed versions drop out of the page; `window_was_empty` reflects
    /// the pre-filter window.
    #[test]
    fn read_page_filters_dismissed_and_reports_raw_window() {
        let mut c = conn();
        let url = "https://example.com/feed";
        apply_fetch(
            &mut c,
            url,
            &[
                rss::CacheEntry {
                    feed_url: url.into(),
                    dedup_key: "arxiv:1111.00001v1".into(),
                    source_id: Some("arxiv:1111.00001".into()),
                    entry_json: r#"{"title":"Keep","arxiv_id":"1111.00001","version":1}"#.into(),
                    published_at: None,
                },
                rss::CacheEntry {
                    feed_url: url.into(),
                    dedup_key: "arxiv:2222.00002v1".into(),
                    source_id: Some("arxiv:2222.00002".into()),
                    entry_json: r#"{"title":"Drop","arxiv_id":"2222.00002","version":1}"#.into(),
                    published_at: None,
                },
            ],
            30,
        )
        .unwrap();
        dismiss(&c, "2222.00002", 1, false).unwrap();

        let page = read_page(&mut c, url, 30).unwrap();
        assert!(!page.window_was_empty);
        let titles: Vec<&str> = page
            .entries
            .iter()
            .filter_map(|e| e.get("title").and_then(|t| t.as_str()))
            .collect();
        assert_eq!(titles, ["Keep"]);
        assert_eq!(
            page.entries[0]["pdf_url"],
            "https://arxiv.org/pdf/1111.00001v1"
        );

        let empty = read_page(&mut c, "https://example.com/other", 30).unwrap();
        assert!(empty.window_was_empty);
        assert!(empty.entries.is_empty());
    }

    /// Saved-check pin: only entries whose paper is stored *and active* are
    /// annotated — trashed and never-saved papers are not, and duplicate
    /// ids in the window are annotated per entry.
    #[test]
    fn read_page_annotates_saved_active_papers_only() {
        use crate::models::PaperMetadata;
        use crate::service::paper as svc_paper;

        let mut c = conn();
        let url = "https://example.com/feed";
        for sid in ["arxiv:1111.00001", "arxiv:2222.00002"] {
            let meta = PaperMetadata {
                source: Some("arxiv".into()),
                ..PaperMetadata::new(
                    sid,
                    "T",
                    vec!["Alice".into()],
                    chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
                    "s",
                )
            };
            svc_paper::save_paper_metadata(&mut c, &meta, None).unwrap();
        }
        svc_paper::delete(
            &mut c,
            &svc_paper::PaperRef::source("arxiv:2222.00002".into()),
        )
        .unwrap();

        let entry = |id: &str, key: &str| rss::CacheEntry {
            feed_url: url.into(),
            dedup_key: key.into(),
            source_id: Some(format!("arxiv:{id}")),
            entry_json: format!(r#"{{"title":"T","arxiv_id":"{id}","version":1}}"#),
            published_at: None,
        };
        apply_fetch(
            &mut c,
            url,
            &[
                entry("1111.00001", "a"),
                entry("2222.00002", "b"), // trashed -> not saved
                entry("3333.00003", "c"), // never stored
                entry("1111.00001", "d"), // duplicate id, distinct dedup key
            ],
            30,
        )
        .unwrap();

        let page = read_page(&mut c, url, 30).unwrap();
        assert_eq!(page.entries.len(), 4);
        assert_eq!(
            page.saved_source_ids,
            ["arxiv:1111.00001", "arxiv:1111.00001"]
        );
        let out = page.into_response(String::new(), None::<()>).unwrap();
        assert_eq!(out.saved_arxiv_ids, ["1111.00001", "1111.00001"]);
    }

    /// A never-seen URL is due; recording a fetch makes it not due and keeps the title.
    #[test]
    fn throttle_records_title_and_blocks_within_ttl() {
        let url = "https://example.com/throttle-test";
        assert_eq!(throttle_state(url), (true, String::new()));
        record_fetched(url, "Chan");
        assert_eq!(throttle_state(url), (false, "Chan".into()));
    }

    /// The fetch error surfaces only when the DB window was empty.
    #[test]
    fn into_response_surfaces_fetch_error_only_on_empty_window() {
        let page = |empty: bool| FeedPage {
            entries: vec![],
            saved_source_ids: vec![],
            window_was_empty: empty,
        };
        assert!(page(true).into_response("t".into(), Some("boom")).is_err());
        let ok = page(false).into_response("t".into(), Some("boom")).unwrap();
        assert_eq!(ok.title, "t");
        assert!(page(true).into_response("t".into(), None::<()>).is_ok());
    }

    #[test]
    fn create_rule_requires_keywords() {
        let mut c = conn();
        let rule = |keywords: &str| FeedRuleCreate {
            field: FilterField::Title,
            keywords: keywords.into(),
            action: FilterAction::Deny,
        };
        let mut create = |keywords| match FeedRuleCreate::run(rule(keywords)) {
            Job::Db(run) => run(&mut c),
            _ => unreachable!(),
        };
        assert!(matches!(create("  "), Err(CoreError::Validation(_))));
        let id = create("llm").unwrap()["rule_id"].as_i64().unwrap();
        let mut delete = || match FeedRuleDelete::run(FeedRuleDelete { rule_id: id }) {
            Job::Db(run) => run(&mut c),
            _ => unreachable!(),
        };
        delete().unwrap();
        assert!(matches!(delete(), Err(CoreError::NotFound(_))));
    }

    /// Invalid field/action strings die at deserialization now, not in the
    /// service -- pin that "BODY"/"MAYBE" are rejected on the wire.
    #[test]
    fn invalid_field_action_fail_deserialization() {
        assert!(serde_json::from_str::<FilterField>(r#""BODY""#).is_err());
        assert!(serde_json::from_str::<FilterAction>(r#""MAYBE""#).is_err());
        assert_eq!(
            serde_json::from_str::<FilterField>(r#""TITLE""#).unwrap(),
            FilterField::Title
        );
        assert_eq!(
            serde_json::from_str::<FilterAction>(r#""ALLOW""#).unwrap(),
            FilterAction::Allow
        );
    }

    /// An old entry gets `source_id` appended; a present one, even null, stays.
    #[test]
    fn read_old_key_keeps_bytes() {
        let cases = [
            (
                r#"{"title":"T","arxiv_id":"2401.00001","version":1}"#,
                r#"{"title":"T","arxiv_id":"2401.00001","version":1,"source_id":"arxiv:2401.00001"}"#,
            ),
            (r#"{"title":"T"}"#, r#"{"title":"T","source_id":null}"#),
            (
                r#"{"title":"T","source_id":null,"arxiv_id":"2401.00001"}"#,
                r#"{"title":"T","source_id":null,"arxiv_id":"2401.00001"}"#,
            ),
            (
                r#"{"source_id":"doi:10.1/x","title":"T","arxiv_id":"2401.00001"}"#,
                r#"{"source_id":"doi:10.1/x","title":"T","arxiv_id":"2401.00001"}"#,
            ),
            (r#"["not","an","object"]"#, r#"["not","an","object"]"#),
        ];
        for (before, after) in cases {
            let mut entry: Value = serde_json::from_str(before).unwrap();
            read_old_key(&mut entry);
            assert_eq!(serde_json::to_string(&entry).unwrap(), after);
        }
    }
}
