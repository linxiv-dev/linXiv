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

use crate::config;
use crate::error::{CoreError, Result};
use crate::models::PaperMetadata;
use crate::sources::http::assert_host_allowed;
use crate::sources::{self, doi_resolve, Ctx, Env, Sort, SourceName};

pub(crate) fn env() -> Env {
    Env {
        data_dir: config::data_dir(),
        mailto: config::mailto_setting,
    }
}

pub(crate) fn ctx(source: SourceName) -> Ctx {
    env().ctx(source)
}

/// Fetch one paper from `source` by any form of its id; a miss is an `Err`.
pub async fn fetch(source: SourceName, id: &str) -> Result<PaperMetadata> {
    env().fetch(source, id).await
}

/// Search `source` by keyword; refuses a sort it does not offer.
pub async fn search(
    source: SourceName,
    query: &str,
    max_results: u32,
    sort: &str,
) -> Result<Vec<PaperMetadata>> {
    let search = source.search().ok_or_else(|| {
        CoreError::Validation(format!("{} has no keyword search.", source.label()))
    })?;
    if Sort::find(search.sorts(), sort).is_none() {
        return Err(CoreError::Validation(format!(
            "Invalid sort value: {sort:?}"
        )));
    }
    search
        .run(ctx(source), query.into(), max_results, sort.into())
        .await
}

/// GET a PDF link through the source that serves its host; any other host is refused.
pub async fn pdf(url: &str) -> Result<reqwest::Response> {
    let served = sources::all()
        .iter()
        .filter_map(|s| s.pdfs())
        .find(|p| assert_host_allowed(url, p.hosts()).is_ok());
    match served {
        Some(p) => p.get(url.into()).await,
        None => Err(CoreError::BadRequest(format!(
            "no source serves PDFs from {url:?}"
        ))),
    }
}

/// DOI → metadata via the three-strategy ladder. Outside the per-Provider
/// dispatch on purpose: one operation spanning several Providers, not a
/// Provider of its own.
pub async fn resolve_doi(doi: &str) -> Result<PaperMetadata> {
    doi_resolve::resolve_doi(doi, &env()).await
}

/// Every record the DOI lookups hold for one DOI, plus whether any lookup
/// *failed* (vs. cleanly finding nothing): the per-DOI step of an ORCID backfill
/// pass. In lookup order: `orcid_backfill` takes the first name match.
pub async fn orcid_records_for_doi(doi: &str) -> (Vec<PaperMetadata>, bool) {
    let mut results = Vec::new();
    for (source, lookup) in sources::by_doi() {
        results.push(lookup.lookup(ctx(source), doi.into()).await);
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
        let at = |name| order.iter().position(|(s, _)| s.name() == name).unwrap();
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
}
