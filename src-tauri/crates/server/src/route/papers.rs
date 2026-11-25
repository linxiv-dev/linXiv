//! The paper ops (`linxiv_core::service::paper_ops`) through `route()`.

use serde_json::Value;

use linxiv_core::service::paper::{self as svc_paper, PaperRef};

use linxiv_core::models::PaperMetadata;
use linxiv_core::storage;
use serde_json::json;

use crate::route::{route, ApiError, ApiRequest};
use crate::state::AppState;

fn state() -> AppState {
    let conn = storage::open_in_memory().unwrap();
    storage::init_db(&conn).unwrap();
    AppState::from_parts(conn, std::env::temp_dir(), std::env::temp_dir())
}

async fn req(
    st: &AppState,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value, ApiError> {
    route(
        st,
        ApiRequest {
            method: method.into(),
            path: path.into(),
            body,
        },
    )
    .await
}

#[tokio::test]
async fn list_on_empty_db_is_an_empty_array() {
    assert_eq!(
        req(&state(), "GET", "/api/papers", None).await.unwrap(),
        json!([])
    );
}

#[tokio::test]
async fn list_sorts_pages_and_refuses_unknown_sorts() {
    let st = state();
    st.db
        .with(|conn| {
            svc_paper::save_paper_metadata(conn, &meta("arxiv:a", None), None)?;
            svc_paper::save_paper_metadata(conn, &meta("arxiv:b", None), None)
        })
        .unwrap();
    let ids = |v: Value| -> Vec<String> {
        let rows = v.as_array().unwrap().iter();
        rows.map(|p| p["source_id"].as_str().unwrap().to_string())
            .collect()
    };
    let all = req(&st, "GET", "/api/papers?sort=added&dir=asc", None)
        .await
        .unwrap();
    assert_eq!(ids(all), ["arxiv:a", "arxiv:b"]);
    let page = req(&st, "GET", "/api/papers?sort=added&limit=1&offset=1", None)
        .await
        .unwrap();
    assert_eq!(ids(page), ["arxiv:a"]);
    let err = req(&st, "GET", "/api/papers?sort=nope", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn list_non_integer_project_is_422() {
    let err = req(&state(), "GET", "/api/papers?project=abc", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn get_missing_paper_is_404() {
    let err = req(&state(), "GET", "/api/papers/arxiv:nope", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper arxiv:nope not found");
}

#[tokio::test]
async fn delete_missing_paper_is_404() {
    let err = req(&state(), "DELETE", "/api/papers/arxiv:nope", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper arxiv:nope not found");
}

fn meta(source_id: &str, doi: Option<&str>) -> PaperMetadata {
    let mut m: PaperMetadata = serde_json::from_value(json!({
        "source_id": source_id,
        "version": 1,
        "title": "T",
        "authors": ["A"],
        "published": "2024-01-01",
        "summary": "S",
    }))
    .unwrap();
    m.doi = doi.map(String::from);
    m
}

/// The contract the search page's indicator rests on: active ids echo back
/// verbatim, trashed and unknown are absent, an empty list is fine.
#[tokio::test]
async fn saved_reports_active_stored_ids_verbatim() {
    let st = state();
    st.db
        .with(|conn| {
            svc_paper::save_paper_metadata(conn, &meta("arxiv:2204.12985", None), None)?;
            svc_paper::save_paper_metadata(conn, &meta("openalex:W123", None), None)?;
            svc_paper::delete(conn, &PaperRef::source("openalex:W123".to_string()))
        })
        .unwrap();

    // stored -> reported as sent; trashed and never-saved -> absent
    let ids = "arxiv%3A2204.12985,openalex:W123,arxiv:1111.00001";
    let out = req(
        &st,
        "GET",
        &format!("/api/papers/saved?source_ids={ids}"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out, json!({ "saved_source_ids": ["arxiv:2204.12985"] }));

    let empty = req(&st, "GET", "/api/papers/saved?source_ids=", None)
        .await
        .unwrap();
    assert_eq!(empty, json!({ "saved_source_ids": [] }));
}

/// The merge endpoint's three faces: 404 for an unknown duplicate, 409 for
/// a self-merge, and the happy path returning the receipt with the loser
/// gone afterwards. The row-level matrix lives with the service/storage
/// tests; this covers the HTTP mapping.
#[tokio::test]
async fn merge_maps_guards_to_404_409_and_returns_the_receipt() {
    let st = state();
    let winner = meta("arxiv:W", Some("10.1/x"));
    let loser = meta("local:L", Some("10.1/x"));
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &winner, None))
        .unwrap();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &loser, None))
        .unwrap();
    let sfk_of = |sid: &str| -> i64 {
        st.db
            .with(|conn| svc_paper::resolve_source_fk(conn, sid))
            .unwrap()
    };
    let (w, l) = (sfk_of("arxiv:W"), sfk_of("local:L"));

    let err = req(
        &st,
        "POST",
        &format!("/api/papers/sfk/{w}/merge"),
        Some(json!({ "loser": 9999 })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);

    let err = req(
        &st,
        "POST",
        &format!("/api/papers/sfk/{w}/merge"),
        Some(json!({ "loser": w })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 409, "self-merge must 409: {}", err.detail);

    let receipt = req(
        &st,
        "POST",
        &format!("/api/papers/sfk/{w}/merge"),
        Some(json!({ "loser": l })),
    )
    .await
    .unwrap();
    assert_eq!(receipt["winner_source_id"], "arxiv:W");
    assert_eq!(receipt["merged_source_id"], "local:L");
    assert_eq!(receipt["versions_collapsed"], 1);

    // The duplicate root is gone from every read surface.
    let err = req(&st, "GET", &format!("/api/papers/sfk/{l}"), None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    // And no DOI twin is suggested any more.
    let cands = req(
        &st,
        "GET",
        &format!("/api/papers/sfk/{w}/doi-candidates"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(cands["candidates"], json!([]));
}

/// The guards that run BEFORE any network call, so they are the testable part
/// of the arm: unknown paper, and a paper with no arXiv source to fetch. The
/// happy path needs a real arXiv fetch — `source_get` rewrites any host to
/// `export.arxiv.org`, so no loopback mock can stand in for it.
#[tokio::test]
async fn fetch_full_text_rejects_before_reaching_the_network() {
    let st = state();
    let err = req(&st, "POST", "/api/papers/arxiv:nope/full-text", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper arxiv:nope not found");

    // An arXiv paper saved without a `/pdf/` URL → refused as unfetchable.
    let mut no_url = meta("arxiv:2", None);
    no_url.source = Some("arxiv".into());
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &no_url, None))
        .unwrap();
    let err = req(&st, "POST", "/api/papers/arxiv:2/full-text", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 400, "got {} / {}", err.status, err.detail);
    assert!(
        err.detail.contains("no arXiv PDF URL"),
        "unexpected detail: {}",
        err.detail
    );

    // A non-arXiv paper is refused on its source_id namespace, and the
    // message names the paper rather than leaving a blank. The PROVIDER
    // column is deliberately not consulted — it arrives blank on some
    // import paths and defaults to 'arxiv' for pre-migration rows.
    let mut crossref = meta("doi:10.1/z", None);
    crossref.source = Some("crossref".into());
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &crossref, None))
        .unwrap();
    let err = req(&st, "POST", "/api/papers/doi:10.1%2Fz/full-text", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);
    assert!(
        err.detail.contains("doi:10.1/z is not from there"),
        "unexpected detail: {}",
        err.detail
    );
}

/// An already-indexed paper short-circuits instead of re-fetching; `force`
/// is what gets past it.
#[tokio::test]
async fn fetch_full_text_skips_an_already_indexed_paper() {
    let st = state();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("arxiv:3", None), None))
        .unwrap();
    st.db
        .with(|conn| svc_paper::set_full_text(conn, "arxiv:3", 1, "already here"))
        .unwrap();
    let out = req(&st, "POST", "/api/papers/arxiv:3/full-text", None)
        .await
        .unwrap();
    assert_eq!(out["indexed"], json!(false));

    // With force=true the skip no longer applies, so it falls through to the
    // unfetchable-URL refusal rather than returning `indexed: false`.
    let err = req(
        &st,
        "POST",
        "/api/papers/arxiv:3/full-text",
        Some(json!({ "force": true })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 400);
}

/// `full_text` is the FTS payload, not a display field — once indexed it is
/// the whole TeX body (up to 16 MiB).
#[tokio::test]
async fn paper_responses_omit_the_indexed_full_text() {
    let st = state();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("arxiv:4", None), None))
        .unwrap();
    st.db
        .with(|conn| svc_paper::set_full_text(conn, "arxiv:4", 1, "the whole tex body"))
        .unwrap();

    let one = req(&st, "GET", "/api/papers/arxiv:4", None).await.unwrap();
    assert!(one.get("full_text").is_none(), "leaked full_text: {one}");
    assert_eq!(one["downloaded_source"], json!(true));

    let listed = req(&st, "GET", "/api/papers", None).await.unwrap();
    assert!(
        listed["papers"][0].get("full_text").is_none(),
        "leaked full_text: {listed}"
    );

    let searched = req(&st, "GET", "/api/papers/search?q=whole%20tex%20body", None)
        .await
        .unwrap();
    assert!(
        searched[0].get("full_text").is_none(),
        "leaked full_text: {searched}"
    );
    assert_eq!(searched[0]["downloaded_source"], json!(true));
}

/// Replay hunks against `from` the way a client would: copy up to `pos`,
/// skip `delete_len` chars, append `insert` (all char-counted).
fn apply_hunks(from: &str, hunks: &Value) -> String {
    let chars: Vec<char> = from.chars().collect();
    let mut out = String::new();
    let mut cursor = 0usize;
    for h in hunks.as_array().unwrap() {
        let pos = h["pos"].as_u64().unwrap() as usize;
        assert!(pos >= cursor, "hunks must ascend: {hunks}");
        out.extend(&chars[cursor..pos]);
        cursor = pos + h["delete_len"].as_u64().unwrap() as usize;
        out.push_str(h["insert"].as_str().unwrap());
    }
    out.extend(&chars[cursor..]);
    out
}

/// The endpoint's contract: replaying the hunks over the `from` body
/// reproduces the `to` body exactly — including multibyte text, since
/// offsets count chars — and the reverse diff works from the same store.
#[tokio::test]
async fn full_text_diff_hunks_replay_from_into_to() {
    let st = state();
    let v1 = "intro\nthe naïve λ-calculus section\nconclusion";
    let v2 = "intro\nthe typed λ-calculus section, revised\nconclusion";
    st.db
        .with(|conn| {
            svc_paper::save_paper_metadata(conn, &meta("arxiv:9", None), None)?;
            let mut m2 = meta("arxiv:9", None);
            m2.version = 2;
            svc_paper::save_paper_metadata(conn, &m2, None)?;
            svc_paper::set_full_text(conn, "arxiv:9", 1, v1)?;
            svc_paper::set_full_text(conn, "arxiv:9", 2, v2)
        })
        .unwrap();

    let out = req(
        &st,
        "GET",
        "/api/papers/arxiv:9/full-text-diff?from=1&to=2",
        None,
    )
    .await
    .unwrap();
    assert_eq!(out["from_version"], json!(1));
    assert_eq!(out["to_version"], json!(2));
    assert!(!out["hunks"].as_array().unwrap().is_empty());
    assert_eq!(apply_hunks(v1, &out["hunks"]), v2);

    let back = req(
        &st,
        "GET",
        "/api/papers/arxiv:9/full-text-diff?from=2&to=1",
        None,
    )
    .await
    .unwrap();
    assert_eq!(apply_hunks(v2, &back["hunks"]), v1);

    // Identical bodies (stored twice) diff to no hunks — not an error.
    st.db
        .with(|conn| svc_paper::set_full_text(conn, "arxiv:9", 2, v1))
        .unwrap();
    let same = req(
        &st,
        "GET",
        "/api/papers/arxiv:9/full-text-diff?from=1&to=2",
        None,
    )
    .await
    .unwrap();
    assert_eq!(same["hunks"], json!([]));
}

/// The guards: bad/equal version params are 422s; a version without stored
/// text (never fetched, empty extract, or unknown paper) is a typed 404.
#[tokio::test]
async fn full_text_diff_rejects_bad_params_and_missing_text() {
    let st = state();
    st.db
        .with(|conn| {
            svc_paper::save_paper_metadata(conn, &meta("arxiv:10", None), None)?;
            svc_paper::set_full_text(conn, "arxiv:10", 1, "only body")
        })
        .unwrap();
    let diff = |q: &str| format!("/api/papers/arxiv:10/full-text-diff?{q}");

    for q in [
        "from=1",
        "to=1",
        "from=0&to=1",
        "from=1&to=x",
        "from=1&to=1",
    ] {
        let err = req(&st, "GET", &diff(q), None).await.unwrap_err();
        assert_eq!(err.status, 422, "query {q:?}: {}", err.detail);
    }
    // v2 exists in no form at all — same 404 as an empty-text version.
    let err = req(&st, "GET", &diff("from=1&to=2"), None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "No stored full text for arxiv:10 v2");

    let err = req(
        &st,
        "GET",
        "/api/papers/arxiv:nope/full-text-diff?from=1&to=2",
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
}

#[tokio::test]
async fn doi_candidates_missing_paper_is_404() {
    let err = req(&state(), "GET", "/api/papers/sfk/999/doi-candidates", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper 999 not found");
}

#[tokio::test]
async fn doi_candidates_matches_same_doi_across_sources() {
    let st = state();
    let (arxiv_sid, _) = st
        .db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("arxiv:1", Some("10.1/x")), None))
        .unwrap();
    let (openalex_sid, _) = st
        .db
        .with(|conn| {
            svc_paper::save_paper_metadata(conn, &meta("openalex:W1", Some("10.1/x")), None)
        })
        .unwrap();
    let arxiv_fk = st
        .db
        .with(|conn| svc_paper::ensure_paper_root(conn, &arxiv_sid))
        .unwrap();
    st.db
        .with(|conn| svc_paper::ensure_paper_root(conn, &openalex_sid))
        .unwrap();

    let body = req(
        &st,
        "GET",
        &format!("/api/papers/sfk/{arxiv_fk}/doi-candidates"),
        None,
    )
    .await
    .unwrap();
    let candidates = body["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0]["source_id"], "openalex:W1");
}

#[tokio::test]
async fn versions_missing_is_404() {
    let err = req(&state(), "GET", "/api/papers/sfk/999/versions", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper 999 not found");
}

#[tokio::test]
async fn versions_lists_scalars_oldest_first() {
    let st = state();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("arxiv:2204.00001", None), None))
        .unwrap();
    let v2: PaperMetadata = serde_json::from_value(json!({
        "source_id": "arxiv:2204.00001",
        "version": 2,
        "title": "T",
        "authors": ["A"],
        "published": "2024-02-02",
        "summary": "S",
    }))
    .unwrap();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &v2, None))
        .unwrap();
    let fk = st
        .db
        .with(|conn| svc_paper::ensure_paper_root(conn, "arxiv:2204.00001"))
        .unwrap();

    let body = req(&st, "GET", &format!("/api/papers/sfk/{fk}/versions"), None)
        .await
        .unwrap();
    assert_eq!(
        body,
        json!({
            "source_id": "arxiv:2204.00001",
            "latest_version": 2,
            "versions": [
                {"version": 1, "published": "2024-01-01", "updated": null, "has_pdf": false},
                {"version": 2, "published": "2024-02-02", "updated": null, "has_pdf": false},
            ]
        })
    );
}

#[tokio::test]
async fn by_sfk_missing_is_404_both_branches() {
    let st = state();
    assert_eq!(
        req(&st, "GET", "/api/papers/sfk/999", None)
            .await
            .unwrap_err()
            .detail,
        "Paper 999 not found"
    );
    // version branch: unknown sfk is the typed miss (source_id resolves to None).
    assert_eq!(
        req(&st, "GET", "/api/papers/sfk/999?version=2", None)
            .await
            .unwrap_err()
            .detail,
        "Paper 999 not found"
    );
}

#[tokio::test]
async fn a_non_numeric_sfk_resolves_as_a_source_id() {
    let err = req(&state(), "GET", "/api/papers/sfk/abc/versions", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
}

#[tokio::test]
async fn paper_versions_aggregates_every_stored_version() {
    let st = state();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("arxiv:2204.00002", None), None))
        .unwrap();
    let all = req(&st, "GET", "/api/papers/2204.00002/versions", None)
        .await
        .unwrap();
    assert_eq!(all["source_id"], "arxiv:2204.00002");
    assert_eq!(all["versions"].as_array().unwrap().len(), 1);
    let err = req(&st, "GET", "/api/papers/arxiv:nope/versions", None)
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.detail.as_str()),
        (404, "Paper arxiv:nope not found")
    );
}

