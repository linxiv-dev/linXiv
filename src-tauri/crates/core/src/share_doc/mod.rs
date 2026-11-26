//! Share documents: one automerge doc per share (`<share_id>.automerge`) under an
//! injected share dir. Plain shares carry no per-share secret; e2ee shares live in the
//! `e2ee/` subdir with keyhive membership. `apply_content` is additive+update only; its
//! destructive sibling is `apply_removals` (deletion propagation + restore). `save` stamps
//! every change with the pinned device actor, so `doc_history` answers who/what/when.
// No network here: linxiv-share publishes, imports and has the p2p transport.

mod entry;
mod model;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

// `save` hands back a doc, so callers need to be able to name `AutoCommit`.
pub use automerge::AutoCommit;
use automerge::ReadDoc;
use rusqlite::Connection;

use crate::error::CoreError;
use crate::models::{or_today, parse_date, PaperMetadata};
use crate::service::export_import::valid_share_id;
use crate::service::paper_ops::PaperSaved;
use crate::service::{author as author_svc, files, paper as paper_svc, project as project_svc};
use crate::storage::query::DbStatement;

pub use entry::key_of;
pub(crate) use entry::{missing, Entry};
pub use model::{
    MemberMeta, PresenceMeta, SharedAnnotation, SharedNote, SharedPaper, SharedProject,
    SharedSummary,
};
use model::{ProjectHead, SharedAnnotations, SharedNotes, SharedPapers};

const RECEIVED_SUBDIR: &str = "received";
const E2EE_SUBDIR: &str = "e2ee";
const SHARE_EXT: &str = "automerge";
const MAX_SHARED_TEXT: usize = 256 * 1024;
pub const MAX_SHARED_ITEMS: usize = 10_000;
const MAX_SOURCE_ID: usize = 512;

/// A source id a shared paper may carry: non-empty, within [`MAX_SOURCE_ID`].
fn sound_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_SOURCE_ID
}

// ── device actor (attribution) ──────────────────────────────────────────────

static DEVICE_ACTOR: std::sync::OnceLock<automerge::ActorId> = std::sync::OnceLock::new();

fn device_actor_path(data_dir: &Path) -> PathBuf {
    data_dir.join("device_actor")
}

fn stored_device_actor(data_dir: &Path) -> Option<automerge::ActorId> {
    let s = std::fs::read_to_string(device_actor_path(data_dir)).ok()?;
    automerge::ActorId::try_from(s.trim()).ok()
}

/// Load-or-mint the persistent device actor (`<data_dir>/device_actor`, hex) and
/// pin it process-wide; [`save`] stamps every change with it. First call wins;
/// returns the pinned hex either way.
pub fn init_device_actor(data_dir: &Path) -> std::io::Result<String> {
    let actor = match stored_device_actor(data_dir) {
        Some(a) => a,
        None => {
            let a = automerge::ActorId::random();
            std::fs::create_dir_all(data_dir)?;
            std::fs::write(device_actor_path(data_dir), a.to_hex_string())?;
            a
        }
    };
    Ok(DEVICE_ACTOR.get_or_init(|| actor).to_hex_string())
}

/// The device actor (hex): the pinned one, else the one stored in `data_dir`
/// (a process that never journals, like the CLI).
pub fn device_actor_hex(data_dir: &Path) -> Option<String> {
    let pinned = DEVICE_ACTOR.get().cloned();
    pinned
        .or_else(|| stored_device_actor(data_dir))
        .map(|a| a.to_hex_string())
}

pub fn truncate_text(s: &str) -> String {
    if s.len() <= MAX_SHARED_TEXT {
        s.to_string()
    } else {
        s.chars()
            .scan(0, |len, c| {
                let new_len = *len + c.len_utf8();
                if new_len <= MAX_SHARED_TEXT {
                    *len = new_len;
                    Some(c)
                } else {
                    None
                }
            })
            .collect()
    }
}

