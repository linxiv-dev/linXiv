//! Feed ops: the home RSS/Atom window (fetch + filtered page), dismissals, filter rules.

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Deserialize;
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::models::OkReceipt;
use crate::op::{register_op, Host, Op};
use crate::service::feed::{
    self, CreatedFeedRule, FeedResponse, FeedRulesResponse, FilterAction, FilterField,
};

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
#[op(POST "/api/feed/dismiss", verb = dismiss, run = dismiss, remote = Write,
     alias(mcp = dismiss_feed_entry))]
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

pub fn dismiss(conn: &Connection, p: &FeedDismiss) -> Result<OkReceipt> {
    feed::dismiss(conn, &p.source_id, p.version, p.permanent)?;
    Ok(OkReceipt { ok: true })
}

/// Undo a dismiss; takes the fields the dismiss sent.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/feed/undismiss", verb = undismiss, run = undismiss, remote = Write)]
pub struct FeedUndismiss {
    #[command(flatten)]
    #[serde(flatten)]
    pub entry: FeedDismiss,
}

pub fn undismiss(conn: &Connection, p: &FeedUndismiss) -> Result<OkReceipt> {
    let e = &p.entry;
    feed::undismiss(conn, &e.source_id, e.version, e.permanent)?;
    Ok(OkReceipt { ok: true })
}

/// List the feed auto-filter rules.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/feed/rules", noun = feed_rule, run = list_rules, remote = Read,
     alias(feed, rules, list), alias(mcp = list_feed_rules))]
pub struct FeedRuleList {}

pub fn list_rules(conn: &Connection) -> Result<FeedRulesResponse> {
    Ok(FeedRulesResponse {
        rules: feed::list_rules(conn)?,
    })
}

/// Add a feed auto-filter rule: keywords matched against a field, DENY (default) or ALLOW.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/feed/rules", noun = feed_rule, run = create_rule, remote = Write,
     alias(feed, rules, add), alias(mcp = create_feed_rule))]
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

pub fn create_rule(conn: &Connection, p: &FeedRuleCreate) -> Result<CreatedFeedRule> {
    let rule_id = feed::create_rule(conn, p.field, &p.keywords, p.action)?;
    Ok(CreatedFeedRule { rule_id })
}

/// Delete a feed auto-filter rule by id.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/feed/rules/{rule_id}", noun = feed_rule, run = delete_rule,
     remote = Write, alias(feed, rules, delete), alias(mcp = delete_feed_rule))]
pub struct FeedRuleDelete {
    /// Numeric rule id.
    pub rule_id: i64,
}

pub fn delete_rule(conn: &Connection, p: &FeedRuleDelete) -> Result<OkReceipt> {
    feed::delete_rule(conn, p.rule_id)?;
    Ok(OkReceipt { ok: true })
}
