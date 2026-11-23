//! crossref — CrossRef REST API source. Plan §5.4. `api.crossref.org` only, no
//! auth; every request carries `http`'s polite-pool UA, built from the caller's
//! `mailto`.

use chrono::NaiveDate;
use junc_opt::GET;
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::http::{self, ApiCommand};
use super::reply::{Each, Lenient};
use super::{strip_tags, ByDoi, Ctx, Search, Sort, Source, SOURCES};
use crate::error::{CoreError, Result};
use crate::models::{
    doi_source_id, normalize_orcid, strip_provider_prefix, PaperMetadata, DOI_ID_PREFIX,
};
use crate::op::BoxFuture;

/// CrossRef is reached over exactly one host; the http guard enforces it.
const HOST: &str = "https://api.crossref.org";

#[linkme::distributed_slice(SOURCES)]
static CROSSREF: &'static dyn Source = &Crossref;

struct Crossref;

impl Source for Crossref {
    fn name(&self) -> &'static str {
        "crossref"
    }
    fn label(&self) -> &'static str {
        "CrossRef"
    }
    fn rank(&self) -> u32 {
        30
    }
    fn id_prefix(&self) -> &'static str {
        DOI_ID_PREFIX
    }
    fn mailto_key(&self) -> Option<&'static str> {
        Some("CROSSREF_MAILTO")
    }
    fn canonical_id(&self, id: &str) -> Result<String> {
        Ok(strip_provider_prefix(id, DOI_ID_PREFIX).to_string())
    }
    fn fetch(&self, cx: Ctx, id: String) -> BoxFuture<Result<PaperMetadata>> {
        Box::pin(async move {
            fetch_by_doi_checked(cx, id.clone()).await?.ok_or_else(|| {
                CoreError::Validation(format!("CrossRef: no record found for DOI '{id}'"))
            })
        })
    }
    fn search(&self) -> Option<&dyn Search> {
        Some(self)
    }
    /// A DOI always has a `.`, which the key lost.
    fn id_of_bib_key(&self, _key: &str) -> Option<String> {
        None
    }
    fn by_doi(&self) -> Option<&dyn ByDoi> {
        Some(self)
    }
}

impl ByDoi for Crossref {
    fn order(&self) -> u32 {
        10
    }
    fn lookup(&self, cx: Ctx, doi: String) -> BoxFuture<Result<Option<PaperMetadata>>> {
        Box::pin(fetch_by_doi_checked(cx, doi))
    }
}

impl Search for Crossref {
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
        Box::pin(search_by_title_checked(cx, query, max, sort))
    }
}

const SORTS: &[Sort] = &[
    Sort::new("relevance", "Relevance", "score", "desc"),
    Sort::new("newest", "Newest", "published", "desc"),
    Sort::new("oldest", "Oldest", "published", "asc"),
    Sort::new("citations", "Most cited", "is-referenced-by-count", "desc"),
];

#[derive(GET)]
#[endpoint(GET "/works/{doi..}", host = HOST, reply = Reply::<Work>)]
struct GetWork {
    doi: String,
    #[header("User-Agent")]
    agent: String,
}

#[derive(GET)]
#[endpoint(GET "/works", host = HOST, reply = Reply::<Items>)]
struct SearchWorks {
    #[serde(rename = "query.title")]
    title: String,
    rows: u32,
    sort: &'static str,
    order: &'static str,
    #[header("User-Agent")]
    agent: String,
}