/// Lowercase hyphenated uuid (8-4-4-4-12 hex) — the form core mints and stores.
pub fn canonical_uuid(s: &str) -> bool {
    uuid::Uuid::try_parse(s).is_ok_and(|u| u.to_string() == s)
}

#[derive(Debug, thiserror::Error)]
pub enum ShareError {
    #[error("shared project not found: {0}")]
    NotFound(String),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error("share io error: {0}")]
    Io(#[from] std::io::Error),
    /// network / iroh transport failures, flattened to a message.
    #[error("transport error: {0}")]
    Transport(String),
    /// automerge / autosurgeon (de)serialization failures, flattened to a message.
    #[error("crdt error: {0}")]
    Crdt(String),
    /// blob exceeds the byte cap.
    #[error("too large: {0}")]
    TooLarge(String),
    /// invite-time conflict: the member already holds a different role.
    #[error("member already holds a different role; revoke them first, then re-invite")]
    RoleConflict,
    /// role change refused: it would remove the project's last reader.
    #[error("role change would remove the project's last reader")]
    LastReader,
}

pub type Result<T> = std::result::Result<T, ShareError>;

/// The share text is kept.
impl From<ShareError> for CoreError {
    fn from(e: ShareError) -> Self {
        let msg = e.to_string();
        match e {
            ShareError::Core(c) => c,
            ShareError::NotFound(_) => CoreError::NotFound(msg),
            ShareError::Transport(_) => CoreError::Upstream(msg),
            ShareError::TooLarge(_) => CoreError::TooLarge(msg),
            ShareError::RoleConflict | ShareError::LastReader => CoreError::Conflict(msg),
            ShareError::Io(_) | ShareError::Crdt(_) => CoreError::Internal(msg),
        }
    }
}

// ── canonical → CRDT projection ─────────────────────────────────────────────

/// Gather a canonical project's subgraph onto the CRDT model, under a caller-chosen doc id;
/// missing project → `ShareError::NotFound`. Writes nothing.
pub fn build_project_snapshot(
    conn: &Connection,
    project_fk: i64,
    doc_id: String,
) -> Result<SharedProject> {
    let head = ProjectHead { project_fk }.row(conn)?;
    let head = head.ok_or_else(|| ShareError::NotFound(project_fk.to_string()))?;
    let head = SharedProject {
        share_id: doc_id,
        ..head
    };
    snapshot(conn, head, Some(project_fk))
}

/// `head` with a project's papers, notes and annotations, or (None) the library's own.
/// One statement a list: runs per project on every journal pass and sync tick.
pub(crate) fn snapshot(
    conn: &Connection,
    head: SharedProject,
    project_fk: Option<i64>,
) -> Result<SharedProject> {
    let papers = SharedPapers { project_fk }.rows(conn)?;
    let paper_ids: Vec<i64> = papers.iter().map(|p| p.paper_id).collect();
    let mut orcids = author_svc::paper_author_orcids(conn, &paper_ids)?;
    let papers = papers.into_iter().map(|p| SharedPaper {
        author_orcids: orcids.remove(&p.paper_id).unwrap_or_default(),
        ..p.paper
    });
    Ok(SharedProject {
        papers: papers.collect(),
        notes: SharedNotes { project_fk }.rows(conn)?,
        annotations: SharedAnnotations { project_fk }.rows(conn)?,
        ..head
    })
}

// ── CRDT → canonical import (reader leg) ────────────────────────────────────

/// Project a `SharedPaper` onto the metadata write DTO. Parse the published
/// date if present; fall back to today like export_import's missing-date path.
fn paper_meta(p: &SharedPaper) -> PaperMetadata {
    let published = or_today(p.published.as_deref().and_then(|s| parse_date(s).ok()));
    PaperMetadata {
        version: p.version,
        tags: (!p.tags.is_empty()).then(|| p.tags.iter().map(|t| truncate_text(t)).collect()),
        author_orcids: (!p.author_orcids.is_empty()).then(|| p.author_orcids.clone()),
        source: None,
        ..PaperMetadata::new(
            &p.source_id,
            truncate_text(&p.title),
            p.authors.iter().map(|a| truncate_text(a)).collect(),
            published,
            truncate_text(&p.summary),
        )
    }
}

