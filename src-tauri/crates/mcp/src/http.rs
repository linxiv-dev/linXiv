//! The MCP server over streamable HTTP, stateless: one JSON reply per POST.

use std::sync::Arc;

use linxiv_core::op::Host;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};

use crate::Server;

pub type Service = StreamableHttpService<Arc<Server>, NeverSessionManager>;

/// A browser page from anywhere else gets 403 (DNS rebinding); non-browser clients send no
/// Origin. Not "same as Host": under rebinding both are the attacker's name.
const ALLOWED_ORIGINS: [&str; 3] = ["http://localhost", "http://127.0.0.1", "http://[::1]"];

/// `host`'s library for remote MCP clients; `wrote` runs after each successful write.
pub fn service(host: Host, wrote: fn()) -> Service {
    let server = Arc::new(Server::remote(host, wrote));
    StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::default(),
        StreamableHttpServerConfig::default()
            .with_stateful_mode(false)
            .with_json_response(true)
            // A headless node answers to whatever name its owner gave it.
            .disable_allowed_hosts()
            .with_allowed_origins(ALLOWED_ORIGINS),
    )
}
