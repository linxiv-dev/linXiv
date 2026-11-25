//! Feed ops: the home RSS/Atom window (fetch + filtered page), dismissals, filter rules.

use clap::Args;
use junc_opt::{Delete, Insert, Select};
use schemars::JsonSchema;
use serde::Deserialize;
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::models::OkReceipt;
use crate::op::{register_op, Host, Op};
use crate::service::feed::{
    self, CreatedFeedRule, FeedResponse, FilterAction, FilterField, FilterRule,
};
use crate::storage::query::DbStatement;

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
    let (due, mut title) = feed::throttle_state(url);
    let days = feed::retention_days();
    let mut fetch_err = None;
    if due {
        if let Err(e) = host.db.with(|c| feed::prune_dismissed(c, days)) {
            eprintln!("[linxiv] feed: prune_dismissed failed: {e}");
        }
        // data_dir carries the shared rate-limit stamps. No throttle entry on
        // failure, so the next call retries instead of waiting out the TTL.
        match feed::fetch(url, &config::data_dir()).await {
            Ok(f) => {
                host.db
                    .with(|c| feed::apply_fetch(c, url, &f.entries, days))?;
                feed::record_fetched(url, &f.title);
                title = f.title;
            }
            Err(e) => {
                eprintln!("[linxiv] feed: fetch failed for {url}: {e}");
                fetch_err = Some(e);
            }
        }
    }
    let page = host.db.with(|c| feed::read_page(c, url, days))?;
    page.into_response(title, fetch_err)
}

/// Hide a feed entry (this version), or block the whole paper with `permanent`.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/feed/dismiss", verb = dismiss, remote = Write, alias(mcp = dismiss_feed_entry),
     run = {
         feed::dismiss(conn, &p.source_id, p.version, p.permanent)?;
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
         feed::undismiss(conn, &p.entry.source_id, p.entry.version, p.entry.permanent)?;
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
#[op(POST "/api/feed/rules", noun = feed_rule, remote = Write, run = feed::create_rule(conn, p),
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

/// Delete a feed auto-filter rule by id.
#[derive(Op, Delete, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/feed/rules/{rule_id}", noun = feed_rule, remote = Write,
     run = match p.execute(conn)? {
         0 => Err(CoreError::NotFound("no such rule".into())),
         _ => Ok(OkReceipt { ok: true }),
     },
     alias(feed, rules, delete), alias(mcp = delete_feed_rule))]
#[table("RSS_FILTER_RULE")]
pub struct FeedRuleDelete {
    /// Numeric rule id.
    pub rule_id: i64,
}
