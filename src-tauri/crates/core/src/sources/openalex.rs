//! openalex — OpenAlex REST source. Plan §5.4. `api.openalex.org` only, via
//! `sources::http`'s guarded GET with the polite-pool UA.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use junc_opt::GET;
use serde::Deserialize;

use crate::error::{CoreError, Result};
use crate::models::{
    date_min, normalize_orcid, openalex_source_id, strip_provider_prefix, PaperMetadata,
    OPENALEX_ID_PREFIX,
};
use crate::op::BoxFuture;
use crate::sources::http::{self, ApiCommand};
use crate::sources::reply::{Each, Lenient};
use crate::sources::{ByDoi, Ctx, Search, Sort, Source, SOURCES};

const HOST: &str = "https://api.openalex.org";

/// Fixed `select` field list — only the fields `work_to_metadata` reads.
const WORK_FIELDS: &str =
    "id,title,authorships,publication_date,doi,primary_topic,abstract_inverted_index";

/// OpenAlex reads `| ! * ?` in `search` as query operators (HTTP 400 on free
/// text); replace each with a space and collapse the resulting whitespace.
fn sanitize_search_query(query: &str) -> String {
    query
        .split(|c: char| c.is_whitespace() || matches!(c, '|' | '!' | '*' | '?'))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `^W\d+$` — bare OpenAlex Work ID.
fn is_work_id(s: &str) -> bool {
    s.len() > 1 && s.starts_with('W') && s[1..].chars().all(|c| c.is_ascii_digit())
}

const SORTS: &[Sort] = &[
    Sort::new("relevance", "Relevance", "relevance_score:desc", ""),
    Sort::new("newest", "Newest", "publication_date:desc", ""),
    Sort::new("oldest", "Oldest", "publication_date:asc", ""),
    Sort::new("citations", "Most cited", "cited_by_count:desc", ""),
];

/// The bare Work ID in `W123`, `openalex:W123` or a URL.
fn work_id(source_id: &str) -> Result<String> {
    let mut bare = strip_provider_prefix(source_id, OPENALEX_ID_PREFIX).to_string();
    // Normalise any URL form (API or landing page) to a bare Work ID.
    if bare.starts_with("http://") || bare.starts_with("https://") {
        bare = bare.rsplit('/').next().unwrap_or("").to_string();
    }
    if bare.is_empty() {
        return Err(CoreError::BadRequest(format!(
            "source_id '{source_id}' resolves to an empty work ID."
        )));
    }
    if !is_work_id(&bare) {
        return Err(CoreError::BadRequest(format!(
            "Invalid OpenAlex work ID '{bare}': expected 'W' followed by digits."
        )));
    }
    Ok(bare)
}

/// Maps the public sort key to the OpenAlex `sort` query value.
fn sort_param(sort: &str) -> Option<&'static str> {
    Sort::find(SORTS, sort).map(|s| s.by)
}

#[linkme::distributed_slice(SOURCES)]
static OPENALEX: &'static dyn Source = &OpenAlex;

struct OpenAlex;

impl Source for OpenAlex {
    fn name(&self) -> &'static str {
        "openalex"
    }
    fn label(&self) -> &'static str {
        "OpenAlex"
    }
    fn rank(&self) -> u32 {
        20
    }
    fn id_prefix(&self) -> &'static str {
        OPENALEX_ID_PREFIX
    }
    fn mailto_key(&self) -> Option<&'static str> {
        Some("OPENALEX_MAILTO")
    }
    fn canonical_id(&self, id: &str) -> Result<String> {
        work_id(id)
    }
    fn fetch(&self, cx: Ctx, id: String) -> BoxFuture<Result<PaperMetadata>> {
        Box::pin(fetch_by_id(cx, id))
    }
    fn search(&self) -> Option<&dyn Search> {
        Some(self)
    }
    fn by_doi(&self) -> Option<&dyn ByDoi> {
        Some(self)
    }
}

impl ByDoi for OpenAlex {
    fn order(&self) -> u32 {
        20
    }
    fn lookup(&self, cx: Ctx, doi: String) -> BoxFuture<Result<Option<PaperMetadata>>> {
        Box::pin(async move {
            match fetch_by_doi(cx, doi).await {
                Err(CoreError::NotFound(_)) => Ok(None),
                found => found.map(Some),
            }
        })
    }
}

