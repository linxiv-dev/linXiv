//! The linXiv MCP server over stdio JSON-RPC.

use rmcp::transport::stdio;
use rmcp::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // stdout is the JSON-RPC channel; all logs must go to stderr.
    linxiv_mcp::init_tracing();

    let server = linxiv_mcp::Server::local()?;
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
