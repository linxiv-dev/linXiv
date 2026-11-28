//! The storage ops (`linxiv_core::service::db_admin`) through `route()`.

use linxiv_core::service::db_admin;
use linxiv_core::service::db_admin::Db;

use crate::route::{route, ApiRequest};
use linxiv_core::config;
use linxiv_core::op::Host;
use tempfile::TempDir;

struct EnvVarGuard(&'static str);
impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        std::env::remove_var(self.0);
    }
}

#[tokio::test]
async fn backup_and_restore_scenarios() {
    let tmpdir = TempDir::new().unwrap();
    std::env::set_var("LINXIV_DATA_DIR", tmpdir.path());
    let _guard = EnvVarGuard("LINXIV_DATA_DIR");

    let db_path = config::db_path();
    let conn = db_admin::open_app_db().unwrap();
    let state = Host::new(Db::held(conn), std::env::temp_dir(), std::env::temp_dir());

    // Scenario 1: backup rejects live DB as destination
    let db_path_str = db_path.to_string_lossy();
    let result = route(
        &state,
        ApiRequest {
            method: "POST".into(),
            path: "/api/storage/backup".into(),
            body: Some(serde_json::json!({ "dest_path": db_path_str.as_ref() })),
        },
    )
    .await;
    assert!(
        result.is_err(),
        "should reject live DB as backup destination"
    );
    let err = result.unwrap_err();
    assert_eq!(err.status, 400);
    assert!(err.detail.contains("live database"));

    // Scenario 2: backup succeeds and overwrites an existing dest despite a stale leftover temp file
    let dest = tmpdir.path().join("backup.db");
    let original_content = b"important data";
    std::fs::write(&dest, original_content).unwrap();
    let temp = {
        let mut p = dest.clone();
        p.set_extension(format!("tmp-backup-{}", std::process::id()));
        p
    };
    std::fs::write(&temp, b"temp").unwrap();

    let dest_str = dest.to_string_lossy();
    let result = route(
        &state,
        ApiRequest {
            method: "POST".into(),
            path: "/api/storage/backup".into(),
            body: Some(serde_json::json!({ "dest_path": dest_str.as_ref() })),
        },
    )
    .await;
    assert!(
        result.is_ok(),
        "backup should succeed after cleaning stale temp"
    );
    let new_content = std::fs::read(&dest).unwrap();
    assert_ne!(&new_content, original_content);
    assert!(
        !temp.exists(),
        "temp file should not exist after successful backup"
    );

    // Scenario 3: restore happy path
    let backup_path = tmpdir.path().join("snapshot.db");
    state
        .db
        .with(|conn| db_admin::backup(conn, &backup_path))
        .unwrap();
    assert!(backup_path.exists());

    let backup_str = backup_path.to_string_lossy();
    let result = route(
        &state,
        ApiRequest {
            method: "POST".into(),
            path: "/api/storage/restore".into(),
            body: Some(serde_json::json!({ "src_path": backup_str.as_ref() })),
        },
    )
    .await;
    assert!(result.is_ok(), "restore should succeed");
    let value = result.unwrap();
    assert!(value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false));

    // Scenario 4: restore with invalid source leaves conn alive
    let invalid_path = tmpdir.path().join("nonexistent.db");
    let invalid_str = invalid_path.to_string_lossy();
    let result = route(
        &state,
        ApiRequest {
            method: "POST".into(),
            path: "/api/storage/restore".into(),
            body: Some(serde_json::json!({ "src_path": invalid_str.as_ref() })),
        },
    )
    .await;
    assert!(result.is_err(), "restore should fail with invalid source");

    let query_result = state
        .db
        .with(|conn| conn.query_row("SELECT count(*) FROM PAPER", [], |row| row.get::<_, i32>(0)));
    assert!(
        query_result.is_ok(),
        "connection should still be working after restore failure"
    );
}

#[tokio::test]
async fn relative_paths_are_refused_before_any_io() {
    let conn = linxiv_core::storage::open_in_memory().unwrap();
    let state = Host::new(Db::held(conn), std::env::temp_dir(), std::env::temp_dir());
    let err = route(
        &state,
        ApiRequest {
            method: "POST".into(),
            path: "/api/storage/backup".into(),
            body: Some(serde_json::json!({ "dest_path": "backup.db" })),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        (err.status, err.detail.as_str()),
        (422, "dest_path must be absolute")
    );
}
