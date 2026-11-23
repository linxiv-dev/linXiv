use clap::Subcommand;
use serde::Serialize;

use linxiv_core::config;
use linxiv_core::service::paper_import;

use crate::ctx::Ctx;
use crate::output::{fail, output};

#[derive(Subcommand)]
pub enum PdfCmd {
    // Route parity: `POST /api/papers/import/pdf`.
    /// Import a local PDF (extract metadata)
    Import {
        /// Path to PDF file
        file: String,
        /// Link imported paper to a project
        #[arg(long = "project-id")]
        project_id: Option<i64>,
    },
}

#[derive(Serialize)]
struct ImportedPdf {
    source_id: String,
    title: String,
}

pub async fn run(cmd: PdfCmd, ctx: &mut Ctx) -> anyhow::Result<()> {
    match cmd {
        PdfCmd::Import { file, project_id } => {
            // import_pdf applies the membership guards itself; any failure (read,
            // extract, guard) becomes the JSON error exit.
            let content = std::fs::read(&file).unwrap_or_else(|e| {
                eprintln!("[pdf-import] {e}");
                fail(e)
            });
            let data_dir = config::data_dir();
            let max_pdf_bytes = ctx.settings.pdf_save_limit_bytes();
            let result = paper_import::import_pdf_default(
                &mut ctx.conn,
                &ctx.pdf_dir,
                &content,
                project_id,
                max_pdf_bytes,
                &data_dir,
            )
            .await
            .unwrap_or_else(|e| {
                eprintln!("[pdf-import] {e}");
                fail(e)
            });
            output(&ImportedPdf {
                source_id: result.source_id,
                title: result.title,
            });
        }
    }
    Ok(())
}
