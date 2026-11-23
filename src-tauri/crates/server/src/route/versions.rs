//! The version ops (`linxiv_core::service::version_monitor`) through `route()`.

use crate::route::testutil::{req, state};
use linxiv_core::service::version_monitor as svc;
use serde_json::json;
use tokio::sync::Mutex;

// Serialize access to core's single-flight slot across all tests to prevent race
// conditions (flag must reset on Drop even if test panics).
//
// tokio's Mutex, not std's: this guard is held across `.await`, and std's
// poisons on panic — so the first failing test would make every sibling
// panic in `lock()`, hiding which one actually broke.
static TEST_MUTEX: Mutex<()> = Mutex::const_new(());

#[tokio::test]
async fn check_on_empty_library_returns_zero_without_network() {
    let _guard = TEST_MUTEX.lock().await;
    let v = req(&state(), "POST", "/api/versions/check", None)
        .await
        .unwrap();
    assert_eq!(v, json!({ "checked": 0, "new_versions": [] }));
}

#[tokio::test]
async fn check_rejects_out_of_range_limit() {
    let _guard = TEST_MUTEX.lock().await;
    for limit in [0, 101, -3] {
        let err = req(
            &state(),
            "POST",
            "/api/versions/check",
            Some(json!({ "limit": limit })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 422, "limit={limit}");
    }
}

#[tokio::test]
async fn check_in_progress_returns_409() {
    let _guard = TEST_MUTEX.lock().await;
    // Holding the core guard sets the flag and resets it on drop, including
    // on assertion panic, so a failed assert cannot leak a 409 into siblings.
    let _busy = svc::try_begin_check().expect("no other pass running");

    let err = req(&state(), "POST", "/api/versions/check", None)
        .await
        .unwrap_err();

    assert_eq!(err.status, 409);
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
