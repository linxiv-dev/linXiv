//! DB backup / restore. `backup` snapshots via SQLite `VACUUM INTO` (atomic,
//! consistent, no WAL leftovers); `restore` validates then replaces the file.

use std::path::{Path, PathBuf};

use chrono::{DateTime, SubsecRound, Utc};
use junc_opt::DbFile;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::Serialize;

use crate::error::{CoreError, Result};
use crate::models::Seconds;
use crate::storage::query::DbStatement;
use crate::storage::schema::Definition;

/// Result of a successful `backup`: where it landed and how big it is.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct BackupInfo {
    pub path: PathBuf,
    pub bytes: u64,
}

/// A compacted copy of the live DB.
#[derive(DbFile)]
#[vacuum_into("main")]
struct Snapshot<'a> {
    file: &'a str,
}

/// Snapshot the live DB to `dest` via `VACUUM INTO` (atomic + consistent).
/// `dest` must not already exist — SQLite refuses to overwrite.
pub fn backup(conn: &Connection, dest: &Path) -> Result<BackupInfo> {
    if dest.exists() {
        return Err(CoreError::BadRequest(format!(
            "destination already exists: {} — remove it or choose another path",
            dest.display()
        )));
    }
    let file = &dest.to_string_lossy();
    if let Err(e) = (Snapshot { file }).execute(conn) {
        let _ = std::fs::remove_file(dest);
        return Err(e);
    }
    let bytes = match std::fs::metadata(dest) {
        Ok(m) => m.len(),
        Err(e) => {
            let _ = std::fs::remove_file(dest);
            return Err(CoreError::Internal(format!(
                "backup written but unreadable: {e}"
            )));
        }
    };
    Ok(BackupInfo {
        path: dest.to_path_buf(),
        bytes,
    })
}

/// How many pre-migration copies to keep in `backups/`.
const PRE_MIGRATION_KEEP: usize = 5;

/// One pre-migration copy in `backups/`; `modified_at` is UTC, to the second.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct PreMigrationBackup {
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub modified_at: Seconds,
}

/// The `backups/` directory beside the DB file.
fn backups_dir(db_path: &Path) -> PathBuf {
    db_path.parent().unwrap_or(Path::new(".")).join("backups")
}

/// List the pre-migration copies beside `db_path`, newest first. Missing
/// `backups/` (no upgrade has run) is an empty list, not an error.
/// ponytail: list-only v1 — a restore flow should reuse `restore` plus a
/// picker UI over these paths once someone actually needs it.
pub fn list_pre_migration_backups(db_path: &Path) -> Result<Vec<PreMigrationBackup>> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(backups_dir(db_path)) else {
        return Ok(out);
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("papers-pre-") && name.ends_with(".db")) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        out.push(PreMigrationBackup {
            name,
            path: entry.path(),
            bytes: meta.len(),
            modified_at: Seconds(DateTime::<Utc>::from(modified).naive_utc().trunc_subsecs(0)),
        });
    }
    out.sort_by_key(|b| std::cmp::Reverse(b.modified_at));
    Ok(out)
}

/// Snapshot the DB into `backups/papers-pre-<from>-<stamp>.db` before a version
/// transition migrates it (`VACUUM INTO` via `backup`: atomic and WAL-safe,
/// unlike a raw copy of a live DB), then prune to `PRE_MIGRATION_KEEP` copies.
pub fn pre_migration_backup(
    conn: &Connection,
    db_path: &Path,
    from_version: &str,
) -> Result<BackupInfo> {
    let dir = backups_dir(db_path);
    std::fs::create_dir_all(&dir).map_err(|e| {
        CoreError::Internal(format!(
            "cannot create pre-migration backups dir {}: {e}",
            dir.display()
        ))
    })?;
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let info = backup(
        conn,
        &dir.join(format!("papers-pre-{from_version}-{stamp}.db")),
    )?;
    for old in list_pre_migration_backups(db_path)?
        .iter()
        .skip(PRE_MIGRATION_KEEP)
    {
        let _ = std::fs::remove_file(&old.path);
    }
    Ok(info)
}

const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

