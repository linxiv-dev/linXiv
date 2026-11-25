//! Local change journal: automerge snapshots of every live project + the
//! library, written by its own debounced loop at share sync's cadence.
//! SQLite stays authoritative; history/undo read the journal. Docs live at
//! `<data_dir>/journal/p<fk>.automerge` + `library.automerge` — ids are keyed
//! by project fk, never SHARE_ID (minting one would mark the project
//! share-linked and e.g. block paper merges).

use std::path::Path;

use linxiv_core::models::Status;
pub use linxiv_core::service::history::journal_dir;
use linxiv_core::service::history::{build_library_snapshot, project_doc_id};
use linxiv_core::service::project as project_svc;
use linxiv_share::{build_project_snapshot, save, save_as, SharedProject};

use crate::state::AppState;

static NUDGE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Poke the journal loop. `share_sync::nudge_write` calls this on successful non-GETs.
pub fn nudge() {
    NUDGE.notify_one();
}

/// Sleep until the next journal pass is due: a debounced nudge, or the
/// interval (same cadence constants as share sync).
pub async fn next_due() {
    crate::share_sync::next_sync_due_on(
        &NUDGE,
        crate::share_sync::INTERVAL_SYNC_PERIOD,
        crate::share_sync::NUDGE_DEBOUNCE,
    )
    .await;
}

/// Journal loop: one pass now, then on every nudge (debounced) or interval
/// tick. Spawned UNCONDITIONALLY by every front door — history/undo must work
/// with p2p unbound, unlike the share-sync loop, which gates on the node.
/// (The Tauri app spawns its own twin over managed state.)
pub fn spawn_journal_loop(state: std::sync::Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            let _g = PASS_LOCK.lock().await;
            write_all(&state, &journal_dir());
            drop(_g);
            next_due().await;
        }
    });
}

/// Serializes journal passes: the background loop and every remote-write
/// bracket take this, so a bracket's flush→request→attribute sequence can't
/// interleave with another pass.
static PASS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Attribute an authenticated remote member's write: flush pending changes
/// under this node's actor, run the request, then journal its delta under
/// `actor_hex` (the member's endpoint id — 64 hex, a valid actor).
/// ponytail: serializes all mutating remote requests through one lock;
/// revisit if a node ever has enough concurrent writers for this to queue.
/// ponytail: PASS_LOCK covers journal passes only — a share-sync import or
/// feed poll committing mid-request is attributed to the member; lock those
/// writers too if that precision ever matters.
pub async fn attribute_remote_write<F, Fut, T>(
    state: &AppState,
    dir: &Path,
    actor_hex: &str,
    f: F,
) -> T
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let _g = PASS_LOCK.lock().await;
    write_all(state, dir);
    // Drop guard, not a tail call: if the request future is cancelled at an
    // await after committing to SQLite, the attribution pass must still run
    // or the background loop later claims the delta under the node's actor.
    struct Attribute<'a>(&'a AppState, &'a Path, &'a str);
    impl Drop for Attribute<'_> {
        fn drop(&mut self) {
            write_all_as(self.0, self.1, Some(self.2));
        }
    }
    let guard = Attribute(state, dir, actor_hex);
    let out = f().await;
    drop(guard);
    out
}

/// One journal pass: evolve every non-deleted project's doc + the library doc.
/// `save` skips no-op writes, so quiet passes cost reads only. Log-and-continue.
// ponytail: full snapshot rebuild + reconcile per pass, and docs grow forever
// (no compaction); upgrade to dirty-tracking + a compaction policy if large
// libraries make the debounced pass noticeable.
pub fn write_all(state: &AppState, dir: &Path) {
    write_all_as(state, dir, None);
}

