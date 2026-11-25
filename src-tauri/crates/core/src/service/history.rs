//! The change journal's documents (their ids, the library snapshot, restore) and the
//! history ops (`/api/history/...`): git-style change log, per-change diff and restore
//! over them (projects + library) and share docs (log/diff only; restoring a shared
//! project goes through its journal doc, and the next hoster sync pushes the restored
//! state outward).
// The app and the headless node write them (linxiv-server's journal loop).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::models::ProjectUpdateIn;
use crate::op::{register_op, Op};
use crate::service::export_import::valid_share_id;
use crate::service::members::Member;
use crate::service::{
    author as author_svc, members, note as note_svc, paper as paper_svc, project as project_svc,
};
use crate::share_doc::{
    apply_content, apply_removals, build_project_snapshot, device_actor_hex, doc_history, doc_path,
    e2ee_dir, e2ee_received_dir, key_of, missing, received_dir, snapshot_at, Entry, RemovalOutcome,
    ShareError, SharedAnnotation, SharedNote, SharedPaper, SharedProject,
};

/// This device's journal actor; the GUI asks its own node, never a remote one.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/history/actor", verb = actor, remote = Read, run = Ok(DeviceActor { actor: device_actor_hex(&config::data_dir()) }))]
pub struct HistoryActor {}

/// Change log of the library journal.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/history/library", verb = library, remote = Read, run = timeline(&journal_dir(), LIBRARY_DOC))]
pub struct HistoryLibrary {}

/// What one library change did.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/history/library/diff", verb = library_diff, remote = Read, run = host.blocking(move |c| diff_at(c, &journal_dir(), LIBRARY_DOC, &p.at)).await)]
pub struct HistoryLibraryDiff {
    /// Change hash.
    #[arg(long)]
    pub at: String,
}

/// Restore the library to its state as of one change.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/history/library/restore", verb = library_restore, remote = Write,
     run = host
         .blocking(move |c| restore_library(c, &journal_dir(), &p.to))
         .await
         .map(RestoredToChange::from))]
pub struct HistoryLibraryRestore {
    /// Change hash to restore to (state as of that change, inclusive).
    #[arg(long)]
    pub to: String,
}

/// Change log of one project's journal.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/history/project/{project_id}", verb = project, remote = Read, run = timeline(&journal_dir(), &project_doc_id(p.project_id)))]
pub struct HistoryProject {
    pub project_id: i64,
}

/// What one project change did.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/history/project/{project_id}/diff", verb = project_diff, remote = Read,
     run = host
         .blocking(move |c| diff_at(c, &journal_dir(), &project_doc_id(p.project_id), &p.at))
         .await)]
pub struct HistoryProjectDiff {
    pub project_id: i64,
    /// Change hash.
    #[arg(long)]
    pub at: String,
}

/// Restore a project to its state as of one change.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/history/project/{project_id}/restore", verb = project_restore,
     remote = Write, run = host
         .blocking(move |c| restore_project(c, &journal_dir(), p.project_id, &p.to))
         .await
         .map(RestoredToChange::from))]
pub struct HistoryProjectRestore {
    pub project_id: i64,
    /// Change hash to restore to (state as of that change, inclusive).
    #[arg(long)]
    pub to: String,
}

/// Change log of one share's doc.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/history/share/{share_id}", verb = share, remote = Read, run = timeline(&share_doc_dir(&p.share_id)?, &p.share_id))]
pub struct HistoryShare {
    pub share_id: String,
}

/// What one change to a share's doc did.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/history/share/{share_id}/diff", verb = share_diff, remote = Read,
     run = host
         .blocking(move |c| diff_at(c, &share_doc_dir(&p.share_id)?, &p.share_id, &p.at))
         .await)]
pub struct HistoryShareDiff {
    pub share_id: String,
    /// Change hash.
    #[arg(long)]
    pub at: String,
}

/// `GET /api/history/actor`: this device's journal actor (None before init).
#[derive(Serialize, JsonSchema, ts_rs::TS)]
pub struct DeviceActor {
    pub actor: Option<String>,
}

