//! Paper storage queries, split by concern. The public API is flat
//! (`storage::queries::paper::X`) via the re-exports below.

/// A version of 0 is unset.
fn given(version: Option<i64>) -> Option<i64> {
    version.filter(|v| *v != 0)
}

mod fts;
mod merge;
mod pdf;
mod read;
mod roots;
mod trash;
mod write;

pub use fts::{set_full_text, HasFullText, StoredText};
pub use merge::{merge_paper_roots, merge_plan, MergeStats, VersionAction};
pub use pdf::{mark_pdf_saved, pdf_path_for_source, pdf_path_for_version, set_pdf_path, HasPdf};
pub use read::{
    get_paper, DoiVersionCandidate, PaperById, PaperSort, PaperVersionMeta, PapersOfRoots,
    PapersTagged,
};
pub use roots::{ensure_paper_root, FksOfIds, RootByFk, RootById};
pub use trash::{
    hard_delete_paper, is_paper_deleted, restore_paper, soft_delete_paper, DeletedIds,
    DeletedPaperDetails, DeletedPapers,
};
pub(crate) use write::write_paper_version_in_tx;
pub use write::{
    add_paper_tags, remove_paper_tags, repair_paper, save_paper_metadata, save_papers_metadata,
};

/// Shared fixtures for the submodules' test mods.
#[cfg(test)]
mod testutil {
    use crate::models::PaperMetadata;
    use chrono::NaiveDate;
    use rusqlite::{params, Connection};

    pub(super) fn seed(conn: &Connection) {
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:2204.12985')",
            [],
        )
        .unwrap();
        let fk = conn.last_insert_rowid();
        for (ver, title, pub_date) in [(1, "V1", "2024-01-01"), (2, "V2", "2024-03-05")] {
            conn.execute(
                "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, CATEGORY, HAS_PDF, SOURCE_FK) \
                 VALUES ('arxiv:2204.12985', ?1, ?2, 'cs.LG', 1, ?3)",
                params![ver, title, fk],
            )
            .unwrap();
            let pid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO PAPER_META (PAPER_ID, URL, PUBLISHED, CATEGORIES, SUMMARY, AUTHORS, TAGS, DOI) \
                 VALUES (?1, 'http://x', ?2, '[\"cs.LG\",\"cs.AI\"]', 'sum', '[\"Alice\",\"Bob\"]', '[\"ml\"]', '10.1/x')",
                params![pid, pub_date],
            )
            .unwrap();
        }
    }

    pub(super) fn meta(source_id: &str, version: i64) -> PaperMetadata {
        PaperMetadata {
            version,
            category: Some("cs.LG".into()),
            categories: Some(vec!["cs.LG".into(), "cs.AI".into()]),
            doi: Some("10.1/x".into()),
            url: Some("http://x".into()),
            tags: Some(vec!["ml".into()]),
            source: Some("arxiv".into()),
            ..PaperMetadata::new(
                source_id,
                "T",
                vec!["Alice".into(), "Bob".into()],
                NaiveDate::from_ymd_opt(2024, 3, 5).unwrap(),
                "sum",
            )
        }
    }

    pub(super) fn count(conn: &Connection, sql: &str, sid: &str) -> i64 {
        conn.query_row(sql, [sid], |r| r.get(0)).unwrap()
    }
}
