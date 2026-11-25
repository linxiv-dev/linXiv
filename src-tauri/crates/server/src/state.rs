//! In-process backend state: the host every op runs on.

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::Connection;

use linxiv_core::config;
use linxiv_core::op::{Host, State};
use linxiv_core::service::db_admin::Db;

/// The process's [`Host`]: the database, the PDF and vault directories, and what it adds.
#[derive(Clone)]
pub struct AppState(Host);

impl Deref for AppState {
    type Target = Host;
    fn deref(&self) -> &Host {
        &self.0
    }
}

impl AppState {
    /// Resolve + create the data dir, open the DB, run schema init. Absent a
    /// LINXIV_DATA_DIR override it matches Tauri's `app_data_dir()` (D24).
    pub fn new() -> anyhow::Result<Self> {
        config::init_data_dir()?;
        // Pin the persistent device actor so every CRDT change is attributable.
        if let Err(e) = linxiv_share::init_device_actor(&config::data_dir()) {
            eprintln!("device actor init failed (history will be per-run): {e}");
        }
        // Lazy: init (and its migrations) run once here, then the connection is
        // released, so an idle app or node does not block `restore`.
        Ok(Self(Host::new(
            Arc::new(Db::lazy()?),
            config::pdf_dir(),
            config::vault_dir(),
        )))
    }

    /// Build from already-resolved parts — the DI seam for tests. Not `cfg(test)`
    /// because downstream crates' tests (linxiv-app) build through it too.
    pub fn from_parts(conn: Connection, pdf_dir: PathBuf, vault_dir: PathBuf) -> Self {
        Self(Host::new(Arc::new(Db::held(conn)), pdf_dir, vault_dir))
    }

    /// The same state with one more value for ops to reach by type.
    pub fn with<T: State>(self, state: Arc<T>) -> Self {
        Self(self.0.with(state))
    }

    /// What an op runs on.
    pub fn host(&self) -> Host {
        self.0.clone()
    }
}
