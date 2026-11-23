//! The source ops (`linxiv_core::service::source_ops`) through `route()`.

use serde_json::{json, Value};

use linxiv_core::models::{PaperMetadata, SearchResultOut};
use linxiv_core::storage;

use crate::route::{route, ApiError, ApiRequest};
use crate::state::AppState;

fn state() -> AppState {
    let conn = storage::open_in_memory().unwrap();
    storage::init_db(&conn).unwrap();
    AppState::from_parts(conn, std::env::temp_dir(), std::env::temp_dir())
}

async fn req(method: &str, path: &str, body: Option<Value>) -> Result<Value, ApiError> {
    let req = ApiRequest {
        method: method.into(),
        path: path.into(),
        body,
    };
    route(&state(), req).await
}

/// Build a synthetic PaperMetadata through serde.
fn meta(published: &str, url: Value, category: Value) -> PaperMetadata {
    serde_json::from_value(json!({
        "source_id": "arxiv:2204.12985",
        "version": 2,
        "title": "T",
        "authors": ["A", "B"],
        "published": published,
        "summary": "S",
        "category": category,
        "url": url,
    }))
    .unwrap()
}

#[test]
fn to_search_result_strips_namespace_and_renames_fields() {
    let v = SearchResultOut::from(meta("2024-01-15", json!("http://x"), json!("cs.LG")));
    // Exact wire shape + key order (SearchResultOut field order is the contract).
    assert_eq!(
        serde_json::to_string(&v).unwrap(),
        r#"{"source_id":"2204.12985","version":2,"title":"T","summary":"S","authors":["A","B"],"published":"2024-01-15","paper_url":"http://x","primary_category":"cs.LG","entry_id":"arxiv:2204.12985"}"#
    );
}

#[test]
fn to_search_result_blanks_date_min_and_defaults_nulls() {
    let v = serde_json::to_value(SearchResultOut::from(meta(
        "0001-01-01",
        Value::Null,
        Value::Null,
    )))
    .unwrap();
    assert_eq!(v["published"], json!(""));
    assert_eq!(v["paper_url"], json!(""));
    assert_eq!(v["primary_category"], json!(""));
    assert_eq!(v["entry_id"], json!("arxiv:2204.12985"));
}

#[tokio::test]
async fn bad_search_input_is_422_before_any_network() {
    for path in [
        "/api/sources/arxiv/search?query=",
        "/api/sources/openalex/search?query=%20",
        // the old path, an alias
        "/api/crossref/search?query=",
        // 0, >100, and a negative (which would wrap to a huge u32).
        "/api/arxiv/search?query=abc&max_results=0",
        "/api/arxiv/search?query=abc&max_results=200",
        "/api/arxiv/search?query=abc&max_results=-1",
        "/api/crossref/search?query=abc&max_results=0",
        // `citations` is not an arxiv sort.
        "/api/sources/arxiv/search?query=abc&sort=citations",
        "/api/sources/nowhere/search?query=abc",
    ] {
        let err = req("GET", path, None).await.unwrap_err();
        assert_eq!(err.status, 422, "{path}");
    }
}

#[tokio::test]
async fn bad_fetch_and_doi_input_is_422_before_any_network() {
    for (method, path, body) in [
        (
            "POST",
            "/api/sources/arxiv/fetch",
            Some(json!({ "source_id": "" })),
        ),
        (
            "POST",
            "/api/openalex/fetch",
            Some(json!({ "source_id": " " })),
        ),
        (
            "POST",
            "/api/arxiv/fetch",
            Some(json!({ "source_id": "nope" })),
        ),
        ("GET", "/api/doi/resolve?doi=", None),
        ("POST", "/api/doi/save", Some(json!({ "doi": "" }))),
    ] {
        let err = req(method, path, body).await.unwrap_err();
        assert_eq!(err.status, 422, "{method} {path}");
    }
}

#[tokio::test]
async fn source_list_says_what_each_can_do() {
    let v = req("GET", "/api/sources", None).await.unwrap();
    let arxiv = &v[0];
    assert_eq!(arxiv["name"], "arxiv");
    assert_eq!(arxiv["default"], true);
    for can in ["versions", "full_text", "pdfs"] {
        assert_eq!(
            (&arxiv[can], &v[1][can]),
            (&json!(true), &json!(false)),
            "{can}"
        );
    }
    assert_eq!(arxiv["search"]["sorts"][3]["value"], "lastUpdated");
    assert_eq!(arxiv["search"]["syntax"]["fields"][1]["text"], "ti:");
    assert_eq!(v[1]["search"]["syntax"], Value::Null);
}
