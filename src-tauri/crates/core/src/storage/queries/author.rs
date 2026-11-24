//! Author reads + writes. Plan §5.3. Every write is a single statement except
//! `merge_authors`, which wraps its four steps in one transaction.

use std::collections::HashSet;

use junc_opt::{FromRow, Select};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};

use crate::error::{CoreError, Result};
use crate::models::{AuthorPaperPreview, AuthorWithCount, BasicAuthorDetails};
use crate::storage::db::{self, list_from_sql, list_to_sql};
use crate::storage::query::{DbCommand, DbStatement};

#[derive(Select)]
#[table("AUTHOR")]
#[row(BasicAuthorDetails)]
struct AuthorById {
    author_fk: i64,
}

#[derive(Select)]
#[dynamic]
#[table("AUTHOR")]
#[row(BasicAuthorDetails)]
#[filter("AUTHOR_FULL_NAME = :name COLLATE NOCASE")]
struct Authors<'a> {
    #[order_by(None => "AUTHOR_FULL_NAME", Some(_) => "")]
    name: Option<&'a str>,
}

/// Ties broken by full name.
#[derive(Select)]
#[table("AUTHOR")]
#[row(BasicAuthorDetails)]
#[order_by("AUTHOR_FULL_NAME")]
struct AuthorByOrcid<'a> {
    author_orcid: &'a str,
}

#[derive(Select)]
#[table("AUTHOR")]
#[row(BasicAuthorDetails)]
#[order_by("PAPER_TO_AUTHOR.AUTHOR_INDEX")]
struct AuthorsOfPaper {
    #[column("PAPER_TO_AUTHOR.PAPER_ID")]
    paper_id: i64,
}

#[derive(Select)]
#[table("PAPER_TO_AUTHOR")]
#[columns("PAPER_ID", "AUTHOR_INDEX", "AUTHOR.AUTHOR_ORCID")]
#[row((i64, Option<i64>, Option<String>))]
#[join("AUTHOR", "AUTHOR.AUTHOR_FK", "PAPER_TO_AUTHOR.AUTHOR_FK")]
#[filter("PAPER_ID IN (SELECT value FROM json_each(:paper_ids))")]
#[order_by("PAPER_ID", "AUTHOR_INDEX IS NULL", "AUTHOR_INDEX")]
struct OrcidsOfPapers {
    paper_ids: String,
}

#[derive(Select)]
#[table("AUTHOR")]
#[row(AuthorWithCount)]
#[join(
    "author_paper_counts",
    "author_paper_counts.author_fk",
    "AUTHOR.AUTHOR_FK"
)]
#[filter("paper_count >= :min_papers")]
#[order_by(
    "AUTHOR_LAST IS NULL",
    "AUTHOR_LAST",
    "AUTHOR_FIRST IS NULL",
    "AUTHOR_FIRST"
)]
struct AuthorsWithCount {
    min_papers: i64,
}

#[derive(Select)]
#[table("latest_papers")]
#[row(AuthorPaperPreview)]
#[filter(
    "source_fk IN (SELECT p.SOURCE_FK FROM PAPER p \
     JOIN PAPER_TO_AUTHOR pta ON pta.PAPER_ID = p.PAPER_ID WHERE pta.AUTHOR_FK = :author_fk)"
)]
#[order_by("title IS NULL", "title")]
struct PapersOfAuthor {
    author_fk: i64,
}

#[derive(Select)]
#[table("AUTHOR")]
#[row(BasicAuthorDetails)]
#[filter(
    "AUTHOR_FK != :author_fk AND AUTHOR_ORCID = \
     (SELECT own.AUTHOR_ORCID FROM AUTHOR own WHERE own.AUTHOR_FK = :author_fk)"
)]
struct SharingOrcid {
    author_fk: i64,
}

