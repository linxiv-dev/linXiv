//! The `api` invoke command and background-task spawners; thin wrappers — the
//! logic lives in `linxiv-server` so the headless bins build without Tauri.

use serde_json::Value;
use tauri::Manager;

use linxiv_server::route::{route, ApiError, ApiRequest};
use linxiv_server::state::AppState;
use linxiv_server::{full_text_worker, journal};

/// The Tauri command the webview invokes. Thin wrapper over `route`.
#[tauri::command]
pub async fn api(state: tauri::State<'_, AppState>, req: ApiRequest) -> Result<Value, ApiError> {
    route(state.inner(), req).await
}

/// Journal loop, spawned unconditionally — history/undo must work with the
/// p2p node unbound, unlike the interval sync.
pub fn spawn_journal_loop(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            {
                let state = app.state::<AppState>();
                journal::write_all(&state, &journal::journal_dir());
            }
            journal::next_due().await;
        }
    });
}

/// Spawn the full-text worker for the life of the app; restart-on-panic
/// semantics live in `full_text_worker::supervise`.
pub fn spawn_full_text_worker(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(full_text_worker::supervise(move || {
        let app = app.clone();
        async move { full_text_worker::run(&app.state::<AppState>()).await }
    }));
}