/// Additive apply shared by import and restore: papers created/tag-merged (+
/// linked when scoped to a project), notes/annotations upserted by uuid.
/// `untrash` restores locally-trashed papers instead of skipping them (library
/// restore); imports keep "a trashed paper stays trashed". `force` makes the
/// snapshot authoritative for note/annotation text, reverting edits made after
/// the restore point that import's local-newer guard would keep.
pub fn apply_content(
    conn: &mut Connection,
    sp: &SharedProject,
    project_fk: Option<i64>,
    untrash: bool,
    force: bool,
) -> Result<()> {
    let mut linked: Vec<String> = Vec::new();
    // Two bulk queries up front instead of two per paper. Nothing in the loop
    // trashes papers, and each save inserts into `known`, so dupes stay current.
    let papers = sp.papers.iter().take(MAX_SHARED_ITEMS);
    let source_ids: Vec<String> = papers
        .clone()
        .filter(|p| sound_id(&p.source_id))
        .map(|p| p.source_id.clone())
        .collect();
    let trashed = paper_svc::DeletedIds {
        source_ids: &source_ids,
    };
    let trashed: HashSet<String> = trashed.scalars(conn)?.into_iter().collect();
    let known = PaperSaved { source_ids }.scalars(conn)?;
    let mut known: HashSet<String> = known.into_iter().collect();
    for p in papers {
        // Identity field: skipped, never truncated.
        if !sound_id(&p.source_id) {
            tracing::warn!(
                "share import: skipping paper with invalid source_id ({} bytes)",
                p.source_id.len()
            );
            continue;
        }
        if trashed.contains(&p.source_id) {
            if !untrash {
                continue;
            }
            paper_svc::restore(conn, &paper_svc::PaperRef::source(p.source_id.clone()))?;
        }
        if !known.contains(&p.source_id) {
            // Not in DB — `known` omits trashed, so restores land here too.
            // Creates the paper root, so linking below resolves.
            paper_svc::save_paper_metadata(conn, &paper_meta(p), None)?;
            known.insert(p.source_id.clone());
        } else if !p.tags.is_empty() {
            let truncated_tags: Vec<_> = p.tags.iter().map(|t| truncate_text(t)).collect();
            paper_svc::add_paper_tags(conn, &p.source_id, &truncated_tags)?;
        }
        linked.push(p.source_id.clone());
    }
    if let Some(fk) = project_fk {
        if !linked.is_empty() {
            project_svc::link_imported(conn, fk, &linked)?;
        }
    }
    let linked: HashSet<&str> = linked.iter().map(String::as_str).collect();

    upsert(conn, &sp.notes, &linked, project_fk, force)?;
    upsert(conn, &sp.annotations, &linked, project_fk, force)
}

/// Entries onto their rows by uuid; a new one needs a paper in `linked`.
fn upsert<E: Entry>(
    conn: &mut Connection,
    entries: &[E],
    linked: &HashSet<&str>,
    project_fk: Option<i64>,
    force: bool,
) -> Result<()> {
    let rows = E::rows(conn, project_fk)?;
    let by_uuid: HashMap<_, &E::Row> = rows.iter().map(|r| (E::stamp(r).0, r)).collect();
    for e in entries.iter().take(MAX_SHARED_ITEMS) {
        let Some(uuid) = key_of(e) else { continue };
        if let Some(row) = by_uuid.get(&&*uuid) {
            // Skip when the local row is newer than the remote entry — unless
            // the snapshot is authoritative (restore).
            let local = E::stamp(row).1.map(|t| t.to_string());
            let local_newer = matches!((&local, e.updated_at()), (Some(l), Some(r)) if l > r);
            if force || !local_newer {
                e.update(conn, row)?;
            }
            continue;
        }
        if !canonical_uuid(&uuid) {
            tracing::warn!(
                "share import: skipping {} with malformed uuid {uuid:?}",
                E::KIND
            );
            continue;
        }
        if E::taken(conn, &uuid)? {
            tracing::warn!(
                "share import: skipping {}, uuid {uuid} taken outside this project",
                E::KIND
            );
            continue;
        }
        // Creatable only on a paper this import linked.
        let Some(paper) = e.paper().filter(|p| linked.contains(p)) else {
            continue;
        };
        let source_fk = paper_svc::ensure_paper_root(conn, paper)?;
        e.create(conn, source_fk, project_fk)?;
    }
    Ok(())
}

