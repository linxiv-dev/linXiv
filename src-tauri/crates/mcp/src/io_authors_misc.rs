//! Export/import + DOI + bibtex import + system tools cluster.
//! User-facing refusals map to `invalid_params` with the exact message; DB/FS faults stay internal.

use std::path::Path;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router, ErrorData};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use linxiv_core::config::UserSettings;
use linxiv_core::error::CoreError;
use linxiv_core::service::export_import::{self as svc_ei, OnConflict};
use linxiv_core::service::paper_import as svc_paper_import;
use linxiv_core::service::project::{self as svc_project};

use crate::Server;

/// User-facing validation (`BadRequest`/`Validation`) → `invalid_params`;
/// everything else (DB/FS) → `internal_error`.
fn map_core(e: CoreError) -> ErrorData {
    match e {
        CoreError::BadRequest(m) | CoreError::Validation(m) => ErrorData::invalid_params(m, None),
        other => ErrorData::internal_error(other.to_string(), None),
    }
}

use crate::util::{guard_err, json_ok};

/// Resolve a project to its papers, erroring when the project is missing.
/// Empty `source_fks` yields no papers without a query.
fn project_papers(
    conn: &rusqlite::Connection,
    project_id: i64,
) -> Result<Vec<linxiv_core::models::PaperDetails>, ErrorData> {
    let details = svc_project::get_required(conn, project_id).map_err(guard_err)?;
    // One resolution for every surface: library order (ADR-0010).
    svc_project::export_papers(conn, &details.source_fks).map_err(map_core)
}

