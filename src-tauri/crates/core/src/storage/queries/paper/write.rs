//! Saving paper versions and repairing stored metadata, including the dual
//! tag/author storage sync (JSON columns AND relational join tables).

use junc_opt::{Delete, FromRow, Insert, Select, Update};
use rusqlite::{Connection, Transaction};

use crate::error::{CoreError, Result};
use crate::models::PaperMetadata;
use crate::service::author::AuthorLinkPaper;
use crate::storage::db::{date_to_sql, list_from_sql, list_to_sql, transaction};
use crate::storage::queries::author::{create_author, fill_orcid_if_null};
use crate::storage::queries::tag::{tag_fk_for_label, NewTags};
use crate::storage::query::DbStatement;

use super::fts::refresh_fts;
use super::roots::{ensure_paper_root_row, get_source_id};

#[derive(Select)]
#[table("AUTHOR")]
#[columns("AUTHOR_FK")]
struct AuthorFkByName<'a> {
    #[column("AUTHOR_FULL_NAME")]
    #[nocase]
    name: &'a str,
}

#[derive(Select)]
#[table("PAPER_TO_AUTHOR")]
#[columns("AUTHOR_FK")]
struct LinkedAuthors {
    paper_id: i64,
}

#[derive(Insert)]
#[table("PAPER_TO_TAG")]
struct NewPaperTag<'a> {
    paper_id: i64,
    source_id: &'a str,
    version: i64,
    tag_fk: i64,
}

/// UPDATED_AT is date('now'), not the column's datetime('now') default:
/// legacy rows store date-only strings, kept for parity.
#[derive(Insert)]
#[table("PAPER")]
#[or_ignore]
#[set("HAS_PDF", "0")]
#[set("UPDATED_AT", "date('now')")]
struct NewVersion<'a> {
    source_id: &'a str,
    version: i64,
    title: &'a str,
    category: Option<&'a str>,
    source_fk: i64,
}

#[derive(Insert)]
#[table("PAPER_META")]
#[set("DOWNLOADED_SOURCE", "NULL")]
struct NewMeta<'a> {
    paper_id: i64,
    url: Option<&'a str>,
    published: &'a str,
    updated: Option<&'a str>,
    categories: Option<&'a str>,
    doi: Option<&'a str>,
    journal_ref: Option<&'a str>,
    comment: Option<&'a str>,
    summary: &'a str,
    provider: &'a str,
    authors: &'a str,
    tags: Option<&'a str>,
}

#[derive(Default, FromRow)]
#[table("papers", "latest_papers")]
pub(super) struct Tags {
    #[from_sql(list_from_sql)]
    pub tags: Vec<String>,
}

#[derive(Select)]
#[table("latest_papers")]
#[row(Tags)]
struct TagsOfLatest<'a> {
    source_id: &'a str,
}

#[derive(Select)]
#[table("PAPER")]
#[columns("PAPER_ID", "VERSION")]
#[row((i64, i64))]
struct VersionsOf<'a> {
    source_id: &'a str,
}

#[derive(Select)]
#[table("PAPER")]
#[columns("PAPER_ID", "VERSION")]
#[row((i64, i64))]
#[order_by("VERSION")]
pub(super) struct VersionsOfRoot {
    pub source_fk: i64,
}

#[derive(Insert)]
#[table("PAPER_REPAIRS")]
pub(super) struct NewRepair<'a> {
    pub old_source_id: &'a str,
    pub new_source_id: &'a str,
    pub actor: &'a str,
}

#[derive(Delete)]
#[table("PAPER_TO_AUTHOR")]
struct ClearedAuthors {
    paper_id: i64,
}

/// Those of `author_fks` that are bare names without a paper.
#[derive(Delete)]
#[table("AUTHOR")]
#[filter("AUTHOR_FK IN (SELECT value FROM json_each(:author_fks))")]
#[filter("AUTHOR_ORCID IS NULL AND AUTHOR_FIRST IS NULL AND AUTHOR_LAST IS NULL")]
#[filter("NOT EXISTS (SELECT 1 FROM PAPER_TO_AUTHOR WHERE AUTHOR_FK = AUTHOR.AUTHOR_FK)")]
struct Orphans {
    author_fks: String,
}