/// What a destructive apply removed — sync logs and restore receipts surface it.
#[derive(Debug, Default, PartialEq, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct RemovalOutcome {
    #[serde(rename = "removed_papers")]
    pub papers: usize,
    #[serde(rename = "removed_notes")]
    pub notes: usize,
    #[serde(rename = "removed_annotations")]
    pub annotations: usize,
    #[serde(rename = "removed_tags")]
    pub tags: usize,
}

impl RemovalOutcome {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Destructive sibling of the additive import: remove what `fresh` lost relative
/// to `prior`. Project scope unlinks papers and subtracts project tags; library
/// scope (None) trashes them. Notes/annotations delete by uuid within the scope.
/// Local-only additions (never in `prior`) are untouched.
pub fn apply_removals(
    conn: &mut Connection,
    prior: &SharedProject,
    fresh: &SharedProject,
    project_fk: Option<i64>,
) -> Result<RemovalOutcome> {
    let mut out = RemovalOutcome::default();

    let removed_papers: Vec<String> = missing(&prior.papers, &fresh.papers)
        .filter(|p| !p.source_id.is_empty())
        .map(|p| p.source_id.clone())
        .collect();
    match project_fk {
        Some(fk) => {
            out.papers = removed_papers.len();
            if !removed_papers.is_empty() {
                // Only resolved ids count: one the import skipped isn't here.
                let failed = project_svc::remove_papers(conn, fk, &removed_papers)?;
                out.papers -= failed.len();
            }
            let removed_tags: Vec<String> = missing(&prior.tags, &fresh.tags).cloned().collect();
            out.tags = removed_tags.len();
            if !removed_tags.is_empty() {
                project_svc::remove_project_tags(conn, fk, &removed_tags)?;
            }
        }
        None => {
            let source_ids = removed_papers.clone();
            out.papers = PaperSaved { source_ids }.scalars::<String>(conn)?.len();
            for sid in &removed_papers {
                paper_svc::delete(conn, &paper_svc::PaperRef::source(sid.clone()))?;
            }
        }
    }

    out.notes = remove(conn, &prior.notes, &fresh.notes, project_fk)?;
    out.annotations = remove(conn, &prior.annotations, &fresh.annotations, project_fk)?;
    Ok(out)
}

/// Deletes the rows of the entries `fresh` lost; how many.
fn remove<E: Entry>(
    conn: &Connection,
    prior: &[E],
    fresh: &[E],
    project_fk: Option<i64>,
) -> Result<usize> {
    let lost: HashSet<_> = missing(prior, fresh).filter_map(key_of).collect();
    let mut rows = E::rows(conn, project_fk)?;
    rows.retain(|row| lost.contains(E::stamp(row).0));
    for row in &rows {
        E::delete(conn, row)?;
    }
    Ok(rows.len())
}

// ── persistence (the store) ─────────────────────────────────────────────────

/// The directory received mirrors are materialized under.
pub fn received_dir(share_dir: &Path) -> PathBuf {
    share_dir.join(RECEIVED_SUBDIR)
}

/// Hoster-published e2ee docs: `share_dir/e2ee/<id>.automerge`.
pub fn e2ee_dir(share_dir: &Path) -> PathBuf {
    share_dir.join(E2EE_SUBDIR)
}

/// Reader mirrors of e2ee shares: `share_dir/e2ee/received/<id>.automerge`.
pub fn e2ee_received_dir(share_dir: &Path) -> PathBuf {
    e2ee_dir(share_dir).join(RECEIVED_SUBDIR)
}

/// Where each role's docs are: hosted, received, then the same for e2ee.
pub fn doc_dirs(share_dir: &Path) -> [PathBuf; 4] {
    let e2ee = e2ee_dir(share_dir);
    let received = [received_dir(share_dir), received_dir(&e2ee)];
    let [plain, sealed] = received;
    [share_dir.to_path_buf(), plain, e2ee, sealed]
}

/// The dir holding this share's doc, in any role; 404 when none does.
pub fn doc_dir(share_dir: &Path, share_id: &str) -> crate::error::Result<PathBuf> {
    check_share_id(share_id)?;
    let mut dirs = doc_dirs(share_dir).into_iter();
    dirs.find(|d| has_doc(d, share_id))
        .ok_or_else(|| share_not_found(share_id))
}

pub fn share_not_found(share_id: &str) -> CoreError {
    CoreError::NotFound(format!("share {share_id:?} not found"))
}

/// `NotFound` for an id that can't name a share.
pub fn check_id(share_id: &str) -> Result<()> {
    match valid_share_id(share_id) {
        true => Ok(()),
        false => Err(ShareError::NotFound(share_id.to_string())),
    }
}

/// [`check_id`], with a route's 404.
pub fn check_share_id(share_id: &str) -> crate::error::Result<()> {
    check_id(share_id).map_err(|_| share_not_found(share_id))
}

/// `dir/<id>.<ext>`: a share's file in one of its directories.
pub fn id_file(dir: &Path, id: &str, ext: &str) -> PathBuf {
    dir.join(format!("{id}.{ext}"))
}

/// Path of a published doc: `share_dir/<share_id>.automerge`.
pub fn doc_path(share_dir: &Path, share_id: &str) -> PathBuf {
    id_file(share_dir, share_id, SHARE_EXT)
}

pub fn has_doc(share_dir: &Path, share_id: &str) -> bool {
    doc_path(share_dir, share_id).is_file()
}

/// A CRDT (de)serialization failure as a [`ShareError`].
pub fn crdt<E: std::fmt::Display>(e: E) -> ShareError {
    ShareError::Crdt(e.to_string())
}

/// Reconcile `sp` into `<share_id>.automerge`: republish extends the on-disk
/// doc's history, missing/unloadable → fresh. Returns it for registry reuse.
pub fn save(share_dir: &Path, sp: &SharedProject) -> Result<AutoCommit> {
    save_with(share_dir, sp, DEVICE_ACTOR.get().cloned())
}

/// [`save`] stamped as `actor_hex` instead of this device's actor — e.g. an
/// authenticated remote member's endpoint id, for writes made on their behalf.
pub fn save_as(share_dir: &Path, sp: &SharedProject, actor_hex: &str) -> Result<AutoCommit> {
    let actor = automerge::ActorId::try_from(actor_hex).map_err(crdt)?;
    save_with(share_dir, sp, Some(actor))
}

fn save_with(
    share_dir: &Path,
    sp: &SharedProject,
    actor: Option<automerge::ActorId>,
) -> Result<AutoCommit> {
    std::fs::create_dir_all(share_dir)?;
    let final_path = doc_path(share_dir, &sp.share_id);
    let mut doc = std::fs::read(&final_path)
        .ok()
        .and_then(|bytes| AutoCommit::load(&bytes).ok())
        .unwrap_or_default();
    let before = doc.get_heads();
    if let Some(actor) = actor {
        doc.set_actor(actor);
    }
    autosurgeon::reconcile(&mut doc, sp).map_err(crdt)?;
    // Stamp the change with wall-clock time (automerge's default is 0) so
    // history is dated. An op-less reconcile commits to nothing, so the
    // no-op skip below still holds.
    doc.commit_with(
        automerge::transaction::CommitOptions::default().with_time(chrono::Utc::now().timestamp()),
    );
    // No-op reconcile (heads unchanged) and the file is on disk: skip the write.
    if doc.get_heads() == before && final_path.is_file() {
        return Ok(doc);
    }
    // Write to a sibling temp file then rename.
    files::replace(&final_path, &doc.save())?;
    Ok(doc)
}

/// A stored doc; `NotFound` for an invalid id, and when there is none or it holds nothing.
pub fn load_doc(share_dir: &Path, share_id: &str) -> Result<AutoCommit> {
    check_id(share_id)?;
    let bytes = match std::fs::read(doc_path(share_dir, share_id)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ShareError::NotFound(share_id.to_string()))
        }
        Err(e) => return Err(e.into()),
    };
    let mut doc = AutoCommit::load(&bytes).map_err(crdt)?;
    // Hydrating an empty doc fails with "unexpected None", but an e2ee mirror
    // is an empty placeholder until its first sync: nothing yet, not a fault.
    if doc.get_heads().is_empty() {
        return Err(ShareError::NotFound(share_id.to_string()));
    }
    Ok(doc)
}

