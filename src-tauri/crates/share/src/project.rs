//! A canonical project to and from its share document.

use autosurgeon::Reconcile;
use linxiv_core::error::CoreError;
use linxiv_core::models::{ProjectIn, ProjectUpdateIn};
use linxiv_core::service::project as project_svc;
use linxiv_core::share_doc::{
    apply_content, build_project_snapshot, canonical_uuid, key_of, truncate_text, Result,
    ShareError, SharedProject, MAX_SHARED_ITEMS,
};
use rusqlite::Connection;

/// Gather a canonical project's subgraph onto the CRDT model; missing project →
/// `ShareError::NotFound`. The one canonical write is `project::ensure_share_id`.
pub fn build_shared_project(conn: &Connection, project_id: i64) -> Result<SharedProject> {
    let mut sp = build_project_snapshot(conn, project_id, String::new())?;
    sp.share_id = project_svc::ensure_share_id(conn, project_id)?;
    Ok(sp)
}

/// Merge a shared project into the canonical DB, additive + update only: notes
/// and annotations match by uuid, papers by source_id, the project by SHARE_ID
/// (created when absent). Remote deletions go through [`crate::apply_removals`], driven
/// by the sync legs holding a prior + fresh mirror.
pub fn import_shared_project(conn: &mut Connection, sp: &SharedProject) -> Result<i64> {
    if !canonical_uuid(&sp.share_id) {
        return Err(ShareError::Crdt(format!(
            "malformed share_id {:?}",
            sp.share_id
        )));
    }
    if sp.papers.len() > MAX_SHARED_ITEMS
        || sp.notes.len() > MAX_SHARED_ITEMS
        || sp.annotations.len() > MAX_SHARED_ITEMS
        || sp.tags.len() > MAX_SHARED_ITEMS
    {
        tracing::warn!(
            "share import: truncating oversized collections to {MAX_SHARED_ITEMS} items"
        );
    }
    let project_fk = match project_svc::find_by_share_id(conn, &sp.share_id)? {
        Some(fk) => {
            let existing = project_svc::get(conn, fk)?.ok_or(CoreError::ProjectNotFound(fk))?;
            // Union so remote tag removals stay local-only (additive rule).
            let mut tags = existing.project_tags.clone();
            for t in sp.tags.iter().take(MAX_SHARED_ITEMS) {
                let truncated = truncate_text(t);
                if !tags.contains(&truncated) {
                    tags.push(truncated);
                }
            }
            let new_name = truncate_text(&sp.name);
            let new_desc = truncate_text(&sp.description);
            // None = ProjectUpdateIn's "no change": absent, out-of-range, or same.
            let color = sp
                .color
                .and_then(|c| i32::try_from(c).ok())
                .filter(|c| Some(*c) != existing.color);
            if new_name != existing.name
                || new_desc != existing.description
                || color.is_some()
                || tags != existing.project_tags
            {
                project_svc::update(
                    conn,
                    &ProjectUpdateIn {
                        project_fk: fk,
                        name: Some(new_name),
                        description: Some(new_desc),
                        color: color.map(Some),
                        project_tags: Some(tags),
                        status: None,
                    },
                )?;
            }
            fk
        }
        None => {
            let fk = project_svc::create(
                conn,
                &ProjectIn {
                    name: truncate_text(&sp.name),
                    description: truncate_text(&sp.description),
                    color: sp.color.and_then(|c| i32::try_from(c).ok()),
                    tags: sp
                        .tags
                        .iter()
                        .take(MAX_SHARED_ITEMS)
                        .map(|t| truncate_text(t))
                        .collect(),
                    source_fks: Vec::new(),
                },
            )?;
            // Adopt the remote share uuid onto the fresh row's NULL SHARE_ID.
            project_svc::adopt_share_id(conn, fk, &sp.share_id)?;
            fk
        }
    };
    apply_content(conn, sp, Some(project_fk), false, false)?;
    Ok(project_fk)
}

