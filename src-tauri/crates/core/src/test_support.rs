//! Fixtures shared by the crate's in-module unit tests. `#[cfg(test)]`-only, so
//! `tests/common/` (a separate compilation unit limited to the public API)
//! keeps its own four-line copy of [`db`]. Only genuinely identical fixtures
//! live here.

use crate::error::Result;
use crate::models::{PaperDetails, PaperMetadata};
use crate::service::paper::GivenId;
use crate::service::paper_ops::{self, PaperSearch, PaperVersions};
use crate::storage::queries::search::match_expr;
use crate::storage::query::DbStatement;
use crate::storage::{db::open_in_memory, init_db};
use chrono::NaiveDate;
use rusqlite::Connection;

/// A fresh in-memory DB with the schema applied.
pub fn db() -> Connection {
    let conn = open_in_memory().unwrap();
    init_db(&conn).unwrap();
    conn
}

/// A minimal arXiv `PaperMetadata` — everything optional left unset, so a test
/// asserting on one field is not reading around a pile of unrelated fixture data.
pub fn meta(source_id: &str, version: i64) -> PaperMetadata {
    PaperMetadata {
        version,
        category: Some("cs.LG".into()),
        categories: Some(vec!["cs.LG".into()]),
        source: Some("arxiv".into()),
        ..PaperMetadata::new(
            source_id,
            format!("Title of {source_id} v{version}"),
            vec!["Alice".into()],
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            "s",
        )
    }
}

/// The search op, with its default limit.
pub fn search(conn: &Connection, q: &str) -> Result<Vec<PaperDetails>> {
    let search = serde_json::from_value(serde_json::json!({ "q": q })).unwrap();
    paper_ops::search(conn, &search)
}

/// The search's full-text half: a LIKE pattern ending in its escape matches nothing.
pub fn search_full_text(conn: &Connection, query: &str, limit: i64) -> Result<Vec<PaperDetails>> {
    let search = PaperSearch {
        q: String::new(),
        limit,
        fts: match_expr(query),
        pattern: "\\".into(),
        active: Default::default(),
    };
    search.rows(conn)
}

pub fn get_all_versions(conn: &Connection, source_id: &str) -> Result<Vec<PaperDetails>> {
    let source_id = GivenId(source_id.into());
    PaperVersions { source_id }.rows(conn)
}

pub fn create_author(
    conn: &Connection,
    full_name: &str,
    first_name: Option<&str>,
    last_name: Option<&str>,
    orcid: Option<&str>,
) -> Result<i64> {
    let sql = "INSERT INTO AUTHOR (AUTHOR_FULL_NAME, AUTHOR_FIRST, AUTHOR_LAST, AUTHOR_ORCID)
               VALUES (?, ?, ?, ?)";
    conn.execute(sql, (full_name, first_name, last_name, orcid))?;
    Ok(conn.last_insert_rowid())
}

/// The stored status; "" without a row, which is unread.
pub fn reading_status(conn: &Connection, project_fk: i64, source_fk: i64) -> String {
    let sql = "SELECT COALESCE(MAX(STATUS), '') FROM PAPER_TO_READING
               WHERE PROJECT_FK = ? AND SOURCE_FK = ?";
    conn.query_row(sql, [project_fk, source_fk], |r| r.get(0))
        .unwrap()
}
