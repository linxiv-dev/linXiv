//! doi_resolve: a DOI to `models::PaperMetadata`. Plan §5.4. In order:
//!   1. the source that issued the DOI (`Source::doi_issuer`)
//!   2. Semantic Scholar: any DOI; a source's own record when S2 knows its id
//!   3. the DOI lookups (`Source::by_doi`) of sources that file papers by DOI
//! NON-NEGOTIABLE: a source's 429 in strategy 1 or in 2's id branch is
//! RE-RAISED as a user-facing error, never swallowed into the fallback chain.
//! Only a host with a `HostPolicy` produces one (`SourceRateLimited`).

use std::collections::BTreeMap;

use chrono::NaiveDate;
use junc_opt::{Fields, GET};
use serde::Deserialize;

use super::http::{self, ApiCommand};
use super::reply::{Each, Lenient};
use super::{ByDoi, Ctx, Env, SourceName};
use crate::error::{CoreError, Result};
use crate::models::{date_of, doi_source_id, or_today, parse_date, PaperMetadata, DOI_ID_PREFIX};

/// A paper at Semantic Scholar, by `DOI:<doi>`.
#[derive(GET)]
#[endpoint(GET "/graph/v1/paper/{id..}", host = "https://api.semanticscholar.org", reply = S2Paper)]
struct GetS2Paper {
    id: String,
    fields: String,
}

#[derive(Deserialize, Default, Fields)]
#[serde(default, rename_all = "camelCase")]
struct S2Paper {
    paper_id: Lenient<String>,
    title: Lenient<String>,
    authors: Each<S2Author>,
    year: Lenient<i64>,
    #[serde(rename = "abstract")]
    summary: Lenient<String>,
    external_ids: Lenient<BTreeMap<String, Lenient<String>>>,
    venue: Lenient<String>,
    publication_date: Lenient<String>,
    url: Lenient<String>,
}

#[derive(Deserialize)]
struct S2Author {
    name: String,
}

// ---------------------------------------------------------------------------
// Pure helpers (sync, unit-tested).
// ---------------------------------------------------------------------------

/// Strip a leading `http(s)://(dx.)doi.org/` and surrounding whitespace.
pub fn strip_doi_url(doi: &str) -> String {
    let t = doi.trim();
    [
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
    ]
    .iter()
    .find_map(|p| t.strip_prefix(p))
    .unwrap_or(t)
    .to_string()
}

impl S2Paper {
    /// A valid ISO `publicationDate` wins (an invalid one falls to `year`), else
    /// `year` -> Jan 1, else today.
    fn published(&self) -> NaiveDate {
        let exact = self.publication_date.as_deref();
        or_today(
            exact
                .and_then(|s| parse_date(s).ok())
                .or_else(|| date_of((*self.year)?, None, None)),
        )
    }

    /// The paper from Semantic Scholar's own fields; `None` without a title.
    fn paper(&self, doi: &str) -> Option<PaperMetadata> {
        let authors = self.authors.each().map(|a| a.name.clone());
        let url = self.url.clone().filter(|s| !s.is_empty());
        let id = self.paper_id.as_deref().unwrap_or_default();
        let url = url.unwrap_or_else(|| format!("https://www.semanticscholar.org/paper/{id}"));
        Some(PaperMetadata {
            category: self.venue.clone().filter(|v| !v.is_empty()),
            doi: Some(doi.to_string()),
            url: Some(url),
            source: Some("semanticscholar".to_string()),
            ..PaperMetadata::new(
                doi_source_id(doi),
                self.title.as_deref()?,
                authors.filter(|n| !n.is_empty()).collect(),
                self.published(),
                self.summary.as_deref().unwrap_or_default(),
            )
        })
    }
}

// ---------------------------------------------------------------------------
// Async strategies (against the sources::http + Source seams).
// ---------------------------------------------------------------------------

/// Fetch a source's own record. `Ok(None)` for any error but a 429, which is
/// re-raised as the user-facing rate-limit error.
async fn try_source(source: SourceName, id: &str, env: &Env) -> Result<Option<PaperMetadata>> {
    match env.fetch(source, id).await {
        Ok(m) => Ok(Some(m)),
        Err(CoreError::SourceRateLimited(_)) => Err(CoreError::BadRequest(format!(
            "{} rate limit reached. Please wait ~{} s and try again.",
            source.label,
            http::COOLDOWN.as_secs()
        ))),
        Err(_) => Ok(None),
    }
}