#[derive(Select)]
#[table("AUTHOR")]
#[row(OrcidCandidate)]
#[join("PAPER_TO_AUTHOR", "PAPER_TO_AUTHOR.AUTHOR_FK", "AUTHOR.AUTHOR_FK")]
#[join("latest_papers", "latest_papers.paper_id", "PAPER_TO_AUTHOR.PAPER_ID")]
#[filter("AUTHOR_ORCID IS NULL AND AUTHOR_FULL_NAME IS NOT NULL AND doi != ''")]
#[order_by("RANDOM()")]
struct OrcidCandidates;

#[derive(Select)]
#[table("AUTHOR")]
#[columns("AUTHOR_FK", "AUTHOR_FULL_NAME")]
#[row((i64, Option<String>))]
#[filter("AUTHOR_FK IN (SELECT value FROM json_each(:author_fks))")]
struct NamesOfAuthors<'a> {
    author_fks: &'a str,
}

#[derive(FromRow)]
#[table("PAPER_META")]
struct PaperAuthors {
    paper_id: i64,
    #[from_sql(list_from_sql)]
    authors: Vec<String>,
}

#[derive(Select)]
#[table("PAPER_META")]
#[row(PaperAuthors)]
#[filter(
    "PAPER_ID IN (SELECT PAPER_ID FROM PAPER_TO_AUTHOR \
     WHERE AUTHOR_FK IN (SELECT value FROM json_each(:author_fks)))"
)]
struct MetaOfAuthors<'a> {
    author_fks: &'a str,
}

// ── reads ─────────────────────────────────────────────────────────────────

/// One author by FK, or None.
pub fn get_author(conn: &Connection, author_id: i64) -> Result<Option<BasicAuthorDetails>> {
    AuthorById {
        author_fk: author_id,
    }
    .row(conn)
}

/// `name` Some -> exact match under
/// COLLATE NOCASE; None -> every author ordered by full name.
pub fn get_many(conn: &Connection, name: Option<&str>) -> Result<Vec<BasicAuthorDetails>> {
    Authors { name }.rows(conn)
}

/// One author by exact ORCID (binary match, like the Rust `==` scan it replaced).
/// Ties broken by full name to mirror the old find-first-in-`get_many` order.
pub fn get_author_by_orcid(conn: &Connection, orcid: &str) -> Result<Option<BasicAuthorDetails>> {
    AuthorByOrcid {
        author_orcid: orcid,
    }
    .row(conn)
}

/// Authors of one paper, ordered by their stored AUTHOR_INDEX.
pub fn get_paper_authors(conn: &Connection, paper_id: i64) -> Result<Vec<BasicAuthorDetails>> {
    AuthorsOfPaper { paper_id }.rows(conn)
}

/// Each paper's author ORCIDs, index-aligned with the authors list, keyed by
/// PAPER_ID — the batched sibling of `get_paper_authors`. ORCIDs are placed
/// at their stored AUTHOR_INDEX: a repeated author only keeps its first link
/// row (the unique link index), so the repeat's position reads `None` — the
/// first occurrence already carries that author's ORCID. Link-less papers
/// are absent.
pub fn paper_author_orcids(
    conn: &Connection,
    paper_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Vec<Option<String>>>> {
    let mut by_paper: std::collections::HashMap<i64, Vec<Option<String>>> =
        std::collections::HashMap::new();
    let paper_ids = list_to_sql(paper_ids);
    for (pid, idx, orcid) in (OrcidsOfPapers { paper_ids }).rows(conn)? {
        let v = by_paper.entry(pid).or_default();
        match idx {
            // Placement by stored index keeps alignment when a repeated
            // author's later link row was dropped at insert.
            Some(i) if i >= 0 => {
                let i = i as usize;
                if v.len() <= i {
                    v.resize(i + 1, None);
                }
                v[i] = orcid;
            }
            // NULL-index rows (manual links) sort last, so they append
            // past the indexed range instead of colliding with slot 0..m.
            _ => v.push(orcid),
        }
    }
    Ok(by_paper)
}

/// Authors with their distinct
/// active-paper count (from the `author_paper_counts` view), `>= min_papers`,
/// ordered last-then-first with NULLs last.
pub fn list_with_paper_count(conn: &Connection, min_papers: i64) -> Result<Vec<AuthorWithCount>> {
    AuthorsWithCount { min_papers }.rows(conn)
}

/// Latest-version active papers linked
/// to an author, resolved via PAPER_ROOTS so a stale PAPER_TO_AUTHOR version does
/// not hide a newer version. Ordered by title with NULLs last.
pub fn get_paper_previews(conn: &Connection, author_id: i64) -> Result<Vec<AuthorPaperPreview>> {
    PapersOfAuthor {
        author_fk: author_id,
    }
    .rows(conn)
}

/// Distinct paper roots linked to this author, regardless of paper status.
pub fn count_paper_links(conn: &Connection, author_id: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(DISTINCT p.SOURCE_FK) \
         FROM PAPER_TO_AUTHOR pta \
         JOIN PAPER p ON p.PAPER_ID = pta.PAPER_ID \
         WHERE pta.AUTHOR_FK = ?",
        params![author_id],
        |r| r.get(0),
    )?)
}

