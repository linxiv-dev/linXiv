//! source: the front door to the source registry (ADR-0010). Consumers name a
//! source; this hands it its own configuration, so none passes `data_dir` or
//! `mailto` (or touches a source module).
//!
//! The config read lives here rather than in `sources::`, which stays pure DI.
//! `config::mailto_setting` prefers the env var and falls back to user settings,
//! so the CLI and MCP processes keep the polite pools.
//!
//! Every call here is network I/O: `.await` it with no DB lock held, then commit
//! through `service::paper::save_paper_metadata`.
//!
//! The source ops list, search and fetch over any registered source, and resolve and save
//! DOIs. Any 5xx-class source failure is a 502 ([`CoreError::Upstream`]); 4xx errors (not
//! found, bad input) keep theirs.

use chrono::NaiveDate;
use clap::{ArgAction, Args};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{DoiSaveResponse, PaperMetadata, SearchResultOut};
use crate::op::{register_op, Host, Op};
use crate::service::{files, paper};
use crate::sources::http::assert_host_allowed;
use crate::sources::{doi_resolve, Ctx, Env, QuerySyntax, Sort, SourceName};
use crate::{config, sources};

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
        name: s.name,
        label: s.label,
        default: *s == SourceName::default(),
        id_prefix: s.id_prefix,
        mailto_key: s.mailto_key,
        search: s.search.as_ref().map(|s| SearchInfo {
            sorts: s.sorts,
            syntax: s.syntax,
        }),
        versions: s.versions.is_some(),
        full_text: s.full_text.is_some(),
        pdfs: s.pdfs.is_some(),
        id_kind: s.ids.as_ref().map(|_| s.id_kind()),
        by_doi: s.by_doi.is_some(),
        doi_prefix: s.doi_issuer.as_ref().map(|d| d.prefix),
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
    let source = p.source;
    let search = source
        .search
        .as_ref()
        .ok_or_else(|| CoreError::Validation(format!("{} has no keyword search.", source.label)))?;
    if Sort::find(search.sorts, &p.sort).is_none() {
        let sort = &p.sort;
        return Err(CoreError::Validation(format!(
            "Invalid sort value: {sort:?}"
        )));
    }
    let results = (search.run)(ctx(source), query.into(), p.max_results as u32, p.sort)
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
    let meta = env().fetch(p.source, id).await.map_err(upstream)?;
    let stored = match p.save {
        // Idempotent (INSERT OR IGNORE): re-fetching a stored paper can't conflict.
        true => Some(
            host.db
                .with(|c| paper::save_paper_metadata(c, &meta, None))?
                .0,
        ),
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
#[op(GET "/api/doi/resolve", verb = resolve, run = doi_resolve::resolve_doi(required("doi", &p.doi)?, &env()).await, remote = Provider,
     alias(mcp = resolve_doi))]
pub struct DoiResolve {
    /// The DOI, e.g. 10.1000/xyz.
    pub doi: String,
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
    let meta = doi_resolve::resolve_doi(required("doi", &p.doi)?, &env()).await?;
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

pub(crate) fn env() -> Env {
    Env {
        data_dir: config::data_dir(),
        mailto: config::mailto_setting,
    }
}

pub(crate) fn ctx(source: SourceName) -> Ctx {
    env().ctx(source)
}

/// GET a PDF link through the source that serves its host; any other host is refused.
pub async fn pdf(url: &str) -> Result<reqwest::Response> {
    let served = sources::all()
        .iter()
        .filter_map(|s| s.pdfs.as_ref())
        .find(|p| assert_host_allowed(url, p.hosts).is_ok());
    match served {
        Some(p) => (p.get)(url.into()).await,
        None => Err(CoreError::BadRequest(format!(
            "no source serves PDFs from {url:?}"
        ))),
    }
}

/// Every record the DOI lookups hold for one DOI, plus whether any lookup
/// *failed* (vs. cleanly finding nothing): the per-DOI step of an ORCID backfill
/// pass. In lookup order: `orcid_backfill` takes the first name match.
pub async fn orcid_records_for_doi(doi: &str) -> (Vec<PaperMetadata>, bool) {
    let mut results = Vec::new();
    for (source, lookup) in sources::by_doi() {
        results.push((lookup.lookup)(ctx(source), doi.into()).await);
    }
    fold_doi_results(results)
}

/// Combine one DOI's lookup results into records-to-try + whether any lookup
/// failed (vs. a clean not-found).
fn fold_doi_results(results: Vec<Result<Option<PaperMetadata>>>) -> (Vec<PaperMetadata>, bool) {
    let errored = results.iter().any(|r| r.is_err());
    let records = results.into_iter().filter_map(|r| r.ok()?).collect();
    (records, errored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(source_id: &str) -> PaperMetadata {
        serde_json::from_value(serde_json::json!({
            "source_id": source_id,
            "version": 1,
            "title": "T",
            "authors": ["A"],
            "published": "2024-01-01",
            "summary": "S",
        }))
        .unwrap()
    }

    /// ORCID backfill takes the first name match, so the order is behaviour.
    #[test]
    fn doi_lookups_ask_crossref_before_openalex() {
        let order = sources::by_doi();
        let at = |name| order.iter().position(|(s, _)| s.name == name).unwrap();
        assert!(at("crossref") < at("openalex"));
    }

    #[test]
    fn fold_keeps_order_and_not_found_is_not_errored() {
        let (records, errored) =
            fold_doi_results(vec![Ok(Some(meta("a"))), Ok(None), Ok(Some(meta("b")))]);
        let ids: Vec<_> = records.iter().map(|m| m.source_id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert!(!errored);
    }

    #[test]
    fn fold_failure_counts_errored_but_keeps_the_other_match() {
        let failed = || Err(CoreError::Upstream("x".into()));
        let (records, errored) = fold_doi_results(vec![failed(), Ok(Some(meta("b")))]);
        assert_eq!(records.len(), 1);
        assert!(errored);
        let (records, errored) = fold_doi_results(vec![failed(), failed()]);
        assert!(records.is_empty());
        assert!(errored);
    }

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
