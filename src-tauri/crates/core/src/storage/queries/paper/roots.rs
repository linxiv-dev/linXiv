//! PAPER_ROOTS lifecycle: ensuring/reactivating the root row and resolving
//! between SOURCE_FK and SOURCE_ID.

use chrono::NaiveDateTime;
use junc_opt::{Delete, FromRow, Insert, Select, Update};
use rusqlite::{Connection, Transaction};
use serde::Serialize;

use crate::error::Result;
use crate::models::Status;
use crate::storage::db::{timestamp_from_sql, transaction};
use crate::storage::query::DbStatement;

use super::fts::refresh_fts;

/// SOURCE_ID and SOURCE_FK of many ids, the trashed ones only if asked.
#[derive(Select)]
#[table("PAPER_ROOTS")]
#[columns("SOURCE_ID", "SOURCE_FK")]
#[row((String, i64))]
#[filter(":trashed OR DELETED_AT IS NULL")]
pub struct FksOfIds<'a, S: Serialize> {
    #[column("SOURCE_ID")]
    pub source_ids: &'a [S],
    pub trashed: bool,
}

#[derive(Select)]
#[table("PAPER_ROOTS")]
#[row(PaperRoot)]
struct RootById<'a> {
    source_id: &'a str,
}

#[derive(Insert)]
#[table("PAPER_ROOTS")]
#[or_ignore]
struct NewRoot<'a> {
    source_id: &'a str,
}

#[derive(Select)]
#[table("PAPER_ROOTS")]
#[columns("SOURCE_FK", "STATUS")]
#[row((i64, Status))]
pub(super) struct RootStatus<'a> {
    pub source_id: &'a str,
}

#[derive(Select)]
#[table("PAPER_ROOTS")]
#[columns("SOURCE_ID", "STATUS")]
#[row((String, Status))]
pub(super) struct RootByFk {
    pub source_fk: i64,
}

/// DELETED_AT says when, while deleted.
#[derive(Update)]
#[table("PAPER_ROOTS")]
#[set("DELETED_AT", "iif(:status = 'deleted', datetime('now'), NULL)")]
#[set("UPDATED_AT", "datetime('now')")]
pub(super) struct NewStatus<'a> {
    #[key]
    pub source_id: &'a str,
    #[column("STATUS")]
    pub status: Status,
}

#[derive(Delete)]
#[table("PAPER_ROOTS")]
pub(super) struct DeletedRoot<'a> {
    pub source_id: &'a str,
}

/// INSERT OR IGNORE the root, then reactivate it if it
/// was soft-deleted. Returns SOURCE_FK. Runs in the caller's tx.
pub(super) fn ensure_paper_root_row(tx: &Transaction, source_id: &str) -> Result<i64> {
    NewRoot { source_id }.execute(tx)?;
    let root = RootStatus { source_id }.row(tx)?;
    let (fk, status) = root.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    if status == Status::Deleted {
        let status = Status::Active;
        NewStatus { source_id, status }.execute(tx)?;
        // Soft delete drops the FTS row but keeps FULL_TEXT, and STATUS lives on
        // PAPER_ROOTS — no PAPER_META write happens here, so no trigger fires.
        // Re-deriving is the un-delete's job. Without this, re-adding a trashed
        // paper whose version is already stored leaves it active, with a body,
        // and absent from search permanently.
        refresh_fts(tx, source_id)?;
    }
    Ok(fk)
}

/// INSERT OR IGNORE the root (reactivating if deleted).
/// Returns its SOURCE_FK.
pub fn ensure_paper_root(conn: &mut Connection, source_id: &str) -> Result<i64> {
    transaction(conn, |tx| ensure_paper_root_row(tx, source_id))
}

/// SOURCE_ID for a SOURCE_FK, or None.
pub fn get_source_id(conn: &Connection, source_fk: i64) -> Result<Option<String>> {
    RootByFk { source_fk }.scalar(conn)
}

/// A PAPER_ROOTS row.
#[derive(Debug, Clone, Serialize, FromRow)]
#[table("PAPER_ROOTS")]
pub struct PaperRoot {
    pub source_fk: i64,
    pub source_id: String,
    pub status: Status,
    #[from_sql(timestamp_from_sql)]
    pub deleted_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub updated_at: Option<NaiveDateTime>,
}

/// The PAPER_ROOTS row for a source_id, or None.
pub fn get_paper_root(conn: &Connection, source_id: &str) -> Result<Option<PaperRoot>> {
    RootById { source_id }.row(conn)
}

#[cfg(test)]
mod tests {
    use super::super::testutil::meta;
    use super::super::*;
    use super::DbStatement;
    use crate::storage::{db::open_in_memory, init_db};

    #[test]
    fn root_helpers_and_versions() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        save_paper_metadata(&mut conn, &meta("arxiv:v", 1), None).unwrap();
        save_paper_metadata(&mut conn, &meta("arxiv:v", 2), None).unwrap();

        let fk = ensure_paper_root(&mut conn, "arxiv:v").unwrap();
        assert_eq!(
            get_source_id(&conn, fk).unwrap().as_deref(),
            Some("arxiv:v")
        );
        assert_eq!(get_source_id(&conn, 999_999).unwrap(), None);
        let trashed = true;
        let by_id = |source_ids: &[&str]| {
            let by_id = FksOfIds {
                source_ids,
                trashed,
            };
            by_id.rows(&conn).unwrap()
        };
        let found = [("arxiv:v".to_string(), fk)];
        assert_eq!(by_id(&["arxiv:v", "ghost"]), found);
        assert!(by_id(&[]).is_empty());

        let versions = crate::test_support::get_all_versions(&conn, "arxiv:v").unwrap();
        assert_eq!(
            versions.iter().map(|p| p.version).collect::<Vec<_>>(),
            vec![1, 2]
        );

        // ensure_paper_root reactivates a soft-deleted root.
        soft_delete_paper(&mut conn, "arxiv:v").unwrap();
        assert!(is_paper_deleted(&conn, "arxiv:v").unwrap());
        // No status filter: trashed papers still resolve, like get_paper_root.
        let by_id = FksOfIds {
            source_ids: &["arxiv:v"],
            trashed,
        };
        assert_eq!(by_id.rows(&conn).unwrap(), found);
        ensure_paper_root(&mut conn, "arxiv:v").unwrap();
        assert!(!is_paper_deleted(&conn, "arxiv:v").unwrap());
    }
}