/// `p` with `suffix` appended to its file name (e.g. `db.sqlite` → `db.sqlite-wal`).
fn sidecar(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

/// Best-effort "who has it open", as `name (pid N)`, so a refused restore names
/// the culprit instead of listing every binary that could be it. Reads
/// `/proc/*/fd`; other platforms have no equally cheap answer, so they get the
/// generic message.
#[cfg(target_os = "linux")]
fn holders(db_path: &Path) -> Vec<String> {
    let Ok(target) = db_path.canonicalize() else {
        return Vec::new();
    };
    let me = std::process::id();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for proc in procs.flatten() {
        let Ok(pid) = proc.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        // Our own probe connection is holding it too; saying so would be noise.
        if pid == me {
            continue;
        }
        // Unreadable /proc/<pid>/fd is another user's process, not a hit.
        let Ok(fds) = std::fs::read_dir(proc.path().join("fd")) else {
            continue;
        };
        if !fds
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| t == target))
        {
            continue;
        }
        let name = std::fs::read_to_string(proc.path().join("comm"))
            .unwrap_or_else(|_| "?".to_string())
            .trim()
            .to_string();
        out.push(format!("{name} (pid {pid})"));
    }
    out
}

#[cfg(not(target_os = "linux"))]
fn holders(_db_path: &Path) -> Vec<String> {
    Vec::new()
}

/// Refuse to swap the DB file out from under a live SQLite handle: an open
/// handle keeps writing to the replaced inode on Unix, and fails the rename
/// on Windows. Leaving WAL mode requires zero other open handles (even idle
/// ones), and `BEGIN EXCLUSIVE` catches active rollback-mode transactions.
fn ensure_no_live_connections(db_path: &Path) -> Result<()> {
    if !db_path.exists() {
        return Ok(());
    }
    let Ok(conn) = crate::storage::db::open(db_path) else {
        // Unopenable file can't hold a SQLite connection — don't block the
        // restore-over-broken-DB use case; the pre-restore snapshot still guards data.
        return Ok(());
    };
    let _ = conn.busy_timeout(std::time::Duration::ZERO); // fail fast, never wait on the lock
    let probe = conn
        .pragma_update_and_check(None, "journal_mode", "DELETE", |_| Ok(()))
        .and_then(|()| Transaction::new_unchecked(&conn, TransactionBehavior::Exclusive)?.commit());
    match probe {
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ) =>
        {
            let held_by = match holders(db_path).join(", ") {
                s if s.is_empty() => "unknown process".to_string(),
                s => s,
            };
            Err(CoreError::Conflict(format!(
                "database is in use by another linXiv process (app, CLI, or MCP server) — \
                 close it and retry; {} holds {} open",
                held_by,
                db_path.display()
            )))
        }
        // Non-busy errors allowed: a broken/corrupted DB is what restore fixes.
        _ => Ok(()),
    }
}

/// Validate that `src` is a readable, non-empty SQLite DB with a PAPER table.
pub fn validate_backup_source(src: &Path) -> Result<()> {
    let src_len = std::fs::metadata(src)
        .map_err(|e| CoreError::BadRequest(format!("cannot read backup file: {e}")))?
        .len();
    if src_len == 0 {
        return Err(CoreError::BadRequest(format!(
            "backup file is empty: {}",
            src.display()
        )));
    }

    // Open + query PAPER: forces the header read, confirms a linXiv DB.
    let check = Connection::open_with_flags(src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| CoreError::BadRequest(format!("cannot read backup file: {e}")))?;
    let paper = Definition {
        kind: "table",
        name: "PAPER",
    }
    .try_row(&check)
    .map_err(|e| CoreError::BadRequest(format!("not a valid SQLite database: {e}")))?;
    if paper.is_none() {
        return Err(CoreError::BadRequest(
            "not a valid linXiv database: no PAPER table".to_string(),
        ));
    }
    Ok(())
}

