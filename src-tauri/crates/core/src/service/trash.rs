//! Trash ops: list, restore and hard-delete soft-deleted papers and projects.
//!
//! Rows carry the FULL data: papers are `DeletedPaperDetails` as-is, projects
//! the canonical `ProjectOut` plus an explicit `deleted_at`.

use chrono::NaiveDateTime;
use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::Result;
use crate::models::ProjectOut;
use crate::op::{register_op, Host, Op};
use crate::service::paper::{self as svc_paper, DeletedPaperDetails, PaperRef};
use crate::service::project::{self as svc_project, Project};

/// One soft-deleted project: the canonical `ProjectOut` fields (flattened)
/// plus the deletion time (`delete()` overwrites `archived_at` with it).
#[derive(Debug, Serialize, JsonSchema, ts_rs::TS)]
pub struct TrashedProjectRow {
    #[serde(flatten)]
    pub project: ProjectOut,
    pub deleted_at: Option<NaiveDateTime>,
}

/// `{"papers": [...], "projects": [...]}`, newest-trashed first on both.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct TrashListing {
    pub papers: Vec<DeletedPaperDetails>,
    pub projects: Vec<TrashedProjectRow>,
}

/// List soft-deleted papers and projects.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/trash", run = list_trash, remote = Read, alias(mcp = list_trash))]
pub struct TrashList {}

/// Everything currently in the trash, in the canonical listing shape.
pub fn list_trash(conn: &Connection) -> Result<TrashListing> {
    Ok(TrashListing {
        papers: svc_paper::list_deleted(conn)?,
        projects: {
            let deleted = svc_project::list_deleted(conn)?;
            let deleted_ats: Vec<_> = deleted.iter().map(|p| p.archived_at).collect();
            svc_project::to_out_many(conn, deleted)?
                .into_iter()
                .zip(deleted_ats)
                .map(|(project, deleted_at)| TrashedProjectRow {
                    project,
                    deleted_at,
                })
                .collect()
        },
    })
}

/// [`TrashRestore`] reply.
#[derive(Debug, Serialize, JsonSchema, ts_rs::TS)]
pub struct RestoredPaper {
    pub ok: bool,
    pub restored: String,
    pub pdf_path: Option<String>,
    pub project_fks: Vec<i64>,
}

/// Restore a soft-deleted paper; 404 unless it is in the trash.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/trash/{source_id..}/restore", verb = restore, run = restore, remote = Write,
     alias(paper, restore), alias(mcp = restore_paper))]
pub struct TrashRestore {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
}

pub fn restore(conn: &mut Connection, p: &TrashRestore) -> Result<RestoredPaper> {
    let source_id = svc_paper::canonical_source_id(conn, &p.source_id);
    svc_paper::require_trashed(conn, &source_id)?;
    let (pdf_path, project_fks) = svc_paper::restore(conn, &PaperRef::source(source_id.clone()))?;
    Ok(RestoredPaper {
        ok: true,
        restored: source_id,
        pdf_path,
        project_fks,
    })
}

/// [`TrashHardDelete`] reply.
#[derive(Debug, Serialize, JsonSchema, ts_rs::TS)]
pub struct HardDeletedPaper {
    pub ok: bool,
    pub hard_deleted: String,
}

/// Permanently delete a trashed paper and its managed PDF.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/trash/{source_id..}", verb = hard_delete, run = hard_delete, remote = Write,
     alias(mcp = trash_hard_delete_paper))]
pub struct TrashHardDelete {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Skip the trash: delete even if the paper is active. Irreversible.
    #[arg(long)]
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub force: bool,
}

pub async fn hard_delete(host: Host, p: TrashHardDelete) -> Result<HardDeletedPaper> {
    let (source_id, pdf) = host
        .blocking(move |conn| {
            let source_id = svc_paper::canonical_source_id(conn, &p.source_id);
            if p.force {
                svc_paper::resolve_source_fk(conn, &source_id)?;
            } else {
                svc_paper::require_trashed(conn, &source_id)?;
            }
            // None is "no PDF on record", not a miss: the guard above found the paper.
            let pdf = svc_paper::hard_delete(conn, &PaperRef::source(source_id.clone()))?;
            Ok((source_id, pdf))
        })
        .await?;
    if let Some(pdf) = pdf {
        crate::service::files::remove_managed_pdf(&host.pdf_dir, std::path::Path::new(&pdf));
    }
    Ok(HardDeletedPaper {
        ok: true,
        hard_deleted: source_id,
    })
}

/// [`TrashRestoreProject`] reply.
#[derive(Debug, Serialize, JsonSchema, ts_rs::TS)]
pub struct RestoredProject {
    pub ok: bool,
    pub restored_project_id: i64,
}

