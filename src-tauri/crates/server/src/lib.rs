//! Tauri-free shared backend: the HTTP-shaped router over `linxiv-core`.
//! Consumed by the Tauri app, the dev-only HTTP shim (D32), and the headless node.

use linxiv_core::config;
use linxiv_core::error::Result;
use linxiv_core::op::Host;
use linxiv_core::service::db_admin::Db;

pub mod full_text_worker;
pub mod http;
pub mod journal;
pub mod p2p_config;
pub mod remote_query;
pub mod route;
pub mod share_sync;
#[cfg(test)]
mod ts_bindings;

pub use linxiv_mcp::init_tracing;

/// Whether a boolean user setting is on; unreadable settings log `off` and read as off.
pub(crate) fn setting_on(key: &str, off: &str) -> bool {
    match config::UserSettings::load() {
        Ok(s) => s.read(key).unwrap_or(false),
        Err(e) => {
            eprintln!("{off}: {e}");
            false
        }
    }
}

/// The process's [`Host`]. Init (and its migrations) runs once here, then the connection is
/// released, so an idle app or node does not block `restore`.
pub fn open_host() -> Result<Host> {
    let host = Host::open(Db::lazy)?;
    // Pin the persistent device actor so every CRDT change is attributable.
    if let Err(e) = linxiv_share::init_device_actor(&config::data_dir()) {
        eprintln!("device actor init failed (history will be per-run): {e}");
    }
    Ok(host)
}
