//! The PDF ops (`linxiv_core::service::pdf_ops`) through `route()`.

use serde_json::Value;

use crate::route::ApiError;
use crate::route::{route, ApiRequest};
use crate::state::AppState;
use linxiv_core::storage;

fn state() -> AppState {
    let conn = storage::open_in_memory().unwrap();
    storage::init_db(&conn).unwrap();
    AppState::from_parts(conn, std::env::temp_dir(), std::env::temp_dir())
}

async fn get(st: &AppState, path: &str) -> Result<Value, ApiError> {
    route(
        st,
        ApiRequest {
            method: "GET".into(),
            path: path.into(),
            body: None,
        },
    )
    .await
}

#[tokio::test]
async fn missing_paper_is_404() {
    let err = get(&state(), "/api/papers/2204.12985/pdf-path")
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper 2204.12985 not found");
}

#[tokio::test]
async fn bad_version_is_422() {
    let err = get(&state(), "/api/papers/2204.12985/pdf-path?version=0")
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}

/// A managed PDF is listed with its size (and `limit` caps the list), then
/// deleted off disk while the paper row survives; an unknown id is 404.
#[tokio::test]
async fn list_then_delete_a_managed_pdf() {
    use linxiv_core::models::PaperMetadata;
    use linxiv_core::service::paper as svc_paper;
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let conn = storage::open_in_memory().unwrap();
    storage::init_db(&conn).unwrap();
    let st = AppState::from_parts(conn, dir.path().to_path_buf(), std::env::temp_dir());
    let meta: PaperMetadata = serde_json::from_value(json!({
        "source_id": "arxiv:1",
        "version": 1,
        "title": "T",
        "authors": ["A"],
        "published": "2024-01-01",
        "summary": "S",
    }))
    .unwrap();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta, None))
        .unwrap();
    let path = dir.path().join(svc_paper::pdf_on_disk_name("arxiv:1", 1));
    std::fs::write(&path, b"%PDF").unwrap();
    st.db
        .with(|conn| svc_paper::mark_pdf_saved(conn, "arxiv:1", &path.to_string_lossy(), 1))
        .unwrap();

    let listed = get(&st, "/api/pdfs").await.unwrap();
    assert_eq!(listed["pdfs"][0]["source_id"], json!("arxiv:1"));
    assert_eq!(listed["pdfs"][0]["size_bytes"], json!(4));
    assert_eq!(
        get(&st, "/api/pdfs?limit=0").await.unwrap(),
        json!({"pdfs": []})
    );
    let located = get(&st, "/api/papers/arxiv:1/pdf-path").await.unwrap();
    assert_eq!(located["path"], json!(path));

    let del = |id: &str| {
        route(
            &st,
            ApiRequest {
                method: "DELETE".into(),
                path: format!("/api/pdfs/{id}"),
                body: None,
            },
        )
    };
    assert_eq!(
        del("1").await.unwrap(),
        json!({"source_id": "arxiv:1", "deleted": true, "paper_id": "arxiv:1"})
    );
    assert!(!path.exists());
    assert_eq!(get(&st, "/api/pdfs").await.unwrap(), json!({"pdfs": []}));
    assert_eq!(del("arxiv:nope").await.unwrap_err().status, 404);
}
