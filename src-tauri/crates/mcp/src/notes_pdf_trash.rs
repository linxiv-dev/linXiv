//! Notes + trash + import_pdf tools cluster. Wire shapes are the canonical
//! core serializers shared with route/CLI; refusals map to `invalid_params` with the exact message.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router, ErrorData};
use schemars::JsonSchema;
use serde::Deserialize;

use linxiv_core::config;
use linxiv_core::error::CoreError;
use linxiv_core::models::{NoteIn, NoteUpdateIn};
use linxiv_core::service::{
    editor_project as svc_editor, note as svc_note, paper as svc_paper, paper_import,
    project as svc_project,
};

use crate::util::{core_err, guard_err, invalid, json_ok};
use crate::Server;

/// Shared trash-tool guard: the project must exist and be soft-deleted.
fn require_trashed_project(conn: &rusqlite::Connection, id: i64) -> Result<(), ErrorData> {
    svc_project::require_trashed(conn, id).map_err(guard_err)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateNoteParams {
    /// Paper id the note is attached to.
    pub paper_id: String,
    /// Body text of the note.
    pub content: String,
    /// Optional note title.
    #[serde(default)]
    pub title: String,
    /// Associate the note with a specific project.
    #[serde(default)]
    pub project_id: Option<i64>,
}

/// Tools that take only a numeric note id.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct NoteIdParams {
    /// Numeric note id.
    pub note_id: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListNotesParams {
    /// Filter by paper source id (e.g. "arxiv:2204.12985").
    #[serde(default)]
    pub paper_id: Option<String>,
    /// Filter by project id.
    #[serde(default)]
    pub project_id: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateNoteParams {
    /// Numeric note id.
    pub note_id: i64,
    /// New title (omit to leave unchanged).
    #[serde(default)]
    pub title: Option<String>,
    /// New content (omit to leave unchanged).
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetNotesForPaperParams {
    /// Paper id to look up notes for.
    pub paper_id: String,
    /// Scope to a specific project (None returns all notes for the paper).
    #[serde(default)]
    pub project_id: Option<i64>,
}

/// Tools that take only a numeric project id.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProjectIdParams {
    /// Numeric project id.
    pub project_id: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HardDeletePaperParams {
    /// The paper source id (e.g. "arxiv:2204.12985").
    pub paper_id: String,
    /// Skip the trash: delete even if the paper is active. Irreversible.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HardDeleteProjectParams {
    /// Numeric project id.
    pub project_id: i64,
    /// Skip the trash: delete even if the project is active. Irreversible.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImportPdfParams {
    /// Path to the PDF file on disk.
    pub file: String,
    /// Optionally link the imported paper to this project.
    #[serde(default)]
    pub project_id: Option<i64>,
}

#[tool_router(router = tools_notes_pdf_trash, vis = "pub(crate)")]
impl Server {
    // Route parity: `POST /api/notes`.
    #[tool(description = "Create a note attached to a paper, optionally scoped to a project.")]
    pub async fn create_note(
        &self,
        Parameters(p): Parameters<CreateNoteParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            let source_fk =
                svc_paper::resolve_source_fk(conn, &p.paper_id).map_err(|e| match e {
                    e @ CoreError::PaperNotFound(_) => {
                        invalid(format!("{e}. Run source_fetch first."))
                    }
                    other => core_err(other),
                })?;
            // Canonical create envelope: the full NoteDetails serialization.
            let note = svc_note::create(
                conn,
                &NoteIn {
                    source_fk,
                    title: p.title.clone(),
                    content: p.content.clone(),
                    paper_id: None,
                    project_fk: p.project_id,
                    uuid: None,
                },
            )
            .map_err(core_err)?;
            json_ok(&note)
        })
    }

    // Route parity: `GET /api/notes/{}`.
    #[tool(description = "Get a single note by its id.")]
    pub async fn get_note(
        &self,
        Parameters(p): Parameters<NoteIdParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            // A missing note is an error (shared contract), never a JSON null.
            json_ok(&svc_note::get_required(conn, p.note_id).map_err(guard_err)?)
        })
    }

    // Route parity: `GET /api/notes`.
    #[tool(description = "List notes, optionally filtered by paper or project.")]
    pub async fn list_notes(
        &self,
        Parameters(p): Parameters<ListNotesParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            let source_fk = match &p.paper_id {
                Some(pid) => Some(svc_paper::resolve_source_fk(conn, pid).map_err(guard_err)?),
                None => None,
            };
            let notes = svc_note::list_filtered(conn, source_fk, p.project_id).map_err(core_err)?;
            json_ok(&notes)
        })
    }

    // Route parity: `PATCH /api/notes/{}`.
    #[tool(description = "Update a note's title and/or content.")]
    pub async fn update_note(
        &self,
        Parameters(p): Parameters<UpdateNoteParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            // No row matched -> the shared not-found; else the canonical update
            // envelope is the full NoteDetails serialization.
            let note = svc_note::update(
                conn,
                &NoteUpdateIn {
                    note_id: p.note_id,
                    title: p.title.clone(),
                    content: p.content.clone(),
                },
            )
            .map_err(guard_err)?
            .ok_or_else(|| guard_err(svc_note::not_found(p.note_id)))?;
            json_ok(&note)
        })
    }

    // Route parity: `DELETE /api/notes/{}`.
    #[tool(description = "Delete a note by its id.")]
    pub async fn delete_note(
        &self,
        Parameters(p): Parameters<NoteIdParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            if !svc_editor::delete_note(conn, &config::vault_dir(), p.note_id).map_err(core_err)? {
                return Err(guard_err(svc_note::not_found(p.note_id)));
            }
            json_ok(&svc_note::DeletedNote {
                deleted_note_id: p.note_id,
            })
        })
    }

    // Route parity: `GET /api/notes`.
    #[tool(description = "Retrieve notes attached to a paper.")]
    pub async fn get_notes_for_paper(
        &self,
        Parameters(p): Parameters<GetNotesForPaperParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            let source_fk = svc_paper::resolve_source_fk(conn, &p.paper_id).map_err(guard_err)?;
            let notes =
                svc_note::list_filtered(conn, Some(source_fk), p.project_id).map_err(core_err)?;
            json_ok(&notes)
        })
    }

    // Route parity: `GET /api/notes`.
    #[tool(description = "Retrieve all notes scoped to a project, across all its papers.")]
    pub async fn get_notes_for_project(
        &self,
        Parameters(p): Parameters<ProjectIdParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            let notes = svc_note::get_many(
                conn,
                &svc_note::Notes {
                    project_fk: Some(p.project_id),
                    ..Default::default()
                },
            )
            .map_err(core_err)?;
            json_ok(&notes)
        })
    }

    // Route parity: `GET /api/trash`.
    #[tool(description = "List all soft-deleted papers and projects currently in the trash.")]
    pub async fn list_trash(&self) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            // Canonical TrashListing envelope (core service::trash).
            json_ok(&linxiv_core::service::trash::list_trash(conn).map_err(core_err)?)
        })
    }

    // Route parity: `DELETE /api/trash/...`.
    #[tool(
        description = "Permanently delete a trashed paper. Only works if the paper is in the trash \
                       unless `force` is true, which skips the trash and deletes an active paper. \
                       Irreversible."
    )]
    pub async fn trash_hard_delete_paper(
        &self,
        Parameters(p): Parameters<HardDeletePaperParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            // require_trashed passing implies the root exists (STATUS='deleted' row),
            // so no separate existence check — same reasoning as cli/cmd/trash.rs.
            if p.force {
                svc_paper::resolve_source_fk(conn, &p.paper_id).map_err(guard_err)?;
            } else {
                svc_paper::require_trashed(conn, &p.paper_id).map_err(guard_err)?;
            }
            svc_paper::hard_delete(conn, &svc_paper::PaperRef::source(p.paper_id.clone()))
                .map_err(core_err)?;
            json_ok(&linxiv_core::service::trash::HardDeletedPaper {
                ok: true,
                hard_deleted: p.paper_id.clone(),
            })
        })
    }

    // Route parity: `POST /api/trash/projects/{}/restore`.
    #[tool(
        description = "Restore a project from the trash. Only works if the project is soft-deleted."
    )]
    pub async fn restore_project_from_trash(
        &self,
        Parameters(p): Parameters<ProjectIdParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            require_trashed_project(conn, p.project_id)?;
            svc_project::restore(
                conn,
                &svc_project::Project {
                    project_fk: Some(p.project_id),
                },
            )
            .map_err(core_err)?;
            json_ok(&linxiv_core::service::trash::RestoredProject {
                ok: true,
                restored_project_id: p.project_id,
            })
        })
    }

    // Route parity: `DELETE /api/trash/projects/{}`.
    #[tool(
        description = "Permanently delete a trashed project. Only works if the project is soft-deleted \
                       unless `force` is true, which skips the trash and deletes an active project. \
                       Irreversible; papers themselves are kept."
    )]
    pub async fn hard_delete_project_from_trash(
        &self,
        Parameters(p): Parameters<HardDeleteProjectParams>,
    ) -> Result<String, ErrorData> {
        self.with_conn(|conn| {
            if p.force {
                svc_project::require(conn, p.project_id).map_err(guard_err)?;
            } else {
                require_trashed_project(conn, p.project_id)?;
            }
            svc_project::hard_delete(
                conn,
                &svc_project::Project {
                    project_fk: Some(p.project_id),
                },
            )
            .map_err(core_err)?;
            json_ok(&linxiv_core::service::trash::HardDeletedProject {
                ok: true,
                hard_deleted_project_id: p.project_id,
            })
        })
    }

    // Route parity: `POST /api/papers/import/pdf`.
    #[tool(description = "Import a local PDF file, extracting paper metadata from its contents.")]
    pub async fn import_pdf(
        &self,
        Parameters(p): Parameters<ImportPdfParams>,
    ) -> Result<String, ErrorData> {
        let pdf_dir = self.pdf_dir.clone();
        let content =
            std::fs::read(&p.file).map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        let max_pdf_bytes = config::UserSettings::load()
            .map_err(core_err)?
            .pdf_save_limit_bytes();
        // Fail-fast pre-read guard: a bad project_id fails before the network
        // resolve burns rate-limit/subprocess budget; commit re-checks.
        self.with_conn(|conn| {
            paper_import::precheck_import_pdf(conn, p.project_id).map_err(|e| match e {
                e @ CoreError::ProjectNotFound(_) => invalid(e.to_string()),
                e => core_err(e),
            })
        })?;
        // Core's two-phase import: resolve (network) outside the lock, commit
        // (quota re-check, membership guard, rollback matrix) under it.
        let resolved = paper_import::resolve_import_pdf(
            &pdf_dir,
            &content,
            max_pdf_bytes,
            &config::data_dir(),
        )
        .await
        .map_err(core_err)?;
        self.with_conn(|conn| {
            match paper_import::commit_import_pdf(
                conn,
                &pdf_dir,
                &content,
                p.project_id,
                max_pdf_bytes,
                resolved,
            ) {
                Ok(result) => json_ok(&result),
                Err(e @ CoreError::ProjectNotFound(_)) => Err(invalid(e.to_string())),
                Err(e @ CoreError::PaperLink(_)) => Err(invalid(e.to_string())),
                Err(e) => Err(core_err(e)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use linxiv_core::models::PaperMetadata;
    use linxiv_core::storage;

    use super::*;
    use serde_json::json;

    /// In-memory DB with a scratch PDF dir; tool methods called directly,
    /// not dispatched through the router.
    fn server(pdf_dir: std::path::PathBuf) -> Server {
        let conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        Server {
            db: Arc::new(linxiv_core::service::db_admin::Db::held(conn)),
            pdf_dir,
            tool_router: Server::tools_notes_pdf_trash(),
        }
    }

    /// Hard-deleting an active paper/project is refused without `force` and
    /// goes through with it; a missing id stays not-found either way.
    #[tokio::test]
    async fn hard_delete_requires_trash_unless_forced() {
        let srv = server(std::env::temp_dir());
        let meta: PaperMetadata = serde_json::from_value(json!({
            "source_id": "arxiv:1",
            "version": 1,
            "title": "T",
            "authors": ["A"],
            "published": "2024-01-01",
            "summary": "S",
        }))
        .unwrap();
        srv.with_conn(|conn| svc_paper::save_paper_metadata(conn, &meta, None))
            .unwrap();
        let project_id = srv
            .with_conn(|conn| {
                svc_project::create(
                    conn,
                    &linxiv_core::models::ProjectIn {
                        name: "P".into(),
                        description: String::new(),
                        color: None,
                        tags: vec![],
                        source_fks: vec![],
                    },
                )
            })
            .unwrap();
        let paper = |force| HardDeletePaperParams {
            paper_id: "arxiv:1".into(),
            force,
        };
        let project = |force| HardDeleteProjectParams { project_id, force };

        srv.trash_hard_delete_paper(Parameters(paper(false)))
            .await
            .unwrap_err();
        srv.hard_delete_project_from_trash(Parameters(project(false)))
            .await
            .unwrap_err();
        assert!(srv
            .with_conn(|conn| svc_paper::resolve_source_fk(conn, "arxiv:1"))
            .is_ok());

        let out = srv
            .trash_hard_delete_paper(Parameters(paper(true)))
            .await
            .unwrap();
        assert_eq!(out, r#"{"ok":true,"hard_deleted":"arxiv:1"}"#);
        let out = srv
            .hard_delete_project_from_trash(Parameters(project(true)))
            .await
            .unwrap();
        assert_eq!(
            out,
            format!(r#"{{"ok":true,"hard_deleted_project_id":{project_id}}}"#)
        );
        let err = srv
            .trash_hard_delete_paper(Parameters(paper(true)))
            .await
            .unwrap_err();
        assert_eq!(err.message.as_ref(), "Paper arxiv:1 not found");
        srv.hard_delete_project_from_trash(Parameters(project(true)))
            .await
            .unwrap_err();
    }
}
