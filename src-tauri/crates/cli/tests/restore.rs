//! `restore` through the real CLI.

use std::process::Command;

/// The DB isn't opened before `restore`, so a corrupted library restores.
#[test]
fn restore_replaces_a_library_too_broken_to_open() {
    let dir = std::env::temp_dir().join(format!("linxiv-cli-restore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dest = dir.join("snapshot.db");
    let run = |leaf: &str| -> serde_json::Value {
        let out = Command::new(env!("CARGO_BIN_EXE_linxiv-cli"))
            .env("LINXIV_DATA_DIR", &dir)
            .arg(leaf)
            .arg(&dest)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "`{leaf}`: {err}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    run("backup");
    let db = dir.join("papers.db");
    std::fs::write(&db, b"not a database").unwrap();
    assert_eq!(run("restore")["ok"], true);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let n: i64 = conn
        .query_row("SELECT count(*) FROM PAPER", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
    let _ = std::fs::remove_dir_all(&dir);
}
