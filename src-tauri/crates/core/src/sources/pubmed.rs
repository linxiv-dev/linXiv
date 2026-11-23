//! PubMed source: NCBI E-utilities, `esearch` for ids and `efetch` for records.

use std::path::Path;
use std::time::Duration;

use chrono::{Datelike, NaiveDate};
use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::Value;

use super::feed::{attr, handle_general_ref_event};
use super::{http, Ctx, HostPolicy, Search, Sort, Source, SOURCES};
use crate::error::{CoreError, Result};
use crate::models::{date_min, normalize_orcid, strip_provider_prefix, PaperMetadata};
use crate::op::BoxFuture;

const ID_PREFIX: &str = "pubmed:";
const API: &str = "https://eutils.ncbi.nlm.nih.gov/entrez/eutils";

#[linkme::distributed_slice(SOURCES)]
static PUBMED: &'static dyn Source = &Pubmed;

struct Pubmed;

impl Source for Pubmed {
    fn name(&self) -> &'static str {
        "pubmed"
    }
    fn label(&self) -> &'static str {
        "PubMed"
    }
    fn rank(&self) -> u32 {
        40
    }
    fn id_prefix(&self) -> &'static str {
        ID_PREFIX
    }
    /// The PMID in `123`, `pubmed:123` or a PubMed URL.
    fn canonical_id(&self, id: &str) -> Result<String> {
        let bare = strip_provider_prefix(id, ID_PREFIX);
        let bare = match bare.split_once("pubmed.ncbi.nlm.nih.gov/") {
            Some((_, rest)) => rest.trim_end_matches('/'),
            None => bare,
        };
        if bare.is_empty() || !bare.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CoreError::Validation(format!("Invalid PubMed ID: '{id}'")));
        }
        Ok(bare.to_string())
    }
    fn fetch(&self, cx: Ctx, id: String) -> BoxFuture<Result<PaperMetadata>> {
        Box::pin(async move {
            records(&id, &cx.data_dir)
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| CoreError::NotFound(format!("Paper '{id}' not found on PubMed.")))
        })
    }
    fn search(&self) -> Option<&dyn Search> {
        Some(self)
    }
    fn host_policy(&self) -> Option<&dyn HostPolicy> {
        Some(self)
    }
}

impl HostPolicy for Pubmed {
    fn hosts(&self) -> &'static [&'static str] {
        &["eutils.ncbi.nlm.nih.gov"]
    }
    /// Documented limit: 3 requests per second per IP without an API key.
    fn spacing(&self) -> Duration {
        Duration::from_millis(350)
    }
}

impl Search for Pubmed {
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
        Box::pin(async move {
            let by = Sort::find(SORTS, &sort).map_or("relevance", |s| s.by);
            let params = [
                ("db", "pubmed"),
                ("retmode", "json"),
                ("retmax", &max.to_string()),
                ("sort", by),
                ("term", &query),
            ];
            let ids = parse_ids(&get("esearch.fcgi", &params, &cx.data_dir).await?)?;
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            records(&ids.join(","), &cx.data_dir).await
        })
    }
}

const SORTS: &[Sort] = &[
    Sort::new("relevance", "Relevance", "relevance", ""),
    Sort::new("newest", "Newest", "pub_date", ""),
];

async fn records(ids: &str, data_dir: &Path) -> Result<Vec<PaperMetadata>> {
    let params = [("db", "pubmed"), ("retmode", "xml"), ("id", ids)];
    parse(&get("efetch.fcgi", &params, data_dir).await?)
}

async fn get(tool: &str, params: &[(&str, &str)], data_dir: &Path) -> Result<Vec<u8>> {
    let url = reqwest::Url::parse_with_params(&format!("{API}/{tool}"), params)
        .map_err(|e| CoreError::Upstream(format!("PubMed URL: {e}")))?;
    let resp = http::source_get(&Pubmed, url.as_str(), data_dir).await?;
    if resp.status() != reqwest::StatusCode::OK {
        let status = resp.status().as_u16();
        return Err(CoreError::Upstream(format!("PubMed failed: HTTP {status}")));
    }
    let body = resp
        .bytes()
        .await
        .map_err(|e| CoreError::Upstream(format!("PubMed read body: {e}")))?;
    Ok(body.to_vec())
}