/// First unused `<db>.pre-restore`, then `.pre-restore.1`, … — clobbering the
/// snapshot would let a second restore erase the only copy the first replaced.
fn free_pre_restore_path(db_path: &Path) -> PathBuf {
    let base = db_path.with_extension("pre-restore");
    if !base.exists() {
        return base;
    }
    for n in 1u32.. {
        let candidate = db_path.with_extension(format!("pre-restore.{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("u32 range is exhausted only if every snapshot slot is taken")
}

/// Replace the DB at `db_path` with the snapshot at `src` after validating it.
/// Refuses (`Conflict`) while another SQLite handle holds the DB; the probe also
/// checkpoints a WAL `db_path`, so the pre-restore snapshot is complete on its
/// own (plain byte copy when the file is unopenable).
pub fn restore(src: &Path, db_path: &Path) -> Result<()> {
    validate_backup_source(src)?;

    ensure_no_live_connections(db_path)?;

    // Snapshot the DB about to be overwritten, sidecars included so a
    // rollback-journal-mode DB stays crash-consistent even if the later rename
    // fails. Snapshot failure aborts the restore — the user keeps a fallback.
    if db_path.exists() {
        let pre_restore = free_pre_restore_path(db_path);
        std::fs::copy(db_path, &pre_restore).map_err(|e| {
            CoreError::Internal(format!(
                "could not snapshot the existing database before restore \
                 (nothing was changed): {e}"
            ))
        })?;
        for suffix in SIDECARS {
            let src_sc = sidecar(db_path, suffix);
            if src_sc.exists() {
                std::fs::copy(&src_sc, sidecar(&pre_restore, suffix)).map_err(|e| {
                    CoreError::Internal(format!(
                        "could not snapshot sidecar {suffix} before restore \
                         (nothing was changed): {e}"
                    ))
                })?;
            }
        }
    }

    // Copy to a temp file in the same dir, then rename over db_path.
    let tmp = db_path.with_extension("restore.tmp");
    if let Err(e) = std::fs::copy(src, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(CoreError::Internal(format!("restore copy failed: {e}")));
    }

    // Drop the outgoing DB's stale sidecars before the fresh file lands.
    for suffix in SIDECARS {
        let _ = std::fs::remove_file(sidecar(db_path, suffix));
    }

    if let Err(e) = std::fs::rename(&tmp, db_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(CoreError::Internal(format!("restore rename failed: {e}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_second_times_are_plain_strings_in_the_schema() {
        use crate::service::editor_project::EditorProjectSummary;
        let prop = |s: schemars::Schema, key: &str| s.as_value()["properties"][key].to_string();
        let backup = prop(schemars::schema_for!(PreMigrationBackup), "modified_at");
        let editor = prop(schemars::schema_for!(EditorProjectSummary), "updatedAt");
        assert_eq!(backup, r#"{"type":"string"}"#);
        assert_eq!(editor, r#"{"type":["string","null"]}"#);
    }

    #[test]
    fn backup_snapshots_a_valid_db_with_the_row() {
        let conn = crate::storage::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (v TEXT); INSERT INTO t (v) VALUES ('hi');")
            .unwrap();

        let dir = std::env::temp_dir().join(format!("linxiv-backup-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("snapshot.db");
        let _ = std::fs::remove_file(&dest); // VACUUM INTO refuses an existing file

        let info = backup(&conn, &dest).unwrap();
        assert_eq!(info.path, dest);
        assert!(info.bytes > 0);
        assert!(dest.exists());

        // Reopen the snapshot as its own DB and confirm the row survived.
        let restored = Connection::open(&dest).unwrap();
        let v: String = restored
            .query_row("SELECT v FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, "hi");

        // restore rejects a non-DB file.
        let junk = dir.join("junk.db");
        std::fs::write(&junk, b"not a database").unwrap();
        assert!(restore(&junk, &dest).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    // Two restores in a row must not destroy the library the first one replaced:
    // the second snapshot goes to a fresh slot rather than over the first.
    #[test]
    fn repeated_restore_keeps_every_pre_restore_snapshot() {
        let dir = std::env::temp_dir().join(format!("linxiv-prerestore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let live = dir.join("papers.db");
        let donor = dir.join("donor.db");
        make_linxiv_like_db(&live);
        make_linxiv_like_db(&donor);
        // Mark the original so we can prove it survives both restores.
        Connection::open(&live)
            .unwrap()
            .execute("INSERT INTO PAPER (id) VALUES (4242)", [])
            .unwrap();

        restore(&donor, &live).unwrap();
        restore(&donor, &live).unwrap();

        let first = dir.join("papers.pre-restore");
        let second = dir.join("papers.pre-restore.1");
        assert!(first.exists() && second.exists(), "both snapshots kept");
        let n: i64 = Connection::open(&first)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM PAPER WHERE id = 4242", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(n, 1, "the original library is still recoverable");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A file-based SQLite DB with a `PAPER` table, the minimal shape `restore`
    /// accepts as "a real linXiv DB".
    fn make_linxiv_like_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE PAPER (id INTEGER PRIMARY KEY); INSERT INTO PAPER (id) VALUES (1);",
        )
        .unwrap();
    }

    /// The retention cap: seed `backups/` past the cap with older files, take a
    /// fresh copy, and only the newest `PRE_MIGRATION_KEEP` survive.
    #[test]
    fn pre_migration_backup_prunes_to_the_cap_keeping_newest() {
        let dir = std::env::temp_dir().join(format!("linxiv-premig-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("papers.db");
        make_linxiv_like_db(&db_path);
        let conn = crate::storage::db::open(&db_path).unwrap();

        let backups = dir.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        for i in 0..PRE_MIGRATION_KEEP {
            let p = backups.join(format!("papers-pre-0.0.{i}-20200101-00000{i}.db"));
            std::fs::write(&p, b"old copy").unwrap();
            // Backdate so the fresh copy below is unambiguously newest.
            std::fs::File::open(&p)
                .unwrap()
                .set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(3600 - i as u64),
                )
                .unwrap();
        }
        std::fs::write(backups.join("unrelated.txt"), b"keep me").unwrap();

        let info = pre_migration_backup(&conn, &db_path, "0.1.2").unwrap();
        assert!(info.path.exists());

        let listed = list_pre_migration_backups(&db_path).unwrap();
        assert_eq!(listed.len(), PRE_MIGRATION_KEEP, "pruned to the cap");
        assert_eq!(listed[0].path, info.path, "newest-first, fresh copy on top");
        assert!(listed.iter().all(|b| b.bytes > 0));
        assert!(
            !backups.join("papers-pre-0.0.0-20200101-000000.db").exists(),
            "the oldest copy is the one pruned"
        );
        assert!(
            backups.join("unrelated.txt").exists(),
            "prune only touches papers-pre-*.db"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_rejects_empty_file() {
        let dir =
            std::env::temp_dir().join(format!("linxiv-backup-test-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("dest.db");
        std::fs::write(&dest, b"original contents").unwrap();

        let empty = dir.join("empty.db");
        std::fs::write(&empty, b"").unwrap();

        assert!(restore(&empty, &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"original contents");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_writes_pre_restore_snapshot_of_prior_db() {
        let dir = std::env::temp_dir().join(format!(
            "linxiv-backup-test-prerestore-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("dest.db");
        std::fs::write(&dest, b"prior contents").unwrap();

        let src = dir.join("src.db");
        make_linxiv_like_db(&src);

        restore(&src, &dest).unwrap();

        let pre_restore = dest.with_extension("pre-restore");
        assert_eq!(std::fs::read(&pre_restore).unwrap(), b"prior contents");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_removes_stale_sidecar_files() {
        let dir = std::env::temp_dir().join(format!(
            "linxiv-backup-test-sidecars-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("dest.db");
        std::fs::write(&dest, b"prior contents").unwrap();
        for suffix in SIDECARS {
            std::fs::write(sidecar(&dest, suffix), b"stale").unwrap();
        }

        let src = dir.join("src.db");
        make_linxiv_like_db(&src);

        restore(&src, &dest).unwrap();

        for suffix in SIDECARS {
            assert!(!sidecar(&dest, suffix).exists());
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backup_refuses_to_overwrite_existing_dest_with_clear_error() {
        let conn = crate::storage::open_in_memory().unwrap();
        let dir =
            std::env::temp_dir().join(format!("linxiv-backup-test-exists-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("snapshot.db");
        std::fs::write(&dest, b"already here").unwrap();

        let err = backup(&conn, &dest).unwrap_err();
        assert!(matches!(err, CoreError::BadRequest(_)));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_refuses_while_wal_handle_open_then_succeeds_after_close() {
        let dir = std::env::temp_dir().join(format!(
            "linxiv-backup-test-wal-guard-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("dest.db");
        // A WAL-mode DB: any open handle (even idle) blocks leaving WAL mode.
        let live = Connection::open(&dest).unwrap();
        live.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
            .unwrap();
        live.execute_batch("CREATE TABLE t (v TEXT); INSERT INTO t (v) VALUES ('old');")
            .unwrap();

        let src = dir.join("src.db");
        make_linxiv_like_db(&src);

        let err = restore(&src, &dest).unwrap_err();
        assert!(matches!(err, CoreError::Conflict(_)), "got: {err:?}");
        // Live handle still works
        let v: String = live.query_row("SELECT v FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(v, "old");

        drop(live);
        restore(&src, &dest).unwrap();
        let restored = Connection::open(&dest).unwrap();
        let n: i64 = restored
            .query_row("SELECT count(*) FROM PAPER", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_refuses_during_active_rollback_transaction() {
        let dir = std::env::temp_dir().join(format!(
            "linxiv-backup-test-txn-guard-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("dest.db");
        make_linxiv_like_db(&dest);
        let live = Connection::open(&dest).unwrap();
        live.execute_batch("BEGIN IMMEDIATE;").unwrap(); // holds RESERVED

        let src = dir.join("src.db");
        make_linxiv_like_db(&src);

        let err = restore(&src, &dest).unwrap_err();
        assert!(matches!(err, CoreError::Conflict(_)), "got: {err:?}");

        live.execute_batch("COMMIT;").unwrap();
        drop(live);
        restore(&src, &dest).unwrap();

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_over_corrupted_existing_db_succeeds() {
        let dir =
            std::env::temp_dir().join(format!("linxiv-backup-test-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Corrupted "DB": valid-looking size, garbage bytes — the live-connection
        // probe errors non-busy on it and must not block the restore.
        let dest = dir.join("dest.db");
        std::fs::write(&dest, vec![0xAB; 4096]).unwrap();

        let src = dir.join("src.db");
        make_linxiv_like_db(&src);

        restore(&src, &dest).unwrap();
        let restored = Connection::open(&dest).unwrap();
        let n: i64 = restored
            .query_row("SELECT count(*) FROM PAPER", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        // The corrupted original is preserved as the fallback snapshot.
        assert_eq!(
            std::fs::read(dest.with_extension("pre-restore")).unwrap(),
            vec![0xAB; 4096]
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_rejects_missing_src_and_leaves_dest_untouched() {
        let dir =
            std::env::temp_dir().join(format!("linxiv-backup-test-missing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("dest.db");
        std::fs::write(&dest, b"original contents").unwrap();

        let missing = dir.join("does-not-exist.db");
        assert!(restore(&missing, &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"original contents");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The whole point of `holders` is naming a process that is not us, so the
    /// check needs a real second process with the file open.
    #[cfg(target_os = "linux")]
    #[test]
    fn holders_names_another_process_with_the_db_open() {
        let dir = std::env::temp_dir().join(format!("linxiv-holders-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("papers.db");
        std::fs::write(&db, b"not really a db, /proc does not care").unwrap();

        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("exec 9< '{}'; exec sleep 30", db.display()))
            .spawn()
            .unwrap();
        // Both `exec`s matter: the first opens the fd, the second replaces the
        // shell so the pid we hold is the one holding it. Takes a moment.
        let found = (0..100)
            .find_map(|_| {
                let h = holders(&db);
                if h.is_empty() {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    None
                } else {
                    Some(h)
                }
            })
            .unwrap_or_default();
        child.kill().ok();
        child.wait().ok();
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(found.len(), 1, "expected exactly the child: {found:?}");
        assert!(
            found[0].contains(&format!("pid {}", child.id())),
            "{found:?}"
        );
    }
}