/// Strategy 2: look the DOI up on Semantic Scholar. If S2 knows a source's id for
/// it, fetch that source's full record; otherwise build from S2's own fields.
/// Any fetch/parse failure resolves to `Ok(None)`.
async fn try_semantic_scholar(doi: &str, env: &Env) -> Result<Option<PaperMetadata>> {
    let request = GetS2Paper {
        id: format!("DOI:{}", http::pct_decode(doi)),
        fields: S2Paper::FIELDS.join(","),
    };
    let cx = Ctx {
        data_dir: env.data_dir.clone(),
        mailto: None,
    };
    let Ok(found) = http::fetch(&request, &cx, "Semantic Scholar").await else {
        return Ok(None);
    };

    for source in super::all() {
        let id = source
            .s2_key
            .and_then(|key| found.external_ids.as_ref()?.get(key)?.as_deref());
        if let Some(id) = id {
            if let Some(m) = try_source(*source, id, env).await? {
                return Ok(Some(m));
            }
        }
    }
    Ok(found.paper(doi))
}

/// DOI lookups whose records are filed under the DOI itself.
fn filed_by_doi() -> Vec<(SourceName, &'static ByDoi)> {
    let mut found = super::by_doi();
    found.retain(|(s, _)| s.id_prefix == DOI_ID_PREFIX);
    found
}

/// Papers with that title at the sources that file by DOI. Errors are swallowed.
pub(crate) async fn search_title(title: &str, limit: u32, env: &Env) -> Vec<PaperMetadata> {
    let mut found = Vec::new();
    for (source, _) in filed_by_doi() {
        let Some(search) = &source.search else {
            continue;
        };
        let Some(sort) = search.sorts.first() else {
            continue;
        };
        let hits = (search.run)(env.ctx(source), title.into(), limit, sort).await;
        found.extend(hits.unwrap_or_default());
    }
    found
}

/// The refusal when no strategy found the DOI, naming what was asked.
fn unresolved() -> CoreError {
    let mut names = vec!["Semantic Scholar"];
    names.extend(filed_by_doi().iter().map(|(s, _)| s.label));
    let mut text = format!(
        "Could not resolve this DOI.\n\
         • Check the DOI is correct\n\
         • The paper may not be indexed by {}",
        names.join(" or ")
    );
    for source in super::all() {
        if let Some(issuer) = &source.doi_issuer {
            text += &format!(
                "\n• {}-hosted papers use DOIs starting with {}",
                source.label, issuer.prefix
            );
        }
    }
    CoreError::BadRequest(text)
}

/// Resolve a DOI: its issuer, then Semantic Scholar, then the DOI lookups. Errors
/// are user-facing: empty input, a propagated 429, or "could not resolve".
pub async fn resolve_doi(doi: &str, env: &Env) -> Result<PaperMetadata> {
    let doi = strip_doi_url(doi);
    if doi.is_empty() {
        return Err(CoreError::BadRequest("Please enter a DOI.".to_string()));
    }

    if let Some((source, id)) = super::of_doi(&doi) {
        if let Some(m) = try_source(source, &id, env).await? {
            return Ok(m);
        }
    }
    if let Some(m) = try_semantic_scholar(&doi, env).await? {
        return Ok(m);
    }
    for (source, lookup) in filed_by_doi() {
        if let Ok(Some(m)) = (lookup.lookup)(env.ctx(source), doi.clone()).await {
            return Ok(m);
        }
    }
    Err(unresolved())
}

