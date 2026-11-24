//! ANNOTATION named queries — PDF highlight storage, mirroring `queries::note`.
//!
//! Callers must pass a connection from `storage::db::open`/`open_in_memory` —
//! SOURCE_FK → PAPER_ROOTS ON DELETE CASCADE needs their foreign_keys PRAGMA.

use chrono::Utc;
use junc_opt::{Insert, Select};
use rusqlite::{params, Connection};

use crate::error::Result;
use crate::models::AnnotationDetails;
use crate::storage::db::timestamp_to_sql;
use crate::storage::query::DbStatement;

#[derive(Select)]
#[table("ANNOTATION")]
#[row(AnnotationDetails)]
#[filter(":all_projects OR PROJECT_FK IS :project_fk")]
#[order_by("CREATED_AT")]
struct AnnotationsOfPaper {
    source_fk: i64,
    all_projects: bool,
    project_fk: Option<i64>,
}

#[derive(Select)]
#[table("ANNOTATION")]
#[row(AnnotationDetails)]
struct AnnotationById {
    annotation_sk: i64,
}

#[derive(Select)]
#[table("ANNOTATION")]
#[row(AnnotationDetails)]
#[order_by("CREATED_AT")]
struct AllAnnotations;

#[derive(Select)]
#[table("ANNOTATION")]
#[row(AnnotationDetails)]
#[order_by("SOURCE_FK", "CREATED_AT")]
struct AnnotationsOfProject {
    project_fk: i64,
}

#[derive(Insert)]
#[table("ANNOTATION")]
struct NewAnnotation<'a> {
    source_fk: i64,
    project_fk: Option<i64>,
    anchor: &'a str,
    comment: &'a str,
    annotation_uuid: &'a str,
    created_at: &'a str,
    updated_at: &'a str,
}

#[derive(Select)]
#[table("ANNOTATION")]
#[columns("ANNOTATION_SK")]
struct IdOfUuid<'a> {
    annotation_uuid: &'a str,
}

/// Annotations for a paper, 3-way scoped exactly like `note::get_notes`:
///   * `all_projects` true   → SOURCE_FK only (library + every project)
///   * `project_id` Some(id)  → `PROJECT_FK = id`
///   * `project_id` None      → `PROJECT_FK IS NULL` (library only)
///
/// Ordered CREATED_AT ASC.
pub fn get_annotations(
    conn: &Connection,
    source_fk: i64,
    project_id: Option<i64>,
    all_projects: bool,
) -> Result<Vec<AnnotationDetails>> {
    AnnotationsOfPaper {
        source_fk,
        all_projects,
        project_fk: project_id,
    }
    .rows(conn)
}

/// Single annotation by ANNOTATION_SK, None if absent.
pub fn get_annotation(conn: &Connection, annotation_id: i64) -> Result<Option<AnnotationDetails>> {
    AnnotationById {
        annotation_sk: annotation_id,
    }
    .row(conn)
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
    let now = timestamp_to_sql(Utc::now().naive_utc());
    let uuid = uuid
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    NewAnnotation {
        source_fk,
        project_fk: project_id,
        anchor,
        comment,
        annotation_uuid: &uuid,
        created_at: &now,
        updated_at: &now,
    }
    .execute(conn)?;
    Ok(conn.last_insert_rowid())
}

/// Update the comment, and the anchor when given; false if no row matched.
pub fn patch_annotation(
    conn: &Connection,
    annotation_id: i64,
    comment: &str,
    anchor: Option<&str>,
) -> Result<bool> {
    let now = timestamp_to_sql(Utc::now().naive_utc());
    let n = match anchor {
        Some(anchor) => conn.execute(
            "UPDATE ANNOTATION SET COMMENT = ?1, ANCHOR = ?2, UPDATED_AT = ?3 WHERE ANNOTATION_SK = ?4",
            params![comment, anchor, now, annotation_id],
        )?,
        None => conn.execute(
            "UPDATE ANNOTATION SET COMMENT = ?1, UPDATED_AT = ?2 WHERE ANNOTATION_SK = ?3",
            params![comment, now, annotation_id],
        )?,
    };
    Ok(n > 0)
}

/// Hard-delete one annotation row; false if absent.
pub fn delete_annotation(conn: &Connection, annotation_id: i64) -> Result<bool> {
    let n = conn.execute(
        "DELETE FROM ANNOTATION WHERE ANNOTATION_SK = ?1",
        [annotation_id],
    )?;
    Ok(n > 0)
}

/// True if some annotation already has this UUID.
pub fn uuid_taken(conn: &Connection, uuid: &str) -> Result<bool> {
    let found = IdOfUuid {
        annotation_uuid: uuid,
    }
    .scalar::<i64>(conn)?;
    Ok(found.is_some())
}

/// Every annotation, CREATED_AT ASC.
pub fn list_all_annotations(conn: &Connection) -> Result<Vec<AnnotationDetails>> {
    AllAnnotations.rows(conn)
}

/// All annotations scoped to a project, SOURCE_FK ASC then CREATED_AT ASC.
/// Feeds the export manifest and the share snapshot.
pub fn get_project_annotations(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<AnnotationDetails>> {
    AnnotationsOfProject {
        project_fk: project_id,
    }
    .rows(conn)
}

#[cfg(test)]
mod tests {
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
        assert!(patch_annotation(&conn, id, "edited", None).unwrap());
        assert_eq!(
            get_annotation(&conn, id).unwrap().unwrap().comment,
            "edited"
        );

        // patch/delete of an absent row report false.
        assert!(!patch_annotation(&conn, 999, "x", None).unwrap());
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

        let lib = get_annotations(&conn, src, None, false).unwrap();
        assert_eq!(lib.len(), 1);
        assert_eq!(lib[0].comment, "lib");

        let all = get_annotations(&conn, src, None, true).unwrap();
        assert_eq!(all.len(), 2);

        let scoped = get_annotations(&conn, src, Some(proj), false).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].comment, "proj");

        assert_eq!(list_all_annotations(&conn).unwrap().len(), 3);

        // project annotations across papers, SOURCE_FK ASC.
        let pa = get_project_annotations(&conn, proj).unwrap();
        assert_eq!(pa.len(), 2);
        assert_eq!(pa[0].source_fk, 1);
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
