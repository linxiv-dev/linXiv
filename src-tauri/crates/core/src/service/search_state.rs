//! search-state service — the saved Search page working set plus its term history.
//!
//! The history side-effect is the whole reason this seam exists: saving state also
//! records each non-empty clause term, gated on `search_history_enabled` and capped
//! by `search_history_max` (ADR 0010: shared by every surface, not the route).

use clap::Args;
use junc_opt::{FromRow, Insert, Select};

use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};
use ts_rs::TS;

use crate::config::UserSettings;
use crate::error::{CoreError, Result};
use crate::models::OkReceipt;
use crate::op::{json_arg, register_op, Op};
use crate::sources::SourceName;
use crate::storage::queries::search_history;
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
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/search/state", noun = search_state, verb = get, run = Ok(SearchStateResponse { state: p.load(conn)? }), remote = Read)]
#[table("SEARCH_STATE")]
#[row(SearchState)]
#[filter("ID = 1")]
pub struct SearchGetState {}

impl SearchGetState {
    /// `None` if unsaved, or a stored JSON column is malformed.
    fn load(&self, conn: &Connection) -> Result<Option<SearchState>> {
        match self.try_row(conn) {
            Err(rusqlite::Error::FromSqlConversionFailure(..)) => Ok(None),
            row => Ok(row?),
        }
    }
}

/// The saved state; the field order is the wire's key order.
#[derive(Debug, Clone, PartialEq, serde::Serialize, schemars::JsonSchema, ts_rs::TS, FromRow)]
#[table("SEARCH_STATE")]
pub struct SearchState {
    #[column("CLAUSES_JSON")]
    pub clauses: Value,
    pub source: String,
    pub max_results: i64,
    #[column("RESULTS_JSON")]
    pub results: Value,
    #[column("SAVED_IDS_JSON")]
    pub saved_ids: Value,
    #[column("SORT_JSON")]
    pub sort_prefs: Option<Value>,
    #[from_sql(String::column_result)]
    pub updated_at: String,
}

/// Save the Search page working set (one row, overwritten) and record its terms
#[derive(Op, Insert, Args, Deserialize, JsonSchema, Debug, Default, Clone, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/search/state", noun = search_state, verb = save, run = {
         save(conn, p)?;
         Ok(OkReceipt { ok: true })
     },
     remote = Write)]
#[table("SEARCH_STATE")]
#[set("ID", "1")]
#[set("UPDATED_AT", "datetime('now')")]
#[on_conflict("ID")]
pub struct SearchSaveState {
    /// Search clauses, each a JSON object.
    #[arg(long, value_parser = json_arg::<Map<String, Value>>)]
    #[serde(default)]
    #[ts(as = "Option<Vec<Map<String, Value>>>", optional)]
    #[column("CLAUSES_JSON")]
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
    #[column("RESULTS_JSON")]
    pub results: Vec<Value>,
    #[arg(long)]
    #[serde(default)]
    #[ts(as = "Option<Vec<String>>", optional)]
    #[column("SAVED_IDS_JSON")]
    pub saved_ids: Vec<String>,
    /// Sort preferences as a JSON object.
    #[arg(long, value_parser = |s: &str| json_arg(s).map(Value::Object))]
    #[serde(default, deserialize_with = "object")]
    #[schemars(with = "Option<Map<String, Value>>")]
    #[ts(as = "Option<Map<String, Value>>")]
    #[column("SORT_JSON")]
    pub sort_prefs: Option<Value>,
}

fn object<'de, D>(de: D) -> std::result::Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(de)?.map(Value::Object))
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
    pub state: Option<SearchState>,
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
    let enabled = settings.read("search_history_enabled").unwrap_or_default();
    if enabled {
        let max_history = settings.read("search_history_max").unwrap_or_default();
        for clause in s.clauses.iter().map(Clause::deserialize) {
            if let Some(Clause { value }) = clause.ok().filter(|c| !c.value.trim().is_empty()) {
                search_history::add_term(conn, &value, max_history)?;
            }
        }
    }
    s.execute(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage;
    use serde_json::json;

    fn seeded() -> Connection {
        let conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        conn
    }

    fn load(conn: &Connection) -> Result<Option<SearchState>> {
        SearchGetState {}.load(conn)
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

    #[test]
    fn a_save_overwrites_the_single_row() {
        let conn = seeded();
        let saved = SearchSaveState {
            clauses: vec![clause("manifold")],
            source: "arxiv".into(),
            max_results: 25,
            results: vec![json!({ "source_id": "x" })],
            saved_ids: vec!["x".into()],
            sort_prefs: None,
        };
        saved.execute(&conn).unwrap();

        let st = json!(load(&conn).unwrap().unwrap());
        assert_eq!(st["clauses"], json!([{ "value": "manifold" }]));
        assert_eq!(st["results"], json!([{ "source_id": "x" }]));
        assert_eq!(st["saved_ids"], json!(["x"]));
        assert_eq!(st["sort_prefs"], Value::Null);
        // key order is the wire contract.
        assert!(st.as_object().unwrap().keys().eq([
            "clauses",
            "source",
            "max_results",
            "results",
            "saved_ids",
            "sort_prefs",
            "updated_at"
        ]));

        let again = SearchSaveState {
            source: "openalex".into(),
            sort_prefs: Some(json!({ "by": "date" })),
            ..Default::default()
        };
        again.execute(&conn).unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM SEARCH_STATE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 1);
        let st2 = json!(load(&conn).unwrap().unwrap());
        assert_eq!(st2["source"], json!("openalex"));
        assert_eq!(st2["sort_prefs"], json!({ "by": "date" }));

        // any malformed JSON column hides the whole state
        conn.execute("UPDATE SEARCH_STATE SET SORT_JSON = '{'", [])
            .unwrap();
        assert_eq!(load(&conn).unwrap(), None);
    }
}
