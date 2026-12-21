//! The PDF ops (`linxiv_core::service::pdf_ops`) through `route()`.

use linxiv_core::service::db_admin::Db;

use super::testutil::{self, req, state};
use linxiv_core::op::Host;
use linxiv_core::storage;

#[tokio::test]
async fn pdf_path_refuses_a_missing_paper_or_bad_version() {
    #[rustfmt::skip]
    let cases = [
        ("/api/papers/2204.12985/pdf-path", 404, "Paper 2204.12985 not found"),
        ("/api/papers/2204.12985/pdf-path?version=0", 422, "version must be an integer >= 1"),
    ];
    for (path, status, detail) in cases {
        let err = req(&state(), "GET", path, None).await.unwrap_err();
        assert_eq!(
            (err.status, err.detail.as_str()),
            (status, detail),
            "{path}"
        );
    }
}

/// A managed PDF is listed with its size (and `limit` caps the list), then
/// deleted off disk while the paper row survives; an unknown id is 404.
#[tokio::test]
async fn list_then_delete_a_managed_pdf() {
    use linxiv_core::service::paper as svc_paper;
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let conn = storage::open_in_memory().unwrap();
    storage::init_db(&conn).unwrap();
    let st = Host::new(
        Db::held(conn),
        dir.path().to_path_buf(),
        std::env::temp_dir(),
    );
    testutil::save_paper(&st, "arxiv:1");
    let path = dir.path().join(svc_paper::pdf_on_disk_name("arxiv:1", 1));
    std::fs::write(&path, b"%PDF").unwrap();
    st.db
        .with(|conn| svc_paper::mark_pdf_saved(conn, "arxiv:1", &path.to_string_lossy(), 1))
        .unwrap();

    let listed = req(&st, "GET", "/api/pdfs", None).await.unwrap();
    assert_eq!(listed["pdfs"][0]["source_id"], json!("arxiv:1"));
    assert_eq!(listed["pdfs"][0]["size_bytes"], json!(4));
    assert_eq!(
        req(&st, "GET", "/api/pdfs?limit=0", None).await.unwrap(),
        json!({"pdfs": []})
    );
    let located = req(&st, "GET", "/api/papers/arxiv:1/pdf-path", None)
        .await
        .unwrap();
    assert_eq!(located["path"], json!(path));

    assert_eq!(
        req(&st, "DELETE", "/api/pdfs/1", None).await.unwrap(),
        json!({"source_id": "arxiv:1", "deleted": true, "paper_id": "arxiv:1"})
    );
    assert!(!path.exists());
    assert_eq!(
        req(&st, "GET", "/api/pdfs", None).await.unwrap(),
        json!({"pdfs": []})
    );
    assert_eq!(
        req(&st, "DELETE", "/api/pdfs/arxiv:nope", None)
            .await
            .unwrap_err()
            .status,
        404
    );
}
