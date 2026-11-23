//! INSPIRE HEP source: the literature search of inspirehep.net's REST API.

use std::path::Path;
use std::time::Duration;

use chrono::NaiveDate;
use serde_json::Value;

use super::{given_first, http, Ctx, HostPolicy, Search, Sort, Source, SOURCES};
use crate::error::{CoreError, Result};
use crate::models::{date_min, normalize_orcid, strip_provider_prefix, PaperMetadata};
use crate::op::BoxFuture;

const ID_PREFIX: &str = "inspire:";
const API: &str = "https://inspirehep.net/api/literature";

/// The metadata `parse` reads; a whole record can run to megabytes.
const FIELDS: &str = "control_number,titles.title,authors.full_name,authors.ids,abstracts.value,\
    dois.value,primary_arxiv_category,inspire_categories.term,earliest_date,publication_info";

#[linkme::distributed_slice(SOURCES)]
static INSPIRE: &'static dyn Source = &Inspire;

struct Inspire;

impl Source for Inspire {
    fn name(&self) -> &'static str {
        "inspire"
    }
    fn label(&self) -> &'static str {
        "INSPIRE"
    }
    fn rank(&self) -> u32 {
        60
    }
    fn id_prefix(&self) -> &'static str {
        ID_PREFIX
    }
    /// The record id in `1124337`, `inspire:1124337` or a literature URL.
    fn canonical_id(&self, id: &str) -> Result<String> {
        let bare = strip_provider_prefix(id, ID_PREFIX);
        let bare = match bare.split_once("inspirehep.net/literature/") {
            Some((_, rest)) => rest.trim_end_matches('/'),
            None => bare,
        };
        if bare.is_empty() || !bare.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CoreError::Validation(format!(
                "Invalid INSPIRE record ID: '{id}'"
            )));
        }
        Ok(bare.to_string())
    }
    fn fetch(&self, cx: Ctx, id: String) -> BoxFuture<Result<PaperMetadata>> {
        Box::pin(async move {
            // By search: the single-record endpoint can't select fields.
            query(&format!("recid:{id}"), 1, "", &cx.data_dir)
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| CoreError::NotFound(format!("Paper '{id}' not found on INSPIRE.")))
        })
    }
    fn search(&self) -> Option<&dyn Search> {
        Some(self)
    }
    fn host_policy(&self) -> Option<&dyn HostPolicy> {
        Some(self)
    }
}

impl HostPolicy for Inspire {
    fn hosts(&self) -> &'static [&'static str] {
        &["inspirehep.net"]
    }
    /// Documented limit: 15 requests per 5 s per IP.
    fn spacing(&self) -> Duration {
        Duration::from_millis(350)
    }
}

impl Search for Inspire {
    fn sorts(&self) -> &'static [Sort] {
        SORTS
    }
    fn run(
        &self,
        cx: Ctx,
        q: String,
        max: u32,
        sort: String,
    ) -> BoxFuture<Result<Vec<PaperMetadata>>> {
        Box::pin(async move {
            let by = Sort::find(SORTS, &sort).map_or("", |s| s.by);
            query(&q, max, by, &cx.data_dir).await
        })
    }
}

/// No `sort` is its relevance order.
const SORTS: &[Sort] = &[
    Sort::new("relevance", "Relevance", "", ""),
    Sort::new("newest", "Newest", "mostrecent", ""),
    Sort::new("citations", "Most cited", "mostcited", ""),
];

async fn query(q: &str, size: u32, sort: &str, data_dir: &Path) -> Result<Vec<PaperMetadata>> {
    let mut url = reqwest::Url::parse(API).expect("static URL");
    url.query_pairs_mut()
        .append_pair("q", q)
        .append_pair("size", &size.to_string())
        .append_pair("fields", FIELDS);
    if !sort.is_empty() {
        url.query_pairs_mut().append_pair("sort", sort);
    }
    let resp = http::source_get(&Inspire, url.as_str(), data_dir).await?;
    if resp.status() != reqwest::StatusCode::OK {
        let status = resp.status().as_u16();
        return Err(CoreError::Upstream(format!(
            "INSPIRE failed: HTTP {status}"
        )));
    }
    let body = resp
        .bytes()
        .await
        .map_err(|e| CoreError::Upstream(format!("INSPIRE read body: {e}")))?;
    parse(&body)
}

