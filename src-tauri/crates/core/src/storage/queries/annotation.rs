//! ANNOTATION named queries — PDF highlight storage, mirroring `queries::note`.
//!
//! Callers must pass a connection from `storage::db::open`/`open_in_memory` —
//! SOURCE_FK → PAPER_ROOTS ON DELETE CASCADE needs their foreign_keys PRAGMA.

use junc_opt::Select;
use rusqlite::Connection;

use crate::error::Result;
use crate::models::AnnotationDetails;
use crate::storage::queries::note::of_project;
use crate::storage::query::DbStatement;

of_project!(AnnotationsOfProject, #[table("ANNOTATION")] #[row(AnnotationDetails)]);

#[derive(Select)]
#[table("ANNOTATION")]
#[columns("ANNOTATION_SK")]
struct IdOfUuid<'a> {
    annotation_uuid: &'a str,
}

/// True if some annotation already has this UUID.
pub fn uuid_taken(conn: &Connection, annotation_uuid: &str) -> Result<bool> {
    let found = IdOfUuid { annotation_uuid }.scalar::<i64>(conn)?;
    Ok(found.is_some())
}

#[cfg(test)]
mod tests {
    use crate::service::annotation::{
        AnnotationCreate, AnnotationDelete, AnnotationGet, AnnotationList, AnnotationUpdate,
    };
    use crate::storage::db::Now;
    use crate::storage::query::DbCommand;

    fn create_annotation(
        conn: &Connection,
        source_fk: i64,
        project_id: Option<i64>,
        comment: &str,
        uuid: &str,
    ) -> Result<i64> {
        let new = AnnotationCreate {
            source_fk,
            project_id,
            anchor: ANCHOR.into(),
            comment: comment.into(),
            uuid: Some(uuid.into()),
            ..Default::default()
        };
        Ok(new.row(conn)?.unwrap().annotation_id)
    }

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

        let id = create_annotation(&conn, src, Some(proj), "first", "u1").unwrap();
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
        create_annotation(&conn, src, None, "lib", "u2").unwrap();
        create_annotation(&conn, src, Some(proj), "proj", "u3").unwrap();
        create_annotation(&conn, 2, Some(proj), "other", "u4").unwrap();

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
        create_annotation(&conn, src, None, "c", "u5").unwrap();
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
        let id = create_annotation(&conn, src, Some(proj), "test", fixed_uuid).unwrap();
        let got = get_annotation(&conn, id).unwrap().unwrap();
        assert_eq!(got.uuid, fixed_uuid);

        // Duplicate uuid trips the UNIQUE index.
        assert!(create_annotation(&conn, src, Some(proj), "dup", fixed_uuid).is_err());
    }
}
