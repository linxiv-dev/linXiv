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
use crate::models::{parse_date, PaperMetadata};
use crate::service::{author as author_svc, paper as paper_svc, project as project_svc};

pub use entry::key_of;
pub(crate) use entry::{missing, Entry};
pub use model::{
    MemberMeta, PresenceMeta, ReceivedPaper, SharedAnnotation, SharedNote, SharedPaper,
    SharedProject, SharedSummary,
};

const RECEIVED_SUBDIR: &str = "received";
const E2EE_SUBDIR: &str = "e2ee";
const SHARE_EXT: &str = "automerge";
const MAX_SHARED_TEXT: usize = 256 * 1024;
pub const MAX_SHARED_ITEMS: usize = 10_000;
const MAX_SOURCE_ID: usize = 512;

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
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        })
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

/// Same status classes as before; the share text is kept.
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
    project_id: i64,
    doc_id: String,
) -> Result<SharedProject> {
    let project = project_svc::get(conn, project_id)?
        .ok_or_else(|| ShareError::NotFound(project_id.to_string()))?;
    // Batched: runs per project on every journal pass and share-sync tick, so
    // the per-paper/note/annotation lookups it replaces were the hottest N+1.
    let details = paper_svc::get_by_source_fks(conn, &project.source_fks)?;
    let paper_ids: Vec<i64> = details.iter().map(|p| p.paper_id).collect();
    let mut orcids = author_svc::paper_author_orcids(conn, &paper_ids)?;
    let mut papers = Vec::with_capacity(details.len());
    for p in details {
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

    let project_notes = SharedNote::rows(conn, Some(project_id))?;
    let project_anns = SharedAnnotation::rows(conn, Some(project_id))?;
    let fks: Vec<i64> = project_notes
        .iter()
        .map(|n| n.source_fk)
        .chain(project_anns.iter().map(|a| a.source_fk))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let source_ids = paper_svc::source_ids_by_fk(conn, &fks)?;

    let mut notes = Vec::new();
    for n in project_notes {
        // Skip notes whose source_id no longer resolves (export_import parity).
        let Some(paper_source_id) = source_ids.get(&n.source_fk) else {
            continue;
        };
        notes.push(SharedNote {
            uuid: n.uuid,
            paper_source_id: Some(paper_source_id.clone()),
            title: n.title,
            body: n.content,
            created_at: n.created_at.map(|t| t.to_string()),
            updated_at: n.updated_at.map(|t| t.to_string()),
        });
    }

    let mut annotations = Vec::new();
    for a in project_anns {
        // Unresolved source_id → skip (export_import parity).
        let Some(paper_source_id) = source_ids.get(&a.source_fk) else {
            continue;
        };
        annotations.push(SharedAnnotation {
            uuid: a.uuid,
            paper_source_id: paper_source_id.clone(),
            anchor: a.anchor,
            comment: a.comment,
            created_at: a.created_at.map(|t| t.to_string()),
            updated_at: a.updated_at.map(|t| t.to_string()),
        });
    }

    Ok(SharedProject {
        share_id: doc_id,
        name: project.name,
        description: project.description,
        color: project.color.map(i64::from),
        tags: project.project_tags,
        papers,
        notes,
        annotations,
    })
}

// ── CRDT → canonical import (reader leg) ────────────────────────────────────

/// Project a `SharedPaper` onto the metadata write DTO. Parse the published
/// date if present; fall back to today like export_import's missing-date path.
fn paper_meta(p: &SharedPaper) -> PaperMetadata {
    let published = p
        .published
        .as_deref()
        .and_then(|s| parse_date(s).ok())
        .unwrap_or_else(|| chrono::Utc::now().date_naive());
    PaperMetadata {
        version: p.version,
        tags: (!p.tags.is_empty()).then(|| p.tags.iter().map(|t| truncate_text(t)).collect()),
        author_orcids: (!p.author_orcids.is_empty()).then(|| p.author_orcids.clone()),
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
    let candidate_ids: Vec<String> = sp
        .papers
        .iter()
        .take(MAX_SHARED_ITEMS)
        .filter(|p| !p.source_id.is_empty() && p.source_id.len() <= MAX_SOURCE_ID)
        .map(|p| p.source_id.clone())
        .collect();
    let trashed = paper_svc::deleted_source_ids(conn, &candidate_ids)?;
    let mut known: HashSet<String> = paper_svc::existing_source_ids(conn, &candidate_ids)?
        .into_iter()
        .collect();
    for p in sp.papers.iter().take(MAX_SHARED_ITEMS) {
        // Identity field: skipped, never truncated.
        if p.source_id.is_empty() || p.source_id.len() > MAX_SOURCE_ID {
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
#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct RemovalOutcome {
    pub papers: usize,
    pub notes: usize,
    pub annotations: usize,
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
            let resolved: HashSet<String> = paper_svc::existing_source_ids(conn, &removed_papers)?
                .into_iter()
                .collect();
            for sid in &removed_papers {
                paper_svc::delete(conn, &paper_svc::PaperRef::source(sid.clone()))?;
            }
            out.papers = resolved.len();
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

/// Path of a published doc: `share_dir/<share_id>.automerge`.
pub fn doc_path(share_dir: &Path, share_id: &str) -> PathBuf {
    share_dir.join(format!("{share_id}.{SHARE_EXT}"))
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
    let tmp_path = share_dir.join(format!("{}.{SHARE_EXT}.tmp", sp.share_id));
    std::fs::write(&tmp_path, doc.save())?;
    std::fs::rename(&tmp_path, &final_path)?;
    Ok(doc)
}

/// Load `<share_id>.automerge` as a doc. Missing file, or a doc with no content
/// yet → `ShareError::NotFound`.
fn load_doc(share_dir: &Path, share_id: &str) -> Result<AutoCommit> {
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

// ── history (the per-change "heavyweight" summary) ──────────────────────────

/// One change's metadata: who (actor), when (unix seconds), and its place in
/// the graph (hash + deps).
#[derive(Debug, Clone, serde::Serialize)]
pub struct DocChange {
    pub hash: String,
    pub actor: String,
    pub time: i64,
    pub message: Option<String>,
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
            name: String::new(),
            description: String::new(),
            color: None,
            tags: Vec::new(),
            papers: Vec::new(),
            notes: Vec::new(),
            annotations: Vec::new(),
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

/// Summaries of every `*.automerge` doc in `share_dir`. A missing dir is an empty
/// list, not an error.
pub fn list_shared(share_dir: &Path) -> Result<Vec<SharedSummary>> {
    let entries = match std::fs::read_dir(share_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some(SHARE_EXT) {
            continue;
        }
        let Some(share_id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        // One corrupt or half-written doc must not fail the whole listing.
        let summary = match summarize(&path, share_id) {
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
fn summarize(path: &Path, share_id: &str) -> Result<SharedSummary> {
    let mut doc = AutoCommit::load(&std::fs::read(path)?).map_err(crdt)?;
    // Empty pre-first-sync e2ee placeholder: nothing here yet (mirrors `load`).
    if doc.get_heads().is_empty() {
        return Err(ShareError::NotFound(share_id.to_string()));
    }
    #[derive(autosurgeon::Hydrate)]
    struct Meta {
        share_id: String,
        name: String,
        description: String,
    }
    let meta: Meta = autosurgeon::hydrate(&doc).map_err(crdt)?;
    Ok(SharedSummary {
        share_id: meta.share_id,
        name: meta.name,
        description: meta.description,
        paper_count: list_len(&doc, "papers")?,
        note_count: list_len(&doc, "notes")?,
        annotation_count: list_len(&doc, "annotations")?,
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
}
