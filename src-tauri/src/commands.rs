//! The `api` invoke command; its logic lives in `linxiv-server` so the headless bins build
//! without Tauri.

use serde_json::Value;

use linxiv_core::op::Host;
use linxiv_server::route::{route, ApiError, ApiRequest};

/// The Tauri command the webview invokes. Thin wrapper over `route`.
#[tauri::command]
pub async fn api(state: tauri::State<'_, Host>, req: ApiRequest) -> Result<Value, ApiError> {
    route(state.inner(), req).await
}
