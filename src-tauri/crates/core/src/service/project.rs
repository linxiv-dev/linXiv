//! project service — thin orchestration over `storage::queries::{project,tag,paper}`.
//! DB-touching fns take `conn` first.
//!
//! `update` is intentionally NON-atomic: tag sync and the field UPDATE are separate
//! transactions, so a failure between them leaves tags changed and fields not.

use std::collections::HashSet;

use rusqlite::Connection;

use crate::error::{CoreError, Result};
use crate::models::{ProjectDetails, ProjectIn, Status};
pub use crate::storage::queries::project::{
    hard_delete_project as hard_delete, remove_paper_from_all_projects, ChangedProject,
    LiveSharing, ProjectById, Projects, ReleasedShareId,
};
use crate::storage::queries::{paper as paperq, project as pq, tag as tq};
pub use crate::storage::query::DbCommand;
use crate::storage::query::DbStatement;

// ── Tag helpers ─────────────────────────────────────────────────────────────

/// Diff-based tag sync: remove dropped, add new. Each storage call is its own
/// transaction — a failure between them is partial.
fn sync_tags(conn: &mut Connection, project_id: i64, new_tags: &[String]) -> Result<()> {
    let normalized = tq::normalize_tags(new_tags);
    let current = tq::get_project_tags(conn, project_id)?;
    let new_lower: HashSet<String> = normalized.iter().map(|t| t.to_lowercase()).collect();
    let cur_lower: HashSet<String> = current.iter().map(|t| t.to_lowercase()).collect();
    let to_remove: Vec<String> = current
        .iter()
        .filter(|t| !new_lower.contains(&t.to_lowercase()))
        .cloned()
        .collect();
    let to_add: Vec<String> = normalized
        .iter()
        .filter(|t| !cur_lower.contains(&t.to_lowercase()))
        .cloned()
        .collect();
    if !to_remove.is_empty() {
        tq::remove_project_tags(conn, project_id, &to_remove)?;
    }
    if !to_add.is_empty() {
        tq::add_project_tags(conn, project_id, &to_add)?;
    }
    Ok(())
}

// ── Reads + tag/share-id writes ─────────────────────────────────────────────

/// `get` by bare project_fk where absence is `CoreError::ProjectNotFound` —
/// route 404, CLI exit 1, MCP tool error all word it identically.
pub fn get_required(conn: &Connection, project_fk: i64) -> Result<ProjectDetails> {
    ProjectById { project_fk }
        .row(conn)?
        .ok_or(CoreError::ProjectNotFound(project_fk))
}

/// Existence-only [`get_required`] (same any-status semantics and
/// `ProjectNotFound` wording) for guard sites that discard the row.
pub fn require(conn: &Connection, project_fk: i64) -> Result<()> {
    status(conn, project_fk).map(drop)
}

fn status(conn: &Connection, project_fk: i64) -> Result<Status> {
    let status = pq::StatusOf { project_fk }.scalar(conn)?;
    status.ok_or(CoreError::ProjectNotFound(project_fk))
}

/// Link `tags` to a project, creating any that don't exist yet. Guards existence
/// first so CLI and MCP stop each doing it by hand. Returns the resulting tags.
pub fn add_project_tags(
    conn: &mut Connection,
    project_fk: i64,
    tags: &[String],
) -> Result<Vec<String>> {
    require(conn, project_fk)?;
    tq::add_project_tags(conn, project_fk, tags)
}

/// Unlink `tags` from a project (the TAG rows themselves survive). Returns the
/// remaining tags. Symmetric with [`add_project_tags`].
pub fn remove_project_tags(
    conn: &mut Connection,
    project_fk: i64,
    tags: &[String],
) -> Result<Vec<String>> {
    require(conn, project_fk)?;
    tq::remove_project_tags(conn, project_fk, tags)
}

/// Persisted share identity: generate + store a uuid v4 on first call, return the
/// existing one afterwards. Errors if the project is absent or trashed.
pub fn ensure_share_id(conn: &Connection, project_fk: i64) -> Result<String> {
    ensure_membership_writable(conn, project_fk)?;
    let candidate = uuid::Uuid::new_v4().to_string();
    pq::ensure_share_id(conn, project_fk, &candidate)
}

