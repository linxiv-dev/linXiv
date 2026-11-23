//! Source ops: list, search and fetch over any registered source; DOI resolve and save.
//!
//! Every run awaits the network with no DB lock held. Any 5xx-class source failure
//! is a 502 ([`CoreError::Upstream`]); 4xx errors (not found, bad input) keep theirs.

use chrono::NaiveDate;
use clap::{ArgAction, Args};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::models::{DoiSaveResponse, PaperMetadata, SearchResultOut};
use crate::op::{register_op, Host, Op};
use crate::service::{files, paper, source};
use crate::sources::{self, QuerySyntax, Sort, SourceName};

/// What one source is and can do.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct SourceInfo {
    /// The `source` value every other op takes.
    pub name: &'static str,
    pub label: &'static str,
    /// Used when no source is named.
    pub default: bool,
    /// Namespace of its stored ids.
    pub id_prefix: &'static str,
    /// Settings key of its contact address, if it takes one.
    pub mailto_key: Option<&'static str>,
    /// Null when it has no keyword search.
    pub search: Option<SearchInfo>,
    /// `version check` polls its papers.
    pub versions: bool,
    /// `paper full-text` can fetch its papers' text.
    pub full_text: bool,
    /// Its PDF links stream through the app.
    pub pdfs: bool,
    /// The `kind` that `paper recognize` gives its ids; null when it can't tell them.
    pub id_kind: Option<String>,
    /// It looks papers up by DOI.
    pub by_doi: bool,
    /// What the DOIs it issues start with, if it issues any.
    pub doi_prefix: Option<&'static str>,
}

/// How one source's keyword search works.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct SearchInfo {
    pub sorts: &'static [Sort],
    /// Null when it takes plain keywords only.
    pub syntax: Option<QuerySyntax>,
}

/// Every paper source and what it can do.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/sources", run = list, remote = Read)]
pub struct SourceList {}

pub fn list(_: &Connection) -> Result<Vec<SourceInfo>> {
    let info = |s: &SourceName| SourceInfo {
        name: s.name(),
        label: s.label(),
        default: *s == SourceName::default(),
        id_prefix: s.id_prefix(),
        mailto_key: s.mailto_key(),
        search: s.search().map(|s| SearchInfo {
            sorts: s.sorts(),
            syntax: s.syntax(),
        }),
        versions: s.versions().is_some(),
        full_text: s.full_text().is_some(),
        pdfs: s.pdfs().is_some(),
        id_kind: s.ids().map(|_| s.id_kind()),
        by_doi: s.by_doi().is_some(),
        doi_prefix: s.doi_issuer().map(|d| d.prefix()),
    };
    Ok(sources::all().iter().map(info).collect())
}

/// [`SourceFetch`] reply.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct FetchedPaper {
    pub paper: SearchResultOut,
    pub saved: bool,
    /// Namespaced id, e.g. "arxiv:2204.12985": the stored one when saved, else the fetched one.
    pub source_id: String,
    /// Old top-level metadata, kept for one release.
    #[serde(flatten)]
    #[ts(skip)]
    pub old: OldFetchKeys,
}

/// [`PaperMetadata`] without the `source_id` that [`FetchedPaper`] has its own of.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct OldFetchKeys {
    pub version: i64,
    pub title: String,
    pub authors: Vec<String>,
    pub published: NaiveDate,
    pub updated: Option<NaiveDate>,
    pub summary: String,
    pub category: Option<String>,
    pub categories: Option<Vec<String>>,
    pub doi: Option<String>,
    pub journal_ref: Option<String>,
    pub comment: Option<String>,
    pub url: Option<String>,
    pub tags: Option<Vec<String>>,
    pub source: Option<String>,
    pub author_orcids: Option<Vec<Option<String>>>,
}

impl From<PaperMetadata> for OldFetchKeys {
    fn from(m: PaperMetadata) -> Self {
        // No `..`: a metadata field added before this goes must be decided here.
        let PaperMetadata {
            source_id: _,
            version,
            title,
            authors,
            published,
            updated,
            summary,
            category,
            categories,
            doi,
            journal_ref,
            comment,
            url,
            tags,
            source,
            author_orcids,
        } = m;
        Self {
            version,
            title,
            authors,
            published,
            updated,
            summary,
            category,
            categories,
            doi,
            journal_ref,
            comment,
            url,
            tags,
            source,
            author_orcids,
        }
    }
}

/// Keep a source's 4xx errors; anything else is an upstream failure (502).
fn upstream(e: CoreError) -> CoreError {
    if e.http_status() < 500 {
        e
    } else {
        CoreError::Upstream(e.to_string())
    }
}

fn required<'a>(name: &str, value: &'a str) -> Result<&'a str> {
    match value.trim() {
        "" => Err(CoreError::Validation(format!("{name} must not be empty"))),
        v => Ok(v),
    }
}

fn default_max_results() -> i64 {
    10
}

fn default_sort() -> String {
    "relevance".into()
}

fn default_true() -> bool {
    true
}

/// Search a source by keyword; read-only (`paper saved` reports library hits).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/sources/{source}/search", verb = search, run = search, remote = Provider,
     alias(search), alias("/api/{source}/search"), alias(mcp = search_papers))]