/// Load `<share_id>.automerge` and hydrate it back into a `SharedProject`.
pub fn load(share_dir: &Path, share_id: &str) -> Result<SharedProject> {
    autosurgeon::hydrate(&load_doc(share_dir, share_id)?).map_err(crdt)
}

/// [`load`], with no doc there yet as `None`.
pub fn load_opt(share_dir: &Path, share_id: &str) -> Result<Option<SharedProject>> {
    match load(share_dir, share_id) {
        Err(ShareError::NotFound(_)) => Ok(None),
        found => found.map(Some),
    }
}

// ── history (the per-change "heavyweight" summary) ──────────────────────────

/// One change's metadata: who (actor), when (unix seconds), and its place in
/// the graph (hash + deps).
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct DocChange {
    pub hash: String,
    pub actor: String,
    /// Unix seconds; 0 on changes written before timestamps landed.
    pub time: i64,
    pub message: Option<String>,
    #[serde(skip)]
    pub deps: Vec<String>,
}

/// Full change log of `<doc_id>.automerge`, oldest first.
pub fn doc_history(dir: &Path, doc_id: &str) -> Result<Vec<DocChange>> {
    let mut doc = load_doc(dir, doc_id)?;
    Ok(doc
        .get_changes(&[])
        .iter()
        .map(|c| DocChange {
            hash: c.hash().to_string(),
            actor: c.actor_id().to_hex_string(),
            time: c.timestamp(),
            message: c.message().map(str::to_string),
            deps: c.deps().iter().map(|d| d.to_string()).collect(),
        })
        .collect())
}

