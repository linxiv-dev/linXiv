//! The project ops (`linxiv_core::service::project_ops`) through `route()`.

use crate::route::testutil::{req, state};
use serde_json::{json, Value};

#[tokio::test]
async fn list_on_empty_db_is_empty_array() {
    assert_eq!(
        req(&state(), "GET", "/api/projects", None).await.unwrap(),
        json!([])
    );
}

#[tokio::test]
async fn get_missing_project_is_404() {
    let err = req(&state(), "GET", "/api/projects/999", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Project 999 not found");
}

#[tokio::test]
async fn non_integer_id_is_422() {
    let err = req(&state(), "GET", "/api/projects/abc", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn create_blank_name_is_422() {
    let err = req(
        &state(),
        "POST",
        "/api/projects",
        Some(json!({ "name": "   " })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
    assert_eq!(err.detail, "name cannot be blank");
}

#[tokio::test]
async fn create_bad_color_is_422() {
    let err = req(
        &state(),
        "POST",
        "/api/projects",
        Some(json!({ "name": "P", "color_hex": "zzz" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
    assert_eq!(err.detail, "Invalid color_hex");
}

/// Canonical wire keys of `ProjectOut` (SERIALIZER 3), in order.
const WIRE_KEYS: [&str; 12] = [
    "id",
    "name",
    "description",
    "color_hex",
    "project_tags",
    "source_ids",
    "paper_count",
    "status",
    "created_at",
    "updated_at",
    "archived_at",
    "share_id",
];

fn assert_wire_shape(v: &Value, pid: i64) {
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, WIRE_KEYS);
    assert_eq!(v["id"], json!(pid));
    assert_eq!(v["name"], json!("RL"));
    assert_eq!(v["description"], json!(""));
    assert_eq!(v["color_hex"], json!("#00ff00"));
    assert_eq!(v["project_tags"], json!([]));
    assert_eq!(v["source_ids"], json!([]));
    assert_eq!(v["paper_count"], json!(0));
    assert_eq!(v["status"], json!("active"));
    assert_eq!(v["archived_at"], Value::Null);
    assert_eq!(v["share_id"], Value::Null);
}

#[tokio::test]
async fn create_then_get_and_list_emit_canonical_wire_shape() {
    let st = state();
    let created = req(
        &st,
        "POST",
        "/api/projects",
        Some(json!({ "name": "RL", "color_hex": "#00ff00" })),
    )
    .await
    .unwrap();
    let pid = created["id"].as_i64().unwrap();
    assert_wire_shape(&created, pid);

    // get and list emit the same canonical shape (paper_count included on both).
    let got = req(&st, "GET", &format!("/api/projects/{pid}"), None)
        .await
        .unwrap();
    assert_wire_shape(&got, pid);

    let listed = req(&st, "GET", "/api/projects", None).await.unwrap();
    assert_wire_shape(&listed[0], pid);
}

#[tokio::test]
async fn patch_invalid_status_is_422() {
    let err = req(
        &state(),
        "PATCH",
        "/api/projects/1",
        Some(json!({ "status": "nope" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
    assert!(err.detail.contains("nope"), "{}", err.detail);
}

#[tokio::test]
async fn patch_missing_project_is_404() {
    let err = req(
        &state(),
        "PATCH",
        "/api/projects/999",
        Some(json!({ "name": "x" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Project 999 not found");
}

#[tokio::test]
async fn delete_missing_project_is_404() {
    let err = req(&state(), "DELETE", "/api/projects/999", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Project 999 not found");
}

#[tokio::test]
async fn add_paper_missing_project_is_404() {
    let err = req(
        &state(),
        "POST",
        "/api/projects/999/papers",
        Some(json!({ "source_id": "arxiv:1" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Project 999 not found");
}

#[tokio::test]
async fn add_unknown_paper_to_real_project_is_404() {
    let st = state();
    let created = req(&st, "POST", "/api/projects", Some(json!({ "name": "P" })))
        .await
        .unwrap();
    let pid = created["id"].as_i64().unwrap();
    let err = req(
        &st,
        "POST",
        &format!("/api/projects/{pid}/papers"),
        Some(json!({ "source_id": "ghost" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper ghost not found");
}

#[tokio::test]
async fn bulk_add_reports_failed_verbatim() {
    let st = state();
    let created = req(&st, "POST", "/api/projects", Some(json!({ "name": "P" })))
        .await
        .unwrap();
    let pid = created["id"].as_i64().unwrap();
    let out = req(
        &st,
        "POST",
        &format!("/api/projects/{pid}/papers/bulk"),
        Some(json!({ "source_ids": ["ghost"] })),
    )
    .await
    .unwrap();
    assert_eq!(
        out,
        json!({
            "project_id": pid, "ok": false, "added": [], "failed": ["ghost"], "paper_count": 0
        })
    );
}

#[tokio::test]
async fn archive_then_restore_moves_between_status_lists() {
    let st = state();
    let created = req(&st, "POST", "/api/projects", Some(json!({ "name": "P" })))
        .await
        .unwrap();
    let pid = created["id"].as_i64().unwrap();
    let out = req(&st, "POST", &format!("/api/projects/{pid}/archive"), None)
        .await
        .unwrap();
    assert_eq!(out, json!({ "archived_project_id": pid }));
    let archived = req(&st, "GET", "/api/projects?status=archived", None)
        .await
        .unwrap();
    assert_eq!(archived[0]["id"], json!(pid));
    let out = req(&st, "POST", &format!("/api/projects/{pid}/restore"), None)
        .await
        .unwrap();
    assert_eq!(out, json!({ "ok": true, "restored_project_id": pid }));
    let active = req(&st, "GET", "/api/projects?status=active", None)
        .await
        .unwrap();
    assert_eq!(active[0]["id"], json!(pid));
}

#[tokio::test]
async fn update_returns_row_and_empty_color_clears() {
    let st = state();
    let created = req(
        &st,
        "POST",
        "/api/projects",
        Some(json!({ "name": "P", "color_hex": "#00ff00" })),
    )
    .await
    .unwrap();
    let pid = created["id"].as_i64().unwrap();
    let path = format!("/api/projects/{pid}");
    let out = req(&st, "PATCH", &path, Some(json!({ "name": " Q " })))
        .await
        .unwrap();
    assert_eq!(out["name"], json!("Q"));
    assert_eq!(out["color_hex"], json!("#00ff00"));
    let out = req(&st, "PATCH", &path, Some(json!({ "color_hex": "" })))
        .await
        .unwrap();
    assert_eq!(out["color_hex"], Value::Null);
}

#[tokio::test]
async fn project_tags_add_list_remove() {
    let st = state();
    let created = req(&st, "POST", "/api/projects", Some(json!({ "name": "P" })))
        .await
        .unwrap();
    let pid = created["id"].as_i64().unwrap();
    let path = format!("/api/projects/{pid}/tags");
    let out = req(
        &st,
        "POST",
        &path,
        Some(json!({ "tags": [" a ", "A", "b"] })),
    )
    .await
    .unwrap();
    assert_eq!(out, json!({ "project_id": pid, "tags": ["a", "b"] }));
    req(&st, "DELETE", &path, Some(json!({ "tags": ["a"] })))
        .await
        .unwrap();
    assert_eq!(
        req(&st, "GET", &path, None).await.unwrap(),
        json!({ "project_id": pid, "tags": ["b"] })
    );
}
