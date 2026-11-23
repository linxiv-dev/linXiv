//! linXiv MCP server: one tool per declared op (`ops`), served over stdio by the
//! `linxiv-mcp` binary and over HTTP by the headless node (`http`).

pub mod http;
mod ops;
mod util;

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::{tool_handler, ServerHandler};

use linxiv_core::config;
use linxiv_core::op::{Host, OPS};
use linxiv_core::service::db_admin::Db;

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
        config::init_data_dir()?;
        Ok(Self {
            host: Host {
                db: Arc::new(Db::lazy()?),
                pdf_dir: config::pdf_dir(),
                vault_dir: config::vault_dir(),
                remote: false,
            },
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
            host: Host {
                remote: true,
                ..host
            },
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
