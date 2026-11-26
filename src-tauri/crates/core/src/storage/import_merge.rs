//! Merge-import: fold another linXiv DB (e.g. a backup) into the live one.
//!
//! Unlike `restore`, nothing is replaced — rows missing from the live DB are
//! inserted, matched by natural key: PAPER_ROOTS by SOURCE_ID, PAPER by
//! (SOURCE_ID, VERSION), TAG by label (nocase), AUTHOR by full name (nocase),
//! PROJECT by name (nocase, reading list matched by flag), NOTE/ANNOTATION by
//! UUID. Surrogate ids are remapped via in-memory map tables; FTS stays consistent
//! through the existing triggers. Transient tables (RSS, search history,
//! version checks, quarantine) are not imported.

use std::path::Path;

use junc_opt::{DbFile, Delete, Insert, Select, Update};
use rusqlite::{Connection, Transaction};
use serde::Serialize;

use crate::error::{CoreError, Result};
use crate::storage::db::transaction;
use crate::storage::queries::paper::HasPdf;
use crate::storage::query::DbStatement;

/// Rows inserted per entity by one `import_merge` run (`*_links` sums the
/// respective link tables); `pdf_refs_cleared` counts imported papers whose
/// PDF file was absent on this machine and had their PDF reference reset.
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct ImportReport {
    pub roots: usize,
    pub papers: usize,
    pub paper_meta: usize,
    pub authors: usize,
    pub tags: usize,
    pub projects: usize,
    pub paper_links: usize,
    pub project_links: usize,
    pub notes: usize,
    pub annotations: usize,
    pub pdf_refs_cleared: usize,
}

/// Merge `src` (a linXiv DB file) into the live DB behind `conn`, insert-only.
/// The whole merge is one IMMEDIATE transaction — on any error nothing lands.
pub fn import_merge(conn: &mut Connection, src: &Path) -> Result<ImportReport> {
    super::validate_backup_source(src)?;
    let src_str = src
        .to_str()
        .ok_or_else(|| CoreError::Validation("source path is not valid UTF-8".into()))?;
    let result = Src { file: src_str }
        .execute(conn)
        .and_then(|_| Maps.execute(conn))
        .and_then(|_| transaction(conn, merge_attached));
    // One at a time: a DETACH that fails must not skip the other.
    let _ = Maps::detach(conn);
    let _ = Src::detach(conn);
    result
}

/// The DB merged from.
#[derive(DbFile)]
#[attach("src")]
struct Src<'a> {
    file: &'a str,
}

/// The id maps.
#[derive(DbFile)]
#[attach("map")]
struct Maps;

/// Roots the live DB lacks.
#[derive(Insert)]
#[table("PAPER_ROOTS")]
#[from(
    "src.PAPER_ROOTS",
    "SOURCE_ID, STATUS, DELETED_AT, CREATED_AT, UPDATED_AT"
)]
#[filter("NOT EXISTS (SELECT 1 FROM main.PAPER_ROOTS d WHERE d.SOURCE_ID = PAPER_ROOTS.SOURCE_ID)")]
struct Roots;

// ponytail: authors matched by full name (nocase); NULL-named src authors
// and their links are skipped — dedupe by ORCID if that ever matters.
#[derive(Insert)]
#[table("AUTHOR")]
#[from(
    "src.AUTHOR",
    "AUTHOR_FULL_NAME, AUTHOR_FIRST, AUTHOR_LAST, AUTHOR_ORCID, CREATED_AT, UPDATED_AT"
)]
#[filter("AUTHOR_FULL_NAME IS NOT NULL")]
#[filter(
    "NOT EXISTS (SELECT 1 FROM main.AUTHOR d WHERE d.AUTHOR_FULL_NAME = AUTHOR.AUTHOR_FULL_NAME \
     COLLATE NOCASE)"
)]
struct Authors;

#[derive(Insert)]
#[table("TAG")]
#[from("src.TAG", "TAG, CREATED_AT, UPDATED_AT")]
#[filter("TAG IS NOT NULL")]
#[filter("NOT EXISTS (SELECT 1 FROM main.TAG d WHERE d.TAG = TAG.TAG COLLATE NOCASE)")]
struct Tags;

