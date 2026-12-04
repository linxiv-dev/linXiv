//! `linxiv-migrate` — forward-only schema migrator for the managed `papers.db`.
//! App/CLI/MCP already run `init_db` on open; this is the explicit scriptable step.

use linxiv_core::storage::{query::DbStatement, Versions};
use linxiv_core::{config, service::db_admin};

fn main() -> anyhow::Result<()> {
    config::init_data_dir()?;
    let conn = db_admin::open_app_db()?;
    let version = Versions
        .scalar(&conn)
        .ok()
        .flatten()
        .unwrap_or_else(|| "unknown".to_string());
    println!(
        "linxiv-migrate: schema up to date at {} (version {version})",
        config::db_path().display()
    );
    Ok(())
}
