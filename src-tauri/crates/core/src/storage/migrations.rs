//! Idempotent startup migrations. Plan §5.3 + D6.
//!
//! NON-NEGOTIABLE: every migration here runs on EVERY startup against real user
//! DBs, so each MUST be idempotent — via a `PRAGMA`/index guard below or
//! `IF NOT EXISTS` in the SQL. Re-running is the normal case: usually all no-op.
//!
//! DDL lives in `crates/core/sql/migrations/` (and `schema/tables/` for tables
//! added post-schema), embedded with `include_str!`; the rest is derived here.

use std::collections::HashMap;

use junc_opt::{Delete, Insert, Select, Update};
use rusqlite::Connection;

use crate::error::Result;
use crate::storage::queries::tag::{DeletedTag, UntaggedPapers, UntaggedProjects};
use crate::storage::query::DbStatement;
use crate::storage::schema::Definition;

/// Run all idempotent post-schema migrations in order. Call between
/// `apply_tables` and `apply_views` (views select columns these add); see
/// `super::init_db`, which runs `dedup_project_to_paper` before apply_tables.
pub fn run_migrations(conn: &Connection) -> Result<()> {
    paper_roots_soft_delete(conn)?;
    paper_meta_provider(conn)?;
    search_state_sort_json(conn)?;
    tag_label_unique_index(conn)?;
    project_to_tag_unique_index(conn)?;
    project_to_paper_unique_index(conn)?;
    author_full_name_index(conn)?;
    annotation_table(conn)?;
    version_check_table(conn)?;
    UnindexedNotes.execute(conn)?;
    project_reading_list_flag(conn)?;
    paper_to_reading_cascade_fk(conn)?;
    project_share_id(conn)?;
    note_uuid(conn)?;
    annotation_uuid(conn)?;
    rss_feed_tables(conn)?;
    rss_cache_entry_table(conn)?;
    paper_sort_indexes(conn)?;
    link_table_indexes(conn)?;
    paper_source_fk_index(conn)?;
    paper_to_author_unique(conn)?;
    integrity_quarantine_table(conn)?;
    paper_repairs_table(conn)?;
    schema_migration_events_table(conn)?;
    papers_fts_per_version(conn)?;
    note_lineage_fk(conn)?;
    Ok(())
}

// ── guards ────────────────────────────────────────────────────────────────

/// Column-present check via `PRAGMA table_info` (col 1 = name). Table names are
/// hardcoded constants below — PRAGMA cannot bind them, so format! is safe here.
fn has_column(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(names.iter().any(|n| n.eq_ignore_ascii_case(col)))
}

fn index_exists(conn: &Connection, name: &str) -> Result<bool> {
    let index = Definition {
        kind: "index",
        name,
    };
    Ok(index.row(conn)?.is_some())
}

/// Whether PAPER_TO_READING already has a FK referencing PROJECT_TO_PAPER
/// (column 2 of `PRAGMA foreign_key_list` is the referenced table name).
fn paper_to_reading_has_cascade_fk(conn: &Connection) -> Result<bool> {
    Ok(conn
        .prepare("PRAGMA foreign_key_list(PAPER_TO_READING)")?
        .query_map([], |r| r.get::<_, String>(2))?
        .collect::<rusqlite::Result<Vec<String>>>()?
        .iter()
        .any(|t| t.eq_ignore_ascii_case("PROJECT_TO_PAPER")))
}

/// Whether NOTE already carries the composite same-lineage FK: only that FK
/// contributes a foreign_key_list row referencing PAPER from SOURCE_FK
/// (cols 2/3 = referenced table, from-column).
fn note_has_lineage_fk(conn: &Connection) -> Result<bool> {
    Ok(conn
        .prepare("PRAGMA foreign_key_list(NOTE)")?
        .query_map([], |r| r.try_into())?
        .collect::<rusqlite::Result<Vec<(i64, i64, String, String)>>>()?
        .iter()
        .any(|(_, _, table, from)| {
            table.eq_ignore_ascii_case("PAPER") && from.eq_ignore_ascii_case("SOURCE_FK")
        }))
}

// ── 1. PAPER_ROOTS soft-delete columns ──────────────────────────────────────

fn paper_roots_soft_delete(conn: &Connection) -> Result<()> {
    if !has_column(conn, "PAPER_ROOTS", "STATUS")? {
        conn.execute_batch(include_str!(
            "../../sql/migrations/01_paper_roots_status.sql"
        ))?;
    }
    if !has_column(conn, "PAPER_ROOTS", "DELETED_AT")? {
        conn.execute_batch(include_str!(
            "../../sql/migrations/01_paper_roots_deleted_at.sql"
        ))?;
    }
    Ok(())
}

// ── 2. PAPER_META.PROVIDER ───────────────────────────────────────────────────

fn paper_meta_provider(conn: &Connection) -> Result<()> {
    if !has_column(conn, "PAPER_META", "PROVIDER")? {
        conn.execute_batch(include_str!(
            "../../sql/migrations/02_paper_meta_provider.sql"
        ))?;
    }
    Ok(())
}

// ── 3. SEARCH_STATE.SORT_JSON ────────────────────────────────────────────────

fn search_state_sort_json(conn: &Connection) -> Result<()> {
    if !has_column(conn, "SEARCH_STATE", "SORT_JSON")? {
        conn.execute_batch(include_str!(
            "../../sql/migrations/03_search_state_sort_json.sql"
        ))?;
    }
    Ok(())
}

// ── 4. TAG case-insensitive unique label ─────────────────────────────────────

#[derive(Select)]
#[table("TAG")]
#[columns("TAG_FK", "TAG")]
#[row((i64, Option<String>))]
#[order_by("TAG_FK")]
struct Labels;

/// The tag about to be deleted, and the one it folds into.
#[derive(Insert)]
#[table("INTEGRITY_QUARANTINE")]
#[from("TAG")]
#[set("SOURCE_TABLE", "'TAG'")]
#[set("SOURCE_KEY", "TAG_FK")]
#[set(
    "REASON",
    "'tag_label_unique_index: case-fold duplicate of TAG_FK ' || :canonical"
)]
#[set(
    "PAYLOAD_JSON",
    "json_object('TAG_FK', TAG_FK, 'TAG', TAG, \
     'CREATED_AT', CREATED_AT, 'UPDATED_AT', UPDATED_AT)"
)]
#[filter("TAG_FK = :tag_fk")]
struct QuarantinedTag {
    tag_fk: i64,
    canonical: i64,
}

#[derive(Update)]
#[table("PROJECT_TO_TAG")]
#[or_ignore]
struct RemappedProjects {
    #[column("TAG_FK")]
    canonical: i64,
    #[key]
    tag_fk: i64,
}

#[derive(Update)]
#[table("PAPER_TO_TAG")]
#[or_ignore]
struct RemappedPapers {
    #[column("TAG_FK")]
    canonical: i64,
    #[key]
    tag_fk: i64,
}

#[derive(Delete)]
#[table("PAPER_TO_TAG")]
#[filter("PTT_FK NOT IN (SELECT MIN(PTT_FK) FROM PAPER_TO_TAG GROUP BY PAPER_ID, TAG_FK)")]
struct DoublePaperTags;

/// Collapse case-variant duplicate tags onto the canonical (lowest-TAG_FK) row,
/// remap the bridge tables, then enforce `UNIQUE (TAG COLLATE NOCASE)`.
/// Deleted loser TAG rows are quarantined in INTEGRITY_QUARANTINE first.
fn tag_label_unique_index(conn: &Connection) -> Result<()> {
    if index_exists(conn, "idx_tag_label_unique")? {
        return Ok(());
    }
    // fetchall first; the remap loop issues writes that would invalidate a live cursor.
    let rows = Labels.rows(conn)?;

    // canonical = min TAG_FK per lowercased label (rows are FK-ordered).
    let mut canonical: HashMap<String, i64> = HashMap::new();
    for (fk, tag) in &rows {
        if let Some(t) = tag {
            canonical.entry(t.to_lowercase()).or_insert(*fk);
        }
    }

    let mut remapped = false;
    for &(tag_fk, ref tag) in &rows {
        let Some(t) = tag else { continue };
        let canonical = canonical[&t.to_lowercase()];
        if canonical != tag_fk {
            if !remapped {
                integrity_quarantine_table(conn)?;
            }
            remapped = true;
            QuarantinedTag { tag_fk, canonical }.execute(conn)?;
            // UPDATE OR IGNORE absorbs the link onto the canonical FK; the DELETE
            // sweeps any link that could not move (canonical link already existed).
            RemappedProjects { canonical, tag_fk }.execute(conn)?;
            UntaggedProjects { tag_fk }.execute(conn)?;
            RemappedPapers { canonical, tag_fk }.execute(conn)?;
            UntaggedPapers { tag_fk }.execute(conn)?;
            DeletedTag { tag_fk }.execute(conn)?;
        }
    }
    if remapped {
        DoublePaperTags.execute(conn)?;
    }
    conn.execute_batch(include_str!(
        "../../sql/migrations/04_tag_label_unique_index.sql"
    ))?;
    Ok(())
}

// ── 5. PROJECT_TO_TAG unique (PROJECT_FK, TAG_FK) ────────────────────────────

#[derive(Delete)]
#[table("PROJECT_TO_TAG")]
#[filter(
    "PROJECT_TO_TAG_FK NOT IN \
     (SELECT MIN(PROJECT_TO_TAG_FK) FROM PROJECT_TO_TAG GROUP BY PROJECT_FK, TAG_FK)"
)]
struct DoubleProjectTags;

fn project_to_tag_unique_index(conn: &Connection) -> Result<()> {
    if index_exists(conn, "idx_project_to_tag_unique")? {
        return Ok(());
    }
    DoubleProjectTags.execute(conn)?;
    conn.execute_batch(include_str!(
        "../../sql/migrations/05_project_to_tag_unique_index.sql"
    ))?;
    Ok(())
}