/// At most one live reading list: the source's folds into it. Deleted source
/// projects stay behind; their notes import unscoped.
#[derive(Insert)]
#[table("PROJECT")]
#[from(
    "src.PROJECT",
    "NAME, DESCRIPTION, COLOR, STATUS, CREATED_AT, UPDATED_AT, ARCHIVED_AT, IS_READING_LIST"
)]
#[set(
    "SHARE_ID",
    "CASE WHEN EXISTS (SELECT 1 FROM main.PROJECT d WHERE d.SHARE_ID = PROJECT.SHARE_ID) THEN \
     NULL ELSE SHARE_ID END"
)]
#[filter("STATUS != 'deleted'")]
#[filter(
    "NOT (IS_READING_LIST = 1 AND EXISTS (SELECT 1 FROM main.PROJECT d WHERE d.IS_READING_LIST \
     = 1 AND d.STATUS != 'deleted'))"
)]
#[filter(
    "NOT EXISTS (SELECT 1 FROM main.PROJECT d WHERE d.NAME = PROJECT.NAME COLLATE NOCASE AND \
     d.STATUS != 'deleted' AND d.IS_READING_LIST = PROJECT.IS_READING_LIST)"
)]
struct Projects;

#[derive(Insert)]
#[table("PAPER")]
#[from(
    "src.PAPER",
    "SOURCE_ID, VERSION, TITLE, CATEGORY, HAS_PDF, CREATED_AT, UPDATED_AT"
)]
#[join("map.root_map", "map.root_map.src_fk", "SOURCE_FK")]
#[set("SOURCE_FK", "dst_fk")]
#[filter(
    "NOT EXISTS (SELECT 1 FROM main.PAPER d WHERE d.SOURCE_ID = PAPER.SOURCE_ID AND d.VERSION = \
     PAPER.VERSION)"
)]
struct Papers;

#[derive(Insert)]
#[table("PAPER_META")]
#[from(
    "src.PAPER_META",
    "URL, PUBLISHED, UPDATED, CATEGORIES, DOI, JOURNAL_REF, COMMENT, SUMMARY, PROVIDER, \
     PDF_PATH, FULL_TEXT, DOWNLOADED_SOURCE, AUTHORS, TAGS, CREATED_AT, UPDATED_AT"
)]
#[join("map.paper_map", "map.paper_map.src_id", "PAPER_ID")]
#[set("PAPER_ID", "dst_id")]
#[filter("NOT EXISTS (SELECT 1 FROM main.PAPER_META d WHERE d.PAPER_ID = dst_id)")]
struct PaperMeta;

#[derive(Insert)]
#[table("PAPER_TO_AUTHOR")]
#[or_ignore]
#[from("src.PAPER_TO_AUTHOR", "AUTHOR_INDEX, CREATED_AT, UPDATED_AT")]
#[join("map.paper_map", "map.paper_map.src_id", "PAPER_ID")]
#[join("map.author_map", "map.author_map.src_id", "AUTHOR_FK")]
#[set("PAPER_ID", "paper_map.dst_id")]
#[set("AUTHOR_FK", "author_map.dst_id")]
struct AuthorLinks;

// PAPER_TO_TAG has no unique index: guard with NOT EXISTS.
#[derive(Insert)]
#[table("PAPER_TO_TAG")]
#[from("src.PAPER_TO_TAG", "SOURCE_ID, VERSION, CREATED_AT, UPDATED_AT")]
#[join("map.paper_map", "map.paper_map.src_id", "PAPER_ID")]
#[join("map.tag_map", "map.tag_map.src_id", "TAG_FK")]
#[set("PAPER_ID", "paper_map.dst_id")]
#[set("TAG_FK", "tag_map.dst_id")]
#[filter(
    "NOT EXISTS (SELECT 1 FROM main.PAPER_TO_TAG d WHERE d.PAPER_ID = paper_map.dst_id AND \
     d.TAG_FK = tag_map.dst_id)"
)]
struct TagLinks;

#[derive(Insert)]
#[table("PROJECT_TO_PAPER")]
#[or_ignore]
#[from("src.PROJECT_TO_PAPER", "CREATED_AT, UPDATED_AT")]
#[join("map.project_map", "map.project_map.src_id", "PROJECT_FK")]
#[join("map.root_map", "map.root_map.src_fk", "SOURCE_FK")]
#[set("PROJECT_FK", "dst_id")]
#[set("SOURCE_FK", "dst_fk")]
struct Members;

