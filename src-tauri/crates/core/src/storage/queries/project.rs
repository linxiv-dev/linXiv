use std::collections::HashMap;

use chrono::{NaiveDateTime, Utc};
use junc_opt::{Delete, Insert, Select, Update};
use rusqlite::{Connection, Transaction};

use crate::error::Result;
use crate::models::{ProjectDetails, Status};
use crate::storage::db::{list_to_sql, timestamp_to_sql, transaction, EnumSql};
use crate::storage::query::{DbCommand, DbStatement};

/// Multi-project filter (any combination of fields).
#[derive(Debug, Clone, Default, Select)]
#[dynamic]
#[table("PROJECT")]
#[row(ProjectDetails)]
pub struct Projects {
    #[column("PROJECT_FK")]
    pub project_fks: Vec<i64>,
    pub status: Option<Status>,
}

#[derive(Select)]
#[table("PROJECT")]
#[row(ProjectDetails)]
struct ProjectById {
    project_fk: i64,
}

#[derive(Select)]
#[table("PROJECT_TO_PAPER")]
#[columns("PROJECT_FK", "SOURCE_FK")]
#[row((i64, i64))]
#[join("PAPER_ROOTS", "PAPER_ROOTS.SOURCE_FK", "PROJECT_TO_PAPER.SOURCE_FK")]
#[filter("PROJECT_FK IN (SELECT value FROM json_each(:project_fks)) AND STATUS = 'active'")]
#[order_by("PROJECT_TO_PAPER_FK")]
struct ActiveMembers {
    project_fks: String,
}

#[derive(Select)]
#[table("PROJECT_TO_PAPER")]
#[columns("SOURCE_FK", "PROJECT_FK")]
#[row((i64, i64))]
#[filter("SOURCE_FK IN (SELECT value FROM json_each(:source_fks))")]
#[order_by("PROJECT_TO_PAPER_FK")]
struct Memberships {
    source_fks: String,
}

#[derive(Select)]
#[table("PROJECT")]
#[columns("SHARE_ID")]
struct ShareIdOf {
    project_fk: i64,
}

#[derive(Select)]
#[table("PROJECT")]
#[columns("PROJECT_FK")]
#[filter("STATUS != 'deleted'")]
struct LiveSharing<'a> {
    share_id: &'a str,
}

/// A row for an existing project only.
#[derive(Select)]
#[table("PROJECT")]
#[columns(
    "(SELECT COUNT(*) FROM PROJECT_TO_PAPER p2p \
      JOIN PAPER_ROOTS r ON r.SOURCE_FK = p2p.SOURCE_FK \
      WHERE p2p.PROJECT_FK = PROJECT.PROJECT_FK AND r.STATUS = 'active')"
)]
struct ActivePapers {
    project_fk: i64,
}

#[derive(Insert)]
#[table("PROJECT")]
struct NewProject<'a> {
    name: &'a str,
    description: &'a str,
    color: Option<i32>,
    status: EnumSql<Status>,
    created_at: &'a str,
    updated_at: &'a str,
    archived_at: Option<&'a str>,
}

#[derive(Select)]
#[table("PROJECT_TO_PAPER")]
#[columns("SOURCE_FK")]
struct Members {
    project_fk: i64,
}

#[derive(Insert)]
#[table("PROJECT_TO_PAPER")]
#[or_ignore]
struct NewMember {
    project_fk: i64,
    source_fk: i64,
}

#[derive(Update)]
#[table("PROJECT")]
#[filter("SHARE_ID IS NULL")]
struct NewShareId<'a> {
    #[key]
    project_fk: i64,
    share_id: &'a str,
}

/// By the trashed projects that hold it, or by the live ones.
#[derive(Update)]
#[table("PROJECT")]
#[set("SHARE_ID", "NULL")]
#[filter("(STATUS = 'deleted') = :trashed")]
struct ReleasedShareId<'a> {
    #[key]
    share_id: &'a str,
    trashed: bool,
}