/// Union `local` (a SQLite projection) into `base` (a received doc's state) by
/// CRDT identity key with `local` winning on collisions. `base` members absent from
/// `local` are kept: reconciling `local` alone would delete them, which for a
/// member pushing its edits means deleting host content it simply never
/// imported. Host-minted fields the projection can't reproduce (`pdf_blob`,
/// ORCIDs) survive a blank local value.
pub fn merge_shared_project(base: &mut SharedProject, local: &SharedProject) {
    base.name = local.name.clone();
    base.description = local.description.clone();
    base.color = local.color;
    union(&mut base.tags, &local.tags, |_, _| {});
    union(&mut base.papers, &local.papers, |new, old| {
        if new.author_orcids.is_empty() {
            new.author_orcids = old.author_orcids.clone();
        }
        new.pdf_blob = new.pdf_blob.take().or(old.pdf_blob.clone());
    });
    union(&mut base.notes, &local.notes, |new, old| {
        new.paper_source_id = new.paper_source_id.take().or(old.paper_source_id.clone());
        new.created_at = new.created_at.take().or(old.created_at.clone());
    });
    union(&mut base.annotations, &local.annotations, |new, old| {
        new.created_at = new.created_at.take().or(old.created_at.clone());
    });
}

/// `keep` carries over what a replaced member still needs of the old one.
fn union<T: Reconcile + Clone>(base: &mut Vec<T>, local: &[T], keep: impl Fn(&mut T, &T)) {
    for new in local {
        match base.iter_mut().find(|old| key_of(*old) == key_of(new)) {
            Some(old) => {
                let mut new = new.clone();
                keep(&mut new, old);
                *old = new;
            }
            None => base.push(new.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        apply_removals, device_actor_hex, doc_history, doc_path, init_device_actor, list_shared,
        load, save, snapshot_at, AutoCommit, RemovalOutcome, SharedNote, SharedPaper,
    };
    use chrono::NaiveDate;
    use linxiv_core::models::{AnnotationIn, NoteIn, PaperIn};
    use linxiv_core::service::{
        annotation as annotation_svc, note as note_svc, paper as paper_svc,
    };
    use linxiv_core::storage::{self, db::open_in_memory, query::DbCommand};

    const ANCHOR: &str = r##"{"v":1,"version":1,"page":1,"color":"#ffd400","quote":"q","rects":[{"x":0,"y":0,"w":0.5,"h":0.1}]}"##;

    // Seed a canonical in-memory DB via the real service WRITE APIs, returning
    // (conn, project_id): two papers, two project tags, two project notes, one
    // annotation, plus a library note the snapshot must exclude.
    fn seed() -> (Connection, i64) {
        let mut conn = open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();

        let pin = |sid: &str, title: &str, authors: &[&str], tags: &[&str]| PaperIn {
            title: title.into(),
            published: NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            source_id: Some(sid.into()),
            version: None,
            authors: Some(authors.iter().map(|s| s.to_string()).collect()),
            summary: Some(format!("summary of {title}")),
            category: Some("cs.LG".into()),
            doi: None,
            url: None,
            tags: Some(tags.iter().map(|s| s.to_string()).collect()),
            source: Some("arxiv".into()),
        };
        paper_svc::upsert(
            &mut conn,
            &pin("arxiv:1", "First", &["Alice", "Bob"], &["ml"]),
            None,
        )
        .unwrap();
        paper_svc::upsert(
            &mut conn,
            &pin("arxiv:2", "Second", &["Carol"], &["vision"]),
            None,
        )
        .unwrap();
        let fk1 = paper_svc::ensure_paper_root(&mut conn, "arxiv:1").unwrap();
        let fk2 = paper_svc::ensure_paper_root(&mut conn, "arxiv:2").unwrap();

        let project_id = project_svc::create(
            &mut conn,
            &ProjectIn {
                name: "My Project".into(),
                description: "a project".into(),
                color: Some(0x00ff00),
                tags: vec!["RL".into(), "Robotics".into()],
                source_fks: vec![fk1, fk2],
            },
        )
        .unwrap();

        note_svc::create(
            &conn,
            &NoteIn {
                source_fk: fk1,
                title: "note A".into(),
                content: "body A".into(),
                paper_id: None,
                project_fk: Some(project_id),
                uuid: None,
            },
        )
        .unwrap();
        note_svc::create(
            &conn,
            &NoteIn {
                source_fk: fk2,
                title: "note B".into(),
                content: "body B".into(),
                paper_id: None,
                project_fk: Some(project_id),
                uuid: None,
            },
        )
        .unwrap();
        // Library note (no project) — must be excluded from the snapshot.
        note_svc::create(
            &conn,
            &NoteIn {
                source_fk: fk1,
                title: "lib".into(),
                content: "library".into(),
                paper_id: None,
                project_fk: None,
                uuid: None,
            },
        )
        .unwrap();
        // One project-scoped annotation that the snapshot must carry.
        annotation_svc::create(
            &conn,
            &AnnotationIn {
                source_fk: fk1,
                anchor: ANCHOR.into(),
                comment: "highlight".into(),
                project_fk: Some(project_id),
                uuid: None,
            },
        )
        .unwrap();

        (conn, project_id)
    }

    fn publish(conn: &Connection, dir: &std::path::Path, project_id: i64) -> String {
        let sp = build_shared_project(conn, project_id).unwrap();
        save(dir, &sp).unwrap();
        sp.share_id
    }

    fn db_checksum(conn: &Connection) -> Vec<(String, i64)> {
        [
            "PAPER",
            "PAPER_ROOTS",
            "PROJECT",
            "PROJECT_TO_PAPER",
            "NOTE",
            "ANNOTATION",
            "TAG",
        ]
        .iter()
        .map(|t| {
            let sql = format!("SELECT COUNT(*) FROM {t}");
            (
                t.to_string(),
                conn.query_row(&sql, [], |r| r.get(0)).unwrap(),
            )
        })
        .collect()
    }

    #[test]
    fn publish_list_get_roundtrip_matches_seed() {
        let (conn, pid) = seed();
        let dir = tempfile::tempdir().unwrap();

        let share_id = publish(&conn, dir.path(), pid);
        // Persisted uuid identity: stable across republish, not the project id.
        assert_eq!(share_id.len(), 36);
        assert_ne!(share_id, pid.to_string());
        assert_eq!(publish(&conn, dir.path(), pid), share_id);

        let summaries = list_shared(dir.path()).unwrap();
        assert_eq!(summaries.len(), 1);
        let s = &summaries[0];
        assert_eq!(s.share_id, share_id);
        assert_eq!(s.name, "My Project");
        assert_eq!(s.paper_count, 2);
        assert_eq!(s.note_count, 2); // the library note is excluded
        assert_eq!(s.tag_count, 2);
        assert_eq!(s.annotation_count, 1);

        let sp = load(dir.path(), &share_id).unwrap();
        assert_eq!(sp.name, "My Project");
        assert_eq!(sp.description, "a project");
        assert_eq!(sp.color, Some(0x00ff00));
        assert_eq!(sp.tags, vec!["RL", "Robotics"]);

        let mut titles: Vec<_> = sp.papers.iter().map(|p| p.title.clone()).collect();
        titles.sort();
        assert_eq!(titles, vec!["First", "Second"]);
        let first = sp.papers.iter().find(|p| p.title == "First").unwrap();
        assert_eq!(first.authors, vec!["Alice", "Bob"]);
        assert_eq!(first.tags, vec!["ml"]);
        assert_eq!(first.summary, "summary of First");

        let mut note_bodies: Vec<_> = sp.notes.iter().map(|n| n.body.clone()).collect();
        note_bodies.sort();
        assert_eq!(note_bodies, vec!["body A", "body B"]);

        // The project-scoped annotation projects into the snapshot.
        assert_eq!(sp.annotations.len(), 1);
        assert_eq!(sp.annotations[0].comment, "highlight");
        assert_eq!(sp.annotations[0].anchor, ANCHOR);
    }

    #[test]
    fn build_and_import_roundtrip_carries_author_orcids() {
        let (conn, pid) = seed();
        // "First" has authors Alice, Bob (seeded via seed()'s pin() helper); give
        // Alice an ORCID directly on the AUTHOR row (as the harvest path would).
        conn.execute(
            "UPDATE AUTHOR SET AUTHOR_ORCID = ? WHERE AUTHOR_FULL_NAME = ?",
            rusqlite::params!["0000-0001-2345-6789", "Alice"],
        )
        .unwrap();

        let sp = build_shared_project(&conn, pid).unwrap();
        let first = sp.papers.iter().find(|p| p.title == "First").unwrap();
        assert_eq!(first.authors, vec!["Alice", "Bob"]);
        assert_eq!(
            first.author_orcids,
            vec![Some("0000-0001-2345-6789".to_string()), None]
        );

        // Import into a fresh DB: AUTHOR_ORCID lands via the fill-if-null path.
        let mut conn2 = open_in_memory().unwrap();
        storage::init_db(&conn2).unwrap();
        import_shared_project(&mut conn2, &sp).unwrap();
        let orcid: Option<String> = conn2
            .query_row(
                "SELECT AUTHOR_ORCID FROM AUTHOR WHERE AUTHOR_FULL_NAME = ?",
                ["Alice"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orcid.as_deref(), Some("0000-0001-2345-6789"));
        let bob_orcid: Option<String> = conn2
            .query_row(
                "SELECT AUTHOR_ORCID FROM AUTHOR WHERE AUTHOR_FULL_NAME = ?",
                ["Bob"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bob_orcid, None);
    }

    #[test]
    fn save_load_byte_roundtrip() {
        let (conn, pid) = seed();
        let dir = tempfile::tempdir().unwrap();
        let built = build_shared_project(&conn, pid).unwrap();

        save(dir.path(), &built).unwrap();
        let loaded = load(dir.path(), &built.share_id).unwrap();
        assert_eq!(built, loaded);
    }

    #[test]
    fn save_load_byte_roundtrip_preserves_a_populated_orcid() {
        let (conn, pid) = seed();
        conn.execute(
            "UPDATE AUTHOR SET AUTHOR_ORCID = ? WHERE AUTHOR_FULL_NAME = ?",
            rusqlite::params!["0000-0001-2345-6789", "Alice"],
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let built = build_shared_project(&conn, pid).unwrap();

        save(dir.path(), &built).unwrap();
        let loaded = load(dir.path(), &built.share_id).unwrap();
        let first = loaded.papers.iter().find(|p| p.title == "First").unwrap();
        assert_eq!(
            first.author_orcids,
            vec![Some("0000-0001-2345-6789".to_string()), None]
        );
    }

    #[test]
    fn missing_project_is_not_found() {
        let (conn, _pid) = seed();
        match build_shared_project(&conn, 9999) {
            Err(ShareError::NotFound(id)) => assert_eq!(id, "9999"),
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn corrupt_doc_is_skipped_not_fatal() {
        let (conn, project_id) = seed();
        let dir = tempfile::tempdir().unwrap();
        let share_id = publish(&conn, dir.path(), project_id);
        // A garbage doc beside the valid one must not break the whole listing.
        std::fs::write(doc_path(dir.path(), "999"), b"not a valid automerge doc").unwrap();
        // Nor an empty pre-first-sync e2ee placeholder doc.
        let placeholder = "11111111-2222-4333-8444-555555555555";
        std::fs::write(doc_path(dir.path(), placeholder), AutoCommit::new().save()).unwrap();
        let listed = list_shared(dir.path()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].share_id, share_id);
    }

    // The property that justifies a CRDT: two concurrent edits on independent
    // clones converge to the SAME state regardless of merge direction.
    #[test]
    fn crdt_merge_is_convergent_and_order_independent() {
        let (conn, pid) = seed();
        let base = build_shared_project(&conn, pid).unwrap();

        let mut doc0 = AutoCommit::new();
        autosurgeon::reconcile(&mut doc0, &base).unwrap();

        // Two clones share history; each adds a DIFFERENT tag concurrently.
        let mut left = doc0.fork();
        let mut right = doc0.fork();

        let mut lsp: SharedProject = autosurgeon::hydrate(&left).unwrap();
        lsp.tags.push("from-left".into());
        autosurgeon::reconcile(&mut left, &lsp).unwrap();

        let mut rsp: SharedProject = autosurgeon::hydrate(&right).unwrap();
        rsp.tags.push("from-right".into());
        autosurgeon::reconcile(&mut right, &rsp).unwrap();

        // Merge in both directions on independent copies of each side.
        let mut l_then_r = left.fork();
        l_then_r.merge(&mut right.fork()).unwrap();
        let mut r_then_l = right.fork();
        r_then_l.merge(&mut left.fork()).unwrap();

        let merged_lr: SharedProject = autosurgeon::hydrate(&l_then_r).unwrap();
        let merged_rl: SharedProject = autosurgeon::hydrate(&r_then_l).unwrap();

        // Order-independent: both merge orders land on the identical document.
        assert_eq!(merged_lr, merged_rl);
        // Convergent: neither concurrent edit was lost.
        assert!(merged_lr.tags.contains(&"from-left".to_string()));
        assert!(merged_lr.tags.contains(&"from-right".to_string()));
        // And the base tags survived alongside the two new ones.
        assert!(merged_lr.tags.contains(&"RL".to_string()));
        assert_eq!(merged_lr.tags.len(), base.tags.len() + 2);
    }

    #[test]
    fn publish_adds_no_rows_and_only_writes_share_id() {
        let (conn, pid) = seed();
        let dir = tempfile::tempdir().unwrap();
        let before = db_checksum(&conn);
        let row = |conn: &Connection| -> (Option<String>, String, String) {
            conn.query_row(
                "SELECT SHARE_ID, NAME, DESCRIPTION FROM PROJECT WHERE PROJECT_FK = ?1",
                [pid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        assert_eq!(row(&conn).0, None);

        let share_id = publish(&conn, dir.path(), pid);
        // Re-publish to exercise `save`'s no-op skip too.
        publish(&conn, dir.path(), pid);

        assert_eq!(before, db_checksum(&conn));
        let (stored, name, description) = row(&conn);
        assert_eq!(stored.as_deref(), Some(share_id.as_str()));
        assert_eq!(name, "My Project");
        assert_eq!(description, "a project");
    }

    // The destructive sibling: what `fresh` lost relative to `prior` is removed
    // (paper unlinked, note/annotation deleted, tag subtracted), while local-only
    // additions — never present in `prior` — survive untouched.
    #[test]
    fn apply_removals_deletes_prior_minus_fresh_and_keeps_local_additions() {
        let (mut conn, pid) = seed();
        let prior = build_shared_project(&conn, pid).unwrap();

        // Local-only addition after the "prior" snapshot: must survive.
        let fk2 = paper_svc::ensure_paper_root(&mut conn, "arxiv:2").unwrap();
        let local_note = note_svc::create(
            &conn,
            &NoteIn {
                source_fk: fk2,
                title: "local only".into(),
                content: "kept".into(),
                paper_id: None,
                project_fk: Some(pid),
                uuid: None,
            },
        )
        .unwrap();

        // Fresh doc: arxiv:1, note A, the annotation and tag RL all gone.
        let mut fresh = prior.clone();
        fresh.papers.retain(|p| p.source_id != "arxiv:1");
        fresh.notes.retain(|n| n.title != "note A");
        fresh.annotations.clear();
        fresh.tags.retain(|t| t != "RL");

        let out = apply_removals(&mut conn, &prior, &fresh, Some(pid)).unwrap();
        assert_eq!(
            out,
            RemovalOutcome {
                papers: 1,
                notes: 1,
                annotations: 1,
                tags: 1
            }
        );

        let p = project_svc::get_required(&conn, pid).unwrap();
        assert_eq!(p.project_tags, vec!["Robotics"]);
        let notes = note_svc::NoteList {
            source_id: None,
            project_id: Some(pid),
        }
        .rows(&conn)
        .unwrap();
        let titles: Vec<_> = notes.iter().map(|n| n.title.as_str()).collect();
        assert!(titles.contains(&"note B") && titles.contains(&"local only"));
        assert!(!titles.contains(&"note A"));
        assert!(note_svc::get_required(&conn, local_note.note_id).is_ok());
        // arxiv:1 is unlinked from the project but NOT trashed.
        assert!(!p
            .source_fks
            .contains(&paper_svc::ensure_paper_root(&mut conn, "arxiv:1").unwrap()));
        assert!(!storage::queries::paper::is_paper_deleted(&conn, "arxiv:1").unwrap());
        let anns = annotation_svc::AnnotationList {
            source_id: None,
            project_id: Some(pid),
        }
        .rows(&conn)
        .unwrap();
        assert!(anns.is_empty());
    }

    // A reader's push unions its SQLite projection into the doc state: host
    // items it never imported survive, its own edits win, and host-minted
    // fields the projection can't reproduce (pdf_blob) are kept.
    #[test]
    fn merge_shared_project_unions_and_preserves_host_fields() {
        let paper = |sid: &str, title: &str, pdf: Option<&str>| SharedPaper {
            source_id: sid.into(),
            version: 1,
            published: None,
            title: title.into(),
            summary: String::new(),
            authors: Vec::new(),
            tags: Vec::new(),
            pdf_blob: pdf.map(String::from),
            author_orcids: Vec::new(),
        };
        let mut base = SharedProject {
            share_id: "s".into(),
            name: "Host".into(),
            description: String::new(),
            color: None,
            tags: vec!["host-tag".into()],
            papers: vec![paper("arxiv:1", "Host title", Some("ticket"))],
            notes: vec![SharedNote {
                uuid: "n1".into(),
                paper_source_id: Some("arxiv:1".into()),
                title: "host note".into(),
                body: "b".into(),
                created_at: None,
                updated_at: None,
            }],
            annotations: vec![],
        };
        // Local knows arxiv:1 but not the host-only note; it added arxiv:3.
        let mut local = base.clone();
        local.name = "Local".into();
        local.notes.clear();
        local.papers = vec![
            paper("arxiv:1", "Local title", None),
            paper("arxiv:3", "Local new", None),
        ];

        merge_shared_project(&mut base, &local);

        assert_eq!(base.name, "Local");
        let ids: Vec<&str> = base.papers.iter().map(|p| p.source_id.as_str()).collect();
        assert!(ids.contains(&"arxiv:1") && ids.contains(&"arxiv:3"));
        assert_eq!(base.papers[0].title, "Local title");
        // host-minted ticket survives the projection's None
        assert_eq!(base.papers[0].pdf_blob.as_deref(), Some("ticket"));
        // host-only note kept; host tag kept
        assert_eq!(base.notes.len(), 1);
        assert!(base.tags.contains(&"host-tag".to_string()));
    }

    // The device actor pins every change `save` writes, changes carry real
    // timestamps, and `doc_history`/`snapshot_at` read the log back.
    #[test]
    fn history_is_attributed_timestamped_and_forkable() {
        let (conn, pid) = seed();
        let dir = tempfile::tempdir().unwrap();
        let actor_dir = tempfile::tempdir().unwrap();
        let actor = init_device_actor(actor_dir.path()).unwrap();
        // First-wins across the process: whichever test pinned it, hex matches.
        let actor = device_actor_hex(actor_dir.path()).unwrap_or(actor);

        let mut sp = build_shared_project(&conn, pid).unwrap();
        save(dir.path(), &sp).unwrap();
        sp.tags.push("later".into());
        save(dir.path(), &sp).unwrap();

        let log = doc_history(dir.path(), &sp.share_id).unwrap();
        assert_eq!(log.len(), 2);
        assert!(log.iter().all(|c| c.actor == actor));
        assert!(log.iter().all(|c| c.time > 0));
        // Linear history: the second change depends on the first.
        assert_eq!(log[1].deps, vec![log[0].hash.clone()]);

        // State as of the first change lacks the later tag; latest has it.
        let at_first = snapshot_at(dir.path(), &sp.share_id, &[log[0].hash.clone()]).unwrap();
        assert!(!at_first.tags.contains(&"later".to_string()));
        let at_second = snapshot_at(dir.path(), &sp.share_id, &[log[1].hash.clone()]).unwrap();
        assert!(at_second.tags.contains(&"later".to_string()));
        // Empty heads = the pre-first-change empty baseline.
        let baseline = snapshot_at(dir.path(), &sp.share_id, &[]).unwrap();
        assert!(baseline.papers.is_empty() && baseline.name.is_empty());
    }

    // Pins the paper-loop semantics of import_shared_project: a locally-trashed
    // paper stays trashed and unlinked (its notes/annotations skipped), a known
    // paper keeps its local metadata but gains the remote tags, and an unknown
    // paper is created from the remote metadata.
    #[test]
    fn import_skips_trashed_tags_known_and_creates_unknown_papers() {
        let (conn, pid) = seed();
        let mut sp = build_shared_project(&conn, pid).unwrap();
        sp.papers.push(SharedPaper {
            source_id: "arxiv:3".into(),
            version: 1,
            published: Some("2024-02-02".into()),
            title: "Third".into(),
            summary: "s3".into(),
            authors: vec!["Dan".into()],
            tags: vec!["new".into()],
            pdf_blob: None,
            author_orcids: Vec::new(),
        });

        // Target DB: arxiv:1 exists but is locally trashed, arxiv:2 exists
        // active with different local metadata, arxiv:3 is unknown.
        let mut conn2 = open_in_memory().unwrap();
        storage::init_db(&conn2).unwrap();
        let pin = |sid: &str, title: &str| PaperIn {
            title: title.into(),
            published: NaiveDate::from_ymd_opt(2023, 6, 1).unwrap(),
            source_id: Some(sid.into()),
            version: None,
            authors: Some(vec!["Local".into()]),
            summary: Some("local summary".into()),
            category: Some("cs.LG".into()),
            doi: None,
            url: None,
            tags: None,
            source: Some("arxiv".into()),
        };
        paper_svc::upsert(&mut conn2, &pin("arxiv:1", "Local First"), None).unwrap();
        paper_svc::upsert(&mut conn2, &pin("arxiv:2", "Local Second"), None).unwrap();
        paper_svc::delete(
            &mut conn2,
            &paper_svc::PaperRef::source("arxiv:1".to_string()),
        )
        .unwrap();

        let pfk = import_shared_project(&mut conn2, &sp).unwrap();

        // Trashed stays trashed and is not linked to the imported project.
        assert!(storage::queries::paper::is_paper_deleted(&conn2, "arxiv:1").unwrap());
        let mut linked: Vec<String> = conn2
            .prepare(
                "SELECT r.SOURCE_ID FROM PROJECT_TO_PAPER pp \
                 JOIN PAPER_ROOTS r ON r.SOURCE_FK = pp.SOURCE_FK \
                 WHERE pp.PROJECT_FK = ?",
            )
            .unwrap()
            .query_map([pfk], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        linked.sort();
        assert_eq!(linked, vec!["arxiv:2".to_string(), "arxiv:3".to_string()]);

        // Known paper: local metadata kept, remote tags merged in.
        let p2 = paper_svc::get(&conn2, &paper_svc::PaperRef::source("arxiv:2".to_string()))
            .unwrap()
            .unwrap();
        assert_eq!(p2.title, "Local Second");
        assert!(p2.tags.contains(&"vision".to_string()));

        // Unknown paper: created from the remote metadata.
        let p3 = paper_svc::get(&conn2, &paper_svc::PaperRef::source("arxiv:3".to_string()))
            .unwrap()
            .unwrap();
        assert_eq!(p3.title, "Third");

        // Only the note/annotation hanging off a linked paper come across:
        // note B (arxiv:2) lands, note A and the annotation (arxiv:1) do not.
        let notes = note_svc::NoteList {
            source_id: None,
            project_id: Some(pfk),
        }
        .rows(&conn2)
        .unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].content, "body B");
        let anns = annotation_svc::AnnotationList {
            source_id: None,
            project_id: Some(pfk),
        }
        .rows(&conn2)
        .unwrap();
        assert!(anns.is_empty());
    }
}
