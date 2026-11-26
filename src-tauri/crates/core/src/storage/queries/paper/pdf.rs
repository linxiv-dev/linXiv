//! PDF path/flag bookkeeping on PAPER / PAPER_META.

use junc_opt::{FromRow, Select, Update};
use rusqlite::Connection;

use crate::error::{CoreError, Result};
use crate::storage::db::transaction;
use crate::storage::query::DbStatement;

use super::merge::PdfsOfRoot;

#[derive(FromRow)]
#[table("papers", "latest_papers")]
struct StoredPdf {
    version: i64,
    pdf_path: Option<String>,
}

#[derive(Select)]
#[table("papers")]
#[row(StoredPdf)]
struct PdfAt<'a> {
    source_id: &'a str,
    version: i64,
}

#[derive(Select)]
#[table("latest_papers")]
#[row(StoredPdf)]
struct LatestPdf<'a> {
    source_id: &'a str,
}

/// For one version, or without one for all.
#[derive(Update)]
#[table("PAPER_META")]
#[filter(
    "PAPER_ID IN (SELECT PAPER_ID FROM PAPER \
     WHERE SOURCE_ID = :source_id AND VERSION = COALESCE(:version, VERSION))"
)]
struct NewPath<'a> {
    source_id: &'a str,
    version: Option<i64>,
    pdf_path: &'a str,
}

/// Flip HAS_PDF for one paper version.
#[derive(Update)]
#[table("PAPER")]
pub struct HasPdf<'a> {
    #[key]
    pub source_id: &'a str,
    #[key]
    pub version: i64,
    pub has_pdf: bool,
}

/// Set PDF_PATH for one version, or every version when `version` is None/0
/// (0 is treated as unset).
pub fn set_pdf_path(
    conn: &Connection,
    source_id: &str,
    path: &str,
    version: Option<i64>,
) -> Result<()> {
    NewPath {
        source_id,
        version: super::given(version),
        pdf_path: path,
    }
    .execute(conn)?;
    Ok(())
}

/// Stored PDF_PATH for one exact (root, version) row, or None (row absent or
/// path NULL). Post-commit merge cleanup keys on this.
pub fn pdf_path_for_version(
    conn: &Connection,
    source_fk: i64,
    version: i64,
) -> Result<Option<String>> {
    let mut versions = (PdfsOfRoot { source_fk }).rows(conn)?.into_iter();
    Ok(versions.find(|(v, _)| *v == version).and_then(|(_, p)| p))
}

/// Resolved (version, stored PDF_PATH) for one active (source_id, version) row,
/// or None — the two-column sibling of `get_paper` (same version-0-means-latest
/// fallthrough), without materializing the row.
pub fn pdf_path_for_source(
    conn: &Connection,
    source_id: &str,
    version: Option<i64>,
) -> Result<Option<(i64, Option<String>)>> {
    let version = super::given(version);
    let found = match version {
        Some(version) => PdfAt { source_id, version }.row(conn)?,
        None => LatestPdf { source_id }.row(conn)?,
    };
    Ok(found.map(|p| (p.version, p.pdf_path)))
}

/// Write PDF_PATH and HAS_PDF=1 for one version in a single transaction so a
/// crash cannot leave the two disagreeing. Errors if no row matched.
pub fn mark_pdf_saved(
    conn: &mut Connection,
    source_id: &str,
    path: &str,
    version: i64,
) -> Result<()> {
    transaction(conn, |tx| {
        let path = NewPath {
            source_id,
            version: Some(version),
            pdf_path: path,
        };
        if path.execute(tx)? == 0 {
            return Err(CoreError::Internal(format!(
                "mark_pdf_saved: no PAPER or PAPER_META row for source_id={source_id:?} version={version}"
            )));
        }
        HasPdf {
            source_id,
            version,
            has_pdf: true,
        }
        .execute(tx)
        .map(drop)
    })
}

#[cfg(test)]
mod tests {
    use super::super::testutil::meta;
    use super::super::*;
    use crate::storage::query::DbStatement;
    use crate::storage::{db::open_in_memory, init_db};

    #[test]
    fn pdf_setters_and_mark_pdf_saved() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        save_paper_metadata(&mut conn, &meta("arxiv:p", 1), None).unwrap();

        HasPdf {
            source_id: "arxiv:p",
            version: 1,
            has_pdf: true,
        }
        .execute(&conn)
        .unwrap();
        assert!(
            get_paper(&conn, "arxiv:p", Some(1))
                .unwrap()
                .unwrap()
                .has_pdf
        );

        set_pdf_path(&conn, "arxiv:p", "/tmp/a.pdf", Some(1)).unwrap();
        assert_eq!(
            get_paper(&conn, "arxiv:p", Some(1))
                .unwrap()
                .unwrap()
                .pdf_path
                .as_deref(),
            Some("/tmp/a.pdf")
        );

        // mark_pdf_saved sets both path and has_pdf atomically.
        HasPdf {
            source_id: "arxiv:p",
            version: 1,
            has_pdf: false,
        }
        .execute(&conn)
        .unwrap();
        mark_pdf_saved(&mut conn, "arxiv:p", "/tmp/b.pdf", 1).unwrap();
        let p = get_paper(&conn, "arxiv:p", Some(1)).unwrap().unwrap();
        assert!(p.has_pdf);
        assert_eq!(p.pdf_path.as_deref(), Some("/tmp/b.pdf"));

        // Missing version -> error, nothing partially written.
        let err = mark_pdf_saved(&mut conn, "arxiv:p", "/tmp/c.pdf", 99);
        assert!(err.is_err());
    }
}
