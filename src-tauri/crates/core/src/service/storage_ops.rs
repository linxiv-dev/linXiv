//! Storage ops: back up, restore and merge the library database.

use std::path::PathBuf;

use clap::Args;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::op::{register_op, Host, Op};
use crate::service::db_admin;

/// [`StorageRestore`] reply: the database file that was replaced.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct Restored {
    pub ok: bool,
    pub restored: PathBuf,
}

/// Snapshot the database to a backup file, replacing any file at that path.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/storage/backup", verb = backup, run = {
         db_admin::reject_live_db(&p.dest_path, "dest_path", "destination")?;
         host.blocking(move |c| db_admin::backup_replacing(c, &p.dest_path)).await
     }, alias(backup))]
pub struct StorageBackup {
    /// Absolute destination path.
    pub dest_path: PathBuf,
}

/// Restore the database from a backup snapshot, replacing the current library.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/storage/restore", verb = restore, run = restore, alias(restore))]
pub struct StorageRestore {
    /// Absolute path of the snapshot.
    pub src_path: PathBuf,
}

pub async fn restore(host: Host, p: StorageRestore) -> Result<Restored> {
    db_admin::reject_live_db(&p.src_path, "src_path", "source")?;
    let db = host.db.clone();
    tokio::task::spawn_blocking(move || db.restore(&p.src_path))
        .await
        .map_err(|e| CoreError::Internal(e.to_string()))??;
    Ok(Restored {
        ok: true,
        restored: config::db_path(),
    })
}

/// Merge a backup into the database (insert-only, nothing replaced).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/storage/import", verb = import, run = {
         db_admin::reject_live_db(&p.src_path, "src_path", "source")?;
         host.blocking(move |c| db_admin::import_merge(c, &p.src_path)).await
     }, alias(import))]
pub struct StorageImport {
    /// Absolute path of the snapshot.
    pub src_path: PathBuf,
}

/// The copies taken before a schema upgrade, newest first.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/storage/pre-migration-backups", verb = pre_migration_backups,
     run = db_admin::list_pre_migration_backups())]
pub struct StoragePreMigrationBackups {}
