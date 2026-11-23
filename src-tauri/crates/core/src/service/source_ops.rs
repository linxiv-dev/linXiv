//! Source ops: search and fetch from arXiv, OpenAlex and Crossref; DOI resolve and save.
//!
//! Every run awaits the network with no DB lock held. Any 5xx-class source failure
//! is a 502 ([`CoreError::Upstream`]); 4xx errors (not found, bad input) keep theirs.

use std::str::FromStr;

use clap::{ArgAction, Args, ValueEnum};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::formats::is_arxiv_id;
use crate::models::{strip_namespace, DoiSaveResponse, PaperMetadata, SearchResultOut};
use crate::op::{register_op, Host, Op};
use crate::service::{files, paper, source};

/// A paper source backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SourceName {
    #[default]
    Arxiv,
    Openalex,
    Crossref,
}

impl SourceName {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceName::Arxiv => "arxiv",
            SourceName::Openalex => "openalex",
            SourceName::Crossref => "crossref",
        }
    }
}

impl FromStr for SourceName {
    type Err = CoreError;
    fn from_str(s: &str) -> Result<Self> {
        <Self as ValueEnum>::from_str(s, false).map_err(|_| {
            CoreError::Validation(format!(
                "Unknown source '{s}'. Use 'arxiv', 'crossref', or 'openalex'."
            ))
        })
    }
}

/// [`SourceFetch`] reply.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct FetchedPaper {
    pub paper: SearchResultOut,
    pub saved: bool,
    /// Stripped id: the stored id when saved, else the fetched one.
    pub source_id: String,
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
#[derive(Op, Args, Deserialize, JsonSchema)]
#[op(GET "/api/{source}/search", noun = source, verb = search, run = search,
     remote = Provider, alias(search))]
pub struct SourceSearch {
    /// arxiv, openalex or crossref.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    pub source: SourceName,
    /// Search query.
    pub query: String,
    /// Most results, 1 to 100.
    #[arg(long = "max", default_value_t = default_max_results())]
    #[serde(default = "default_max_results")]
    pub max_results: i64,
    /// relevance, newest or oldest; plus lastUpdated (arxiv) or citations (others).
    #[arg(long, default_value_t = default_sort())]
    #[serde(default = "default_sort")]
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
    let allowed: &[&str] = match p.source {
        SourceName::Arxiv => &["relevance", "newest", "oldest", "lastUpdated"],
        SourceName::Openalex => &["relevance", "newest", "oldest", "citations"],
        SourceName::Crossref => &["relevance", "newest", "oldest", "citations"],
    };
    if !allowed.contains(&p.sort.as_str()) {
        return Err(CoreError::Validation(format!(
            "Invalid sort value: {:?}",
            p.sort
        )));
    }
    let results = source::search(p.source.as_str(), query, p.max_results as u32, &p.sort)
        .await
        .map_err(upstream)?;
    Ok(results.into_iter().map(SearchResultOut::from).collect())
}

/// Fetch one paper's metadata by id from a source, saving it unless told not to.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/{source}/fetch", noun = source, verb = fetch, run = fetch,
     remote = Provider, alias(fetch))]
pub struct SourceFetch {
    /// arxiv, openalex or crossref.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    #[ts(skip)]
    pub source: SourceName,
    /// Paper id at the source, e.g. 2204.12985 or W3123456789.
    pub source_id: String,
    /// Save to the library (`--no-save` skips it).
    #[arg(long = "no-save", action = ArgAction::SetFalse)]
    #[serde(default = "default_true")]
    #[ts(optional, as = "Option<bool>")]
    pub save: bool,
}

pub async fn fetch(host: Host, p: SourceFetch) -> Result<FetchedPaper> {
    let id = required("source_id", &p.source_id)?;
    if p.source == SourceName::Arxiv && !is_arxiv_id(id.strip_prefix("arxiv:").unwrap_or(id)) {
        return Err(CoreError::Validation(format!(
            "Invalid arXiv ID format: '{id}'"
        )));
    }
    let meta = source::fetch_by_id(p.source.as_str(), id)
        .await
        .map_err(upstream)?;
    let mut source_id = strip_namespace(&meta.source_id);
    if p.save {
        // Idempotent (INSERT OR IGNORE): re-fetching a stored paper can't conflict.
        let (stored, _) = host
            .db
            .with(|c| paper::save_paper_metadata(c, &meta, None))?;
        source_id = strip_namespace(&stored);
    }
    Ok(FetchedPaper {
        paper: SearchResultOut::from(meta),
        saved: p.save,
        source_id,
    })
}

/// Resolve a DOI to paper metadata without saving it.
#[derive(Op, Args, Deserialize, JsonSchema)]
#[op(GET "/api/doi/resolve", verb = resolve, run = resolve, remote = Provider)]
pub struct DoiResolve {
    /// The DOI, e.g. 10.1000/xyz.
    pub doi: String,
}

pub async fn resolve(_: Host, p: DoiResolve) -> Result<PaperMetadata> {
    source::resolve_doi(required("doi", &p.doi)?).await
}

/// Resolve a DOI and save the paper; with `pdf_url`, also try that PDF (a miss never fails).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/doi/save", verb = save, run = save, remote = Provider)]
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
    fn source_names_parse_and_unknown_is_422() {
        assert_eq!(
            "openalex".parse::<SourceName>().unwrap(),
            SourceName::Openalex
        );
        let e = "pubmed".parse::<SourceName>().unwrap_err();
        assert_eq!(e.http_status(), 422);
    }

    #[test]
    fn upstream_keeps_4xx_and_turns_the_rest_into_502() {
        assert_eq!(
            upstream(CoreError::ArxivNotFound("x".into())).http_status(),
            404
        );
        assert_eq!(upstream(CoreError::Internal("x".into())).http_status(), 502);
    }
}
