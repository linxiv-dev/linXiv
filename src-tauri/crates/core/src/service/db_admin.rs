//! db-admin service — connection bootstrap, the backup/restore front door, and the storage ops
//! (back up, restore and merge the library database).
//!
//! ADR 0010: consumers must not open connections or call `storage::` themselves.
//!
//! * `open_app_db` — open `config::db_path()` and bring the schema forward.
//! * `reject_live_db` — path guard shared by the route and MCP surfaces.
//! * `restore_in_place` — park the caller's live handle, swap the file, reopen.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::op::{register_op, Host, Op};
use crate::storage;
pub use crate::storage::backup::{backup, restore, validate_backup_source};
use crate::storage::backup::{list_pre_migration_backups, BackupInfo};
pub use crate::storage::import_merge::import_merge;

/// [`StorageRestore`] reply: the database file that was replaced.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct Restored {
    pub ok: bool,
    pub restored: PathBuf,
}

/// Snapshot the database to a backup file, replacing any file at that path.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/storage/backup", verb = backup, run = {
         reject_live_db(&p.dest_path, "dest_path", "destination")?;
         host.blocking(move |c| backup_replacing(c, &p.dest_path)).await
     }, alias(backup))]
pub struct StorageBackup {
    /// Absolute destination path.
    pub dest_path: PathBuf,
}

/// Restore the database from a backup snapshot, replacing the current library.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/storage/restore", verb = restore, run = restore_library, alias(restore))]
pub struct StorageRestore {
    /// Absolute path of the snapshot.
    pub src_path: PathBuf,
}

async fn restore_library(host: Host, p: StorageRestore) -> Result<Restored> {
    reject_live_db(&p.src_path, "src_path", "source")?;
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
         reject_live_db(&p.src_path, "src_path", "source")?;
         host.blocking(move |c| import_merge(c, &p.src_path)).await
     }, alias(import))]
pub struct StorageImport {
    /// Absolute path of the snapshot.
    pub src_path: PathBuf,
}

/// The copies taken before a schema upgrade, newest first.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/storage/pre-migration-backups", verb = pre_migration_backups,
     run = list_pre_migration_backups(&config::db_path()))]
pub struct StoragePreMigrationBackups {}

/// Open the app database at its configured path with the schema applied.
pub fn open_app_db() -> Result<Connection> {
    let conn = storage::open(&config::db_path())?;
    storage::init_db(&conn)?;
    Ok(conn)
}

/// How a long-lived process reaches the database.
///
/// `Lazy` opens a connection per operation and drops it again, so an idle
/// process holds no handle and `restore` — which needs the file exclusively to
/// leave WAL mode — is not blocked by a running app, node, or MCP server.
/// `Held` keeps one connection because an in-memory test DB cannot be reopened:
/// every `open` of `:memory:` is a fresh empty database.
///
/// The mutex is the same process-local serialization the old `Mutex<Connection>`
/// gave: without it a `restore` could run beside a sibling operation's handle in
/// this very process and refuse itself.
pub enum Db {
    /// `true` once schema init has run in this process.
    Lazy(Mutex<bool>),
    Held(Mutex<Connection>),
}

impl Db {
    /// Run `init_db` once (migrations, under the cross-process `.init.lock`),
    /// then release the connection. Later operations reopen without re-running
    /// init.
    pub fn lazy() -> Result<Self> {
        open_app_db()?;
        Ok(Db::Lazy(Mutex::new(true)))
    }

    /// Like [`Db::lazy`], but init runs on first use, so a `restore` never opens the file.
    pub fn deferred() -> Self {
        Db::Lazy(Mutex::new(false))
    }

    /// Hold `conn` for the process lifetime — the test/DI shape.
    pub fn held(conn: Connection) -> Self {
        Db::Held(Mutex::new(conn))
    }

    /// Lock, get a connection, run `f`, release. `f` is sync, so the lock can never
    /// span an `.await`. A poisoned mutex is recovered,
    /// not propagated: a `Connection` has no broken invariant to protect, and
    /// refusing the lock forever would take every DB path down for the process.
    ///
    /// ponytail: a failed reopen panics rather than threading a `Result` through
    /// ~100 call sites. It is close to unreachable — `restore` renames into
    /// place, so the file never vanishes mid-run, and `open` carries CREATE, so
    /// even an external `rm` yields an empty DB (loud "no such table: PAPER")
    /// rather than this. Open READ_WRITE without CREATE if that guess should
    /// become a hard failure instead.
    ///
    /// TODO: maybe parallel reads, serial writes if peers contend.
    pub fn with<T>(&self, f: impl FnOnce(&mut Connection) -> T) -> T {
        self.try_with(f)
            .expect("reopen the app database (it was openable at startup)")
    }

    /// [`Db::with`], returning a failed open (or deferred init) as an error.
    pub fn try_with<T>(&self, f: impl FnOnce(&mut Connection) -> T) -> Result<T> {
        match self {
            Db::Held(m) => Ok(f(&mut m.lock().unwrap_or_else(|e| e.into_inner()))),
            Db::Lazy(m) => {
                let mut inited = m.lock().unwrap_or_else(|e| e.into_inner());
                let mut conn = if *inited {
                    storage::open(&config::db_path())?
                } else {
                    open_app_db()?
                };
                *inited = true;
                Ok(f(&mut conn))
            }
        }
    }

