//! Row mapping, the shared column list, sort policy, and the read-side
//! queries over the `papers` / `latest_papers` views.

use chrono::NaiveDate;
use junc_opt::{FromRow, Select};
use rusqlite::Connection;
use serde::Serialize;

use crate::error::Result;
use crate::models::PaperDetails;
use crate::service::paper_ops::{PaperGetVersion, PaperSaved};
use crate::storage::db::{date_from_sql, list_to_sql};
use crate::storage::query::{DbCommand, DbStatement};

#[derive(Select)]
#[table("papers")]
#[row(PaperDetails)]
struct PaperById {
    paper_id: i64,
}

#[derive(Select)]
#[table("latest_papers")]
#[row(PaperDetails)]
#[filter("source_fk IN (SELECT value FROM json_each(:source_fks))")]
#[order_by("+published DESC", "paper_id DESC")]
struct PapersOfRoots {
    source_fks: String,
}

#[derive(Select)]
#[table("latest_papers")]
#[row(PaperDetails)]
#[filter(
    "tags IS NOT NULL AND EXISTS (SELECT 1 FROM json_each(latest_papers.tags) \
     WHERE json_each.value = :label COLLATE NOCASE)"
)]
#[order_by("published DESC", "paper_id DESC")]
struct PapersTagged<'a> {
    label: &'a str,
}

#[derive(Select)]
#[table("latest_papers")]
#[columns("COUNT(*)", "COUNT(*) FILTER (WHERE has_pdf <> 0)")]
#[row((i64, i64))]
struct PaperCounts;

/// A specific version, or the latest if `None`. No FULL_TEXT —
/// `has_full_text` answers the one stored-body question.
pub fn get_paper(
    conn: &Connection,
    source_id: &str,
    version: Option<i64>,
) -> Result<Option<PaperDetails>> {
    // A version of 0 is treated as unset -> fall through to latest.
    let version = version.filter(|v| *v != 0);
    let get = PaperGetVersion {
        source_id: source_id.into(),
        version,
        ..Default::default()
    };
    Ok(get.rows(conn)?.into_iter().next())
}

/// One exact PAPER version by PK. No FULL_TEXT, so the lookup never hauls a
/// TeX corpus row into memory.
pub fn get_paper_by_id(conn: &Connection, paper_id: i64) -> Result<Option<PaperDetails>> {
    PaperById { paper_id }.row(conn)
}

/// [`PaperList`] sort metric.
// On the wire too, so `//` keeps these out of its schema. Each arm's column is indexed (migration 18), so the ORDER BY
// drives its scan off the index instead of sorting the whole library.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    clap::ValueEnum,
    serde::Deserialize,
    schemars::JsonSchema,
    ts_rs::TS,
)]
#[serde(rename_all = "lowercase")]
#[schemars(rename = "SortBy")]
#[ts(rename = "SortBy")]
pub enum PaperSort {
    // The historical default.
    #[default]
    Published,
    // Keyed on `source_fk` (AUTOINCREMENT = insertion order, no one-second ties),
    // NOT the per-version `created_at`, which jumps on every new version. A
    // re-added paper keeps its old position.
    Added,
    // Case-insensitive.
    Title,
}

/// Latest-version rows for the given roots, filtered in SQL so export/share
/// never materializes the whole library, in the `list_papers` default order.
pub fn get_papers_by_source_fks(
    conn: &Connection,
    source_fks: &[i64],
) -> Result<Vec<PaperDetails>> {
    let source_fks = list_to_sql(source_fks);
    PapersOfRoots { source_fks }.rows(conn)
}

/// How many latest papers there are, and how many of them have a PDF.
pub fn paper_counts(conn: &Connection) -> Result<(i64, i64)> {
    Ok(PaperCounts.row(conn)?.unwrap_or_default())
}

/// Latest papers whose JSON TAGS list holds `label`, matched whole and
/// case-insensitively (NOCASE folds ASCII only). Matches the JSON column, not
/// PAPER_TO_TAG — the relational half skips empty labels and case-folds into a
/// shared TAG row. `published DESC` (NULL dates last), `paper_id DESC` ties.
pub fn get_papers_by_json_tag(conn: &Connection, label: &str) -> Result<Vec<PaperDetails>> {
    PapersTagged { label }.rows(conn)
}