/// Other authors sharing `author_id`'s ORCID — a same-ORCID match is a near-certain
/// duplicate. Empty if the author has no ORCID (NULL never equals NULL in SQL).
pub fn orcid_merge_candidates(
    conn: &Connection,
    author_id: i64,
) -> Result<Vec<BasicAuthorDetails>> {
    SharingOrcid {
        author_fk: author_id,
    }
    .rows(conn)
}

/// An ORCID-less author linked to a DOI-bearing paper, for `service::orcid_backfill`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, schemars::JsonSchema, ts_rs::TS, FromRow)]
#[table("AUTHOR")]
pub struct OrcidCandidate {
    #[column("AUTHOR_FK")]
    pub author_id: i64,
    #[column("AUTHOR_FULL_NAME")]
    pub full_name: String,
    #[column("latest_papers.doi")]
    pub doi: String,
}

/// Authors with `AUTHOR_ORCID IS NULL` linked to a DOI-bearing active/latest
/// paper, one row per author, randomly ordered (both author and, for a
/// multi-DOI author, which DOI) so repeated passes don't wedge on one pair.
// ponytail: full scan + RANDOM(), upgrade to a last-attempted-at column if slow.
pub fn orcid_backfill_candidates(conn: &Connection, limit: i64) -> Result<Vec<OrcidCandidate>> {
    // De-dupe to one (randomly-ordered) row per author, then cap at `limit`.
    let mut seen = HashSet::new();
    let mut found = OrcidCandidates.rows(conn)?;
    found.retain(|candidate| seen.insert(candidate.author_id));
    found.truncate(limit.max(1) as usize);
    Ok(found)
}

// ── writes ────────────────────────────────────────────────────────────────

/// Set `AUTHOR_ORCID` only if it's currently NULL — never overwrites a
/// manually-set or already-harvested value. Returns whether a row changed.
pub fn fill_orcid_if_null(conn: &Connection, author_id: i64, orcid: &str) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE AUTHOR SET AUTHOR_ORCID = ? WHERE AUTHOR_FK = ? AND AUTHOR_ORCID IS NULL",
        params![orcid, author_id],
    )?;
    Ok(changed > 0)
}

