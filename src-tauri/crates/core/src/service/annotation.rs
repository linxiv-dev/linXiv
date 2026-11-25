//! Annotations: PDF highlight ops, and the lookups and writes the rest of the app
//! uses. A highlight is an opaque ANCHOR JSON plus an optional comment, on a paper and
//! optionally scoped to a project.

use clap::Args;
use junc_opt::{Delete, FromRow, Select, Update};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{validate_anchor, AnnotationDetails, AnnotationIn};
use crate::op::{register_op, Op};
use crate::service::note::scoped_list;
use crate::service::paper::{self as svc_paper, GivenId};
use crate::storage::db::Now;
use crate::storage::queries::annotation as q;
use crate::storage::query::{DbCommand, DbStatement};

pub use q::uuid_taken;

fn not_found(annotation_id: i64) -> CoreError {
    CoreError::NotFound(format!("Annotation {annotation_id} not found"))
}

scoped_list!(
    AnnotationList,
    /// List annotations, by paper and/or project; neither lists every annotation.
    #[op(GET "/api/annotations", remote = Read, alias(mcp = list_annotations))]
    #[table("ANNOTATION")]
    #[row(AnnotationDetails)]
);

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
#[op(POST "/api/annotations", run = create_on_paper, remote = Write, alias(mcp = create_annotation))]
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

fn create_on_paper(conn: &Connection, p: &AnnotationCreate) -> Result<AnnotationDetails> {
    if p.source_id.is_empty() {
        return Err(CoreError::Validation("source_id must not be empty".into()));
    }
    let source_fk = svc_paper::resolve_source_fk(conn, &p.source_id)?;
    let id = create(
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
     run = update(conn, p)?.ok_or_else(|| not_found(p.annotation_id)),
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

/// Insert a new annotation. Returns ANNOTATION_SK. `Validation` if the anchor
/// is invalid, `ProjectNotFound` if `project_fk` is set and does not exist.
pub fn create(conn: &Connection, ann: &AnnotationIn) -> Result<i64> {
    validate_anchor(&ann.anchor).map_err(|m| CoreError::Validation(m.into()))?;
    if let Some(pid) = ann.project_fk {
        if crate::storage::queries::project::get_project(conn, pid, false)?.is_none() {
            return Err(CoreError::ProjectNotFound(pid));
        }
    }
    let uuid: Option<String> = match &ann.uuid {
        Some(u) => crate::models::resolve_uuid(u, |n| q::uuid_taken(conn, n))?,
        None => None,
    };
    q::create_annotation(
        conn,
        ann.source_fk,
        ann.project_fk,
        &ann.anchor,
        &ann.comment,
        uuid.as_deref(),
    )
}

/// Update the comment, and the anchor when given (validated). `None` if no row matched.
pub fn update(conn: &Connection, ann: &AnnotationUpdate) -> Result<Option<UpdatedAnnotation>> {
    if let Some(anchor) = &ann.anchor {
        validate_anchor(anchor).map_err(|m| CoreError::Validation(m.into()))?;
    }
    ann.row(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::db::Now;
    use crate::test_support::db;

    fn get(conn: &Connection, annotation_id: i64) -> Result<Option<AnnotationDetails>> {
        AnnotationGet { annotation_id }.row(conn)
    }

    const ANCHOR: &str = r##"{"v":1,"version":1,"page":1,"color":"#ffd400","quote":"q","rects":[{"x":0,"y":0,"w":0.5,"h":0.1}]}"##;

    fn setup() -> Connection {
        let conn = db();
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (10, 'P')",
            [],
        )
        .unwrap();
        conn
    }

    #[test]
    fn create_get_update_delete_roundtrip() {
        let conn = setup();
        let id = create(
            &conn,
            &AnnotationIn {
                source_fk: 1,
                anchor: ANCHOR.into(),
                comment: String::new(),
                project_fk: Some(10),
                uuid: None,
            },
        )
        .unwrap();

        let got = get(&conn, id).unwrap().unwrap();
        assert_eq!(got.comment, "");
        assert_eq!(got.project_id, Some(10));

        assert!(update(
            &conn,
            &AnnotationUpdate {
                now: Now,
                annotation_id: id,
                comment: "hello".into(),
                anchor: None,
            },
        )
        .unwrap()
        .is_some());
        assert_eq!(get(&conn, id).unwrap().unwrap().comment, "hello");

        let gone = AnnotationDelete { annotation_id: id };
        assert!(gone.row(&conn).unwrap().is_some());
        assert!(get(&conn, id).unwrap().is_none());
    }

    #[test]
    fn uuid_preserved_on_first_create_and_fallback_on_duplicate() {
        let conn = setup();
        let fixed_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

        let id1 = create(
            &conn,
            &AnnotationIn {
                source_fk: 1,
                anchor: ANCHOR.into(),
                comment: "first".into(),
                project_fk: Some(10),
                uuid: Some(fixed_uuid.into()),
            },
        )
        .unwrap();

        let got1 = get(&conn, id1).unwrap().unwrap();
        assert_eq!(got1.uuid, fixed_uuid);

        let id2 = create(
            &conn,
            &AnnotationIn {
                source_fk: 1,
                anchor: ANCHOR.into(),
                comment: "second".into(),
                project_fk: Some(10),
                uuid: Some(fixed_uuid.into()),
            },
        )
        .unwrap();

        let got2 = get(&conn, id2).unwrap().unwrap();
        assert_ne!(got2.uuid, fixed_uuid);
        assert!(!got2.uuid.is_empty());
    }

    /// `uuid_taken` is the collision probe `create` feeds to
    /// `models::resolve_uuid` — taken => the caller drops the requested uuid.
    #[test]
    fn uuid_taken_reports_existing_annotation_uuids() {
        let conn = setup();
        let uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        assert!(!uuid_taken(&conn, uuid).unwrap());

        create(
            &conn,
            &AnnotationIn {
                source_fk: 1,
                anchor: ANCHOR.into(),
                comment: String::new(),
                project_fk: None,
                uuid: Some(uuid.into()),
            },
        )
        .unwrap();

        assert!(uuid_taken(&conn, uuid).unwrap());
        assert!(!uuid_taken(&conn, "11111111-2222-3333-4444-555555555555").unwrap());
        // Raw string compare, no normalization here: an uppercase spelling of a
        // stored uuid reads as free. `resolve_uuid` normalizes BEFORE probing,
        // which is what makes the collision check case-insensitive in practice.
        assert!(!uuid_taken(&conn, &uuid.to_uppercase()).unwrap());
        // Not a uuid at all -> just an absent row, not an error.
        assert!(!uuid_taken(&conn, "not-a-uuid").unwrap());
    }
}
