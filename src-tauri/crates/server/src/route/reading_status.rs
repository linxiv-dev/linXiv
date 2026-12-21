//! The reading-status ops (`linxiv_core::service::reading_list`) through `route()`.

use serde_json::{json, Value};

use crate::route::testutil::{req, state};
use linxiv_core::op::Host;

/// `PUT` one paper's reading status through its route.
async fn put(st: &Host, source_id: &str, status: &str) -> Result<Value, crate::route::ApiError> {
    let path = format!("/api/reading-status/{source_id}");
    req(st, "PUT", &path, Some(json!({ "status": status }))).await
}

/// Seed the arxiv:1 paper root (no route creates roots).
fn root(st: &Host) {
    st.db.with(|conn| {
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1')",
            [],
        )
        .unwrap();
    });
}

/// Seed a paper root plus a tagged reading-list project through the public
/// routes where possible (paper roots have no route, so that row is direct).
async fn seed_list_with_paper(st: &Host) -> i64 {
    root(st);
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
async fn put_then_get_round_trips_and_unread_clears() {
    let st = state();
    assert_eq!(
        req(&st, "GET", "/api/reading-status", None).await.unwrap(),
        json!({ "statuses": {} })
    );
    seed_list_with_paper(&st).await;

    let out = put(&st, "arxiv:1", "reading").await.unwrap();
    assert_eq!(out, json!({ "ok": true, "applied": 1 }));
    assert_eq!(
        req(&st, "GET", "/api/reading-status", None).await.unwrap(),
        json!({ "statuses": { "arxiv:1": "reading" } })
    );

    put(&st, "arxiv:1", "unread").await.unwrap();
    assert_eq!(
        req(&st, "GET", "/api/reading-status", None).await.unwrap(),
        json!({ "statuses": {} })
    );

    // A paper outside any reading-list project accepts the write but applies zero.
    let other = state();
    root(&other);
    assert_eq!(
        put(&other, "arxiv:1", "read").await.unwrap(),
        json!({ "ok": true, "applied": 0 })
    );
}

#[tokio::test]
async fn put_rejects_a_bad_status_or_unknown_paper() {
    let st = state();
    seed_list_with_paper(&st).await;
    let bad = "Invalid reading status \"skimmed\". Use 'unread', 'reading', or 'read'.";
    #[rustfmt::skip]
    let cases = [
        ("arxiv:1", "skimmed", 422, bad),
        ("ghost", "read", 404, "Paper ghost not found"),
    ];
    for (source_id, status, want, detail) in cases {
        let err = put(&st, source_id, status).await.unwrap_err();
        assert_eq!(
            (err.status, err.detail.as_str()),
            (want, detail),
            "{source_id}"
        );
    }
}