// ── 6. PROJECT_TO_PAPER unique (PROJECT_FK, SOURCE_FK) ───────────────────────

/// Creates the unique index whose duplicates `dedup_project_to_paper` (run
/// BEFORE apply_tables) already cleared. Kept out of PROJECT_TO_PAPER.sql, which
/// runs pre-dedup; MUST precede `paper_to_reading_cascade_fk`'s parent-key INSERT.
fn project_to_paper_unique_index(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!(
        "../../sql/migrations/06_project_to_paper_unique_index.sql"
    ))?;
    Ok(())
}

#[derive(Delete)]
#[table("PROJECT_TO_PAPER")]
#[filter(
    "PROJECT_TO_PAPER_FK NOT IN \
     (SELECT MIN(PROJECT_TO_PAPER_FK) FROM PROJECT_TO_PAPER GROUP BY PROJECT_FK, SOURCE_FK)"
)]
struct DoubleMembers;

/// Pre-schema dedup of PROJECT_TO_PAPER — the one migration that MUST run
/// BEFORE `apply_tables`: once PAPER_TO_READING's composite FK exists, ANY DML
/// on PROJECT_TO_PAPER with an unindexed parent key fails "foreign key
/// mismatch". No-ops when the table is missing or the unique index exists.
/// Pinned by `schema::tests::dedup_project_to_paper_must_run_before_apply_tables`.
pub fn dedup_project_to_paper(conn: &Connection) -> Result<()> {
    let table = Definition {
        kind: "table",
        name: "PROJECT_TO_PAPER",
    };
    if table.row(conn)?.is_none() || index_exists(conn, "idx_project_to_paper_unique")? {
        return Ok(());
    }
    DoubleMembers.execute(conn)?;
    Ok(())
}

// ── 7. AUTHOR_FULL_NAME case-insensitive index (non-unique) ──────────────────

fn author_full_name_index(conn: &Connection) -> Result<()> {
    // CREATE INDEX IF NOT EXISTS is itself idempotent — no separate guard needed.
    conn.execute_batch(include_str!(
        "../../sql/migrations/07_author_full_name_index.sql"
    ))?;
    Ok(())
}

// ── 8. ANNOTATION table (PDF highlights) ─────────────────────────────────────

/// Added after the initial schema, so created here (not TABLE_DDL) to reach
/// existing DBs; `CREATE TABLE IF NOT EXISTS` keeps it idempotent. Its FK
/// referents come from apply_tables, which runs first.
fn annotation_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../../schema/tables/ANNOTATION.sql"))?;
    Ok(())
}

// ── 9. VERSION_CHECK table (arXiv new-version monitoring) ──────────────────────

/// Per-root poll bookkeeping for the version monitor: LAST_CHECKED_AT drives the
/// stalest-first rotation, NEW_VERSION holds an un-acknowledged discovery.
fn version_check_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../../schema/tables/VERSION_CHECK.sql"))?;
    Ok(())
}

// ── 10. Backfill notes_fts for notes that predate the FTS table ────────────────

/// The notes_fts triggers only index NOTE rows written after the table existed;
/// index any pre-existing note (`NOT IN` skips rows already indexed).
#[derive(Insert)]
#[table("notes_fts")]
#[from("NOTE", "TITLE, SOURCE_FK")]
#[set("rowid", "NOTE_SK")]
#[set("note", "CAST(NOTE AS TEXT)")]
#[filter("NOTE_SK NOT IN (SELECT rowid FROM notes_fts)")]
struct UnindexedNotes;

// ── 11. PROJECT.IS_READING_LIST flag ─────────────────────────────────────────

/// Marks a project as a reading list (0 = normal project, 1 = reading list).
/// Per-paper reading status for such projects lives sparsely in PAPER_TO_READING.
fn project_reading_list_flag(conn: &Connection) -> Result<()> {
    if !has_column(conn, "PROJECT", "IS_READING_LIST")? {
        conn.execute_batch(include_str!(
            "../../sql/migrations/11_project_reading_list_flag.sql"
        ))?;
    }
    Ok(())
}

// ── 12. PAPER_TO_READING → PROJECT_TO_PAPER composite cascade FK ────────────

/// Statuses without a membership, which the rebuild drops.
#[derive(Insert)]
#[table("INTEGRITY_QUARANTINE")]
#[from("PAPER_TO_READING")]
#[set("SOURCE_TABLE", "'PAPER_TO_READING'")]
#[set("SOURCE_KEY", "PROJECT_FK || ':' || SOURCE_FK")]
#[set(
    "REASON",
    "'paper_to_reading_cascade_fk: no PROJECT_TO_PAPER membership'"
)]
#[set(
    "PAYLOAD_JSON",
    "json_object('PROJECT_FK', PROJECT_FK, 'SOURCE_FK', SOURCE_FK, \
     'STATUS', STATUS, 'UPDATED_AT', UPDATED_AT)"
)]
#[filter(
    "NOT EXISTS (SELECT 1 FROM PROJECT_TO_PAPER m \
     WHERE m.PROJECT_FK = PAPER_TO_READING.PROJECT_FK AND m.SOURCE_FK = PAPER_TO_READING.SOURCE_FK)"
)]
struct QuarantinedStatuses;

/// The rest.
#[derive(Insert)]
#[schema("schema", "sql/migrations/12_paper_to_reading_new.sql")]
#[table("PAPER_TO_READING_NEW")]
#[from("PAPER_TO_READING", "PROJECT_FK, SOURCE_FK, STATUS, UPDATED_AT")]
#[join("PROJECT_TO_PAPER", "PROJECT_TO_PAPER.PROJECT_FK", "PROJECT_FK")]
#[filter("PROJECT_TO_PAPER.SOURCE_FK = PAPER_TO_READING.SOURCE_FK")]
struct KeptStatuses;

/// Rebuilds PAPER_TO_READING with a composite `ON DELETE CASCADE` FK to
/// PROJECT_TO_PAPER so reading status drops with project membership (SQLite has
/// no ADD CONSTRAINT; fresh installs get it from TABLE_DDL, guard no-ops). MUST
/// follow `project_to_paper_unique_index`; the JOIN drops pre-existing orphans.
fn paper_to_reading_cascade_fk(conn: &Connection) -> Result<()> {
    if paper_to_reading_has_cascade_fk(conn)? {
        return Ok(());
    }
    // The rebuild quarantines its orphan drops; the table must already exist.
    integrity_quarantine_table(conn)?;
    let tx = conn.unchecked_transaction()?;
    QuarantinedStatuses.execute(&tx)?;
    tx.execute_batch(include_str!(
        "../../sql/migrations/12_paper_to_reading_new.sql"
    ))?;
    KeptStatuses.execute(&tx)?;
    tx.execute_batch(include_str!(
        "../../sql/migrations/12_paper_to_reading_cascade_fk.sql"
    ))?;
    Ok(tx.commit()?)
}

// ── 13. PROJECT.SHARE_ID (persisted share identity, uuid v4) ─────────────────

/// Set lazily by `ensure_share_id`/`adopt_share_id`, never at creation.
fn project_share_id(conn: &Connection) -> Result<()> {
    if !has_column(conn, "PROJECT", "SHARE_ID")? {
        conn.execute_batch(include_str!(
            "../../sql/migrations/13_project_share_id_column.sql"
        ))?;
    }
    conn.execute_batch(include_str!(
        "../../sql/migrations/13_project_share_id_unique_index.sql"
    ))?;
    Ok(())
}

/// Backfill every NULL `col` with a fresh uuid v4, then run `unique_index`.
/// Runs on every startup.
fn backfill_uuid_column(
    conn: &Connection,
    table: &str,
    col: &str,
    unique_index: &str,
) -> Result<()> {
    let ids: Vec<i64> = conn
        .prepare(&format!("SELECT rowid FROM {table} WHERE {col} IS NULL"))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare(&format!("UPDATE {table} SET {col} = ?1 WHERE rowid = ?2"))?;
    let tx = conn.unchecked_transaction()?;
    for id in ids {
        stmt.execute(rusqlite::params![uuid::Uuid::new_v4().to_string(), id])?;
    }
    tx.commit()?;
    conn.execute_batch(unique_index)?;
    Ok(())
}

// ── 14. NOTE.NOTE_UUID (stable note identity) ────────────────────────────────

fn note_uuid(conn: &Connection) -> Result<()> {
    if !has_column(conn, "NOTE", "NOTE_UUID")? {
        conn.execute_batch(include_str!("../../sql/migrations/14_note_uuid_column.sql"))?;
    }
    backfill_uuid_column(
        conn,
        "NOTE",
        "NOTE_UUID",
        include_str!("../../sql/migrations/14_note_uuid_unique_index.sql"),
    )
}

// ── 15. ANNOTATION.ANNOTATION_UUID (stable annotation identity) ──────────────

/// ANNOTATION itself is created by `annotation_table` (runs earlier);
/// the guard adds the column to DBs created before it existed.
fn annotation_uuid(conn: &Connection) -> Result<()> {
    if !has_column(conn, "ANNOTATION", "ANNOTATION_UUID")? {
        conn.execute_batch(include_str!(
            "../../sql/migrations/15_annotation_uuid_column.sql"
        ))?;
    }
    backfill_uuid_column(
        conn,
        "ANNOTATION",
        "ANNOTATION_UUID",
        include_str!("../../sql/migrations/15_annotation_uuid_unique_index.sql"),
    )
}

// ── 16. RSS feed tables (persisted home-feed items, dismiss state, filter rules) ──

/// Added after the initial schema, so created here like ANNOTATION. Order matters:
/// RSS_PAPER's FK needs RSS_PAPER_ROOTS to already exist.
fn rss_feed_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../../schema/tables/RSS_PAPER_ROOTS.sql"))?;
    conn.execute_batch(include_str!("../../schema/tables/RSS_PAPER.sql"))?;
    conn.execute_batch(include_str!("../../schema/tables/RSS_FILTER_RULE.sql"))?;
    Ok(())
}