impl Search for OpenAlex {
    fn sorts(&self) -> &'static [Sort] {
        SORTS
    }
    fn run(
        &self,
        cx: Ctx,
        query: String,
        max: u32,
        sort: String,
    ) -> BoxFuture<Result<Vec<PaperMetadata>>> {
        Box::pin(search(cx, query, max, sort))
    }
}

#[derive(GET)]
#[endpoint(GET "/works", host = HOST, reply = Works)]
struct ListWorks {
    search: Option<String>,
    filter: Option<String>,
    per_page: u32,
    select: &'static str,
    sort: Option<&'static str>,
    #[header("User-Agent")]
    agent: String,
}

#[derive(GET)]
#[endpoint(GET "/works/{id}", host = HOST, reply = Work)]
struct GetWork {
    id: String,
    select: &'static str,
    #[header("User-Agent")]
    agent: String,
}

#[derive(Deserialize)]
struct Works {
    #[serde(default)]
    results: Each<Work>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Work {
    id: Lenient<String>,
    title: Lenient<String>,
    authorships: Each<Authorship>,
    publication_date: Lenient<String>,
    doi: Lenient<String>,
    primary_topic: Lenient<Topic>,
    abstract_inverted_index: Lenient<InvertedIndex>,
}

#[derive(Deserialize)]
struct Authorship {
    author: Author,
}

#[derive(Deserialize)]
struct Author {
    display_name: String,
    #[serde(default)]
    orcid: Lenient<String>,
}

#[derive(Deserialize)]
struct Topic {
    subfield: Subfield,
}

#[derive(Deserialize)]
struct Subfield {
    display_name: String,
}

/// Each word of an abstract and where it stands.
type InvertedIndex = BTreeMap<String, Each<i64>>;

/// An abstract's text; `None` when it has no words.
fn reconstruct_abstract(inverted: &InvertedIndex) -> Option<String> {
    let mut pairs: Vec<(i64, &str)> = inverted
        .iter()
        .flat_map(|(word, at)| at.each().map(move |p| (*p, word.as_str())))
        .collect();
    pairs.sort();
    let words: Vec<_> = pairs.iter().map(|(_, w)| *w).collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// Convert an OpenAlex Work to `PaperMetadata`. Errors (mapped to the
/// search skip-loop) only when the Work has no usable ID.
fn work_to_metadata(work: &Work) -> Result<PaperMetadata> {
    let openalex_id = work.id.as_deref().and_then(|s| s.rsplit('/').next());
    let openalex_id = openalex_id.unwrap_or_default();
    if openalex_id.is_empty() {
        return Err(CoreError::BadRequest(
            "OpenAlex work has no valid ID.".into(),
        ));
    }

    // Unzipped together so `author_orcids` stays index-aligned with `authors`
    // after the no-display-name filter drops entries.
    let (authors, orcids): (Vec<_>, Vec<_>) = work
        .authorships
        .each()
        .map(|a| &a.author)
        .filter(|a| !a.display_name.is_empty())
        .map(|a| {
            let orcid = a.orcid.as_deref().and_then(normalize_orcid);
            (a.display_name.clone(), orcid)
        })
        .unzip();
    let author_orcids = (!authors.is_empty()).then_some(orcids);

    let published = work
        .publication_date
        .as_deref()
        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .unwrap_or_else(date_min);

    // Category — the primary topic's subfield display name, if any.
    let category = work.primary_topic.as_ref();
    let category = category.map(|t| t.subfield.display_name.clone());

    // URL — prefer the DOI landing page, fall back to the OpenAlex id URL.
    let doi = work.doi.clone().filter(|s| !s.is_empty());
    let url = doi.clone().or_else(|| work.id.clone());

    let summary = work.abstract_inverted_index.as_ref();
    let summary = summary.and_then(reconstruct_abstract).unwrap_or_default();

    Ok(PaperMetadata {
        source_id: openalex_source_id(openalex_id),
        version: 1,
        title: work.title.clone().unwrap_or_default(),
        authors,
        published,
        updated: None,
        summary,
        category,
        categories: None,
        doi,
        journal_ref: None,
        comment: None,
        url,
        tags: None,
        source: Some("openalex".into()),
        author_orcids,
    })
}

/// The papers of a `/works` reply, skipping malformed records.
fn parse_search_results(works: &Works) -> Vec<PaperMetadata> {
    let papers = works.results.each().map(work_to_metadata);
    papers.filter_map(Result::ok).collect()
}

/// Search OpenAlex `/works`. The contact address selects the polite pool.
pub async fn search(
    cx: Ctx,
    query: String,
    max_results: u32,
    sort: String,
) -> Result<Vec<PaperMetadata>> {
    let sort_value =
        sort_param(&sort).ok_or_else(|| CoreError::BadRequest(format!("unknown sort '{sort}'")))?;
    let sanitized = sanitize_search_query(&query);
    // An empty search returns OpenAlex's unfiltered list; skip the call.
    if sanitized.is_empty() {
        return Ok(Vec::new());
    }
    let request = ListWorks {
        search: Some(sanitized),
        filter: None,
        per_page: max_results,
        select: WORK_FIELDS,
        sort: Some(sort_value),
        agent: http::polite_user_agent(&cx.mailto),
    };
    let works = http::fetch(&request, &cx.data_dir, "OpenAlex search").await?;
    Ok(parse_search_results(&works))
}

/// Fetch a single Work by source_id (`openalex:Wnnn`, bare `Wnnn`, or a URL).
pub async fn fetch_by_id(cx: Ctx, source_id: String) -> Result<PaperMetadata> {
    let request = GetWork {
        id: work_id(&source_id)?,
        select: WORK_FIELDS,
        agent: http::polite_user_agent(&cx.mailto),
    };
    let resp = http::send(&request, &cx.data_dir).await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(CoreError::NotFound(format!(
            "Paper '{source_id}' not found on OpenAlex."
        )));
    }
    if !resp.status().is_success() {
        return Err(CoreError::Upstream(format!(
            "OpenAlex returned HTTP {} for '{source_id}'.",
            resp.status().as_u16()
        )));
    }
    work_to_metadata(&http::reply(resp, &format!("OpenAlex fetch for '{source_id}'")).await?)
}

/// Look up a Work by DOI via `filter=doi:`, the closest OpenAlex offers to a
/// direct-by-DOI GET. Errors `NotFound` when the filter has no hits.
pub async fn fetch_by_doi(cx: Ctx, doi: String) -> Result<PaperMetadata> {
    let request = ListWorks {
        search: None,
        filter: Some(format!("doi:{doi}")),
        per_page: 1,
        select: WORK_FIELDS,
        sort: None,
        agent: http::polite_user_agent(&cx.mailto),
    };
    let works = http::fetch(&request, &cx.data_dir, "OpenAlex DOI lookup").await?;
    parse_search_results(&works)
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::NotFound(format!("No OpenAlex work found for DOI '{doi}'")))
}

