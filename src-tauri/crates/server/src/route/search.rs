//! The search ops (`linxiv_core::service::search_state`) through `route()`.

use serde_json::json;

use crate::route::testutil::{req, state};

#[tokio::test]
async fn history_empty_prefix_is_empty_list() {
    assert_eq!(
        req(&state(), "GET", "/api/search/history?prefix=", None)
            .await
            .unwrap(),
        json!({ "suggestions": [] })
    );
}

#[tokio::test]
async fn state_roundtrips_and_records_clause_history() {
    let s = state();
    assert_eq!(
        req(&s, "GET", "/api/search/state", None).await.unwrap(),
        json!({ "state": null })
    );

    let body = json!({
        "clauses": [{ "value": "manifold" }],
        "source": "arxiv", "max_results": 25, "results": [], "saved_ids": []
    });
    assert_eq!(
        req(&s, "POST", "/api/search/state", Some(body.clone()))
            .await
            .unwrap(),
        json!({ "ok": true })
    );

    let got = req(&s, "GET", "/api/search/state", None).await.unwrap();
    assert_eq!(got["state"]["source"], json!("arxiv"));
    assert_eq!(got["state"]["clauses"], body["clauses"]);
    // the clause value was recorded to history
    let sugg = req(&s, "GET", "/api/search/history?prefix=man", None)
        .await
        .unwrap();
    assert_eq!(sugg["suggestions"], json!(["manifold"]));
}
