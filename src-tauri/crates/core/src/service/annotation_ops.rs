//! Annotation ops: PDF highlight CRUD. A highlight is an opaque ANCHOR JSON plus
//! an optional comment, on a paper and optionally scoped to a project.

use clap::Args;
use junc_opt::{Delete, FromRow, Select, Update};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{AnnotationDetails, AnnotationIn};
use crate::op::{register_op, Op};
use crate::service::annotation as svc_ann;
use crate::service::paper::{self as svc_paper, GivenId};
use crate::storage::db::Now;
use crate::storage::query::{DbCommand, DbStatement};

fn not_found(annotation_id: i64) -> CoreError {
    CoreError::NotFound(format!("Annotation {annotation_id} not found"))
}

/// List annotations, by paper and/or project; neither lists every annotation.
// Differs by design: a bare array (weblx reads it); an unknown paper is `[]`.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/annotations", remote = Read, alias(mcp = list_annotations))]
#[dynamic]
#[table("ANNOTATION")]
#[row(AnnotationDetails)]
#[filter(
    "SOURCE_FK = (SELECT r.SOURCE_FK FROM json_each(:source_id) c \
     JOIN PAPER_ROOTS r ON r.SOURCE_ID = c.value ORDER BY c.key LIMIT 1)"
)]
pub struct AnnotationList {
    /// Paper source id; alone it spans the library and every project.
    #[arg(long = "paper-id")]
    #[serde(alias = "paper_id")]
    pub source_id: Option<GivenId>,
    /// Numeric project id.
    #[arg(long)]
    #[column("PROJECT_FK")]
    #[order_by(Some(_) => "SOURCE_FK, CREATED_AT", None => "CREATED_AT")]
    pub project_id: Option<i64>,
}

/// Get one annotation by id.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/annotations/{annotation_id}", remote = Read, alias(mcp = get_annotation))]
#[table("ANNOTATION")]
#[row(AnnotationDetails)]
pub struct AnnotationGet {
    /// Numeric annotation id.
    #[column("ANNOTATION_SK")]
    pub annotation_id: i64,
}

/// Create a PDF highlight on a paper in the library; returns the stored row.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/annotations", run = create, remote = Write, alias(mcp = create_annotation))]
pub struct AnnotationCreate {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Opaque highlight anchor JSON ({v,version,page,color,quote,rects}).
    pub anchor: String,
    /// Written comment ("" = highlight only).
    #[arg(long, default_value = "")]
    #[serde(default)]
    #[ts(as = "Option<String>", optional)]
    pub comment: String,
    /// Scope the annotation to this project.
    #[arg(long)]
    pub project_id: Option<i64>,
}

pub fn create(conn: &Connection, p: &AnnotationCreate) -> Result<AnnotationDetails> {
    if p.source_id.is_empty() {
        return Err(CoreError::Validation("source_id must not be empty".into()));
    }
    let source_fk = svc_paper::resolve_source_fk(conn, &p.source_id)?;
    let id = svc_ann::create(
        conn,
        &AnnotationIn {
            source_fk,
            project_fk: p.project_id,
            anchor: p.anchor.clone(),
            comment: p.comment.clone(),
            uuid: None,
        },
    )?;
    let created = AnnotationGet { annotation_id: id }.row(conn)?;
    created.ok_or_else(|| not_found(id))
}

/// [`AnnotationUpdate`] reply: the updated row plus `updated: true`.
#[derive(Debug, Serialize, JsonSchema, TS, FromRow)]
#[table("ANNOTATION")]
pub struct UpdatedAnnotation {
    #[serde(flatten)]
    pub annotation: AnnotationDetails,
    #[expr("1")]
    pub updated: bool,
}

/// Set an annotation's comment, and its anchor when given (to recolor).
#[derive(Op, Update, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(PATCH "/api/annotations/{annotation_id}",
     run = svc_ann::update(conn, p)?.ok_or_else(|| not_found(p.annotation_id)),
     remote = Write, alias(mcp = update_annotation))]
#[table("ANNOTATION")]
#[row(UpdatedAnnotation)]
#[set("ANCHOR", "COALESCE(:anchor, ANCHOR)")]
#[set("UPDATED_AT", ":now")]
pub struct AnnotationUpdate {
    /// Numeric annotation id.
    #[key]
    #[column("ANNOTATION_SK")]
    pub annotation_id: i64,
    /// New comment text.
    #[arg(long)]
    pub comment: String,
    /// New anchor JSON; omitted keeps the stored one.
    #[arg(long)]
    pub anchor: Option<String>,
    #[arg(skip)]
    #[serde(skip)]
    pub now: Now,
}

/// [`AnnotationDelete`] reply.
#[derive(Debug, Serialize, JsonSchema, TS, FromRow)]
#[table("ANNOTATION")]
pub struct DeletedAnnotation {
    #[column("ANNOTATION_SK")]
    pub deleted_annotation_id: i64,
    /// Old name of `deleted_annotation_id`, kept for one release.
    #[ts(skip)]
    #[column("ANNOTATION_SK")]
    pub deleted: i64,
}

/// Delete an annotation by id.
#[derive(Op, Delete, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/annotations/{annotation_id}", remote = Write, alias(mcp = delete_annotation))]
#[table("ANNOTATION")]
#[row(DeletedAnnotation)]
pub struct AnnotationDelete {
    /// Numeric annotation id.
    #[column("ANNOTATION_SK")]
    pub annotation_id: i64,
}