/// Restore a soft-deleted project; 400 unless it is in the trash.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/trash/projects/{project_id}/restore", verb = restore_project,
     run = restore_project, remote = Write, alias(mcp = restore_project_from_trash))]
pub struct TrashRestoreProject {
    /// Numeric project id.
    pub project_id: i64,
}

pub fn restore_project(conn: &Connection, p: &TrashRestoreProject) -> Result<RestoredProject> {
    svc_project::require_trashed(conn, p.project_id)?;
    svc_project::restore(
        conn,
        &Project {
            project_fk: Some(p.project_id),
        },
    )?;
    Ok(RestoredProject {
        ok: true,
        restored_project_id: p.project_id,
    })
}

/// [`TrashHardDeleteProject`] reply.
#[derive(Debug, Serialize, JsonSchema, ts_rs::TS)]
pub struct HardDeletedProject {
    pub ok: bool,
    pub hard_deleted_project_id: i64,
}

/// Permanently delete a trashed project; its papers are kept.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/trash/projects/{project_id}", verb = hard_delete_project,
     run = hard_delete_project, remote = Write, alias(mcp = hard_delete_project_from_trash))]
pub struct TrashHardDeleteProject {
    /// Numeric project id.
    pub project_id: i64,
    /// Skip the trash: delete even if the project is active. Irreversible.
    #[arg(long)]
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub force: bool,
}

pub fn hard_delete_project(
    conn: &mut Connection,
    p: &TrashHardDeleteProject,
) -> Result<HardDeletedProject> {
    if p.force {
        svc_project::require(conn, p.project_id)?;
    } else {
        svc_project::require_trashed(conn, p.project_id)?;
    }
    svc_project::hard_delete(
        conn,
        &Project {
            project_fk: Some(p.project_id),
        },
    )?;
    Ok(HardDeletedProject {
        ok: true,
        hard_deleted_project_id: p.project_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wire-shape pin: exact keys of the four mutation receipts.
    #[test]
    fn trash_receipt_wire_shapes() {
        assert_eq!(
            serde_json::to_string(&RestoredPaper {
                ok: true,
                restored: "arxiv:1".into(),
                pdf_path: None,
                project_fks: vec![2],
            })
            .unwrap(),
            r#"{"ok":true,"restored":"arxiv:1","pdf_path":null,"project_fks":[2]}"#
        );
        assert_eq!(
            serde_json::to_string(&HardDeletedPaper {
                ok: true,
                hard_deleted: "arxiv:1".into(),
            })
            .unwrap(),
            r#"{"ok":true,"hard_deleted":"arxiv:1"}"#
        );
        assert_eq!(
            serde_json::to_string(&RestoredProject {
                ok: true,
                restored_project_id: 5,
            })
            .unwrap(),
            r#"{"ok":true,"restored_project_id":5}"#
        );
        assert_eq!(
            serde_json::to_string(&HardDeletedProject {
                ok: true,
                hard_deleted_project_id: 5,
            })
            .unwrap(),
            r#"{"ok":true,"hard_deleted_project_id":5}"#
        );
    }

    /// Wire-shape pin: exact keys of both row types and the envelope.
    #[test]
    fn trash_listing_wire_shape() {
        let listing = TrashListing {
            papers: vec![DeletedPaperDetails {
                source_fk: 1,
                source_id: "arxiv:1".into(),
                title: "T".into(),
                authors: vec!["A".into()],
                published: None,
                deleted_at: None,
                pdf_path: None,
                had_pdf: true,
                project_fks: vec![5],
            }],
            projects: vec![TrashedProjectRow {
                project: crate::models::ProjectOut {
                    id: 5,
                    name: "P".into(),
                    description: String::new(),
                    color_hex: None,
                    project_tags: vec![],
                    source_ids: vec!["arxiv:1".into(), "arxiv:2".into()],
                    paper_count: 2,
                    status: crate::models::Status::Deleted,
                    created_at: None,
                    updated_at: None,
                    archived_at: None,
                    share_id: None,
                },
                deleted_at: None,
            }],
        };
        assert_eq!(
            serde_json::to_string(&listing).unwrap(),
            concat!(
                r#"{"papers":[{"source_fk":1,"source_id":"arxiv:1","title":"T","authors":["A"],"#,
                r#""published":null,"deleted_at":null,"pdf_path":null,"had_pdf":true,"project_fks":[5]}],"#,
                r#""projects":[{"id":5,"name":"P","description":"","color_hex":null,"project_tags":[],"#,
                r#""source_ids":["arxiv:1","arxiv:2"],"paper_count":2,"status":"deleted","created_at":null,"#,
                r#""updated_at":null,"archived_at":null,"share_id":null,"deleted_at":null}]}"#
            )
        );
    }
}
