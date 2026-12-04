//! The editor ops (`linxiv_core::service::editor_project`) through `route()`.

use crate::route::testutil::req;
use linxiv_core::op::Host;
use linxiv_core::service::db_admin::Db;
use linxiv_core::storage;
use serde_json::{json, Value};

/// Create editor project `name`; returns its reply.
async fn project(st: &Host, name: &str) -> Value {
    req(
        st,
        "POST",
        "/api/editor/projects",
        Some(json!({ "project_name": name })),
    )
    .await
    .unwrap()
}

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
async fn create_then_doc_and_vault_fs_roundtrip_over_temp_vault() {
    let st = state();
    let empty = req(&st, "GET", "/api/editor/projects", None).await.unwrap();
    assert_eq!(empty, json!({ "projects": [] }));
    let created = project(&st, "My Paper").await;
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
async fn editor_routes_refuse_bad_input() {
    let st = state();
    let created = project(&st, "P").await;
    let note_id = created["noteId"].as_i64().unwrap();
    #[rustfmt::skip]
    let cases = [
        ("POST", "/api/editor/projects".to_string(), Some(json!({ "project_name": "" })), 422),
        ("GET", "/api/editor/projects/abc/doc".to_string(), None, 422),
        ("POST", format!("/api/editor/vault/{note_id}/fs"),
            Some(json!({ "kind": "readFile", "path": "../escape.tex" })), 400),
    ];
    for (method, path, body, status) in cases {
        let err = req(&st, method, &path, body).await.unwrap_err();
        assert_eq!(err.status, status, "{method} {path}");
    }
}

#[tokio::test]
async fn every_editor_project_route_misses_an_unknown_project_with_404() {
    let fs = Some(json!({ "kind": "list", "path": "" }));
    for (method, path, body) in [
        ("GET", "/api/editor/projects/999/doc", None),
        ("POST", "/api/editor/vault/999/fs", fs),
    ] {
        let err = req(&state(), method, path, body).await.unwrap_err();
        assert_eq!(
            (err.status, err.detail.as_str()),
            (404, "Editor project not found"),
            "{method} {path}"
        );
    }
}
