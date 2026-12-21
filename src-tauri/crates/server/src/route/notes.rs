//! The note ops (`linxiv_core::service::note`) through `route()`.

use linxiv_core::service::paper as svc_paper;
use serde_json::json;

use crate::route::testutil::{self, req, state};
use linxiv_core::op::Host;

/// Notes attach to a paper already in the library, so tests seed its root.
fn seed_paper(st: &Host, source_id: &str) {
    st.db
        .with(|conn| svc_paper::ensure_paper_root(conn, source_id))
        .unwrap();
}

async fn create(st: &Host) -> serde_json::Value {
    req(
        st,
        "POST",
        "/api/notes",
        Some(json!({ "source_id": "arxiv:1", "title": "t", "content": "c" })),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn list_filters_by_paper_across_projects_or_lists_all() {
    let st = state();
    seed_paper(&st, "arxiv:1");
    seed_paper(&st, "arxiv:2");
    create(&st).await;
    req(
        &st,
        "POST",
        "/api/notes",
        Some(json!({ "source_id": "arxiv:2", "content": "other" })),
    )
    .await
    .unwrap();
    let all = req(&st, "GET", "/api/notes", None).await.unwrap();
    assert_eq!(all.as_array().unwrap().len(), 2);
    let one = req(&st, "GET", "/api/notes?source_id=arxiv:1", None)
        .await
        .unwrap();
    assert_eq!(one.as_array().unwrap().len(), 1);
    assert_eq!(one[0]["title"], "t");
    let unknown = req(&st, "GET", "/api/notes?source_id=arxiv:404", None)
        .await
        .unwrap();
    assert_eq!(unknown, json!([]), "an unknown paper lists empty, not 404");
}

#[tokio::test]
async fn create_returns_full_note_details() {
    let st = state();
    seed_paper(&st, "arxiv:1");
    let created = create(&st).await;
    // Wire-shape pin: create returns the full canonical NoteDetails envelope.
    let keys: Vec<&str> = created
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "id",
            "uuid",
            "source_fk",
            "paper_id_fk",
            "project_id",
            "title",
            "content",
            "created_at",
            "updated_at"
        ]
    );
    assert_eq!(created["id"], json!(1));
    assert_eq!(created["content"], json!("c"));
}

#[tokio::test]
async fn bad_note_requests_answer_with_core_statuses() {
    let st = state();
    let cases = [
        ("POST", "/api/notes", Some(json!({ "source_id": "" })), 422),
        (
            "PATCH",
            "/api/notes/abc",
            Some(json!({ "title": "x" })),
            422,
        ),
    ];
    for (method, path, body, status) in cases {
        let err = req(&st, method, path, body).await.unwrap_err();
        assert_eq!(err.status, status, "{method} {path}");
    }
    seed_paper(&st, "arxiv:1");
    let missing = Some(json!({ "source_id": "arxiv:1", "project_id": 99 }));
    let err = req(&st, "POST", "/api/notes", missing).await.unwrap_err();
    assert_eq!(err.status, 404);
}

#[tokio::test]
async fn update_and_delete_return_canonical_envelopes() {
    let st = state();
    seed_paper(&st, "arxiv:1");
    create(&st).await;
    let got = req(&st, "GET", "/api/notes/1", None).await.unwrap();
    assert_eq!(got["title"], "t");
    assert_eq!(got["content"], "c");
    let updated = req(&st, "PATCH", "/api/notes/1", Some(json!({ "title": "t2" })))
        .await
        .unwrap();
    assert_eq!(updated["id"], json!(1));
    assert_eq!(updated["title"], json!("t2"));
    assert_eq!(updated["content"], json!("c"));
    let err = req(&st, "PATCH", "/api/notes/1", Some(json!({})))
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
    let deleted = req(&st, "DELETE", "/api/notes/1", None).await.unwrap();
    assert_eq!(deleted, json!({ "deleted_note_id": 1 }));
}

/// An unknown paper is rejected, never conjured into a metadata-less PAPER_ROOTS row.
#[tokio::test]
async fn create_on_unknown_paper_is_404_and_creates_no_root() {
    let body = json!({ "source_id": "arxiv:404", "title": "t", "content": "c" });
    testutil::create_404_leaves_no_root(&state(), "/api/notes", body).await;
}

#[tokio::test]
async fn missing_note_is_404_for_every_route() {
    let st = state();
    let cases = [
        ("GET", None),
        ("PATCH", Some(json!({ "title": "x" }))),
        ("DELETE", None),
    ];
    for (method, body) in cases {
        let err = req(&st, method, "/api/notes/999", body).await.unwrap_err();
        assert_eq!(
            (err.status, err.detail.as_str()),
            (404, "Note 999 not found"),
            "{method}"
        );
    }
}
