//! The version ops (`linxiv_core::service::version_monitor`) through `route()`.

use crate::route::testutil::{self, req, state};
use linxiv_core::service::version_monitor as svc;
use serde_json::json;

/// The empty-library, out-of-range limit and in-flight answers, in that order.
#[tokio::test]
async fn check_answers_empty_bad_limit_and_busy() {
    let empty = json!({ "checked": 0, "new_versions": [] });
    testutil::single_flight_checks("/api/versions/check", &svc::CHECK, empty).await;
}

#[tokio::test]
async fn new_list_empty_and_ack_unset_is_404() {
    let st = state();
    let v = req(&st, "GET", "/api/versions/new", None).await.unwrap();
    assert_eq!(v, json!({ "new_versions": [] }));
    let err = req(
        &st,
        "POST",
        "/api/versions/ack",
        Some(json!({ "source_id": "arxiv:1" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
}
