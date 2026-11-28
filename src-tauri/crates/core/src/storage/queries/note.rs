use junc_opt::{Delete, Select};
use rusqlite::Connection;

use crate::error::Result;
use crate::models::NoteDetails;
use crate::storage::query::DbStatement;

#[derive(Delete)]
#[table("NOTE")]
struct DeletedNote {
    note_sk: i64,
}

#[derive(Select)]
#[table("NOTE")]
#[columns("NOTE_UUID", "NOTE_SK")]
#[row((String, i64))]
struct IdsOfUuids<'a> {
    #[column("NOTE_UUID")]
    uuids: &'a [String],
}

/// `instr`, not LIKE: NOTE has BLOB affinity, and instr searches blob and text
/// rows alike.
#[derive(Select)]
#[table("NOTE")]
#[row(NoteDetails)]
#[filter("instr(NOTE, :needle) > 0")]
#[filter(":project_fk IS NULL OR PROJECT_FK = :project_fk")]
#[order_by("CREATED_AT")]
struct NotesContaining<'a> {
    needle: &'a str,
    project_fk: Option<i64>,
}

/// Selects a project's notes or annotations by paper, or (None) the library's
/// own by age; `in PAPER_ROOTS` leaves out those whose paper is gone.
macro_rules! of_project {
    ($name:ident in PAPER_ROOTS, $($attrs:tt)*) => {
        of_project!($name, #[filter("SOURCE_FK IN (SELECT r.SOURCE_FK FROM PAPER_ROOTS r)")] $($attrs)*);
    };
    ($name:ident, $(#[$($attr:tt)*])*) => {
        #[derive(Select)]
        #[filter("PROJECT_FK IS :project_fk")]
        #[order_by("CASE WHEN :project_fk IS NOT NULL THEN SOURCE_FK END", "CREATED_AT")]
        $(#[$($attr)*])*
        pub struct $name {
            pub project_fk: Option<i64>,
        }
    };
}
pub(crate) use of_project;

of_project!(NotesOfProject, #[table("NOTE")] #[row(NoteDetails)]);

#[derive(Select)]
#[table("NOTE")]
#[columns("NOTE")]
struct ContentOfNote {
    note_sk: i64,
}

/// Just one note's content — for frontmatter checks that never need the hydrated
/// row. `None` if the note is absent; NULL content coalesces to "".
pub fn get_note_content(conn: &Connection, note_id: i64) -> Result<Option<String>> {
    let content = ContentOfNote { note_sk: note_id }.scalar::<Option<String>>(conn)?;
    Ok(content.map(Option::unwrap_or_default))
}

/// Hard-delete one note row; false if absent.
pub fn delete_note(conn: &Connection, note_sk: i64) -> Result<bool> {
    Ok(DeletedNote { note_sk }.execute(conn)? > 0)
}

/// NOTE_UUID -> NOTE_SK for many uuids in one pass.
pub fn ids_by_uuid(
    conn: &Connection,
    uuids: &[String],
) -> Result<std::collections::HashMap<String, i64>> {
    Ok(IdsOfUuids { uuids }.rows(conn)?.into_iter().collect())
}

pub fn uuid_taken(conn: &Connection, uuid: &str) -> Result<bool> {
    Ok(!ids_by_uuid(conn, &[uuid.to_owned()])?.is_empty())
}

/// Notes whose body contains `needle` (optionally project-scoped), CREATED_AT ASC.
/// A prefilter — callers must still verify the match exactly.
pub fn list_notes_containing(
    conn: &Connection,
    needle: &str,
    project_id: Option<i64>,
) -> Result<Vec<NoteDetails>> {
    NotesContaining {
        needle,
        project_fk: project_id,
    }
    .rows(conn)
}

#[cfg(test)]
mod tests {
    use crate::service::note::{NoteCreate, NoteGet, NoteList, NoteUpdate};
    use crate::service::paper_ops::PaperSearch;
    use crate::storage::db::Now;
    use crate::storage::queries::search::{like_pattern, match_expr};
    use crate::storage::query::DbCommand;

    fn create_note(
        conn: &Connection,
        source_fk: i64,
        paper_id_fk: Option<i64>,
        project_id: Option<i64>,
        title: &str,
        content: &str,
        uuid: &str,
    ) -> Result<NoteDetails> {
        let new = NoteCreate {
            source_fk,
            paper_id_fk,
            project_id,
            title: title.into(),
            content: content.into(),
            uuid: Some(uuid.into()),
            ..Default::default()
        };
        Ok(new.row(conn)?.unwrap())
    }

    fn get_note(conn: &Connection, note_id: i64) -> Result<Option<NoteDetails>> {
        NoteGet { note_id }.row(conn)
    }

    fn patch_note(
        conn: &Connection,
        note_id: i64,
        title: Option<&str>,
        content: Option<&str>,
    ) -> Result<Option<NoteDetails>> {
        let (title, content) = (title.map(Into::into), content.map(Into::into));
        let patch = NoteUpdate {
            note_id,
            title,
            content,
            now: Now,
        };
        patch.row(conn)
    }

    use super::*;
    use crate::storage::db::{open_in_memory, timestamp_to_sql};
    use crate::storage::init_db;
    use chrono::NaiveDate;

    #[test]
    fn notes_scope_by_project_and_map_fields() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();

        // Parents required by NOTE's FKs (FK PRAGMA is ON).
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:2204.12985')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (10, 'P')",
            [],
        )
        .unwrap();

        let ts = timestamp_to_sql(
            NaiveDate::from_ymd_opt(2024, 3, 5)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
        );
        // Library note (PROJECT_FK NULL) + project-scoped note on the same paper.
        conn.execute(
            "INSERT INTO NOTE (SOURCE_FK, PROJECT_FK, TITLE, NOTE, CREATED_AT, UPDATED_AT) \
             VALUES (1, NULL, 'lib', 'library note', ?1, ?1)",
            [&ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO NOTE (SOURCE_FK, PROJECT_FK, TITLE, NOTE, CREATED_AT, UPDATED_AT) \
             VALUES (1, 10, 'proj', 'project note', ?1, ?1)",
            [&ts],
        )
        .unwrap();

        // Library: only the PROJECT_FK IS NULL note.
        let lib = NotesOfProject { project_fk: None }.rows(&conn).unwrap();
        assert_eq!(lib.len(), 1);
        assert_eq!(lib[0].title, "lib");
        assert_eq!(lib[0].project_id, None);

        // Project-scoped: only the matching project's note, fields mapped through.
        let proj = NotesOfProject {
            project_fk: Some(10),
        }
        .rows(&conn)
        .unwrap();
        assert_eq!(proj.len(), 1);
        let n = &proj[0];
        assert_eq!(n.source_fk, 1);
        assert_eq!(n.project_id, Some(10));
        assert_eq!(n.title, "proj");
        assert_eq!(n.content, "project note");
        assert!(n.note_id > 0);
        assert_eq!(
            n.created_at,
            Some(
                NaiveDate::from_ymd_opt(2024, 3, 5)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap()
            )
        );
    }

    /// Seed two papers (active + one extra) and a project, return their SOURCE_FKs.
    fn seed(conn: &Connection) -> (i64, i64, i64) {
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
        (1, 2, 10)
    }

    #[test]
    fn create_get_patch_delete_roundtrip() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (src, _, proj) = seed(&conn);

        let created = create_note(&conn, src, None, Some(proj), "t1", "body1", "u1").unwrap();
        let id = created.note_id;
        // The RETURNING row must be identical to a fresh SELECT of the same note.
        let got = get_note(&conn, id).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&created).unwrap(),
            serde_json::to_value(&got).unwrap()
        );
        assert_eq!(got.title, "t1");
        assert_eq!(got.content, "body1");
        assert_eq!(got.project_id, Some(proj));
        assert!(got.created_at.is_some());

        // patch: None leaves column unchanged; Some replaces it, and the
        // RETURNING row reflects the post-update state.
        let patched = patch_note(&conn, id, None, Some("body2")).unwrap().unwrap();
        assert_eq!(patched.title, "t1"); // unchanged
        assert_eq!(patched.content, "body2");
        let got = get_note(&conn, id).unwrap().unwrap();
        assert_eq!(got.title, "t1"); // unchanged
        assert_eq!(got.content, "body2");

        assert!(patch_note(&conn, id, Some("t2"), None).unwrap().is_some());
        assert_eq!(get_note(&conn, id).unwrap().unwrap().title, "t2");

        // patch/delete of an absent row report None/false.
        assert!(patch_note(&conn, 999, Some("x"), None).unwrap().is_none());
        assert!(!delete_note(&conn, 999).unwrap());

        // delete actually removes the row.
        assert!(delete_note(&conn, id).unwrap());
        assert!(get_note(&conn, id).unwrap().is_none());
        assert!(!delete_note(&conn, id).unwrap());
    }

    #[test]
    fn counts_lists_and_paper_pinning() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (src, src2, proj) = seed(&conn);
        // a PAPER row so PAPER_ID_FK has a valid referent.
        conn.execute(
            "INSERT INTO PAPER (PAPER_ID, SOURCE_FK, SOURCE_ID, VERSION, TITLE) \
             VALUES (100, 1, 'arxiv:1', 1, 'T')",
            [],
        )
        .unwrap();

        create_note(&conn, src, None, Some(proj), "a", "x", "u2").unwrap();
        create_note(&conn, src, Some(100), None, "b", "y", "u3").unwrap();
        create_note(&conn, src2, None, Some(proj), "c", "z", "u4").unwrap();

        let all = NoteList {
            source_id: None,
            project_id: None,
        }
        .rows(&conn)
        .unwrap();
        assert_eq!(all.len(), 3);

        let pinned: Vec<_> = all.iter().filter(|n| n.paper_id_fk == Some(100)).collect();
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].title, "b");

        // project notes ordered SOURCE_FK ASC then CREATED_AT ASC.
        let project_fk = Some(proj);
        let pn = NotesOfProject { project_fk }.rows(&conn).unwrap();
        assert_eq!(pn.len(), 2);
        assert_eq!(pn[0].source_fk, src);
        assert_eq!(pn[1].source_fk, src2);
    }

    #[test]
    fn search_escapes_like_and_filters_active() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        seed(&conn);
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID, STATUS) VALUES (3, 'arxiv:3', 'trashed')",
            [],
        )
        .unwrap();

        create_note(&conn, 1, None, None, "title 50%", "neural nets", "u5").unwrap();
        create_note(&conn, 2, None, None, "other", "no match here", "u6").unwrap();
        create_note(&conn, 3, None, None, "neural", "trashed paper note", "u7").unwrap(); // excluded: not active

        // body match on active paper only.
        let found = |query: &str| {
            // the search returns papers, so give each root one
            let papers = conn.execute_batch(
                "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) \
                 SELECT SOURCE_ID, 9, 'T', SOURCE_FK FROM PAPER_ROOTS r WHERE NOT EXISTS \
                 (SELECT 1 FROM PAPER p WHERE p.SOURCE_FK = r.SOURCE_FK AND p.VERSION = 9); \
                 INSERT OR IGNORE INTO PAPER_META (PAPER_ID) SELECT PAPER_ID FROM PAPER;",
            );
            papers.unwrap();
            let search = PaperSearch {
                q: String::new(),
                limit: 50,
                fts: match_expr(""),
                pattern: like_pattern(query),
            };
            let papers = search.rows(&conn).unwrap();
            papers.into_iter().map(|p| p.source_fk).collect::<Vec<_>>()
        };
        assert_eq!(found("neural"), vec![1]);

        // literal "%" must not act as a wildcard: matches the title, not everything.
        assert_eq!(found("50%"), vec![1]);
        // the "%" is escaped, so it matches nothing.
        assert!(found("zzz%zzz").is_empty());
    }

    #[test]
    fn uuid_fixed_roundtrip_and_unique_constraint() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (src, _, proj) = seed(&conn);

        let id = create_note(&conn, src, None, Some(proj), "t", "body", "fixed")
            .unwrap()
            .note_id;
        let got = get_note(&conn, id).unwrap().unwrap();
        assert_eq!(got.uuid, "fixed");

        // Second create_note with the same uuid should fail (unique constraint).
        let result = create_note(&conn, src, None, Some(proj), "t2", "body2", "fixed");
        assert!(result.is_err());
    }
}
