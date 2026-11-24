//! PAPER_ROOTS lifecycle: ensuring/reactivating the root row and resolving
//! between SOURCE_FK and SOURCE_ID.

use chrono::NaiveDateTime;
use junc_opt::{Delete, FromRow, Insert, Select, Update};
use rusqlite::{Connection, Transaction};
use serde::Serialize;

use crate::error::Result;
use crate::storage::db::{list_to_sql, timestamp_from_sql, transaction};
use crate::storage::query::DbStatement;

use super::fts::refresh_fts;

#[derive(Select)]
#[table("PAPER_ROOTS")]
#[columns("SOURCE_FK", "SOURCE_ID")]
#[row((i64, String))]
#[filter("SOURCE_FK IN (SELECT value FROM json_each(:source_fks))")]
struct IdsOfRoots {
    source_fks: String,
}

#[derive(Select)]
#[table("PAPER_ROOTS")]
#[columns("SOURCE_ID", "SOURCE_FK")]
#[row((String, i64))]
#[filter("SOURCE_ID IN (SELECT value FROM json_each(:source_ids))")]
struct FksOfIds {
    source_ids: String,
}

#[derive(Select)]
#[table("PAPER_ROOTS")]
#[columns("SOURCE_ID", "SOURCE_FK")]
#[row((String, i64))]
#[filter("SOURCE_ID IN (SELECT value FROM json_each(:source_ids)) AND DELETED_AT IS NULL")]
struct ActiveFksOfIds {
    source_ids: String,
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
#[row((i64, String))]
pub(super) struct RootStatus<'a> {
    pub source_id: &'a str,
}

#[derive(Select)]
#[table("PAPER_ROOTS")]
#[columns("SOURCE_ID", "STATUS")]
#[row((String, String))]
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
    pub status: &'a str,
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
    if status == "deleted" {
        let status = "active";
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

/// SOURCE_FK → SOURCE_ID map for a set of fks; nonexistent fks are simply
/// absent. The batched sibling of `get_source_id` for callers that resolve
/// many rows (e.g. share snapshots).
pub fn source_ids_by_fk(
    conn: &Connection,
    source_fks: &[i64],
) -> Result<std::collections::HashMap<i64, String>> {
    let source_fks = list_to_sql(source_fks);
    Ok(IdsOfRoots { source_fks }.rows(conn)?.into_iter().collect())
}

/// SOURCE_ID → SOURCE_FK map for a set of ids; unknown ids are simply absent.
/// The inverse of [`source_ids_by_fk`], for callers resolving many ids at once
/// (e.g. bulk project membership ops). No status filter,
/// matching `get_paper_root`: trashed papers resolve.
pub fn source_fks_by_id(
    conn: &Connection,
    source_ids: &[&str],
) -> Result<std::collections::HashMap<String, i64>> {
    let source_ids = list_to_sql(source_ids);
    Ok(FksOfIds { source_ids }.rows(conn)?.into_iter().collect())
}

/// PAPER_ROOTS row. No model exists (PAPER_ROOTS is storage-internal) and
/// models.rs is out of scope this phase, so this local struct carries the row.
#[derive(Debug, Clone, Serialize, FromRow)]
#[table("PAPER_ROOTS")]
pub struct PaperRoot {
    pub source_fk: i64,
    pub source_id: String,
    pub status: String,
    #[from_sql(timestamp_from_sql)]
    pub deleted_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub updated_at: Option<NaiveDateTime>,
}

/// SOURCE_ID -> SOURCE_FK for many ids in one batched
/// pass, omitting soft-deleted roots.
pub fn active_source_fks(
    conn: &Connection,
    source_ids: &[String],
) -> Result<std::collections::HashMap<String, i64>> {
    let source_ids = list_to_sql(source_ids);
    let found = ActiveFksOfIds { source_ids }.rows(conn)?;
    Ok(found.into_iter().collect())
}

/// The PAPER_ROOTS row for a source_id, or None.
pub fn get_paper_root(conn: &Connection, source_id: &str) -> Result<Option<PaperRoot>> {
    RootById { source_id }.row(conn)
}

#[cfg(test)]
mod tests {
    use super::super::testutil::meta;
    use super::super::*;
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
        let by_fk = source_ids_by_fk(&conn, &[fk, 999_999]).unwrap();
        assert_eq!(by_fk.get(&fk).map(String::as_str), Some("arxiv:v"));
        assert!(!by_fk.contains_key(&999_999));
        let by_id = source_fks_by_id(&conn, &["arxiv:v", "ghost"]).unwrap();
        assert_eq!(by_id.get("arxiv:v"), Some(&fk));
        assert!(!by_id.contains_key("ghost"));
        assert!(source_fks_by_id(&conn, &[]).unwrap().is_empty());

        let versions = get_all_versions(&conn, "arxiv:v").unwrap();
        assert_eq!(
            versions.iter().map(|p| p.version).collect::<Vec<_>>(),
            vec![1, 2]
        );

        // ensure_paper_root reactivates a soft-deleted root.
        soft_delete_paper(&mut conn, "arxiv:v").unwrap();
        assert!(is_paper_deleted(&conn, "arxiv:v").unwrap());
        // No status filter: trashed papers still resolve, like get_paper_root.
        assert_eq!(
            source_fks_by_id(&conn, &["arxiv:v"]).unwrap()["arxiv:v"],
            fk
        );
        ensure_paper_root(&mut conn, "arxiv:v").unwrap();
        assert!(!is_paper_deleted(&conn, "arxiv:v").unwrap());
    }
}
