//! The import, export, upload and ref ops (`linxiv_core::service::{import_ops, refs}`)
//! through `route()`.

use base64::Engine;
use linxiv_core::service::db_admin::Db;
use serde_json::{json, Value};

use crate::route::testutil::{req, state};
use crate::route::{route_remote, ApiError, ApiRequest};
use linxiv_core::models::PaperMetadata;
use linxiv_core::op::Host;
use linxiv_core::service::paper::{self as svc_paper, pdf_on_disk_name};
use linxiv_core::storage;

async fn post(st: &Host, path: &str, body: Value) -> Result<Value, ApiError> {
    req(st, "POST", path, Some(body)).await
}

fn b64(bytes: &[u8]) -> String {
    linxiv_core::op::BASE64.encode(bytes)
}

/// Synthetic PaperMetadata via serde (the app crate has no chrono dep).
fn meta(source_id: &str) -> PaperMetadata {
    serde_json::from_value(json!({
        "source_id": source_id,
        "version": 1,
        "title": "T",
        "authors": ["A"],
        "published": "2024-01-01",
        "summary": "S",
    }))
    .unwrap()
}

fn save(st: &Host, source_id: &str) -> String {
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta(source_id), None))
        .unwrap()
        .0
}

#[tokio::test]
async fn attach_non_pdf_is_400() {
    let st = state();
    // A paper must exist (the 404 check precedes the magic-byte check).
    let sid = save(&st, "arxiv:2204.99999");
    let body = json!({ "file_b64": b64(b"not a pdf") });
    let err = req(&st, "PUT", &format!("/api/papers/{sid}/pdf"), Some(body))
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);
    assert_eq!(err.detail, "Not a valid PDF");
}

/// Regression: pdf_dir may not exist yet on a fresh install (nothing creates
/// it at startup); attach must create it, not 500 with os error 2.
#[tokio::test]
async fn attach_creates_missing_pdf_dir() {
    let dir = tempfile::tempdir().unwrap();
    let pdf_dir = dir.path().join("pdfs");
    let conn = storage::open_in_memory().unwrap();
    storage::init_db(&conn).unwrap();
    let st = Host::new(Db::held(conn), pdf_dir.clone(), std::env::temp_dir());
    let sid = save(&st, "arxiv:2204.99998");
    let body = json!({ "file_b64": b64(b"%PDF-1.4 test") });
    let ok = req(&st, "PUT", &format!("/api/papers/{sid}/pdf"), Some(body))
        .await
        .unwrap();
    assert_eq!(ok, json!({ "ok": true }));
    assert!(pdf_dir
        .join(pdf_on_disk_name("arxiv:2204.99998", 1))
        .is_file());
}

#[tokio::test]
async fn attach_missing_paper_is_404() {
    let body = json!({ "file_b64": b64(b"%PDF-1.4\n") });
    let err = req(&state(), "PUT", "/api/papers/arxiv:ghost/pdf", Some(body))
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper arxiv:ghost not found");
}