/// Adopt share_id for this project; errors if another live project claims it.
pub fn adopt_share_id(conn: &Connection, project_fk: i64, share_id: &str) -> Result<()> {
    let trashed = true;
    pq::ReleasedShareId { share_id, trashed }.execute(conn)?;
    if pq::share_id_claimed_by_other(conn, project_fk, share_id)? {
        return Err(CoreError::ProjectImport(format!(
            "share id {share_id} already claimed by another live project"
        )));
    }
    let stored = pq::ensure_share_id(conn, project_fk, share_id)?;
    if stored != share_id {
        tracing::warn!(
            "adopt_share_id: project {project_fk} already has SHARE_ID {stored}; archive share id {share_id} not adopted"
        );
    }
    Ok(())
}

// ── Create (insert, then tags) ──────────────────────────────────────────────────

pub(crate) fn clean_name(name: &str) -> Result<&str> {
    match name.trim() {
        "" => Err(CoreError::Validation("name cannot be blank".into())),
        name => Ok(name),
    }
}

/// Insert a new project, then link its tags.
pub fn create(conn: &mut Connection, project: &ProjectIn) -> Result<i64> {
    let name = clean_name(&project.name)?.to_string();
    let new = ProjectIn {
        name,
        ..project.clone()
    };
    new.execute(conn)?;
    let id = conn.last_insert_rowid();
    if !project.tags.is_empty() {
        tq::add_project_tags(conn, id, &project.tags)?;
    }
    Ok(id)
}

// ── Update (partial; UNSET colour sentinel; NON-atomic by design) ───────────────

/// Partial update. `ProjectNotFound` if absent, `ProjectDeleted` if soft-deleted and
/// the update is not a restore.
/// Intentionally NON-atomic (do NOT make atomic) — see the module header.
pub fn update(
    conn: &mut Connection,
    upd: &ChangedProject,
    project_tags: Option<&[String]>,
) -> Result<()> {
    let name = upd.name.map(clean_name).transpose()?;
    let current = status(conn, upd.project_fk)?;
    if upd.status != Some(Status::Active) {
        not_deleted(current)?;
    }
    if let Some(tags) = project_tags {
        // Separate transaction; UPDATED_AT below reflects the tag change.
        sync_tags(conn, upd.project_fk, tags)?;
    }
    let changed = ChangedProject {
        name,
        status: upd.status.filter(|s| *s != current),
        ..*upd
    };
    if changed.name.is_some()
        || changed.description.is_some()
        || changed.recolored
        || changed.status.is_some()
        || project_tags.is_some()
    {
        changed.execute(conn)?;
    }
    Ok(())
}

// ── Membership seam ─────────────────────────────────────────────────────────────

/// Guards only (existence + not-deleted), no write.
pub fn ensure_membership_writable(conn: &Connection, project_fk: i64) -> Result<()> {
    not_deleted(status(conn, project_fk)?)
}

fn not_deleted(status: Status) -> Result<()> {
    if status == Status::Deleted {
        let why = "cannot update a deleted project".into();
        return Err(CoreError::ProjectDeleted(why));
    }
    Ok(())
}

/// Paper ids → SOURCE_FKs. Ids are stripped and deduped. Returns (fks in
/// first-seen order, unresolved ids verbatim); trashed papers resolve.
fn resolve_source_ids(conn: &Connection, source_ids: &[String]) -> Result<(Vec<i64>, Vec<String>)> {
    let mut seen = HashSet::new();
    let deduped: Vec<(&str, &String)> = source_ids
        .iter()
        .filter_map(|sid| {
            let stripped = sid.trim();
            seen.insert(stripped.to_string()).then_some((stripped, sid))
        })
        .collect();
    let stripped: Vec<&str> = deduped.iter().map(|(s, _)| *s).collect();
    let by_id = paperq::FksOfIds {
        source_ids: &stripped,
        trashed: true,
    };
    let by_id: std::collections::HashMap<_, _> = by_id.rows(conn)?.into_iter().collect();
    let mut fks = Vec::new();
    let mut failed = Vec::new();
    for (stripped, sid) in deduped {
        match by_id.get(stripped) {
            Some(fk) => fks.push(*fk),
            None => failed.push(sid.clone()),
        }
    }
    Ok((fks, failed))
}

