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
use linxiv_core::op::{Host, Reply};
use linxiv_core::service::source::pct_decode;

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
pub(crate) mod live; // /api/share/live arms, entered from share::dispatch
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
}

impl From<CoreError> for ApiError {
    fn from(e: CoreError) -> Self {
        ApiError::new(e.http_status(), e.to_string())
    }
}

/// The share transport's errors carry the same status classes as core's.
impl From<linxiv_share::ShareError> for ApiError {
    fn from(e: linxiv_share::ShareError) -> Self {
        CoreError::from(e).into()
    }
}

pub async fn route(state: &Host, req: ApiRequest) -> Result<Value, ApiError> {
    Ok(reply(state.clone(), req).await?.json()?)
}

/// [`route`] for an iroh Remote Query peer: ops may not read or write server paths.
pub async fn route_remote(state: &Host, req: ApiRequest) -> Result<Value, ApiError> {
    Ok(reply(state.clone().remote(), req).await?.json()?)
}

/// [`route`] for a door that can send a file too.
pub async fn reply(host: Host, req: ApiRequest) -> Result<Reply, ApiError> {
    // Live docs are the one hand-written family (they hold long-lived iroh
    // sessions, not one-shot ops). They are this device's own: a Remote Query
    // peer's host is marked remote (and `remote_query::deny_reason` refuses the
    // group by name), so a peer 404s instead of reaching a live doc.
    if is_live_path(&req.path) {
        if host.remote {
            return Err(ApiError::new(404, "route not found"));
        }
        return Ok(Reply::Json(share::dispatch_live(host, req).await?));
    }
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

/// Whether `path` is one of the live-doc routes (`/api/share/live[/…]`).
fn is_live_path(path: &str) -> bool {
    let raw = path.split('?').next().unwrap_or(path);
    raw == "/api/share/live" || raw.starts_with("/api/share/live/")
}

/// Every route is a declared op (`linxiv_core::op::OPS`).
async fn route_inner(host: Host, req: &ApiRequest) -> Result<Reply, ApiError> {
    let (segs, raw_query) = split_path(&req.path);
    let found = linxiv_core::op::find(&req.method, &segs);
    let found = found.ok_or_else(|| ApiError::new(404, "route not found"))?;
    let job = found.job(&segs, raw_query, req.body.as_ref())?;
    let out = job.exec(host).await?;
    // A share change is due a sync pass even if no mirrored data changed.
    match found.op.noun {
        _ if !found.op.mutates => {}
        "share" => crate::share_sync::nudge(),
        _ => crate::share_sync::nudge_write(),
    }
    Ok(out)
}

/// A decoded request for the hand-written live-doc arms, which predate ops.
pub(crate) struct ReqCtx<'a> {
    pub method: &'a str,
    pub segs: &'a [&'a str],
    pub query: &'a HashMap<String, String>,
    pub body: Option<&'a Value>,
}

impl ReqCtx<'_> {
    pub fn q(&self, key: &str) -> Option<&str> {
        self.query.get(key).map(String::as_str)
    }
    /// Deserialize the JSON body into `T`; 422 on a malformed/missing body.
    pub fn parse_body<T: serde::de::DeserializeOwned>(&self) -> Result<T, ApiError> {
        let body = self
            .body
            .ok_or_else(|| ApiError::new(422, "missing request body"))?;
        serde_json::from_value(body.clone())
            .map_err(|e| ApiError::new(422, format!("invalid request body: {e}")))
    }
}

// ── path/query helpers ──────────────────────────────────────────────────────

pub(crate) fn path_i64(seg: &str) -> Result<i64, ApiError> {
    seg.parse()
        .map_err(|_| ApiError::new(422, format!("Invalid path parameter: {seg:?}")))
}

pub(crate) fn to_value<T: serde::Serialize>(v: &T) -> Result<Value, ApiError> {
    serde_json::to_value(v).map_err(|e| ApiError::new(500, e.to_string()))
}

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

/// A request path's [`split_segments`] and its raw query.
pub(crate) fn split_path(path: &str) -> (Vec<String>, &str) {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    (split_segments(path), query)
}

