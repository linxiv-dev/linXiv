use clap::Subcommand;

use crate::ctx::Ctx;
use crate::output::{as_source_id, fail, output};

use linxiv_core::service::paper as svc_paper;

#[derive(Subcommand)]
pub enum PaperCmd {
    /// Restore a soft-deleted paper
    Restore { source_id: String },
}

fn paper(source_id: &str) -> svc_paper::PaperRef {
    svc_paper::PaperRef::source(source_id.to_string())
}

pub async fn run(cmd: PaperCmd, ctx: &mut Ctx) -> anyhow::Result<()> {
    match cmd {
        // Only valid from trash; returns pdf path + project links.
        PaperCmd::Restore { source_id } => {
            let source_id = as_source_id(&ctx.conn, &source_id);
            svc_paper::require_trashed(&ctx.conn, &source_id).unwrap_or_else(|e| fail(e));
            let (pdf_path, project_fks) = svc_paper::restore(&mut ctx.conn, &paper(&source_id))?;
            output(&linxiv_core::service::trash::RestoredPaper {
                ok: true,
                restored: source_id,
                pdf_path,
                project_fks,
            });
        }
    }
    Ok(())
}
