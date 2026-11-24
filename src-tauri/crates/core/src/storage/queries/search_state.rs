//! The single-row (ID = 1) saved search-page state. JSON columns are stored
//! verbatim from the request body and parsed back on load; a malformed stored
//! column degrades the whole row to `None`.

use junc_opt::{FromRow, Select};
use rusqlite::{params, Connection};
use serde_json::Value;

use crate::error::{CoreError, Result};
use crate::storage::query::DbStatement;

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

#[derive(Select)]
#[table("SEARCH_STATE")]
#[row(SearchState)]
struct StateById {
    id: i64,
}

fn to_json_string(v: &Value) -> Result<String> {
    serde_json::to_string(v).map_err(|e| CoreError::Internal(e.to_string()))
}

/// Upsert the ID = 1 row. `clauses`/`results`/`saved_ids` are the
/// request-body JSON arrays (stored verbatim); `sort_prefs` → JSON text or NULL.
pub fn save_state(
    conn: &Connection,
    clauses: &Value,
    source: &str,
    max_results: i64,
    results: &Value,
    saved_ids: &Value,
    sort_prefs: Option<&Value>,
) -> Result<()> {
    let sort = sort_prefs.map(to_json_string).transpose()?;
    conn.execute(
        "INSERT INTO SEARCH_STATE \
            (ID, CLAUSES_JSON, SOURCE, MAX_RESULTS, RESULTS_JSON, SAVED_IDS_JSON, SORT_JSON, UPDATED_AT) \
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, datetime('now')) \
         ON CONFLICT(ID) DO UPDATE SET \
            CLAUSES_JSON   = excluded.CLAUSES_JSON, \
            SOURCE         = excluded.SOURCE, \
            MAX_RESULTS    = excluded.MAX_RESULTS, \
            RESULTS_JSON   = excluded.RESULTS_JSON, \
            SAVED_IDS_JSON = excluded.SAVED_IDS_JSON, \
            SORT_JSON      = excluded.SORT_JSON, \
            UPDATED_AT     = datetime('now')",
        params![to_json_string(clauses)?, source, max_results, to_json_string(results)?, to_json_string(saved_ids)?, sort],
    )?;
    Ok(())
}

/// The ID = 1 row, or `None` if unsaved or any stored JSON column fails to parse.
pub fn load_state(conn: &Connection) -> Result<Option<SearchState>> {
    match (StateById { id: 1 }).try_row(conn) {
        // malformed stored JSON
        Err(rusqlite::Error::FromSqlConversionFailure(..)) => Ok(None),
        row => Ok(row?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{self, db};
    use serde_json::json;

    #[test]
    fn save_then_load_roundtrips_and_upserts_single_row() {
        let conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();

        assert_eq!(load_state(&conn).unwrap(), None);

        let clauses = json!([{ "field": "all", "value": "manifold" }]);
        save_state(
            &conn,
            &clauses,
            "arxiv",
            25,
            &json!([{ "source_id": "x" }]),
            &json!(["x"]),
            None,
        )
        .unwrap();

        let st = json!(load_state(&conn).unwrap().unwrap());
        assert_eq!(st["clauses"], clauses);
        assert_eq!(st["source"], json!("arxiv"));
        assert_eq!(st["max_results"], json!(25));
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

        // upsert: a second save overwrites the single row, not a second insert.
        save_state(
            &conn,
            &json!([]),
            "openalex",
            50,
            &json!([]),
            &json!([]),
            Some(&json!({ "by": "date" })),
        )
        .unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM SEARCH_STATE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 1);
        let st2 = json!(load_state(&conn).unwrap().unwrap());
        assert_eq!(st2["source"], json!("openalex"));
        assert_eq!(st2["sort_prefs"], json!({ "by": "date" }));

        // any malformed JSON column hides the whole state
        conn.execute("UPDATE SEARCH_STATE SET SORT_JSON = '{'", [])
            .unwrap();
        assert_eq!(load_state(&conn).unwrap(), None);
    }
}
