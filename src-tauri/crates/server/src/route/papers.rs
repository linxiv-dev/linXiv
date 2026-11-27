//! The paper ops (`linxiv_core::service::paper_ops`) through `route()`.

use serde_json::{json, Value};

use linxiv_core::models::PaperMetadata;
use linxiv_core::service::paper::{self as svc_paper, PaperRef};

use super::testutil::{self, req, state};
use linxiv_core::op::Host;

#[tokio::test]
async fn list_sorts_pages_and_refuses_unknown_sorts() {
    let st = state();
    assert_eq!(
        req(&st, "GET", "/api/papers", None).await.unwrap(),
        json!([])
    );
    save(&st, &meta("arxiv:a", None));
    save(&st, &meta("arxiv:b", None));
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
}

#[tokio::test]
async fn bad_list_params_answer_422() {
    #[rustfmt::skip]
    let paths = [
        "/api/papers?sort=nope",
        "/api/papers?project=abc",
        "/api/papers/sfk/1?version=abc",
        "/api/papers/sfk/1?version=0",
    ];
    for path in paths {
        let err = req(&state(), "GET", path, None).await.unwrap_err();
        assert_eq!(err.status, 422, "{path}");
    }
}

#[tokio::test]
async fn get_and_delete_miss_a_missing_paper_with_404() {
    for method in ["GET", "DELETE"] {
        let err = req(&state(), method, "/api/papers/arxiv:nope", None)
            .await
            .unwrap_err();
        assert_eq!(
            (err.status, err.detail.as_str()),
            (404, "Paper arxiv:nope not found"),
            "{method}"
        );
    }
}

fn save(st: &Host, m: &PaperMetadata) -> (String, i64) {
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, m, None))
        .unwrap()
}

fn full_text(st: &Host, source_id: &str, version: i64, text: &str) {
    st.db
        .with(|conn| svc_paper::set_full_text(conn, source_id, version, text))
        .unwrap()
}

fn root(st: &Host, source_id: &str) -> i64 {
    st.db
        .with(|conn| svc_paper::ensure_paper_root(conn, source_id))
        .unwrap()
}

fn meta(source_id: &str, doi: Option<&str>) -> PaperMetadata {
    let mut m = testutil::paper_meta(source_id);
    m.doi = doi.map(String::from);
    m
}

