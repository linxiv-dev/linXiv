//! Import, export and upload ops: PDFs, BibTeX, Zotero CSL JSON and `.lxproj` archives.

use std::path::{Path, PathBuf};

use clap::Args;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::formats::{self, with_default_ext};
use crate::models::{OkReceipt, PaperDetails};
use crate::op::{register_op, FileIn, Host, Op};
use crate::recognize::{recognize, RecognizedInput};
use crate::service::export_import::{self, ImportPreview, ImportedProject, OnConflict};
use crate::service::paper::{self, pdf_on_disk_name, PaperRef};
use crate::service::paper_import::{self, BibtexImportReceipt, PaperImportResult};
use crate::service::{files, project};

/// The per-upload ceiling, under the user's total-storage cap.
const MAX_PDF_BYTES: u64 = 100 * 1024 * 1024;

/// A file an export wrote.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct ExportedFile {
    pub path: PathBuf,
    pub project_id: i64,
}

/// Store PDF bytes for a saved paper's latest version.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(PUT "/api/papers/{source_id}/pdf", noun = pdf, verb = attach, run = attach, remote = Write)]
pub struct PdfAttach {
    /// Paper source id.
    pub source_id: String,
    #[command(flatten)]
    #[serde(flatten)]
    #[ts(flatten)]
    pub file: FileIn,
}

async fn attach(host: Host, p: PdfAttach) -> Result<OkReceipt> {
    // Check order: 413 size, 404 paper, 400 not a PDF.
    if p.file.size()? > MAX_PDF_BYTES {
        return Err(CoreError::PdfTooLarge("PDF exceeds size limit".into()));
    }
    let content = p.file.read(&host)?;
    let pdf_dir = host.pdf_dir.clone();
    host.blocking(move |conn| {
        let sid = p.source_id;
        let found = paper::get(conn, &PaperRef::source(sid.clone()))?
            .ok_or_else(|| CoreError::PaperNotFound(sid.clone()))?;
        if !content.starts_with(b"%PDF") {
            return Err(CoreError::BadRequest("Not a valid PDF".into()));
        }
        let dest = pdf_dir.join(pdf_on_disk_name(&sid, found.version));
        // The on-disk name is sanitized; a separator slipping through would leave pdf_dir.
        if dest.parent() != Some(pdf_dir.as_path()) {
            return Err(CoreError::BadRequest("Invalid source_id".into()));
        }
        let io = |p: &std::path::Path, e: std::io::Error| {
            CoreError::Internal(format!("{}: {e}", p.display()))
        };
        std::fs::create_dir_all(&pdf_dir).map_err(|e| io(&pdf_dir, e))?;
        std::fs::write(&dest, &content).map_err(|e| io(&dest, e))?;
        files::note_pdf_written(&dest, content.len() as u64);
        if let Err(e) = paper::mark_pdf_saved(conn, &sid, &dest.to_string_lossy(), found.version) {
            files::remove_pdf_counted(&dest);
            return Err(CoreError::Internal(e.to_string()));
        }
        Ok(OkReceipt { ok: true })
    })
    .await
}

/// Import a PDF, reading paper metadata from its contents.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/papers/import/pdf", noun = pdf, verb = import, run = import_pdf, remote = Write)]
pub struct PdfImport {
    #[command(flatten)]
    #[serde(flatten)]
    #[ts(flatten)]
    pub file: FileIn,
    /// Link the imported paper to this project.
    #[arg(long)]
    #[serde(default)]
    pub project_id: Option<i64>,
}

async fn import_pdf(host: Host, p: PdfImport) -> Result<PaperImportResult> {
    if p.file.size()? > MAX_PDF_BYTES {
        return Err(CoreError::PdfTooLarge(
            "Upload rejected: file size exceeds 100 MB limit".into(),
        ));
    }
    let content = p.file.read(&host)?;
    if !content.starts_with(b"%PDF") {
        return Err(CoreError::BadRequest(
            "File does not appear to be a valid PDF".into(),
        ));
    }
    import_pdf_bytes(host, content, p.project_id).await
}

/// Import a PDF from a direct URL (guarded fetch), then as `pdf import`.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/papers/import/pdf-url", noun = pdf, verb = import_url, run = import_pdf_url,
     remote = Provider)]
pub struct PdfImportUrl {
    /// Direct PDF URL.
    pub url: String,
    /// Link the imported paper to this project.
    #[arg(long)]
    #[serde(default)]
    pub project_id: Option<i64>,
}

