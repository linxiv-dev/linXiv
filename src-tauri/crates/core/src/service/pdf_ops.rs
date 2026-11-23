//! PDF ops: where a paper's PDF is, the saved-PDF list, download and delete.

use std::path::{Path, PathBuf};

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::op::{register_op, Host, Op};
use crate::service::files::{self, DeletedPdf, PdfLocation, SavedPdfListing};
use crate::service::paper;

/// [`PdfStorage`] reply.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct PdfStorageInfo {
    /// Total managed PDF size, 3 decimals.
    pub storage_mb: f64,
    pub pdf_dir: PathBuf,
}

fn check_version(version: Option<i64>) -> Result<()> {
    match version {
        Some(v) if v < 1 => Err(CoreError::Validation(
            "version must be an integer >= 1".into(),
        )),
        _ => Ok(()),
    }
}

/// A paper's on-disk PDF as (canonical source id, version, path); 404 when either is missing.
pub fn resolve_pdf(
    conn: &Connection,
    pdf_dir: &Path,
    source_id: &str,
    version: Option<i64>,
) -> Result<(String, i64, PathBuf)> {
    check_version(version)?;
    let (sid, ver, custom) = paper::pdf_ref(conn, source_id, version)?
        .ok_or_else(|| CoreError::PaperNotFound(source_id.to_string()))?;
    let path = files::pdf_path(pdf_dir, &sid, ver, custom.as_deref())
        .ok_or_else(|| CoreError::NotFound("PDF file not found on disk".into()))?;
    Ok((sid, ver, path))
}

/// A paper's local PDF path; 404 when no file is on disk.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/papers/{source_id}/pdf-path", noun = pdf, verb = path, run = path,
     alias(mcp = get_pdf_path))]
pub struct PdfPath {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Paper version, from 1 (defaults to latest).
    #[arg(long)]
    #[serde(default)]
    pub version: Option<i64>,
}

pub async fn path(host: Host, p: PdfPath) -> Result<PdfLocation> {
    let (source_id, version, path) = host
        .db
        .with(|c| resolve_pdf(c, &host.pdf_dir, &p.source_id, p.version))?;
    Ok(PdfLocation {
        source_id,
        version,
        path,
    })
}

/// Papers with a PDF saved on disk, largest first.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/pdfs", run = list, remote = Read, alias(mcp = list_pdfs))]
pub struct PdfList {
    /// Most rows to return (all when absent).
    #[arg(long)]
    #[serde(default)]
    pub limit: Option<usize>,
}

pub async fn list(host: Host, p: PdfList) -> Result<SavedPdfListing> {
    // Rows under the lock; the files are stat'd after it is released.
    let papers = host.db.with(|c| paper::list_pdf_papers(c))?;
    let mut pdfs = files::saved_pdf_sizes(&host.pdf_dir, papers);
    if let Some(n) = p.limit {
        pdfs.truncate(n);
    }
    Ok(SavedPdfListing { pdfs })
}

/// Delete every saved version's PDF for a paper, keeping the paper.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/pdfs/{source_id..}", run = delete, remote = Write, alias(mcp = delete_pdf))]
pub struct PdfDelete {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
}

pub async fn delete(host: Host, p: PdfDelete) -> Result<DeletedPdf> {
    host.db.with(|c| {
        let source_id = paper::canonical_source_id(c, &p.source_id);
        if !paper::delete_saved_pdfs(c, &host.pdf_dir, &source_id)? {
            return Err(CoreError::Conflict("PDF is outside managed storage".into()));
        }
        Ok(DeletedPdf {
            paper_id: source_id.clone(),
            source_id,
            deleted: true,
        })
    })
}

/// Total size of the managed PDF directory.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/pdfs/storage", verb = storage, run = storage, alias(mcp = get_pdf_storage))]
pub struct PdfStorage {}

pub async fn storage(host: Host, _: PdfStorage) -> Result<PdfStorageInfo> {
    let mb = files::pdf_storage_mb(&host.pdf_dir);
    Ok(PdfStorageInfo {
        storage_mb: (mb * 1000.0).round() / 1000.0,
        pdf_dir: host.pdf_dir,
    })
}

/// Download a paper's PDF from a URL into the managed PDF directory.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/pdfs/{source_id..}", verb = download, run = download, remote = Provider,
     alias(mcp = download_pdf))]
pub struct PdfDownload {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// PDF download URL.
    pub url: String,
    /// A stored paper version (defaults to latest).
    #[arg(long)]
    #[serde(default)]
    pub version: Option<i64>,
}

pub async fn download(host: Host, p: PdfDownload) -> Result<PdfLocation> {
    // An unknown version is refused here: marking it saved would update no row.
    check_version(p.version)?;
    let (source_id, version) = host.db.with(|c| -> Result<_> {
        let found = paper::get_required(c, &paper::canonical_source_id(c, &p.source_id))?;
        let (sid, ver, _) = paper::pdf_ref(c, &found.source_id, p.version)?.ok_or_else(|| {
            CoreError::Validation(format!(
                "Paper '{}' has no version {} in DB",
                found.source_id,
                p.version.unwrap_or_default()
            ))
        })?;
        Ok((sid, ver))
    })?;
    let max_bytes = config::UserSettings::load()?.pdf_save_limit_bytes();
    let path = files::download_pdf(&host.pdf_dir, &source_id, version, &p.url, max_bytes).await?;
    host.db
        .with(|c| paper::mark_pdf_saved(c, &source_id, &path.to_string_lossy(), version))?;
    Ok(PdfLocation {
        source_id,
        version,
        path,
    })
}