fn parse(body: &[u8]) -> Result<Vec<PaperMetadata>> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| CoreError::Upstream(format!("INSPIRE bad reply: {e}")))?;
    let hits = v["hits"]["hits"]
        .as_array()
        .ok_or_else(|| CoreError::Upstream("INSPIRE bad reply: no hits".into()))?;
    Ok(hits.iter().filter_map(|h| record(&h["metadata"])).collect())
}

/// One record; `None` without an id or a title.
fn record(m: &Value) -> Option<PaperMetadata> {
    let id = m["control_number"].as_i64()?;
    let title = m["titles"][0]["title"].as_str()?;
    let (authors, orcids) = m["authors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| Some((given_first(a["full_name"].as_str()?), orcid(a))))
        .unzip();
    let text = |v: &Value| v.as_str().map(str::to_string);
    Some(PaperMetadata {
        source_id: format!("{ID_PREFIX}{id}"),
        version: 1,
        title: title.split_whitespace().collect::<Vec<_>>().join(" "),
        authors,
        published: m["earliest_date"]
            .as_str()
            .and_then(partial_date)
            .unwrap_or_else(date_min),
        updated: None,
        summary: text(&m["abstracts"][0]["value"]).unwrap_or_default(),
        category: text(&m["primary_arxiv_category"][0])
            .or_else(|| text(&m["inspire_categories"][0]["term"])),
        categories: None,
        doi: text(&m["dois"][0]["value"]),
        journal_ref: journal_ref(&m["publication_info"][0]),
        comment: None,
        url: Some(format!("https://inspirehep.net/literature/{id}")),
        tags: None,
        source: Some("inspire".into()),
        author_orcids: Some(orcids),
    })
}

fn orcid(author: &Value) -> Option<String> {
    author["ids"]
        .as_array()?
        .iter()
        .find(|i| i["schema"] == "ORCID")
        .and_then(|i| normalize_orcid(i["value"].as_str()?))
}

/// `YYYY[-MM[-DD]]`; missing parts are 1.
fn partial_date(s: &str) -> Option<NaiveDate> {
    let mut parts = s.split('-');
    let year = parts.next()?.parse().ok()?;
    let mut part = || parts.next().map_or(Some(1), |p| p.parse().ok());
    NaiveDate::from_ymd_opt(year, part()?, part()?)
}

/// `J.Test 7 (2013) 12`, as far as it is known.
fn journal_ref(p: &Value) -> Option<String> {
    let mut out = p["journal_title"].as_str()?.to_string();
    if let Some(volume) = p["journal_volume"].as_str() {
        out += &format!(" {volume}");
    }
    if let Some(year) = p["year"].as_i64() {
        out += &format!(" ({year})");
    }
    if let Some(page) = p["page_start"].as_str().or(p["artid"].as_str()) {
        out += &format!(" {page}");
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_search_reply_and_skips_untitled_records() {
        let found = parse(include_bytes!("testdata/inspire/search.json")).unwrap();
        assert_eq!(found.len(), 1);
        let m = &found[0];
        assert_eq!(m.source_id, "inspire:1000001");
        assert_eq!(m.title, "A test of things");
        assert_eq!(m.authors, ["Jane Doe", "Collider"]);
        let orcids = m.author_orcids.as_ref().unwrap();
        assert_eq!(orcids[0].as_deref(), Some("0000-0002-1825-0097"));
        assert_eq!(orcids[1], None);
        assert_eq!(m.published, NaiveDate::from_ymd_opt(2012, 7, 1).unwrap());
        assert_eq!(m.doi.as_deref(), Some("10.1000/three"));
        assert_eq!(m.category.as_deref(), Some("hep-th"));
        assert_eq!(m.journal_ref.as_deref(), Some("J.Test 7 (2013) 12"));
    }

    #[test]
    fn ids_come_in_any_form() {
        for id in ["42", "inspire:42", "https://inspirehep.net/literature/42"] {
            assert_eq!(Inspire.canonical_id(id).unwrap(), "42");
        }
        assert!(Inspire.canonical_id("42 or a:x").is_err());
    }
}