use linxiv_core::formats::with_default_ext;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExportProjectParams {
    /// Numeric project id.
    pub project_id: i64,
    /// Destination file path (.lxproj added automatically if absent).
    pub dest: String,
    /// Include bundled PDFs in the archive.
    #[serde(default)]
    pub include_pdfs: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImportProjectParams {
    /// Path to the .lxproj archive.
    pub zip_path: String,
    /// How to handle papers that already exist — "merge" or "overwrite".
    #[serde(default = "default_on_conflict")]
    pub on_conflict: String,
    /// Return a summary without modifying the database.
    #[serde(default)]
    pub preview: bool,
}

fn default_on_conflict() -> String {
    "merge".to_string()
}

/// Export tools that take a project id plus an output path.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExportProjectDestParams {
    /// Numeric project id.
    pub project_id: i64,
    /// Output file path (extension added automatically if none is given).
    pub dest: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImportBibtexParams {
    /// Path to the .bib file on disk.
    pub file: String,
    /// Optionally link all imported papers to this project.
    #[serde(default)]
    pub project_id: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImportZoteroParams {
    /// Path to the CSL JSON file on disk (Zotero: Export Library, format CSL JSON).
    pub file: String,
    /// Optionally link all imported papers to this project.
    #[serde(default)]
    pub project_id: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateSettingParams {
    /// Setting key.
    pub key: String,
    /// New value (JSON-parsed when valid JSON, else stored as a string).
    pub value: String,
}

#[tool_router(router = tools_io_authors_misc, vis = "pub(crate)")]
impl Server {
    // Route parity: `POST /api/projects/{}/export`.
    #[tool(description = "Export a project to a .lxproj archive file.")]
    pub async fn export_project(
        &self,
        params: Parameters<ExportProjectParams>,
    ) -> Result<String, ErrorData> {
        let ExportProjectParams {
            project_id,
            dest,
            include_pdfs,
        } = params.0;
        let pdf_dir = self.pdf_dir.clone();
        let path = self.with_conn(|conn| -> Result<String, ErrorData> {
            svc_project::require(conn, project_id).map_err(guard_err)?;
            let out =
                svc_ei::export_project(conn, project_id, Path::new(&dest), include_pdfs, &pdf_dir)
                    .map_err(map_core)?;
            Ok(out.to_string_lossy().into_owned())
        })?;
        json_ok(&json!({ "path": path, "project_id": project_id }))
    }

    // Route parity: `POST /api/projects/import/commit`.
    #[tool(description = "Import a project from a .lxproj archive file.")]
    pub async fn import_project(
        &self,
        params: Parameters<ImportProjectParams>,
    ) -> Result<String, ErrorData> {
        let ImportProjectParams {
            zip_path,
            on_conflict,
            preview,
        } = params.0;
        let path = std::path::PathBuf::from(&zip_path);
        if preview {
            let result = svc_ei::preview_import(&path).map_err(map_core)?;
            return json_ok(&result);
        }
        let on_conflict = if on_conflict == "overwrite" {
            OnConflict::Overwrite
        } else {
            OnConflict::Merge
        };
        let pdf_dir = self.pdf_dir.clone();
        let imported = self
            .with_conn(|conn| svc_ei::commit_import(conn, &path, on_conflict, &pdf_dir))
            .map_err(map_core)?;
        json_ok(&imported)
    }

    // Route parity: `GET /api/projects/{}/export/bibtex`.
    #[tool(description = "Export a project's papers to a BibTeX (.bib) file.")]
    pub async fn export_project_bibtex(
        &self,
        params: Parameters<ExportProjectDestParams>,
    ) -> Result<String, ErrorData> {
        let ExportProjectDestParams { project_id, dest } = params.0;
        let body = self.with_conn(|conn| -> Result<String, ErrorData> {
            let papers = project_papers(conn, project_id)?;
            Ok(linxiv_core::formats::bibtex_export(&papers))
        })?;
        let out = with_default_ext(&dest, "bib");
        std::fs::write(&out, body).map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        json_ok(&json!({ "path": out.to_string_lossy(), "project_id": project_id }))
    }

    // Route parity: `GET /api/projects/{}/export/zotero`.
    #[tool(description = "Export a project's papers as CSL JSON for Zotero's file importer.")]
    pub async fn export_project_zotero(
        &self,
        params: Parameters<ExportProjectDestParams>,
    ) -> Result<String, ErrorData> {
        let ExportProjectDestParams { project_id, dest } = params.0;
        let body = self.with_conn(|conn| -> Result<String, ErrorData> {
            let papers = project_papers(conn, project_id)?;
            Ok(linxiv_core::zotero::csl_export(&papers))
        })?;
        let out = with_default_ext(&dest, "json");
        std::fs::write(&out, body).map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        json_ok(&json!({ "path": out.to_string_lossy(), "project_id": project_id }))
    }

    // Route parity: `GET /api/projects/{}/export/obsidian`.
    #[tool(description = "Export a project's papers as Obsidian-style markdown notes.")]
    pub async fn export_project_obsidian(
        &self,
        params: Parameters<ExportProjectDestParams>,
    ) -> Result<String, ErrorData> {
        let ExportProjectDestParams { project_id, dest } = params.0;
        let body = self.with_conn(|conn| -> Result<String, ErrorData> {
            let papers = project_papers(conn, project_id)?;
            Ok(linxiv_core::formats::obsidian_export(&papers))
        })?;
        let out = with_default_ext(&dest, "md");
        std::fs::write(&out, body).map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        json_ok(&json!({ "path": out.to_string_lossy(), "project_id": project_id }))
    }

    // Route parity: `POST /api/papers/import/bibtex`.
    #[tool(description = "Bulk-import papers from a BibTeX (.bib) file into the library.")]
    pub async fn import_bibtex(
        &self,
        params: Parameters<ImportBibtexParams>,
    ) -> Result<String, ErrorData> {
        let ImportBibtexParams { file, project_id } = params.0;
        let text = std::fs::read_to_string(&file)
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        // guard_err: guard/parse/link refusals → invalid-params, DB faults internal.
        let receipt = self
            .with_conn(|conn| svc_paper_import::import_bibtex(conn, &text, project_id))
            .map_err(guard_err)?;
        json_ok(&receipt)
    }

    #[tool(description = "Bulk-import papers from a Zotero CSL JSON export into the library.")]
    pub async fn import_zotero(
        &self,
        params: Parameters<ImportZoteroParams>,
    ) -> Result<String, ErrorData> {
        let ImportZoteroParams { file, project_id } = params.0;
        let text = std::fs::read_to_string(&file)
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        // guard_err: guard/parse/link refusals → invalid-params, DB faults internal.
        let receipt = self
            .with_conn(|conn| svc_paper_import::import_zotero(conn, &text, project_id))
            .map_err(guard_err)?;
        json_ok(&receipt)
    }

    // Route parity: `GET /api/settings`.
    #[tool(
        description = "Get all current user settings. Secrets (keys like *_KEY, *_TOKEN, *_hash) \
                       are replaced by a <KEY>_SET boolean saying whether one is stored."
    )]
    pub async fn get_settings(&self) -> Result<String, ErrorData> {
        let settings = UserSettings::load().map_err(map_core)?;
        json_ok(&Value::Object(settings.redacted()))
    }

    // Route parity: `PATCH /api/settings`.
    #[tool(description = "Update a single user setting.")]
    pub async fn update_setting(
        &self,
        params: Parameters<UpdateSettingParams>,
    ) -> Result<String, ErrorData> {
        let UpdateSettingParams { key, value } = params.0;
        let mut settings = UserSettings::load().map_err(map_core)?;
        // The parse-or-string rule lives in core (`set_from_str`), not here.
        let parsed = settings
            .set_from_str(key.clone(), value)
            .map_err(map_core)?;
        json_ok(&json!({ key: parsed }))
    }
}