// ── 17. RSS_CACHE_ENTRY table (persisted per-URL feed entries, replaces the
//        old in-memory last-response cache) ─────────────────────────────────

/// Added after the initial schema, same pattern as `rss_feed_tables` above.
fn rss_cache_entry_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../../schema/tables/RSS_CACHE_ENTRY.sql"))?;
    Ok(())
}

// ── 18. Library sort indexes (PAPER.TITLE/SOURCE_FK, PAPER_META.PUBLISHED) ──

/// The `PaperSort` orderings. Live here (not TABLE_DDL, which runs before the
/// column-adding migrations); guarded on PUBLISHED existing — skipping
/// speed-only indexes on a stripped legacy DB is the harmless branch.
fn paper_sort_indexes(conn: &Connection) -> Result<()> {
    if has_column(conn, "PAPER_META", "PUBLISHED")? {
        conn.execute_batch(include_str!(
            "../../sql/migrations/18_paper_sort_indexes.sql"
        ))?;
    }
    Ok(())
}

// ── 19. Link-table lookup indexes (PAPER_TO_AUTHOR, PAPER_TO_TAG, NOTE, …) ──

/// Purely-for-speed indexes on the link tables' lookup columns (see the SQL file);
/// original-schema columns, so CREATE INDEX IF NOT EXISTS is the only guard needed.
fn link_table_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!(
        "../../sql/migrations/19_link_table_indexes.sql"
    ))?;
    Ok(())
}

// ── 20. PAPER(SOURCE_FK, VERSION) lookup index ──────────────────────────────

/// PAPER (SOURCE_FK, VERSION) speed index; also retires 18's old
/// single-column index, whose name this once collided with.
fn paper_source_fk_index(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!(
        "../../sql/migrations/20_paper_source_fk_index.sql"
    ))?;
    Ok(())
}

// ── 21. PAPER_TO_AUTHOR (PAPER_ID, AUTHOR_FK) unique index ──────────────────

/// Keeps the oldest row (the original AUTHOR_INDEX).
#[derive(Delete)]
#[table("PAPER_TO_AUTHOR")]
#[filter("PTA_FK NOT IN (SELECT MIN(PTA_FK) FROM PAPER_TO_AUTHOR GROUP BY PAPER_ID, AUTHOR_FK)")]
struct DoubleAuthors;

/// Dedupe + unique index so re-linking an author is idempotent. Guarded on
/// the index: once it exists no duplicate can form, so the DELETE sweep only
/// ever runs once per install.
fn paper_to_author_unique(conn: &Connection) -> Result<()> {
    if !index_exists(conn, "idx_paper_to_author_unique")? {
        DoubleAuthors.execute(conn)?;
        conn.execute_batch(include_str!(
            "../../sql/migrations/21_paper_to_author_unique.sql"
        ))?;
    }
    Ok(())
}

// ── 22. INTEGRITY_QUARANTINE table (rows destructive migrations drop) ───────

/// Also the shared create-if-missing guard `tag_label_unique_index` and
/// `paper_to_reading_cascade_fk` call before quarantining: on a legacy upgrade
/// they run before this reaches the end of `run_migrations`.
fn integrity_quarantine_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../../schema/tables/INTEGRITY_QUARANTINE.sql"))?;
    Ok(())
}

// ── 23. PAPER_REPAIRS table (repair/merge identity trail) ───────────────────

fn paper_repairs_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../../schema/tables/PAPER_REPAIRS.sql"))?;
    Ok(())
}

// ── 24. SCHEMA_MIGRATION_EVENTS table (migration audit log) ─────────────────

/// One row per version transition `init_db` runs: from/target version, status,
/// path of the pre-migration copy. Also called FIRST in `init_db` (before any
/// other DDL) so a failing legacy upgrade still gets its row.
pub fn schema_migration_events_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!(
        "../../schema/tables/SCHEMA_MIGRATION_EVENTS.sql"
    ))?;
    Ok(())
}

// ── 25. papers_fts one row per version, keyed by rowid == PAPER_ID ───────────

/// The `paper_index_text` derivation, inlined against the base tables: the view
/// may be absent or an old shape when migrations run.
#[derive(Insert)]
#[table("papers_fts")]
#[from("PAPER", "SOURCE_ID, VERSION")]
#[join("PAPER_META", "PAPER_META.PAPER_ID", "PAPER_ID")]
#[join("PAPER_ROOTS", "PAPER_ROOTS.SOURCE_FK", "SOURCE_FK")]
#[set("rowid", "PAPER.PAPER_ID")]
#[set("full_text", "FULL_TEXT")]
#[filter("PAPER_ROOTS.STATUS = 'active'")]
#[filter("COALESCE(FULL_TEXT, '') != ''")]
struct IndexedVersions;

/// Rebuild + repopulate papers_fts with one row per version with text, keyed
/// by rowid == PAPER_ID, so every stored body is searchable and every keyed
/// delete is a rowid lookup. Guarded on the stored DDL: both legacy shapes
/// (v0.2.0's indexed paper_id and the dev-only rowid == SOURCE_FK rekey this
/// migration absorbed) lack the `version` column. Fresh installs get the new
/// shape from TABLE_DDL and skip.
fn papers_fts_per_version(conn: &Connection) -> Result<()> {
    let table = Definition {
        kind: "table",
        name: "papers_fts",
    };
    match table.scalar::<String>(conn)? {
        Some(sql) if !sql.contains("version") => {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(include_str!(
                "../../sql/migrations/25_papers_fts_per_version.sql"
            ))?;
            IndexedVersions.execute(&tx)?;
            Ok(tx.commit()?)
        }
        _ => Ok(()),
    }
}

// ── 26. NOTE composite same-lineage FK ───────────────────────────────────────

/// Every note; a pin to another lineage's paper becomes NULL.
#[derive(Insert)]
#[schema("schema", "sql/migrations/26_note_new.sql")]
#[table("NOTE_NEW")]
#[from(
    "NOTE",
    "NOTE_SK, SOURCE_FK, PROJECT_FK, TITLE, NOTE, NOTE_UUID, CREATED_AT, UPDATED_AT"
)]
#[set(
    "PAPER_ID_FK",
    "(SELECT p.PAPER_ID FROM PAPER p \
     WHERE p.PAPER_ID = NOTE.PAPER_ID_FK AND p.SOURCE_FK = NOTE.SOURCE_FK)"
)]
struct KeptNotes;