#[derive(Delete)]
#[table("PAPER_TO_TAG")]
struct ClearedTags {
    paper_id: i64,
}

#[derive(Update)]
#[table("PAPER")]
struct RenamedVersions<'a> {
    #[key]
    source_fk: i64,
    source_id: &'a str,
}

#[derive(Update)]
#[table("PAPER_ROOTS")]
struct RenamedRoot<'a> {
    #[key]
    source_fk: i64,
    source_id: &'a str,
}

#[derive(Update)]
#[table("PAPER_TO_TAG")]
struct RenamedTags<'a> {
    #[key]
    #[column("SOURCE_ID")]
    old_id: &'a str,
    source_id: &'a str,
}

#[derive(Update)]
#[table("PAPER")]
struct RepairedVersion<'a> {
    #[key]
    paper_id: i64,
    title: &'a str,
    category: Option<&'a str>,
}

#[derive(Update)]
#[table("PAPER_META")]
#[set("UPDATED_AT", "datetime('now')")]
struct RepairedMeta<'a> {
    #[key]
    paper_id: i64,
    authors: String,
    published: String,
    doi: Option<&'a str>,
    url: Option<&'a str>,
    summary: &'a str,
    tags: Option<String>,
}

/// The tags of the latest version, `None` without an active one.
fn latest_tags(tx: &Transaction, source_id: &str) -> Result<Option<Vec<String>>> {
    Ok(TagsOfLatest { source_id }.row(tx)?.map(|row| row.tags))
}

/// Find (case-insensitive) or create an AUTHOR row.
fn author_fk_for_name(tx: &Transaction, full_name: &str) -> Result<i64> {
    if let Some(fk) = (AuthorFkByName { name: full_name }).scalar(tx)? {
        return Ok(fk);
    }
    create_author(tx, full_name, None, None, None)
}

/// Relational half of dual author storage: replaces the PAPER_TO_AUTHOR rows,
/// then garbage-collects AUTHOR rows no paper references (ADR-0009).
/// `author_orcids` (index-aligned with `authors`) fills a NULL ORCID only.
/// GC only deletes bare rows — an ORCID-bearing or split-name row is kept even
/// paperless, so manual edits never die to a respelled name.
fn sync_paper_authors(
    tx: &Transaction,
    paper_id: i64,
    authors: &[String],
    author_orcids: Option<&[Option<String>]>,
) -> Result<()> {
    let old_fks = LinkedAuthors { paper_id }.scalars::<i64>(tx)?;
    // No old links (every fresh insert) means the DELETE below has nothing to
    // delete — same WHERE clause as the SELECT — so skip it.
    if !old_fks.is_empty() {
        ClearedAuthors { paper_id }.execute(tx)?;
    }
    for (i, name) in authors.iter().enumerate() {
        let author_id = author_fk_for_name(tx, name)?;
        // Metadata occasionally lists the same author twice; the unique link
        // index keeps the first occurrence (and its AUTHOR_INDEX).
        AuthorLinkPaper {
            author_id,
            paper_id,
            author_index: Some(i as i64),
        }
        .execute(tx)?;
        if let Some(orcid) = author_orcids
            .and_then(|v| v.get(i))
            .and_then(|o| o.as_deref())
        {
            fill_orcid_if_null(tx, author_id, orcid)?;
        }
    }
    if !old_fks.is_empty() {
        let author_fks = list_to_sql(&old_fks);
        Orphans { author_fks }.execute(tx)?;
    }
    Ok(())
}

