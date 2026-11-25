//! In-process HTTP-shaped router. The webview's `apiFetch` calls the `api`
//! Tauri command with `{method, path, body}`; `route` matches `(method, decoded
//! path segments)` and calls `linxiv-core`. Also entered by the dev HTTP shim
//! (D32), the headless bin, and `remote_query`'s admitted peers.
//!
//! Every route is a declared op: add one with `#[derive(Op)]` in `linxiv_core::service`,
//! in `share` when it needs the share node, or in the headless bin when only that has it.
//!
//! `source_id` segments arrive percent-encoded (the webview `encodeURIComponent`s
//! them), so split first, then `pct_decode` — an old-style id like `math-ph/0309136`
//! stays one segment.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use linxiv_core::error::CoreError;
use linxiv_core::op::{Host, Mutates, Reply};
pub use linxiv_core::sources::http::pct_decode;

use crate::state::AppState;

#[cfg(test)]
mod annotations; // annotation ops through route()
#[cfg(test)]
mod authors; // author ops through route()
#[cfg(test)]
mod editor; // editor ops through route()
#[cfg(test)]
mod feed; // feed ops through route()
#[cfg(test)]
mod graph; // graph op through route()
#[cfg(test)]
mod notes; // note ops through route()
#[cfg(test)]
mod orcid; // orcid ops through route()
#[cfg(test)]
mod papers; // paper ops through route()
#[cfg(test)]
mod pdfs; // pdf ops through route()
#[cfg(test)]
mod projects; // project ops through route()
#[cfg(test)]
mod reading_status; // reading-status ops through route()
#[cfg(test)]
mod search; // search ops through route()
pub mod share; // ShareState and the share ops
#[cfg(test)]
mod sources; // source ops through route()
#[cfg(test)]
mod storage; // storage ops through route()
#[cfg(test)]
mod trash; // trash ops through route()
#[cfg(test)]
mod uploads; // import, export and upload ops through route()
#[cfg(test)]
mod versions; // version ops through route()

/// One webview→backend call. `body` is the parsed JSON request body (None for
/// GET/DELETE without a body), including base64 file uploads (`uploads.rs`).
/// `Serialize` so `remote_backend` can forward the same shape over the wire.
#[derive(Serialize, Deserialize, ts_rs::TS)]
pub struct ApiRequest {
    pub method: String,
    pub path: String,
    #[serde(default)]
    #[ts(type = "unknown", optional)]
    pub body: Option<Value>,
}

/// Error surfaced to the webview. `invoke` rejects with this; `client.ts` turns it
/// back into an `ApiError(status, detail)`, the same shape the `fetch` path threw.
#[derive(Debug, Serialize, ts_rs::TS)]
pub struct ApiError {
    pub status: u16,
    pub detail: String,
}

impl ApiError {
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }
    /// No op has this route: a plain 404.
    pub(crate) fn not_routed() -> Self {
        Self::new(404, "route not found")
    }
}

impl From<CoreError> for ApiError {
    fn from(e: CoreError) -> Self {
        ApiError::new(e.http_status(), e.to_string())
    }
}

pub async fn route(state: &AppState, req: ApiRequest) -> Result<Value, ApiError> {
    Ok(reply(state, req).await?.json()?)
}

/// [`route`] for a door that can send a file too.
pub async fn reply(state: &AppState, req: ApiRequest) -> Result<Reply, ApiError> {
    route_on(state.host(), req).await
}

/// [`route`] for an iroh Remote Query peer: ops may not read or write server paths.
pub async fn route_remote(state: &AppState, req: ApiRequest) -> Result<Value, ApiError> {
    Ok(route_on(state.host().remote(), req).await?.json()?)
}

async fn route_on(host: Host, req: ApiRequest) -> Result<Reply, ApiError> {
    let res = route_inner(host, &req).await;
    if let Err(e) = &res {
        // Annotation errors log at any status: their 4xxs (anchor/source_id
        // validation) are UI-flow bugs, not user typos. A 503 is the share node being off,
        // answered on every paper open and close.
        if (e.status >= 500 && e.status != 503) || req.path.starts_with("/api/annotations") {
            eprintln!(
                "[linxiv] {} {} -> {}: {}",
                req.method, req.path, e.status, e.detail
            );
        }
    }
    res
}

