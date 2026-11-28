//! The editor ops (`linxiv_core::service::editor_project`) through `route()`.

use crate::route::testutil::req;
use linxiv_core::op::Host;
use linxiv_core::service::db_admin::Db;
use linxiv_core::storage;
use serde_json::json;

/// In-memory DB over a fresh temp vault (kept past the guard; tests never clean up).
fn state() -> Host {
    let conn = storage::open_in_memory().unwrap();
    storage::init_db(&conn).unwrap();
    Host::new(
        Db::held(conn),
        std::env::temp_dir(),
        tempfile::tempdir().unwrap().keep(),
    )
}

#[tokio::test]
async fn list_on_empty_db_wraps_empty_array() {
    assert_eq!(
        req(&state(), "GET", "/api/editor/projects", None)
            .await
            .unwrap(),
        json!({ "projects": [] })
    );
}

#[tokio::test]
async fn create_then_doc_roundtrips_over_temp_vault() {
    let st = state();
    let created = req(
        &st,
        "POST",
        "/api/editor/projects",
        Some(json!({ "project_name": "My Paper" })),
    )
    .await
    .unwrap();
    assert_eq!(created["projectName"], "My Paper");
    assert_eq!(created["mainFile"], "main.tex");
    let note_id = created["noteId"].as_i64().unwrap();

    let doc = req(
        &st,
        "GET",
        &format!("/api/editor/projects/{note_id}/doc"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(doc["mainFile"], "main.tex");
    assert_eq!(doc["projectName"], "My Paper");
}

#[tokio::test]
async fn create_empty_name_is_422() {
    let err = req(
        &state(),
        "POST",
        "/api/editor/projects",
        Some(json!({ "project_name": "" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn doc_missing_project_is_404() {
    let err = req(&state(), "GET", "/api/editor/projects/999/doc", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Editor project not found");
}

#[tokio::test]
async fn doc_non_integer_id_is_422() {
    let err = req(&state(), "GET", "/api/editor/projects/abc/doc", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn vault_fs_on_non_project_is_404() {
    let err = req(
        &state(),
        "POST",
        "/api/editor/vault/999/fs",
        Some(json!({ "kind": "list", "path": "" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Editor project not found");
}

#[tokio::test]
async fn vault_fs_list_and_mkdir_on_real_project() {
    let st = state();
    let created = req(
        &st,
        "POST",
        "/api/editor/projects",
        Some(json!({ "project_name": "P" })),
    )
    .await
    .unwrap();
    let note_id = created["noteId"].as_i64().unwrap();

    // Fresh vault holds only the scaffolded main.tex.
    let listed = req(
        &st,
        "POST",
        &format!("/api/editor/vault/{note_id}/fs"),
        Some(json!({ "kind": "list", "path": "" })),
    )
    .await
    .unwrap();
    assert_eq!(listed["kind"], "list");
    assert_eq!(listed["entries"][0]["name"], "main.tex");

    // mkdir returns the bare ok result.
    let made = req(
        &st,
        "POST",
        &format!("/api/editor/vault/{note_id}/fs"),
        Some(json!({ "kind": "mkdir", "path": "chapters" })),
    )
    .await
    .unwrap();
    assert_eq!(made, json!({ "kind": "ok" }));
}

#[tokio::test]
async fn vault_fs_traversal_is_400() {
    let st = state();
    let created = req(
        &st,
        "POST",
        "/api/editor/projects",
        Some(json!({ "project_name": "P" })),
    )
    .await
    .unwrap();
    let note_id = created["noteId"].as_i64().unwrap();
    let err = req(
        &st,
        "POST",
        &format!("/api/editor/vault/{note_id}/fs"),
        Some(json!({ "kind": "readFile", "path": "../escape.tex" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 400);
}
