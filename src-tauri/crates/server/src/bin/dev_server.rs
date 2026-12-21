//! Dev-only HTTP shim (D32): serves `/api/*` by dispatching into the SAME
//! in-process router the Tauri app uses (Vite proxies `/api` → :8000). NOT shipped.

use axum::{
    extract::{Request, State},
    response::Response,
    routing::any,
    Router,
};

use linxiv_core::op::Host;
use linxiv_server::{http, open_host};

const ADDR: &str = "127.0.0.1:8000";

#[tokio::main]
async fn main() {
    linxiv_server::init_tracing();
    let state = open_host().expect("init app state");
    tokio::spawn(linxiv_server::journal::run(state.clone()));
    let app = Router::new().fallback(any(dispatch)).with_state(state);
    let listener = tokio::net::TcpListener::bind(ADDR)
        .await
        .expect("bind dev shim");
    eprintln!("linxiv dev shim on http://{ADDR} — Vite proxies /api here.");
    axum::serve(listener, app).await.expect("dev shim serve");
}

async fn dispatch(State(state): State<Host>, req: Request) -> Response {
    let label = format!("{} {}", req.method(), req.uri());
    let result = http::answer(&state, req).await;
    if let Err(e) = &result {
        eprintln!("[dev shim] {label} -> {}: {}", e.status, e.detail);
    }
    http::api_response(result)
}