/// Hydrate the doc's state as of `heads`. Empty `heads` = the pre-first-change
/// empty project (the diff baseline for a doc's very first change).
pub fn snapshot_at(dir: &Path, doc_id: &str, heads: &[String]) -> Result<SharedProject> {
    if heads.is_empty() {
        return Ok(SharedProject {
            share_id: doc_id.to_string(),
            ..Default::default()
        });
    }
    let mut doc = load_doc(dir, doc_id)?;
    let hashes = heads
        .iter()
        .map(|h| h.parse::<automerge::ChangeHash>().map_err(crdt))
        .collect::<Result<Vec<_>>>()?;
    let fork = doc.fork_at(&hashes).map_err(crdt)?;
    autosurgeon::hydrate(&fork).map_err(crdt)
}

/// Ids of the docs in `dir`; a missing dir has none. What can't be read is logged.
pub fn doc_ids(dir: &Path) -> Vec<String> {
    let log = |e: &std::io::Error| tracing::warn!("share docs in {}: {e}", dir.display());
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        entries => entries.inspect_err(log),
    };
    let paths = entries.into_iter().flatten();
    let paths = paths.filter_map(|entry| Some(entry.inspect_err(log).ok()?.path()));
    paths
        .filter(|path| path.extension().is_some_and(|e| e == SHARE_EXT))
        .filter_map(|path| path.file_stem()?.to_str().map(String::from))
        .filter(|id| valid_share_id(id))
        .collect()
}