#[derive(Update)]
#[table("PROJECT")]
struct ChangedProject<'a> {
    #[key]
    project_fk: i64,
    name: &'a str,
    description: &'a str,
    color: Option<i32>,
    status: EnumSql<Status>,
    updated_at: String,
    archived_at: Option<String>,
}

#[derive(Delete)]
#[table("PROJECT_TO_PAPER")]
#[filter("PROJECT_FK IN (SELECT value FROM json_each(:project_fks))")]
#[filter("SOURCE_FK IN (SELECT value FROM json_each(:source_fks))")]
pub(super) struct RemovedMembers {
    pub project_fks: String,
    pub source_fks: String,
}

#[derive(Delete)]
#[table("PROJECT_TO_PAPER")]
struct ClearedMembers {
    project_fk: i64,
}

#[derive(Delete)]
#[table("PROJECT_TO_TAG")]
struct ClearedTags {
    project_fk: i64,
}

#[derive(Update)]
#[table("NOTE")]
#[set("PROJECT_FK", "NULL")]
struct ReleasedNotes {
    #[key]
    project_fk: i64,
}

#[derive(Update)]
#[table("ANNOTATION")]
#[set("PROJECT_FK", "NULL")]
struct ReleasedAnnotations {
    #[key]
    project_fk: i64,
}

#[derive(Delete)]
#[table("PROJECT")]
struct DeletedProject {
    project_fk: i64,
}

/// Set SHARE_ID to `candidate` only if the row has none, then return the stored
/// value (existing wins over the candidate). `None` if the project is absent.
pub fn ensure_share_id(
    conn: &Connection,
    project_fk: i64,
    candidate: &str,
) -> Result<Option<String>> {
    NewShareId {
        project_fk,
        share_id: candidate,
    }
    .execute(conn)?;
    ShareIdOf { project_fk }.scalar(conn)
}

/// PROJECT_FK of the live (non-trashed) project claiming this SHARE_ID.
pub fn find_by_share_id(conn: &Connection, share_id: &str) -> Result<Option<i64>> {
    LiveSharing { share_id }.scalar(conn)
}

/// Check if another non-trashed project (not project_fk) has claimed this SHARE_ID
/// (mirrors idx_project_share_id_unique's WHERE STATUS != 'deleted' predicate).
pub fn share_id_claimed_by_other(
    conn: &Connection,
    project_fk: i64,
    share_id: &str,
) -> Result<bool> {
    let holders = LiveSharing { share_id }.scalars::<i64>(conn)?;
    Ok(holders.into_iter().any(|fk| fk != project_fk))
}

/// Clear SHARE_ID from any live (non-trashed) holder of this share_id.
pub fn release_share_id(conn: &Connection, share_id: &str) -> Result<usize> {
    let trashed = false;
    ReleasedShareId { share_id, trashed }.execute(conn)
}

/// Clear SHARE_ID from any trashed (STATUS = 'deleted') holder of this share_id.
pub fn release_share_id_from_deleted(conn: &Connection, share_id: &str) -> Result<usize> {
    let trashed = true;
    ReleasedShareId { share_id, trashed }.execute(conn)
}

/// Active-paper membership in PROJECT_TO_PAPER_FK (insertion) order;
/// soft-deleted roots are excluded.
fn load_source_fks(conn: &Connection, project_fk: i64) -> Result<Vec<i64>> {
    Ok(source_fks_by_project(conn, &[project_fk])?
        .remove(&project_fk)
        .unwrap_or_default())
}

/// Batched [`load_source_fks`]: PROJECT_FK → active-membership SOURCE_FKs (in
/// PROJECT_TO_PAPER_FK order) for a set of projects in one query, so
/// list paths are not a membership query per project. Projects with no active
/// papers are simply absent.
pub fn source_fks_by_project(
    conn: &Connection,
    project_fks: &[i64],
) -> Result<HashMap<i64, Vec<i64>>> {
    let project_fks = list_to_sql(project_fks);
    Ok(grouped(ActiveMembers { project_fks }.rows(conn)?))
}