/// Add by paper id (per-row inserts; never a full rewrite). Unresolved ids are
/// returned verbatim while the rest are still added; membership guards apply.
pub fn add_papers(
    conn: &Connection,
    project_fk: i64,
    source_ids: &[String],
) -> Result<Vec<String>> {
    resolved(conn, project_fk, source_ids, |fks| {
        pq::add_papers(conn, project_fk, fks)
    })
}

/// Same contract as `add_papers`, per-row deletes.
pub fn remove_papers(
    conn: &Connection,
    project_fk: i64,
    source_ids: &[String],
) -> Result<Vec<String>> {
    resolved(conn, project_fk, source_ids, |fks| {
        let removed = pq::RemovedMembers {
            project_fks: &[project_fk],
            source_fks: fks,
        };
        removed.execute(conn).map(drop)
    })
}

/// Membership guard, then `act` on the ids that resolve (if any); the rest back.
fn resolved(
    conn: &Connection,
    project_fk: i64,
    source_ids: &[String],
    act: impl FnOnce(&[i64]) -> Result<()>,
) -> Result<Vec<String>> {
    ensure_membership_writable(conn, project_fk)?;
    let (fks, failed) = resolve_source_ids(conn, source_ids)?;
    if !fks.is_empty() {
        act(&fks)?;
    }
    Ok(failed)
}

/// Receipt for the single-paper membership ops — one shape for all three
/// surfaces (`ok` + ids + the project's post-op paper count).
#[derive(Debug, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct PaperMembershipReceipt {
    pub ok: bool,
    pub project_id: i64,
    pub paper_id: String,
    pub paper_count: usize,
}

/// Add or remove (`op`) one paper, returning the shared receipt. An id that
/// resolves to no paper root is `PaperNotFound`.
pub fn membership_receipt(
    conn: &Connection,
    project_fk: i64,
    source_id: &str,
    op: fn(&Connection, i64, &[String]) -> Result<Vec<String>>,
) -> Result<PaperMembershipReceipt> {
    let source_id = &crate::service::paper::canonical_source_id(conn, source_id);
    let failed = op(conn, project_fk, &[source_id.to_string()])?;
    if !failed.is_empty() {
        return Err(CoreError::PaperNotFound(source_id.to_string()));
    }
    let paper_count = pq::active_paper_count(conn, project_fk)?;
    Ok(PaperMembershipReceipt {
        ok: true,
        project_id: project_fk,
        paper_id: source_id.to_string(),
        paper_count,
    })
}

/// Same write path as `add_papers`, but ids come from the import (not a user),
/// so an unresolved id is logged, not returned.
pub fn link_imported(conn: &Connection, project_fk: i64, source_ids: &[String]) -> Result<()> {
    let failed = add_papers(conn, project_fk, source_ids)?;
    if !failed.is_empty() {
        tracing::warn!(
            "link_imported: {} of {} imported id(s) did not resolve for project {}: {:?}",
            failed.len(),
            source_ids.len(),
            project_fk,
            &failed[..failed.len().min(5)],
        );
    }
    Ok(())
}

/// The projects a paper was removed from.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct RemovedFromProjects {
    pub ok: bool,
    pub removed_from_projects: Vec<i64>,
}

// ── Status transitions / trash ──────────────────────────────────────────────────

/// Guard for trash-only operations: the project must exist and be soft-deleted.
/// `restore`/`hard_delete` stay unguarded — `restore` also serves un-archive.
pub fn require_trashed(conn: &Connection, project_fk: i64) -> Result<()> {
    let Some(d) = ProjectById { project_fk }.row(conn)? else {
        return Err(CoreError::ProjectNotFound(project_fk));
    };
    if d.status != Status::Deleted {
        return Err(CoreError::BadRequest(format!(
            "Project {project_fk} is not in trash."
        )));
    }
    Ok(())
}

