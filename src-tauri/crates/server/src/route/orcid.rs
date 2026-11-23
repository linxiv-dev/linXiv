//! The orcid ops (`linxiv_core::service::orcid_backfill`) through `route()`.

use crate::route::testutil::{req, state};
use linxiv_core::service::orcid_backfill as svc;
use serde_json::json;
use tokio::sync::Mutex;

// Serialize access to core's single-flight flag across all tests to prevent
// races (flag must reset on Drop even if a test panics).
//
// tokio's Mutex, not std's: this guard is held across `.await`, and std's
// poisons on panic — so the first failing test would make every sibling
// panic in `lock()`, hiding which one actually broke.
static TEST_MUTEX: Mutex<()> = Mutex::const_new(());

#[tokio::test]
async fn backfill_on_empty_library_returns_zero_without_network() {
    let _guard = TEST_MUTEX.lock().await;
    let v = req(&state(), "POST", "/api/orcid/backfill", None)
        .await
        .unwrap();
    assert_eq!(v, json!({ "checked": 0, "updated": [], "errored": 0 }));
}

#[tokio::test]
async fn backfill_rejects_out_of_range_limit() {
    let _guard = TEST_MUTEX.lock().await;
    for limit in [0, 101, -3] {
        let err = req(
            &state(),
            "POST",
            "/api/orcid/backfill",
            Some(json!({ "limit": limit })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 422, "limit={limit}");
    }
}

#[tokio::test]
async fn backfill_in_progress_returns_409() {
    let _guard = TEST_MUTEX.lock().await;
    // Holding core's guard releases the flag on drop, including on
    // assertion panic, so a failure here can't poison sibling tests.
    let _busy = svc::try_begin_backfill().expect("slot free");

    let err = req(&state(), "POST", "/api/orcid/backfill", None)
        .await
        .unwrap_err();

    assert_eq!(err.status, 409);
}