/// Every route is a declared op (`linxiv_core::op::OPS`).
async fn route_inner(host: Host, req: &ApiRequest) -> Result<Reply, ApiError> {
    let (raw_path, raw_query) = req.path.split_once('?').unwrap_or((req.path.as_str(), ""));
    let segs = split_segments(raw_path);
    let s: Vec<&str> = segs.iter().map(String::as_str).collect();
    let found = linxiv_core::op::find(&req.method, &s).ok_or_else(ApiError::not_routed)?;
    let job = found.job(&s, raw_query, req.body.as_ref())?;
    let out = job.exec(host).await?;
    match found.op.mutates {
        Mutates::Nothing => {}
        Mutates::Library => crate::share_sync::nudge_write(),
        Mutates::Share => crate::share_sync::nudge(),
    }
    Ok(out)
}

// ── path/query helpers ──────────────────────────────────────────────────────

/// Split a raw request path into percent-decoded, non-empty segments. Shared
/// by `remote_query` and the `linxiv://` handler.
pub fn split_segments(raw_path: &str) -> Vec<String> {
    raw_path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(pct_decode)
        .collect()
}

/// Parse a raw `k=v&k2=v2` query string, percent-decoding keys and values.
pub(crate) fn parse_query(raw: &str) -> HashMap<String, String> {
    raw.split('&')
        .filter(|s| !s.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (pct_decode(k), pct_decode(v))
        })
        .collect()
}

/// Shared test helpers for the per-group route test modules.
#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use linxiv_core::storage;

    /// DI: an in-memory DB, never the real data dir. pdf/vault roots are unused
    /// by most arms but must be present.
    pub(crate) fn state() -> AppState {
        let conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        AppState::from_parts(conn, std::env::temp_dir(), std::env::temp_dir())
    }

    pub(crate) async fn req(
        st: &AppState,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, ApiError> {
        route(
            st,
            ApiRequest {
                method: method.into(),
                path: path.into(),
                body,
            },
        )
        .await
    }
}

#[cfg(test)]
mod op_tests;

#[cfg(test)]
mod tests {
    use super::testutil::state;
    use super::*;
    use serde_json::json;

    async fn get(st: &AppState, path: &str) -> Result<Value, ApiError> {
        route(
            st,
            ApiRequest {
                method: "GET".into(),
                path: path.into(),
                body: None,
            },
        )
        .await
    }

    #[tokio::test]
    async fn stats_on_empty_db_matches_app_py_envelope() {
        let v = get(&state(), "/api/stats").await.unwrap();
        assert_eq!(
            v,
            json!({
                "paper_count": 0,
                "tag_count": 0,
                "category_count": 0,
                "pdf_count": 0,
                "recent_papers": [],
            })
        );
        // key order is part of the contract (preserve_order); pin it explicitly.
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"{"paper_count":0,"tag_count":0,"category_count":0,"pdf_count":0,"recent_papers":[]}"#
        );
    }

    #[tokio::test]
    async fn categories_on_empty_db_is_an_empty_array() {
        assert_eq!(get(&state(), "/api/categories").await.unwrap(), json!([]));
    }

    #[tokio::test]
    async fn unrouted_path_returns_404() {
        let err = get(&state(), "/api/nope").await.unwrap_err();
        assert_eq!(err.status, 404);
    }

    #[test]
    fn pct_decode_handles_encoded_source_ids() {
        assert_eq!(pct_decode("math-ph%2F0309136"), "math-ph/0309136");
        assert_eq!(pct_decode("2204.12985"), "2204.12985");
        assert_eq!(pct_decode("a%20b"), "a b");
        assert_eq!(pct_decode("trailing%"), "trailing%"); // malformed: left as-is
    }
}