async fn import_pdf_url(host: Host, p: PdfImportUrl) -> Result<PaperImportResult> {
    let url = p.url.trim();
    if url.is_empty() {
        return Err(CoreError::Validation("url must not be empty".into()));
    }
    // Fail fast: a bad project is refused before any fetch.
    host.db
        .with(|c| paper_import::precheck_import_pdf(c, p.project_id))?;
    let max_pdf_bytes = config::UserSettings::load()?.pdf_save_limit_bytes();
    let remaining = max_pdf_bytes.saturating_sub(files::pdf_storage_bytes(&host.pdf_dir));
    // A fresh path: the downloader skips a file that already exists.
    let tmp = tempfile::Builder::new()
        .prefix("linxiv_urlpdf_")
        .tempdir()
        .map_err(|e| CoreError::Internal(e.to_string()))?;
    let dest = tmp.path().join("download.pdf");
    crate::sources::download::download_pdf(&dest, url, remaining).await?;
    let content = std::fs::read(&dest).map_err(|e| CoreError::Internal(e.to_string()))?;
    if !content.starts_with(b"%PDF") {
        return Err(CoreError::BadRequest("URL did not return a PDF".into()));
    }
    import_pdf_bytes(host, content, p.project_id).await
}

/// Precheck, resolve metadata outside the lock (network), commit under it.
async fn import_pdf_bytes(
    host: Host,
    content: Vec<u8>,
    project_id: Option<i64>,
) -> Result<PaperImportResult> {
    host.db
        .with(|c| paper_import::precheck_import_pdf(c, project_id))?;
    let max_pdf_bytes = config::UserSettings::load()?.pdf_save_limit_bytes();
    let resolved = paper_import::resolve_import_pdf(
        &host.pdf_dir,
        &content,
        max_pdf_bytes,
        &config::data_dir(),
    )
    .await?;
    let pdf_dir = host.pdf_dir.clone();
    host.blocking(move |conn| {
        paper_import::commit_import_pdf(
            conn,
            &pdf_dir,
            &content,
            project_id,
            max_pdf_bytes,
            resolved,
        )
    })
    .await
}

/// Classify a pasted string (a source's id or link, DOI, direct PDF URL); no network.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/import/recognize", noun = paper, verb = recognize, run = recognize_input,
     remote = Read)]
pub struct PaperRecognize {
    /// The pasted text.
    pub input: String,
}

async fn recognize_input(_: Host, p: PaperRecognize) -> Result<RecognizedInput> {
    Ok(recognize(&p.input))
}

/// Import papers from a BibTeX file.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/papers/import/bibtex", noun = bibtex, verb = import, run = import_bibtex,
     remote = Write)]
pub struct BibtexImport {
    #[command(flatten)]
    #[serde(flatten)]
    #[ts(flatten)]
    pub file: FileIn,
    /// Link the imported papers to this project.
    #[arg(long)]
    #[serde(default)]
    pub project_id: Option<i64>,
}

async fn import_bibtex(host: Host, p: BibtexImport) -> Result<BibtexImportReceipt> {
    let text = String::from_utf8_lossy(&p.file.read(&host)?).into_owned();
    host.blocking(move |c| paper_import::import_bibtex(c, &text, p.project_id))
        .await
}

/// Import papers from a Zotero CSL JSON export.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/papers/import/zotero", noun = zotero, verb = import, run = import_zotero,
     remote = Write)]
pub struct ZoteroImport {
    #[command(flatten)]
    #[serde(flatten)]
    #[ts(flatten)]
    pub file: FileIn,
    /// Link the imported papers to this project.
    #[arg(long)]
    #[serde(default)]
    pub project_id: Option<i64>,
}

async fn import_zotero(host: Host, p: ZoteroImport) -> Result<BibtexImportReceipt> {
    let text = String::from_utf8_lossy(&p.file.read(&host)?).into_owned();
    host.blocking(move |c| paper_import::import_zotero(c, &text, p.project_id))
        .await
}

/// [`ProjectImport`] reply: the preview, or the imported project.
#[derive(Debug, Serialize, JsonSchema, TS)]
#[serde(untagged)]
pub enum ProjectImportReply {
    Preview(ImportPreview),
    Imported(ImportedProject),
}

