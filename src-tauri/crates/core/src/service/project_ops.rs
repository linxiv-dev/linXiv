//! Project ops: lifecycle, paper membership and project tags.

use std::collections::HashSet;

use clap::Args;
use junc_opt::{FromRow, Select, Update};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{ProjectIn, ProjectOut, ProjectUpdateIn, Status};
use crate::op::{register_op, Op};
use crate::service::paper as svc_paper;
use crate::service::project::{self as svc};
use crate::service::tag::clean_tags;
use crate::service::trash::RestoredProject;
use crate::storage::db::Now;
use crate::storage::queries::project as pq;
use crate::storage::query::DbStatement;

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

fn out(conn: &Connection, project_id: i64) -> Result<ProjectOut> {
    let found = ProjectGet { project_id }.row(conn)?;
    found.ok_or(CoreError::ProjectNotFound(project_id))
}

/// List projects; no status lists active and archived.
// Differs by design: a bare array (weblx reads it).
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/projects", remote = Read, alias(mcp = list_projects))]
#[table("PROJECT")]
#[row(ProjectOut)]
#[filter("CASE WHEN :status IS NULL THEN STATUS <> 'deleted' ELSE STATUS = :status END")]
pub struct ProjectList {
    /// active, archived, or deleted
    #[arg(long, value_parser = status_arg)]
    pub status: Option<Status>,
}

/// Get one project by id.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/projects/{project_id}", remote = Read, alias(mcp = get_project))]
#[table("PROJECT")]
#[row(ProjectOut)]
pub struct ProjectGet {
    /// Numeric project id.
    #[column("PROJECT_FK")]
    pub project_id: i64,
}

/// Create a project; returns the stored row.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/projects", run = create, remote = Write, alias(mcp = create_project))]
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
#[op(PATCH "/api/projects/{project_id}", run = update, remote = Write, alias(mcp = update_project))]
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
    #[serde(alias = "color")]
    pub color_hex: Option<String>,
    /// Project tags (replaces existing; pass no values to clear).
    #[arg(long = "tags", num_args = 0..)]
    #[serde(alias = "tags")]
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
#[derive(Debug, Serialize, JsonSchema, TS, FromRow)]
#[table("PROJECT")]
pub struct DeletedProject {
    #[column("PROJECT_FK")]
    pub deleted_project_id: i64,
    /// Old name of `deleted_project_id`, kept for one release.
    #[ts(skip)]
    #[column("PROJECT_FK")]
    pub deleted: i64,
}

/// Soft-delete a project (moves it to the trash).
#[derive(Op, Update, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/projects/{project_id}", remote = Write,
     alias(mcp = delete_project))]
#[table("PROJECT")]
#[row(DeletedProject)]
#[set("STATUS", "'deleted'")]
#[set("UPDATED_AT", ":now")]
#[set("ARCHIVED_AT", ":now")]
pub struct ProjectDelete {
    /// Numeric project id.
    #[key]
    #[column("PROJECT_FK")]
    pub project_id: i64,
    #[arg(skip)]
    #[serde(skip)]
    pub now: Now,
}

/// [`ProjectArchive`] reply.
#[derive(Debug, Serialize, JsonSchema, TS, FromRow)]
#[table("PROJECT")]
pub struct ArchivedProject {
    #[column("PROJECT_FK")]
    pub archived_project_id: i64,
}

/// Archive a project (read-only, still listed).
#[derive(Op, Update, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/archive", verb = archive, remote = Write,
     alias(mcp = archive_project))]
#[table("PROJECT")]
#[row(ArchivedProject)]
#[set("STATUS", "'archived'")]
#[set("UPDATED_AT", ":now")]
#[set("ARCHIVED_AT", ":now")]
pub struct ProjectArchive {
    /// Numeric project id.
    #[key]
    #[column("PROJECT_FK")]
    pub project_id: i64,
    #[arg(skip)]
    #[serde(skip)]
    pub now: Now,
}

/// Restore an archived or deleted project to active.
#[derive(Op, Update, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/restore", verb = restore, remote = Write,
     alias(mcp = restore_project))]
#[table("PROJECT")]
#[row(RestoredProject)]
#[set("STATUS", "'active'")]
#[set("UPDATED_AT", ":now")]
#[set("ARCHIVED_AT", "NULL")]
pub struct ProjectRestore {
    /// Numeric project id.
    #[key]
    #[column("PROJECT_FK")]
    pub project_id: i64,
    #[arg(skip)]
    #[serde(skip)]
    pub now: Now,
}

/// Add a paper to a project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/papers", verb = add_paper, run = svc::membership_receipt(
         conn,
         p.project_id,
         &svc_paper::canonical_source_id(conn, &p.source_id),
         svc::add_papers,
     ),
     remote = Write, alias(mcp = add_paper_to_project))]
pub struct ProjectAddPaper {
    /// Numeric project id.
    pub project_id: i64,
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
}

/// [`ProjectAddPapers`] reply: partial success, unknown ids land in `failed`.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct AddedPapers {
    pub project_id: i64,
    pub ok: bool,
    pub added: Vec<String>,
    pub failed: Vec<String>,
    /// Kept for one release.
    #[ts(skip)]
    pub paper_count: usize,
}

/// Add several papers to a project in one call.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/papers/bulk", verb = add_papers, run = add_papers,
     remote = Write, alias(mcp = add_papers_to_project))]
pub struct ProjectAddPapers {
    /// Numeric project id.
    pub project_id: i64,
    /// Paper source ids; bare ids resolve.
    #[arg(required = true, num_args = 1..)]
    #[serde(alias = "paper_ids")]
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
        paper_count: pq::active_paper_count(conn, p.project_id)?
            .ok_or(CoreError::ProjectNotFound(p.project_id))?,
    })
}

/// Remove a paper from a project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/projects/{project_id}/papers/{source_id}", verb = remove_paper,
     run = svc::membership_receipt(
         conn,
         p.project_id,
         &svc_paper::canonical_source_id(conn, &p.source_id),
         svc::remove_papers,
     ), remote = Write, alias(mcp = remove_paper_from_project))]
pub struct ProjectRemovePaper {
    /// Numeric project id.
    pub project_id: i64,
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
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
     run = Ok(ProjectTags {
         project_id: p.project_id,
         tags: out(conn, p.project_id)?.project_tags,
     }), remote = Read, alias(mcp = get_project_tags))]
pub struct ProjectTagList {
    /// Numeric project id.
    pub project_id: i64,
}

/// Add tags to a project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/tags", noun = tag, verb = add_project,
     run = Ok(ProjectTags {
         project_id: p.project_id,
         tags: svc::add_project_tags(conn, p.project_id, &clean_tags(&p.tags)?)?,
     }), remote = Write, alias(mcp = add_tags_to_project))]
pub struct ProjectTagAdd {
    /// Numeric project id.
    pub project_id: i64,
    /// Tag labels.
    #[arg(required = true, num_args = 1..)]
    pub tags: Vec<String>,
}

/// Remove tags from a project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/projects/{project_id}/tags", noun = tag, verb = remove_project,
     run = Ok(ProjectTags {
         project_id: p.project_id,
         tags: svc::remove_project_tags(conn, p.project_id, &clean_tags(&p.tags)?)?,
     }), remote = Write, alias(mcp = remove_tags_from_project))]
pub struct ProjectTagRemove {
    /// Numeric project id.
    pub project_id: i64,
    /// Tag labels.
    #[arg(required = true, num_args = 1..)]
    pub tags: Vec<String>,
}