#[tokio::test]
async fn set_text_indexes_a_local_file() {
    let st = state();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("doi:10.1/x", None), None))
        .unwrap();
    let file = std::env::temp_dir().join(format!("linxiv-set-text-{}.txt", std::process::id()));
    std::fs::write(&file, "a quasinormal body").unwrap();
    let body = json!({ "file": file.to_str().unwrap() });
    let out = req(&st, "PUT", "/api/papers/doi:10.1%2Fx/full-text", Some(body)).await;
    std::fs::remove_file(&file).unwrap();
    let out = out.unwrap();
    assert_eq!(
        (out["indexed"].clone(), out["chars"].clone()),
        (json!(true), json!(18))
    );
    let hits = req(&st, "GET", "/api/papers/search?q=quasinormal", None)
        .await
        .unwrap();
    assert_eq!(hits[0]["source_id"], "doi:10.1/x");
    let blank = json!({ "file": "/nonexistent/linxiv" });
    let err = req(
        &st,
        "PUT",
        "/api/papers/doi:10.1%2Fx/full-text",
        Some(blank),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn search_short_query_is_422() {
    let err = req(&state(), "GET", "/api/papers/search?q=ab", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
    assert_eq!(
        err.detail,
        "Query must contain at least 3 non-whitespace characters"
    );
}

#[tokio::test]
async fn search_whitespace_only_query_is_422() {
    // q is trimmed before the length check.
    let err = req(&state(), "GET", "/api/papers/search?q=%20%20a%20%20", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}

/// FTS5 reads `-` as column-filter syntax, so a hyphenated query raised and
/// surfaced as an empty result set. Pinned at the HTTP boundary too, since
/// this is the path the GUI search box takes.
#[tokio::test]
async fn search_matches_a_hyphenated_query() {
    let st = state();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("arxiv:5", None), None))
        .unwrap();
    st.db
        .with(|conn| {
            svc_paper::set_full_text(conn, "arxiv:5", 1, "an encoder-decoder, state-of-the-art")
        })
        .unwrap();

    for q in ["encoder-decoder", "state-of-the-art", "encoder decoder"] {
        let out = req(&st, "GET", &format!("/api/papers/search?q={q}"), None)
            .await
            .unwrap();
        assert_eq!(out[0]["source_id"], json!("arxiv:5"), "query {q:?}");
    }
}

/// Adversarial FTS5 syntax: unterminated quote, dangling operators.
#[tokio::test]
async fn search_adversarial_queries_do_not_error() {
    let st = state();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("arxiv:6", None), None))
        .unwrap();
    st.db
        .with(|conn| svc_paper::set_full_text(conn, "arxiv:6", 1, "an abc term"))
        .unwrap();

    // %22abc decodes to `"abc` (unterminated quote): still finds the seeded paper.
    let out = req(&st, "GET", "/api/papers/search?q=%22abc", None)
        .await
        .unwrap();
    assert_eq!(out[0]["source_id"], json!("arxiv:6"));

    // AND%20OR decodes to `AND OR` (dangling operators, nothing searchable):
    // succeeds with an empty result rather than erroring.
    let out = req(&st, "GET", "/api/papers/search?q=AND%20OR", None)
        .await
        .unwrap();
    assert_eq!(out, json!([]));
}

