//! INSPIRE HEP source: the literature search of inspirehep.net's REST API.

use std::time::Duration;

use junc_opt::{Fields, GET};
use serde::Deserialize;

use super::http::{self, ApiCommand};
use super::reply::{Each, Lenient};
use super::{given_first, strip_tags, Ctx, HostPolicy, Search, Sort, Source, SOURCES};
use crate::error::{CoreError, Result};
use crate::models::{
    date_min, normalize_orcid, parse_partial_date, strip_provider_prefix, PaperMetadata,
};

const ID_PREFIX: &str = "inspire:";

#[linkme::distributed_slice(SOURCES)]
static INSPIRE: Source = Source {
    search: Some(Search {
        sorts: SORTS,
        syntax: None,
        run: |cx, q, max, sort| {
            Box::pin(async move {
                let by = Sort::find(SORTS, &sort).map_or("", |s| s.by);
                query(&q, max, by, &cx).await
            })
        },
    }),
    // Documented limit: 15 requests per 5 s per IP.
    host_policy: Some(HostPolicy::new(
        &["inspirehep.net"],
        Duration::from_millis(350),
    )),
    ..Source::new(
        "inspire",
        "INSPIRE",
        60,
        ID_PREFIX,
        canonical_id,
        |cx, id| Box::pin(fetch(cx, id)),
    )
};

/// The record id in `1124337`, `inspire:1124337` or a literature URL.
fn canonical_id(id: &str) -> Result<String> {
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

async fn fetch(cx: Ctx, id: String) -> Result<PaperMetadata> {
    // By search: the single-record endpoint can't select fields.
    query(&format!("recid:{id}"), 1, "", &cx)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::NotFound(format!("Paper '{id}' not found on INSPIRE.")))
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
    fields: String,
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

/// Selected by name in each request; a whole record can run to megabytes.
#[derive(Deserialize, Default, Fields)]
#[serde(default)]
struct Record {
    control_number: Lenient<i64>,
    #[nested]
    titles: Each<Title>,
    #[nested]
    authors: Each<Author>,
    #[nested]
    abstracts: Each<Text>,
    #[nested]
    dois: Each<Text>,
    primary_arxiv_category: Each<String>,
    #[nested]
    inspire_categories: Each<Term>,
    earliest_date: Lenient<String>,
    publication_info: Each<Publication>,
}

#[derive(Deserialize, Fields)]
struct Title {
    title: String,
}

#[derive(Deserialize, Fields)]
struct Text {
    value: String,
}

#[derive(Deserialize, Fields)]
struct Term {
    term: String,
}

#[derive(Deserialize, Fields)]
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

async fn query(q: &str, size: u32, sort: &str, cx: &Ctx) -> Result<Vec<PaperMetadata>> {
    let request = Literature {
        q,
        size,
        fields: Record::paths().join(","),
        sort: Some(sort).filter(|s| !s.is_empty()),
    };
    Ok(http::fetch(&request, cx, "INSPIRE").await?.papers())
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
        let title = strip_tags(&self.titles.first()?.title);
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let summary = strip_tags(self.abstracts.first().map_or("", |a| &a.value));
        let (authors, orcids) = self
            .authors
            .each()
            .map(|a| (given_first(&a.full_name), a.orcid()))
            .unzip();
        let term = || self.inspire_categories.first().map(|c| c.term.clone());
        let published = self.earliest_date.as_deref().and_then(parse_partial_date);
        Some(PaperMetadata {
            category: self.primary_arxiv_category.first().cloned().or_else(term),
            doi: self.dois.first().map(|d| d.value.clone()),
            journal_ref: self
                .publication_info
                .first()
                .and_then(Publication::journal_ref),
            url: Some(format!("https://inspirehep.net/literature/{id}")),
            source: Some("inspire".into()),
            author_orcids: Some(orcids),
            ..PaperMetadata::new(
                format!("{ID_PREFIX}{id}"),
                title,
                authors,
                published.unwrap_or_else(date_min),
                summary.trim(),
            )
        })
    }
}

impl Author {
    fn orcid(&self) -> Option<String> {
        let id = self.ids.each().find(|i| i.schema == "ORCID")?;
        normalize_orcid(id.value.as_deref()?)
    }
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
    use chrono::NaiveDate;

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
    fn the_request_selects_what_is_read() {
        assert_eq!(
            Record::paths().join(","),
            "control_number,titles.title,authors.full_name,authors.ids,abstracts.value,\
             dois.value,primary_arxiv_category,inspire_categories.term,earliest_date,\
             publication_info"
        );
    }

    #[test]
    fn ids_come_in_any_form() {
        for id in ["42", "inspire:42", "https://inspirehep.net/literature/42"] {
            assert_eq!(canonical_id(id).unwrap(), "42");
        }
        assert!(canonical_id("42 or a:x").is_err());
    }
}
