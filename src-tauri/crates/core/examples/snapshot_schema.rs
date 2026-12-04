//! Dumps the fresh-install schema from `sqlite_master`, sorted for deterministic
//! diffs; scripts/snapshot_schema.sh archives it per release into the private docs repo.

use junc_opt::Select;
use linxiv_core::storage::query::DbStatement;

// FTS5 shadow tables (papers_fts_data/_idx/_docsize/_config, etc.) are
// auto-generated storage internals whose exact DDL can drift with the
// bundled SQLite/FTS5 version -- excluding them keeps release-to-release
// diffs meaningful (real schema changes only), rather than noisy with
// version-driven shadow-table churn. `pragma_table_list` (SQLite 3.37+)
// tags them `type = 'shadow'`, so this excludes by that property rather
// than guessing at name suffixes.
#[derive(Select)]
#[table("sqlite_master")]
#[columns("sql")]
#[filter("sql IS NOT NULL AND name NOT LIKE 'sqlite_%'")]
#[filter("name NOT IN (SELECT name FROM pragma_table_list() WHERE type = 'shadow')")]
#[order_by("type", "name")]
struct Definitions;

fn main() {
    let conn = linxiv_core::storage::open_in_memory().expect("open in-memory db");
    linxiv_core::storage::init_db(&conn).expect("init_db");
    for sql in Definitions.scalars::<String>(&conn).expect("query") {
        println!("{};\n", sql.trim_end());
    }
}
