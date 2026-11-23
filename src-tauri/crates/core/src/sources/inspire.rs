//! INSPIRE HEP source: the literature search of inspirehep.net's REST API.

use std::path::Path;
use std::time::Duration;

use chrono::NaiveDate;
use junc_opt::GET;
use serde::Deserialize;

use super::http::{self, ApiCommand};
use super::reply::{Each, Lenient};
use super::{given_first, strip_tags, Ctx, HostPolicy, Search, Sort, Source, SOURCES};
use crate::error::{CoreError, Result};
use crate::models::{date_min, normalize_orcid, strip_provider_prefix, PaperMetadata};
use crate::op::BoxFuture;

const ID_PREFIX: &str = "inspire:";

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

#[derive(GET)]
#[endpoint(GET "/api/literature", host = "https://inspirehep.net", reply = Found)]
struct Literature<'a> {
    q: &'a str,
    size: u32,
    fields: &'static str,
    sort: Option<&'a str>,
}

#[derive(Deserialize)]
struct Found {
    hits: Hits,
}

#[derive(Deserialize)]
struct Hits {
    hits: Vec<Lenient<Hit>>,
}

#[derive(Deserialize)]
struct Hit {
    metadata: Record,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Record {
    control_number: Lenient<i64>,
    titles: Each<Text>,
    authors: Each<Author>,
    abstracts: Each<Text>,
    dois: Each<Text>,
    primary_arxiv_category: Each<String>,
    inspire_categories: Each<Text>,
    earliest_date: Lenient<String>,
    publication_info: Each<Publication>,
}

#[derive(Deserialize)]
struct Text {
    #[serde(alias = "title", alias = "term")]
    value: String,
}

#[derive(Deserialize)]
struct Author {
    full_name: String,
    #[serde(default)]
    ids: Each<Id>,
}

#[derive(Deserialize)]
struct Id {
    schema: String,
    #[serde(default)]
    value: Lenient<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Publication {
    journal_title: Lenient<String>,
    journal_volume: Lenient<String>,
    year: Lenient<i64>,
    page_start: Lenient<String>,
    artid: Lenient<String>,
}

async fn query(q: &str, size: u32, sort: &str, data_dir: &Path) -> Result<Vec<PaperMetadata>> {
    let request = Literature {
        q,
        size,
        fields: FIELDS,
        sort: Some(sort).filter(|s| !s.is_empty()),
    };
    Ok(http::fetch(&request, data_dir, "INSPIRE").await?.papers())
}

impl Found {
    /// A record without an id or a title is left out.
    fn papers(&self) -> Vec<PaperMetadata> {
        let hits = self.hits.hits.iter().filter_map(|h| h.as_ref());
        hits.filter_map(|h| h.metadata.paper()).collect()
    }
}

impl Record {
    /// `None` without an id or a title.
    fn paper(&self) -> Option<PaperMetadata> {
        let id = (*self.control_number)?;
        let title = strip_tags(&self.titles.first()?.value);
        let summary = strip_tags(self.abstracts.first().map_or("", |a| &a.value));
        let (authors, orcids) = self
            .authors
            .each()
            .map(|a| (given_first(&a.full_name), a.orcid()))
            .unzip();
        let term = || self.inspire_categories.first().map(|c| c.value.clone());
        Some(PaperMetadata {
            source_id: format!("{ID_PREFIX}{id}"),
            version: 1,
            title: title.split_whitespace().collect::<Vec<_>>().join(" "),
            authors,
            published: self
                .earliest_date
                .as_deref()
                .and_then(partial_date)
                .unwrap_or_else(date_min),
            updated: None,
            summary: summary.trim().to_string(),
            category: self.primary_arxiv_category.first().cloned().or_else(term),
            categories: None,
            doi: self.dois.first().map(|d| d.value.clone()),
            journal_ref: self
                .publication_info
                .first()
                .and_then(Publication::journal_ref),
            comment: None,
            url: Some(format!("https://inspirehep.net/literature/{id}")),
            tags: None,
            source: Some("inspire".into()),
            author_orcids: Some(orcids),
        })
    }
}

impl Author {
    fn orcid(&self) -> Option<String> {
        let id = self.ids.each().find(|i| i.schema == "ORCID")?;
        normalize_orcid(id.value.as_deref()?)
    }
}

/// `YYYY[-MM[-DD]]`; missing parts are 1.
fn partial_date(s: &str) -> Option<NaiveDate> {
    let mut parts = s.split('-');
    let year = parts.next()?.parse().ok()?;
    let mut part = || parts.next().map_or(Some(1), |p| p.parse().ok());
    NaiveDate::from_ymd_opt(year, part()?, part()?)
}

impl Publication {
    /// `J.Test 7 (2013) 12`, as far as it is known.
    fn journal_ref(&self) -> Option<String> {
        let mut out = self.journal_title.clone()?;
        if let Some(volume) = &*self.journal_volume {
            out += &format!(" {volume}");
        }
        if let Some(year) = &*self.year {
            out += &format!(" ({year})");
        }
        if let Some(page) = self.page_start.as_ref().or(self.artid.as_ref()) {
            out += &format!(" {page}");
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_search_reply_and_skips_untitled_records() {
        let reply = include_bytes!("testdata/inspire/search.json");
        let found = serde_json::from_slice::<Found>(reply).unwrap().papers();
        assert_eq!(found.len(), 1);
        let m = &found[0];
        assert_eq!(m.source_id, "inspire:1000001");
        assert_eq!(m.title, "A test of things");
        assert_eq!(
            m.summary,
            "We test $x < y$ in (3+1) dimensions at mean <pT> and $a > b$."
        );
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