#[derive(Insert)]
#[table("PROJECT_TO_TAG")]
#[or_ignore]
#[from("src.PROJECT_TO_TAG", "CREATED_AT, UPDATED_AT")]
#[join("map.project_map", "map.project_map.src_id", "PROJECT_FK")]
#[join("map.tag_map", "map.tag_map.src_id", "TAG_FK")]
#[set("PROJECT_FK", "project_map.dst_id")]
#[set("TAG_FK", "tag_map.dst_id")]
struct ProjectTags;

#[derive(Insert)]
#[table("PAPER_TO_READING")]
#[or_ignore]
#[from("src.PAPER_TO_READING", "STATUS, UPDATED_AT")]
#[join("map.project_map", "map.project_map.src_id", "PROJECT_FK")]
#[join("map.root_map", "map.root_map.src_fk", "SOURCE_FK")]
#[set("PROJECT_FK", "dst_id")]
#[set("SOURCE_FK", "dst_fk")]
#[filter(
    "EXISTS (SELECT 1 FROM main.PROJECT_TO_PAPER d WHERE d.PROJECT_FK = dst_id AND d.SOURCE_FK \
     = dst_fk)"
)]
struct Statuses;

// Notes and annotations dedupe on their UUIDs; the FTS triggers index them.
#[derive(Insert)]
#[table("NOTE")]
#[from("src.NOTE", "TITLE, NOTE, NOTE_UUID, CREATED_AT, UPDATED_AT")]
#[join("map.root_map", "map.root_map.src_fk", "SOURCE_FK")]
#[set("SOURCE_FK", "dst_fk")]
#[set(
    "PAPER_ID_FK",
    "(SELECT dst_id FROM paper_map WHERE src_id = PAPER_ID_FK)"
)]
#[set(
    "PROJECT_FK",
    "(SELECT dst_id FROM project_map WHERE src_id = PROJECT_FK)"
)]
#[filter(
    "NOTE_UUID IS NULL OR NOT EXISTS (SELECT 1 FROM main.NOTE d WHERE d.NOTE_UUID = \
     NOTE.NOTE_UUID)"
)]
struct Notes;

#[derive(Insert)]
#[table("ANNOTATION")]
#[from(
    "src.ANNOTATION",
    "ANCHOR, COMMENT, ANNOTATION_UUID, CREATED_AT, UPDATED_AT"
)]
#[join("map.root_map", "map.root_map.src_fk", "SOURCE_FK")]
#[set("SOURCE_FK", "dst_fk")]
#[set(
    "PROJECT_FK",
    "(SELECT dst_id FROM project_map WHERE src_id = PROJECT_FK)"
)]
#[filter(
    "ANNOTATION_UUID IS NULL OR NOT EXISTS (SELECT 1 FROM main.ANNOTATION d WHERE \
     d.ANNOTATION_UUID = ANNOTATION.ANNOTATION_UUID)"
)]
struct Annotations;

/// The source's papers here that say they have a PDF.
#[derive(Select)]
#[table("PAPER")]
#[columns("PAPER_ID", "SOURCE_ID", "VERSION", "PAPER_META.PDF_PATH")]
#[row((i64, String, i64, Option<String>))]
#[filter("PAPER.PAPER_ID IN (SELECT dst_id FROM paper_map)")]
#[filter("PAPER.HAS_PDF = 1 OR PAPER_META.PDF_PATH IS NOT NULL")]
struct WithPdf;

#[derive(Update)]
#[table("PAPER_META")]
#[set("PDF_PATH", "NULL")]
#[set("DOWNLOADED_SOURCE", "0")]
struct LostPath {
    #[key]
    paper_id: i64,
}

/// Roots both DBs have.
#[derive(Insert)]
#[table("map.root_map")]
#[from("src.PAPER_ROOTS")]
#[set("src_fk", "SOURCE_FK")]
#[set(
    "dst_fk",
    "(SELECT d.SOURCE_FK FROM main.PAPER_ROOTS d WHERE d.SOURCE_ID = PAPER_ROOTS.SOURCE_ID)"
)]
#[filter("EXISTS (SELECT 1 FROM main.PAPER_ROOTS d WHERE d.SOURCE_ID = PAPER_ROOTS.SOURCE_ID)")]
struct RootMap;