/// The contract the search page's indicator rests on: active ids echo back
/// verbatim, trashed and unknown are absent, an empty list is fine.
#[tokio::test]
async fn saved_reports_active_stored_ids_verbatim() {
    let st = state();
    save(&st, &meta("arxiv:2204.12985", None));
    save(&st, &meta("openalex:W123", None));
    st.db
        .with(|conn| svc_paper::delete(conn, &PaperRef::source("openalex:W123".to_string())))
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

/// Merge maps an unknown duplicate to 404, a self-merge to 409, and
/// otherwise returns the receipt with the loser gone.
#[tokio::test]
async fn merge_maps_guards_to_404_409_and_returns_the_receipt() {
    let st = state();
    let winner = meta("arxiv:W", Some("10.1/x"));
    let loser = meta("local:L", Some("10.1/x"));
    save(&st, &winner);
    save(&st, &loser);
    let (w, l) = (root(&st, "arxiv:W"), root(&st, "local:L"));

    let path = format!("/api/papers/sfk/{w}/merge");
    let merge = |loser: i64| req(&st, "POST", &path, Some(json!({ "loser": loser })));

    let err = merge(9999).await.unwrap_err();
    assert_eq!(err.status, 404);

    let err = merge(w).await.unwrap_err();
    assert_eq!(err.status, 409, "self-merge must 409: {}", err.detail);

    let receipt = merge(l).await.unwrap();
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

/// The guards that run before any network call. The happy path needs a real
/// arXiv fetch: `source_get` rewrites any host to `export.arxiv.org`.
#[tokio::test]
async fn fetch_full_text_checks_guards_before_the_network() {
    let st = state();
    let err = req(&st, "POST", "/api/papers/arxiv:nope/full-text", None)
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.detail.as_str()),
        (404, "Paper arxiv:nope not found")
    );

    // An arXiv paper saved without a `/pdf/` URL → refused as unfetchable.
    let mut no_url = meta("arxiv:2", None);
    no_url.source = Some("arxiv".into());
    save(&st, &no_url);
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
    save(&st, &crossref);
    let err = req(&st, "POST", "/api/papers/doi:10.1%2Fz/full-text", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);
    assert!(
        err.detail.contains("doi:10.1/z is not from there"),
        "unexpected detail: {}",
        err.detail
    );

    // An indexed paper short-circuits; force falls through to the URL refusal.
    save(&st, &meta("arxiv:3", None));
    full_text(&st, "arxiv:3", 1, "already here");
    let out = req(&st, "POST", "/api/papers/arxiv:3/full-text", None)
        .await
        .unwrap();
    assert_eq!(out["indexed"], json!(false));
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
    save(&st, &meta("arxiv:4", None));
    full_text(&st, "arxiv:4", 1, "the whole tex body");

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

/// Replaying hunks reproduces `to` (char offsets, multibyte too); bad or equal
/// versions are 422s and a version without stored text is a typed 404.
#[tokio::test]
async fn full_text_diff_replays_and_rejects_bad_params() {
    let st = state();
    let v1 = "intro\nthe naïve λ-calculus section\nconclusion";
    let v2 = "intro\nthe typed λ-calculus section, revised\nconclusion";
    save(&st, &meta("arxiv:9", None));
    let mut m2 = meta("arxiv:9", None);
    m2.version = 2;
    save(&st, &m2);
    full_text(&st, "arxiv:9", 1, v1);
    full_text(&st, "arxiv:9", 2, v2);
    let diff = |q: &str| format!("/api/papers/arxiv:9/full-text-diff?{q}");

    let out = req(&st, "GET", &diff("from=1&to=2"), None).await.unwrap();
    assert_eq!(out["from_version"], json!(1));
    assert_eq!(out["to_version"], json!(2));
    assert!(!out["hunks"].as_array().unwrap().is_empty());
    assert_eq!(apply_hunks(v1, &out["hunks"]), v2);
    let back = req(&st, "GET", &diff("from=2&to=1"), None).await.unwrap();
    assert_eq!(apply_hunks(v2, &back["hunks"]), v1);

    // Identical bodies (stored twice) diff to no hunks — not an error.
    full_text(&st, "arxiv:9", 2, v1);
    let same = req(&st, "GET", &diff("from=1&to=2"), None).await.unwrap();
    assert_eq!(same["hunks"], json!([]));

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
    // v3 exists in no form at all — same 404 as an empty-text version.
    let err = req(&st, "GET", &diff("from=1&to=3"), None)
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.detail.as_str()),
        (404, "No stored full text for arxiv:9 v3")
    );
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
async fn doi_candidates_matches_same_doi_across_sources() {
    let st = state();
    let (arxiv_sid, _) = save(&st, &meta("arxiv:1", Some("10.1/x")));
    let (openalex_sid, _) = save(&st, &meta("openalex:W1", Some("10.1/x")));
    let arxiv_fk = root(&st, &arxiv_sid);
    root(&st, &openalex_sid);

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
async fn versions_read_by_sfk_and_by_source_id() {
    let st = state();
    save(&st, &meta("arxiv:2204.00001", None));
    let mut v2 = meta("arxiv:2204.00001", None);
    v2.version = 2;
    v2.published = "2024-02-02".parse().unwrap();
    save(&st, &v2);
    let fk = root(&st, "arxiv:2204.00001");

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

    // The source-id route aggregates the same rows and is a typed miss too.
    let all = req(&st, "GET", "/api/papers/2204.00001/versions", None)
        .await
        .unwrap();
    assert_eq!(all["source_id"], "arxiv:2204.00001");
    assert_eq!(all["versions"].as_array().unwrap().len(), 2);
    let err = req(&st, "GET", "/api/papers/arxiv:nope/versions", None)
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.detail.as_str()),
        (404, "Paper arxiv:nope not found")
    );
}

