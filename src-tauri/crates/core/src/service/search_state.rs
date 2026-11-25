//! search-state service — the saved Search page working set plus its term history.
//!
//! The history side-effect is the whole reason this seam exists: saving state also
//! records each non-empty clause term, gated on `search_history_enabled` and capped
//! by `search_history_max` (ADR 0010: shared by every surface, not the route).

use clap::Args;
use junc_opt::Select;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use ts_rs::TS;

use crate::config::UserSettings;
use crate::error::{CoreError, Result};
use crate::models::OkReceipt;
use crate::op::{json_arg, register_op, Op};
use crate::sources::SourceName;
use crate::storage::queries::{search_history, search_state as q};
use crate::storage::query::DbStatement;

/// Past search terms starting with a prefix, newest first
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
// Noun `search_state`: bare `search` is the source-search alias.
#[op(GET "/api/search/history", noun = search_state, verb = history, run = {
         if !(1..=50).contains(&p.limit) {
             let message = "limit must be an integer between 1 and 50";
             return Err(CoreError::Validation(message.into()));
         }
         Ok(SearchHistoryResponse { suggestions: suggestions(conn, &p.prefix, p.limit)? })
     }, remote = Read)]
#[table("SEARCH_HISTORY")]
#[columns("TERM")]
#[filter(":prefix <> '' AND TERM LIKE :prefix || '%' COLLATE NOCASE")]
#[order_by("USE_COUNT DESC", "LAST_USED_AT DESC")]
pub struct SearchHistory {
    /// Term prefix; empty matches every term.
    #[arg(long, default_value = "")]
    #[serde(default)]
    #[ts(as = "Option<String>", optional)]
    pub prefix: String,
    /// Suggestions to return (1 to 50)
    #[arg(long, default_value_t = default_history_limit())]
    #[serde(default = "default_history_limit")]
    #[ts(as = "Option<i64>", optional)]
    #[limit]
    pub limit: i64,
}

fn default_history_limit() -> i64 {
    10
}

/// The saved Search page state, or null
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/search/state", noun = search_state, verb = get, run = Ok(SearchStateResponse { state: q::load_state(conn)? }), remote = Read)]
pub struct SearchGetState {}

/// Save the Search page working set (one row, overwritten) and record its terms
#[derive(Op, Args, Deserialize, JsonSchema, Debug, Default, Clone, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/search/state", noun = search_state, verb = save, run = {
         save(conn, p)?;
         Ok(OkReceipt { ok: true })
     },
     remote = Write)]
pub struct SearchSaveState {
    /// Search clauses, each a JSON object.
    #[arg(long, value_parser = json_arg::<Map<String, Value>>)]
    #[serde(default)]
    #[ts(as = "Option<Vec<Map<String, Value>>>", optional)]
    pub clauses: Vec<Map<String, Value>>,
    #[arg(long, default_value_t = default_source())]
    #[serde(default = "default_source")]
    #[ts(as = "Option<String>", optional)]
    pub source: String,
    #[arg(long, default_value_t = 25)]
    #[serde(default = "default_max_results")]
    #[ts(as = "Option<i64>", optional)]
    pub max_results: i64,
    /// Result rows, each a JSON value.
    #[arg(long, value_parser = json_arg::<Value>)]
    #[serde(default)]
    #[ts(as = "Option<Vec<Value>>", optional)]
    pub results: Vec<Value>,
    #[arg(long)]
    #[serde(default)]
    #[ts(as = "Option<Vec<String>>", optional)]
    pub saved_ids: Vec<String>,
    /// Sort preferences as a JSON object.
    #[arg(long, value_parser = json_arg::<Map<String, Value>>)]
    #[serde(default)]
    pub sort_prefs: Option<Map<String, Value>>,
}

fn default_source() -> String {
    SourceName::default().to_string()
}

fn default_max_results() -> i64 {
    25
}

#[derive(Debug, Clone, serde::Serialize, JsonSchema, ts_rs::TS)]
pub struct SearchHistoryResponse {
    pub suggestions: Vec<String>,
}

/// `search-state get` envelope: the saved state or `null`.
#[derive(Debug, Clone, serde::Serialize, JsonSchema, TS)]
pub struct SearchStateResponse {
    pub state: Option<q::SearchState>,
}

/// Up to `limit` terms starting with `prefix` (any case), most used first; none for a blank one.
pub fn suggestions(conn: &Connection, prefix: &str, limit: i64) -> Result<Vec<String>> {
    let prefix = prefix.trim().to_owned();
    SearchHistory { prefix, limit }.scalars(conn)
}

/// What the history reads of a clause.
#[derive(Deserialize)]
struct Clause {
    value: String,
}

/// Record each non-empty clause term to history (when enabled), then overwrite the
/// saved state. History failures are not swallowed — a full history table is a real
/// fault, not a cosmetic one.
pub fn save(conn: &Connection, s: &SearchSaveState) -> Result<()> {
    let settings = UserSettings::load()?;
    let enabled = settings.read("search_history_enabled").unwrap_or(true);
    if enabled {
        let max_history = settings.read("search_history_max").unwrap_or(200);
        for clause in s.clauses.iter().map(Clause::deserialize) {
            if let Some(Clause { value }) = clause.ok().filter(|c| !c.value.trim().is_empty()) {
                search_history::add_term(conn, &value, max_history)?;
            }
        }
    }
    q::save_state(
        conn,
        &json!(s.clauses),
        &s.source,
        s.max_results,
        &json!(s.results),
        &json!(s.saved_ids),
        s.sort_prefs.clone().map(Value::Object).as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use super::q::load_state as load;
    use super::*;
    use crate::storage;

    fn seeded() -> Connection {
        let conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        conn
    }

    fn clause(v: &str) -> Map<String, Value> {
        json!({ "value": v }).as_object().unwrap().clone()
    }

    #[test]
    fn save_records_clause_terms_and_round_trips_state() {
        let conn = seeded();
        assert!(load(&conn).unwrap().is_none());

        save(
            &conn,
            &SearchSaveState {
                clauses: vec![clause("manifold"), clause("   ")],
                source: "arxiv".into(),
                max_results: 25,
                ..Default::default()
            },
        )
        .unwrap();

        let st = json!(load(&conn).unwrap().unwrap());
        assert_eq!(st["source"], json!("arxiv"));
        assert_eq!(st["max_results"], json!(25));
        // the blank clause is not a search term
        assert_eq!(suggestions(&conn, "man", 10).unwrap(), vec!["manifold"]);
        assert!(suggestions(&conn, "zz", 10).unwrap().is_empty());
    }
}
