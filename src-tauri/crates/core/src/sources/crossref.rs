//! crossref — CrossRef REST API source. Plan §5.4. `api.crossref.org` only, no
//! auth; `http` adds the polite-pool UA.

use chrono::NaiveDate;
use junc_opt::GET;
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::http::{self, ApiCommand};
use super::reply::{Each, Lenient};
use super::{strip_tags, ByDoi, Ctx, Search, Sort, Source, SOURCES};
use crate::error::{CoreError, Result};
use crate::models::{
    date_of, doi_source_id, normalize_orcid, strip_provider_prefix, PaperMetadata, DOI_ID_PREFIX,
};

/// CrossRef is reached over exactly one host; the http guard enforces it.
const HOST: &str = "https://api.crossref.org";

#[linkme::distributed_slice(SOURCES)]
static CROSSREF: Source = Source {
    mailto_key: Some("CROSSREF_MAILTO"),
    search: Some(Search {
        sorts: SORTS,
        syntax: None,
        run: |cx, q, max, sort| Box::pin(search_by_title_checked(cx, q, max, sort)),
    }),
    // A DOI always has a `.`, which the key lost.
    id_of_bib_key: |_| None,
    by_doi: Some(ByDoi {
        order: 10,
        lookup: |cx, doi| Box::pin(fetch_by_doi_checked(cx, doi)),
    }),
    ..Source::new(
        "crossref",
        "CrossRef",
        30,
        DOI_ID_PREFIX,
        |id| Ok(strip_provider_prefix(id, DOI_ID_PREFIX).to_string()),
        |cx, id| Box::pin(fetch(cx, id)),
    )
};

async fn fetch(cx: Ctx, id: String) -> Result<PaperMetadata> {
    fetch_by_doi_checked(cx, id.clone())
        .await?
        .ok_or_else(|| CoreError::Validation(format!("CrossRef: no record found for DOI '{id}'")))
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
}

#[derive(GET)]
#[endpoint(GET "/works", host = HOST, reply = Reply::<Items>)]
struct SearchWorks {
    #[serde(rename = "query.title")]
    title: String,
    rows: u32,
    sort: &'static str,
    order: &'static str,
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
        date_of(part(0)?, part(1), part(2))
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
        let source_id = doi.as_deref().map(doi_source_id).unwrap_or_default();
        PaperMetadata {
            author_orcids: (!authors.is_empty()).then_some(orcids),
            category: self.journal.first().cloned().filter(|j| !j.is_empty()),
            doi,
            url,
            source: Some("crossref".to_string()),
            ..PaperMetadata::new(
                source_id,
                self.title.first().map_or("", String::as_str),
                authors,
                published.unwrap_or_else(|| chrono::Utc::now().date_naive()),
                summary.trim(),
            )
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

/// Papers of a search reply's body, none if it isn't JSON. Items with no title or
/// no DOI are skipped.
fn parse_search_body(body: &[u8]) -> Vec<PaperMetadata> {
    let reply: <SearchWorks as ApiCommand>::Reply = http::decode(body).unwrap_or_default();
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
    };
    let found = http::find(&request, &cx, "CrossRef DOI lookup").await?;
    Ok(found.and_then(|reply| reply.paper(&doi)))
}

/// The search request. Unknown sorts are refused rather than silently dropped
/// (the Provider contract).
fn search_works(title: String, rows: u32, sort: &str) -> Result<SearchWorks> {
    let sort = Sort::find(SORTS, sort)
        .ok_or_else(|| CoreError::Validation(format!("CrossRef: unknown sort '{sort}'")))?;
    Ok(SearchWorks {
        title,
        rows,
        sort: sort.by,
        order: sort.order,
    })
}

/// Search CrossRef by title. A transport/HTTP failure is an `Err`; a 200 that isn't
/// JSON is no matches.
pub async fn search_by_title_checked(
    cx: Ctx,
    title: String,
    limit: u32,
    sort: String,
) -> Result<Vec<PaperMetadata>> {
    let request = search_works(title, limit, &sort)?;
    let resp = http::send(&request, &cx).await?;
    let body = http::body(resp, "CrossRef search").await?;
    Ok(parse_search_body(&body))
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
            let r = search_works("attention".into(), 5, sort).unwrap();
            (r.sort, r.order)
        };
        let url = search_works("attention".into(), 5, "newest").unwrap().url();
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
        let err = search_works("attention".into(), 5, "bogus").err();
        assert!(matches!(err, Some(CoreError::Validation(_))), "got {err:?}");
    }

    // ---- fetch_by_doi_checked: the 404-vs-failure split ORCID backfill needs ----
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn at(server: &MockServer, mailto: &str) -> Ctx {
        http::mock(&server.uri());
        Ctx {
            data_dir: std::env::temp_dir(),
            mailto: Some(mailto.into()),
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
