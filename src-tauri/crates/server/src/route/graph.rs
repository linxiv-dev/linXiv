//! The graph op (`linxiv_core::graph`) through `route()`.

use serde_json::json;

use crate::route::testutil::{req, state};

#[tokio::test]
async fn empty_graph_answers_every_list_empty() {
    let s = state();
    // `/api/graph/project-options` rode into `/api/graph`; the old path must 404.
    let err = req(&s, "GET", "/api/graph/project-options", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(
        req(&s, "GET", "/api/graph", None).await.unwrap(),
        json!({
            "papers": [], "authors": [], "tags": [], "edges": [],
            "categories": [], "projects": [],
        })
    );
}