#[derive(Insert)]
#[table("map.author_map")]
#[from("src.AUTHOR")]
#[set("src_id", "AUTHOR_FK")]
#[set(
    "dst_id",
    "(SELECT MIN(d.AUTHOR_FK) FROM main.AUTHOR d \
     WHERE d.AUTHOR_FULL_NAME = AUTHOR.AUTHOR_FULL_NAME COLLATE NOCASE)"
)]
#[filter("AUTHOR_FULL_NAME IS NOT NULL")]
struct AuthorMap;

#[derive(Insert)]
#[table("map.tag_map")]
#[from("src.TAG")]
#[set("src_id", "TAG_FK")]
#[set(
    "dst_id",
    "(SELECT d.TAG_FK FROM main.TAG d WHERE d.TAG = TAG.TAG COLLATE NOCASE)"
)]
#[filter("EXISTS (SELECT 1 FROM main.TAG d WHERE d.TAG = TAG.TAG COLLATE NOCASE)")]
struct TagMap;

/// Live projects only; the reading list maps onto the live one here.
#[derive(Insert)]
#[table("map.project_map")]
#[from("src.PROJECT")]
#[set("src_id", "PROJECT_FK")]
#[set(
    "dst_id",
    "COALESCE(\
       CASE WHEN IS_READING_LIST = 1 THEN \
         (SELECT MIN(d.PROJECT_FK) FROM main.PROJECT d \
           WHERE d.IS_READING_LIST = 1 AND d.STATUS != 'deleted') END, \
       (SELECT MIN(d.PROJECT_FK) FROM main.PROJECT d \
         WHERE d.NAME = PROJECT.NAME COLLATE NOCASE AND d.STATUS != 'deleted' \
           AND d.IS_READING_LIST = PROJECT.IS_READING_LIST))"
)]
#[filter("STATUS != 'deleted'")]
struct ProjectMap;

/// Projects with no match here.
#[derive(Delete)]
#[table("map.project_map")]
#[filter("dst_id IS NULL")]
struct UnmatchedProjects;

#[derive(Insert)]
#[table("map.paper_map")]
#[from("src.PAPER")]
#[set("src_id", "PAPER_ID")]
#[set(
    "dst_id",
    "(SELECT d.PAPER_ID FROM main.PAPER d \
     WHERE d.SOURCE_ID = PAPER.SOURCE_ID AND d.VERSION = PAPER.VERSION)"
)]
#[filter(
    "EXISTS (SELECT 1 FROM main.PAPER d \
     WHERE d.SOURCE_ID = PAPER.SOURCE_ID AND d.VERSION = PAPER.VERSION)"
)]
struct PaperMap;

