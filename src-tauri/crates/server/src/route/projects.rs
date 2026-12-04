//! The project ops (`linxiv_core::service::project_ops`) through `route()`.

use crate::route::testutil::{req, state};
use linxiv_core::op::Host;
use serde_json::{json, Value};

/// Every project route resolves the id first: an unknown one is the typed 404.
#[tokio::test]
async fn every_project_route_misses_an_unknown_project_with_404() {
    let add = Some(json!({ "source_id": "arxiv:1" }));
    #[rustfmt::skip]
    let cases = [
        ("GET", "/api/projects/999", None),
        ("DELETE", "/api/projects/999", None),
        ("PATCH", "/api/projects/999", Some(json!({ "name": "x" }))),
        ("POST", "/api/projects/999/papers", add),
    ];
    for (method, path, body) in cases {
        let err = req(&state(), method, path, body).await.unwrap_err();
        let got = (err.status, err.detail);
        assert_eq!(
            got,
            (404, "Project 999 not found".into()),
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn bad_project_bodies_answer_422_naming_the_field() {
    #[rustfmt::skip]
    let cases = [
        ("POST", "/api/projects", Some(json!({ "name": "   " })), "name cannot be blank"),
        ("POST", "/api/projects", Some(json!({ "name": "P", "color_hex": "zzz" })), "Invalid color_hex"),
        ("PATCH", "/api/projects/1", Some(json!({ "status": "nope" })), "nope"),
        ("GET", "/api/projects/abc", None, ""),
    ];
    for (method, path, body, needle) in cases {
        let err = req(&state(), method, path, body).await.unwrap_err();
        assert_eq!(err.status, 422);
        assert!(
            err.detail.contains(needle),
            "{method} {path}: {}",
            err.detail
        );
    }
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

/// Create a project from `body` and return its id.
async fn project(st: &Host, body: Value) -> i64 {
    let created = req(st, "POST", "/api/projects", Some(body)).await.unwrap();
    created["id"].as_i64().unwrap()
}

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
    assert_eq!(
        req(&st, "GET", "/api/projects", None).await.unwrap(),
        json!([])
    );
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
async fn adding_a_ghost_paper_fails_single_and_bulk() {
    let st = state();
    let pid = project(&st, json!({ "name": "P" })).await;
    let path = format!("/api/projects/{pid}/papers");
    let err = req(&st, "POST", &path, Some(json!({ "source_id": "ghost" })))
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.detail.as_str()),
        (404, "Paper ghost not found")
    );

    let out = req(
        &st,
        "POST",
        &format!("{path}/bulk"),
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
    let pid = project(&st, json!({ "name": "P" })).await;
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
    let pid = project(&st, json!({ "name": "P", "color_hex": "#00ff00" })).await;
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
    let pid = project(&st, json!({ "name": "P" })).await;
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