#[derive(Deserialize, Default)]
#[serde(default, bound = "T: DeserializeOwned + Default")]
struct Reply<T> {
    message: Lenient<T>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Items {
    items: Each<Work>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Work {
    title: Each<String>,
    author: Each<Author>,
    published: Lenient<Published>,
    #[serde(rename = "abstract")]
    summary: Lenient<String>,
    #[serde(rename = "container-title")]
    journal: Each<String>,
    #[serde(rename = "DOI")]
    doi: Lenient<String>,
    #[serde(rename = "URL")]
    url: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Author {
    given: Lenient<String>,
    family: Lenient<String>,
    #[serde(rename = "ORCID")]
    orcid: Lenient<String>,
}

#[derive(Deserialize)]
struct Published {
    #[serde(rename = "date-parts")]
    date_parts: Each<Each<i64>>,
}

impl Published {
    /// `[[Y[, M[, D]]]]`; a missing or non-numeric month or day is 1.
    fn date(&self) -> Option<NaiveDate> {
        let parts = self.date_parts.first()?.as_ref()?;
        let part = |i: usize| parts.get(i).and_then(|p| **p);
        NaiveDate::from_ymd_opt(
            part(0)? as i32,
            part(1).unwrap_or(1) as u32,
            part(2).unwrap_or(1) as u32,
        )
    }
}

impl Work {
    fn has_title(&self) -> bool {
        self.title.as_ref().is_some_and(|t| !t.is_empty())
    }

    /// The normalized record; a non-empty `doi` wins over the work's own.
    fn paper(&self, doi: &str) -> PaperMetadata {
        // Unzipped together so the ORCIDs stay aligned with the names.
        let (authors, orcids): (Vec<_>, Vec<_>) = self
            .author
            .each()
            .filter_map(|a| {
                let given = a.given.as_deref().unwrap_or_default();
                let family = a.family.as_deref().unwrap_or_default();
                let name = format!("{given} {family}").trim().to_string();
                let orcid = a.orcid.as_deref().and_then(normalize_orcid);
                (!name.is_empty()).then_some((name, orcid))
            })
            .unzip();
        let published = self.published.as_ref().and_then(Published::date);
        let summary = strip_tags(self.summary.as_deref().unwrap_or_default());
        let own = self.doi.clone().unwrap_or_default();
        let doi = Some(doi.to_string())
            .filter(|d| !d.is_empty())
            .unwrap_or(own);
        let doi = Some(doi).filter(|d| !d.is_empty());
        // URL from the message, else a doi.org link, else None.
        let url = self.url.clone().filter(|s| !s.is_empty());
        let url = url.or_else(|| Some(format!("https://doi.org/{}", doi.as_ref()?)));

        PaperMetadata {
            source_id: doi.as_deref().map(doi_source_id).unwrap_or_default(),
            version: 1,
            title: self.title.first().cloned().unwrap_or_default(),
            author_orcids: (!authors.is_empty()).then_some(orcids),
            authors,
            published: published.unwrap_or_else(|| chrono::Utc::now().date_naive()),
            updated: None,
            summary: summary.trim().to_string(),
            category: self.journal.first().cloned().filter(|j| !j.is_empty()),
            categories: None,
            doi,
            journal_ref: None,
            comment: None,
            url,
            tags: None,
            source: Some("crossref".to_string()),
        }
    }
}

impl Reply<Work> {
    /// The paper; `None` unless the reply has a work with a title.
    fn paper(&self, doi: &str) -> Option<PaperMetadata> {
        let work = self.message.as_ref().filter(|w| w.has_title())?;
        Some(work.paper(doi))
    }
}

/// Papers of a search reply's body. Items with no title or no DOI are skipped.
fn parse_search_body(body: &[u8]) -> Vec<PaperMetadata> {
    let reply: Reply<Items> = serde_json::from_slice(body).unwrap_or_default();
    let items = reply.message.0.unwrap_or_default().items;
    let titled = items.each().filter(|w| w.has_title());
    titled
        .filter_map(|w| Some(w.paper(w.doi.as_deref().filter(|d| !d.is_empty())?)))
        .collect()
}

/// CrossRef metadata for a DOI: "no work found" is `Ok(None)`, a
/// transport/HTTP/malformed-body failure `Err`.
pub async fn fetch_by_doi_checked(cx: Ctx, doi: String) -> Result<Option<PaperMetadata>> {
    let request = GetWork {
        doi: http::pct_decode(&doi),
        agent: http::polite_user_agent(&cx.mailto),
    };
    let resp = http::send(&request, &cx.data_dir).await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let reply: Reply<Work> = http::reply(resp, "CrossRef DOI lookup").await?;
    Ok(reply.paper(&doi))
}

/// The search request. Unknown sorts are refused rather than silently dropped
/// (the Provider contract).
fn search_works(title: String, rows: u32, sort: &str, mailto: &str) -> Result<SearchWorks> {
    let sort = Sort::find(SORTS, sort)
        .ok_or_else(|| CoreError::Validation(format!("CrossRef: unknown sort '{sort}'")))?;
    Ok(SearchWorks {
        title,
        rows,
        sort: sort.by,
        order: sort.order,
        agent: http::polite_user_agent(mailto),
    })
}

/// Search CrossRef by title; a transport/HTTP failure is an `Err`, so a caller
/// can tell "CrossRef is down" from "no matches".
pub async fn search_by_title_checked(
    cx: Ctx,
    title: String,
    limit: u32,
    sort: String,
) -> Result<Vec<PaperMetadata>> {
    let request = search_works(title, limit, &sort, &cx.mailto)?;
    let resp = http::send(&request, &cx.data_dir).await?;
    Ok(parse_search_body(
        &http::body(resp, "CrossRef search").await?,
    ))
}

// ---------------------------------------------------------------------------
// Tests — recorded CrossRef wire shapes, committed as fixtures.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // The `{"message": {...}}` envelope api.crossref.org returns for one work.
    const WORK_BODY: &[u8] = include_bytes!("testdata/crossref/work_body.json");

    // Search envelope with two items + one DOI-less item that must be skipped.
    const SEARCH_BODY: &[u8] = include_bytes!("testdata/crossref/search_body.json");

    fn parse_doi_body(body: &[u8], doi: &str) -> Option<PaperMetadata> {
        serde_json::from_slice::<Reply<Work>>(body).ok()?.paper(doi)
    }

    fn parse_work(msg: &serde_json::Value, doi: &str) -> PaperMetadata {
        Work::deserialize(msg).unwrap().paper(doi)
    }

    fn work() -> serde_json::Value {
        let v: serde_json::Value = serde_json::from_slice(WORK_BODY).unwrap();
        v.get("message").unwrap().clone()
    }

    // ---- parse_work mapping ----
    #[test]
    fn maps_core_fields() {
        let m = parse_work(&work(), "10.1000/xyz");
        assert_eq!(m.source, Some("crossref".into()));
        assert_eq!(m.source_id, "doi:10.1000/xyz");
        assert_eq!(m.doi, Some("10.1000/xyz".into()));
        assert_eq!(m.title, "Test Paper");
        assert_eq!(m.authors, vec!["Jane Doe".to_string()]);
        assert_eq!(m.version, 1);
        assert_eq!(m.category, Some("Journal of Testing".into()));
        assert_eq!(m.url, Some("https://doi.org/10.1000/xyz".into()));
        assert_eq!(m.published, NaiveDate::from_ymd_opt(2023, 6, 15).unwrap());
        assert!(!m.summary.contains('<'));
        assert_eq!(m.summary, "Clean text here");
    }

    #[test]
    fn author_only_family_and_skips_nameless() {
        let msg = serde_json::json!({
            "title": ["t"],
            "author": [{"family": "Einstein"}, {}, {"given": "Al", "family": "B"}],
        });
        let m = parse_work(&msg, "10.1/x");
        assert_eq!(m.authors, vec!["Einstein".to_string(), "Al B".to_string()]);
    }

    #[test]
    fn author_orcid_harvested_normalized_and_aligned_with_authors() {
        let msg = serde_json::json!({
            "title": ["t"],
            "author": [
                {"given": "Jane", "family": "Doe", "ORCID": "http://orcid.org/0000-0002-1825-0097"},
                {"given": "No", "family": "Orcid"},
                {},
            ],
        });
        let m = parse_work(&msg, "10.1/x");
        assert_eq!(
            m.authors,
            vec!["Jane Doe".to_string(), "No Orcid".to_string()]
        );
        assert_eq!(
            m.author_orcids,
            Some(vec![Some("0000-0002-1825-0097".to_string()), None])
        );
    }

    #[test]
    fn no_authors_means_no_orcids_list() {
        let msg = serde_json::json!({"title": ["t"], "author": []});
        assert_eq!(parse_work(&msg, "10.1/x").author_orcids, None);
    }

    #[test]
    fn date_parts_year_only_and_year_month_default_to_1() {
        let yo = serde_json::json!({"title":["t"],"published":{"date-parts":[[2020]]}});
        assert_eq!(
            parse_work(&yo, "d").published,
            NaiveDate::from_ymd_opt(2020, 1, 1).unwrap()
        );
        let ym = serde_json::json!({"title":["t"],"published":{"date-parts":[[2020,7]]}});
        assert_eq!(
            parse_work(&ym, "d").published,
            NaiveDate::from_ymd_opt(2020, 7, 1).unwrap()
        );
    }

    #[test]
    fn malformed_and_missing_date_fall_back_to_today() {
        let today = chrono::Utc::now().date_naive();
        let bad = serde_json::json!({"title":["t"],"published":{"date-parts":[["bad"]]}});
        assert_eq!(parse_work(&bad, "d").published, today);
        let missing = serde_json::json!({"title":["t"]});
        assert_eq!(parse_work(&missing, "d").published, today);
    }

    #[test]
    fn none_abstract_and_empty_container_title() {
        let msg = serde_json::json!({"title":["t"],"abstract":null,"container-title":[]});
        let m = parse_work(&msg, "10.1/x");
        assert_eq!(m.summary, "");
        assert_eq!(m.category, None);
    }

    #[test]
    fn url_falls_back_to_doi_when_absent() {
        let msg = serde_json::json!({"title":["t"],"URL":null});
        let m = parse_work(&msg, "10.5678/abc");
        assert_eq!(m.url, Some("https://doi.org/10.5678/abc".into()));
    }

    #[test]
    fn passed_doi_overrides_message_doi() {
        // message DOI is 10.1000/xyz; the by-DOI fetch passes the requested one.
        let m = parse_work(&work(), "10.9999/test");
        assert_eq!(m.source_id, "doi:10.9999/test");
        assert_eq!(m.doi, Some("10.9999/test".into()));
    }

    // ---- response-body parsers (the None/skip gates the fetch wrappers rely on) ----
    #[test]
    fn doi_body_happy_and_no_title_returns_none() {
        let m = parse_doi_body(WORK_BODY, "10.1000/xyz").expect("title present");
        assert_eq!(m.source_id, "doi:10.1000/xyz");
        let no_title = br#"{"message":{"title":[]}}"#;
        assert!(parse_doi_body(no_title, "10.1000/xyz").is_none());
        let empty = br#"{"message":{}}"#;
        assert!(parse_doi_body(empty, "d").is_none());
        assert!(parse_doi_body(b"not json", "d").is_none());
    }

    #[test]
    fn search_body_keeps_titled_with_doi_skips_rest() {
        let results = parse_search_body(SEARCH_BODY);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Paper A");
        assert_eq!(results[0].doi, Some("10.1000/0".into()));
        assert_eq!(results[1].title, "Paper B");
        // empty body / no items -> empty.
        assert!(parse_search_body(br#"{"message":{"items":[]}}"#).is_empty());
        assert!(parse_search_body(b"garbage").is_empty());
    }

    // ---- sort (honoured, not ignored — the Provider contract) ----
    #[test]
    fn search_url_carries_sort_and_order() {
        let sort_params = |sort| {
            let r = search_works("attention".into(), 5, sort, "").unwrap();
            (r.sort, r.order)
        };
        let url = search_works("attention".into(), 5, "newest", "")
            .unwrap()
            .url();
        let q: Vec<(String, String)> = reqwest::Url::parse(&url)
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(q.contains(&("sort".into(), "published".into())), "{q:?}");
        assert!(q.contains(&("order".into(), "desc".into())), "{q:?}");
        assert_eq!(sort_params("oldest"), ("published", "asc"));
        assert_eq!(sort_params("relevance"), ("score", "desc"));
    }

    #[test]
    fn unknown_sort_is_refused_not_ignored() {
        let err = search_works("attention".into(), 5, "bogus", "").err();
        assert!(matches!(err, Some(CoreError::Validation(_))), "got {err:?}");
    }

    // ---- fetch_by_doi_checked: the 404-vs-failure split ORCID backfill needs ----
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
    async fn checked_200_parses_ok_some() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works/10.1000/xyz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(WORK_BODY))
            .mount(&server)
            .await;

        let m = fetch_by_doi_checked(at(&server, ""), "10.1000/xyz".into())
            .await
            .expect("200 is Ok")
            .expect("title present is Some");
        assert_eq!(m.source_id, "doi:10.1000/xyz");
    }

    /// CROSSREF_MAILTO is a user-editable settings field, so this pins both that
    /// the polite-pool UA reaches CrossRef at all (it used to read the setting
    /// nowhere) and that a CR/LF in the address can't split it into a second header.
    #[tokio::test]
    async fn sends_polite_ua_with_crlf_stripped_mailto() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works/10.1000/xyz"))
            .and(wiremock::matchers::header(
                "User-Agent",
                "linXiv/1.0 (mailto:me@x.ioX-Evil: 1)",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(WORK_BODY))
            .mount(&server)
            .await;

        fetch_by_doi_checked(at(&server, "me@x.io\r\nX-Evil: 1"), "10.1000/xyz".into())
            .await
            .expect("the mock only matches when the sanitized polite UA is sent")
            .expect("title present is Some");
    }

    #[tokio::test]
    async fn checked_404_is_ok_none_not_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works/10.1000/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let m = fetch_by_doi_checked(at(&server, ""), "10.1000/missing".into())
            .await
            .expect("404 is Ok, not Err");
        assert!(m.is_none());
    }

    #[tokio::test]
    async fn checked_200_with_garbage_body_is_err_not_silently_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works/10.1000/xyz"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;

        let err = fetch_by_doi_checked(at(&server, ""), "10.1000/xyz".into())
            .await
            .expect_err(
                "malformed 200 body must be Err, matching OpenAlex's json-parse-error path",
            );
        assert!(matches!(err, CoreError::Upstream(_)), "got {err}");
    }

    #[tokio::test]
    async fn checked_503_is_err_not_silently_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works/10.1000/xyz"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let err = fetch_by_doi_checked(at(&server, ""), "10.1000/xyz".into())
            .await
            .expect_err("503 must be Err, not Ok(None)");
        assert!(matches!(err, CoreError::Upstream(_)), "got {err}");
    }
}