/// Relational half of dual tag storage: replaces the PAPER_TO_TAG rows
/// (PAPER_ID + composite (SOURCE_ID, VERSION)) for this paper.
pub(super) fn sync_paper_tags(
    tx: &Transaction,
    paper_id: i64,
    source_id: &str,
    version: i64,
    tags: Option<&[String]>,
) -> Result<()> {
    sync_paper_tags_for_versions(tx, &[(paper_id, version)], source_id, tags)
}

/// Multi-version form of `sync_paper_tags`: same replacement for every
/// (PAPER_ID, VERSION) row of one source_id, resolving each tag label's TAG_FK
/// once instead of once per version.
fn sync_paper_tags_for_versions(
    tx: &Transaction,
    rows: &[(i64, i64)],
    source_id: &str,
    tags: Option<&[String]>,
) -> Result<()> {
    for &(paper_id, _) in rows {
        ClearedTags { paper_id }.execute(tx)?;
    }
    // No rows means nothing to link — bail before FK resolution so a tag label
    // never gets a TAG row created without any paper referencing it.
    let Some(tags) = tags.filter(|_| !rows.is_empty()) else {
        return Ok(());
    };
    let tag_fks: Vec<i64> = tags
        .iter()
        .filter(|label| !label.is_empty())
        .map(|label| tag_fk_for_label(tx, label))
        .collect::<Result<_>>()?;
    for &(paper_id, version) in rows {
        for &tag_fk in &tag_fks {
            NewPaperTag {
                paper_id,
                source_id,
                version,
                tag_fk,
            }
            .execute(tx)?;
        }
    }
    Ok(())
}

/// Both halves of dual tag storage, for every (PAPER_ID, VERSION) row of one
/// source_id.
pub(super) fn store_tags(
    tx: &Transaction,
    rows: &[(i64, i64)],
    source_id: &str,
    tags: &[String],
) -> Result<()> {
    let paper_ids: Vec<i64> = rows.iter().map(|(paper_id, _)| *paper_id).collect();
    NewTags {
        paper_ids: list_to_sql(&paper_ids),
        tags: list_to_sql(tags),
    }
    .execute(tx)?;
    sync_paper_tags_for_versions(tx, rows, source_id, Some(tags))
}

/// Union of the paper's own tags and the extra tags, deduped. `None`/empty
/// extra leaves the paper's tags (incl. `None`) untouched — preserving the
/// NULL-vs-`[]` distinction in PAPER_META.TAGS.
fn merge_tags(base: &Option<Vec<String>>, extra: Option<&[String]>) -> Option<Vec<String>> {
    match extra {
        Some(e) if !e.is_empty() => {
            let mut out: Vec<String> = base.clone().unwrap_or_default();
            for t in e {
                if !out.contains(t) {
                    out.push(t.clone());
                }
            }
            Some(out)
        }
        _ => base.clone(),
    }
}

/// INSERT OR IGNORE one PAPER version + its PAPER_META, then sync the relational
/// tag/author rows; a duplicate (SOURCE_ID, VERSION) is a no-op.
/// `pdf_path`/`full_text`/`downloaded_source` are always NULL here and FTS is
/// untouched — set_full_text/repair/restore own the FTS index. tx-level so
/// callers (e.g. version_monitor) can share one atomic transaction.
pub(crate) fn write_paper_version_in_tx(
    tx: &Transaction,
    meta: &PaperMetadata,
    extra_tags: Option<&[String]>,
) -> Result<()> {
    let merged_tags = merge_tags(&meta.tags, extra_tags);
    let source_fk = ensure_paper_root_row(tx, &meta.source_id)?;
    let added = NewVersion {
        source_id: &meta.source_id,
        version: meta.version,
        title: &meta.title,
        category: meta.category.as_deref(),
        source_fk,
    }
    .execute(tx)?;
    if added == 0 {
        return Ok(());
    }
    let paper_id = tx.last_insert_rowid();
    NewMeta {
        paper_id,
        url: meta.url.as_deref(),
        published: &date_to_sql(meta.published),
        updated: meta.updated.map(date_to_sql).as_deref(),
        categories: meta.categories.as_deref().map(list_to_sql).as_deref(),
        doi: meta.doi.as_deref(),
        journal_ref: meta.journal_ref.as_deref(),
        comment: meta.comment.as_deref(),
        summary: &meta.summary,
        provider: meta.source.as_deref().unwrap_or_default(),
        authors: &list_to_sql(&meta.authors),
        tags: merged_tags.as_deref().map(list_to_sql).as_deref(),
    }
    .execute(tx)?;
    sync_paper_authors(tx, paper_id, &meta.authors, meta.author_orcids.as_deref())?;
    sync_paper_tags(
        tx,
        paper_id,
        &meta.source_id,
        meta.version,
        merged_tags.as_deref(),
    )?;
    Ok(())
}