// ---------------------------------------------------------------------------
// Tests — pure helpers against inline S2 shapes, plus the network-free
// resolve_doi guards (empty / strips-to-empty DOI).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{Required, Source};
    use chrono::Utc;
    use serde_json::Value;

    // ---- strip_doi_url ----
    #[test]
    fn strips_doi_url_prefixes_and_whitespace() {
        assert_eq!(strip_doi_url("https://doi.org/10.1000/xyz"), "10.1000/xyz");
        assert_eq!(strip_doi_url("http://doi.org/10.1000/xyz"), "10.1000/xyz");
        assert_eq!(
            strip_doi_url("https://dx.doi.org/10.1000/xyz"),
            "10.1000/xyz"
        );
        assert_eq!(strip_doi_url("10.1000/xyz"), "10.1000/xyz");
        assert_eq!(strip_doi_url("  10.1000/xyz  "), "10.1000/xyz");
    }

    // ---- try_source ----
    /// Every wording of arXiv's 429 is re-raised; an id with 429 in it is no 429.
    #[tokio::test]
    async fn only_a_429_is_raised() {
        static ASKED: Source = Source::new(Required {
            name: "asked",
            label: "Asked",
            rank: 0,
            id_prefix: "asked:",
            canonical_id: |id| Ok(id.to_string()),
            fetch: |_, id| {
                let arxiv = crate::sources::of_id("arxiv:").unwrap();
                let wording = arxiv.host_policy.as_ref().unwrap().rate_limited;
                Box::pin(async move {
                    Err(match id.as_str() {
                        "Rate exceeded" | "" => CoreError::SourceRateLimited(wording(&arxiv, &id)),
                        _ => CoreError::NotFound(format!("Paper '{id}' not found on arXiv.")),
                    })
                })
            },
        });
        let dir = tempfile::tempdir().unwrap();
        for (id, raised) in [("", true), ("Rate exceeded", true), ("2401.04290", false)] {
            let got = try_source(SourceName(&ASKED), id, &env(dir.path())).await;
            assert_eq!(got.is_err(), raised, "{id:?}");
        }
    }

    // ---- S2Paper ----
    fn parse_s2(data: &Value, doi: &str) -> Option<PaperMetadata> {
        S2Paper::deserialize(data).unwrap().paper(doi)
    }

    #[test]
    fn s2_builds_metadata_without_arxiv_id() {
        let data: Value = serde_json::json!({
            "title": "A Test Paper",
            "authors": [{"name": "Jane Doe"}, {"name": ""}],
            "publicationDate": "2023-05-01",
            "abstract": "An abstract.",
            "externalIds": {},
            "url": "https://www.semanticscholar.org/paper/abc",
        });
        let m = parse_s2(&data, "10.1000/xyz").expect("title present");
        assert_eq!(m.title, "A Test Paper");
        assert_eq!(m.authors, vec!["Jane Doe".to_string()]); // empty name dropped
        assert_eq!(m.source, Some("semanticscholar".into()));
        assert_eq!(m.summary, "An abstract.");
        assert_eq!(m.source_id, "doi:10.1000/xyz");
        assert_eq!(m.doi, Some("10.1000/xyz".into()));
        assert_eq!(
            m.url,
            Some("https://www.semanticscholar.org/paper/abc".into())
        );
        assert_eq!(m.published, NaiveDate::from_ymd_opt(2023, 5, 1).unwrap());
    }

    #[test]
    fn s2_year_fallback_when_no_publication_date() {
        let data: Value = serde_json::json!({
            "title": "Old Paper", "authors": [], "publicationDate": null,
            "year": 2019, "abstract": null, "externalIds": {},
        });
        let m = parse_s2(&data, "10.1000/xyz").unwrap();
        assert_eq!(m.published, NaiveDate::from_ymd_opt(2019, 1, 1).unwrap());
        assert_eq!(m.summary, ""); // null abstract -> ""
    }

    #[test]
    fn s2_invalid_publication_date_falls_back_to_year() {
        let data: Value = serde_json::json!({
            "title": "t", "year": 2018, "publicationDate": "not-a-date",
        });
        let m = parse_s2(&data, "d").unwrap();
        assert_eq!(m.published, NaiveDate::from_ymd_opt(2018, 1, 1).unwrap());
    }

    #[test]
    fn s2_today_when_no_date_or_year() {
        let data: Value = serde_json::json!({
            "title": "Undated Paper", "authors": [], "publicationDate": null,
            "year": null, "abstract": null, "externalIds": {},
        });
        let m = parse_s2(&data, "10.1000/xyz").unwrap();
        assert_eq!(m.published, Utc::now().date_naive());
        // No url/paperId -> the semanticscholar.org/paper/ fallback (empty id).
        assert_eq!(m.url, Some("https://www.semanticscholar.org/paper/".into()));
    }

    #[test]
    fn s2_no_title_returns_none() {
        assert!(parse_s2(&serde_json::json!({"authors": []}), "10.1000/xyz").is_none());
        assert!(parse_s2(&serde_json::json!({}), "d").is_none());
    }

    /// The refusal names every lookup and issuer, worded by what each declares.
    #[test]
    fn unresolved_names_the_declared_sources() {
        assert_eq!(
            unresolved().to_string(),
            "Could not resolve this DOI.\n\
             • Check the DOI is correct\n\
             • The paper may not be indexed by Semantic Scholar or CrossRef\n\
             • arXiv-hosted papers use DOIs starting with 10.48550/arXiv."
        );
    }

    fn env(dir: &std::path::Path) -> Env {
        Env {
            data_dir: dir.into(),
            mailto: |_| String::new(),
        }
    }

    // ---- resolve_doi network-free guards ----
    #[tokio::test]
    async fn resolve_rejects_empty_doi() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_doi("", &env(dir.path()))
            .await
            .expect_err("empty DOI must error");
        assert_eq!(err.http_status(), 400);
        assert!(err.to_string().contains("Please enter a DOI"), "got {err}");
    }

    #[tokio::test]
    async fn resolve_rejects_doi_url_that_strips_to_empty() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_doi("https://doi.org/", &env(dir.path()))
            .await
            .expect_err("a bare doi.org URL strips to empty");
        assert!(err.to_string().contains("Please enter a DOI"), "got {err}");
    }
}
