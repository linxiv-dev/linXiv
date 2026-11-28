//! linXiv MCP server: one tool per declared op (`ops`), served over stdio by the
//! `linxiv-mcp` binary and over HTTP by the headless node (`http`).

pub mod http;
mod ops;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::{tool_handler, ServerHandler};
use tracing_subscriber::EnvFilter;

use linxiv_core::op::{Host, OPS};
use linxiv_core::service::db_admin::Db;

/// Core's `tracing` events on stderr; RUST_LOG filters.
pub fn init_tracing() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
}

/// Shared MCP server state: what the ops run against and the tool router.
#[derive(Clone)]
pub struct Server {
    host: Host,
    /// Called after a successful mutating op.
    wrote: fn(),
    tool_router: ToolRouter<Self>,
}

impl Server {
    /// Every tool, on this machine's library: open the data dir and run startup init.
    /// The connection is NOT kept: an editor session that is connected but idle
    /// must not hold the database open, or `restore` can never run.
    pub fn local() -> anyhow::Result<Self> {
        Ok(Self {
            host: Host::open(Db::lazy)?,
            wrote: || {},
            tool_router: ops::tools_ops(),
        })
    }

    /// The same tools without the `local_only` ones, for callers on other machines.
    pub fn remote(host: Host, wrote: fn()) -> Self {
        let mut tool_router = ops::tools_ops();
        for op in OPS.iter().filter(|op| op.local_only()) {
            for tool in op.tools() {
                tool_router.remove_route(tool.name);
            }
        }
        Self {
            host: host.remote(),
            wrote,
            tool_router,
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