/// Persist one paper version atomically (PAPER + PAPER_META + PAPER_ROOTS +
/// dual tag/author sync); `extra_tags` merged in. Returns (source_id, version).
pub fn save_paper_metadata(
    conn: &mut Connection,
    meta: &PaperMetadata,
    extra_tags: Option<&[String]>,
) -> Result<(String, i64)> {
    transaction(conn, |tx| write_paper_version_in_tx(tx, meta, extra_tags))?;
    Ok((meta.source_id.clone(), meta.version))
}

/// Persist many paper versions in ONE transaction (one IMMEDIATE tx per batch).
/// All-or-nothing. Returns the source_ids in input order (a dup version is a no-op).
pub fn save_papers_metadata(conn: &mut Connection, metas: &[PaperMetadata]) -> Result<Vec<String>> {
    if metas.is_empty() {
        return Ok(Vec::new());
    }
    transaction(conn, |tx| {
        for m in metas {
            write_paper_version_in_tx(tx, m, None)?;
        }
        Ok(metas.iter().map(|m| m.source_id.clone()).collect())
    })
}

/// UNION `tags` onto a paper's existing tags across BOTH halves of dual tag
/// storage: the JSON `PAPER_META.TAGS` list (all versions) and the relational
/// `PAPER_TO_TAG` rows (re-synced per version). Dedup preserves first-seen
/// order. Returns the merged tag list; errors if the paper has no latest version.
pub fn add_paper_tags(
    conn: &mut Connection,
    source_id: &str,
    tags: &[String],
) -> Result<Vec<String>> {
    transaction(conn, |tx| {
        let Some(mut merged) = latest_tags(tx, source_id)? else {
            return Err(CoreError::PaperNotFound(source_id.to_string()));
        };
        for t in tags {
            if !merged.contains(t) {
                merged.push(t.clone());
            }
        }
        let versions = VersionsOf { source_id }.rows(tx)?;
        store_tags(tx, &versions, source_id, &merged)?;
        Ok(merged)
    })
}

/// Remove `tags` from a paper across BOTH halves of dual tag storage (JSON list
/// on all versions + relational rows re-synced per version). Returns the
/// remaining tag list; errors if no latest version. Symmetric with `add_paper_tags`.
pub fn remove_paper_tags(
    conn: &mut Connection,
    source_id: &str,
    tags: &[String],
) -> Result<Vec<String>> {
    let remove: std::collections::HashSet<&str> = tags.iter().map(String::as_str).collect();
    transaction(conn, |tx| {
        let Some(mut updated) = latest_tags(tx, source_id)? else {
            return Err(CoreError::PaperNotFound(source_id.to_string()));
        };
        updated.retain(|t| !remove.contains(t.as_str()));
        let versions = VersionsOf { source_id }.rows(tx)?;
        store_tags(tx, &versions, source_id, &updated)?;
        Ok(updated)
    })
}

