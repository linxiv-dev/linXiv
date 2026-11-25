//! PubMed source: NCBI E-utilities, `esearch` for ids and `efetch` for records.

use std::path::Path;
use std::time::Duration;

use chrono::{Datelike, NaiveDate};
use junc_opt::GET;
use serde::Deserialize;

use super::http::{self, ApiCommand};
use super::reply::{self, Lenient};
use super::{Ctx, HostPolicy, Search, Sort, Source, SOURCES};
use crate::error::{CoreError, Result};
use crate::models::{date_min, normalize_orcid, strip_provider_prefix, PaperMetadata};
use crate::op::BoxFuture;

const ID_PREFIX: &str = "pubmed:";
const HOST: &str = "https://eutils.ncbi.nlm.nih.gov";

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
            let request = Esearch {
                retmax: max,
                sort: by,
                term: query,
            };
            let found = http::fetch(&request, &cx.data_dir, "PubMed").await?;
            let ids = found.ids();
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

#[derive(GET)]
#[endpoint(GET "/entrez/eutils/esearch.fcgi?db=pubmed&retmode=json", host = HOST, reply = Found)]
struct Esearch {
    retmax: u32,
    sort: &'static str,
    term: String,
}

#[derive(GET)]
#[endpoint(GET "/entrez/eutils/efetch.fcgi?db=pubmed&retmode=xml", host = HOST)]
struct Efetch<'a> {
    id: &'a str,
}

#[derive(Deserialize)]
struct Found {
    esearchresult: IdList,
}

#[derive(Deserialize)]
struct IdList {
    idlist: Vec<Lenient<String>>,
}

impl Found {
    fn ids(&self) -> Vec<&str> {
        let ids = &self.esearchresult.idlist;
        ids.iter().filter_map(|i| i.as_deref()).collect()
    }
}

async fn records(ids: &str, data_dir: &Path) -> Result<Vec<PaperMetadata>> {
    let resp = http::send(&Efetch { id: ids }, data_dir).await?;
    parse(&http::body(resp, "PubMed").await?)
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct PubmedArticle {
    medline_citation: Citation,
    pubmed_data: PubmedData,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Citation {
    #[serde(rename = "PMID")]
    pmid: String,
    article: Article,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Article {
    article_title: String,
    journal: Journal,
    #[serde(rename = "Abstract")]
    summary: Abstract,
    #[serde(rename = "ELocationID")]
    locations: Vec<Labelled>,
    author_list: Authors,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Journal {
    title: String,
    journal_issue: Issue,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Issue {
    pub_date: PubDate,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct PubDate {
    year: String,
    month: String,
    day: String,
    medline_date: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Abstract {
    abstract_text: Vec<Labelled>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Authors {
    author: Vec<Author>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Author {
    fore_name: String,
    last_name: String,
    collective_name: String,
    identifier: Vec<Labelled>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct PubmedData {
    article_id_list: Ids,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Ids {
    article_id: Vec<Labelled>,
}

/// Text and the attribute that says what it is.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Labelled {
    #[serde(
        rename = "@EIdType",
        alias = "@IdType",
        alias = "@Label",
        alias = "@Source"
    )]
    kind: String,
    #[serde(rename = "$text")]
    text: String,
}

fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parse an `efetch` reply: one record per `<PubmedArticle>` with a PMID and a title.
fn parse(xml: &[u8]) -> Result<Vec<PaperMetadata>> {
    let leaves = ["ArticleTitle", "AbstractText"];
    let articles = reply::elements::<PubmedArticle>(xml, &["PubmedArticle"], &leaves);
    let mut out = Vec::new();
    for article in articles {
        let article = article.map_err(|e| CoreError::Upstream(format!("PubMed bad XML: {e}")))?;
        out.extend(article.paper());
    }
    Ok(out)
}

impl Author {
    fn name_and_orcid(&self) -> Option<(String, Option<String>)> {
        let person = format!("{} {}", self.fore_name, self.last_name);
        let names = [&self.collective_name, &person].map(|n| words(n));
        let mut orcids = self.identifier.iter().rev();
        let orcid = orcids.find(|i| i.kind == "ORCID");
        Some((
            names.into_iter().find(|n| !n.is_empty())?,
            orcid.and_then(|i| normalize_orcid(&words(&i.text))),
        ))
    }
}

impl PubmedArticle {
    fn paper(&self) -> Option<PaperMetadata> {
        let article = &self.medline_citation.article;
        let (pmid, title) = (&self.medline_citation.pmid, words(&article.article_title));
        if pmid.is_empty() || title.is_empty() {
            return None;
        }
        // MEDLINE titles end with a period.
        let title = match title.strip_suffix('.') {
            Some(t) if !t.ends_with('.') => t.to_string(),
            _ => title,
        };
        let authors = article.author_list.author.iter();
        let (authors, orcids) = authors.filter_map(Author::name_and_orcid).unzip();
        let parts = article.summary.abstract_text.iter();
        let parts: Vec<_> = parts
            .map(|p| match words(&p.text) {
                text if p.kind.is_empty() => text,
                text => format!("{}: {text}", p.kind),
            })
            .collect();
        let dois = article.locations.iter().rev();
        let mut dois = dois.chain(&self.pubmed_data.article_id_list.article_id);
        Some(PaperMetadata {
            source_id: format!("{ID_PREFIX}{pmid}"),
            version: 1,
            title,
            authors,
            published: article.journal.journal_issue.pub_date.date(),
            updated: None,
            summary: parts.join("\n\n"),
            category: Some(words(&article.journal.title)).filter(|j| !j.is_empty()),
            categories: None,
            doi: dois.find(|d| d.kind == "doi").map(|d| words(&d.text)),
            journal_ref: None,
            comment: None,
            url: Some(format!("https://pubmed.ncbi.nlm.nih.gov/{pmid}/")),
            tags: None,
            source: Some("pubmed".into()),
            author_orcids: Some(orcids),
        })
    }
}

impl PubDate {
    /// A month is a number or a name; what is missing is 1.
    fn date(&self) -> NaiveDate {
        // "2014 Nov-Dec" or "2014-2015"
        let mut medline = self.medline_date.split([' ', '-']);
        let mut part = |exact: &'_ str| match self.medline_date.as_str() {
            "" => exact.to_string(),
            _ => medline.next().unwrap_or_default().to_string(),
        };
        let (year, month) = (part(&self.year), part(&self.month));
        let month = match month.parse() {
            Ok(m) => m,
            Err(_) => month.get(..3).map_or(1, month_number),
        };
        let first = year.parse().ok();
        let Some(first) = first.and_then(|y| NaiveDate::from_ymd_opt(y, month, 1)) else {
            return date_min();
        };
        let day = self.day.parse().ok().and_then(|d| first.with_day(d));
        day.unwrap_or(first)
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
        let parse_ids = |body: &str| serde_json::from_str::<Found>(body);
        let found = parse_ids(r#"{"esearchresult": {"idlist": ["1", "2"]}}"#).unwrap();
        assert_eq!(found.ids(), ["1", "2"]);
        assert!(parse_ids(r#"{"esearchresult": {"ERROR": "x"}}"#).is_err());
    }
}
