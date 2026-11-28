//! PAPER_TO_READING named queries — sparse per-paper reading status inside a
//! reading-list PROJECT. `Unread` is the default and is stored as the ABSENCE
//! of a row, so `set` deletes the row for `Unread` and upserts otherwise.
//!
//! Callers must pass a connection opened via `storage::db::open` (FK cascades
//! depend on its `foreign_keys` PRAGMA).

use junc_opt::{Delete, FromRow, Insert, Select};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::storage::db::enum_from_sql;
use crate::storage::queries::tag::READING_LIST_TAG;
use crate::storage::query::DbStatement;

/// A paper's reading status within a reading list. The default `Unread` is never
/// stored — it is the absence of a PAPER_TO_READING row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadingStatus {
    #[serde(skip)]
    Unread,
    Reading,
    Read,
}

impl std::str::FromStr for ReadingStatus {
    type Err = CoreError;

    /// Wire parse; unlike the row values, `"unread"` is accepted (a request to
    /// clear the status).
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "unread" => Ok(ReadingStatus::Unread),
            other => enum_from_sql(other.into()).map_err(|_| {
                CoreError::Validation(format!(
                    "Invalid reading status {other:?}. Use 'unread', 'reading', or 'read'."
                ))
            }),
        }
    }
}

/// A paper's status, in one reading list or over all.
#[derive(Debug, PartialEq, FromRow)]
#[table("PAPER_TO_READING")]
pub struct PaperStatus {
    #[column("PAPER_ROOTS.SOURCE_ID")]
    pub source_id: String,
    pub status: ReadingStatus,
}

#[derive(Select)]
#[table("PROJECT_TO_PAPER")]
#[columns("PROJECT_FK")]
#[join("PROJECT", "PROJECT.PROJECT_FK", "PROJECT_TO_PAPER.PROJECT_FK")]
#[filter("STATUS != 'deleted'")]
#[filter(
    "EXISTS (SELECT 1 FROM PROJECT_TO_TAG pt JOIN TAG t ON t.TAG_FK = pt.TAG_FK \
     WHERE pt.PROJECT_FK = PROJECT_TO_PAPER.PROJECT_FK AND t.TAG = :tag COLLATE NOCASE)"
)]
struct TaggedWith<'a> {
    source_fk: i64,
    tag: &'a str,
}

#[derive(Insert)]
#[table("PAPER_TO_READING")]
#[set("UPDATED_AT", "datetime('now')")]
#[on_conflict("PROJECT_FK, SOURCE_FK")]
struct SetStatus {
    project_fk: i64,
    source_fk: i64,
    status: ReadingStatus,
}

#[derive(Delete)]
#[table("PAPER_TO_READING")]
struct ClearedStatus {
    project_fk: i64,
    source_fk: i64,
}

/// PROJECT_FKs of every non-trashed reading list this paper is a member of —
/// the write fan-out set for [`set_reading_status`]. Trashed (`deleted`)
/// projects are skipped so a status write can't silently touch rows the UI
/// hides; archived lists are included (their statuses stay visible).
pub fn reading_list_fks_for_paper(conn: &Connection, source_fk: i64) -> Result<Vec<i64>> {
    TaggedWith {
        source_fk,
        tag: READING_LIST_TAG,
    }
    .scalars(conn)
}

