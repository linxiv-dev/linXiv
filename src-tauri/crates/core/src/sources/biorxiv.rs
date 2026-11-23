//! bioRxiv and medRxiv source: api.biorxiv.org by DOI. The API has no keyword search.

use std::time::Duration;

use chrono::NaiveDate;
use serde_json::Value;

use super::doi_resolve::strip_doi_url;
use super::{given_first, http, Ctx, HostPolicy, Source, SOURCES};
use crate::error::{CoreError, Result};
use crate::models::{date_min, strip_provider_prefix, PaperMetadata, DOI_ID_PREFIX};
use crate::op::BoxFuture;

/// Its own namespace: `doi:` would make its papers the DOI source's.
const ID_PREFIX: &str = "biorxiv:";
const API: &str = "https://api.biorxiv.org/details";
/// Its DOI registrants; medRxiv shares the first.
const REGISTRANTS: &[&str] = &["10.1101", "10.64898"];
/// The API's servers.
const SERVERS: &[&str] = &["biorxiv", "medrxiv"];

#[linkme::distributed_slice(SOURCES)]
static BIORXIV: &'static dyn Source = &Biorxiv;

struct Biorxiv;

impl Source for Biorxiv {
    fn name(&self) -> &'static str {
        "biorxiv"
    }
    fn label(&self) -> &'static str {
        "bioRxiv"
    }
    fn rank(&self) -> u32 {
        50
    }
    fn id_prefix(&self) -> &'static str {
        ID_PREFIX
    }
    /// The DOI, from a DOI, its link or a stored id; a `v2` suffix is dropped.
    fn canonical_id(&self, id: &str) -> Result<String> {
        let doi = strip_provider_prefix(id, ID_PREFIX);
        let doi = strip_doi_url(strip_provider_prefix(doi, DOI_ID_PREFIX));
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let bare = match doi.rsplit_once('v') {
            Some((head, version)) if digits(version) => head,
            _ => &doi,
        };
        match bare.split_once('/') {
            Some((r, suffix)) if REGISTRANTS.contains(&r) && suffix.split('.').all(digits) => {
                Ok(bare.to_string())
            }
            _ => Err(CoreError::Validation(format!(
                "Invalid bioRxiv or medRxiv DOI: '{id}'"
            ))),
        }
    }
    fn fetch(&self, cx: Ctx, id: String) -> BoxFuture<Result<PaperMetadata>> {
        Box::pin(async move {
            for server in SERVERS {
                let url = format!("{API}/{server}/{id}/na/json");
                let resp = http::source_get(&Biorxiv, &url, &cx.data_dir).await?;
                if resp.status() != reqwest::StatusCode::OK {
                    let status = resp.status().as_u16();
                    return Err(CoreError::Upstream(format!(
                        "bioRxiv failed: HTTP {status}"
                    )));
                }
                let body = resp
                    .bytes()
                    .await
                    .map_err(|e| CoreError::Upstream(format!("bioRxiv read body: {e}")))?;
                if let Some(meta) = parse(&body, server, &id)? {
                    return Ok(meta);
                }
            }
            Err(CoreError::NotFound(format!(
                "Paper '{id}' not found on bioRxiv or medRxiv."
            )))
        })
    }
    fn host_policy(&self) -> Option<&dyn HostPolicy> {
        Some(self)
    }
}

impl HostPolicy for Biorxiv {
    fn hosts(&self) -> &'static [&'static str] {
        &["api.biorxiv.org"]
    }
    /// It documents no limit.
    fn spacing(&self) -> Duration {
        Duration::from_secs(1)
    }
}

/// The newest of a reply's versions; `None` when the server has no such preprint.
fn parse(body: &[u8], server: &str, doi: &str) -> Result<Option<PaperMetadata>> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| CoreError::Upstream(format!("bioRxiv bad reply: {e}")))?;
    let version = |row: &&Value| -> i64 {
        let text = row["version"].as_str().unwrap_or_default();
        text.parse().unwrap_or(1)
    };
    let rows = || v["collection"].as_array().into_iter().flatten();
    let (Some(first), Some(latest)) = (rows().min_by_key(version), rows().max_by_key(version))
    else {
        return Ok(None);
    };
    let text = |row: &Value, key: &str| row[key].as_str().unwrap_or_default().trim().to_string();
    let date = |row: &Value| NaiveDate::parse_from_str(&text(row, "date"), "%Y-%m-%d").ok();
    let number = version(&latest);
    Ok(Some(PaperMetadata {
        source_id: format!("{ID_PREFIX}{doi}"),
        version: number,
        title: text(latest, "title"),
        authors: text(latest, "authors")
            .split(';')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(given_first)
            .collect(),
        published: date(first).unwrap_or_else(date_min),
        updated: date(latest),
        summary: text(latest, "abstract"),
        category: Some(text(latest, "category")).filter(|c| !c.is_empty()),
        categories: None,
        doi: Some(doi.to_string()),
        journal_ref: None,
        comment: None,
        url: Some(format!("https://www.{server}.org/content/{doi}v{number}")),
        tags: None,
        source: Some("biorxiv".into()),
        author_orcids: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOI: &str = "10.1101/2020.01.02.000001";

    #[test]
    fn parses_the_newest_version_dated_from_the_first() {
        let body = include_bytes!("testdata/biorxiv/details.json");
        let m = parse(body, "biorxiv", DOI).unwrap().unwrap();
        assert_eq!(m.source_id, format!("biorxiv:{DOI}"));
        assert_eq!(
            (m.version, m.title.as_str()),
            (2, "A test preprint, revised")
        );
        assert_eq!(m.authors, ["J. E. Doe", "R. Roe"]);
        assert_eq!(m.published, NaiveDate::from_ymd_opt(2020, 1, 3).unwrap());
        assert_eq!(m.updated, NaiveDate::from_ymd_opt(2020, 2, 4));
        let none = parse(br#"{"collection": []}"#, "medrxiv", DOI).unwrap();
        assert!(none.is_none());
    }

    #[test]
    fn ids_come_in_any_form() {
        for id in [DOI, "biorxiv:10.1101/2020.01.02.000001v2"] {
            assert_eq!(Biorxiv.canonical_id(id).unwrap(), DOI);
        }
        assert_eq!(
            Biorxiv
                .canonical_id("https://doi.org/10.1101/123456")
                .unwrap(),
            "10.1101/123456"
        );
        for id in ["10.1000/xyz", "10.1101/../x", "10.1101/1?x"] {
            assert!(Biorxiv.canonical_id(id).is_err(), "{id}");
        }
    }
}
