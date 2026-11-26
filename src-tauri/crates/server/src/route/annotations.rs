//! The annotation ops (`linxiv_core::service::annotation`) through `route()`.

use linxiv_core::service::paper as svc_paper;
use linxiv_core::storage::query::DbStatement;
use serde_json::json;

use crate::route::testutil::{req, state};
use linxiv_core::op::Host;

const ANCHOR: &str = r##"{"v":1,"version":1,"page":1,"color":"#ffd400","quote":"q","rects":[{"x":0,"y":0,"w":0.5,"h":0.1}]}"##;

fn seed(st: &Host) {
    st.db
        .with(|conn| svc_paper::ensure_paper_root(conn, "arxiv:1"))
        .unwrap();
}

async fn create(st: &Host) -> serde_json::Value {
    req(
        st,
        "POST",
        "/api/annotations",
        Some(json!({ "source_id": "arxiv:1", "anchor": ANCHOR })),
    )
    .await
    .unwrap()
}

async fn list(st: &Host) -> serde_json::Value {
    req(st, "GET", "/api/annotations?source_id=arxiv:1", None)
        .await
        .unwrap()
}

#[tokio::test]
async fn list_unknown_paper_returns_empty_not_404() {
    let v = req(
        &state(),
        "GET",
        "/api/annotations?source_id=arxiv:404",
        None,
    )
    .await
    .unwrap();
    assert_eq!(v, json!([]));
}

#[tokio::test]
async fn list_without_filters_lists_every_annotation() {
    let st = state();
    seed(&st);
    create(&st).await;
    let v = req(&st, "GET", "/api/annotations", None).await.unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn create_get_update_delete_roundtrip() {
    let st = state();
    seed(&st);
    let created = create(&st).await;
    assert_eq!(created["id"], 1);
    assert_eq!(created["anchor"], ANCHOR);
    assert_eq!(created["project_id"], json!(null));

    let listed = list(&st).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["comment"], "");

    let updated = req(
        &st,
        "PATCH",
        "/api/annotations/1",
        Some(json!({ "comment": "note" })),
    )
    .await
    .unwrap();
    assert_eq!(updated["updated"], true);
    assert_eq!(updated["comment"], "note");
    let got = req(&st, "GET", "/api/annotations/1", None).await.unwrap();
    assert_eq!(got["comment"], "note");

    // Recoloring: PATCH with an anchor replaces it; without one it sticks.
    let recolored = ANCHOR.replace("#ffd400", "#ff6b5e");
    req(
        &st,
        "PATCH",
        "/api/annotations/1",
        Some(json!({ "comment": "note", "anchor": recolored })),
    )
    .await
    .unwrap();
    assert_eq!(list(&st).await[0]["anchor"], recolored);

    let deleted = req(&st, "DELETE", "/api/annotations/1", None)
        .await
        .unwrap();
    assert_eq!(deleted, json!({ "deleted_annotation_id": 1, "deleted": 1 }));
    assert!(list(&st).await.as_array().unwrap().is_empty());
}

/// An unknown paper is rejected, never conjured into a metadata-less PAPER_ROOTS row.
#[tokio::test]
async fn create_on_unknown_paper_is_404_and_creates_no_root() {
    let st = state();
    let err = req(
        &st,
        "POST",
        "/api/annotations",
        Some(json!({ "source_id": "arxiv:404", "anchor": ANCHOR })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
    assert!(st
        .db
        .with(|conn| svc_paper::RootById {
            source_id: "arxiv:404"
        }
        .row(conn))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn create_missing_anchor_or_empty_source_id_is_422() {
    let st = state();
    let err = req(
        &st,
        "POST",
        "/api/annotations",
        Some(json!({ "source_id": "arxiv:1" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
    let err = req(
        &st,
        "POST",
        "/api/annotations",
        Some(json!({ "source_id": "", "anchor": ANCHOR })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn get_update_and_delete_missing_is_404() {
    let st = state();
    let err = req(
        &st,
        "PATCH",
        "/api/annotations/999",
        Some(json!({ "comment": "x" })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Annotation 999 not found");
    for method in ["GET", "DELETE"] {
        let err = req(&st, method, "/api/annotations/999", None)
            .await
            .unwrap_err();
        assert_eq!(err.status, 404);
    }
}

#[tokio::test]
async fn update_empty_anchor_is_422() {
    let st = state();
    seed(&st);
    create(&st).await;
    let err = req(
        &st,
        "PATCH",
        "/api/annotations/1",
        Some(json!({ "comment": "x", "anchor": " " })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn update_missing_comment_is_422() {
    let err = req(&state(), "PATCH", "/api/annotations/1", Some(json!({})))
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}