fn parse_ids(body: &[u8]) -> Result<Vec<String>> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| CoreError::Upstream(format!("PubMed bad reply: {e}")))?;
    let ids = v["esearchresult"]["idlist"]
        .as_array()
        .ok_or_else(|| CoreError::Upstream("PubMed bad reply: no id list".into()))?;
    Ok(ids
        .iter()
        .filter_map(|i| i.as_str().map(str::to_string))
        .collect())
}

/// An element still open: its name, the one attribute read off it, its text so far.
struct Open {
    name: String,
    kind: String,
    text: String,
}

#[derive(Default)]
struct Article {
    pmid: String,
    title: String,
    journal: String,
    doi: Option<String>,
    parts: Vec<String>,
    authors: Vec<(String, Option<String>)>,
    given: String,
    family: String,
    collective: String,
    orcid: Option<String>,
    year: String,
    month: String,
    day: String,
}

/// Parse an `efetch` reply: one record per `<PubmedArticle>` with a PMID and a title.
fn parse(xml: &[u8]) -> Result<Vec<PaperMetadata>> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut open: Vec<Open> = Vec::new();
    let mut cur = Article::default();
    let mut out = Vec::new();
    loop {
        let event = reader
            .read_event_into(&mut buf)
            .map_err(|e| CoreError::Upstream(format!("PubMed bad XML: {e}")))?;
        match event {
            Event::Start(e) => {
                let kind = [&b"EIdType"[..], b"IdType", b"Label", b"Source"];
                open.push(Open {
                    name: String::from_utf8_lossy(e.name().as_ref()).into_owned(),
                    kind: kind.iter().find_map(|k| attr(&e, k)).unwrap_or_default(),
                    text: String::new(),
                });
            }
            Event::Text(e) => {
                if let (Some(top), Ok(t)) = (open.last_mut(), e.decode()) {
                    top.text.push_str(&t);
                }
            }
            Event::GeneralRef(e) => {
                if let Some(top) = open.last_mut() {
                    handle_general_ref_event(&e, &mut top.text);
                }
            }
            Event::End(_) => {
                let path: Vec<&str> = open.iter().skip(2).map(|o| o.name.as_str()).collect();
                let path = path.join("/");
                let Some(done) = open.pop() else { continue };
                if done.name == "PubmedArticle" {
                    out.extend(std::mem::take(&mut cur).finish());
                } else {
                    cur.set(&path, &done);
                }
                // Inline markup (`<i>`, `<sup>`) is part of the text around it.
                if let Some(parent) = open.last_mut() {
                    parent.text.push_str(&done.text);
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

impl Article {
    /// Take one closed element, by its path under `<PubmedArticle>`.
    fn set(&mut self, path: &str, e: &Open) {
        let text = e.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let path = path.strip_prefix("MedlineCitation/").unwrap_or(path);
        match path.strip_prefix("Article/").unwrap_or(path) {
            "PMID" => self.pmid = text,
            "ArticleTitle" => self.title = text,
            "Journal/Title" => self.journal = text,
            "Journal/JournalIssue/PubDate/Year" => self.year = text,
            "Journal/JournalIssue/PubDate/Month" => self.month = text,
            "Journal/JournalIssue/PubDate/Day" => self.day = text,
            // "2014 Nov-Dec" or "2014-2015"
            "Journal/JournalIssue/PubDate/MedlineDate" => {
                let mut words = text.split([' ', '-']);
                self.year = words.next().unwrap_or_default().to_string();
                self.month = words.next().unwrap_or_default().to_string();
            }
            "Abstract/AbstractText" if e.kind.is_empty() => self.parts.push(text),
            "Abstract/AbstractText" => self.parts.push(format!("{}: {text}", e.kind)),
            "ELocationID" if e.kind == "doi" => self.doi = Some(text),
            "PubmedData/ArticleIdList/ArticleId" if e.kind == "doi" => {
                self.doi.get_or_insert(text);
            }
            "AuthorList/Author/ForeName" => self.given = text,
            "AuthorList/Author/LastName" => self.family = text,
            "AuthorList/Author/CollectiveName" => self.collective = text,
            "AuthorList/Author/Identifier" if e.kind == "ORCID" => {
                self.orcid = normalize_orcid(&text);
            }
            "AuthorList/Author" => {
                let given = std::mem::take(&mut self.given);
                let family = std::mem::take(&mut self.family);
                let person = format!("{given} {family}").trim().to_string();
                let name = [std::mem::take(&mut self.collective), person]
                    .into_iter()
                    .find(|n| !n.is_empty());
                let orcid = self.orcid.take();
                self.authors.extend(name.map(|n| (n, orcid)));
            }
            _ => {}
        }
    }

    fn finish(self) -> Option<PaperMetadata> {
        if self.pmid.is_empty() || self.title.is_empty() {
            return None;
        }
        let published = self.date().unwrap_or_else(date_min);
        // MEDLINE titles end with a period.
        let title = match self.title.strip_suffix('.') {
            Some(t) if !t.ends_with('.') => t.to_string(),
            _ => self.title,
        };
        let (authors, orcids) = self.authors.into_iter().unzip();
        Some(PaperMetadata {
            source_id: format!("{ID_PREFIX}{}", self.pmid),
            version: 1,
            title,
            authors,
            published,
            updated: None,
            summary: self.parts.join("\n\n"),
            category: Some(self.journal).filter(|j| !j.is_empty()),
            categories: None,
            doi: self.doi,
            journal_ref: None,
            comment: None,
            url: Some(format!("https://pubmed.ncbi.nlm.nih.gov/{}/", self.pmid)),
            tags: None,
            source: Some("pubmed".into()),
            author_orcids: Some(orcids),
        })
    }

    /// A month is a number or a name; what is missing is 1.
    fn date(&self) -> Option<NaiveDate> {
        let month = match self.month.parse() {
            Ok(m) => m,
            Err(_) => self.month.get(..3).map_or(1, month_number),
        };
        let first = NaiveDate::from_ymd_opt(self.year.parse().ok()?, month, 1)?;
        let day = self.day.parse().ok().and_then(|d| first.with_day(d));
        Some(day.unwrap_or(first))
    }
}

fn month_number(name: &str) -> u32 {
    name.parse::<chrono::Month>()
        .map_or(1, |m| m.number_from_month())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_records_with_markup_and_both_date_forms() {
        let found = parse(include_bytes!("testdata/pubmed/efetch.xml")).unwrap();
        let [a, b] = &found[..] else {
            panic!("{found:?}")
        };
        assert_eq!(a.source_id, "pubmed:1234567");
        assert_eq!(a.title, "Growth of E. coli & friends");
        assert_eq!(a.authors, ["Jane Doe", "Test Consortium"]);
        let orcids = a.author_orcids.as_ref().unwrap();
        assert_eq!(orcids[0].as_deref(), Some("0000-0002-1825-0097"));
        assert_eq!(a.published, NaiveDate::from_ymd_opt(2015, 5, 28).unwrap());
        assert_eq!(a.summary, "BACKGROUND: Cells 2 grow.\n\nRESULTS: They do.");
        assert_eq!(a.doi.as_deref(), Some("10.1000/one"));
        assert_eq!(a.category.as_deref(), Some("Journal of Tests"));

        assert_eq!(
            (b.title.as_str(), &b.authors[..]),
            ("Plain title", &["Solo".to_string()][..])
        );
        assert_eq!(b.published, NaiveDate::from_ymd_opt(2014, 11, 1).unwrap());
        assert_eq!(b.doi.as_deref(), Some("10.1000/two"));
    }

    #[test]
    fn parses_an_id_list_and_refuses_an_error_reply() {
        let ids = parse_ids(br#"{"esearchresult": {"idlist": ["1", "2"]}}"#).unwrap();
        assert_eq!(ids, ["1", "2"]);
        assert!(parse_ids(br#"{"esearchresult": {"ERROR": "x"}}"#).is_err());
    }
}