/// Shared test helpers for the per-group route test modules.
#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use linxiv_core::service::db_admin::Db;
    use linxiv_core::storage;

    /// DI: an in-memory DB, never the real data dir. pdf/vault roots are unused
    /// by most arms but must be present.
    pub(crate) fn state() -> Host {
        let conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        Host::new(Db::held(conn), std::env::temp_dir(), std::env::temp_dir())
    }

    /// A synthetic paper row with the fields most route tests need.
    pub(crate) fn paper_meta(source_id: &str) -> linxiv_core::models::PaperMetadata {
        serde_json::from_value(serde_json::json!({
            "source_id": source_id,
            "version": 1,
            "title": "T",
            "authors": ["A"],
            "published": "2024-01-01",
            "summary": "S",
        }))
        .unwrap()
    }

    /// Save `source_id` through the real writer; returns its stored id.
    pub(crate) fn save_paper(st: &Host, source_id: &str) -> String {
        let meta = paper_meta(source_id);
        st.db
            .with(|c| linxiv_core::service::paper::save_paper_metadata(c, &meta, None))
            .unwrap()
            .0
    }

    pub(crate) async fn req(
        st: &Host,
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

    /// An active project `name` with `tags`, created directly.
    pub(crate) fn project(conn: &mut rusqlite::Connection, name: &str, tags: Vec<String>) -> i64 {
        linxiv_core::service::project::create(
            conn,
            &linxiv_core::models::ProjectIn {
                name: name.into(),
                description: String::new(),
                color: None,
                tags,
                now: Default::default(),
            },
        )
        .unwrap()
    }

    /// A create op on an unknown paper answers 404 and conjures no root row.
    pub(crate) async fn create_404_leaves_no_root(st: &Host, path: &str, body: Value) {
        use linxiv_core::storage::query::DbStatement;
        let err = req(st, "POST", path, Some(body)).await.unwrap_err();
        assert_eq!(err.status, 404);
        let no_root = st
            .db
            .with(|conn| {
                linxiv_core::service::paper::RootById {
                    source_id: "arxiv:404",
                }
                .row(conn)
            })
            .unwrap()
            .is_none();
        assert!(no_root, "a 404 create must not create a root");
    }

    /// Serializes the single-flight op tests: tokio's Mutex, not std's, because
    /// the guard is held across `.await` and std's poisons on panic (one failure
    /// would then panic every sibling in `lock()`).
    static GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// The gate every single-flight op owes: empty library, bad limit, busy slot.
    pub(crate) async fn single_flight_checks(
        path: &str,
        slot: &tokio::sync::Mutex<()>,
        empty: Value,
    ) {
        let _guard = GATE.lock().await;
        assert_eq!(req(&state(), "POST", path, None).await.unwrap(), empty);
        for limit in [0, 101, -3] {
            let body = Some(serde_json::json!({ "limit": limit }));
            let err = req(&state(), "POST", path, body).await.unwrap_err();
            assert_eq!(err.status, 422, "limit={limit}");
        }
        // Holding core's guard sets the flag and resets it on drop.
        let _busy = slot.try_lock().expect("no other pass running");
        let err = req(&state(), "POST", path, None).await.unwrap_err();
        assert_eq!(err.status, 409);
    }
}

#[cfg(test)]
mod op_tests;

#[cfg(test)]
mod tests {
    use super::testutil::{req, state};
    use super::*;
    use serde_json::json;

    async fn get(st: &Host, path: &str) -> Result<Value, ApiError> {
        req(st, "GET", path, None).await
    }

    #[tokio::test]
    async fn stats_on_empty_db_matches_app_py_envelope() {
        let v = get(&state(), "/api/stats").await.unwrap();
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

#[cfg(test)]
mod live_guard_tests {
    use super::*;

    /// A remote host still carrying a `ShareState` must not reach the live
    /// arms: the 404 comes from the route layer, not from a missing state.
    #[tokio::test]
    async fn remote_host_never_reaches_a_live_doc() {
        let dir = std::env::temp_dir().join(format!("linxiv-live-guard-{}", std::process::id()));
        let host = testutil::state().with(std::sync::Arc::new(share::ShareState::new(&dir)));
        let req = ApiRequest {
            method: "GET".into(),
            path: "/api/share/live".into(),
            body: None,
        };
        let err = route_remote(&host, req).await.unwrap_err();
        assert_eq!(err.status, 404, "{err:?}");
    }

    /// The same request from this process's own host reaches the live arms:
    /// with no share node bound it is a 503 from the dispatcher, not a 404.
    #[tokio::test]
    async fn local_host_reaches_the_live_arms() {
        let dir = std::env::temp_dir().join(format!("linxiv-live-local-{}", std::process::id()));
        let host = testutil::state().with(std::sync::Arc::new(share::ShareState::new(&dir)));
        let req = ApiRequest {
            method: "GET".into(),
            path: "/api/share/live".into(),
            body: None,
        };
        let err = route(&host, req).await.unwrap_err();
        assert_eq!(err.status, 503, "{err:?}");
    }
}