/// Set this paper's reading status. `Unread` deletes the row (back to default);
/// any other status upserts.
pub fn set_reading_status(
    conn: &Connection,
    project_fk: i64,
    source_fk: i64,
    status: ReadingStatus,
) -> Result<()> {
    match status {
        ReadingStatus::Unread => {
            ClearedStatus {
                project_fk,
                source_fk,
            }
            .execute(conn)?;
        }
        ReadingStatus::Reading | ReadingStatus::Read => {
            SetStatus {
                project_fk,
                source_fk,
                status,
            }
            .execute(conn)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::reading_list::ReadingStatusList;
    use crate::storage::db::open_in_memory;
    use crate::storage::init_db;
    use crate::test_support::reading_status;

    fn setup() -> Connection {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (10, 'RL')",
            [],
        )
        .unwrap();
        // The reserved tag is what makes project 10 a reading list.
        conn.execute(
            "INSERT INTO TAG (TAG_FK, TAG) VALUES (1, 'reading-list')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT_TO_TAG (PROJECT_FK, TAG_FK) VALUES (10, 1)",
            [],
        )
        .unwrap();
        // PAPER_TO_READING's composite FK requires project membership to exist first.
        conn.execute(
            "INSERT INTO PROJECT_TO_PAPER (PROJECT_TO_PAPER_FK, PROJECT_FK, SOURCE_FK) VALUES (1, 10, 1)",
            [],
        )
        .unwrap();
        conn
    }

    fn row_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM PAPER_TO_READING", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn set_read_back_then_default_removes_row() {
        let conn = setup();
        // default is Unread with no row.
        assert_eq!(reading_status(&conn, 10, 1), "");
        assert_eq!(row_count(&conn), 0);

        set_reading_status(&conn, 10, 1, ReadingStatus::Read).unwrap();
        assert_eq!(reading_status(&conn, 10, 1), "read");
        assert_eq!(row_count(&conn), 1);

        // back to default → row gone.
        set_reading_status(&conn, 10, 1, ReadingStatus::Unread).unwrap();
        assert_eq!(reading_status(&conn, 10, 1), "");
        assert_eq!(row_count(&conn), 0);
    }

    #[test]
    fn set_reading_then_read_upserts_single_row() {
        let conn = setup();
        set_reading_status(&conn, 10, 1, ReadingStatus::Reading).unwrap();
        assert_eq!(reading_status(&conn, 10, 1), "reading");
        assert_eq!(row_count(&conn), 1);

        set_reading_status(&conn, 10, 1, ReadingStatus::Read).unwrap();
        assert_eq!(reading_status(&conn, 10, 1), "read");
        assert_eq!(row_count(&conn), 1);
    }

    #[test]
    fn reading_list_fks_skip_non_lists_and_trashed_lists() {
        let conn = setup();
        // An untagged project (the flag alone makes no list) and a trashed reading list, both holding the paper.
        conn.execute(
            "INSERT INTO PROJECT (PROJECT_FK, NAME, IS_READING_LIST) VALUES (20, 'P', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT (PROJECT_FK, NAME, STATUS) VALUES (30, 'RL2', 'deleted')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT_TO_TAG (PROJECT_FK, TAG_FK) VALUES (30, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT_TO_PAPER (PROJECT_TO_PAPER_FK, PROJECT_FK, SOURCE_FK) \
             VALUES (2, 20, 1), (3, 30, 1)",
            [],
        )
        .unwrap();

        assert_eq!(reading_list_fks_for_paper(&conn, 1).unwrap(), vec![10]);
        assert_eq!(
            reading_list_fks_for_paper(&conn, 999).unwrap(),
            Vec::<i64>::new()
        );
    }

    fn paper_status(source_id: &str, status: ReadingStatus) -> PaperStatus {
        PaperStatus {
            source_id: source_id.to_string(),
            status,
        }
    }

    #[test]
    fn statuses_aggregate_per_paper_and_hide_trashed_lists() {
        let conn = setup();
        set_reading_status(&conn, 10, 1, ReadingStatus::Reading).unwrap();
        assert_eq!(
            ReadingStatusList {}.rows(&conn).unwrap(),
            [paper_status("arxiv:1", ReadingStatus::Reading)]
        );

        // A second reading list with a later-updated row for the same paper wins.
        conn.execute(
            "INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (30, 'RL2')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT_TO_TAG (PROJECT_FK, TAG_FK) VALUES (30, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT_TO_PAPER (PROJECT_TO_PAPER_FK, PROJECT_FK, SOURCE_FK) VALUES (3, 30, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PAPER_TO_READING (PROJECT_FK, SOURCE_FK, STATUS, UPDATED_AT) \
             VALUES (30, 1, 'read', datetime('now', '+1 hour'))",
            [],
        )
        .unwrap();
        assert_eq!(
            ReadingStatusList {}.rows(&conn).unwrap(),
            [paper_status("arxiv:1", ReadingStatus::Read)]
        );

        // Trashing the winning list hides its row; the older one resurfaces.
        conn.execute(
            "UPDATE PROJECT SET STATUS = 'deleted' WHERE PROJECT_FK = 30",
            [],
        )
        .unwrap();
        assert_eq!(
            ReadingStatusList {}.rows(&conn).unwrap(),
            [paper_status("arxiv:1", ReadingStatus::Reading)]
        );
    }
}