#[tokio::test]
async fn import_pdf_non_pdf_is_400() {
    let err = post(
        &state(),
        "/api/papers/import/pdf",
        json!({ "file_b64": b64(b"hello") }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 400);
    assert_eq!(err.detail, "File does not appear to be a valid PDF");
}

#[tokio::test]
async fn import_bibtex_one_entry_saves_one() {
    let bib = b"@article{k, title={A Title}, author={Ada Lovelace}, year={1843}}";
    let out = post(
        &state(),
        "/api/papers/import/bibtex",
        json!({ "file_b64": b64(bib) }),
    )
    .await
    .unwrap();
    assert_eq!(out["saved_count"], json!(1));
    assert_eq!(out["source_ids"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn import_bibtex_unknown_project_is_404() {
    let bib = b"@article{k, title={T}, author={A}, year={2020}}";
    let err = post(
        &state(),
        "/api/papers/import/bibtex",
        json!({ "file_b64": b64(bib), "project_id": 9999 }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Project 9999 not found");
}

#[tokio::test]
async fn bad_base64_is_400() {
    let err = post(
        &state(),
        "/api/papers/import/bibtex",
        json!({ "file_b64": "!!! not valid base64 !!!" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 400);
}

/// A remote peer may upload bytes but never name a file on the server.
#[tokio::test]
async fn remote_callers_cannot_send_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let bib = dir.path().join("x.bib");
    std::fs::write(&bib, "@article{k, title={T}, author={A}, year={2020}}").unwrap();
    let st = state();
    let call = |body| ApiRequest {
        method: "POST".into(),
        path: "/api/papers/import/bibtex".into(),
        body: Some(body),
    };
    let err = route_remote(&st, call(json!({ "path": bib })))
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);
    assert!(err.detail.contains("file_b64"), "{}", err.detail);
    // The local door reads the same path.
    let out = post(&st, "/api/papers/import/bibtex", json!({ "path": bib }))
        .await
        .unwrap();
    assert_eq!(out["saved_count"], json!(1));
}

#[tokio::test]
async fn recognize_classifies_without_network() {
    let st = state();
    for (input, want) in [
        (
            "https://arxiv.org/pdf/2204.12985v4.pdf",
            json!({ "kind": "arxiv_id", "value": "2204.12985v4" }),
        ),
        (
            "https://doi.org/10.1000/xyz",
            json!({ "kind": "doi", "value": "10.1000/xyz" }),
        ),
        (
            "https://example.com/foo.pdf",
            json!({ "kind": "direct_pdf_url", "value": "https://example.com/foo.pdf" }),
        ),
        ("gibberish", json!({ "kind": "unrecognized" })),
    ] {
        let path = format!("/api/papers/import/recognize?input={input}");
        assert_eq!(req(&st, "GET", &path, None).await.unwrap(), want, "{input}");
    }
}

#[tokio::test]
async fn import_pdf_url_rejects_empty_and_private_urls_offline() {
    let st = state();
    let err = post(&st, "/api/papers/import/pdf-url", json!({ "url": "  " }))
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
    // The SSRF guard vetoes an IP-literal private host before any request.
    let err = post(
        &st,
        "/api/papers/import/pdf-url",
        json!({ "url": "http://169.254.169.254/x.pdf" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422, "{}", err.detail);
    assert!(err.detail.contains("disallowed"), "{}", err.detail);
}

#[tokio::test]
async fn import_pdf_url_unknown_project_fails_before_fetch() {
    // A bad project_id must 404 without touching the network (private-host
    // URL would otherwise be vetoed with a different error).
    let err = post(
        &state(),
        "/api/papers/import/pdf-url",
        json!({ "url": "http://127.0.0.1/x.pdf", "project_id": 9999 }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Project 9999 not found");
    // An empty url is refused before the project is looked at.
    let body = json!({ "url": " ", "project_id": 9999 });
    let err = post(&state(), "/api/papers/import/pdf-url", body).await;
    assert_eq!(err.unwrap_err().detail, "url must not be empty");
}

#[tokio::test]
async fn import_preview_bad_archive_is_400() {
    // Valid base64, but the bytes are not a .lxproj zip.
    let err = post(
        &state(),
        "/api/projects/import",
        json!({ "file_b64": b64(b"not a zip"), "preview": true }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 400);
}

#[tokio::test]
async fn import_bad_on_conflict_is_422() {
    let err = post(
        &state(),
        "/api/projects/import",
        json!({ "file_b64": b64(b"x"), "on_conflict": "replace" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
}

/// Export writes the archive, then preview and import read it back.
#[tokio::test]
async fn export_then_import_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let st = state();
    let p = post(&st, "/api/projects", json!({ "name": "Round" }))
        .await
        .unwrap();
    let pid = p["id"].as_i64().unwrap();
    let dest = dir.path().join("out");
    let out = post(
        &st,
        &format!("/api/projects/{pid}/export"),
        json!({ "dest_path": dest }),
    )
    .await
    .unwrap();
    assert_eq!(out["project_id"], json!(pid));
    let written = std::path::PathBuf::from(out["path"].as_str().unwrap());
    assert_eq!(written, dest.with_extension("lxproj"));
    let file_b64 = b64(&std::fs::read(&written).unwrap());
    let prev = post(
        &st,
        "/api/projects/import",
        json!({ "file_b64": file_b64, "preview": true }),
    )
    .await
    .unwrap();
    assert_eq!(prev["project_name"], json!("Round"));
    let imported = post(&st, "/api/projects/import", json!({ "path": written }))
        .await
        .unwrap();
    assert!(imported["project_id"].is_i64(), "{imported}");
}

#[tokio::test]
async fn text_exports_add_the_default_extension() {
    let dir = tempfile::tempdir().unwrap();
    let st = state();
    let p = post(&st, "/api/projects", json!({ "name": "P" }))
        .await
        .unwrap();
    let pid = p["id"].as_i64().unwrap();
    for (fmt, ext) in [("bibtex", "bib"), ("obsidian", "md"), ("zotero", "json")] {
        let dest = dir.path().join(fmt);
        let out = post(
            &st,
            &format!("/api/projects/{pid}/export/{fmt}"),
            json!({ "dest_path": dest }),
        )
        .await
        .unwrap();
        assert_eq!(out["path"], json!(dest.with_extension(ext)), "{fmt}");
        assert!(dest.with_extension(ext).is_file(), "{fmt}");
    }
    let err = post(
        &st,
        "/api/projects/999/export/bibtex",
        json!({ "dest_path": dir.path().join("x") }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
}

/// `paper ref` mints a handle; `ref resolve` reports each input in order.
#[tokio::test]
async fn refs_resolve_each_input_in_order() {
    let st = state();
    save(&st, "arxiv:A");
    let handle = req(&st, "GET", "/api/papers/arxiv:A/ref", None)
        .await
        .unwrap();
    let r = handle["ref"].as_str().unwrap();
    assert!(
        r.starts_with("linxiv://paper/") && r.ends_with("?v=1"),
        "{r}"
    );
    let path = format!(
        "/api/refs/resolve?refs={},junk",
        r.replace('?', "%3F").replace('=', "%3D")
    );
    let out = req(&st, "GET", &path, None).await.unwrap();
    assert_eq!(out[0]["status"], "current");
    assert_eq!(out[0]["source_id"], "arxiv:A");
    assert_eq!(out[1]["status"], "malformed");
    assert_eq!(out[1]["ref"], "junk");
}