/// Plain INSERT (no dedup; the full-name index is non-unique by design).
/// Returns the new AUTHOR_FK.
pub fn create_author(
    conn: &Connection,
    full_name: &str,
    first_name: Option<&str>,
    last_name: Option<&str>,
    orcid: Option<&str>,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO AUTHOR (AUTHOR_FULL_NAME, AUTHOR_FIRST, AUTHOR_LAST, AUTHOR_ORCID) \
         VALUES (?, ?, ?, ?)",
        params![full_name, first_name, last_name, orcid],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Set only the provided fields; an empty string is treated as "not given" and
/// skipped. No provided field -> no-op.
pub fn update_author(
    conn: &Connection,
    author_id: i64,
    full_name: Option<&str>,
    first_name: Option<&str>,
    last_name: Option<&str>,
    orcid: Option<&str>,
) -> Result<()> {
    let mut sets: Vec<&str> = Vec::new();
    let mut p: Vec<Value> = Vec::new();
    for (col, val) in [
        ("AUTHOR_FULL_NAME", full_name),
        ("AUTHOR_FIRST", first_name),
        ("AUTHOR_LAST", last_name),
        ("AUTHOR_ORCID", orcid),
    ] {
        if let Some(v) = val.filter(|s| !s.is_empty()) {
            sets.push(col);
            p.push(Value::Text(v.to_string()));
        }
    }
    if sets.is_empty() {
        return Ok(());
    }
    let assigns = sets
        .iter()
        .map(|c| format!("{c} = ?"))
        .collect::<Vec<_>>()
        .join(", ");
    p.push(Value::Integer(author_id));
    conn.execute(
        &format!("UPDATE AUTHOR SET {assigns} WHERE AUTHOR_FK = ?"),
        params_from_iter(&p),
    )?;
    Ok(())
}

/// Delete the AUTHOR row by FK. Fails on the FK constraint while the author is
/// still linked via PAPER_TO_AUTHOR, so callers unlink (or merge) first.
pub fn delete_author(conn: &Connection, author_id: i64) -> Result<()> {
    conn.execute("DELETE FROM AUTHOR WHERE AUTHOR_FK = ?", params![author_id])?;
    Ok(())
}

/// Link row + optional author_index (order within the paper). Idempotent:
/// the (PAPER_ID, AUTHOR_FK) unique index makes a re-link a silent no-op.
pub fn link_author_to_paper(
    conn: &Connection,
    author_fk: i64,
    paper_id: i64,
    author_index: Option<i64>,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO PAPER_TO_AUTHOR (PAPER_ID, AUTHOR_FK, AUTHOR_INDEX) \
         VALUES (?, ?, ?)",
        params![paper_id, author_fk, author_index],
    )?;
    Ok(())
}