/// The second values by their first, in order.
fn grouped(pairs: Vec<(i64, i64)>) -> HashMap<i64, Vec<i64>> {
    let mut by_key: HashMap<i64, Vec<i64>> = HashMap::new();
    for (key, value) in pairs {
        by_key.entry(key).or_default().push(value);
    }
    by_key
}

/// Bare existence probe, any status (mirrors `get_project`'s unfiltered row
/// lookup) — the narrow form for guard sites that discard the row.
pub fn project_exists(conn: &Connection, project_fk: i64) -> Result<bool> {
    let row = ShareIdOf { project_fk }.scalar::<Option<String>>(conn)?;
    Ok(row.is_some())
}

/// Active-membership count for one project (same PAPER_ROOTS `active` join as
/// [`source_fks_by_project`]), `None` when the project is absent — the narrow
/// form of `get_project(..).source_fks.len()`.
pub fn active_paper_count(conn: &Connection, project_fk: i64) -> Result<Option<usize>> {
    let count = ActivePapers { project_fk }.scalar::<i64>(conn)?;
    Ok(count.map(|n| n as usize))
}

/// Full project row. `load_sources = false` leaves `source_fks` empty for the
/// caller to fill via the bulk loader.
pub fn get_project(
    conn: &Connection,
    project_fk: i64,
    load_sources: bool,
) -> Result<Option<ProjectDetails>> {
    let Some(mut proj) = (ProjectById { project_fk }).row(conn)? else {
        return Ok(None);
    };
    if load_sources {
        proj.source_fks = load_source_fks(conn, project_fk)?;
    }
    Ok(Some(proj))
}

/// List the projects `matching` selects. `load_sources = true` batches every
/// project's membership into one query (no N+1); `false` skips it.
pub fn list_projects(
    conn: &Connection,
    matching: &Projects,
    load_sources: bool,
) -> Result<Vec<ProjectDetails>> {
    let mut out = matching.rows(conn)?;

    if load_sources {
        let ids: Vec<i64> = out.iter().filter_map(|p| p.id).collect();
        let mut by_project = source_fks_by_project(conn, &ids)?;
        for p in &mut out {
            p.source_fks =
                p.id.and_then(|id| by_project.remove(&id))
                    .unwrap_or_default();
        }
    }
    Ok(out)
}

// ── Writes ────────────────────────────────────────────────────────────────────

/// Insert a new PROJECT row (CREATED_AT = UPDATED_AT = now). Returns PROJECT_FK.
/// Membership is NOT written here — the caller composes `save_source_fks` next.
pub fn insert_project(
    conn: &Connection,
    name: &str,
    description: &str,
    color: Option<i32>,
    status: Status,
    archived_at: Option<NaiveDateTime>,
) -> Result<i64> {
    let now = timestamp_to_sql(Utc::now().naive_utc());
    NewProject {
        name,
        description,
        color,
        status: EnumSql(status),
        created_at: &now,
        updated_at: &now,
        archived_at: archived_at.map(timestamp_to_sql).as_deref(),
    }
    .execute(conn)?;
    Ok(conn.last_insert_rowid())
}

/// Fields-only UPDATE (NAME/DESCRIPTION/COLOR/STATUS/ARCHIVED_AT + UPDATED_AT).
/// NON-NEGOTIABLE: membership is deliberately NOT rewritten, so a stale
/// in-memory member list can't clobber rows other requests wrote. Returns false
/// if no row matched. Covers delete/archive/restore.
pub fn update_project_fields(
    conn: &Connection,
    project_fk: i64,
    name: &str,
    description: &str,
    color: Option<i32>,
    status: Status,
    archived_at: Option<NaiveDateTime>,
) -> Result<bool> {
    let changed = ChangedProject {
        project_fk,
        name,
        description,
        color,
        status: EnumSql(status),
        updated_at: timestamp_to_sql(Utc::now().naive_utc()),
        archived_at: archived_at.map(timestamp_to_sql),
    };
    Ok(changed.execute(conn)? > 0)
}