/// One row of `GET /api/history/...`.
#[derive(Serialize, JsonSchema, ts_rs::TS)]
pub struct ChangeRow {
    pub hash: String,
    pub actor: String,
    /// Unix seconds; 0 on changes written before timestamps landed.
    pub time: i64,
    pub message: Option<String>,
    /// Written by this device (its pinned actor id).
    pub mine: bool,
    /// Host-assigned name from the node's Member List; None when unnamed.
    pub display_name: Option<String>,
}

/// `GET /api/history/{scope}` envelope: oldest-first change log + our actor.
#[derive(Serialize, JsonSchema, ts_rs::TS)]
pub struct Timeline {
    pub changes: Vec<ChangeRow>,
    pub device_actor: Option<String>,
}

/// actor hex -> Member List name. A member's endpoint id resolves too:
/// remote-query writes journal under it.
fn name_map(members: Vec<Member>) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for m in members {
        if let Some(name) = m.name.filter(|n| !n.is_empty()) {
            names.insert(m.id.to_ascii_lowercase(), name.clone());
            for a in m.actors {
                names.insert(a.to_ascii_lowercase(), name.clone());
            }
        }
    }
    names
}

fn timeline(dir: &Path, doc_id: &str) -> Result<Timeline> {
    // Missing/empty member file (the desktop case) yields an empty map —
    // every row's display_name stays None.
    let names = name_map(members::load_members().unwrap_or_default());
    timeline_with(dir, doc_id, &names)
}

