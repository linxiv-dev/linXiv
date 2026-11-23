//! Paper tools cluster. User-facing refusals map to `invalid_params` with the exact
//! message; misses word themselves via `CoreError::PaperNotFound`'s Display.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router, ErrorData};
use schemars::JsonSchema;
use serde::Deserialize;

use linxiv_core::service::paper as svc_paper;

use crate::Server;

use crate::util::{core_err, json_ok};

fn paper_key(paper_id: &str) -> svc_paper::PaperRef {
    svc_paper::PaperRef::source(paper_id.to_string())
}

/// Tools that take only a paper source id.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PaperIdParams {
    /// The paper source id (e.g. "arxiv:2204.12985").
    pub paper_id: String,
}

#[tool_router(router = tools_papers, vis = "pub(crate)")]
impl Server {
    #[tool(description = "Restore a soft-deleted (trashed) paper back into the library.")]
    pub async fn restore_paper(
        &self,
        Parameters(PaperIdParams { paper_id }): Parameters<PaperIdParams>,
    ) -> Result<String, ErrorData> {
        let (pdf_path, project_fks) = self
            .with_conn(|conn| {
                if let Err(e) = svc_paper::require_trashed(conn, &paper_id) {
                    return Ok(Err(crate::util::guard_err(e)));
                }
                Ok(Ok(svc_paper::restore(conn, &paper_key(&paper_id))?))
            })
            .map_err(core_err)??;
        json_ok(&linxiv_core::service::trash::RestoredPaper {
            ok: true,
            restored: paper_id,
            pdf_path,
            project_fks,
        })
    }
}