/// Full membership replace, diffed against current rows so a retained paper's
/// PAPER_TO_READING cascade never fires (not a blanket delete-then-reinsert).
pub fn save_source_fks(tx: &Transaction, project_fk: i64, source_fks: &[i64]) -> Result<()> {
    let existing = Members { project_fk }.scalars::<i64>(tx)?;
    let existing: std::collections::HashSet<i64> = existing.into_iter().collect();
    let incoming: std::collections::HashSet<i64> = source_fks.iter().copied().collect();

    let to_remove: Vec<i64> = existing.difference(&incoming).copied().collect();
    remove_papers(tx, project_fk, &to_remove)?;
    let to_add: Vec<i64> = source_fks
        .iter()
        .copied()
        .filter(|s| !existing.contains(s))
        .collect();
    add_papers(tx, project_fk, &to_add)
}

/// Incremental add — INSERT OR IGNORE per row (idx_project_to_paper_unique makes
/// dupes a no-op).
pub fn add_papers(conn: &Connection, project_fk: i64, source_fks: &[i64]) -> Result<()> {
    for &source_fk in source_fks {
        NewMember {
            project_fk,
            source_fk,
        }
        .execute(conn)?;
    }
    Ok(())
}

/// Incremental remove.
pub fn remove_papers(conn: &Connection, project_fk: i64, source_fks: &[i64]) -> Result<()> {
    RemovedMembers {
        project_fks: list_to_sql(&[project_fk]),
        source_fks: list_to_sql(source_fks),
    }
    .execute(conn)?;
    Ok(())
}

/// Set membership to exactly `source_fks` (dedup), atomically. Order is only
/// honored for newly-added papers; reordering existing members is a no-op.
pub fn replace_papers(conn: &mut Connection, project_fk: i64, source_fks: &[i64]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    let deduped: Vec<i64> = source_fks
        .iter()
        .copied()
        .filter(|s| seen.insert(*s))
        .collect();
    transaction(conn, |tx| save_source_fks(tx, project_fk, &deduped))
}

/// PROJECT_FKs of every project containing this paper — any status, unfiltered.
pub fn get_paper_project_fks(conn: &Connection, source_fk: i64) -> Result<Vec<i64>> {
    Ok(project_fks_by_source_fk(conn, &[source_fk])?
        .remove(&source_fk)
        .unwrap_or_default())
}

/// Batched [`get_paper_project_fks`]: SOURCE_FK → PROJECT_FKs (any status, in
/// PROJECT_TO_PAPER_FK order) for a set of papers in one query, so
/// trash listing is not a membership query per paper. Papers in no project are
/// simply absent.
pub fn project_fks_by_source_fk(
    conn: &Connection,
    source_fks: &[i64],
) -> Result<HashMap<i64, Vec<i64>>> {
    let source_fks = list_to_sql(source_fks);
    Ok(grouped(Memberships { source_fks }.rows(conn)?))
}

/// Remove a paper from every project (select-then-delete, transactional);
/// returns the FKs it was removed from.
pub fn remove_paper_from_all_projects(conn: &mut Connection, source_fk: i64) -> Result<Vec<i64>> {
    transaction(conn, |tx| {
        let fks = get_paper_project_fks(tx, source_fk)?;
        RemovedMembers {
            project_fks: list_to_sql(&fks),
            source_fks: list_to_sql(&[source_fk]),
        }
        .execute(tx)?;
        Ok(fks)
    })
}

