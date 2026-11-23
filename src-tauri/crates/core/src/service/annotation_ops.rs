//! Annotation ops: PDF highlight CRUD. A highlight is an opaque ANCHOR JSON plus
//! an optional comment, on a paper and optionally scoped to a project.

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{AnnotationDetails, AnnotationIn, AnnotationUpdateIn};
use crate::op::{register_op, Op};
use crate::service::annotation as svc_ann;
use crate::service::paper as svc_paper;

fn not_found(annotation_id: i64) -> CoreError {
    CoreError::NotFound(format!("Annotation {annotation_id} not found"))
}

/// List annotations, by paper and/or project; neither lists every annotation.
// Differs by design: a bare array (weblx reads it); an unknown paper is `[]`.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/annotations", run = list, remote = Read, alias(mcp = list_annotations))]
pub struct AnnotationList {
    /// Paper source id; alone it spans the library and every project.
    #[arg(long = "paper-id")]
    #[serde(alias = "paper_id")]
    pub source_id: Option<String>,
    /// Numeric project id.
    #[arg(long)]
    pub project_id: Option<i64>,
}

pub fn list(conn: &Connection, p: &AnnotationList) -> Result<Vec<AnnotationDetails>> {
    let source_fk = match &p.source_id {
        Some(sid) => {
            match svc_paper::get_paper_root(conn, &svc_paper::canonical_source_id(conn, sid))? {
                Some(root) => Some(root.source_fk),
                None => return Ok(Vec::new()),
            }
        }
        None => None,
    };
    svc_ann::list_filtered(conn, source_fk, p.project_id)
}

/// Get one annotation by id.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/annotations/{annotation_id}", run = get, remote = Read, alias(mcp = get_annotation))]
pub struct AnnotationGet {
    /// Numeric annotation id.
    pub annotation_id: i64,
}

pub fn get(conn: &Connection, p: &AnnotationGet) -> Result<AnnotationDetails> {
    svc_ann::get(conn, p.annotation_id)?.ok_or_else(|| not_found(p.annotation_id))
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
    svc_ann::get(conn, id)?.ok_or_else(|| not_found(id))
}

/// [`AnnotationUpdate`] reply: the updated row plus `updated: true`.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct UpdatedAnnotation {
    #[serde(flatten)]
    pub annotation: AnnotationDetails,
    pub updated: bool,
}

/// Set an annotation's comment, and its anchor when given (to recolor).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(PATCH "/api/annotations/{annotation_id}", run = update, remote = Write,
     alias(mcp = update_annotation))]
pub struct AnnotationUpdate {
    /// Numeric annotation id.
    pub annotation_id: i64,
    /// New comment text.
    #[arg(long)]
    pub comment: String,
    /// New anchor JSON; omitted keeps the stored one.
    #[arg(long)]
    pub anchor: Option<String>,
}

pub fn update(conn: &Connection, p: &AnnotationUpdate) -> Result<UpdatedAnnotation> {
    let found = svc_ann::update(
        conn,
        &AnnotationUpdateIn {
            annotation_id: p.annotation_id,
            comment: p.comment.clone(),
            anchor: p.anchor.clone(),
        },
    )?;
    if !found {
        return Err(not_found(p.annotation_id));
    }
    Ok(UpdatedAnnotation {
        annotation: get(
            conn,
            &AnnotationGet {
                annotation_id: p.annotation_id,
            },
        )?,
        updated: true,
    })
}

/// [`AnnotationDelete`] reply.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct DeletedAnnotation {
    pub deleted_annotation_id: i64,
    /// Old name of `deleted_annotation_id`, kept for one release.
    #[ts(skip)]
    pub deleted: i64,
}

/// Delete an annotation by id.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/annotations/{annotation_id}", run = delete, remote = Write,
     alias(mcp = delete_annotation))]
pub struct AnnotationDelete {
    /// Numeric annotation id.
    pub annotation_id: i64,
}

pub fn delete(conn: &Connection, p: &AnnotationDelete) -> Result<DeletedAnnotation> {
    if !svc_ann::delete(conn, p.annotation_id)? {
        return Err(not_found(p.annotation_id));
    }
    Ok(DeletedAnnotation {
        deleted_annotation_id: p.annotation_id,
        deleted: p.annotation_id,
    })
}
