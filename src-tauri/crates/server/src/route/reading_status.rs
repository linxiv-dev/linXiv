//! The reading-status ops (`linxiv_core::service::reading_list`) through `route()`.

use serde_json::json;

use crate::route::testutil::{req, state};
use crate::state::AppState;

/// Seed a paper root plus a tagged reading-list project through the public
/// routes where possible (paper roots have no route, so that row is direct).
async fn seed_list_with_paper(st: &AppState) -> i64 {
    st.with_conn(|conn| {
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1')",
            [],
        )
        .unwrap();
    });
    let created = req(
        st,
        "POST",
        "/api/projects",
        Some(json!({ "name": "RL", "project_tags": ["reading-list"] })),
    )
    .await
    .unwrap();
    let pid = created["id"].as_i64().unwrap();
    req(
        st,
        "POST",
        &format!("/api/projects/{pid}/papers"),
        Some(json!({ "source_id": "arxiv:1" })),
    )
    .await
    .unwrap();
    pid
}

#[tokio::test]
async fn list_on_empty_db_wraps_empty_object() {
    assert_eq!(
        req(&state(), "GET", "/api/reading-status", None)
            .await
            .unwrap(),
        json!({ "statuses": {} })
    );
}

#[tokio::test]
async fn put_then_get_round_trips_and_unread_clears() {
    let st = state();
    seed_list_with_paper(&st).await;

    let out = req(
        &st,
        "PUT",
        "/api/reading-status/arxiv:1",
        Some(json!({ "status": "reading" })),
    )
    .await
    .unwrap();
    assert_eq!(out, json!({ "ok": true, "applied": 1 }));
    assert_eq!(
        req(&st, "GET", "/api/reading-status", None).await.unwrap(),
        json!({ "statuses": { "arxiv:1": "reading" } })
    );

    req(
        &st,
        "PUT",
        "/api/reading-status/arxiv:1",
        Some(json!({ "status": "unread" })),
    )
    .await
    .unwrap();
    assert_eq!(
        req(&st, "GET", "/api/reading-status", None).await.unwrap(),
        json!({ "statuses": {} })
    );
}

#[tokio::test]
async fn put_unknown_paper_is_404() {
    let err = req(
        &state(),
        "PUT",
        "/api/reading-status/ghost",
        Some(json!({ "status": "read" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper ghost not found");
}

#[tokio::test]
async fn put_invalid_status_is_422() {
    let st = state();
    seed_list_with_paper(&st).await;
    let err = req(
        &st,
        "PUT",
        "/api/reading-status/arxiv:1",
        Some(json!({ "status": "skimmed" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
    assert_eq!(
        err.detail,
        "Invalid reading status \"skimmed\". Use 'unread', 'reading', or 'read'."
    );
}

#[tokio::test]
async fn put_on_paper_outside_any_reading_list_applies_zero() {
    let st = state();
    st.with_conn(|conn| {
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1')",
            [],
        )
        .unwrap();
    });
    let out = req(
        &st,
        "PUT",
        "/api/reading-status/arxiv:1",
        Some(json!({ "status": "read" })),
    )
    .await
    .unwrap();
    assert_eq!(out, json!({ "ok": true, "applied": 0 }));
}