/// Summaries of every doc in `share_dir`.
pub fn list_shared(share_dir: &Path) -> Result<Vec<SharedSummary>> {
    let mut out = Vec::new();
    for share_id in doc_ids(share_dir) {
        // One corrupt or half-written doc must not fail the whole listing.
        let summary = match summarize(share_dir, &share_id) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("share list: skipping unreadable doc {share_id}: {e}");
                continue;
            }
        };
        // Skip a doc whose hydrated id doesn't match its filename stem (e.g. a
        // fresh pre-first-sync e2ee mirror hydrates to an empty share_id).
        if summary.share_id != share_id {
            tracing::warn!("share list: skipping mismatched doc {share_id}");
            continue;
        }
        out.push(summary);
    }
    Ok(out)
}

/// A doc's listing summary: only `share_id`/`name`/`description` are hydrated and
/// subgraphs are counted by list length — never materializes bodies/anchors like a
/// full `load`.
fn summarize(share_dir: &Path, share_id: &str) -> Result<SharedSummary> {
    let doc = load_doc(share_dir, share_id)?;
    #[derive(autosurgeon::Hydrate)]
    struct Meta {
        share_id: String,
        name: String,
        description: String,
    }
    let meta: Meta = autosurgeon::hydrate(&doc).map_err(crdt)?;
    // A doc without the annotations list can't be loaded, so it isn't listed.
    list_len(&doc, "annotations")?;
    Ok(SharedSummary {
        share_id: meta.share_id,
        name: meta.name,
        description: Some(meta.description).filter(|d| !d.is_empty()),
        paper_count: list_len(&doc, "papers")?,
        note_count: list_len(&doc, "notes")?,
        tag_count: list_len(&doc, "tags")?,
    })
}

/// Length of a top-level list in the doc; a missing or non-list key is a
/// malformed doc (the listing skips it), matching hydrate's failure on it.
fn list_len(doc: &AutoCommit, key: &str) -> Result<usize> {
    match doc.get(automerge::ROOT, key).map_err(crdt)? {
        Some((automerge::Value::Object(automerge::ObjType::List), id)) => Ok(doc.length(&id)),
        _ => Err(ShareError::Crdt(format!("doc has no {key} list"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An e2ee mirror written before its first sync holds an empty doc; loading
    /// it must be NotFound, not a "crdt error: unexpected None" 500.
    #[test]
    fn empty_doc_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let id = "11111111-2222-4333-8444-555555555555";
        std::fs::write(doc_path(dir.path(), id), AutoCommit::new().save()).unwrap();
        match load(dir.path(), id) {
            Err(ShareError::NotFound(got)) => assert_eq!(got, id),
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn missing_dir_lists_empty() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("does-not-exist");
        assert!(list_shared(&absent).unwrap().is_empty());
    }

    #[test]
    fn doc_without_annotations_is_not_listed() {
        use automerge::transaction::Transactable;
        let dir = tempfile::tempdir().unwrap();
        let id = "11111111-2222-4333-8444-555555555555";
        let sp = SharedProject {
            share_id: id.into(),
            ..Default::default()
        };
        let mut doc = save(dir.path(), &sp).unwrap();
        assert_eq!(list_shared(dir.path()).unwrap().len(), 1);
        doc.delete(automerge::ROOT, "annotations").unwrap();
        std::fs::write(doc_path(dir.path(), id), doc.save()).unwrap();
        assert!(list_shared(dir.path()).unwrap().is_empty());
    }
}
