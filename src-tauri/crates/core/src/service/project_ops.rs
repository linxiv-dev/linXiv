//! Project ops: lifecycle, paper membership and project tags.

use std::collections::HashSet;

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{ProjectIn, ProjectOut, ProjectUpdateIn, Status};
use crate::op::{register_op, Op};
use crate::service::paper as svc_paper;
use crate::service::project::{self as svc, PaperMembershipReceipt, Project, Projects};
use crate::service::tag::clean_tags;
use crate::service::trash::RestoredProject;

/// `--status` parser: `Status: FromStr` owns the message.
fn status_arg(s: &str) -> Result<Status> {
    s.parse()
}

/// Trimmed name; blank is a validation error.
fn clean_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(CoreError::Validation("name cannot be blank".into()));
    }
    Ok(name.to_string())
}

/// `""` means no color; anything else must be hex.
fn parse_color(hex: &str) -> Result<Option<i32>> {
    if hex.is_empty() {
        return Ok(None);
    }
    svc::color_from_hex(hex)
        .map(Some)
        .map_err(|_| CoreError::Validation("Invalid color_hex".into()))
}

fn by_id(project_id: i64) -> Project {
    Project {
        project_fk: Some(project_id),
    }
}

fn out(conn: &Connection, project_id: i64) -> Result<ProjectOut> {
    svc::to_out(conn, svc::get_required(conn, project_id)?)
}

/// List projects; no status lists active and archived.
// Differs by design: a bare array (weblx reads it).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/projects", run = list, remote = Read)]
pub struct ProjectList {
    /// active, archived, or deleted
    #[arg(long, value_parser = status_arg)]
    pub status: Option<Status>,
}

pub fn list(conn: &Connection, p: &ProjectList) -> Result<Vec<ProjectOut>> {
    let mut projects = svc::get_many(
        conn,
        &Projects {
            status: p.status,
            ..Default::default()
        },
    )?;
    projects.retain(|d| d.id.is_some() && (p.status.is_some() || d.status != Status::Deleted));
    svc::to_out_many(conn, projects)
}

/// Get one project by id.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/projects/{project_id}", run = get, remote = Read)]
pub struct ProjectGet {
    /// Numeric project id.
    pub project_id: i64,
}

pub fn get(conn: &Connection, p: &ProjectGet) -> Result<ProjectOut> {
    out(conn, p.project_id)
}

/// Create a project; returns the stored row.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/projects", run = create, remote = Write)]
pub struct ProjectCreate {
    /// Project name.
    pub name: String,
    /// Project description.
    #[arg(long, default_value = "")]
    #[serde(default)]
    #[ts(as = "Option<String>", optional)]
    pub description: String,
    /// Hex color (e.g. #4f86f7); empty means none.
    #[arg(long = "color")]
    pub color_hex: Option<String>,
    /// Project tags.
    #[arg(long = "tags", num_args = 0..)]
    #[serde(default)]
    #[ts(as = "Option<Vec<String>>", optional)]
    pub project_tags: Vec<String>,
}

pub fn create(conn: &mut Connection, p: &ProjectCreate) -> Result<ProjectOut> {
    let pin = ProjectIn {
        name: clean_name(&p.name)?,
        description: p.description.trim().to_string(),
        color: parse_color(p.color_hex.as_deref().unwrap_or(""))?,
        tags: p.project_tags.clone(),
        source_fks: Vec::new(),
    };
    let id = svc::create(conn, &pin)?;
    out(conn, id)
}

/// Update project fields; returns the updated row.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(PATCH "/api/projects/{project_id}", run = update, remote = Write)]
pub struct ProjectUpdate {
    /// Numeric project id.
    pub project_id: i64,
    /// New name.
    #[arg(long)]
    pub name: Option<String>,
    /// New description.
    #[arg(long)]
    pub description: Option<String>,
    /// Hex color (e.g. #4f86f7); empty clears it.
    #[arg(long = "color")]
    pub color_hex: Option<String>,
    /// Project tags (replaces existing; pass no values to clear).
    #[arg(long = "tags", num_args = 0..)]
    pub project_tags: Option<Vec<String>>,
    /// active, archived, or deleted
    #[arg(long, value_parser = status_arg)]
    pub status: Option<Status>,
}

pub fn update(conn: &mut Connection, p: &ProjectUpdate) -> Result<ProjectOut> {
    let upd = ProjectUpdateIn {
        project_fk: p.project_id,
        name: p.name.as_deref().map(clean_name).transpose()?,
        description: p.description.as_deref().map(|d| d.trim().to_string()),
        color: p.color_hex.as_deref().map(parse_color).transpose()?,
        project_tags: p.project_tags.clone(),
        status: p.status,
    };
    svc::update(conn, &upd)?;
    out(conn, p.project_id)
}

/// [`ProjectDelete`] reply.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct DeletedProject {
    pub deleted_project_id: i64,
}

/// Soft-delete a project (moves it to the trash).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/projects/{project_id}", run = delete, remote = Write)]
pub struct ProjectDelete {
    /// Numeric project id.
    pub project_id: i64,
}

pub fn delete(conn: &Connection, p: &ProjectDelete) -> Result<DeletedProject> {
    svc::require(conn, p.project_id)?;
    svc::delete(conn, &by_id(p.project_id))?;
    Ok(DeletedProject {
        deleted_project_id: p.project_id,
    })
}