#[tokio::test]
async fn search_empty_db_is_an_empty_array() {
    assert_eq!(
        req(&state(), "GET", "/api/papers/search?q=manifold", None)
            .await
            .unwrap(),
        json!([])
    );
}

#[tokio::test]
async fn repair_missing_paper_is_404() {
    let body = json!({"title":"T","authors":["A"],"published":"2024-01-01","summary":"s"});
    let err = req(&state(), "PUT", "/api/papers/sfk/999", Some(body))
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.detail, "Paper 999 not found");
}

#[tokio::test]
async fn repair_bad_date_is_422() {
    let st = state();
    // The date is parsed after the existence check, so the paper must exist
    // to reach it — an absent one answers 404 first (repair_missing_paper_is_404).
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("arxiv:8", None), None))
        .unwrap();
    let fk = st
        .db
        .with(|conn| svc_paper::ensure_paper_root(conn, "arxiv:8"))
        .unwrap();

    let body = json!({"title":"T","authors":["A"],"published":"not-a-date","summary":"s"});
    let err = req(&st, "PUT", &format!("/api/papers/sfk/{fk}"), Some(body))
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn repair_validators_reject_blank_title_empty_authors_and_empty_doi() {
    let st = state();
    // svc_paper::repair_paper validates, so the paper must exist to reach it.
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta("arxiv:7", None), None))
        .unwrap();
    let fk = st
        .db
        .with(|conn| svc_paper::ensure_paper_root(conn, "arxiv:7"))
        .unwrap();
    let path = format!("/api/papers/sfk/{fk}");

    let blank_title = json!({"title":"   ","authors":["A"],"published":"2024-01-01"});
    assert_eq!(
        req(&st, "PUT", &path, Some(blank_title))
            .await
            .unwrap_err()
            .status,
        422
    );
    let no_authors = json!({"title":"T","authors":["  ",""],"published":"2024-01-01"});
    assert_eq!(
        req(&st, "PUT", &path, Some(no_authors))
            .await
            .unwrap_err()
            .status,
        422
    );
    let empty_doi = json!({"title":"T","authors":["A"],"published":"2024-01-01","doi":""});
    assert_eq!(
        req(&st, "PUT", &path, Some(empty_doi))
            .await
            .unwrap_err()
            .status,
        422
    );
}