/// Import a project from a .lxproj archive.
// One op for preview and commit: `preview` only reads the archive.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/projects/import", verb = import, run = import_project, remote = Write)]
pub struct ProjectImport {
    #[command(flatten)]
    #[serde(flatten)]
    #[ts(flatten)]
    pub file: FileIn,
    /// Show the archive summary without changing the library.
    #[arg(long)]
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub preview: bool,
    /// Papers already stored: merge (keep them) or overwrite.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    #[ts(as = "Option<OnConflict>", optional)]
    pub on_conflict: OnConflict,
}

async fn import_project(host: Host, p: ProjectImport) -> Result<ProjectImportReply> {
    let bytes = p.file.read(&host)?;
    if p.preview {
        return export_import::preview_import(&bytes).map(ProjectImportReply::Preview);
    }
    let pdf_dir = host.pdf_dir.clone();
    host.blocking(move |c| export_import::commit_import(c, &bytes, p.on_conflict, &pdf_dir))
        .await
        .map(ProjectImportReply::Imported)
}

/// Export a project to a .lxproj archive at a path on this machine.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/projects/{project_id}/export", verb = export, run = export_project)]
pub struct ProjectExport {
    /// Numeric project id.
    pub project_id: i64,
    /// Destination path (.lxproj is forced).
    pub dest_path: PathBuf,
    /// Bundle the papers' PDFs.
    #[arg(long = "pdfs")]
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub include_pdfs: bool,
}

async fn export_project(host: Host, p: ProjectExport) -> Result<ExportedFile> {
    let dest = required_dest(&p.dest_path)?;
    let pdf_dir = host.pdf_dir.clone();
    let path = host
        .blocking(move |c| {
            export_import::export_project(c, p.project_id, &dest, p.include_pdfs, &pdf_dir)
        })
        .await?;
    Ok(ExportedFile {
        path,
        project_id: p.project_id,
    })
}

/// Export a project's papers to a BibTeX file.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/export/bibtex", verb = export_bibtex,
     run = export_bibtex)]
pub struct ProjectExportBibtex {
    /// Numeric project id.
    pub project_id: i64,
    /// Output path (.bib added when it has no extension).
    pub dest_path: PathBuf,
}

async fn export_bibtex(host: Host, p: ProjectExportBibtex) -> Result<ExportedFile> {
    export_text(
        host,
        p.project_id,
        &p.dest_path,
        "bib",
        formats::bibtex_export,
    )
    .await
}

/// Export a project's papers as Obsidian markdown.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/export/obsidian", verb = export_obsidian,
     run = export_obsidian)]
pub struct ProjectExportObsidian {
    /// Numeric project id.
    pub project_id: i64,
    /// Output path (.md added when it has no extension).
    pub dest_path: PathBuf,
}

async fn export_obsidian(host: Host, p: ProjectExportObsidian) -> Result<ExportedFile> {
    export_text(
        host,
        p.project_id,
        &p.dest_path,
        "md",
        formats::obsidian_export,
    )
    .await
}

/// Export a project's papers as CSL JSON for Zotero's importer.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/projects/{project_id}/export/zotero", verb = export_zotero,
     run = export_zotero)]
pub struct ProjectExportZotero {
    /// Numeric project id.
    pub project_id: i64,
    /// Output path (.json added when it has no extension).
    pub dest_path: PathBuf,
}

async fn export_zotero(host: Host, p: ProjectExportZotero) -> Result<ExportedFile> {
    export_text(
        host,
        p.project_id,
        &p.dest_path,
        "json",
        crate::zotero::csl_export,
    )
    .await
}

fn required_dest(dest: &Path) -> Result<PathBuf> {
    if dest.as_os_str().is_empty() {
        return Err(CoreError::BadRequest("dest_path is required".into()));
    }
    Ok(PathBuf::from(dest))
}

/// Format the project's papers (library order) and write them to `dest`.
async fn export_text(
    host: Host,
    project_id: i64,
    dest: &Path,
    ext: &str,
    fmt: fn(&[PaperDetails]) -> String,
) -> Result<ExportedFile> {
    required_dest(dest)?;
    let content = host.db.with(|c| -> Result<String> {
        let proj = project::get_required(c, project_id)?;
        Ok(fmt(&project::export_papers(c, &proj.source_fks)?))
    })?;
    let path = with_default_ext(dest, ext);
    std::fs::write(&path, content)
        .map_err(|e| CoreError::Internal(format!("{}: {e}", path.display())))?;
    Ok(ExportedFile { path, project_id })
}