/// Which of `source_ids` are stored and active. Ids are namespaced
/// (`arxiv:2204.12985`); unknown ids are simply absent from the result.
pub fn existing_source_ids(conn: &Connection, source_ids: &[String]) -> Result<Vec<String>> {
    let source_ids = source_ids.to_vec();
    PaperSaved { source_ids }.scalars(conn)
}

/// One stored version in the versions listing.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, ts_rs::TS, FromRow)]
#[table("papers")]
pub struct PaperVersionMeta {
    #[serde(skip)]
    pub source_id: String,
    pub version: i64,
    #[from_sql(date_from_sql)]
    pub published: Option<NaiveDate>,
    #[from_sql(date_from_sql)]
    pub updated: Option<NaiveDate>,
    pub has_pdf: bool,
}

/// Another paper root sharing this root's DOI — same underlying work resolved
/// independently by a different source (e.g. arXiv vs OpenAlex/Crossref).
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, ts_rs::TS, FromRow)]
#[table("latest_papers")]
pub struct DoiVersionCandidate {
    pub source_fk: i64,
    pub source_id: String,
    pub title: String,
    pub source: Option<String>,
    #[from_sql(date_from_sql)]
    pub published: Option<NaiveDate>,
    pub doi: String,
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{meta, seed};
    use super::super::*;
    use super::*;
    use crate::service::paper_ops::{PaperDoiCandidates, PaperList, SortDir};
    use crate::test_support::get_all_versions;

    fn list(
        conn: &Connection,
        limit: Option<i64>,
        offset: i64,
        category: Option<&str>,
        project: Option<i64>,
    ) -> Vec<PaperDetails> {
        let list = PaperList {
            limit,
            offset,
            category: category.map(Into::into),
            project,
            ..Default::default()
        };
        list.rows(conn).unwrap()
    }

    fn doi_candidates(conn: &Connection, source_fk: i64) -> Vec<DoiVersionCandidate> {
        let key = PaperDoiCandidates {
            source_fk,
            ..Default::default()
        };
        key.rows(conn).unwrap()
    }
    use crate::storage::{db::open_in_memory, init_db};
    use rusqlite::params;

    #[test]
    fn get_paper_latest_and_specific_version() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        seed(&conn);

        // None -> latest version via latest_papers view.
        let latest = get_paper(&conn, "arxiv:2204.12985", None).unwrap().unwrap();
        assert_eq!(latest.version, 2);
        assert_eq!(latest.title, "V2");
        assert_eq!(latest.published, NaiveDate::from_ymd_opt(2024, 3, 5));
        assert_eq!(latest.authors, vec!["Alice".to_string(), "Bob".to_string()]);
        assert_eq!(
            latest.categories,
            vec!["cs.LG".to_string(), "cs.AI".to_string()]
        );
        assert_eq!(latest.tags, vec!["ml".to_string()]);
        assert!(latest.has_pdf);
        assert!(!latest.downloaded_source);
        assert_eq!(latest.source.as_deref(), Some("arxiv")); // PROVIDER default

        // Some(1) -> that exact version via papers view.
        let v1 = get_paper(&conn, "arxiv:2204.12985", Some(1))
            .unwrap()
            .unwrap();
        assert_eq!(v1.version, 1);
        assert_eq!(v1.title, "V1");