/// Delete the author's link rows for
/// every stored version of the paper's root (link rows are per-version, the
/// caller addresses any one version's id). Returns `false` when `paper_id`
/// doesn't resolve to an active paper, so the route can 404.
pub fn unlink_author_from_paper(conn: &Connection, author_fk: i64, paper_id: i64) -> Result<bool> {
    let source_id: Option<String> = conn
        .query_row(
            "SELECT source_id FROM papers WHERE paper_id = ?",
            params![paper_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(source_id) = source_id else {
        return Ok(false);
    };
    conn.execute(
        "DELETE FROM PAPER_TO_AUTHOR WHERE AUTHOR_FK = ?1 AND PAPER_ID IN \
         (SELECT paper_id FROM papers WHERE source_id = ?2)",
        params![author_fk, source_id],
    )?;
    Ok(true)
}

/// Merge `dup_ids` into `canonical_id` in one transaction: resync
/// PAPER_META.AUTHORS, collapse would-be double-links, re-point
/// PAPER_TO_AUTHOR rows, then delete the duplicates.
/// `canonical_id` is skipped if listed; returns the dup_ids actually merged.
pub fn merge_authors(
    conn: &mut Connection,
    canonical_id: i64,
    dup_ids: &[i64],
) -> Result<Vec<i64>> {
    let dups: Vec<i64> = dup_ids
        .iter()
        .copied()
        .filter(|&d| d != canonical_id)
        .collect();
    let placeholders = vec!["?"; dups.len()].join(",");
    db::transaction(conn, |tx| {
        let canonical_row: Option<Option<String>> = tx
            .query_row(
                "SELECT AUTHOR_FULL_NAME FROM AUTHOR WHERE AUTHOR_FK = ?",
                params![canonical_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(canonical_name) = canonical_row else {
            return Err(CoreError::NotFound(format!(
                "author {canonical_id} not found"
            )));
        };
        if dups.is_empty() {
            return Ok(Vec::new());
        }
        let author_fks = &list_to_sql(&dups);
        let existing = NamesOfAuthors { author_fks }.rows(tx)?;
        let dup_names_lower: HashSet<String> = existing
            .iter()
            .filter_map(|(_, name)| name.as_deref())
            .map(str::to_lowercase)
            .collect();
        let canonical_lower = canonical_name.as_deref().map(str::to_lowercase);
        let mut update_meta = tx.prepare("UPDATE PAPER_META SET AUTHORS = ? WHERE PAPER_ID = ?")?;
        for meta in (MetaOfAuthors { author_fks }).rows(tx)? {
            // NULL authors stay NULL.
            if meta.authors.is_empty() {
                continue;
            }
            // Replace duplicate names with the canonical name, or drop them if the
            // canonical author has no name; then de-dupe case-insensitively.
            let mut merged: Vec<String> = Vec::new();
            let mut merged_lower: HashSet<String> = HashSet::new();
            for name in meta.authors {
                let name_lower = name.to_lowercase();
                let (resolved, resolved_lower) = if dup_names_lower.contains(&name_lower) {
                    let (Some(cn), Some(cl)) = (&canonical_name, &canonical_lower) else {
                        continue;
                    };
                    (cn.clone(), cl.clone())
                } else {
                    (name, name_lower)
                };
                if merged_lower.insert(resolved_lower) {
                    merged.push(resolved);
                }
            }
            update_meta.execute(params![list_to_sql(&merged), meta.paper_id])?;
        }
        // Collapse double-links BEFORE re-pointing: the unique
        // (PAPER_ID, AUTHOR_FK) index rejects an UPDATE that would land two
        // rows on the same pair, so keep the lowest PTA_FK per paper across
        // canonical + dups and drop the rest first.
        let all_placeholders = vec!["?"; dups.len() + 1].join(", ");
        tx.execute(
            &format!(
                "DELETE FROM PAPER_TO_AUTHOR WHERE AUTHOR_FK IN ({all_placeholders}) \
                 AND PTA_FK NOT IN (\
                     SELECT MIN(PTA_FK) FROM PAPER_TO_AUTHOR \
                      WHERE AUTHOR_FK IN ({all_placeholders}) GROUP BY PAPER_ID)"
            ),
            params_from_iter(
                std::iter::once(canonical_id)
                    .chain(dups.iter().copied())
                    .chain(std::iter::once(canonical_id))
                    .chain(dups.iter().copied()),
            ),
        )?;
        tx.execute(
            &format!(
                "UPDATE PAPER_TO_AUTHOR SET AUTHOR_FK = ? WHERE AUTHOR_FK IN ({placeholders})"
            ),
            params_from_iter(std::iter::once(canonical_id).chain(dups.iter().copied())),
        )?;
        tx.execute(
            &format!("DELETE FROM AUTHOR WHERE AUTHOR_FK IN ({placeholders})"),
            params_from_iter(dups.iter().copied()),
        )?;
        Ok(existing.into_iter().map(|(fk, _)| fk).collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{db::open_in_memory, init_db};

    // Seeds one active paper root with two authors linked, returns (paper_id, a1, a2).
    fn seed(conn: &Connection) -> (i64, i64, i64) {
        conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:1')", [])
            .unwrap();
        let fk = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES ('arxiv:1', 1, 'T1', ?)",
            params![fk],
        )
        .unwrap();
        let pid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED) VALUES (?, '2024-01-01')",
            params![pid],
        )
        .unwrap();
        let a1 = create_author(conn, "Bob Stone", Some("Bob"), Some("Stone"), None).unwrap();
        let a2 = create_author(
            conn,
            "Alice Cole",
            Some("Alice"),
            Some("Cole"),
            Some("0000-1"),
        )
        .unwrap();
        link_author_to_paper(conn, a1, pid, Some(0)).unwrap();
        link_author_to_paper(conn, a2, pid, Some(1)).unwrap();
        (pid, a1, a2)
    }

    #[test]
    fn create_get_and_update() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let id = create_author(&conn, "Jane Doe", None, None, None).unwrap();
        assert!(id > 0);

        let a = get_author(&conn, id).unwrap().unwrap();
        assert_eq!(a.full_name.as_deref(), Some("Jane Doe"));
        assert_eq!(a.first_name, None);

        // empty string skipped; only orcid + last applied.
        update_author(&conn, id, Some(""), None, Some("Doe"), Some("0000-2")).unwrap();
        let a = get_author(&conn, id).unwrap().unwrap();
        assert_eq!(a.full_name.as_deref(), Some("Jane Doe")); // unchanged
        assert_eq!(a.last_name.as_deref(), Some("Doe"));
        assert_eq!(a.orcid.as_deref(), Some("0000-2"));

        // no-op update leaves the row intact.
        update_author(&conn, id, None, None, None, None).unwrap();
        assert_eq!(
            get_author(&conn, id).unwrap().unwrap().last_name.as_deref(),
            Some("Doe")
        );

        assert!(get_author(&conn, 9999).unwrap().is_none());
    }

    #[test]
    fn get_many_by_name_and_all() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        seed(&conn);
        // all, ordered by full name -> Alice before Bob.
        let all = get_many(&conn, None).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].full_name.as_deref(), Some("Alice Cole"));
        // exact match under NOCASE.
        let hit = get_many(&conn, Some("bob stone")).unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].full_name.as_deref(), Some("Bob Stone"));
        assert!(get_many(&conn, Some("nobody")).unwrap().is_empty());
    }

    #[test]
    fn paper_authors_previews_and_counts() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (pid, a1, a2) = seed(&conn);

        // get_paper_authors ordered by AUTHOR_INDEX -> Bob(0) then Alice(1).
        let pa = get_paper_authors(&conn, pid).unwrap();
        assert_eq!(pa.len(), 2);
        assert_eq!(pa[0].full_name.as_deref(), Some("Bob Stone"));
        assert_eq!(pa[1].full_name.as_deref(), Some("Alice Cole"));

        // paper_author_orcids: same AUTHOR_INDEX order, keyed by paper; an id
        // with no link rows is absent.
        let orcids = paper_author_orcids(&conn, &[pid, 9_999]).unwrap();
        assert_eq!(orcids.len(), 1);
        assert_eq!(orcids[&pid], vec![None, Some("0000-1".to_string())]);
        assert!(paper_author_orcids(&conn, &[]).unwrap().is_empty());

        // A repeated author keeps only its first link row (unique index),
        // leaving a gap in AUTHOR_INDEX; placement by stored index keeps the
        // later author aligned with the 3-entry authors list.
        conn.execute(
            "UPDATE PAPER_TO_AUTHOR SET AUTHOR_INDEX = 2 \
             WHERE PAPER_ID = ? AND AUTHOR_INDEX = 1",
            params![pid],
        )
        .unwrap();
        let dup = paper_author_orcids(&conn, &[pid]).unwrap();
        assert_eq!(dup[&pid], vec![None, None, Some("0000-1".to_string())]);

        // previews: the one active latest paper.
        let prev = get_paper_previews(&conn, a1).unwrap();
        assert_eq!(prev.len(), 1);
        assert_eq!(prev[0].source_id, "arxiv:1");
        assert_eq!(prev[0].version, 1);
        assert_eq!(prev[0].title.as_deref(), Some("T1"));

        // counts.
        assert_eq!(count_paper_links(&conn, a1).unwrap(), 1);
        assert_eq!(count_paper_links(&conn, 9999).unwrap(), 0);

        // list_with_paper_count: both have 1 active paper; ordered by last name.
        let withc = list_with_paper_count(&conn, 1).unwrap();
        assert_eq!(withc.len(), 2);
        assert_eq!(withc[0].base.last_name.as_deref(), Some("Cole")); // Cole < Stone
        assert_eq!(withc[0].paper_count, 1);
        // min_papers above the max drops everyone.
        assert!(list_with_paper_count(&conn, 2).unwrap().is_empty());

        let _ = a2;
    }

    #[test]
    fn list_with_paper_count_zero_count_authors_only_at_min_zero() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (_pid, a1, a2) = seed(&conn);
        // Trash the only paper: both authors keep their links but count 0.
        conn.execute("UPDATE PAPER_ROOTS SET STATUS = 'deleted'", [])
            .unwrap();
        // Link-less orphan, the shape hard delete leaves behind (ADR-0009).
        let ghost = create_author(&conn, "Ghost Author", None, None, None).unwrap();

        // min_papers=1 (the UI default) hides all of them...
        assert!(list_with_paper_count(&conn, 1).unwrap().is_empty());
        // ...min_papers=0 (CLI) still surfaces every author, count 0.
        let all = list_with_paper_count(&conn, 0).unwrap();
        let ids: HashSet<i64> = all.iter().map(|a| a.base.author_id).collect();
        assert_eq!(ids, HashSet::from([a1, a2, ghost]));
        assert!(all.iter().all(|a| a.paper_count == 0));
    }

    #[test]
    fn unlink_and_delete() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (pid, a1, _a2) = seed(&conn);

        // A second version of the same root: one unlink call must cover both.
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK)
             SELECT SOURCE_ID, 2, 'T1v2', SOURCE_FK FROM PAPER WHERE PAPER_ID = ?",
            params![pid],
        )
        .unwrap();
        let pid_v2 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED) VALUES (?, '2024-02-01')",
            params![pid_v2],
        )
        .unwrap();
        link_author_to_paper(&conn, a1, pid_v2, Some(0)).unwrap();

        assert!(!unlink_author_from_paper(&conn, a1, 99_999).unwrap()); // unknown paper → false
        assert!(unlink_author_from_paper(&conn, a1, pid_v2).unwrap()); // any version's id works
        assert_eq!(count_paper_links(&conn, a1).unwrap(), 0);
        assert_eq!(get_paper_authors(&conn, pid).unwrap().len(), 1); // only Alice left

        delete_author(&conn, a1).unwrap();
        assert!(get_author(&conn, a1).unwrap().is_none());
    }

    #[test]
    fn delete_author_still_linked_is_an_error() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (_pid, a1, _a2) = seed(&conn); // a1 still linked via PAPER_TO_AUTHOR

        assert!(delete_author(&conn, a1).is_err());
        assert!(get_author(&conn, a1).unwrap().is_some()); // row survives the failed delete
    }

    #[test]
    fn merge_resyncs_paper_meta_authors_case_insensitively() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (pid, a1, a2) = seed(&conn); // a1 = Bob Stone, a2 = Alice Cole
        conn.execute(
            "UPDATE PAPER_META SET AUTHORS = ? WHERE PAPER_ID = ?",
            params![
                db::list_to_sql::<String>(&[
                    "Bob Stone".to_string(),
                    "alice cole".to_string(), // case variant of the duplicate
                    "Someone Else".to_string(),
                ]),
                pid
            ],
        )
        .unwrap();

        merge_authors(&mut conn, a1, &[a2]).unwrap();

        let authors_json: String = conn
            .query_row(
                "SELECT AUTHORS FROM PAPER_META WHERE PAPER_ID = ?",
                params![pid],
                |r| r.get(0),
            )
            .unwrap();
        let authors = db::list_from_sql(authors_json.as_str().into()).unwrap();
        assert_eq!(
            authors,
            vec!["Bob Stone".to_string(), "Someone Else".to_string()]
        );
    }

    #[test]
    fn merge_errors_when_canonical_author_missing() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (_pid, _a1, a2) = seed(&conn);
        assert!(merge_authors(&mut conn, 9999, &[a2]).is_err());
    }

    #[test]
    fn orcid_merge_candidates_matches_same_orcid_only() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let (_pid, bob, alice) = seed(&conn); // bob: no orcid, alice: "0000-1"
        let twin = create_author(&conn, "A. Cole", None, None, Some("0000-1")).unwrap();

        // Alice's twin shares her ORCID -> candidate; Bob has none -> no candidates.
        let candidates = orcid_merge_candidates(&conn, alice).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].author_id, twin);
        assert!(orcid_merge_candidates(&conn, bob).unwrap().is_empty());
    }

    #[test]
    fn orcid_backfill_candidates_and_fill_if_null() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:1')", [])
            .unwrap();
        let fk = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES ('arxiv:1', 1, 'T1', ?)",
            params![fk],
        )
        .unwrap();
        let pid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED, DOI) VALUES (?, '2024-01-01', '10.1/x')",
            params![pid],
        )
        .unwrap();

        let no_orcid = create_author(&conn, "Bob Stone", None, None, None).unwrap();
        let has_orcid = create_author(&conn, "Alice Cole", None, None, Some("0000-1")).unwrap();
        let unlinked = create_author(&conn, "Ghost Author", None, None, None).unwrap();
        link_author_to_paper(&conn, no_orcid, pid, Some(0)).unwrap();
        link_author_to_paper(&conn, has_orcid, pid, Some(1)).unwrap();

        // Only the ORCID-less, DOI-linked author is a candidate.
        let candidates = orcid_backfill_candidates(&conn, 10).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].author_id, no_orcid);
        assert_eq!(candidates[0].full_name, "Bob Stone");
        assert_eq!(candidates[0].doi, "10.1/x");
        let _ = unlinked;

        assert!(fill_orcid_if_null(&conn, no_orcid, "0000-9").unwrap());
        assert_eq!(
            get_author(&conn, no_orcid)
                .unwrap()
                .unwrap()
                .orcid
                .as_deref(),
            Some("0000-9")
        );
        // Already-filled orcid is never overwritten.
        assert!(!fill_orcid_if_null(&conn, no_orcid, "0000-8").unwrap());
        assert_eq!(
            get_author(&conn, no_orcid)
                .unwrap()
                .unwrap()
                .orcid
                .as_deref(),
            Some("0000-9")
        );
    }

    #[test]
    fn orcid_backfill_candidates_dedupes_multi_doi_author_to_one_row() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let paper = |sid: &str, doi: &str| -> i64 {
            conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES (?)", [sid])
                .unwrap();
            let fk = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES (?, 1, 'T', ?)",
                params![sid, fk],
            )
            .unwrap();
            let pid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED, DOI) VALUES (?, '2024-01-01', ?)",
                params![pid, doi],
            )
            .unwrap();
            pid
        };
        let pid_a = paper("arxiv:a", "10.1/a");
        let pid_b = paper("arxiv:b", "10.1/b");

        let author = create_author(&conn, "Bob Stone", None, None, None).unwrap();
        link_author_to_paper(&conn, author, pid_a, Some(0)).unwrap();
        link_author_to_paper(&conn, author, pid_b, Some(0)).unwrap();

        // Two DOI-bearing papers for the same author -> exactly one candidate
        // row, carrying one of the two DOIs (never both, never neither).
        let candidates = orcid_backfill_candidates(&conn, 10).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].author_id, author);
        assert!(["10.1/a", "10.1/b"].contains(&candidates[0].doi.as_str()));
    }

    #[test]
    fn orcid_backfill_candidates_respects_limit() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        for i in 0..5 {
            let sid = format!("arxiv:{i}");
            conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES (?)", [&sid])
                .unwrap();
            let fk = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES (?, 1, 'T', ?)",
                params![sid, fk],
            )
            .unwrap();
            let pid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED, DOI) VALUES (?, '2024-01-01', ?)",
                params![pid, format!("10.1/{i}")],
            )
            .unwrap();
            let author = create_author(&conn, &format!("Author {i}"), None, None, None).unwrap();
            link_author_to_paper(&conn, author, pid, Some(0)).unwrap();
        }
        assert_eq!(orcid_backfill_candidates(&conn, 3).unwrap().len(), 3);
        assert_eq!(orcid_backfill_candidates(&conn, 100).unwrap().len(), 5);
    }
}