/// `write_all` with an optional actor override for every commit this pass
/// produces (None = this device's actor).
fn write_all_as(state: &AppState, dir: &Path, actor_hex: Option<&str>) {
    let persist = |sp: &SharedProject| match actor_hex {
        Some(a) => save_as(dir, sp, a),
        None => save(dir, sp),
    };
    let projects =
        match state.with_conn(|c| project_svc::get_many(c, &project_svc::Projects::default())) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("journal: project list: {e}");
                return;
            }
        };
    for p in projects.iter().filter(|p| p.status != Status::Deleted) {
        let Some(fk) = p.id else { continue };
        let res = state.with_conn(|c| {
            build_project_snapshot(c, fk, project_doc_id(fk)).and_then(|sp| persist(&sp))
        });
        if let Err(e) = res {
            eprintln!("journal: project {fk}: {e}");
        }
    }
    // Purge docs whose project row no longer exists at all: SQLite reuses
    // PROJECT_FK rowids after a hard delete, and a reused fk must not inherit
    // the purged project's history. Trashed projects keep their docs.
    let live: std::collections::HashSet<i64> = projects.iter().filter_map(|p| p.id).collect();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name();
            let stale = name
                .to_str()
                .and_then(|n| n.strip_prefix('p'))
                .and_then(|n| n.strip_suffix(".automerge"))
                .and_then(|n| n.parse::<i64>().ok())
                .is_some_and(|fk| !live.contains(&fk));
            if stale {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let res = state.with_conn(|c| build_library_snapshot(c).and_then(|sp| persist(&sp)));
    if let Err(e) = res {
        eprintln!("journal: library: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use linxiv_core::models::{NoteIn, PaperIn, ProjectIn};
    use linxiv_core::service::history::{restore_library, restore_project, LIBRARY_DOC};
    use linxiv_core::service::{note as note_svc, paper as paper_svc};
    use linxiv_core::storage;
    use linxiv_share::doc_history;
    use tempfile::TempDir;

    /// Seeded state: two papers, a project holding both, one project note.
    fn seeded() -> (AppState, i64) {
        let mut conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        let pin = |sid: &str, title: &str| PaperIn {
            title: title.into(),
            published: NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            source_id: Some(sid.into()),
            version: None,
            authors: Some(vec!["A".into()]),
            summary: Some("s".into()),
            category: Some("cs.LG".into()),
            doi: None,
            url: None,
            tags: None,
            source: Some("arxiv".into()),
        };
        paper_svc::upsert(&mut conn, &pin("arxiv:1", "First"), None).unwrap();
        paper_svc::upsert(&mut conn, &pin("arxiv:2", "Second"), None).unwrap();
        let fk1 = paper_svc::ensure_paper_root(&mut conn, "arxiv:1").unwrap();
        let fk2 = paper_svc::ensure_paper_root(&mut conn, "arxiv:2").unwrap();
        let pid = project_svc::create(
            &mut conn,
            &ProjectIn {
                name: "P".into(),
                description: String::new(),
                color: None,
                tags: vec!["keep".into()],
                source_fks: vec![fk1, fk2],
            },
        )
        .unwrap();
        note_svc::create(
            &conn,
            &NoteIn {
                source_fk: fk1,
                title: "seed note".into(),
                content: "body".into(),
                paper_id: None,
                project_fk: Some(pid),
                uuid: None,
            },
        )
        .unwrap();
        let state = AppState::from_parts(conn, std::env::temp_dir(), std::env::temp_dir());
        (state, pid)
    }

    #[test]
    fn restore_project_undoes_removal_and_later_addition() {
        let (state, pid) = seeded();
        let dir = TempDir::new().unwrap();

        write_all(&state, dir.path());
        let doc_id = project_doc_id(pid);
        let log = doc_history(dir.path(), &doc_id).unwrap();
        assert_eq!(log.len(), 1);

        // Mutate: unlink a paper, add a note, edit the seed note's body (its
        // UPDATED_AT is now newer than the snapshot — restore must still win).
        state.with_conn(|c| {
            project_svc::remove_papers(c, pid, &["arxiv:1".to_string()]).unwrap();
            let fk2 = paper_svc::ensure_paper_root(c, "arxiv:2").unwrap();
            note_svc::create(
                c,
                &NoteIn {
                    source_fk: fk2,
                    title: "later note".into(),
                    content: "x".into(),
                    paper_id: None,
                    project_fk: Some(pid),
                    uuid: None,
                },
            )
            .unwrap();
            let seed_note = note_svc::get_many(
                c,
                &note_svc::Notes {
                    project_fk: Some(pid),
                    ..Default::default()
                },
            )
            .unwrap()
            .into_iter()
            .find(|n| n.title == "seed note")
            .unwrap();
            note_svc::update(
                c,
                &linxiv_core::service::note_ops::NoteUpdate {
                    now: linxiv_core::storage::db::Now,
                    note_id: seed_note.note_id,
                    title: None,
                    content: Some("edited later".into()),
                },
            )
            .unwrap();
        });
        write_all(&state, dir.path());
        assert_eq!(doc_history(dir.path(), &doc_id).unwrap().len(), 2);

        // A hash not in this doc's history must 404, never feed the
        // destructive apply.
        let bogus = "0".repeat(64);
        assert_eq!(
            state
                .with_conn(|c| restore_project(c, dir.path(), pid, &bogus))
                .unwrap_err()
                .http_status(),
            404
        );

        let removed = state
            .with_conn(|c| restore_project(c, dir.path(), pid, &log[0].hash))
            .unwrap();
        assert_eq!(removed.notes, 1, "the later note is removed");

        let p = state
            .with_conn(|c| project_svc::get_required(c, pid))
            .unwrap();
        let fk1 = state
            .with_conn(|c| paper_svc::ensure_paper_root(c, "arxiv:1"))
            .unwrap();
        assert!(p.source_fks.contains(&fk1), "unlinked paper is re-linked");
        let notes = state
            .with_conn(|c| {
                note_svc::get_many(
                    c,
                    &note_svc::Notes {
                        project_fk: Some(pid),
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "seed note");
        assert_eq!(
            notes[0].content, "body",
            "a later edit must be reverted even though its UPDATED_AT is newer"
        );
    }

    // SQLite reuses PROJECT_FK rowids after a hard delete; write_all must purge
    // docs whose project row is gone so a reused fk can't inherit history.
    #[test]
    fn write_all_purges_docs_of_hard_deleted_projects() {
        let (state, pid) = seeded();
        let dir = TempDir::new().unwrap();
        write_all(&state, dir.path());
        let live_doc = dir.path().join(format!("p{pid}.automerge"));
        assert!(live_doc.is_file());
        // A doc for a project fk that doesn't exist must be swept.
        let stale = dir.path().join("p999.automerge");
        std::fs::write(&stale, b"stale").unwrap();
        write_all(&state, dir.path());
        assert!(!stale.exists());
        assert!(live_doc.is_file());
    }

    /// A bracketed remote write journals exactly its delta under the given
    /// actor, and a later background pass finds nothing left to claim.
    #[tokio::test]
    async fn remote_write_bracket_attributes_the_delta() {
        let (state, _pid) = seeded();
        let dir = TempDir::new().unwrap();
        write_all(&state, dir.path());
        let baseline = doc_history(dir.path(), LIBRARY_DOC).unwrap().len();

        let member = "ab".repeat(32);
        attribute_remote_write(&state, dir.path(), &member, || async {
            state.with_conn(|c| {
                paper_svc::upsert(
                    c,
                    &PaperIn {
                        title: "Remote".into(),
                        published: NaiveDate::from_ymd_opt(2024, 3, 1).unwrap(),
                        source_id: Some("arxiv:9".into()),
                        version: None,
                        authors: None,
                        summary: None,
                        category: None,
                        doi: None,
                        url: None,
                        tags: None,
                        source: Some("arxiv".into()),
                    },
                    None,
                )
                .unwrap();
            });
        })
        .await;

        let log = doc_history(dir.path(), LIBRARY_DOC).unwrap();
        assert_eq!(log.len(), baseline + 1);
        assert_eq!(log.last().unwrap().actor, member);
        write_all(&state, dir.path());
        assert_eq!(
            doc_history(dir.path(), LIBRARY_DOC).unwrap().len(),
            baseline + 1,
            "the delta was already journaled; the background pass adds nothing"
        );
    }

    #[test]
    fn restore_library_untrashes_deleted_and_trashes_added() {
        let (state, _pid) = seeded();
        let dir = TempDir::new().unwrap();

        write_all(&state, dir.path());
        let log = doc_history(dir.path(), LIBRARY_DOC).unwrap();
        assert_eq!(log.len(), 1);

        // Trash one paper, add a new one.
        state.with_conn(|c| {
            paper_svc::delete(c, &paper_svc::PaperRef::source("arxiv:1".to_string())).unwrap();
            paper_svc::upsert(
                c,
                &PaperIn {
                    title: "Third".into(),
                    published: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
                    source_id: Some("arxiv:3".into()),
                    version: None,
                    authors: None,
                    summary: None,
                    category: None,
                    doi: None,
                    url: None,
                    tags: None,
                    source: Some("arxiv".into()),
                },
                None,
            )
            .unwrap();
        });
        write_all(&state, dir.path());

        state
            .with_conn(|c| restore_library(c, dir.path(), &log[0].hash))
            .unwrap();
        let deleted = |c: &mut rusqlite::Connection, sid: &str| {
            storage::queries::paper::is_paper_deleted(c, sid).unwrap()
        };
        assert!(!state.with_conn(|c| deleted(c, "arxiv:1")), "untrashed");
        assert!(
            state.with_conn(|c| deleted(c, "arxiv:3")),
            "later addition trashed"
        );
    }
}