pub struct SourceSearch {
    /// Which source.
    #[arg(long, default_value_t)]
    #[serde(default)]
    #[ts(as = "String")]
    pub source: SourceName,
    /// Search query.
    pub query: String,
    /// Most results, 1 to 100.
    #[arg(long = "max", default_value_t = default_max_results())]
    #[serde(default = "default_max_results")]
    #[ts(as = "Option<i64>", optional)]
    pub max_results: i64,
    /// One of the sorts `source list` gives for the source.
    #[arg(long, default_value_t = default_sort())]
    #[serde(default = "default_sort")]
    #[ts(as = "Option<String>", optional)]
    pub sort: String,
}

pub async fn search(_: Host, p: SourceSearch) -> Result<Vec<SearchResultOut>> {
    let query = required("query", &p.query)?;
    // The value is sent upstream as a u32: a negative would wrap to a huge page.
    if !(1..=100).contains(&p.max_results) {
        return Err(CoreError::Validation(
            "max_results must be between 1 and 100".into(),
        ));
    }
    let results = source::search(p.source, query, p.max_results as u32, &p.sort)
        .await
        .map_err(upstream)?;
    Ok(results.into_iter().map(SearchResultOut::from).collect())
}

/// Fetch one paper's metadata by id from a source, saving it unless told not to.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/sources/{source}/fetch", verb = fetch, run = fetch, remote = Provider,
     alias(fetch), alias("/api/{source}/fetch"), alias(mcp = fetch_paper))]
pub struct SourceFetch {
    /// Which source.
    #[arg(long, default_value_t)]
    #[serde(default)]
    #[ts(skip)]
    pub source: SourceName,
    /// Paper id at the source, e.g. 2204.12985 or W3123456789.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Save to the library (`--no-save` skips it).
    #[arg(long = "no-save", action = ArgAction::SetFalse)]
    #[serde(default = "default_true")]
    #[ts(optional, as = "Option<bool>")]
    pub save: bool,
}

pub async fn fetch(host: Host, p: SourceFetch) -> Result<FetchedPaper> {
    let id = required("source_id", &p.source_id)?;
    let meta = source::fetch(p.source, id).await.map_err(upstream)?;
    let stored = match p.save {
        // Idempotent (INSERT OR IGNORE): re-fetching a stored paper can't conflict.
        true => Some(host.db.with(|c| p.source.save(c, &meta))?.0),
        false => None,
    };
    Ok(fetched(meta, stored))
}

fn fetched(meta: PaperMetadata, stored: Option<String>) -> FetchedPaper {
    FetchedPaper {
        paper: SearchResultOut::from(meta.clone()),
        saved: stored.is_some(),
        source_id: stored.unwrap_or_else(|| meta.source_id.clone()),
        old: meta.into(),
    }
}

/// Resolve a DOI to paper metadata without saving it.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/doi/resolve", verb = resolve, run = resolve, remote = Provider,
     alias(mcp = resolve_doi))]
pub struct DoiResolve {
    /// The DOI, e.g. 10.1000/xyz.
    pub doi: String,
}

pub async fn resolve(_: Host, p: DoiResolve) -> Result<PaperMetadata> {
    source::resolve_doi(required("doi", &p.doi)?).await
}

/// Resolve a DOI and save the paper; with `pdf_url`, also try that PDF (a miss never fails).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/doi/save", verb = save, run = save, remote = Provider,
     alias(mcp = save_doi, without(pdf_url)))]
#[ts(optional_fields = nullable)]
pub struct DoiSave {
    /// The DOI, e.g. 10.1000/xyz.
    pub doi: String,
    /// Publisher PDF link to try after the save.
    #[arg(long)]
    #[serde(default)]
    pub pdf_url: Option<String>,
}

pub async fn save(host: Host, p: DoiSave) -> Result<DoiSaveResponse> {
    let meta = source::resolve_doi(required("doi", &p.doi)?).await?;
    let (sid, ver) = host
        .db
        .with(|c| paper::save_paper_metadata(c, &meta, None))?;
    let pdf_saved = match p.pdf_url.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(url) => {
            let fetched = match config::UserSettings::load() {
                Ok(s) => {
                    let max = s.pdf_save_limit_bytes();
                    files::download_pdf(&host.pdf_dir, &sid, ver, url, max).await
                }
                Err(e) => Err(e),
            };
            Some(
                host.db
                    .with(|c| files::keep_fetched_pdf(c, &sid, ver, fetched)),
            )
        }
    };
    Ok(DoiSaveResponse {
        metadata: meta,
        saved: true,
        pdf_saved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetched_paper_keeps_the_old_top_level_keys() {
        let meta = crate::test_support::meta("arxiv:2204.12985", 1);
        let mut want = serde_json::to_value(&meta).unwrap();
        let text = serde_json::to_string(&fetched(meta, None)).unwrap();
        let got: serde_json::Value = serde_json::from_str(&text).unwrap();
        want["saved"] = false.into();
        want["paper"] = got["paper"].clone();
        assert_eq!(got, want);
    }

    #[test]
    fn fetched_paper_source_id_is_namespaced() {
        let reply = |stored: Option<&str>| {
            let meta = crate::test_support::meta("pubmed:42", 1);
            let f = fetched(meta, stored.map(String::from));
            (f.saved, f.source_id)
        };
        assert_eq!(reply(None), (false, "pubmed:42".into()));
        assert_eq!(reply(Some("doi:10.1/x")), (true, "doi:10.1/x".into()));
    }

    #[test]
    fn upstream_keeps_4xx_and_turns_the_rest_into_502() {
        assert_eq!(upstream(CoreError::NotFound("x".into())).http_status(), 404);
        assert_eq!(upstream(CoreError::Internal("x".into())).http_status(), 502);
    }
}