// ---------------------------------------------------------------------------
// Tests — recorded Work shapes, committed as fixtures.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    // A representative /works search response (wire shape: {"results":[...]}).
    const SEARCH_RESPONSE: &str = include_str!("testdata/openalex/search_response.json");

    // ── reconstruct_abstract ──────────────────────────────────────────────
    fn reconstruct(inverted: Value) -> Option<String> {
        let w = work(json!({ "abstract_inverted_index": inverted }));
        reconstruct_abstract(w.abstract_inverted_index.as_ref()?)
    }

    #[test]
    fn reconstructs_simple_sentence() {
        let inv = json!({"The": [0], "quick": [1], "fox": [2]});
        assert_eq!(reconstruct(inv).as_deref(), Some("The quick fox"));
    }

    #[test]
    fn handles_word_at_multiple_positions() {
        let inv = json!({"the": [0, 3], "cat": [1], "sat": [2]});
        assert_eq!(reconstruct(inv).as_deref(), Some("the cat sat the"));
    }

    #[test]
    fn reconstruct_none_and_empty_yield_none() {
        assert_eq!(reconstruct(json!({})), None);
        assert_eq!(reconstruct(Value::Null), None);
    }

    #[test]
    fn preserves_punctuation_as_words() {
        let inv = json!({"Hello": [0], "world.": [1]});
        assert_eq!(reconstruct(inv).as_deref(), Some("Hello world."));
    }

    // ── sanitize_search_query ─────────────────────────────────────────────
    #[test]
    fn sanitize_replaces_operators_and_collapses() {
        assert_eq!(sanitize_search_query("cats|dogs"), "cats dogs");
        assert_eq!(sanitize_search_query("*what is AI?"), "what is AI");
        assert_eq!(sanitize_search_query("a!!b"), "a b");
        assert_eq!(sanitize_search_query("|||"), "");
    }

    // The polite-pool UA builder is shared with CrossRef and unit-tested in
    // `http`; `search_200_parses_results_and_sends_polite_ua` below pins that
    // OpenAlex actually sends it.

    // ── is_work_id ────────────────────────────────────────────────────────
    #[test]
    fn work_id_validation() {
        assert!(is_work_id("W3123456789"));
        assert!(!is_work_id("W"));
        assert!(!is_work_id("3123"));
        assert!(!is_work_id("W31a23"));
        assert!(!is_work_id(""));
    }

    #[test]
    fn sort_param_known_and_unknown() {
        assert_eq!(sort_param("newest"), Some("publication_date:desc"));
        assert_eq!(sort_param("citations"), Some("cited_by_count:desc"));
        assert_eq!(sort_param("bogus"), None);
    }

    // ── work_to_metadata ──────────────────────────────────────────────────
    fn work(extra: Value) -> Work {
        let mut base = json!({
            "id": "https://openalex.org/W3123456789",
            "title": "OpenAlex Paper",
            "authorships": [{"author": {"display_name": "Jane Doe"}}],
            "publication_date": "2023-06-01",
            "doi": null,
            "primary_topic": null,
            "abstract_inverted_index": null
        });
        let obj = base.as_object_mut().unwrap();
        for (k, v) in extra.as_object().unwrap().clone() {
            obj.insert(k, v);
        }
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn basic_conversion_and_id_from_url() {
        let m = work_to_metadata(&work(json!({}))).unwrap();
        assert_eq!(m.source_id, "openalex:W3123456789");
        assert_eq!(m.source.as_deref(), Some("openalex"));
        assert_eq!(m.title, "OpenAlex Paper");
        assert_eq!(m.version, 1);

        let m = work_to_metadata(&work(json!({"id": "https://openalex.org/W9876543210"}))).unwrap();
        assert_eq!(m.source_id, "openalex:W9876543210");
    }

    #[test]
    fn extracts_authors_skipping_missing_display_name() {
        let m = work_to_metadata(&work(json!({"authorships": [
            {"author": {"display_name": "Alice"}},
            {"author": {}},
            {"author": {"display_name": "Bob"}}
        ]})))
        .unwrap();
        assert_eq!(m.authors, vec!["Alice".to_string(), "Bob".to_string()]);
    }

    #[test]
    fn author_orcid_harvested_normalized_and_aligned_with_authors() {
        let m = work_to_metadata(&work(json!({"authorships": [
            {"author": {"display_name": "Alice", "orcid": "https://orcid.org/0000-0002-1825-0097"}},
            {"author": {}},
            {"author": {"display_name": "Bob"}}
        ]})))
        .unwrap();
        assert_eq!(
            m.author_orcids,
            Some(vec![Some("0000-0002-1825-0097".to_string()), None])
        );
    }

    #[test]
    fn no_authorships_means_no_orcids_list() {
        let m = work_to_metadata(&work(json!({"authorships": []}))).unwrap();
        assert_eq!(m.author_orcids, None);
    }

    #[test]
    fn category_from_primary_topic_subfield() {
        let m = work_to_metadata(&work(json!({
            "primary_topic": {"subfield": {"display_name": "Machine Learning"}}
        })))
        .unwrap();
        assert_eq!(m.category.as_deref(), Some("Machine Learning"));
        // None primary_topic -> no category.
        let m = work_to_metadata(&work(json!({}))).unwrap();
        assert_eq!(m.category, None);
    }

    #[test]
    fn date_parsing_and_fallbacks() {
        let m = work_to_metadata(&work(json!({"publication_date": "2021-09-15"}))).unwrap();
        assert_eq!(m.published, NaiveDate::from_ymd_opt(2021, 9, 15).unwrap());
        // Bad and empty dates both fall back to the date.min sentinel.
        let m = work_to_metadata(&work(json!({"publication_date": "not-a-date"}))).unwrap();
        assert_eq!(m.published, date_min());
        let m = work_to_metadata(&work(json!({"publication_date": ""}))).unwrap();
        assert_eq!(m.published, date_min());
    }

    #[test]
    fn missing_id_is_error() {
        let err = work_to_metadata(&work(json!({"id": ""}))).unwrap_err();
        assert!(matches!(err, CoreError::BadRequest(_)));
        assert!(err.to_string().contains("no valid ID"));
    }

    #[test]
    fn abstract_and_doi_url() {
        let m = work_to_metadata(&work(json!({
            "abstract_inverted_index": {"Hello": [0], "world": [1]}
        })))
        .unwrap();
        assert_eq!(m.summary, "Hello world");

        let m = work_to_metadata(&work(json!({"doi": "https://doi.org/10.1000/xyz"}))).unwrap();
        assert_eq!(m.doi.as_deref(), Some("https://doi.org/10.1000/xyz"));
        assert_eq!(m.url.as_deref(), Some("https://doi.org/10.1000/xyz"));
    }

    #[test]
    fn no_doi_falls_back_to_id_url() {
        let m = work_to_metadata(&work(json!({}))).unwrap();
        assert_eq!(m.doi, None);
        assert_eq!(m.url.as_deref(), Some("https://openalex.org/W3123456789"));
    }

    // ── parse_search_results (skips malformed) ────────────────────────────
    #[test]
    fn search_response_parses_and_skips_malformed() {
        let body = serde_json::from_str(SEARCH_RESPONSE).unwrap();
        let results = parse_search_results(&body);
        // Second result has an empty id -> skipped.
        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert_eq!(r.source_id, "openalex:W3123456789");
        assert_eq!(r.authors, vec!["Jane Doe".to_string()]);
        assert_eq!(r.category.as_deref(), Some("Machine Learning"));
        assert_eq!(r.summary, "Hello world");
        assert_eq!(r.url.as_deref(), Some("https://doi.org/10.1000/xyz"));
    }

    // ── async wrappers against a wiremock server (no live network) ─────────
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn at(server: &MockServer, mailto: &str) -> Ctx {
        http::mock(&server.uri());
        Ctx {
            data_dir: std::env::temp_dir(),
            mailto: mailto.into(),
        }
    }

    #[tokio::test]
    async fn search_200_parses_results_and_sends_polite_ua() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works"))
            // Polite-pool UA reached OpenAlex (the bug this fix closes).
            .and(wiremock::matchers::header(
                "User-Agent",
                "linXiv/1.0 (mailto:me@x.io)",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH_RESPONSE))
            .mount(&server)
            .await;

        let out = search(
            at(&server, "me@x.io"),
            "deep learning".into(),
            10,
            "newest".into(),
        )
        .await
        .expect("200 search parses");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].source_id, "openalex:W3123456789");
    }

    #[tokio::test]
    async fn fetch_404_is_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works/W3123456789"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let err = fetch_by_id(at(&server, ""), "openalex:W3123456789".into())
            .await
            .expect_err("404 maps to NotFound");
        assert!(matches!(err, CoreError::NotFound(_)), "got {err}");
    }

    #[tokio::test]
    async fn search_503_is_http_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let err = search(at(&server, ""), "x".into(), 5, "relevance".into())
            .await
            .expect_err("503 maps to Upstream");
        assert!(matches!(err, CoreError::Upstream(_)), "got {err}");
    }

    #[tokio::test]
    async fn fetch_by_doi_returns_first_match() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works"))
            .and(wiremock::matchers::query_param("filter", "doi:10.1000/xyz"))
            .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH_RESPONSE))
            .mount(&server)
            .await;

        let m = fetch_by_doi(at(&server, ""), "10.1000/xyz".into())
            .await
            .expect("filter hit parses");
        assert_eq!(m.source_id, "openalex:W3123456789");
    }

    #[tokio::test]
    async fn fetch_by_doi_no_match_is_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"results":[]}"#))
            .mount(&server)
            .await;

        let err = fetch_by_doi(at(&server, ""), "10.1000/none".into())
            .await
            .expect_err("empty results is not-found");
        assert!(matches!(err, CoreError::NotFound(_)), "got {err}");
    }
}
