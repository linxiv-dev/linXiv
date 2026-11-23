//! linXiv MCP server: one tool per declared op (`ops`) over stdio JSON-RPC.

mod ops;
mod util;

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::transport::stdio;
use rmcp::{tool_handler, ServerHandler, ServiceExt};
use tracing_subscriber::EnvFilter;

use linxiv_core::config;
use linxiv_core::service::db_admin::Db;

/// Shared MCP server state: the database handle, the managed PDF root, and the
/// merged tool router.
#[derive(Clone)]
pub struct Server {
    db: Arc<Db>,
    /// Managed PDF directory (`config::pdf_dir()`).
    pdf_dir: PathBuf,
    tool_router: ToolRouter<Self>,
}

impl Server {
    /// Open the data dir, run startup init, then assemble the merged router.
    /// The connection is NOT kept: an editor session that is connected but idle
    /// must not hold the database open, or `restore` can never run.
    pub fn new() -> anyhow::Result<Self> {
        config::init_data_dir()?;
        Ok(Self {
            db: Arc::new(Db::lazy()?),
            pdf_dir: config::pdf_dir(),
            tool_router: ops::tools_ops(),
        })
    }

    /// What an op runs against: the shared DB and the PDF directory.
    pub fn host(&self) -> linxiv_core::op::Host {
        linxiv_core::op::Host {
            db: Arc::clone(&self.db),
            pdf_dir: self.pdf_dir.clone(),
            vault_dir: linxiv_core::config::vault_dir(),
            remote: false,
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "linXiv: search, fetch, organize, and annotate academic papers. Cite papers as \
                 linxiv://paper/{source_fk}?v={version}: get the handle from paper_ref and \
                 verify citations with ref_resolve.",
        )
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // stdout is the JSON-RPC channel; all logs must go to stderr.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let server = Server::new()?;
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
