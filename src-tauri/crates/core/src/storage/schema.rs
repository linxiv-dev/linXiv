//! Schema DDL. Plan §5.3 + D6. The `.sql` files live in `crates/core/schema/` and
//! are embedded with include_str!, keeping the crate self-contained.

use junc_opt::Select;
use rusqlite::Connection;

use crate::error::Result;
use crate::storage::query::DbStatement;

/// The DDL of one table or index.
#[derive(Select)]
#[table("sqlite_master")]
#[columns("sql")]
#[row((Option<String>,))]
pub(super) struct Definition<'a> {
    #[column("type")]
    pub kind: &'a str,
    pub name: &'a str,
}

// Table DDL in FK-dependency order.
const TABLE_DDL: &[&str] = &[
    include_str!("../../schema/tables/AUTHOR.sql"),
    include_str!("../../schema/tables/TAG.sql"),
    include_str!("../../schema/tables/PROJECT.sql"),
    include_str!("../../schema/tables/PAPER_ROOTS.sql"),
    include_str!("../../schema/tables/PAPER.sql"),
    include_str!("../../schema/tables/PAPER_META.sql"),
    include_str!("../../schema/tables/PAPER_TO_AUTHOR.sql"),
    include_str!("../../schema/tables/PAPER_TO_TAG.sql"),
    include_str!("../../schema/tables/PROJECT_TO_PAPER.sql"),
    include_str!("../../schema/tables/PAPER_TO_READING.sql"),
    include_str!("../../schema/tables/PROJECT_TO_TAG.sql"),
    include_str!("../../schema/tables/NOTE.sql"),
    include_str!("../../schema/tables/papers_fts.sql"),
    // After NOTE: its sync triggers reference the NOTE table.
    include_str!("../../schema/tables/notes_fts.sql"),
    include_str!("../../schema/tables/DB_VERSION.sql"),
    include_str!("../../schema/tables/SEARCH_HISTORY.sql"),
    include_str!("../../schema/tables/SEARCH_STATE.sql"),
];

// Views are DROP-then-CREATE (idempotent); each references columns added by the
// migrations, so on a legacy DB run_migrations MUST precede this — see init_db.
const VIEW_DDL: &[&str] = &[
    include_str!("../../schema/views/author_paper_counts.sql"),
    include_str!("../../schema/views/visible_tags.sql"),
    include_str!("../../schema/views/papers.sql"),
    // After papers.sql: paper_index_text selects from `papers`. Carries the
    // papers_fts sync triggers, which read it — see the file header for why
    // they cannot ride along with the table in TABLE_DDL.
    include_str!("../../schema/views/paper_index_text.sql"),
];

/// Create the base tables (FK-safe order). FTS5 + JSON1 are compiled in via
/// rusqlite's `bundled` feature, so `papers_fts` and `json_each` are available.
pub fn apply_tables(conn: &Connection) -> Result<()> {
    Ok(TABLE_DDL
        .iter()
        .try_for_each(|ddl| conn.execute_batch(ddl))?)
}

/// (Re)create the five views and the papers_fts sync triggers.
pub fn apply_views(conn: &Connection) -> Result<()> {
    Ok(VIEW_DDL
        .iter()
        .try_for_each(|ddl| conn.execute_batch(ddl))?)
}