#[tokio::test]
async fn by_sfk_invalid_version_is_422() {
    let st = state();
    assert_eq!(
        req(&st, "GET", "/api/papers/sfk/1?version=abc", None)
            .await
            .unwrap_err()
            .status,
        422
    );
    assert_eq!(
        req(&st, "GET", "/api/papers/sfk/1?version=0", None)
            .await
            .unwrap_err()
            .status,
        422
    );
}

#[tokio::test]
async fn remove_from_projects_unknown_paper_is_404() {
    let err = req(&state(), "DELETE", "/api/papers/sfk/999/projects", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
}

/// The backlog is every active arXiv paper with a `/pdf/` url and no TeX yet;
/// `limit` trims the returned ids, not `pending`.
#[tokio::test]
async fn full_text_pending_limit_trims_candidates_not_pending() {
    let st = state();
    for sid in ["arxiv:p1", "arxiv:p2"] {
        let mut m = meta(sid, None);
        m.source = Some("arxiv".into());
        m.url = Some(format!("http://arxiv.org/pdf/{sid}v1"));
        st.db
            .with(|conn| svc_paper::save_paper_metadata(conn, &m, None))
            .unwrap();
    }
    for (query, listed) in [("", 2), ("?limit=1", 1)] {
        let path = format!("/api/papers/full-text-pending{query}");
        let v = req(&st, "GET", &path, None).await.unwrap();
        assert_eq!(v["pending"], json!(2));
        assert_eq!(v["candidates"].as_array().unwrap().len(), listed);
    }
}

/// Empty stays `[]`; a broken index is a 500, never read as "no match".
#[tokio::test]
async fn search_tells_an_empty_result_from_a_broken_index() {
    let st = state();
    let path = "/api/papers/search?q=zymurgy";
    assert_eq!(req(&st, "GET", path, None).await.unwrap(), json!([]));
    st.db
        .with(|conn| conn.execute_batch("DROP TABLE papers_fts;"))
        .unwrap();
    let err = req(&st, "GET", path, None).await.unwrap_err();
    assert_eq!(err.status, 500);
    assert!(err.detail.contains("papers_fts"), "{}", err.detail);
}