pub fn color_from_hex(hex: &str) -> Result<i32> {
    i32::from_str_radix(hex.trim_start_matches('#'), 16)
        .map_err(|e| CoreError::Internal(format!("bad colour hex {hex:?}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::project_ops::{
        ProjectArchive, ProjectDelete, ProjectGet, ProjectList, ProjectRestore,
    };
    use crate::service::trash::TrashedProjects;
    use crate::storage::{
        db::{ActiveStatus, ArchivedStatus, DeletedStatus, Now},
        query::DbStatement,
    };
    use crate::test_support::db;

    fn setup() -> Connection {
        let conn = db();
        conn.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID, STATUS) VALUES
                 (10, 'arxiv:1', 'active'),
                 (11, 'arxiv:2', 'active'),
                 (12, 'arxiv:3', 'deleted');",
        )
        .unwrap();
        conn
    }

    fn made(
        conn: &mut Connection,
        name: &str,
        source_fks: Vec<i64>,
        tags: Vec<&str>,
    ) -> Result<i64> {
        let new = ProjectIn {
            name: name.into(),
            description: "d".into(),
            color: Some(255),
            tags: tags.into_iter().map(String::from).collect(),
            now: Default::default(),
        };
        let id = create(conn, &new)?;
        pq::add_papers(conn, id, &source_fks)?;
        Ok(id)
    }

    #[test]
    fn create_inserts_fields_and_tags() {
        let mut conn = setup();
        let id = made(&mut conn, "Proj", vec![10, 11], vec!["RL", "Vision"]).unwrap();

        let got = get_required(&conn, id).unwrap();
        assert_eq!(got.name, "Proj");
        assert_eq!(got.color, Some(255));
        assert_eq!(got.source_fks, vec![10, 11]);
        assert_eq!(got.project_tags, vec!["RL", "Vision"]); // ORDER BY label
        assert_eq!(got.status, Status::Active);
    }

    #[test]
    fn membership_receipt_counts_and_pins_wire_shape() {
        let mut conn = setup();
        // fk 12 is a trashed root: linked but excluded from paper_count
        // (active-membership semantics, same as source_fks.len()).
        let id = made(&mut conn, "Proj", vec![10, 12], vec![]).unwrap();

        let receipt = membership_receipt(&conn, id, "arxiv:2", add_papers).unwrap();
        assert_eq!(
            serde_json::to_string(&receipt).unwrap(),
            format!(r#"{{"ok":true,"project_id":{id},"paper_id":"arxiv:2","paper_count":2}}"#)
        );
        let receipt = membership_receipt(&conn, id, "arxiv:2", remove_papers).unwrap();
        assert_eq!(receipt.paper_count, 1);
        // Unresolvable id → the typed miss, nothing changed.
        assert!(matches!(
            membership_receipt(&conn, id, "arxiv:ghost", add_papers).unwrap_err(),
            CoreError::PaperNotFound(sid) if sid == "arxiv:ghost"
        ));
    }

    #[test]
    fn require_matches_get_required_semantics() {
        let mut conn = setup();
        let id = made(&mut conn, "Proj", vec![], vec![]).unwrap();
        require(&conn, id).unwrap();
        // Any-status, like get_required: a trashed project still resolves.
        delete(&conn, id).unwrap();
        require(&conn, id).unwrap();
        assert!(matches!(
            require(&conn, 999).unwrap_err(),
            CoreError::ProjectNotFound(999)
        ));
    }

    #[test]
    fn create_reports_the_name_first_update_the_color() {
        use crate::service::project_ops::{create, update, ProjectCreate, ProjectUpdate};
        let mut conn = setup();
        let id = made(&mut conn, "Proj", vec![], vec![]).unwrap();
        let (name, color_hex) = (" ".to_string(), Some("#zz".to_string()));
        let made_err = create(
            &mut conn,
            &ProjectCreate {
                name: name.clone(),
                description: String::new(),
                color_hex: color_hex.clone(),
                project_tags: vec![],
            },
        )
        .unwrap_err();
        assert!(made_err.to_string().contains("name cannot be blank"));
        let updated_err = update(
            &mut conn,
            &ProjectUpdate {
                project_id: id,
                name: Some(name),
                description: None,
                color_hex,
                project_tags: None,
                status: None,
            },
        )
        .unwrap_err();
        assert!(updated_err.to_string().contains("Invalid color_hex"));
    }

    fn archive(conn: &Connection, project_id: i64) -> Result<()> {
        ProjectArchive {
            project_id,
            now: Now,
            status: ArchivedStatus,
        }
        .row(conn)?;
        Ok(())
    }

    fn delete(conn: &Connection, project_id: i64) -> Result<()> {
        ProjectDelete {
            project_id,
            now: Now,
            status: DeletedStatus,
        }
        .row(conn)?;
        Ok(())
    }

    fn restore(conn: &Connection, project_id: i64) -> Result<()> {
        ProjectRestore {
            project_id,
            now: Now,
            status: ActiveStatus,
        }
        .row(conn)?;
        Ok(())
    }

    /// Pins the batched list path (bulk membership, bulk tags, the list op)
    /// against the single-project path for every field, per project.
    #[test]
    fn get_many_and_list_match_single_paths() {
        let mut conn = setup();
        let a = made(&mut conn, "A", vec![11, 10], vec!["RL", "Vision"]).unwrap();
        let b = made(&mut conn, "B", vec![10], vec![]).unwrap();

        let many = Projects::default().rows(&conn).unwrap();
        assert_eq!(many.len(), 2);
        for p in &many {
            let single = get_required(&conn, p.id).unwrap();
            assert_eq!(p.source_fks, single.source_fks);
            assert_eq!(p.project_tags, single.project_tags);
        }
        let by_id = |id| many.iter().find(|p| p.id == id).unwrap();
        assert_eq!(by_id(a).source_fks, vec![11, 10]); // insertion order kept
        assert_eq!(by_id(b).project_tags, Vec::<String>::new());

        let single = |project_id| ProjectGet { project_id }.row(&conn).unwrap().unwrap();
        let singles = [single(a), single(b)];
        let bulk = ProjectList { status: None }.rows(&conn).unwrap();
        assert_eq!(bulk[0].source_ids.len(), 2);
        assert_eq!(bulk[0].project_tags, by_id(a).project_tags);
        assert_eq!(
            serde_json::to_value(&bulk).unwrap(),
            serde_json::to_value(&singles).unwrap()
        );
    }

    #[test]
    fn create_blank_name_rejected() {
        let mut conn = setup();
        assert!(matches!(
            made(&mut conn, "   ", vec![], vec![]).unwrap_err(),
            CoreError::Validation(_)
        ));
    }

    #[test]
    fn update_color_sentinel_absent_clear_set() {
        let mut conn = setup();
        let id = made(&mut conn, "P", vec![], vec![]).unwrap();

        // absent (outer None) → unchanged
        update(
            &mut conn,
            &ChangedProject {
                project_fk: id,
                name: Some("P2"),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let got = get_required(&conn, id).unwrap();
        assert_eq!(got.name, "P2");
        assert_eq!(got.color, Some(255), "absent color left unchanged");

        // Some(None) → clear
        update(
            &mut conn,
            &ChangedProject {
                project_fk: id,
                recolored: true,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(get_required(&conn, id).unwrap().color, None);

        // Some(Some(7)) → set
        update(
            &mut conn,
            &ChangedProject {
                project_fk: id,
                recolored: true,
                color: Some(7),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(get_required(&conn, id).unwrap().color, Some(7));
    }

    #[test]
    fn update_status_transitions_and_deleted_guard() {
        let mut conn = setup();
        let id = made(&mut conn, "P", vec![10], vec![]).unwrap();

        let with_status = |s: Status| ChangedProject {
            project_fk: id,
            status: Some(s),
            ..Default::default()
        };

        update(&mut conn, &with_status(Status::Archived), None).unwrap();
        let got = get_required(&conn, id).unwrap();
        assert_eq!(got.status, Status::Archived);
        assert!(got.archived_at.is_some());

        update(&mut conn, &with_status(Status::Active), None).unwrap();
        let got = get_required(&conn, id).unwrap();
        assert_eq!(got.status, Status::Active);
        assert!(got.archived_at.is_none(), "restore clears archived_at");
        assert_eq!(
            got.source_fks,
            vec![10],
            "transition leaves membership intact"
        );

        update(&mut conn, &with_status(Status::Deleted), None).unwrap();
        assert_eq!(get_required(&conn, id).unwrap().status, Status::Deleted);

        // deleted project: a non-restore update is rejected …
        assert!(matches!(
            update(
                &mut conn,
                &ChangedProject {
                    project_fk: id,
                    name: Some("nope"),
                    ..Default::default()
                },
                None,
            )
            .unwrap_err(),
            CoreError::ProjectDeleted(_)
        ));
        // … but a restore (status=Active) is allowed.
        update(&mut conn, &with_status(Status::Active), None).unwrap();
        assert_eq!(get_required(&conn, id).unwrap().status, Status::Active);

        // missing project → not found
        assert!(matches!(
            update(
                &mut conn,
                &ChangedProject {
                    project_fk: 9999,
                    name: Some("x"),
                    ..Default::default()
                },
                None,
            )
            .unwrap_err(),
            CoreError::ProjectNotFound(_)
        ));
    }

    #[test]
    fn update_syncs_tags_and_fields() {
        let mut conn = setup();
        let id = made(&mut conn, "P", vec![], vec!["keep", "drop"]).unwrap();
        update(
            &mut conn,
            &ChangedProject {
                project_fk: id,
                name: Some("Renamed"),
                ..Default::default()
            },
            Some(&vec!["keep".into(), "new".into()]),
        )
        .unwrap();
        let got = get_required(&conn, id).unwrap();
        assert_eq!(got.name, "Renamed");
        assert_eq!(got.project_tags, vec!["keep", "new"]); // drop removed, new added
    }

    #[test]
    fn add_and_remove_papers_by_source_id() {
        let mut conn = setup();
        let id = made(&mut conn, "P", vec![], vec![]).unwrap();

        // unknown id reported, known ones added (dedup of repeats).
        let failed = add_papers(
            &conn,
            id,
            &["arxiv:1".into(), "arxiv:1".into(), "nope".into()],
        )
        .unwrap();
        assert_eq!(failed, vec!["nope"]);
        assert_eq!(get_required(&conn, id).unwrap().source_fks, vec![10]);

        // trashed paper (arxiv:3) resolves and the row is written, but project reads
        // hide it (active-only membership), so source_fks stays [10].
        assert!(add_papers(&conn, id, &["arxiv:3".into()])
            .unwrap()
            .is_empty());
        assert_eq!(get_required(&conn, id).unwrap().source_fks, vec![10]);

        let failed = remove_papers(&conn, id, &["arxiv:1".into(), "ghost".into()]).unwrap();
        assert_eq!(failed, vec!["ghost"]);
        assert!(get_required(&conn, id).unwrap().source_fks.is_empty());
    }

    #[test]
    fn membership_guards() {
        let mut conn = setup();
        let id = made(&mut conn, "P", vec![], vec![]).unwrap();
        delete(&conn, id).unwrap();
        assert!(matches!(
            add_papers(&conn, id, &["arxiv:1".into()]).unwrap_err(),
            CoreError::ProjectDeleted(_)
        ));
        assert!(matches!(
            ensure_membership_writable(&conn, 9999).unwrap_err(),
            CoreError::ProjectNotFound(_)
        ));
    }

    #[test]
    fn link_imported_links_and_swallows_unresolved() {
        let mut conn = setup();
        let id = made(&mut conn, "P", vec![], vec![]).unwrap();
        // unresolved id does not error (logged, not returned).
        link_imported(&conn, id, &["arxiv:1".into(), "missing".into()]).unwrap();
        assert_eq!(get_required(&conn, id).unwrap().source_fks, vec![10]);
    }

    #[test]
    fn list_deleted_orders_newest_first_and_purge_old() {
        let mut conn = setup();
        let p1 = made(&mut conn, "Old", vec![], vec![]).unwrap();
        let p2 = made(&mut conn, "New", vec![], vec![]).unwrap();
        delete(&conn, p1).unwrap();
        delete(&conn, p2).unwrap();
        // Backdate p1's trash time so it is "old" and sorts last.
        conn.execute(
            "UPDATE PROJECT SET ARCHIVED_AT = '2000-01-01T00:00:00' WHERE PROJECT_FK = ?1",
            [p1],
        )
        .unwrap();

        let deleted = TrashedProjects.rows(&conn).unwrap();
        assert_eq!(deleted.len(), 2);
        assert_eq!(deleted[0].project.id, p2, "newest trashed first");
        assert_eq!(deleted[1].project.id, p1);
    }

    #[test]
    fn get_many_and_get_projects_page() {
        let mut conn = setup();
        let a = made(&mut conn, "Active", vec![10, 11], vec!["t"]).unwrap();
        let b = made(&mut conn, "Arch", vec![], vec![]).unwrap();
        archive(&conn, b).unwrap();
        // a note on project a; get_many ignores it.
        conn.execute(
            "INSERT INTO NOTE (SOURCE_FK, PROJECT_FK, TITLE, NOTE, CREATED_AT, UPDATED_AT) \
             VALUES (10, ?1, 't', 'c', '2024-01-01T00:00:00', '2024-01-01T00:00:00')",
            [a],
        )
        .unwrap();

        // filter by status.
        let actives = Projects {
            status: Some(Status::Active),
            ..Default::default()
        }
        .rows(&conn)
        .unwrap();
        assert_eq!(actives.len(), 1);
        assert_eq!(actives[0].id, a);
        assert_eq!(actives[0].project_tags, vec!["t"]);

        // filter by explicit ids (both statuses).
        let by_ids = Projects {
            project_fks: vec![a, b],
            status: None,
        }
        .rows(&conn)
        .unwrap();
        assert_eq!(by_ids.len(), 2);
    }

    #[test]
    fn absent_project_is_none_and_color_helpers() {
        let conn = setup();
        assert!(ProjectById { project_fk: 999 }
            .row(&conn)
            .unwrap()
            .is_none());
        assert_eq!(crate::models::color_to_hex(0x00ff00), "#00ff00");
        assert_eq!(color_from_hex("#00ff00").unwrap(), 0x00ff00);
    }

    #[test]
    fn ensure_share_id_idempotent() {
        let mut conn = setup();
        let id = made(&mut conn, "P", vec![], vec![]).unwrap();
        let share_id_1 = ensure_share_id(&conn, id).unwrap();
        let share_id_2 = ensure_share_id(&conn, id).unwrap();
        assert_eq!(share_id_1, share_id_2);
    }

    /// Reverse lookup used by the share layer to route an inbound share_id to a
    /// project. Trashed holders are invisible; archived ones are not.
    #[test]
    fn live_sharing_hits_live_misses_unknown_and_trashed() {
        let mut conn = setup();
        let id = made(&mut conn, "P", vec![], vec![]).unwrap();
        let share_id = ensure_share_id(&conn, id).unwrap();
        let live = |share_id| LiveSharing { share_id }.scalar::<i64>(&conn).unwrap();

        assert_eq!(live(&share_id), Some(id));
        assert_eq!(live("nobody-holds-this"), None);
        assert_eq!(live(""), None);

        // Archived still resolves — the query only excludes STATUS = 'deleted'.
        archive(&conn, id).unwrap();
        assert_eq!(live(&share_id), Some(id));

        // Trashed disappears, even though SHARE_ID is still on the row.
        delete(&conn, id).unwrap();
        assert_eq!(live(&share_id), None);

        // ...and comes back on restore.
        restore(&conn, id).unwrap();
        assert_eq!(live(&share_id), Some(id));
    }

    #[test]
    fn adopt_share_id_errors_when_claimed_by_live_project() {
        let mut conn = setup();
        let id1 = made(&mut conn, "P1", vec![], vec![]).unwrap();
        let id2 = made(&mut conn, "P2", vec![], vec![]).unwrap();
        let share_id = ensure_share_id(&conn, id1).unwrap();
        adopt_share_id(&conn, id2, &share_id).unwrap_err();
        let share_id_2: Option<String> = conn
            .query_row(
                "SELECT SHARE_ID FROM PROJECT WHERE PROJECT_FK = ?1",
                [id2],
                |row| row.get(0),
            )
            .unwrap();
        assert!(share_id_2.is_none());
    }
}