/// In-place metadata repair keyed by the stable SOURCE_FK, migrating SOURCE_ID
/// if the full id changed. FK checks are deferred to commit so the renames can
/// land in any order; the FTS rebuild must follow them — it reads the new id.
pub fn repair_paper(
    conn: &mut Connection,
    source_fk: i64,
    meta: &PaperMetadata,
    actor: Option<&str>,
) -> Result<()> {
    transaction(conn, |tx| {
        // Defer FK checks to commit: immediate FK rejects a parent-key rename
        // (PAPER.SOURCE_ID) while child rows (PAPER_TO_TAG) still reference the
        // old value, no matter the statement order.
        tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;
        let Some(old_id) = get_source_id(tx, source_fk)? else {
            return Ok(());
        };
        let new_id = &meta.source_id;
        let renamed = *new_id != old_id;
        if renamed {
            let (old_id, source_id) = (old_id.as_str(), new_id.as_str());
            RenamedVersions {
                source_fk,
                source_id,
            }
            .execute(tx)?;
            RenamedRoot {
                source_fk,
                source_id,
            }
            .execute(tx)?;
            RenamedTags { old_id, source_id }.execute(tx)?;
        }

        let Some((pid, ver)) = (VersionsOfRoot { source_fk }).rows(tx)?.pop() else {
            return Ok(());
        };

        if renamed {
            // The FTS keys (rowid == PAPER_ID) survive the rename; re-derive
            // so the rows' stored source_id strings pick up the new id.
            refresh_fts(tx, new_id)?;
        }

        RepairedVersion {
            paper_id: pid,
            title: &meta.title,
            category: meta.category.as_deref(),
        }
        .execute(tx)?;
        RepairedMeta {
            paper_id: pid,
            authors: list_to_sql(&meta.authors),
            published: date_to_sql(meta.published),
            doi: meta.doi.as_deref(),
            url: meta.url.as_deref(),
            summary: &meta.summary,
            tags: meta.tags.as_deref().map(list_to_sql),
        }
        .execute(tx)?;
        sync_paper_authors(tx, pid, &meta.authors, meta.author_orcids.as_deref())?;
        sync_paper_tags(tx, pid, new_id, ver, meta.tags.as_deref())?;
        // `actor` = Some: leave a PAPER_REPAIRS trail row (None = import replay).
        if let Some(actor) = actor {
            NewRepair {
                old_source_id: &old_id,
                new_source_id: new_id,
                actor,
            }
            .execute(tx)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{count, meta, seed};
    use super::super::*;
    use crate::storage::{db::open_in_memory, init_db, query::DbStatement};
    use chrono::NaiveDate;
    use rusqlite::Connection;

    #[test]
    fn save_paper_metadata_writes_dual_tag_author_storage() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();

        let m = meta("arxiv:2204.12985", 1);
        let (sid, ver) =
            save_paper_metadata(&mut conn, &m, Some(&["extra".into(), "ml".into()])).unwrap();
        assert_eq!((sid.as_str(), ver), ("arxiv:2204.12985", 1));

        // Re-read via the read path: relational + JSON both populated.
        let p = get_paper(&conn, "arxiv:2204.12985", None).unwrap().unwrap();
        assert_eq!(p.title, "T");
        assert_eq!(p.authors, vec!["Alice".to_string(), "Bob".to_string()]);
        assert_eq!(p.categories, vec!["cs.LG".to_string(), "cs.AI".to_string()]);
        // merge_tags: union, deduped ("ml" not doubled), order base-then-extra.
        assert_eq!(p.tags, vec!["ml".to_string(), "extra".to_string()]);
        assert_eq!(p.published, NaiveDate::from_ymd_opt(2024, 3, 5));
        assert!(!p.has_pdf);

        // Relational half: PAPER_TO_AUTHOR + PAPER_TO_TAG rows really exist.
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM PAPER_TO_AUTHOR pta JOIN PAPER p USING (PAPER_ID) WHERE p.SOURCE_ID = ?", "arxiv:2204.12985"),
            2
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM PAPER_TO_TAG WHERE SOURCE_ID = ?",
                "arxiv:2204.12985"
            ),
            2 // ml + extra
        );

        // Re-saving the same (source_id, version) is a no-op (INSERT OR IGNORE).
        save_paper_metadata(&mut conn, &m, None).unwrap();
        assert_eq!(
            crate::test_support::get_all_versions(&conn, "arxiv:2204.12985")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn save_papers_metadata_bulk_saves_all_in_input_order() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();

        // Duplicate (source_id, version) inside the batch: id echoed, row not doubled.
        let ids = save_papers_metadata(
            &mut conn,
            &[meta("arxiv:A", 1), meta("arxiv:B", 1), meta("arxiv:A", 1)],
        )
        .unwrap();
        assert_eq!(ids, vec!["arxiv:A", "arxiv:B", "arxiv:A"]);
        assert_eq!(
            crate::test_support::get_all_versions(&conn, "arxiv:A")
                .unwrap()
                .len(),
            1
        );

        // Same stored shape as the per-paper path (dual author storage populated).
        let p = get_paper(&conn, "arxiv:B", None).unwrap().unwrap();
        assert_eq!(p.authors, vec!["Alice".to_string(), "Bob".to_string()]);

        // UPDATED_AT keeps its legacy date-only precision (now set in the
        // INSERT rather than a follow-up UPDATE).
        let updated_at: String = conn
            .query_row("SELECT UPDATED_AT FROM PAPER LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(updated_at.len(), 10, "date-only, got {updated_at:?}");

        assert!(save_papers_metadata(&mut conn, &[]).unwrap().is_empty());
    }

    #[test]
    fn sync_paper_authors_fills_null_orcid_but_never_overwrites() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();

        let mut m = meta("arxiv:2204.12985", 1);
        m.author_orcids = Some(vec![Some("0000-1".to_string()), None]);
        save_paper_metadata(&mut conn, &m, None).unwrap();

        fn orcid(conn: &Connection, name: &str) -> Option<String> {
            conn.query_row(
                "SELECT AUTHOR_ORCID FROM AUTHOR WHERE AUTHOR_FULL_NAME = ?",
                [name],
                |r| r.get(0),
            )
            .unwrap()
        }
        assert_eq!(orcid(&conn, "Alice").as_deref(), Some("0000-1"));
        assert_eq!(orcid(&conn, "Bob"), None);

        // A second paper reusing the same author names (matched by name, not FK)
        // with a *different* orcid for Alice must not clobber the one already
        // stored, while still filling Bob's still-NULL orcid.
        let mut m2 = meta("arxiv:9999.99999", 1);
        m2.author_orcids = Some(vec![Some("0000-9".to_string()), Some("0000-2".to_string())]);
        save_paper_metadata(&mut conn, &m2, None).unwrap();
        assert_eq!(orcid(&conn, "Alice").as_deref(), Some("0000-1")); // unchanged
        assert_eq!(orcid(&conn, "Bob").as_deref(), Some("0000-2")); // filled, was NULL
    }

    #[test]
    fn author_gc_spares_manual_orcid_on_respelled_name() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        save_paper_metadata(&mut conn, &meta("arxiv:X", 1), None).unwrap();
        let source_fk = ensure_paper_root(&mut conn, "arxiv:X").unwrap();

        // Manually set Alice's ORCID via the real manual-edit path.
        let alice_fk: i64 = conn
            .query_row(
                "SELECT AUTHOR_FK FROM AUTHOR WHERE AUTHOR_FULL_NAME = 'Alice'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let edit = crate::service::author::AuthorUpdate {
            author_id: alice_fk,
            full_name: None,
            first_name: None,
            last_name: None,
            orcid: Some("0000-7".into()),
        };
        edit.execute(&conn).unwrap();

        // Re-save with both names respelled: old spellings become paperless.
        let mut m2 = meta("arxiv:X", 1);
        m2.authors = vec!["Alicia".into(), "Robert".into()];
        repair_paper(&mut conn, source_fk, &m2, None).unwrap();

        // Alice's row holds a manually-set ORCID -> exempt from GC.
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM AUTHOR WHERE AUTHOR_FK = ? AND AUTHOR_ORCID = '0000-7'",
                [alice_fk],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 1, "manual ORCID row must survive a respelling");

        // Bob's row held nothing beyond the auto-created name -> still GC'd.
        let bob: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM AUTHOR WHERE AUTHOR_FULL_NAME = 'Bob'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bob, 0, "bare paperless rows are still garbage-collected");
    }

    #[test]
    fn add_then_remove_paper_tags_syncs_both_halves() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        seed(&conn); // 2 versions, PAPER_META.TAGS = ["ml"], no relational rows yet
        let sid = "arxiv:2204.12985";
        let label_rows = "SELECT COUNT(*) FROM PAPER_TO_TAG pt JOIN TAG t ON pt.TAG_FK = t.TAG_FK \
                          WHERE pt.SOURCE_ID = ? AND t.TAG = ";

        // add: union onto ["ml"], dedup first-seen order, across all versions + both halves.
        let after_add = add_paper_tags(&mut conn, sid, &["nlp".into(), "ml".into()]).unwrap();
        assert_eq!(after_add, vec!["ml".to_string(), "nlp".to_string()]);
        assert_eq!(
            get_paper(&conn, sid, None).unwrap().unwrap().tags,
            after_add
        ); // JSON half
           // relational half synced for BOTH versions (2 rows per tag).
        assert_eq!(count(&conn, &format!("{label_rows}'ml'"), sid), 2);
        assert_eq!(count(&conn, &format!("{label_rows}'nlp'"), sid), 2);

        // remove: drop "ml" from both halves; "nlp" survives.
        let after_rm = remove_paper_tags(&mut conn, sid, &["ml".into()]).unwrap();
        assert_eq!(after_rm, vec!["nlp".to_string()]);
        assert_eq!(
            get_paper(&conn, sid, None).unwrap().unwrap().tags,
            vec!["nlp".to_string()]
        );
        assert_eq!(count(&conn, &format!("{label_rows}'ml'"), sid), 0); // relational row gone
        assert_eq!(count(&conn, &format!("{label_rows}'nlp'"), sid), 2);

        // a missing paper errors (no latest version), matching add_paper_tags.
        assert!(remove_paper_tags(&mut conn, "arxiv:nope", &["x".into()]).is_err());
    }

    #[test]
    fn save_then_repair_renames_and_moves_fts() {
        let mut conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        save_paper_metadata(&mut conn, &meta("arxiv:OLD", 1), None).unwrap();
        let source_fk = ensure_paper_root(&mut conn, "arxiv:OLD").unwrap();

        // Put full_text into FTS under the old id.
        set_full_text(&mut conn, "arxiv:OLD", 1, Some("hello tex")).unwrap();
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM papers_fts WHERE source_id = ?",
                "arxiv:OLD"
            ),
            1
        );

        let mut m2 = meta("arxiv:NEW", 1);
        m2.title = "Repaired".into();
        m2.tags = Some(vec!["t1".into(), "t2".into()]);
        m2.authors = vec!["Carol".into()];
        repair_paper(&mut conn, source_fk, &m2, None).unwrap();

        // SOURCE_ID migrated across PAPER_ROOTS, PAPER, PAPER_TO_TAG.
        assert!(get_paper(&conn, "arxiv:OLD", None).unwrap().is_none());
        let p = get_paper(&conn, "arxiv:NEW", None).unwrap().unwrap();
        assert_eq!(p.title, "Repaired");
        assert_eq!(p.authors, vec!["Carol".to_string()]);
        assert_eq!(p.tags, vec!["t1".to_string(), "t2".to_string()]);
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM PAPER_TO_TAG WHERE SOURCE_ID = ?",
                "arxiv:NEW"
            ),
            2
        );
        // FTS row moved old -> new, none left behind.
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM papers_fts WHERE source_id = ?",
                "arxiv:OLD"
            ),
            0
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM papers_fts WHERE source_id = ?",
                "arxiv:NEW"
            ),
            1
        );
        // Old author GC'd (no paper references "Alice"/"Bob" any more).
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM AUTHOR", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
