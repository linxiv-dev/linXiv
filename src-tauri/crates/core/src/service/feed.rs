//! RSS feed pipeline — the one seam for the home feed (ADR-0010): async network
//! fetch (`fetch`), sync cache apply (`apply_fetch`), the filtered read model
//! (`read_page`), and the dismissal/rule mutations. Callers sequence
//! fetch → apply → read; the split exists so no DB lock is held across the await.
//! The per-URL fetch throttle lives here too, so every long-lived surface shares it.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::NaiveDateTime;
use rusqlite::Connection;
use serde_json::Value;

use crate::error::{CoreError, Result};
use crate::sources::{feed as src_feed, pdf_link, stored_id};
use crate::storage::queries::paper;
use crate::storage::queries::rss;

pub use crate::storage::queries::rss::{FilterAction, FilterField, FilterRule};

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

/// Retention window from user settings; unreadable settings fall back to the default.
pub fn retention_days() -> i64 {
    crate::config::UserSettings::load()
        .map(|s| s.rss_cache_retention_days())
        .unwrap_or(30)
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

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct FeedRulesResponse {
    pub rules: Vec<FilterRule>,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct CreatedFeedRule {
    pub rule_id: i64,
}

/// Parse a feed entry's `published` string (RSS is RFC 822, Atom is RFC 3339).
/// `None` if neither parses -- caller then falls back to `FETCHED_AT`.
fn parse_published(s: &str) -> Option<NaiveDateTime> {
    chrono::DateTime::parse_from_rfc2822(s)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(s))
        .map(|dt| dt.naive_utc())
        .ok()
}

/// Build the DB row for a freshly-fetched entry. Dedup key is the
/// stored `id+version` when present (so v2 doesn't overwrite v1), else link, else
/// title. `None` if the entry has none of those to key by.
fn to_cache_entry(entry: &src_feed::FeedEntry) -> Option<rss::CacheEntry> {
    let entry_json = serde_json::to_string(entry).ok()?;
    let source_id = entry.source_id.clone();
    let dedup_key = match (&source_id, entry.version) {
        (Some(sid), Some(v)) => format!("{sid}v{v}"),
        _ if !entry.link.is_empty() => entry.link.clone(),
        _ if !entry.title.is_empty() => entry.title.clone(),
        _ => return None,
    };
    Some(rss::CacheEntry {
        dedup_key,
        source_id,
        entry_json,
        published_at: parse_published(&entry.published),
    })
}

/// Alias for one release: an entry cached before `source_id` has the old key alone.
fn read_old_key(entry: &mut Value) {
    let Some(entry) = entry.as_object_mut() else {
        return;
    };
    if entry.contains_key("source_id") {
        return;
    }
    let source_id = match entry.get("arxiv_id") {
        Some(Value::String(id)) => Value::String(format!("arxiv:{id}")),
        _ => Value::Null,
    };
    entry.insert("source_id".into(), source_id);
}

fn source_id(entry: &Value) -> Option<&str> {
    entry.get("source_id").and_then(|id| id.as_str())
}

/// Stored id + version of a cached entry, when its link was a source's.
fn entry_identity(entry: &Value) -> (Option<String>, Option<i64>) {
    let version = entry.get("version").and_then(|v| v.as_i64());
    (source_id(entry).map(String::from), version)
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
    let entries = feed.entries.iter().filter_map(to_cache_entry).collect();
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
    rss::merge_cache_entries(conn, url, fresh)?;
    rss::prune_cache_entries(conn, url, retention_days)?;
    Ok(())
}

/// Drop dismissed-paper bookkeeping older than the retention window.
pub fn prune_dismissed(conn: &Connection, retention_days: i64) -> Result<()> {
    rss::prune_dismissed(conn, retention_days)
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
    let (source_id, version) = entry_identity(entry);
    let link = source_id.zip(version).and_then(|(id, v)| pdf_link(&id, v));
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
    let blocked = rss::blocked_source_ids(&tx).unwrap_or_default();
    let dismissed_versions = rss::dismissed_versions(&tx).unwrap_or_default();
    let rules = rss::compile_rules(rss::list_rules(&tx).unwrap_or_default());

    entries.retain(|entry| {
        let title = entry.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let summary = entry.get("summary").and_then(|v| v.as_str()).unwrap_or("");
        let authors = entry
            .get("authors")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let (source_id, version) = entry_identity(entry);

        if source_id.as_ref().is_some_and(|sid| blocked.contains(sid)) {
            return false;
        }
        if let (Some(sid), Some(v)) = (&source_id, version) {
            if dismissed_versions.contains(&(sid.clone(), v)) {
                return false;
            }
        }
        !rss::is_hidden(&rules, title, summary, &authors)
    });
    // Truncate after filtering, not before, so hidden entries don't eat
    // into the 200 the client gets to see.
    entries.truncate(200);

    // Record each survivor as seen, separately from the (pure) filter above.
    for entry in entries.iter() {
        let title = entry.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let (source_id, version) = entry_identity(entry);
        if let (Some(sid), Some(v)) = (&source_id, version) {
            if let Err(e) = rss::upsert_seen(&tx, sid, v, title) {
                eprintln!("[linxiv] feed upsert_seen failed: source_id={sid}, error={e}");
            }
        }
    }

    let source_ids: Vec<String> = entries
        .iter()
        .filter_map(source_id)
        .map(String::from)
        .collect();
    let stored: std::collections::HashSet<String> =
        match paper::existing_source_ids(&tx, &source_ids) {
            Ok(ids) => ids.into_iter().collect(),
            Err(e) => {
                eprintln!("[linxiv] feed saved-check failed: {e}");
                Default::default()
            }
        };
    let saved = source_ids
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

/// Undo a `dismiss` made with the same arguments.
pub fn undismiss(conn: &Connection, id: &str, version: i64, permanent: bool) -> Result<()> {
    rss::undismiss(conn, &stored_id(id), version, permanent)
}

pub fn list_rules(conn: &Connection) -> Result<Vec<FilterRule>> {
    rss::list_rules(conn)
}

/// Create an auto-filter rule. Field/action validity is the type's job
/// (deserialization rejects unknown variants); only keywords needs checking.
pub fn create_rule(
    conn: &Connection,
    field: FilterField,
    keywords: &str,
    action: FilterAction,
) -> Result<i64> {
    if keywords.trim().is_empty() {
        return Err(CoreError::Validation("keywords is required".into()));
    }
    rss::create_rule(conn, field, keywords, action)
}

/// Remove an auto-filter rule; `NotFound` when no such rule exists.
pub fn delete_rule(conn: &Connection, rule_id: i64) -> Result<()> {
    if !rss::delete_rule(conn, rule_id)? {
        return Err(CoreError::NotFound("no such rule".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
                    dedup_key: "arxiv:1111.00001v1".into(),
                    source_id: Some("arxiv:1111.00001".into()),
                    entry_json: r#"{"title":"Keep","arxiv_id":"1111.00001","version":1}"#.into(),
                    published_at: None,
                },
                rss::CacheEntry {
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
                source_id: sid.into(),
                version: 1,
                title: "T".into(),
                authors: vec!["Alice".into()],
                published: chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
                updated: None,
                summary: "s".into(),
                category: None,
                categories: None,
                doi: None,
                journal_ref: None,
                comment: None,
                url: None,
                tags: None,
                source: Some("arxiv".into()),
                author_orcids: None,
            };
            svc_paper::save_paper_metadata(&mut c, &meta, None).unwrap();
        }
        svc_paper::delete(
            &mut c,
            &svc_paper::PaperRef::source("arxiv:2222.00002".into()),
        )
        .unwrap();

        let entry = |id: &str, key: &str| rss::CacheEntry {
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
        let c = conn();
        assert!(matches!(
            create_rule(&c, FilterField::Title, "  ", FilterAction::Deny),
            Err(CoreError::Validation(_))
        ));
        let id = create_rule(&c, FilterField::Title, "llm", FilterAction::Deny).unwrap();
        delete_rule(&c, id).unwrap();
        assert!(matches!(delete_rule(&c, id), Err(CoreError::NotFound(_))));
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
}