// No tables+views shortcut: the sole init path is `super::init_db`, which runs
// run_migrations *between* tables and views. A tables-then-views shortcut would
// skip the unique indexes the migrations create — never reintroduce one.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{db, migrations};

    /// A DB predating migrations 01/02, whose columns the views select.
    /// `apply_tables` cannot repair these: `CREATE TABLE IF NOT EXISTS` no-ops.
    fn legacy_conn() -> rusqlite::Connection {
        let conn = db::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE PAPER_ROOTS(
                 SOURCE_FK  INTEGER PRIMARY KEY AUTOINCREMENT,
                 SOURCE_ID  TEXT    NOT NULL UNIQUE,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE PAPER_META(
                 PAPER_ID   INTEGER NOT NULL PRIMARY KEY,
                 URL        TEXT,
                 PUBLISHED  DATE,
                 UPDATED    DATE,
                 CATEGORIES LIST,
                 DOI        TEXT,
                 JOURNAL_REF TEXT,
                 COMMENT    TEXT,
                 SUMMARY    TEXT,
                 PDF_PATH   TEXT,
                 FULL_TEXT  TEXT,
                 DOWNLOADED_SOURCE BOOL DEFAULT 0,
                 AUTHORS    LIST,
                 TAGS       LIST,
                 CREATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );",
        )
        .unwrap();
        conn
    }

    fn has_column(conn: &rusqlite::Connection, table: &str, col: &str) -> bool {
        conn.prepare(&format!("PRAGMA table_info({table})"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap()
            .iter()
            .any(|n| n.eq_ignore_ascii_case(col))
    }

    /// `CREATE TABLE IF NOT EXISTS` never reconciles new columns onto an existing
    /// table — the contract behind "a new column needs a guarded migration".
    #[test]
    fn apply_tables_does_not_reconcile_columns_onto_existing_tables() {
        let conn = legacy_conn();
        assert!(!has_column(&conn, "PAPER_META", "PROVIDER"));

        apply_tables(&conn).unwrap();

        assert!(
            !has_column(&conn, "PAPER_META", "PROVIDER"),
            "apply_tables must not be mistaken for a column reconciler"
        );
        assert!(!has_column(&conn, "PAPER_ROOTS", "STATUS"));
        // It did still create the tables that were genuinely missing.
        assert!(has_column(&conn, "PAPER", "SOURCE_FK"));
    }

    /// The papers_fts sync triggers need no migration of their own: each is its
    /// own statement in paper_index_text.sql and apply_views runs on EVERY open,
    /// so a DB predating them has them after one init_db.
    #[test]
    fn existing_db_gains_the_papers_fts_sync_triggers() {
        let legacy = legacy_conn();
        crate::storage::init_db(&legacy).unwrap();

        let triggers: Vec<String> = legacy
            .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'papers_fts%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            triggers,
            [
                "papers_fts_meta_ad",
                "papers_fts_meta_ai",
                "papers_fts_meta_au"
            ]
        );
    }

    /// Existing installs must get an *edited* trigger body: `CREATE TRIGGER IF
    /// NOT EXISTS` would pin every shipped DB to the first body it saw.
    /// paper_index_text.sql drops before creating; swap that back and this goes red.
    #[test]
    fn an_edited_trigger_body_reaches_an_already_initialised_db() {
        let conn = crate::storage::db::open_in_memory().unwrap();
        crate::storage::init_db(&conn).unwrap();

        // Stand in for "the shipped body changed": replace it with a decoy.
        conn.execute_batch(
            "DROP TRIGGER papers_fts_meta_ai;
             CREATE TRIGGER papers_fts_meta_ai AFTER INSERT ON PAPER_META
             BEGIN SELECT 'stale body'; END;",
        )
        .unwrap();

        crate::storage::init_db(&conn).unwrap();

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'papers_fts_meta_ai'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !sql.contains("stale body"),
            "re-init left the decoy body in place: {sql}"
        );
        assert!(
            sql.contains("paper_index_text"),
            "re-init did not restore the shipped body: {sql}"
        );
    }

    /// THE ORDERING INVARIANT: tables → migrations → views. Views select columns
    /// (PROVIDER, STATUS) only the migrations put on a legacy table, so
    /// tables → views must fail and inserting run_migrations must fix it. A
    /// reordered `init_db` itself still boots (lazy view resolution) —
    /// `init_db_source_applies_phases_in_pinned_order` pins that.
    #[test]
    fn views_require_migrations_to_have_run_first() {
        let conn = legacy_conn();
        apply_tables(&conn).unwrap();

        // View and trigger bodies resolve lazily, so apply_views itself succeeds;
        // the missing column surfaces at the first SELECT.
        let skipped_migrations = apply_views(&conn).and_then(|()| {
            Ok(conn.query_row("SELECT COUNT(*) FROM papers", [], |r| r.get::<_, i64>(0))?)
        });
        let err = skipped_migrations
            .expect_err("views must not build against a DB the migrations haven't touched")
            .to_string();
        assert!(
            err.contains("PROVIDER") || err.contains("STATUS"),
            "expected a missing-migration-column error, got: {err}"
        );

        // Same DB, correct order: migrations first, then the views build and run.
        migrations::run_migrations(&conn).unwrap();
        apply_views(&conn).unwrap();
        conn.query_row("SELECT COUNT(*) FROM papers", [], |r| r.get::<_, i64>(0))
            .unwrap();
        conn.query_row("SELECT COUNT(*) FROM deleted_papers", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    }

    /// Pins the phase order in `init_db` ITSELF: dedup → tables → migrations →
    /// views. SQLite resolves view/trigger bodies lazily, so a reordered init_db
    /// boots cleanly with latent damage — assert the source directly.
    #[test]
    fn init_db_source_applies_phases_in_pinned_order() {
        let src = include_str!("mod.rs");
        let pos = |call: &str| {
            src.find(call)
                .unwrap_or_else(|| panic!("init_db no longer calls {call}"))
        };
        let order = [
            pos("dedup_project_to_paper(conn)"),
            pos("apply_tables(conn)"),
            pos("run_migrations(conn)"),
            pos("apply_views(conn)"),
        ];
        assert!(
            order.iter().is_sorted(),
            "init_db phases out of order (byte offsets): {order:?}"
        );
    }

    /// `dedup_project_to_paper` is `pub` so `init_db` calls it BEFORE
    /// `apply_tables` — once PAPER_TO_READING's composite FK exists, the dedup
    /// DELETE itself is a hard "foreign key mismatch".
    #[test]
    fn dedup_project_to_paper_must_run_before_apply_tables() {
        let conn = db::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE PROJECT_TO_PAPER(
                 PROJECT_TO_PAPER_FK INTEGER NOT NULL PRIMARY KEY,
                 PROJECT_FK  INTEGER NOT NULL,
                 SOURCE_FK   INTEGER NOT NULL,
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO PROJECT_TO_PAPER (PROJECT_TO_PAPER_FK, PROJECT_FK, SOURCE_FK)
                 VALUES (1, 7, 42), (2, 7, 42);",
        )
        .unwrap();

        // Wrong order: tables first.
        apply_tables(&conn).unwrap();
        let err = migrations::dedup_project_to_paper(&conn)
            .expect_err("dedup DML after apply_tables must not silently work")
            .to_string();
        assert!(
            err.contains("foreign key mismatch"),
            "expected the composite-FK mismatch that forces the pre-schema call, got: {err}"
        );

        // Right order (what init_db does) on the same legacy shape: boots clean.
        let conn = db::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE PROJECT_TO_PAPER(
                 PROJECT_TO_PAPER_FK INTEGER NOT NULL PRIMARY KEY,
                 PROJECT_FK  INTEGER NOT NULL,
                 SOURCE_FK   INTEGER NOT NULL,
                 CREATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now')),
                 UPDATED_AT  TIMESTAMP NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO PROJECT_TO_PAPER (PROJECT_TO_PAPER_FK, PROJECT_FK, SOURCE_FK)
                 VALUES (1, 7, 42), (2, 7, 42);",
        )
        .unwrap();
        crate::storage::init_db(&conn).unwrap();
    }

    /// Views are DROP-then-CREATE, so `apply_views` is safe to re-run on every
    /// startup; a plain CREATE VIEW would fail the second call.
    #[test]
    fn apply_views_is_idempotent_and_creates_every_view() {
        let conn = db::open_in_memory().unwrap();
        crate::storage::init_db(&conn).unwrap();
        apply_views(&conn).unwrap();

        let mut views: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'view'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        views.sort();
        assert_eq!(
            views,
            vec![
                "author_paper_counts",
                "deleted_papers",
                "latest_papers",
                "paper_index_text",
                "papers",
                "visible_tags"
            ]
        );
    }
}