        assert!(get_paper(&conn, "arxiv:nope", None).unwrap().is_none());
    }

    #[test]
    fn list_papers_latest_only_and_category_filter() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        seed(&conn);

        // Default: latest version only -> one row.
        let latest = list(&conn, None, 0, None, None);
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].version, 2);

        // latest_only=false -> both versions.
        let all = get_all_versions(&conn, "arxiv:2204.12985").unwrap();
        assert_eq!(all.len(), 2);

        // Category filter passes the seeded category, misses on a wrong one.
        assert_eq!(list(&conn, None, 0, Some("cs.LG"), None).len(), 1);
        assert_eq!(list(&conn, None, 0, Some("nope"), None).len(), 0);

        // limit/offset apply to the filtered result.
        assert_eq!(list(&conn, Some(1), 0, None, None).len(), 1);
        assert_eq!(list(&conn, Some(1), 1, None, None).len(), 0);
        assert_eq!(list(&conn, None, 1, None, None).len(), 0);
    }

    /// The `project` filter narrows to PROJECT_TO_PAPER members in SQL —
    /// membership, not a client-side window over the first N rows.
    #[test]
    fn list_papers_project_filter_returns_only_members() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        seed(&conn); // arxiv:2204.12985
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:outside')",
            [],
        )
        .unwrap();
        let outside_fk = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) \
             VALUES ('arxiv:outside', 1, 'Outside', ?1)",
            [outside_fk],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PAPER_META (PAPER_ID) VALUES (?1)",
            [conn.last_insert_rowid()],
        )
        .unwrap();

        conn.execute("INSERT INTO PROJECT (NAME) VALUES ('RL')", [])
            .unwrap();
        let project_fk = conn.last_insert_rowid();
        let member_fk: i64 = conn
            .query_row(
                "SELECT SOURCE_FK FROM PAPER_ROOTS WHERE SOURCE_ID = 'arxiv:2204.12985'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO PROJECT_TO_PAPER (PROJECT_FK, SOURCE_FK) VALUES (?1, ?2)",
            params![project_fk, member_fk],
        )
        .unwrap();

        let member = list(&conn, None, 0, None, Some(project_fk));
        assert_eq!(member.len(), 1);
        assert_eq!(member[0].source_id, "arxiv:2204.12985");
        assert_eq!(member[0].version, 2); // latest_only still applies

        // Unknown project matches nothing; no filter returns both papers.
        assert!(list(&conn, None, 0, None, Some(9999)).is_empty());
        assert_eq!(list(&conn, None, 0, None, None).len(), 2);

        // Composes with the category filter (WHERE ... AND ...): the member
        // paper is cs.LG, so a mismatched category empties the result.
        assert!(list(&conn, None, 0, Some("nope"), Some(project_fk)).is_empty());
    }

    /// Pins `PdfList` ≡ `list_papers(latest_only)` filtered on has_pdf —
    /// the SQL-side filter must not change what the old scan-then-filter saw.
    #[test]
    fn pdf_list_matches_filtered_full_list() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        seed(&conn); // arxiv:2204.12985, HAS_PDF=1, latest version 2
        for (sid, has_pdf) in [("arxiv:nopdf", 0), ("arxiv:withpdf", 1)] {
            conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES (?1)", [sid])
                .unwrap();
            let fk = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, HAS_PDF, SOURCE_FK) \
                 VALUES (?1, 1, ?1, ?2, ?3)",
                params![sid, has_pdf, fk],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO PAPER_META (PAPER_ID) VALUES (?1)",
                [conn.last_insert_rowid()],
            )
            .unwrap();
        }

        let expected: Vec<(String, i64)> = list(&conn, None, 0, None, None)
            .into_iter()
            .filter(|p| p.has_pdf)
            .map(|p| (p.source_id, p.version))
            .collect();
        let mut got: Vec<(String, i64)> = crate::service::pdf_ops::PdfList { limit: None }
            .rows(&conn)
            .unwrap()
            .into_iter()
            .map(|p| (p.source_id, p.version))
            .collect();
        // No ORDER BY (callers re-sort in saved_pdf_sizes); compare as sets.
        got.sort();
        let mut expected_sorted = expected.clone();
        expected_sorted.sort();
        assert_eq!(got, expected_sorted);
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|(sid, _)| sid != "arxiv:nopdf"));
    }

    #[test]
    fn list_papers_sorted_orders_by_the_requested_metric() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        // Insertion order (= add order) matches neither the publication nor the
        // title order. Titles differ in case so a binary-collation ORDER BY
        // (Banana, apple, cherry) would fail.
        for (sid, title, published) in [
            ("arxiv:b", "Banana", "2024-01-01"),
            ("arxiv:a", "apple", "2024-06-01"),
            ("arxiv:c", "cherry", "2023-01-01"),
        ] {
            conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES (?1)", [sid])
                .unwrap();
            let fk = conn.last_insert_rowid();
            // Every VERSION row is stamped the same, later date: `added` must come
            // from the root, so p.CREATED_AT can't stand in for it.
            conn.execute(
                "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK, CREATED_AT) \
                 VALUES (?1, 1, ?2, ?3, '2026-01-01 00:00:00')",
                params![sid, title, fk],
            )
            .unwrap();
            let pid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED) VALUES (?1, ?2)",
                params![pid, published],
            )
            .unwrap();
        }

        // arxiv:a gains a v2 today. Ordering by the version row's
        // timestamp would make it the "most recently added" paper.
        let apple_fk: i64 = conn
            .query_row(
                "SELECT SOURCE_FK FROM PAPER_ROOTS WHERE SOURCE_ID = 'arxiv:a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK, CREATED_AT) \
             VALUES ('arxiv:a', 2, 'apple', ?1, '2026-06-01 00:00:00')",
            params![apple_fk],
        )
        .unwrap();
        let apple_v2 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED) VALUES (?1, '2024-06-01')",
            params![apple_v2],
        )
        .unwrap();

        // An undated paper: stored as the 0001-01-01 sentinel, it must sink under
        // BOTH publication orders rather than heading "oldest first".
        conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:d')", [])
            .unwrap();
        let undated_fk = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK, CREATED_AT) \
             VALUES ('arxiv:d', 1, 'durian', ?1, '2026-01-01 00:00:00')",
            params![undated_fk],
        )
        .unwrap();
        let undated_pid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED) VALUES (?1, '0001-01-01')",
            params![undated_pid],
        )
        .unwrap();

        let titles = |sort, desc| {
            let dir = Some(if desc { SortDir::Desc } else { SortDir::Asc });
            let list = PaperList {
                sort,
                dir,
                ..Default::default()
            };
            list.rows(&conn)
                .unwrap()
                .into_iter()
                .map(|p| p.title)
                .collect::<Vec<_>>()
        };

        // "durian" is undated: last under both publication orders.
        assert_eq!(
            titles(PaperSort::Published, true),
            ["apple", "Banana", "cherry", "durian"]
        );
        assert_eq!(
            titles(PaperSort::Published, false),
            ["cherry", "Banana", "apple", "durian"]
        );
        // Add order, not the v2 stored for "apple" in 2026 (which is the newest
        // PAPER row of all and would otherwise head "recently added").
        assert_eq!(
            titles(PaperSort::Added, true),
            ["durian", "cherry", "apple", "Banana"]
        );
        assert_eq!(
            titles(PaperSort::Added, false),
            ["Banana", "apple", "cherry", "durian"]
        );
        assert_eq!(
            titles(PaperSort::Title, false),
            ["apple", "Banana", "cherry", "durian"]
        );
        assert_eq!(
            titles(PaperSort::Title, true),
            ["durian", "cherry", "Banana", "apple"]
        );

        // Without a direction: newest first for dates, A to Z for titles.
        let first = |sort| {
            let list = PaperList {
                sort,
                ..Default::default()
            };
            list.rows(&conn).unwrap()[0].title.clone()
        };
        assert_eq!(first(PaperSort::Added), "durian");
        assert_eq!(first(PaperSort::Title), "apple");
    }

    /// Being indexed doesn't mean SQLite picks the index — a mismatched collation
    /// or an expression in the leading ORDER BY term silently drops it back to a
    /// full temp-b-tree sort of the whole library, which is exactly what these
    /// migration-18 indexes exist to prevent.
    #[test]
    fn list_papers_sorted_orderings_use_their_index() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();

        let plan = |sort, desc| -> Vec<String> {
            let (sql, _) = PaperList {
                sort,
                dir: Some(if desc { SortDir::Desc } else { SortDir::Asc }),
                ..Default::default()
            }
            .statement();
            conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([-1, 0], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let uses = |sort, desc, index: &str| {
            let steps = plan(sort, desc);
            assert!(
                steps.iter().any(|s| s.contains(index)),
                "{sort:?} desc={desc} must scan {index}, got plan: {steps:?}"
            );
            // The tiebreak term may need a temp b-tree; the metric itself must not.
            assert!(
                !steps.iter().any(|s| s == "USE TEMP B-TREE FOR ORDER BY"),
                "{sort:?} desc={desc} sorted the whole library, plan: {steps:?}"
            );
        };

        uses(PaperSort::Published, true, "idx_paper_meta_published");
        // Oldest-first leads with the undated-sinking expression, so it needs the
        // expression index rather than the plain one.
        uses(
            PaperSort::Published,
            false,
            "idx_paper_meta_published_dated",
        );
        uses(PaperSort::Added, true, "idx_paper_source_fk_version");
        uses(PaperSort::Added, false, "idx_paper_source_fk_version");
        uses(PaperSort::Title, false, "idx_paper_title_nocase");
        uses(PaperSort::Title, true, "idx_paper_title_nocase");
    }

    #[test]
    fn find_doi_version_candidates_matches_same_doi_only() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();

        let mut arxiv_meta = meta("arxiv:2204.12985", 1);
        arxiv_meta.doi = Some("10.1234/shared".into());
        arxiv_meta.source = Some("arxiv".into());
        save_paper_metadata(&mut conn, &arxiv_meta, None).unwrap();

        // Different casing than the arXiv record's DOI (sources normalize
        // differently, e.g. OpenAlex lowercases) — must still match.
        let mut openalex_meta = meta("openalex:W123", 1);
        openalex_meta.doi = Some("10.1234/SHARED".into());
        openalex_meta.source = Some("openalex".into());
        save_paper_metadata(&mut conn, &openalex_meta, None).unwrap();

        let mut no_doi_meta = meta("arxiv:9999.00001", 1);
        no_doi_meta.doi = None;
        save_paper_metadata(&mut conn, &no_doi_meta, None).unwrap();

        let arxiv_fk = ensure_paper_root(&mut conn, "arxiv:2204.12985").unwrap();
        let openalex_fk = ensure_paper_root(&mut conn, "openalex:W123").unwrap();
        let no_doi_fk = ensure_paper_root(&mut conn, "arxiv:9999.00001").unwrap();

        let candidates = doi_candidates(&conn, arxiv_fk);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].source_fk, openalex_fk);
        assert_eq!(candidates[0].source_id, "openalex:W123");
        assert_eq!(candidates[0].doi, "10.1234/SHARED");

        // Symmetric: the other root sees this one as a candidate too.
        let back = doi_candidates(&conn, openalex_fk);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].source_fk, arxiv_fk);

        // No DOI -> no candidates (NULL never equals NULL in SQL).
        assert!(doi_candidates(&conn, no_doi_fk).is_empty());
    }

    #[test]
    fn existing_source_ids_reports_only_active_stored_papers() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        save_paper_metadata(&mut conn, &meta("arxiv:2204.12985", 1), None).unwrap();
        save_paper_metadata(&mut conn, &meta("arxiv:2204.12985", 2), None).unwrap();
        save_paper_metadata(&mut conn, &meta("openalex:W123", 1), None).unwrap();
        soft_delete_paper(&mut conn, "openalex:W123").unwrap();

        let found = existing_source_ids(
            &conn,
            &[
                "arxiv:2204.12985".into(), // stored, two versions -> reported once
                "openalex:W123".into(),    // trashed -> absent
                "arxiv:1111.00001".into(), // never saved -> absent
            ],
        )
        .unwrap();
        assert_eq!(found, vec!["arxiv:2204.12985".to_string()]);
        assert!(existing_source_ids(&conn, &[]).unwrap().is_empty());

        // A long list: a stored id in it twice is reported once.
        let mut many: Vec<String> = (0..1000).map(|i| format!("arxiv:absent{i}")).collect();
        many[0] = "arxiv:2204.12985".into();
        many.push("arxiv:2204.12985".into());
        assert_eq!(
            existing_source_ids(&conn, &many).unwrap(),
            vec!["arxiv:2204.12985".to_string()]
        );
    }
}