    /// Replace the live database with the `src` snapshot. A `Lazy` handle swaps
    /// the file without opening the old one, so a corrupted library restores too.
    pub fn restore(&self, src: &Path) -> Result<()> {
        validate_backup_source(src)?;
        match self {
            Db::Held(m) => restore_in_place(&mut m.lock().unwrap_or_else(|e| e.into_inner()), src),
            Db::Lazy(m) => {
                let mut inited = m.lock().unwrap_or_else(|e| e.into_inner());
                storage::restore(src, &config::db_path())?;
                open_app_db()?;
                *inited = true;
                Ok(())
            }
        }
    }
}

/// `path` with its parent canonicalized, filename kept — so a destination that does
/// not exist yet still compares against the live DB.
fn canon_or_raw(path: &Path) -> PathBuf {
    path.parent()
        .and_then(|p| p.canonicalize().ok())
        .zip(path.file_name())
        .map(|(canon_parent, fname)| canon_parent.join(fname))
        .unwrap_or_else(|| path.to_path_buf())
}

/// Refuse a backup/restore path that is relative, non-UTF-8, or resolves to the live
/// database file itself. `field`/`role` name the offending input in the message.
/// `Validation` → 422, `BadRequest` → 400 (`CoreError::http_status`).
pub fn reject_live_db(path: &Path, field: &str, role: &str) -> Result<()> {
    if !path.is_absolute() {
        return Err(CoreError::Validation(format!("{field} must be absolute")));
    }
    if path.to_str().is_none() {
        return Err(CoreError::Validation(format!("{field} is not valid UTF-8")));
    }
    let (a, b) = (canon_or_raw(path), canon_or_raw(&config::db_path()));
    // Case-insensitive on Windows/macOS builds — the fs is not probed.
    let same = if cfg!(windows) || cfg!(target_os = "macos") {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    };
    if same {
        return Err(CoreError::BadRequest(format!(
            "{role} is the live database itself — choose another file"
        )));
    }
    Ok(())
}

/// Snapshot the live DB to `dest`, replacing any file there: written to a temp
/// sibling first, then renamed over `dest`.
pub fn backup_replacing(conn: &Connection, dest: &Path) -> Result<BackupInfo> {
    let mut temp = dest.to_path_buf();
    temp.set_extension(format!("tmp-backup-{}", std::process::id()));
    if temp.exists() {
        std::fs::remove_file(&temp)
            .map_err(|e| CoreError::BadRequest(format!("cannot remove stale temp file: {e}")))?;
    }
    let mut info = backup(conn, &temp)?;
    std::fs::rename(&temp, dest).map_err(|e| {
        CoreError::BadRequest(format!(
            "cannot finalize backup: {e} (backup file is at: {})",
            temp.display()
        ))
    })?;
    info.path = dest.to_path_buf();
    Ok(info)
}

/// Replace the live database with the `src` snapshot, leaving `conn` open either
/// way — on the empty parked DB if even the reopen fails.
///
/// `conn` is parked on an in-memory DB and closed first, so core's
/// `ensure_no_live_connections` only has to refuse *other* processes. The reopen
/// runs whether or not the swap succeeded — a dead handle is worse than a refused
/// restore — and re-runs `init_db`, migrating an older snapshot forward. The
/// restore's own error is returned after the reopen.
///
/// Blocking: two full-file copies plus a rename. Async callers should use a
/// blocking thread.
pub fn restore_in_place(conn: &mut Connection, src: &Path) -> Result<()> {
    let db_path = config::db_path();
    let parked = storage::open_in_memory()
        .map_err(|e| CoreError::Internal(format!("could not park live connection: {e}")))?;
    let live = std::mem::replace(conn, parked);
    if let Err((returned, e)) = live.close() {
        *conn = returned;
        return Err(CoreError::Internal(format!(
            "could not close the live database: {e}"
        )));
    }
    let result = storage::restore(src, &db_path);
    *conn = storage::open(&db_path)
        .and_then(|fresh| storage::init_db(&fresh).map(|()| fresh))
        .map_err(|e| {
            CoreError::Internal(format!(
                "could not reopen the database — restart linXiv: {e}"
            ))
        })?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// LINXIV_DATA_DIR is process-global, so the whole round trip is one test.
    #[test]
    fn restore_in_place_swaps_the_file_and_always_leaves_a_live_handle() {
        let dir = std::env::temp_dir().join(format!("linxiv-db-admin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("LINXIV_DATA_DIR", &dir);

        let mut conn = open_app_db().unwrap();
        conn.execute_batch("CREATE TABLE t (v TEXT); INSERT INTO t (v) VALUES ('before');")
            .unwrap();
        let snapshot = dir.join("snap.db");
        backup(&conn, &snapshot).unwrap();

        conn.execute("UPDATE t SET v = 'after'", []).unwrap();
        restore_in_place(&mut conn, &snapshot).unwrap();
        let v: String = conn.query_row("SELECT v FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(v, "before");

        // A refused restore still hands back a usable connection.
        let missing = dir.join("nope.db");
        assert!(restore_in_place(&mut conn, &missing).is_err());
        assert!(conn
            .query_row("SELECT v FROM t", [], |r| r.get::<_, String>(0))
            .is_ok());

        std::env::remove_var("LINXIV_DATA_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
