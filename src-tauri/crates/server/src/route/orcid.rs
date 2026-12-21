//! The orcid ops (`linxiv_core::service::orcid_backfill`) through `route()`.

use crate::route::testutil;
use linxiv_core::service::orcid_backfill as svc;
use serde_json::json;

/// The empty-library, out-of-range limit and in-flight answers, in that order.
#[tokio::test]
async fn backfill_answers_empty_bad_limit_and_busy() {
    let empty = json!({ "checked": 0, "updated": [], "errored": 0 });
    testutil::single_flight_checks("/api/orcid/backfill", &svc::BACKFILL, empty).await;
}