/// Rebuild NOTE with a deferred composite (SOURCE_FK, PAPER_ID_FK) FK to PAPER
/// so a version pin from another lineage is DDL-refused (SQLite cannot ADD a
/// FK; fresh installs get it from TABLE_DDL). MUST follow `note_uuid` — the
/// copy carries NOTE_UUID. Re-runs notes_fts.sql after: the rebuild drops the
/// NOTE triggers, and apply_tables already ran this open.
fn note_lineage_fk(conn: &Connection) -> Result<()> {
    if note_has_lineage_fk(conn)? {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(include_str!("../../sql/migrations/26_note_new.sql"))?;
    KeptNotes.execute(&tx)?;
    tx.execute_batch(include_str!(
        "../../sql/migrations/26_note_composite_lineage_fk.sql"
    ))?;
    tx.commit()?;
    Ok(conn.execute_batch(include_str!("../../schema/tables/notes_fts.sql"))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::schema;

    #[test]
    fn migrations_are_idempotent() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        schema::apply_tables(&conn).unwrap();
        // First pass creates whatever TABLE_DDL doesn't (unique indexes, ANNOTATION,
        // VERSION_CHECK); the second must see every guard trip and be a silent no-op.
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap();
        assert!(has_column(&conn, "PROJECT", "IS_READING_LIST").unwrap());
        assert!(has_column(&conn, "PROJECT", "SHARE_ID").unwrap());
        assert!(has_column(&conn, "NOTE", "NOTE_UUID").unwrap());
        assert!(has_column(&conn, "ANNOTATION", "ANNOTATION_UUID").unwrap());
        assert!(index_exists(&conn, "idx_note_uuid_unique").unwrap());
        assert!(index_exists(&conn, "idx_annotation_uuid_unique").unwrap());
        assert!(index_exists(&conn, "idx_project_share_id_unique").unwrap());
        assert!(paper_to_reading_has_cascade_fk(&conn).unwrap());
        assert!(index_exists(&conn, "idx_tag_label_unique").unwrap());
        assert!(index_exists(&conn, "idx_project_to_paper_unique").unwrap());
        assert!(index_exists(&conn, "idx_author_full_name").unwrap());
        // The ANNOTATION table is created by the migration, not TABLE_DDL.
        let annotation_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='ANNOTATION'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(annotation_tables, 1);
        assert!(index_exists(&conn, "idx_annotation_source_fk").unwrap());
        assert!(index_exists(&conn, "idx_annotation_project_fk").unwrap());
        let version_check_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='VERSION_CHECK'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version_check_tables, 1);
        for table in [
            "RSS_PAPER_ROOTS",
            "RSS_PAPER",
            "RSS_FILTER_RULE",
            "RSS_CACHE_ENTRY",
            "INTEGRITY_QUARANTINE",
            "PAPER_REPAIRS",
            "SCHEMA_MIGRATION_EVENTS",
        ] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{table} must exist after run_migrations");
        }
        assert!(index_exists(&conn, "IDX_RSS_PAPER_SOURCE_FK").unwrap());
        for idx in [
            "idx_paper_to_author_paper_id",
            "idx_paper_to_author_author_fk",
            "idx_paper_to_tag_paper_id",
            "idx_paper_to_tag_tag_fk",
            "idx_project_to_paper_source_fk",
            "idx_project_to_tag_tag_fk",
            "idx_note_source_fk",
            "idx_note_project_fk",
            "idx_note_paper_id_fk",
        ] {
            assert!(index_exists(&conn, idx).unwrap(), "{idx} must exist");
        }
        assert!(index_exists(&conn, "idx_paper_source_fk_version").unwrap());
        // The composite replaced 18's single-column index; it must be gone.
        assert!(!index_exists(&conn, "idx_paper_source_fk").unwrap());
        schema::apply_views(&conn).unwrap();
    }

    /// Existence isn't use: pin that the hottest link-table lookup (a paper's
    /// author list) goes through the new index rather than scanning PAPER_TO_AUTHOR.
    #[test]
    fn paper_author_lookup_uses_link_table_index() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&conn).unwrap();
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT a.AUTHOR_FK FROM AUTHOR a \
                 JOIN PAPER_TO_AUTHOR pta ON pta.AUTHOR_FK = a.AUTHOR_FK \
                 WHERE pta.PAPER_ID = 1 ORDER BY pta.AUTHOR_INDEX",
            )
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|d| d.contains("idx_paper_to_author_paper_id")),
            "plan must use idx_paper_to_author_paper_id, got: {plan:?}"
        );
    }

    /// Same existence-vs-use pin for migration 20: deleted_papers' correlated
    /// MAX(VERSION) subquery must resolve via the composite index, not a full scan.
    #[test]
    fn deleted_papers_version_subquery_uses_paper_source_fk_index() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&conn).unwrap();
        let plan: Vec<String> = conn
            .prepare("EXPLAIN QUERY PLAN SELECT source_fk, title FROM deleted_papers")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|d| d.contains("idx_paper_source_fk_version")),
            "plan must use idx_paper_source_fk_version, got: {plan:?}"
        );
    }

    /// `PRAGMA table_info(table)` rows as (name, type, notnull, dflt_value, pk),
    /// sorted so two schemas built via different paths can be diffed directly.
    fn table_info(
        conn: &Connection,
        table: &str,
    ) -> Vec<(String, String, i64, Option<String>, i64)> {
        let mut rows: Vec<_> = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        rows.sort();
        rows
    }

    /// `PRAGMA foreign_key_list(table)` rows as (referenced table, from-col,
    /// to-col, on_delete), sorted.
    fn foreign_key_list(conn: &Connection, table: &str) -> Vec<(String, String, String, String)> {
        let mut rows: Vec<_> = conn
            .prepare(&format!("PRAGMA foreign_key_list({table})"))
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(6)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        rows.sort();
        rows
    }

    /// A fresh install must end up column-for-column and FK-for-FK identical to a
    /// DB that gained IS_READING_LIST + the cascade FK only via the two migrations.
    #[test]
    fn fresh_install_matches_upgraded_via_migration() {
        let fresh = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&fresh).unwrap();

        // Pre-fix DB: PROJECT without IS_READING_LIST, PAPER_TO_READING with the
        // old single-column (non-cascading-to-membership) FKs. Everything else is
        // created fresh by apply_tables below, same as any real upgrade.
        let legacy = crate::storage::db::open_in_memory().unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE PROJECT(
                     PROJECT_FK   INTEGER NOT NULL,
                     NAME         TEXT    NOT NULL,
                     DESCRIPTION  TEXT    DEFAULT '',
                     COLOR        INTEGER,
                     STATUS       TEXT    NOT NULL DEFAULT 'active',
                     CREATED_AT   TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                     UPDATED_AT   TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                     ARCHIVED_AT  TIMESTAMP,
                     PRIMARY KEY (PROJECT_FK)
                 );
                 CREATE TABLE PAPER_TO_READING(
                     PROJECT_FK  INTEGER NOT NULL,
                     SOURCE_FK   INTEGER NOT NULL,
                     STATUS      TEXT    NOT NULL CHECK (STATUS IN ('reading', 'read')),
                     UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                     PRIMARY KEY (PROJECT_FK, SOURCE_FK),
                     FOREIGN KEY (PROJECT_FK) REFERENCES PROJECT(PROJECT_FK) ON DELETE CASCADE,
                     FOREIGN KEY (SOURCE_FK)  REFERENCES PAPER_ROOTS(SOURCE_FK) ON DELETE CASCADE
                 );
                 CREATE TABLE NOTE(
                     NOTE_SK     INTEGER NOT NULL,
                     SOURCE_FK   INTEGER NOT NULL,
                     PAPER_ID_FK INTEGER,
                     PROJECT_FK  INTEGER,
                     TITLE       TEXT,
                     NOTE        BLOB,
                     CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                     UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                     PRIMARY KEY (NOTE_SK),
                     FOREIGN KEY (SOURCE_FK)   REFERENCES PAPER_ROOTS(SOURCE_FK) ON DELETE CASCADE,
                     FOREIGN KEY (PAPER_ID_FK) REFERENCES PAPER(PAPER_ID)        ON DELETE SET NULL,
                     FOREIGN KEY (PROJECT_FK)  REFERENCES PROJECT(PROJECT_FK)
                 );",
            )
            .unwrap();
        crate::storage::init_db(&legacy).unwrap();

        assert!(has_column(&legacy, "PROJECT", "IS_READING_LIST").unwrap());
        assert!(paper_to_reading_has_cascade_fk(&legacy).unwrap());
        assert_eq!(
            table_info(&fresh, "PROJECT"),
            table_info(&legacy, "PROJECT"),
            "fresh vs. migrated PROJECT schema must match column-for-column"
        );
        assert_eq!(
            table_info(&fresh, "PAPER_TO_READING"),
            table_info(&legacy, "PAPER_TO_READING"),
            "fresh vs. migrated PAPER_TO_READING schema must match column-for-column"
        );
        assert_eq!(
            foreign_key_list(&fresh, "PAPER_TO_READING"),
            foreign_key_list(&legacy, "PAPER_TO_READING"),
            "fresh vs. migrated PAPER_TO_READING must have the same FKs"
        );
        // Pre-uuid, pre-composite-FK NOTE: the uuid migration ALTERs the column
        // on last, the lineage rebuild recreates in canonical order — both ends
        // must land on the fresh shape.
        assert_eq!(
            table_info(&fresh, "NOTE"),
            table_info(&legacy, "NOTE"),
            "fresh vs. migrated NOTE schema must match column-for-column"
        );
        assert_eq!(
            foreign_key_list(&fresh, "NOTE"),
            foreign_key_list(&legacy, "NOTE"),
            "fresh vs. migrated NOTE must have the same FKs"
        );
    }

    /// A DB predating SHARE_ID / NOTE_UUID / ANNOTATION_UUID gains the columns
    /// and unique indexes on startup; every pre-existing row gets a distinct uuid.
    #[test]
    fn legacy_db_without_share_and_uuid_columns_upgrades() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        // Legacy shapes without the three columns (FK clauses omitted — their
        // referents don't exist yet, as in the dedup test above). PAPER_ROOTS
        // carries the SOURCE_FK parents: the NOTE lineage-FK rebuild copies
        // rows into a table whose root FK is enforced immediately.
        conn.execute_batch(
            "CREATE TABLE PAPER_ROOTS(
                 SOURCE_FK  INTEGER PRIMARY KEY AUTOINCREMENT,
                 SOURCE_ID  TEXT    NOT NULL UNIQUE,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1');
             CREATE TABLE PROJECT(
                 PROJECT_FK      INTEGER NOT NULL,
                 NAME            TEXT    NOT NULL,
                 DESCRIPTION     TEXT    DEFAULT '',
                 COLOR           INTEGER,
                 STATUS          TEXT    NOT NULL DEFAULT 'active',
                 IS_READING_LIST INTEGER NOT NULL DEFAULT 0,
                 CREATED_AT      TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT      TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 ARCHIVED_AT     TIMESTAMP,
                 PRIMARY KEY (PROJECT_FK)
             );
             CREATE TABLE NOTE(
                 NOTE_SK     INTEGER NOT NULL,
                 SOURCE_FK   INTEGER NOT NULL,
                 PAPER_ID_FK INTEGER,
                 PROJECT_FK  INTEGER,
                 TITLE       TEXT,
                 NOTE        BLOB,
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (NOTE_SK)
             );
             CREATE TABLE ANNOTATION(
                 ANNOTATION_SK INTEGER NOT NULL,
                 SOURCE_FK     INTEGER NOT NULL,
                 PROJECT_FK    INTEGER,
                 ANCHOR        TEXT NOT NULL,
                 COMMENT       TEXT NOT NULL DEFAULT '',
                 CREATED_AT    TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT    TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (ANNOTATION_SK)
             );
             INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (1, 'p');
             INSERT INTO NOTE (NOTE_SK, SOURCE_FK, TITLE, NOTE)
                 VALUES (1, 1, 't1', 'c1'), (2, 1, 't2', 'c2');
             INSERT INTO ANNOTATION (ANNOTATION_SK, SOURCE_FK, ANCHOR)
                 VALUES (1, 1, '{}'), (2, 1, '{}');",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(has_column(&conn, "PROJECT", "SHARE_ID").unwrap());
        assert!(has_column(&conn, "NOTE", "NOTE_UUID").unwrap());
        assert!(has_column(&conn, "ANNOTATION", "ANNOTATION_UUID").unwrap());
        assert!(index_exists(&conn, "idx_project_share_id_unique").unwrap());
        assert!(index_exists(&conn, "idx_note_uuid_unique").unwrap());
        assert!(index_exists(&conn, "idx_annotation_uuid_unique").unwrap());

        for (table, col) in [("NOTE", "NOTE_UUID"), ("ANNOTATION", "ANNOTATION_UUID")] {
            let uuids: Vec<Option<String>> = conn
                .prepare(&format!("SELECT {col} FROM {table}"))
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let uuids: Vec<String> = uuids
                .into_iter()
                .map(|u| u.unwrap_or_else(|| panic!("{table}.{col} left NULL")))
                .collect();
            assert_eq!(uuids.len(), 2);
            assert_ne!(
                uuids[0], uuids[1],
                "{table}.{col} backfill must be distinct"
            );
        }
    }

    /// A pre-migration-6 DB can hold duplicate (PROJECT_FK, SOURCE_FK) rows.
    /// init_db must dedup then create the unique index — never brick the app
    /// with `UNIQUE constraint failed`.
    #[test]
    fn legacy_db_with_duplicate_memberships_boots_and_dedups() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        // Legacy PROJECT_TO_PAPER shape (no unique index yet; FK clauses omitted —
        // irrelevant to the dedup under test, and their referents don't exist yet).
        conn.execute_batch(
            "CREATE TABLE PROJECT_TO_PAPER(
                 PROJECT_TO_PAPER_FK INTEGER NOT NULL,
                 PROJECT_FK  INTEGER NOT NULL,
                 SOURCE_FK   INTEGER NOT NULL,
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (PROJECT_TO_PAPER_FK)
             );
             INSERT INTO PROJECT_TO_PAPER (PROJECT_TO_PAPER_FK, PROJECT_FK, SOURCE_FK)
                 VALUES (1, 7, 42), (2, 7, 42), (3, 7, 43);",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(index_exists(&conn, "idx_project_to_paper_unique").unwrap());
        // The duplicate collapsed onto the lowest FK; the distinct row survived.
        let rows: Vec<i64> = conn
            .prepare("SELECT PROJECT_TO_PAPER_FK FROM PROJECT_TO_PAPER ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows, vec![1, 3]);
    }

    #[test]
    fn uuid_backfill_fills_pre_existing_rows() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        schema::apply_tables(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1');
             INSERT INTO NOTE (NOTE_SK, SOURCE_FK, TITLE, NOTE) VALUES (1, 1, 't', 'c');",
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        let u: Option<String> = conn
            .query_row("SELECT NOTE_UUID FROM NOTE WHERE NOTE_SK = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        let u = u.expect("backfilled");
        assert_eq!(u.len(), 36, "uuid v4 string form");
        run_migrations(&conn).unwrap();
        let again: Option<String> = conn
            .query_row("SELECT NOTE_UUID FROM NOTE WHERE NOTE_SK = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(again.as_deref(), Some(u.as_str()));
    }

    /// The NOTE rebuild keeps every row: a valid pin survives, a cross-lineage
    /// pin is nulled (not dropped), the composite FK then refuses new ones, and
    /// the notes_fts triggers dropped with the old table come back immediately.
    #[test]
    fn note_lineage_fk_rebuild_nulls_cross_lineage_pins_and_keeps_rows() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:a'), (2, 'arxiv:b');
             INSERT INTO PAPER (PAPER_ID, SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES
                 (10, 'arxiv:a', 1, 't', 1), (20, 'arxiv:b', 1, 't', 2);
             -- Regress NOTE to the pre-composite-FK shape and seed it with a
             -- valid pin and a cross-lineage one the old DDL accepted.
             DROP TABLE NOTE;
             CREATE TABLE NOTE(
                 NOTE_SK     INTEGER NOT NULL,
                 SOURCE_FK   INTEGER NOT NULL,
                 PAPER_ID_FK INTEGER,
                 PROJECT_FK  INTEGER,
                 TITLE       TEXT,
                 NOTE        BLOB,
                 NOTE_UUID   TEXT,
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (NOTE_SK),
                 FOREIGN KEY (SOURCE_FK)   REFERENCES PAPER_ROOTS(SOURCE_FK) ON DELETE CASCADE,
                 FOREIGN KEY (PAPER_ID_FK) REFERENCES PAPER(PAPER_ID)        ON DELETE SET NULL,
                 FOREIGN KEY (PROJECT_FK)  REFERENCES PROJECT(PROJECT_FK)
             );
             INSERT INTO NOTE (NOTE_SK, SOURCE_FK, PAPER_ID_FK, TITLE, NOTE, NOTE_UUID) VALUES
                 (1, 1, 10, 'same lineage', 'kept pin', 'u-1'),
                 (2, 1, 20, 'cross lineage', 'nulled pin', 'u-2');",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        let pins: Vec<(i64, Option<i64>)> = conn
            .prepare("SELECT NOTE_SK, PAPER_ID_FK FROM NOTE ORDER BY NOTE_SK")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            pins,
            [(1, Some(10)), (2, None)],
            "valid pin kept, cross-lineage pin nulled, no row dropped"
        );
        // Future cross-lineage writers are refused at commit.
        let err = conn
            .execute(
                "INSERT INTO NOTE (SOURCE_FK, PAPER_ID_FK, TITLE, NOTE, NOTE_UUID) \
                 VALUES (1, 20, 'bad', 'pin', 'u-3')",
                [],
            )
            .expect_err("a cross-lineage pin must be DDL-refused");
        assert!(err.to_string().contains("FOREIGN KEY"), "got: {err}");
        // The rebuild dropped the notes_fts triggers; the migration restores
        // them in the same run — a note written NOW must reach the index.
        conn.execute(
            "INSERT INTO NOTE (NOTE_SK, SOURCE_FK, TITLE, NOTE, NOTE_UUID) \
             VALUES (5, 1, 'fresh trigger', 'searchable body', 'u-5')",
            [],
        )
        .unwrap();
        let hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM notes_fts WHERE notes_fts MATCH 'searchable' AND rowid = 5",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1);
    }

    /// Both legacy papers_fts shapes — v0.2.0's (indexed paper_id) and the
    /// dev-only one-row-per-lineage rekey (rowid == SOURCE_FK) — are rebuilt to
    /// one row per version keyed by rowid == PAPER_ID, DDL-identical to a
    /// fresh install.
    #[test]
    fn papers_fts_legacy_shapes_rebuild_to_per_version() {
        let shape = |c: &Connection| -> String {
            c.query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'papers_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let fresh = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&fresh).unwrap();

        let seed = "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:a'), (2, 'arxiv:gone');
             UPDATE PAPER_ROOTS SET STATUS = 'deleted' WHERE SOURCE_FK = 2;
             INSERT INTO PAPER (PAPER_ID, SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES
                 (10, 'arxiv:a', 1, 't', 1), (11, 'arxiv:a', 2, 't', 1), (20, 'arxiv:gone', 1, 't', 2);
             INSERT INTO PAPER_META (PAPER_ID, FULL_TEXT) VALUES
                 (10, 'old body'), (11, 'new body'), (20, 'ghost body');
             DROP TABLE papers_fts;";
        // v0.2.0: indexed paper_id, rowid == PAPER_ID. Dev-only rekey:
        // paper_id UNINDEXED, rowid == SOURCE_FK, newest body only.
        let legacies = [
            "CREATE VIRTUAL TABLE papers_fts USING fts5(paper_id, full_text);
             INSERT INTO papers_fts (rowid, paper_id, full_text)
             SELECT m.PAPER_ID, p.SOURCE_ID, m.FULL_TEXT
             FROM PAPER_META m JOIN PAPER p USING (PAPER_ID)
             WHERE COALESCE(m.FULL_TEXT, '') != '';",
            "CREATE VIRTUAL TABLE papers_fts USING fts5(paper_id UNINDEXED, full_text);
             INSERT INTO papers_fts (rowid, paper_id, full_text)
             VALUES (1, 'arxiv:a', 'new body');",
        ];
        for legacy in legacies {
            let conn = crate::storage::db::open_in_memory().unwrap();
            crate::storage::init_db(&conn).unwrap();
            conn.execute_batch(&format!("{seed}{legacy}")).unwrap();

            crate::storage::init_db(&conn).unwrap();

            assert_eq!(
                shape(&conn),
                shape(&fresh),
                "fresh vs migrated papers_fts DDL"
            );
            let rows: Vec<(i64, String, i64, String)> = conn
                .prepare(
                    "SELECT rowid, source_id, version, full_text FROM papers_fts ORDER BY rowid",
                )
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(
                rows,
                [
                    (10, "arxiv:a".into(), 1, "old body".into()),
                    (11, "arxiv:a".into(), 2, "new body".into()),
                ],
                "one row per version with text, rowid == PAPER_ID, deleted root dropped"
            );
            // The rowid-keyed triggers keep working against the rebuilt table.
            conn.execute(
                "UPDATE PAPER_META SET FULL_TEXT = 'rederived body' WHERE PAPER_ID = 11",
                [],
            )
            .unwrap();
            let hits: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM papers_fts WHERE papers_fts MATCH 'rederived' AND rowid = 11",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(hits, 1);
        }
    }

    #[test]
    fn notes_fts_backfill_indexes_pre_existing_notes() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        schema::apply_tables(&conn).unwrap();
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO NOTE (NOTE_SK, SOURCE_FK, TITLE, NOTE) VALUES (1, 1, 'Backfill Me', 'quantum entanglement')",
            [],
        )
        .unwrap();
        // Simulate a note that predates notes_fts: drop its row before backfill runs.
        conn.execute("DELETE FROM notes_fts WHERE rowid = 1", [])
            .unwrap();

        UnindexedNotes.execute(&conn).unwrap();

        let hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM notes_fts WHERE notes_fts MATCH 'entanglement'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1);
    }

    // These close the gap left by `migrations_are_idempotent`, which builds its
    // DB via `schema::apply_tables`: for the column/FK guards TABLE_DDL already
    // has the column (deliberately, for fresh installs), so only the no-op
    // branch runs; the tag/project_to_tag/author indexes do get created there,
    // but against an empty table, so the remap/dedup DML never fires. Each test
    // below hand-crafts the real pre-migration shape, seeded where it matters.

    #[test]
    fn paper_roots_soft_delete_backfills_legacy_rows() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        // Legacy PAPER_ROOTS shape predating STATUS/DELETED_AT.
        conn.execute_batch(
            "CREATE TABLE PAPER_ROOTS(
                 SOURCE_FK  INTEGER PRIMARY KEY AUTOINCREMENT,
                 SOURCE_ID  TEXT    NOT NULL UNIQUE,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:1');",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(has_column(&conn, "PAPER_ROOTS", "STATUS").unwrap());
        assert!(has_column(&conn, "PAPER_ROOTS", "DELETED_AT").unwrap());
        let (status, deleted_at): (String, Option<String>) = conn
            .query_row(
                "SELECT STATUS, DELETED_AT FROM PAPER_ROOTS WHERE SOURCE_ID = 'arxiv:1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            status, "active",
            "ADD COLUMN...DEFAULT must backfill the pre-existing row"
        );
        assert_eq!(deleted_at, None);
    }

    #[test]
    fn paper_meta_provider_backfills_legacy_rows() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        // FK to PAPER omitted -- its referent doesn't exist until init_db runs below.
        conn.execute_batch(
            "CREATE TABLE PAPER_META(
                 PAPER_ID   INTEGER NOT NULL PRIMARY KEY,
                 URL        TEXT,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO PAPER_META (PAPER_ID, URL) VALUES (1, 'http://example.com');",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(has_column(&conn, "PAPER_META", "PROVIDER").unwrap());
        let provider: String = conn
            .query_row(
                "SELECT PROVIDER FROM PAPER_META WHERE PAPER_ID = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            provider, "arxiv",
            "ADD COLUMN...DEFAULT must backfill the pre-existing row"
        );
    }

    /// Checks the actual IS_READING_LIST backfill value on a pre-existing row
    /// (the schema shape alone is covered elsewhere).
    #[test]
    fn project_reading_list_flag_backfills_legacy_rows() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE PROJECT(
                 PROJECT_FK  INTEGER NOT NULL,
                 NAME        TEXT    NOT NULL,
                 DESCRIPTION TEXT    DEFAULT '',
                 COLOR       INTEGER,
                 STATUS      TEXT    NOT NULL DEFAULT 'active',
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 ARCHIVED_AT TIMESTAMP,
                 PRIMARY KEY (PROJECT_FK)
             );
             INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (1, 'p');",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(has_column(&conn, "PROJECT", "IS_READING_LIST").unwrap());
        let is_reading_list: i64 = conn
            .query_row(
                "SELECT IS_READING_LIST FROM PROJECT WHERE PROJECT_FK = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            is_reading_list, 0,
            "ADD COLUMN...DEFAULT 0 must backfill the pre-existing row"
        );
    }

    #[test]
    fn search_state_sort_json_preserves_legacy_row() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE SEARCH_STATE(
                 ID             INTEGER PRIMARY KEY CHECK (ID = 1),
                 CLAUSES_JSON   TEXT    NOT NULL,
                 SOURCE         TEXT    NOT NULL,
                 MAX_RESULTS    INTEGER NOT NULL DEFAULT 25,
                 RESULTS_JSON   TEXT    NOT NULL,
                 SAVED_IDS_JSON TEXT    NOT NULL,
                 UPDATED_AT     TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO SEARCH_STATE (ID, CLAUSES_JSON, SOURCE, RESULTS_JSON, SAVED_IDS_JSON)
                 VALUES (1, '[]', 'arxiv', '[]', '[]');",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(has_column(&conn, "SEARCH_STATE", "SORT_JSON").unwrap());
        let (source, sort_json): (String, Option<String>) = conn
            .query_row(
                "SELECT SOURCE, SORT_JSON FROM SEARCH_STATE WHERE ID = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            source, "arxiv",
            "pre-existing row must survive ADD COLUMN untouched"
        );
        assert_eq!(sort_json, None);
    }

    /// The remap-then-dedup DML only fires with real case-variant duplicates:
    /// TAG_FK 2 ('ml') collapses onto TAG_FK 1 ('ML'); bridge-table collisions
    /// are cleaned by the two dedup steps.
    #[test]
    fn tag_label_unique_index_merges_case_variant_duplicates() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        // FK clauses omitted -- PROJECT/PAPER don't exist yet at this point.
        conn.execute_batch(
            "CREATE TABLE TAG(
                 TAG_FK     INTEGER PRIMARY KEY AUTOINCREMENT,
                 TAG        TEXT,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE PROJECT_TO_TAG(
                 PROJECT_TO_TAG_FK INTEGER NOT NULL PRIMARY KEY,
                 PROJECT_FK INTEGER NOT NULL,
                 TAG_FK     INTEGER NOT NULL,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE PAPER_TO_TAG(
                 PTT_FK     INTEGER PRIMARY KEY AUTOINCREMENT,
                 PAPER_ID   INTEGER NOT NULL,
                 TAG_FK     INTEGER NOT NULL,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO TAG (TAG_FK, TAG) VALUES (1, 'ML'), (2, 'ml'), (3, 'NLP');
             INSERT INTO PROJECT_TO_TAG (PROJECT_TO_TAG_FK, PROJECT_FK, TAG_FK)
                 VALUES (1, 10, 1), (2, 10, 2), (3, 20, 3);
             INSERT INTO PAPER_TO_TAG (PTT_FK, PAPER_ID, TAG_FK)
                 VALUES (1, 100, 1), (2, 100, 2), (3, 200, 3);",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(index_exists(&conn, "idx_tag_label_unique").unwrap());

        let tags: Vec<(i64, String)> = conn
            .prepare("SELECT TAG_FK, TAG FROM TAG ORDER BY TAG_FK")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            tags,
            vec![(1, "ML".to_string()), (3, "NLP".to_string())],
            "the case-variant duplicate (TAG_FK 2) must be removed, canonical kept"
        );

        let ptt: Vec<(i64, i64)> = conn
            .prepare("SELECT PROJECT_FK, TAG_FK FROM PROJECT_TO_TAG ORDER BY PROJECT_FK")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            ptt,
            vec![(10, 1), (20, 3)],
            "both links must remap onto the canonical TAG_FK with no leftover duplicate"
        );

        let ptag: Vec<(i64, i64)> = conn
            .prepare("SELECT PAPER_ID, TAG_FK FROM PAPER_TO_TAG ORDER BY PAPER_ID")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(ptag, vec![(100, 1), (200, 3)]);

        // The deleted loser must land in quarantine, payload intact.
        let (n, src_table, src_key, reason, payload): (i64, String, String, String, String) = conn
            .query_row(
                "SELECT COUNT(*), SOURCE_TABLE, SOURCE_KEY, REASON, PAYLOAD_JSON \
                 FROM INTEGRITY_QUARANTINE",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(n, 1, "exactly the one case-fold loser is quarantined");
        assert_eq!(src_table, "TAG");
        assert_eq!(src_key, "2");
        assert!(reason.contains("TAG_FK 1"), "{reason}");
        assert!(payload.contains("\"TAG\":\"ml\""), "{payload}");
    }

    /// Duplicate (PROJECT_FK, TAG_FK) rows independent of any tag-label remap,
    /// mirroring the PROJECT_TO_PAPER dedup test but for PROJECT_TO_TAG.
    #[test]
    fn project_to_tag_unique_index_dedups_legacy_duplicates() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE PROJECT_TO_TAG(
                 PROJECT_TO_TAG_FK INTEGER NOT NULL PRIMARY KEY,
                 PROJECT_FK INTEGER NOT NULL,
                 TAG_FK     INTEGER NOT NULL,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO PROJECT_TO_TAG (PROJECT_TO_TAG_FK, PROJECT_FK, TAG_FK)
                 VALUES (1, 7, 42), (2, 7, 42), (3, 7, 43);",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(index_exists(&conn, "idx_project_to_tag_unique").unwrap());
        let rows: Vec<i64> = conn
            .prepare("SELECT PROJECT_TO_TAG_FK FROM PROJECT_TO_TAG ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows, vec![1, 3]);
    }

    /// `idx_author_full_name` is non-unique (two people can share a name); what
    /// matters is that it's usable for a case-insensitive lookup.
    #[test]
    fn author_full_name_index_is_case_insensitive() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        // Legacy AUTHOR table predating the index, already holding case-variant names.
        conn.execute_batch(
            "CREATE TABLE AUTHOR(
                 AUTHOR_FK        INTEGER PRIMARY KEY AUTOINCREMENT,
                 AUTHOR_FULL_NAME TEXT,
                 AUTHOR_FIRST     TEXT,
                 AUTHOR_LAST      TEXT,
                 AUTHOR_ORCID     TEXT,
                 CREATED_AT       TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT       TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO AUTHOR (AUTHOR_FULL_NAME) VALUES ('Ada Lovelace'), ('ADA LOVELACE');",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(index_exists(&conn, "idx_author_full_name").unwrap());
        // `COLLATE NOCASE` in the plan query below makes the comparison
        // case-insensitive regardless of the index's collation (or with no index
        // at all), so it proves nothing about this index. Assert the stored DDL
        // instead: a NOCASE index is what serves the app's case-insensitive
        // lookups without a query-side COLLATE override.
        let index_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_author_full_name'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            index_sql.to_uppercase().contains("COLLATE NOCASE"),
            "idx_author_full_name must be built COLLATE NOCASE, got: {index_sql}"
        );

        // Necessary but not sufficient -- a NOCASE index only makes the lookup
        // fast, it doesn't prove SQLite picks it (a mismatched collation falls
        // back to a full SCAN). The plan's "detail" names the index only when
        // it's genuinely used -- what earns the two seeded case-variant rows.
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT * FROM AUTHOR \
                 WHERE AUTHOR_FULL_NAME = 'ada lovelace' COLLATE NOCASE",
            )
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|step| step.contains("idx_author_full_name")),
            "the case-insensitive lookup must actually use idx_author_full_name, got plan: {plan:?}"
        );
    }

    /// The only migration that rebuilds a table via `INSERT ... SELECT ... JOIN`.
    /// Seeds one valid row and one orphan; checks the upgrade cleanup and the
    /// FK's ongoing runtime cascade.
    #[test]
    fn paper_to_reading_cascade_fk_preserves_valid_rows_and_drops_orphans() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        // FK clauses omitted on both -- PROJECT/PAPER_ROOTS don't exist yet at this
        // point. PROJECT_TO_PAPER itself is the current (unchanged) shape; it just
        // needs to exist with rows before init_db runs apply_tables (IF NOT EXISTS).
        conn.execute_batch(
            "CREATE TABLE PROJECT_TO_PAPER(
                 PROJECT_TO_PAPER_FK INTEGER NOT NULL PRIMARY KEY,
                 PROJECT_FK  INTEGER NOT NULL,
                 SOURCE_FK   INTEGER NOT NULL,
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE PAPER_TO_READING(
                 PROJECT_FK  INTEGER NOT NULL,
                 SOURCE_FK   INTEGER NOT NULL,
                 STATUS      TEXT    NOT NULL CHECK (STATUS IN ('reading', 'read')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (PROJECT_FK, SOURCE_FK)
             );
             -- Membership exists for (1,10) only; (2,20) has no PROJECT_TO_PAPER row.
             INSERT INTO PROJECT_TO_PAPER (PROJECT_TO_PAPER_FK, PROJECT_FK, SOURCE_FK)
                 VALUES (1, 1, 10);
             INSERT INTO PAPER_TO_READING (PROJECT_FK, SOURCE_FK, STATUS, UPDATED_AT)
                 VALUES (1, 10, 'reading', '2020-01-01 00:00:00'),
                        (2, 20, 'read',    '2020-01-01 00:00:00');",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        assert!(paper_to_reading_has_cascade_fk(&conn).unwrap());
        assert!(index_exists(&conn, "idx_paper_to_reading_source_fk").unwrap());

        let rows: Vec<(i64, i64, String, String)> = conn
            .prepare(
                "SELECT PROJECT_FK, SOURCE_FK, STATUS, UPDATED_AT \
                 FROM PAPER_TO_READING ORDER BY PROJECT_FK",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![(
                1,
                10,
                "reading".to_string(),
                "2020-01-01 00:00:00".to_string()
            )],
            "the orphaned (2,20) row must be dropped by the rebuild's JOIN, and the \
             valid row's STATUS/UPDATED_AT must survive the copy untouched"
        );

        // The dropped orphan must land in quarantine, payload intact.
        let (n, src_key, payload): (i64, String, String) = conn
            .query_row(
                "SELECT COUNT(*), SOURCE_KEY, PAYLOAD_JSON FROM INTEGRITY_QUARANTINE \
                 WHERE SOURCE_TABLE = 'PAPER_TO_READING'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(n, 1, "exactly the one orphan is quarantined");
        assert_eq!(src_key, "2:20");
        assert!(payload.contains("\"STATUS\":\"read\""), "{payload}");

        // The migration's actual point: going forward, removing a paper from a
        // project must cascade-drop its reading status, not just clean up
        // pre-existing orphans at upgrade time.
        conn.execute(
            "DELETE FROM PROJECT_TO_PAPER WHERE PROJECT_FK = 1 AND SOURCE_FK = 10",
            [],
        )
        .unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM PAPER_TO_READING", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            remaining, 0,
            "removing the PROJECT_TO_PAPER membership must cascade-delete PAPER_TO_READING"
        );
    }

    /// Checks ANNOTATION's FK to PAPER_ROOTS really cascades — it's never in
    /// fresh TABLE_DDL, so every install creates it via this guard for real.
    #[test]
    fn annotation_table_fk_cascade_works() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&conn).unwrap();

        conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:1')", [])
            .unwrap();
        let source_fk: i64 = conn
            .query_row(
                "SELECT SOURCE_FK FROM PAPER_ROOTS WHERE SOURCE_ID = 'arxiv:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO ANNOTATION (SOURCE_FK, ANCHOR) VALUES (?1, '{}')",
            [source_fk],
        )
        .unwrap();

        conn.execute("DELETE FROM PAPER_ROOTS WHERE SOURCE_FK = ?1", [source_fk])
            .unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM ANNOTATION", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            remaining, 0,
            "ANNOTATION must cascade-delete with its PAPER_ROOTS row"
        );
    }

    /// Checks VERSION_CHECK's actual shape (LAST_CHECKED_AT defaults) and that
    /// its FK to PAPER_ROOTS really cascades — it's never in fresh TABLE_DDL.
    #[test]
    fn version_check_table_shape_and_cascade() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&conn).unwrap();

        conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:1')", [])
            .unwrap();
        let source_fk: i64 = conn
            .query_row(
                "SELECT SOURCE_FK FROM PAPER_ROOTS WHERE SOURCE_ID = 'arxiv:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO VERSION_CHECK (SOURCE_FK) VALUES (?1)",
            [source_fk],
        )
        .unwrap();
        let last_checked: Option<String> = conn
            .query_row(
                "SELECT LAST_CHECKED_AT FROM VERSION_CHECK WHERE SOURCE_FK = ?1",
                [source_fk],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            last_checked.is_some(),
            "LAST_CHECKED_AT must default on insert"
        );

        conn.execute("DELETE FROM PAPER_ROOTS WHERE SOURCE_FK = ?1", [source_fk])
            .unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM VERSION_CHECK", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            remaining, 0,
            "VERSION_CHECK must cascade-delete with its PAPER_ROOTS row"
        );
    }

    /// RSS tables are never in fresh TABLE_DDL, and the FK creation-order
    /// dependency (RSS_PAPER needs RSS_PAPER_ROOTS) had no test inserting through it.
    #[test]
    fn rss_feed_tables_fk_cascade_works() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&conn).unwrap();

        conn.execute(
            "INSERT INTO RSS_PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:1')",
            [],
        )
        .unwrap();
        let source_fk: i64 = conn
            .query_row(
                "SELECT SOURCE_FK FROM RSS_PAPER_ROOTS WHERE SOURCE_ID = 'arxiv:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO RSS_PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK)
                 VALUES ('arxiv:1', 1, 't', ?1)",
            [source_fk],
        )
        .unwrap();

        conn.execute(
            "DELETE FROM RSS_PAPER_ROOTS WHERE SOURCE_FK = ?1",
            [source_fk],
        )
        .unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM RSS_PAPER", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            remaining, 0,
            "RSS_PAPER must cascade-delete with its RSS_PAPER_ROOTS row"
        );
    }

    /// Replays the REAL last pre-port schema: table DDL captured verbatim from
    /// the v0.2.0 tag (commit a9b66700313e8dea67cea16babd88e320083715d), plus
    /// the 4 index migrations every v0.2.0 startup already ran. Views aren't
    /// replayed — init_db DROP+CREATEs them unconditionally.
    ///
    /// Every DDL string below is FROZEN HISTORY — never "dedupe" it against the
    /// current `sql/` files or update it on schema change. v0.1.0's flat
    /// lowercase `papers` model is out of scope: only a manual one-off tool ever
    /// upgraded it, never an automatic startup migration.
    #[test]
    fn real_v0_2_0_database_upgrades_cleanly() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS AUTHOR(
                 AUTHOR_FK INTEGER PRIMARY KEY AUTOINCREMENT,
                 AUTHOR_FULL_NAME TEXT,
                 AUTHOR_FIRST TEXT,
                 AUTHOR_LAST TEXT,
                 AUTHOR_ORCID TEXT,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE IF NOT EXISTS TAG(
                 TAG_FK INTEGER PRIMARY KEY AUTOINCREMENT,
                 TAG TEXT,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE IF NOT EXISTS PROJECT(
                 PROJECT_FK   INTEGER NOT NULL,
                 NAME         TEXT    NOT NULL,
                 DESCRIPTION  TEXT    DEFAULT '',
                 COLOR        INTEGER,
                 STATUS       TEXT    NOT NULL DEFAULT 'active',
                 CREATED_AT   TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT   TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 ARCHIVED_AT  TIMESTAMP,
                 PRIMARY KEY (PROJECT_FK)
             );
             CREATE TABLE IF NOT EXISTS PAPER_ROOTS (
                 SOURCE_FK  INTEGER   PRIMARY KEY AUTOINCREMENT,
                 SOURCE_ID  TEXT      NOT NULL UNIQUE,
                 STATUS     TEXT      NOT NULL DEFAULT 'active',
                 DELETED_AT TIMESTAMP,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE IF NOT EXISTS PAPER(
                 PAPER_ID    INTEGER PRIMARY KEY AUTOINCREMENT,
                 SOURCE_ID   TEXT    NOT NULL,
                 VERSION     INTEGER NOT NULL,
                 TITLE       TEXT    NOT NULL,
                 CATEGORY    TEXT,
                 HAS_PDF     BOOL NOT NULL DEFAULT 0,
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 SOURCE_FK   INTEGER NOT NULL,
                 UNIQUE (SOURCE_ID, VERSION),
                 FOREIGN KEY (SOURCE_FK) REFERENCES PAPER_ROOTS(SOURCE_FK) ON DELETE CASCADE
             );
             CREATE TABLE IF NOT EXISTS PAPER_META(
                 PAPER_ID          INTEGER NOT NULL,
                 URL               TEXT,
                 PUBLISHED         DATE,
                 UPDATED           DATE,
                 CATEGORIES        LIST,
                 DOI               TEXT,
                 JOURNAL_REF       TEXT,
                 COMMENT           TEXT,
                 SUMMARY           TEXT,
                 PROVIDER          TEXT DEFAULT 'arxiv',
                 PDF_PATH          TEXT,
                 FULL_TEXT         TEXT,
                 DOWNLOADED_SOURCE BOOL DEFAULT 0,
                 AUTHORS           LIST,
                 TAGS              LIST,
                 CREATED_AT        TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT        TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (PAPER_ID),
                 FOREIGN KEY (PAPER_ID) REFERENCES PAPER(PAPER_ID) ON DELETE CASCADE
             );
             CREATE TABLE IF NOT EXISTS PAPER_TO_AUTHOR(
                 PTA_FK       INTEGER PRIMARY KEY AUTOINCREMENT,
                 PAPER_ID     INTEGER NOT NULL,
                 AUTHOR_FK    INTEGER NOT NULL,
                 AUTHOR_INDEX INTEGER,
                 CREATED_AT   TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT   TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 FOREIGN KEY (PAPER_ID)  REFERENCES PAPER(PAPER_ID)   ON DELETE CASCADE,
                 FOREIGN KEY (AUTHOR_FK) REFERENCES AUTHOR(AUTHOR_FK)
             );
             CREATE TABLE IF NOT EXISTS PAPER_TO_TAG(
                 PTT_FK     INTEGER PRIMARY KEY AUTOINCREMENT,
                 PAPER_ID   INTEGER NOT NULL,
                 SOURCE_ID  TEXT,
                 VERSION    INTEGER,
                 TAG_FK     INTEGER NOT NULL,
                 CREATED_AT DATETIME NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT DATETIME NOT NULL DEFAULT (datetime('now')),
                 FOREIGN KEY (PAPER_ID)           REFERENCES PAPER(PAPER_ID)           ON DELETE CASCADE,
                 FOREIGN KEY (SOURCE_ID, VERSION) REFERENCES PAPER(SOURCE_ID, VERSION),
                 FOREIGN KEY (TAG_FK)             REFERENCES TAG(TAG_FK)
             );
             CREATE TABLE IF NOT EXISTS PROJECT_TO_PAPER(
                 PROJECT_TO_PAPER_FK INTEGER NOT NULL,
                 PROJECT_FK  INTEGER NOT NULL,
                 SOURCE_FK   INTEGER NOT NULL,
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (PROJECT_TO_PAPER_FK),
                 FOREIGN KEY (PROJECT_FK) REFERENCES PROJECT(PROJECT_FK),
                 FOREIGN KEY (SOURCE_FK) REFERENCES paper_roots(SOURCE_FK) ON DELETE CASCADE
             );
             CREATE TABLE IF NOT EXISTS PROJECT_TO_TAG(
                 PROJECT_TO_TAG_FK INTEGER NOT NULL,
                 PROJECT_FK INTEGER NOT NULL,
                 TAG_FK INTEGER NOT NULL,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (PROJECT_TO_TAG_FK),
                 FOREIGN KEY (PROJECT_FK) REFERENCES PROJECT(PROJECT_FK),
                 FOREIGN KEY (TAG_FK) REFERENCES TAG(TAG_FK)
             );
             CREATE TABLE IF NOT EXISTS NOTE(
                 NOTE_SK     INTEGER NOT NULL,
                 SOURCE_FK   INTEGER NOT NULL,
                 PAPER_ID_FK INTEGER,
                 PROJECT_FK  INTEGER,
                 TITLE       TEXT,
                 NOTE        BLOB,
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 PRIMARY KEY (NOTE_SK),
                 FOREIGN KEY (SOURCE_FK)   REFERENCES PAPER_ROOTS(SOURCE_FK) ON DELETE CASCADE,
                 FOREIGN KEY (PAPER_ID_FK) REFERENCES PAPER(PAPER_ID)        ON DELETE SET NULL,
                 FOREIGN KEY (PROJECT_FK)  REFERENCES PROJECT(PROJECT_FK)
             );
             -- Byte-identical to today's schema/tables/papers_fts.sql only by
             -- coincidence of history: this is the v0.2.0 shape, frozen. Do not
             -- retarget it at the sql/ file (see the doc comment above).
             CREATE VIRTUAL TABLE IF NOT EXISTS papers_fts USING fts5(paper_id, full_text);
             CREATE TABLE IF NOT EXISTS DB_VERSION (
                 VERSION_FK  INTEGER   PRIMARY KEY AUTOINCREMENT,
                 VERSION     TEXT      NOT NULL UNIQUE,
                 APPLIED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT OR IGNORE INTO DB_VERSION (VERSION) VALUES ('0.1.2');
             CREATE TABLE IF NOT EXISTS SEARCH_HISTORY (
                 HISTORY_ID INTEGER PRIMARY KEY AUTOINCREMENT,
                 TERM       TEXT      NOT NULL UNIQUE,
                 USE_COUNT  INTEGER   NOT NULL DEFAULT 1,
                 LAST_USED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             CREATE INDEX IF NOT EXISTS idx_search_history_term ON SEARCH_HISTORY (TERM);
             CREATE TABLE IF NOT EXISTS SEARCH_STATE (
                 ID           INTEGER   PRIMARY KEY CHECK (ID = 1),
                 CLAUSES_JSON TEXT      NOT NULL,
                 SOURCE       TEXT      NOT NULL,
                 MAX_RESULTS  INTEGER   NOT NULL DEFAULT 25,
                 RESULTS_JSON TEXT      NOT NULL,
                 SAVED_IDS_JSON TEXT    NOT NULL,
                 SORT_JSON    TEXT,
                 UPDATED_AT   TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             -- The 4 index-creation migrations apply_sql_schema also ran on every
             -- startup at v0.2.0 -- a real v0.2.0 DB already has these.
             CREATE UNIQUE INDEX idx_tag_label_unique ON TAG (TAG COLLATE NOCASE);
             CREATE UNIQUE INDEX idx_project_to_tag_unique ON PROJECT_TO_TAG (PROJECT_FK, TAG_FK);
             CREATE UNIQUE INDEX idx_project_to_paper_unique ON PROJECT_TO_PAPER (PROJECT_FK, SOURCE_FK);
             CREATE INDEX IF NOT EXISTS idx_author_full_name ON AUTHOR (AUTHOR_FULL_NAME COLLATE NOCASE);
             -- Representative real-world data across every table.
             INSERT INTO AUTHOR (AUTHOR_FK, AUTHOR_FULL_NAME) VALUES (1, 'Ada Lovelace');
             INSERT INTO TAG (TAG_FK, TAG) VALUES (1, 'ml');
             INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (1, 'My Project');
             INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:2101.00001');
             INSERT INTO PAPER (PAPER_ID, SOURCE_ID, VERSION, TITLE, SOURCE_FK)
                 VALUES (1, 'arxiv:2101.00001', 1, 'A Paper', 1);
             INSERT INTO PAPER_META (PAPER_ID, URL) VALUES (1, 'https://arxiv.org/abs/2101.00001');
             INSERT INTO PAPER_TO_AUTHOR (PAPER_ID, AUTHOR_FK) VALUES (1, 1);
             INSERT INTO PAPER_TO_TAG (PAPER_ID, TAG_FK) VALUES (1, 1);
             INSERT INTO PROJECT_TO_PAPER (PROJECT_TO_PAPER_FK, PROJECT_FK, SOURCE_FK) VALUES (1, 1, 1);
             INSERT INTO PROJECT_TO_TAG (PROJECT_TO_TAG_FK, PROJECT_FK, TAG_FK) VALUES (1, 1, 1);
             INSERT INTO NOTE (NOTE_SK, SOURCE_FK, TITLE, NOTE) VALUES (1, 1, 'My Note', 'quantum entanglement');",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        // New tables the Rust port added, none of which existed at v0.2.0.
        for table in [
            "ANNOTATION",
            "VERSION_CHECK",
            "PAPER_TO_READING",
            "RSS_PAPER_ROOTS",
            "RSS_PAPER",
            "RSS_FILTER_RULE",
        ] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table','virtual table') AND name = ?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                n, 1,
                "{table} must exist after upgrading a real v0.2.0 database"
            );
        }

        // New columns the Rust port added via ALTER TABLE.
        assert!(has_column(&conn, "PROJECT", "IS_READING_LIST").unwrap());
        assert!(has_column(&conn, "PROJECT", "SHARE_ID").unwrap());
        assert!(has_column(&conn, "NOTE", "NOTE_UUID").unwrap());

        // Same invariant as `fresh_install_matches_upgraded_via_migration`, now
        // against the real historical shape instead of a hand-built one: PROJECT
        // must match a fresh install column-for-column.
        let fresh = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&fresh).unwrap();
        assert_eq!(
            table_info(&fresh, "PROJECT"),
            table_info(&conn, "PROJECT"),
            "PROJECT upgraded from a real v0.2.0 database must match a fresh install column-for-column"
        );

        // Every seeded row must survive untouched and the new columns be
        // backfilled -- an upgrade that silently dropped or corrupted real user
        // data fails here.
        let (name, is_reading_list, share_id): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT NAME, IS_READING_LIST, SHARE_ID FROM PROJECT WHERE PROJECT_FK = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(name, "My Project");
        assert_eq!(is_reading_list, 0);
        assert_eq!(share_id, None);

        let (title, note_uuid): (String, Option<String>) = conn
            .query_row(
                "SELECT TITLE, NOTE_UUID FROM NOTE WHERE NOTE_SK = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "My Note");
        assert_eq!(
            note_uuid.map(|u| u.len()),
            Some(36),
            "NOTE_UUID must be backfilled"
        );

        let paper_title: String = conn
            .query_row("SELECT TITLE FROM PAPER WHERE PAPER_ID = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(paper_title, "A Paper");

        let tag: String = conn
            .query_row("SELECT TAG FROM TAG WHERE TAG_FK = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            tag, "ml",
            "the single non-duplicate tag must survive untouched"
        );

        // UnindexedNotes must have indexed the pre-existing NOTE row (it
        // predates the notes_fts table, which didn't exist at v0.2.0 either).
        let fts_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM notes_fts WHERE notes_fts MATCH 'entanglement'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_hits, 1);
    }
}