/// Permanently remove a project + associations in ONE transaction. NULLs
/// NOTE/ANNOTATION.PROJECT_FK instead of deleting them; orphan TAG rows stay
/// (ADR-0009). No-ops if the project is absent.
pub fn hard_delete_project(conn: &mut Connection, project_fk: i64) -> Result<()> {
    transaction(conn, |tx| {
        ClearedMembers { project_fk }.execute(tx)?;
        ClearedTags { project_fk }.execute(tx)?;
        ReleasedNotes { project_fk }.execute(tx)?;
        ReleasedAnnotations { project_fk }.execute(tx)?;
        DeletedProject { project_fk }.execute(tx)?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{self, db};

    fn seed(conn: &Connection) {
        conn.execute_batch(
            "INSERT INTO PROJECT (PROJECT_FK, NAME, DESCRIPTION, COLOR, STATUS, CREATED_AT, UPDATED_AT)
                 VALUES (1, 'My Proj', 'desc', 255, 'active', '2024-01-01T10:00:00', '2024-01-02T11:00:00');
             INSERT INTO PROJECT (PROJECT_FK, NAME, STATUS, CREATED_AT, UPDATED_AT)
                 VALUES (2, 'Archived', 'archived', '2024-01-01T10:00:00', '2024-01-02T11:00:00');
             INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID, STATUS) VALUES
                 (10, 'arxiv:1', 'active'), (11, 'arxiv:2', 'deleted'), (12, 'arxiv:3', 'active');
             -- inserted out of FK order to prove ORDER BY PROJECT_TO_PAPER_FK, with one deleted root
             INSERT INTO PROJECT_TO_PAPER (PROJECT_TO_PAPER_FK, PROJECT_FK, SOURCE_FK) VALUES
                 (100, 1, 12), (101, 1, 11), (102, 1, 10);",
        )
        .unwrap();
    }

    #[test]
    fn get_project_loads_row_and_active_membership_in_order() {
        let conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        seed(&conn);

        let p = get_project(&conn, 1, true)
            .unwrap()
            .expect("project exists");
        assert_eq!(p.id, Some(1));
        assert_eq!(p.name, "My Proj");
        assert_eq!(p.description, "desc");
        assert_eq!(p.color, Some(255));
        assert_eq!(p.status, Status::Active);
        assert!(p.archived_at.is_none());
        assert!(p.created_at.is_some());
        // sfk 11 dropped (deleted root); ordered by PROJECT_TO_PAPER_FK: 100->12, 102->10
        assert_eq!(p.source_fks, vec![12, 10]);

        assert!(get_project(&conn, 999, true).unwrap().is_none());
    }

    #[test]
    fn list_projects_honors_predicate() {
        let conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        seed(&conn);

        let all = list_projects(&conn, &Projects::default(), true).unwrap();
        assert_eq!(all.len(), 2);

        // load_sources=false skips the membership query (source_fks stay empty).
        let lite = list_projects(&conn, &Projects::default(), false).unwrap();
        assert!(lite.iter().all(|p| p.source_fks.is_empty()));

        let active = list_projects(
            &conn,
            &Projects {
                status: Some(Status::Active),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, Some(1));
        assert_eq!(active[0].source_fks, vec![12, 10]);
    }

    #[test]
    fn insert_update_membership_and_hard_delete() {
        let mut conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID, STATUS) VALUES
                 (10, 'arxiv:1', 'active'), (11, 'arxiv:2', 'active');
             INSERT INTO TAG (TAG_FK, TAG) VALUES (5, 't');",
        )
        .unwrap();

        // insert → re-read confirms the row landed.
        let id = insert_project(&conn, "P", "d", Some(0x00ff00), Status::Active, None).unwrap();
        let p = get_project(&conn, id, true).unwrap().unwrap();
        assert_eq!(p.name, "P");
        assert_eq!(p.color, Some(0x00ff00));
        assert_eq!(p.status, Status::Active);
        assert_eq!(
            p.created_at, p.updated_at,
            "insert stamps both timestamps to now"
        );

        // membership via add/replace.
        add_papers(&conn, id, &[10, 11]).unwrap();
        assert_eq!(
            get_project(&conn, id, true).unwrap().unwrap().source_fks,
            vec![10, 11]
        );
        // same set as existing {10, 11} (dedup applies) — reorder is a no-op.
        replace_papers(&mut conn, id, &[11, 11, 10]).unwrap();
        assert_eq!(
            get_project(&conn, id, true).unwrap().unwrap().source_fks,
            vec![10, 11]
        );
        remove_papers(&conn, id, &[11]).unwrap();
        assert_eq!(
            get_project(&conn, id, true).unwrap().unwrap().source_fks,
            vec![10]
        );

        // fields-only update must NOT touch membership.
        assert!(
            update_project_fields(&conn, id, "P2", "d2", None, Status::Archived, None).unwrap()
        );
        let p = get_project(&conn, id, true).unwrap().unwrap();
        assert_eq!(p.name, "P2");
        assert_eq!(p.status, Status::Archived);
        assert_eq!(
            p.source_fks,
            vec![10],
            "fields-only update left membership intact"
        );
        assert!(!update_project_fields(&conn, 999, "x", "", None, Status::Active, None).unwrap());

        // a note + tag link, then hard_delete: project gone, note kept but unscoped.
        conn.execute(
            "INSERT INTO NOTE (SOURCE_FK, PROJECT_FK, TITLE, NOTE, CREATED_AT, UPDATED_AT) \
             VALUES (10, ?1, 't', 'c', '2024-01-01T00:00:00', '2024-01-01T00:00:00')",
            [id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT_TO_TAG (PROJECT_TO_TAG_FK, PROJECT_FK, TAG_FK) VALUES (1, ?1, 5)",
            [id],
        )
        .unwrap();
        // a project-scoped annotation (FK to PROJECT) must not block hard_delete.
        conn.execute(
            "INSERT INTO ANNOTATION (SOURCE_FK, PROJECT_FK, ANCHOR) VALUES (10, ?1, '{}')",
            [id],
        )
        .unwrap();
        assert_eq!(get_paper_project_fks(&conn, 10).unwrap(), vec![id]);

        hard_delete_project(&mut conn, id).unwrap();
        assert!(get_project(&conn, id, true).unwrap().is_none());
        assert!(get_paper_project_fks(&conn, 10).unwrap().is_empty());
        let note_proj: Option<i64> = conn
            .query_row(
                "SELECT PROJECT_FK FROM NOTE WHERE SOURCE_FK = 10",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(note_proj, None, "note kept, PROJECT_FK NULLed (ADR-0009)");
        let ann_proj: Option<i64> = conn
            .query_row(
                "SELECT PROJECT_FK FROM ANNOTATION WHERE SOURCE_FK = 10",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ann_proj, None, "annotation kept, PROJECT_FK NULLed");
        let tag_links: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM PROJECT_TO_TAG WHERE PROJECT_FK = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tag_links, 0, "hard_delete removed PROJECT_TO_TAG links");
    }

    #[test]
    fn remove_paper_from_all_projects_clears_membership_and_returns_fks() {
        let mut conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID, STATUS) VALUES
                 (10, 'arxiv:1', 'active'), (20, 'arxiv:2', 'active');
             INSERT INTO PROJECT (PROJECT_FK, NAME, STATUS, CREATED_AT, UPDATED_AT) VALUES
                 (1, 'A', 'active', '2024-01-01T00:00:00', '2024-01-01T00:00:00'),
                 (2, 'B', 'active', '2024-01-01T00:00:00', '2024-01-01T00:00:00');",
        )
        .unwrap();
        add_papers(&conn, 1, &[10, 20]).unwrap();
        add_papers(&conn, 2, &[10]).unwrap();

        // paper 10 is in projects 1 and 2; removal returns both, transactionally.
        let mut fks = remove_paper_from_all_projects(&mut conn, 10).unwrap();
        fks.sort();
        assert_eq!(fks, vec![1, 2]);
        assert!(get_paper_project_fks(&conn, 10).unwrap().is_empty());
        // unrelated paper 20 (in project 1) survives.
        assert_eq!(get_paper_project_fks(&conn, 20).unwrap(), vec![1]);
        // empty case: a paper in no project returns [] without error.
        assert!(remove_paper_from_all_projects(&mut conn, 999)
            .unwrap()
            .is_empty());
    }

    fn seed_reading_list_project(conn: &Connection) {
        conn.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID, STATUS) VALUES (10, 'arxiv:1', 'active');
             INSERT INTO PROJECT (PROJECT_FK, NAME, IS_READING_LIST, STATUS, CREATED_AT, UPDATED_AT) VALUES
                 (1, 'RL', 1, 'active', '2024-01-01T00:00:00', '2024-01-01T00:00:00');",
        )
        .unwrap();
    }

    #[test]
    fn remove_papers_clears_reading_status_and_readd_does_not_resurrect_it() {
        use crate::storage::queries::reading_list::{
            get_reading_status, set_reading_status, ReadingStatus,
        };

        let conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        seed_reading_list_project(&conn);

        add_papers(&conn, 1, &[10]).unwrap();
        set_reading_status(&conn, 1, 10, ReadingStatus::Read).unwrap();
        assert_eq!(
            get_reading_status(&conn, 1, 10).unwrap(),
            ReadingStatus::Read
        );

        // removing the paper from the project cascades to drop its reading row.
        remove_papers(&conn, 1, &[10]).unwrap();
        assert_eq!(
            get_reading_status(&conn, 1, 10).unwrap(),
            ReadingStatus::Unread
        );

        // re-adding it starts fresh — the cascade left nothing to resurrect.
        add_papers(&conn, 1, &[10]).unwrap();
        assert_eq!(
            get_reading_status(&conn, 1, 10).unwrap(),
            ReadingStatus::Unread
        );
    }

    #[test]
    fn remove_paper_from_all_projects_clears_reading_status() {
        use crate::storage::queries::reading_list::{
            get_reading_status, set_reading_status, ReadingStatus,
        };

        let mut conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        seed_reading_list_project(&conn);

        add_papers(&conn, 1, &[10]).unwrap();
        set_reading_status(&conn, 1, 10, ReadingStatus::Reading).unwrap();

        remove_paper_from_all_projects(&mut conn, 10).unwrap();
        assert_eq!(
            get_reading_status(&conn, 1, 10).unwrap(),
            ReadingStatus::Unread
        );
    }

    /// A retained paper must keep its row (and reading status) — CASCADE fires
    /// per-statement, so even a same-set reinsert would otherwise wipe it.
    #[test]
    fn replace_papers_retains_untouched_papers_reading_status() {
        use crate::storage::queries::reading_list::{
            get_reading_status, set_reading_status, ReadingStatus,
        };

        let mut conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        seed_reading_list_project(&conn);

        add_papers(&conn, 1, &[10]).unwrap();
        set_reading_status(&conn, 1, 10, ReadingStatus::Read).unwrap();

        // paper 10 stays in the list — nothing "removed" from the caller's POV.
        replace_papers(&mut conn, 1, &[10]).unwrap();

        assert_eq!(get_paper_project_fks(&conn, 10).unwrap(), vec![1]);
        assert_eq!(
            get_reading_status(&conn, 1, 10).unwrap(),
            ReadingStatus::Read
        );
    }

    #[test]
    fn save_source_fks_partial_removal_only_touches_removed_paper() {
        use crate::storage::queries::reading_list::{
            get_reading_status, set_reading_status, ReadingStatus,
        };

        let mut conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID, STATUS) VALUES
                 (10, 'arxiv:1', 'active'), (11, 'arxiv:2', 'active'), (12, 'arxiv:3', 'active');
             INSERT INTO PROJECT (PROJECT_FK, NAME, IS_READING_LIST, STATUS, CREATED_AT, UPDATED_AT) VALUES
                 (1, 'RL', 1, 'active', '2024-01-01T00:00:00', '2024-01-01T00:00:00');",
        )
        .unwrap();

        add_papers(&conn, 1, &[10, 11]).unwrap();
        set_reading_status(&conn, 1, 10, ReadingStatus::Read).unwrap();
        set_reading_status(&conn, 1, 11, ReadingStatus::Reading).unwrap();

        // no-op save (same set): reading status for both survives.
        replace_papers(&mut conn, 1, &[10, 11]).unwrap();
        assert_eq!(
            get_reading_status(&conn, 1, 10).unwrap(),
            ReadingStatus::Read
        );
        assert_eq!(
            get_reading_status(&conn, 1, 11).unwrap(),
            ReadingStatus::Reading
        );

        // partial removal: 11 drops out, 12 is new, 10 stays untouched.
        replace_papers(&mut conn, 1, &[10, 12]).unwrap();
        assert_eq!(
            get_project(&conn, 1, true).unwrap().unwrap().source_fks,
            vec![10, 12]
        );
        // 10 kept its row and reading status — not wiped by an incidental reinsert.
        assert_eq!(
            get_reading_status(&conn, 1, 10).unwrap(),
            ReadingStatus::Read
        );
        // 11 was genuinely removed: membership gone and its reading row cascaded away.
        assert!(get_paper_project_fks(&conn, 11).unwrap().is_empty());
        assert_eq!(
            get_reading_status(&conn, 1, 11).unwrap(),
            ReadingStatus::Unread
        );
        // 12 is new, starts unread.
        assert_eq!(
            get_reading_status(&conn, 1, 12).unwrap(),
            ReadingStatus::Unread
        );
    }

    #[test]
    fn project_fks_by_source_fk_batches_any_status_in_insertion_order() {
        let conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID, STATUS) VALUES
                 (10, 'arxiv:1', 'active'), (11, 'arxiv:2', 'active'), (12, 'arxiv:3', 'active');",
        )
        .unwrap();
        let a = insert_project(&conn, "A", "d", None, Status::Active, None).unwrap();
        let b = insert_project(&conn, "B", "d", None, Status::Deleted, None).unwrap();
        add_papers(&conn, a, &[10, 11]).unwrap();
        add_papers(&conn, b, &[11]).unwrap();

        let by_paper = project_fks_by_source_fk(&conn, &[10, 11, 12, 999]).unwrap();
        assert_eq!(by_paper[&10], vec![a]);
        // Any status (deleted project b included), PROJECT_TO_PAPER_FK order.
        assert_eq!(by_paper[&11], vec![a, b]);
        assert!(!by_paper.contains_key(&12));
        assert!(!by_paper.contains_key(&999));
        assert!(project_fks_by_source_fk(&conn, &[]).unwrap().is_empty());
    }

    #[test]
    fn ensure_share_id_idempotent_first_candidate_wins() {
        let conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();

        let id = insert_project(&conn, "P", "d", None, Status::Active, None).unwrap();

        // First call with "first_id" sets SHARE_ID.
        let result1 = ensure_share_id(&conn, id, "first_id").unwrap();
        assert_eq!(result1, Some("first_id".to_string()));

        // Second call with "second_id" sees existing SHARE_ID and returns it unchanged.
        let result2 = ensure_share_id(&conn, id, "second_id").unwrap();
        assert_eq!(result2, Some("first_id".to_string()));

        // Verify the project has the first candidate.
        let p = get_project(&conn, id, false).unwrap().unwrap();
        assert_eq!(p.share_id, Some("first_id".to_string()));
    }
}
