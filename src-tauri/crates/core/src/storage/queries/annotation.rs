//! ANNOTATION named queries — PDF highlight storage, mirroring `queries::note`.
//!
//! Callers must pass a connection from `storage::db::open`/`open_in_memory` —
//! SOURCE_FK → PAPER_ROOTS ON DELETE CASCADE needs their foreign_keys PRAGMA.

use junc_opt::{Insert, Select};
use rusqlite::Connection;

use crate::error::Result;
use crate::models::AnnotationDetails;
use crate::storage::db::Now;
use crate::storage::query::DbStatement;

/// A project's annotations by paper, or (None) the library's project-less ones by age.
#[derive(Select)]
#[table("ANNOTATION")]
#[row(AnnotationDetails)]
#[filter("PROJECT_FK IS :project_fk")]
#[order_by("CASE WHEN :project_fk IS NOT NULL THEN SOURCE_FK END", "CREATED_AT")]
pub struct AnnotationsOfProject {
    pub project_fk: Option<i64>,
}

#[derive(Insert)]
#[table("ANNOTATION")]
#[set("CREATED_AT", ":now")]
#[set("UPDATED_AT", ":now")]
struct NewAnnotation<'a> {
    source_fk: i64,
    project_fk: Option<i64>,
    anchor: &'a str,
    comment: &'a str,
    annotation_uuid: &'a str,
    now: Now,
}

#[derive(Select)]
#[table("ANNOTATION")]
#[columns("ANNOTATION_SK")]
struct IdOfUuid<'a> {
    annotation_uuid: &'a str,
}

/// INSERT an annotation, returns the new ANNOTATION_SK. Both timestamps stamped now.
/// `uuid` None generates a fresh v4; Some preserves an imported identity.
pub fn create_annotation(
    conn: &Connection,
    source_fk: i64,
    project_id: Option<i64>,
    anchor: &str,
    comment: &str,
    uuid: Option<&str>,
) -> Result<i64> {
    let uuid = uuid
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    NewAnnotation {
        source_fk,
        project_fk: project_id,
        anchor,
        comment,
        annotation_uuid: &uuid,
        now: Now,
    }
    .execute(conn)?;
    Ok(conn.last_insert_rowid())
}

/// True if some annotation already has this UUID.
pub fn uuid_taken(conn: &Connection, annotation_uuid: &str) -> Result<bool> {
    let found = IdOfUuid { annotation_uuid }.scalar::<i64>(conn)?;
    Ok(found.is_some())
}

#[cfg(test)]
mod tests {
    use crate::service::annotation::{
        AnnotationDelete, AnnotationGet, AnnotationList, AnnotationUpdate,
    };
    use crate::storage::query::DbCommand;

    fn list_all_annotations(conn: &Connection) -> Result<Vec<AnnotationDetails>> {
        AnnotationList {
            source_id: None,
            project_id: None,
        }
        .rows(conn)
    }

    fn get_annotation(conn: &Connection, annotation_id: i64) -> Result<Option<AnnotationDetails>> {
        AnnotationGet { annotation_id }.row(conn)
    }

    fn patch_annotation(conn: &Connection, annotation_id: i64, comment: &str) -> Result<bool> {
        let (comment, anchor) = (comment.into(), None);
        let patch = AnnotationUpdate {
            annotation_id,
            comment,
            anchor,
            now: Now,
        };
        Ok(patch.row(conn)?.is_some())
    }

    fn delete_annotation(conn: &Connection, annotation_id: i64) -> Result<bool> {
        Ok(AnnotationDelete { annotation_id }.row(conn)?.is_some())
    }

    use super::*;
    use crate::storage::db::open_in_memory;
    use crate::storage::init_db;

    fn seed(conn: &Connection) -> (i64, i64) {
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1'), (2, 'arxiv:2')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (10, 'P')",
            [],
        )
        .unwrap();
        (1, 10)
    }

    const ANCHOR: &str = r##"{"v":1,"version":1,"page":1,"color":"#ffd400","quote":"q","rects":[{"x":0,"y":0,"w":0.5,"h":0.1}]}"##;

    #[test]
    fn create_get_patch_delete_roundtrip() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (src, proj) = seed(&conn);

        let id = create_annotation(&conn, src, Some(proj), ANCHOR, "first", None).unwrap();
        let got = get_annotation(&conn, id).unwrap().unwrap();
        assert_eq!(got.anchor, ANCHOR);
        assert_eq!(got.comment, "first");
        assert_eq!(got.project_id, Some(proj));
        assert!(got.created_at.is_some());

        // patch edits the comment.
        assert!(patch_annotation(&conn, id, "edited").unwrap());
        assert_eq!(
            get_annotation(&conn, id).unwrap().unwrap().comment,
            "edited"
        );

        // patch/delete of an absent row report false.
        assert!(!patch_annotation(&conn, 999, "x").unwrap());
        assert!(!delete_annotation(&conn, 999).unwrap());

        assert!(delete_annotation(&conn, id).unwrap());
        assert!(get_annotation(&conn, id).unwrap().is_none());
    }

    #[test]
    fn scopes_by_project_and_lists() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (src, proj) = seed(&conn);

        // library (no project) + project-scoped, same paper.
        create_annotation(&conn, src, None, ANCHOR, "lib", None).unwrap();
        create_annotation(&conn, src, Some(proj), ANCHOR, "proj", None).unwrap();
        create_annotation(&conn, 2, Some(proj), ANCHOR, "other", None).unwrap();

        let lib = AnnotationsOfProject { project_fk: None }
            .rows(&conn)
            .unwrap();
        assert_eq!(lib.len(), 1);
        assert_eq!(lib[0].comment, "lib");

        assert_eq!(list_all_annotations(&conn).unwrap().len(), 3);

        // project annotations across papers, SOURCE_FK ASC.
        let project_fk = Some(proj);
        let pa = AnnotationsOfProject { project_fk }.rows(&conn).unwrap();
        assert_eq!(pa.len(), 2);
        assert_eq!(pa[0].source_fk, 1);
        assert_eq!(pa[0].comment, "proj");
        assert_eq!(pa[1].source_fk, 2);
    }

    #[test]
    fn cascades_on_paper_root_delete() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (src, _) = seed(&conn);
        create_annotation(&conn, src, None, ANCHOR, "c", None).unwrap();
        // Deleting the paper root cascades its annotations (FK ON DELETE CASCADE).
        conn.execute("DELETE FROM PAPER_ROOTS WHERE SOURCE_FK = ?1", [src])
            .unwrap();
        assert!(list_all_annotations(&conn).unwrap().is_empty());
    }

    #[test]
    fn uuid_roundtrip_and_duplicate_check() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (src, proj) = seed(&conn);

        // A supplied uuid round-trips.
        let fixed_uuid = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let id =
            create_annotation(&conn, src, Some(proj), ANCHOR, "test", Some(fixed_uuid)).unwrap();
        let got = get_annotation(&conn, id).unwrap().unwrap();
        assert_eq!(got.uuid, fixed_uuid);

        // Duplicate uuid trips the UNIQUE index.
        assert!(
            create_annotation(&conn, src, Some(proj), ANCHOR, "dup", Some(fixed_uuid)).is_err()
        );
    }
}
