//! `linxiv-migrate` — forward-only schema migrator for the managed `papers.db`.
//! App/CLI/MCP already run `init_db` on open; this is the explicit scriptable step.

use linxiv_core::service::db_admin;
use linxiv_core::{config, storage};

fn main() -> anyhow::Result<()> {
    config::init_data_dir()?;
    let conn = db_admin::open_app_db()?;
    let version = storage::last_db_version(&conn).unwrap_or_else(|| "unknown".to_string());
    println!(
        "linxiv-migrate: schema up to date at {} (version {version})",
        config::db_path().display()
    );
    Ok(())
}