/// [`ProjectArchive`] reply.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct ArchivedProject {
    pub archived_project_id: i64,
}

/// Archive a project (read-only, still listed).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/archive", verb = archive, run = archive, remote = Write)]
pub struct ProjectArchive {
    /// Numeric project id.
    pub project_id: i64,
}

pub fn archive(conn: &Connection, p: &ProjectArchive) -> Result<ArchivedProject> {
    svc::require(conn, p.project_id)?;
    svc::archive(conn, &by_id(p.project_id))?;
    Ok(ArchivedProject {
        archived_project_id: p.project_id,
    })
}

/// Restore an archived or deleted project to active.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/restore", verb = restore, run = restore, remote = Write)]
pub struct ProjectRestore {
    /// Numeric project id.
    pub project_id: i64,
}

pub fn restore(conn: &Connection, p: &ProjectRestore) -> Result<RestoredProject> {
    svc::require(conn, p.project_id)?;
    svc::restore(conn, &by_id(p.project_id))?;
    Ok(RestoredProject {
        ok: true,
        restored_project_id: p.project_id,
    })
}

/// Add a paper to a project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/papers", verb = add_paper, run = add_paper,
     remote = Write)]
pub struct ProjectAddPaper {
    /// Numeric project id.
    pub project_id: i64,
    /// Paper source id; a bare id resolves.
    pub source_id: String,
}

pub fn add_paper(conn: &Connection, p: &ProjectAddPaper) -> Result<PaperMembershipReceipt> {
    let sid = svc_paper::canonical_source_id(conn, &p.source_id);
    svc::add_paper(conn, p.project_id, &sid)
}

/// [`ProjectAddPapers`] reply: partial success, unknown ids land in `failed`.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct AddedPapers {
    pub project_id: i64,
    pub ok: bool,
    pub added: Vec<String>,
    pub failed: Vec<String>,
}

/// Add several papers to a project in one call.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/papers/bulk", verb = add_papers, run = add_papers,
     remote = Write)]
pub struct ProjectAddPapers {
    /// Numeric project id.
    pub project_id: i64,
    /// Paper source ids; bare ids resolve.
    #[arg(required = true, num_args = 1..)]
    pub source_ids: Vec<String>,
}

pub fn add_papers(conn: &Connection, p: &ProjectAddPapers) -> Result<AddedPapers> {
    // `failed` comes back deduped, so dedup here too, or `added` double-counts.
    let mut seen = HashSet::new();
    let ids: Vec<String> = p
        .source_ids
        .iter()
        .map(|s| svc_paper::canonical_source_id(conn, s))
        .filter(|s| seen.insert(s.clone()))
        .collect();
    let failed = svc::add_papers(conn, p.project_id, &ids)?;
    let added = ids.into_iter().filter(|s| !failed.contains(s)).collect();
    Ok(AddedPapers {
        project_id: p.project_id,
        ok: failed.is_empty(),
        added,
        failed,
    })
}

/// Remove a paper from a project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/projects/{project_id}/papers/{source_id}", verb = remove_paper,
     run = remove_paper, remote = Write)]
pub struct ProjectRemovePaper {
    /// Numeric project id.
    pub project_id: i64,
    /// Paper source id; a bare id resolves.
    pub source_id: String,
}

pub fn remove_paper(conn: &Connection, p: &ProjectRemovePaper) -> Result<PaperMembershipReceipt> {
    let sid = svc_paper::canonical_source_id(conn, &p.source_id);
    svc::remove_paper(conn, p.project_id, &sid)
}

/// A project's tags, after any change.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct ProjectTags {
    pub project_id: i64,
    pub tags: Vec<String>,
}

/// List a project's tags.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/projects/{project_id}/tags", noun = tag, verb = list_project,
     run = project_tags, remote = Read)]
pub struct ProjectTagList {
    /// Numeric project id.
    pub project_id: i64,
}

pub fn project_tags(conn: &Connection, p: &ProjectTagList) -> Result<ProjectTags> {
    Ok(ProjectTags {
        project_id: p.project_id,
        tags: svc::get_required(conn, p.project_id)?.project_tags,
    })
}

/// Add tags to a project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/tags", noun = tag, verb = add_project,
     run = add_project_tags, remote = Write)]
pub struct ProjectTagAdd {
    /// Numeric project id.
    pub project_id: i64,
    /// Tag labels.
    #[arg(required = true, num_args = 1..)]
    pub tags: Vec<String>,
}

pub fn add_project_tags(conn: &mut Connection, p: &ProjectTagAdd) -> Result<ProjectTags> {
    let tags = svc::add_project_tags(conn, p.project_id, &clean_tags(&p.tags)?)?;
    Ok(ProjectTags {
        project_id: p.project_id,
        tags,
    })
}

/// Remove tags from a project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/projects/{project_id}/tags", noun = tag, verb = remove_project,
     run = remove_project_tags, remote = Write)]
pub struct ProjectTagRemove {
    /// Numeric project id.
    pub project_id: i64,
    /// Tag labels.
    #[arg(required = true, num_args = 1..)]
    pub tags: Vec<String>,
}

pub fn remove_project_tags(conn: &mut Connection, p: &ProjectTagRemove) -> Result<ProjectTags> {
    let tags = svc::remove_project_tags(conn, p.project_id, &clean_tags(&p.tags)?)?;
    Ok(ProjectTags {
        project_id: p.project_id,
        tags,
    })
}