/// Every `/sfk/` route resolves the paper key first: an unknown numeric key is
/// the typed 404, never an empty list.
#[tokio::test]
async fn every_sfk_route_misses_an_unknown_paper_with_404() {
    let repair = Some(json!({"title":"T","authors":["A"],"published":"2024-01-01","summary":"s"}));
    #[rustfmt::skip]
    let cases = [
        ("GET", "/api/papers/sfk/999/doi-candidates", None, "Paper 999 not found"),
        ("GET", "/api/papers/sfk/999/versions", None, "Paper 999 not found"),
        ("GET", "/api/papers/sfk/999", None, "Paper 999 not found"),
        ("GET", "/api/papers/sfk/999?version=2", None, "Paper 999 not found"),
        ("GET", "/api/papers/sfk/abc/versions", None, "Paper abc not found"),
        ("PUT", "/api/papers/sfk/999", repair, "Paper 999 not found"),
        ("DELETE", "/api/papers/sfk/999/projects", None, "Paper 999 not found"),
    ];
    for (method, path, body, detail) in cases {
        let err = req(&state(), method, path, body).await.unwrap_err();
        assert_eq!(
            (err.status, err.detail.as_str()),
            (404, detail),
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn set_text_indexes_a_local_file() {
    let st = state();
    save(&st, &meta("doi:10.1/x", None));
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
async fn search_short_or_whitespace_query_is_422() {
    // q is trimmed before the length check.
    for q in ["ab", "%20%20a%20%20"] {
        let err = req(&state(), "GET", &format!("/api/papers/search?q={q}"), None)
            .await
            .unwrap_err();
        assert_eq!(
            (err.status, err.detail.as_str()),
            (
                422,
                "Query must contain at least 3 non-whitespace characters"
            ),
            "{q}"
        );
    }
}

/// FTS5 reads `-` as column-filter syntax; a hyphenated query from the
/// GUI search box must still match.
#[tokio::test]
async fn search_handles_hyphenated_and_adversarial_queries() {
    let st = state();
    save(&st, &meta("arxiv:5", None));
    full_text(&st, "arxiv:5", 1, "an encoder-decoder, state-of-the-art");

    for q in ["encoder-decoder", "state-of-the-art", "encoder decoder"] {
        let out = req(&st, "GET", &format!("/api/papers/search?q={q}"), None)
            .await
            .unwrap();
        assert_eq!(out[0]["source_id"], json!("arxiv:5"), "query {q:?}");
    }

    // Adversarial FTS5 syntax: unterminated quote, dangling operators.
    save(&st, &meta("arxiv:6", None));
    full_text(&st, "arxiv:6", 1, "an abc term");
    // %22abc decodes to `"abc` (unterminated quote): still finds the paper.
    let out = req(&st, "GET", "/api/papers/search?q=%22abc", None)
        .await
        .unwrap();
    assert_eq!(out[0]["source_id"], json!("arxiv:6"));
    // AND%20OR decodes to `AND OR` (nothing searchable): empty, not an error.
    let out = req(&st, "GET", "/api/papers/search?q=AND%20OR", None)
        .await
        .unwrap();
    assert_eq!(out, json!([]));
}

#[tokio::test]
async fn repair_refuses_a_bad_date_or_invalid_fields_with_422() {
    let st = state();
    // The paper must exist to reach validation (the sfk table covers the 404).
    save(&st, &meta("arxiv:7", None));
    let fk = root(&st, "arxiv:7");
    let path = format!("/api/papers/sfk/{fk}");
    for body in [
        json!({"title":"T","authors":["A"],"published":"not-a-date","summary":"s"}),
        json!({"title":"   ","authors":["A"],"published":"2024-01-01"}),
        json!({"title":"T","authors":["  ",""],"published":"2024-01-01"}),
        json!({"title":"T","authors":["A"],"published":"2024-01-01","doi":""}),
    ] {
        let err = req(&st, "PUT", &path, Some(body.clone()))
            .await
            .unwrap_err();
        assert_eq!(err.status, 422, "{body}");
    }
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
        save(&st, &m);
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