fn timeline_with(dir: &Path, doc_id: &str, names: &HashMap<String, String>) -> Result<Timeline> {
    let device = device_actor_hex(&config::data_dir());
    let log = match doc_history(dir, doc_id) {
        Ok(log) => log,
        // No doc yet (journal pass pending, or a pre-first-sync e2ee
        // placeholder): an empty log, so the UI shows "No history yet".
        Err(ShareError::NotFound(_)) => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let changes: Vec<ChangeRow> = log
        .into_iter()
        .map(|c| ChangeRow {
            mine: Some(c.actor.as_str()) == device.as_deref(),
            display_name: names.get(&c.actor.to_ascii_lowercase()).cloned(),
            hash: c.hash,
            actor: c.actor,
            time: c.time,
            message: c.message,
        })
        .collect();
    Ok(Timeline {
        changes,
        device_actor: device,
    })
}

#[derive(Serialize, JsonSchema, ts_rs::TS)]
pub struct PaperChange {
    pub source_id: String,
    pub title: String,
    /// Local `/library/{sfk}` target; None when unresolvable or trashed.
    pub source_fk: Option<i64>,
}

/// Added/removed carry no body; `changed` rows carry truncated from→to text.
#[derive(Serialize, JsonSchema, ts_rs::TS)]
pub struct EntryChange {
    pub uuid: String,
    pub title: String,
    pub from: Option<String>,
    pub to: Option<String>,
    /// Notes only: local `/notes/{id}` target; None when unresolvable.
    pub note_id: Option<i64>,
    /// Annotations only: their paper's `/library/{sfk}`; None when unresolvable.
    pub paper_sfk: Option<i64>,
}

#[derive(Serialize, JsonSchema, ts_rs::TS)]
pub struct FieldChange {
    pub field: String,
    pub from: String,
    pub to: String,
}

/// `GET /api/history/{scope}/diff?at=<hash>` — what that one change did,
/// git-show style: state at its deps vs state at the change.
#[derive(Serialize, Default, JsonSchema, ts_rs::TS)]
pub struct HistoryDiff {
    pub papers_added: Vec<PaperChange>,
    pub papers_removed: Vec<PaperChange>,
    pub tags_added: Vec<String>,
    pub tags_removed: Vec<String>,
    pub notes_added: Vec<EntryChange>,
    pub notes_removed: Vec<EntryChange>,
    pub notes_changed: Vec<EntryChange>,
    pub annotations_added: Vec<EntryChange>,
    pub annotations_removed: Vec<EntryChange>,
    pub annotations_changed: Vec<EntryChange>,
    pub meta: Vec<FieldChange>,
}

impl HistoryDiff {
    fn notes(&mut self) -> impl Iterator<Item = &mut EntryChange> {
        let here = self.notes_added.iter_mut().chain(&mut self.notes_changed);
        here.chain(&mut self.notes_removed)
    }

    fn annotations(&mut self) -> impl Iterator<Item = &mut EntryChange> {
        let here = self
            .annotations_added
            .iter_mut()
            .chain(&mut self.annotations_changed);
        here.chain(&mut self.annotations_removed)
    }
}

fn diff_at(conn: &Connection, dir: &Path, doc_id: &str, at: &str) -> Result<HistoryDiff> {
    let history = doc_history(dir, doc_id)?;
    let change = history
        .iter()
        .find(|c| c.hash == at)
        .ok_or_else(|| CoreError::NotFound(format!("change {at:?} not in {doc_id}")))?;
    let from = snapshot_at(dir, doc_id, &change.deps)?;
    let to = snapshot_at(dir, doc_id, std::slice::from_ref(&change.hash))?;
    let mut d = diff_projects(&from, &to);
    link_targets(conn, &mut d);
    annotation_titles(&from, &to, &mut d);
    Ok(d)
}

/// Best-effort local link targets on a fresh diff: rows that don't resolve
/// against this DB (share diffs of foreign content, deleted items) stay None.
fn link_targets(conn: &Connection, d: &mut HistoryDiff) {
    // One batched lookup for every paper/annotation row; trashed roots are
    // absent from the map, so they never link.
    let papers = d.papers_added.iter().chain(&d.papers_removed);
    let mut sids: Vec<String> = papers.map(|p| p.source_id.clone()).collect();
    sids.extend(d.annotations().map(|a| a.title.clone()));
    sids.sort();
    sids.dedup();
    let fks = paper_svc::active_source_fks(conn, &sids).unwrap_or_default();
    for p in d.papers_added.iter_mut().chain(d.papers_removed.iter_mut()) {
        p.source_fk = fks.get(&p.source_id).copied();
    }
    let uuids: Vec<String> = d.notes().map(|n| n.uuid.clone()).collect();
    let note_ids = note_svc::ids_by_uuid(conn, &uuids).unwrap_or_default();
    for n in d.notes() {
        n.note_id = note_ids.get(&n.uuid).copied();
    }
    // An annotation EntryChange's title is still its paper_source_id here
    // (diff_projects); annotation_titles swaps in the paper title afterwards.
    for a in d.annotations() {
        a.paper_sfk = fks.get(&a.title).copied();
    }
}

/// Annotations have no title of their own: after link resolution, swap the
/// paper_source_id in `title` for the paper's title from the snapshots
/// (prefer `to`). Papers absent from both snapshots keep the raw source id.
fn annotation_titles(from: &SharedProject, to: &SharedProject, d: &mut HistoryDiff) {
    let titles: HashMap<&str, &str> = from
        .papers
        .iter()
        .chain(to.papers.iter())
        .map(|p| (p.source_id.as_str(), p.title.as_str()))
        .collect();
    for a in d.annotations() {
        if let Some(t) = titles.get(a.title.as_str()).filter(|t| !t.is_empty()) {
            a.title = t.to_string();
        }
    }
}

/// Cap diff payload text: bodies can be up to the 256 KiB share cap.
fn clip(s: &str) -> String {
    const MAX: usize = 2000;
    if s.len() <= MAX {
        s.to_string()
    } else {
        let mut end = MAX;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

/// The entries `to` added, those it lost, and those it changed.
fn entries<E: Entry>(from: &[E], to: &[E]) -> [Vec<EntryChange>; 3] {
    let row = |e: &E, from: Option<&E>, to: Option<&E>| EntryChange {
        uuid: key_of(e).unwrap_or_default().into_owned(),
        title: e.title().to_string(),
        from: from.map(|e| clip(e.text())),
        to: to.map(|e| clip(e.text())),
        note_id: None,
        paper_sfk: None,
    };
    let old: HashMap<_, &E> = from.iter().map(|e| (key_of(e), e)).collect();
    let changed = to.iter().filter_map(|e| {
        let old = *old.get(&key_of(e))?;
        e.changed(old).then(|| row(e, Some(old), Some(e)))
    });
    [
        missing(to, from).map(|e| row(e, None, Some(e))).collect(),
        missing(from, to).map(|e| row(e, Some(e), None)).collect(),
        changed.collect(),
    ]
}

fn diff_projects(from: &SharedProject, to: &SharedProject) -> HistoryDiff {
    let paper = |p: &SharedPaper| PaperChange {
        source_id: p.source_id.clone(),
        title: p.title.clone(),
        source_fk: None,
    };
    let [notes_added, notes_removed, notes_changed] = entries(&from.notes, &to.notes);
    let [annotations_added, annotations_removed, annotations_changed] =
        entries(&from.annotations, &to.annotations);
    let mut d = HistoryDiff {
        papers_added: missing(&to.papers, &from.papers).map(paper).collect(),
        papers_removed: missing(&from.papers, &to.papers).map(paper).collect(),
        tags_added: missing(&to.tags, &from.tags).cloned().collect(),
        tags_removed: missing(&from.tags, &to.tags).cloned().collect(),
        notes_added,
        notes_removed,
        notes_changed,
        annotations_added,
        annotations_removed,
        annotations_changed,
        meta: Vec::new(),
    };

    // clip like every entry branch: project descriptions are unbounded.
    let mut meta = |field: &str, f: &str, t: &str| {
        if f != t {
            d.meta.push(FieldChange {
                field: field.to_string(),
                from: clip(f),
                to: clip(t),
            });
        }
    };
    meta("name", &from.name, &to.name);
    meta("description", &from.description, &to.description);
    meta(
        "color",
        &from.color.map(|c| c.to_string()).unwrap_or_default(),
        &to.color.map(|c| c.to_string()).unwrap_or_default(),
    );
    d
}

/// `POST /api/history/{scope}/restore` receipt.
#[derive(Serialize, JsonSchema, ts_rs::TS)]
pub struct RestoredToChange {
    pub ok: bool,
    pub removed_papers: usize,
    pub removed_notes: usize,
    pub removed_annotations: usize,
    pub removed_tags: usize,
}

impl From<RemovalOutcome> for RestoredToChange {
    fn from(r: RemovalOutcome) -> Self {
        Self {
            ok: true,
            removed_papers: r.papers,
            removed_notes: r.notes,
            removed_annotations: r.annotations,
            removed_tags: r.tags,
        }
    }
}

/// Which role dir holds this share's doc file (hoster, reader, e2ee either).
fn share_doc_dir(share_id: &str) -> Result<PathBuf> {
    let missing = || CoreError::NotFound(format!("share {share_id:?} not found"));
    if !valid_share_id(share_id) {
        return Err(missing());
    }
    let share_dir = config::data_dir().join("share");
    let candidates = [
        share_dir.clone(),
        received_dir(&share_dir),
        e2ee_dir(&share_dir),
        e2ee_received_dir(&share_dir),
    ];
    candidates
        .into_iter()
        .find(|d| doc_path(d, share_id).is_file())
        .ok_or_else(missing)
}

/// Doc id of the library-wide journal (active papers, project-less notes).
pub const LIBRARY_DOC: &str = "library";

pub fn journal_dir() -> PathBuf {
    config::data_dir().join("journal")
}

pub fn project_doc_id(project_fk: i64) -> String {
    format!("p{project_fk}")
}

/// 404 unless `to` names a change actually in this doc's history — a stale or
/// foreign hash must fail cleanly, never feed the destructive apply.
fn require_change(dir: &Path, doc_id: &str, to: &str) -> Result<()> {
    if !doc_history(dir, doc_id)?.iter().any(|c| c.hash == to) {
        return Err(CoreError::NotFound(format!(
            "change {to:?} not in {doc_id}"
        )));
    }
    Ok(())
}

/// The library snapshot: every active paper, plus project-less notes/annotations.
pub fn build_library_snapshot(conn: &Connection) -> std::result::Result<SharedProject, ShareError> {
    let details = paper_svc::list_papers(conn, true, None, 0, None)?;
    let paper_ids: Vec<i64> = details.iter().map(|p| p.paper_id).collect();
    let mut orcids = author_svc::paper_author_orcids(conn, &paper_ids)?;
    let mut papers = Vec::with_capacity(details.len());
    let mut fks = Vec::with_capacity(details.len());
    for p in details {
        fks.push(p.source_fk);
        papers.push(SharedPaper {
            source_id: p.source_id,
            version: p.version,
            published: p.published.map(|d| d.to_string()),
            title: p.title,
            summary: p.summary.unwrap_or_default(),
            authors: p.authors,
            author_orcids: orcids.remove(&p.paper_id).unwrap_or_default(),
            tags: p.tags,
            pdf_blob: None,
        });
    }

    let lib_notes = SharedNote::rows(conn, None)?;
    let lib_anns = SharedAnnotation::rows(conn, None)?;
    let note_fks: Vec<i64> = lib_notes
        .iter()
        .map(|n| n.source_fk)
        .chain(lib_anns.iter().map(|a| a.source_fk))
        .chain(fks)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let source_ids = paper_svc::source_ids_by_fk(conn, &note_fks)?;

    let notes = lib_notes
        .into_iter()
        .filter_map(|n| {
            Some(SharedNote {
                paper_source_id: Some(source_ids.get(&n.source_fk)?.clone()),
                uuid: n.uuid,
                title: n.title,
                body: n.content,
                created_at: n.created_at.map(|t| t.to_string()),
                updated_at: n.updated_at.map(|t| t.to_string()),
            })
        })
        .collect();
    let annotations = lib_anns
        .into_iter()
        .filter_map(|a| {
            Some(SharedAnnotation {
                paper_source_id: source_ids.get(&a.source_fk)?.clone(),
                uuid: a.uuid,
                anchor: a.anchor,
                comment: a.comment,
                created_at: a.created_at.map(|t| t.to_string()),
                updated_at: a.updated_at.map(|t| t.to_string()),
            })
        })
        .collect();

    Ok(SharedProject {
        share_id: LIBRARY_DOC.to_string(),
        name: "Library".to_string(),
        description: String::new(),
        color: None,
        tags: Vec::new(),
        papers,
        notes,
        annotations,
    })
}

/// Restore a project to its state as of change `to` — destructive both ways:
/// snapshot content comes back (additive apply), later additions are removed
/// (removal apply), and name/description/color/tags are overwritten.
pub fn restore_project(
    c: &mut Connection,
    dir: &Path,
    project_fk: i64,
    to: &str,
) -> Result<RemovalOutcome> {
    let doc_id = project_doc_id(project_fk);
    require_change(dir, &doc_id, to)?;
    let old = snapshot_at(dir, &doc_id, &[to.to_string()])?;
    let cur = build_project_snapshot(c, project_fk, doc_id.clone())?;
    project_svc::update(
        c,
        &ProjectUpdateIn {
            project_fk,
            name: Some(old.name.clone()),
            description: Some(old.description.clone()),
            color: Some(old.color.and_then(|v| i32::try_from(v).ok())),
            project_tags: Some(old.tags.clone()),
            status: None,
        },
    )?;
    apply_content(c, &old, Some(project_fk), false, true)?;
    Ok(apply_removals(c, &cur, &old, Some(project_fk))?)
}

/// Restore the library to its state as of change `to`. Papers deleted since
/// come back from the trash; papers added since are trashed (never purged).
pub fn restore_library(c: &mut Connection, dir: &Path, to: &str) -> Result<RemovalOutcome> {
    require_change(dir, LIBRARY_DOC, to)?;
    let old = snapshot_at(dir, LIBRARY_DOC, &[to.to_string()])?;
    let cur = build_library_snapshot(c)?;
    apply_content(c, &old, None, true, true)?;
    Ok(apply_removals(c, &cur, &old, None)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AnnotationIn, NoteIn, PaperIn};
    use crate::service::annotation as ann_svc;
    use crate::service::members::Role;
    use crate::share_doc::{save, SharedNote};
    use crate::storage;
    use chrono::NaiveDate;
    use tempfile::TempDir;

    /// Timeline rows resolve display_name via the member name map; diff rows
    /// carry local link targets (paper source_fk, note note_id). Exercised
    /// through the env-free cores — tests must not redirect the data dir.
    #[test]
    fn timeline_names_and_diff_link_targets() {
        let tmpdir = TempDir::new().unwrap();
        let dir = tmpdir.path();

        let mut conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        paper_svc::upsert(
            &mut conn,
            &PaperIn {
                title: "First".into(),
                published: NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
                source_id: Some("arxiv:1".into()),
                version: None,
                authors: Some(vec!["A".into()]),
                summary: Some("s".into()),
                category: None,
                doi: None,
                url: None,
                tags: None,
                source: Some("arxiv".into()),
            },
            None,
        )
        .unwrap();
        let fk = paper_svc::ensure_paper_root(&mut conn, "arxiv:1").unwrap();
        // A library note (no project) so the library doc journals it.
        note_svc::create(
            &conn,
            &NoteIn {
                source_fk: fk,
                title: "lib note".into(),
                content: "body".into(),
                paper_id: None,
                project_fk: None,
                uuid: None,
            },
        )
        .unwrap();
        // A library annotation (no project) on that paper.
        ann_svc::create(
            &conn,
            &AnnotationIn {
                source_fk: fk,
                anchor: r##"{"v":1,"version":1,"page":1,"color":"#ffd400","quote":"q","rects":[{"x":0,"y":0,"w":0.5,"h":0.1}]}"##.into(),
                comment: "hi".into(),
                project_fk: None,
                uuid: None,
            },
        )
        .unwrap();
        save(dir, &build_library_snapshot(&conn).unwrap()).unwrap();

        // Empty name map: every display_name is None.
        let empty = name_map(Vec::new());
        let tl = timeline_with(dir, LIBRARY_DOC, &empty).unwrap();
        let row = &tl.changes[0];
        assert!(row.display_name.is_none());
        let (actor, hash) = (row.actor.clone(), row.hash.clone());

        // Name that actor on a member; lookup is case-insensitive, and the
        // member's endpoint id resolves as an actor too.
        let endpoint = "aa".repeat(32);
        let names = name_map(vec![Member {
            id: endpoint.to_uppercase(),
            role: Role::Read,
            name: Some("Ada".into()),
            actors: vec![actor.to_uppercase()],
        }]);
        assert_eq!(names.get(&actor).map(String::as_str), Some("Ada"));
        assert_eq!(names.get(&endpoint).map(String::as_str), Some("Ada"));
        let tl = timeline_with(dir, LIBRARY_DOC, &names).unwrap();
        assert_eq!(tl.changes[0].display_name.as_deref(), Some("Ada"));

        // The first change adds the paper and the note; both rows link.
        let diff = diff_at(&conn, dir, LIBRARY_DOC, &hash).unwrap();
        assert_eq!(diff.papers_added[0].source_fk, Some(fk));
        let note_id = SharedNote::rows(&conn, None)
            .unwrap()
            .pop()
            .unwrap()
            .note_id;
        assert_eq!(diff.notes_added[0].note_id, Some(note_id));
        // The annotation row carries its paper's title, not the raw source
        // id, and still links to the paper.
        assert_eq!(diff.annotations_added[0].title, "First");
        assert_eq!(diff.annotations_added[0].paper_sfk, Some(fk));
    }
}
