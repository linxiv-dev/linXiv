//! The change journal's documents: their ids, the library snapshot, and restore.
// The app and the headless node write them (linxiv-server's journal loop).

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::config;
use crate::error::{CoreError, Result};
use crate::models::ProjectUpdateIn;
use crate::service::{
    annotation as annotation_svc, author as author_svc, note as note_svc, paper as paper_svc,
    project as project_svc,
};
use crate::share_doc::{
    apply_content, apply_removals, build_project_snapshot, doc_history, snapshot_at,
    RemovalOutcome, ShareError, SharedAnnotation, SharedNote, SharedPaper, SharedProject,
};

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

    let mut lib_notes = note_svc::list_all(conn)?;
    lib_notes.retain(|n| n.project_id.is_none());
    let mut lib_anns = annotation_svc::list_all(conn)?;
    lib_anns.retain(|a| a.project_id.is_none());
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