fn merge_attached(tx: &Transaction) -> Result<ImportReport> {
    // the rows the others' ids point at, then the maps from the source's ids
    let mut report = ImportReport {
        roots: Roots.execute(tx)?,
        authors: Authors.execute(tx)?,
        tags: Tags.execute(tx)?,
        projects: Projects.execute(tx)?,
        ..Default::default()
    };
    tx.execute_batch(include_str!("../../schema/import_merge/maps.sql"))?;
    RootMap.execute(tx)?;
    AuthorMap.execute(tx)?;
    TagMap.execute(tx)?;
    ProjectMap.execute(tx)?;
    UnmatchedProjects.execute(tx)?;
    report.papers = Papers.execute(tx)?;
    PaperMap.execute(tx)?;
    report.paper_meta = PaperMeta.execute(tx)?;
    report.paper_links = AuthorLinks.execute(tx)? + TagLinks.execute(tx)?;
    report.project_links =
        Members.execute(tx)? + ProjectTags.execute(tx)? + Statuses.execute(tx)?;
    report.notes = Notes.execute(tx)?;
    report.annotations = Annotations.execute(tx)?;

    let mut stale = WithPdf.rows(tx)?;
    stale.retain(|(.., path)| !path.as_ref().is_some_and(|p| Path::new(p).exists()));
    for &(paper_id, ref source_id, version, _) in &stale {
        LostPath { paper_id }.execute(tx)?;
        HasPdf {
            source_id,
            version,
            has_pdf: false,
        }
        .execute(tx)?;
    }

    report.pdf_refs_cleared = stale.len();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded_db(path: &Path) -> Connection {
        let conn = crate::storage::open(path).unwrap();
        crate::storage::init_db(&conn).unwrap();
        conn
    }

    #[test]
    fn merge_imports_missing_rows_and_dedupes_on_natural_keys() {
        let dir = std::env::temp_dir().join(format!("linxiv-import-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Source: two papers (one shared with dest), a tag, a project, a note.
        let src_path = dir.join("src.db");
        let src = seeded_db(&src_path);
        src.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (10, 'arxiv:shared'), (11, 'arxiv:only-src');
             INSERT INTO PAPER (PAPER_ID, SOURCE_ID, VERSION, TITLE, HAS_PDF, SOURCE_FK) VALUES
               (100, 'arxiv:shared', 1, 'Shared', 0, 10),
               (101, 'arxiv:only-src', 1, 'Only In Source', 1, 11);
             INSERT INTO PAPER_META (PAPER_ID, SUMMARY, PDF_PATH) VALUES (101, 'sum', '/nonexistent/x.pdf');
             INSERT INTO TAG (TAG_FK, TAG) VALUES (5, 'ml');
             INSERT INTO PAPER_TO_TAG (PAPER_ID, TAG_FK) VALUES (101, 5);
             INSERT INTO AUTHOR (AUTHOR_FK, AUTHOR_FULL_NAME) VALUES (7, 'Ada Lovelace');
             INSERT INTO PAPER_TO_AUTHOR (PAPER_ID, AUTHOR_FK) VALUES (101, 7);
             INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (3, 'Thesis');
             INSERT INTO PROJECT_TO_PAPER (PROJECT_FK, SOURCE_FK) VALUES (3, 11);
             INSERT INTO NOTE (SOURCE_FK, PAPER_ID_FK, PROJECT_FK, TITLE, NOTE, NOTE_UUID)
               VALUES (11, 101, 3, 'n', X'00', 'uuid-1');",
        )
        .unwrap();
        drop(src);

        // Dest: the shared paper (other ids), a same-name tag differing in case.
        let mut dest = seeded_db(&dir.join("dest.db"));
        dest.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:shared');
             INSERT INTO PAPER (PAPER_ID, SOURCE_ID, VERSION, TITLE, HAS_PDF, SOURCE_FK)
               VALUES (1, 'arxiv:shared', 1, 'Shared', 0, 1);
             INSERT INTO TAG (TAG) VALUES ('ML');",
        )
        .unwrap();

        let report = import_merge(&mut dest, &src_path).unwrap();
        assert_eq!(report.roots, 1, "only the unshared root imports");
        assert_eq!(report.papers, 1);
        assert_eq!(report.tags, 0, "'ml' matches existing 'ML' nocase");
        assert_eq!(report.authors, 1);
        assert_eq!(report.projects, 1);
        assert_eq!(report.notes, 1);
        assert_eq!(
            report.pdf_refs_cleared, 1,
            "missing PDF file → reference cleared"
        );

        // Remap landed: note points at the imported paper's new dest ids.
        let (src_fk, paper_fk, has_pdf): (i64, i64, bool) = dest
            .query_row(
                "SELECT n.SOURCE_FK, n.PAPER_ID_FK, p.HAS_PDF
                 FROM NOTE n JOIN PAPER p ON p.PAPER_ID = n.PAPER_ID_FK
                 WHERE n.NOTE_UUID = 'uuid-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let dest_root: i64 = dest
            .query_row(
                "SELECT SOURCE_FK FROM PAPER_ROOTS WHERE SOURCE_ID = 'arxiv:only-src'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(src_fk, dest_root);
        assert!(paper_fk > 0);
        assert!(!has_pdf, "imported paper's dangling PDF flag cleared");

        // Idempotent: a second run imports nothing.
        let again = import_merge(&mut dest, &src_path).unwrap();
        assert_eq!(
            (again.roots, again.papers, again.notes, again.projects),
            (0, 0, 0, 0)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_import_leaves_the_connection_able_to_import() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src.db");
        drop(seeded_db(&src_path));
        let mut dest = seeded_db(&dir.path().join("dest.db"));

        // `map` is taken, so the second ATTACH fails.
        dest.execute_batch("ATTACH ':memory:' AS map").unwrap();
        assert!(import_merge(&mut dest, &src_path).is_err());
        import_merge(&mut dest, &src_path).unwrap();
    }
}
