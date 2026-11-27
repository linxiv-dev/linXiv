//! Remote Query Mode, node half (CONTEXT.md: Remote Query Mode / Member /
//! Provider Access): the Member List with roles, the role gate enforced BEFORE
//! `route()`, and the `linxiv-api/1` handler on the share node's endpoint.
//! Only the headless bin wires this up; the desktop app never serves the ALPN.
//!
//! The Member List governs two doors at once (a known coupling): presence
//! grants relay admission (any role, including `none`); the role grants query
//! rights. Non-members and role-`none` members are refused at the transport
//! (knock logged, nothing answered), so an unadmitted device cannot tell
//! "node offline" from "not admitted".

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use linxiv_p2p::{
    api, ApiHandlerFn, ApiProtocol, ApiResponse, KnockLogFn, MemberCheckFn, TransferLogFn,
    TransferOutcome,
};

use crate::route::{self, ApiRequest};
use linxiv_core::op::{Host, Op, Remote};
pub use linxiv_core::service::members::{
    load_members, member_list_path, save_members, valid_actor_hex, valid_endpoint_id, Member, Role,
};
use linxiv_core::service::pdf_ops::{self, version_rule, ApiCommand, GetPdf, Lenient, PdfPath};

/// Request cap for role `read` (1 MiB); the transport answers 413 past it.
pub const MAX_API_REQUEST: usize = 1024 * 1024;

/// Request cap for role `read-write`: `file_b64` PDF imports cap at 100 MiB,
/// ~133 MiB as base64 plus envelope headroom.
pub const MAX_API_REQUEST_RW: usize = 150 * 1024 * 1024;

// --- wire types (shared with the app's remote_backend client half) ---------

/// linxiv-api/1 response envelope: `{status, body}` on success, `{status,
/// detail}` on error.
#[serde_with::skip_serializing_none]
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ApiEnvelope {
    pub status: u16,
    pub body: Option<Value>,
    pub detail: Option<String>,
    /// Of the byte lane's header.
    #[serde(default, skip_serializing)]
    pub eta_seconds: Lenient<f64>,
}

/// Remote Query failure the webview can distinguish: `{kind: "unreachable" |
/// "remote" | "transport" | "invalid", ...}`. Built by the client half.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteError {
    /// Dial failed or the node closed without answering — offline and
    /// not-admitted are one state on purpose.
    Unreachable { detail: String },
    /// The node answered with an error envelope.
    Remote { status: u16, detail: String },
    /// Transport-level failure that is not a refusal (or a local I/O fault).
    Transport { detail: String },
    /// Bad input: unknown backend id, unparseable address.
    Invalid { detail: String },
}

/// The ONE honest state for refused-or-offline (CONTEXT.md: a non-admitted
/// device is refused indistinguishably from an offline node, by design).
const UNREACHABLE: &str =
    "can't reach this node — it may be offline, or this device isn't admitted yet";

impl RemoteError {
    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::Invalid {
            detail: detail.into(),
        }
    }
    pub fn transport(detail: impl Into<String>) -> Self {
        Self::Transport {
            detail: detail.into(),
        }
    }
    pub fn unreachable() -> Self {
        Self::Unreachable {
            detail: UNREACHABLE.into(),
        }
    }
}

// --- member list ------------------------------------------------------------

/// Relay admission: PRESENCE of any role (including `none`) allows. Empty
/// list (missing file) denies everyone — fail closed.
pub fn relay_allow(members: &[Member], endpoint_id: Option<&str>) -> bool {
    match endpoint_id {
        Some(id) if valid_endpoint_id(id) => members.iter().any(|m| m.id.eq_ignore_ascii_case(id)),
        _ => false,
    }
}

/// Query-door member check reading the on-disk Member List per connection:
/// unknown ids and role-`none` members get `None` (transport refusal).
/// Fail-closed: an unreadable/corrupt list admits nobody.
pub fn file_member_check() -> MemberCheckFn<Member> {
    Arc::new(|peer| {
        load_members()
            .unwrap_or_default()
            .into_iter()
            .find(|m| m.id.eq_ignore_ascii_case(peer) && m.role != Role::None)
    })
}

// --- enforcement ------------------------------------------------------------

/// The remote-surface gate, checked BEFORE `route()` ever runs. `None` =
/// allowed through to the router.
/// - Ops answer by their `remote` policy (settings, env and storage are `Closed`).
/// - `admin` is operator-only: 403 for every role (`/api/admin/db/*` backs up and
///   replaces the whole library).
/// - `read` is GET-only.
/// - External Provider fetches on the node's quota (the `remote = Provider` ops,
///   `GET /api/feed` among them: its `url=` makes the node fetch an arbitrary
///   URL) need Provider Access, which `read` lacks.
///
/// The share and headless ops are `Closed` too. `/api/admin/*` is also denied by name,
/// so a path no op has is no exception.
pub fn deny_reason(role: Role, method: &str, path: &str) -> Option<&'static str> {
    let (segs, _) = route::split_path(path);
    if let Some(found) = linxiv_core::op::find(method, &segs) {
        match found.op.remote {
            Remote::Closed => return Some("op is not served remotely"),
            Remote::Provider if !role.provider_access() => {
                return Some("route requires Provider Access")
            }
            Remote::Write if matches!(role, Role::Read) => return Some("read role cannot write"),
            _ => return role_denial(role, method),
        }
    }
    if segs.get(1).map(String::as_str) == Some("admin") {
        return Some("operator-only route group");
    }
    role_denial(role, method)
}

/// The role rule every admitted route ends on.
fn role_denial(role: Role, method: &str) -> Option<&'static str> {
    match role {
        // Unreachable in production (the member check refuses `none` at the
        // transport); kept fail-closed for any future caller.
        Role::None => Some("role grants no query access"),
        Role::Read if method != "GET" => Some("read role is GET-only"),
        Role::Admin => Some("admin role is reserved; no route grants it yet"),
        _ => None,
    }
}

// --- transfer log -----------------------------------------------------------

const RING_LOG_CAP: usize = 200;

/// The newest entries of a log, and the number of the last one.
#[derive_where::derive_where(Default)]
pub struct RingLog<T> {
    pub seq: u64,
    pub entries: VecDeque<T>,
}

impl<T> RingLog<T> {
    pub fn push(&mut self, seq: u64, entry: T) {
        self.seq = self.seq.max(seq);
        if self.entries.len() >= RING_LOG_CAP {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }
}

/// How a transfer ended.
#[derive(Debug, Clone, Copy, Serialize, schemars::JsonSchema, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
pub enum TransferOutcomeKind {
    Delivered,
    Aborted,
}

/// One byte-lane transfer.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct TransferEntry {
    pub seq: u64,
    pub endpoint_id: String,
    pub outcome: TransferOutcomeKind,
    pub bytes: u64,
}

/// Recent byte-lane outcomes — the sender's own view of each transfer (there
/// is no application-level receipt by design).
/// ponytail: in-memory only, resets on restart; persist if audit matters.
pub type TransferLog = RingLog<TransferEntry>;

impl TransferLog {
    pub fn record(&mut self, endpoint_id: &str, outcome: TransferOutcome) {
        let seq = self.seq + 1;
        let (outcome, bytes) = match outcome {
            TransferOutcome::Delivered { bytes } => (TransferOutcomeKind::Delivered, bytes),
            TransferOutcome::Aborted { sent } => (TransferOutcomeKind::Aborted, sent),
        };
        let endpoint_id = endpoint_id.to_string();
        let entry = TransferEntry {
            seq,
            endpoint_id,
            outcome,
            bytes,
        };
        self.push(seq, entry);
    }
}

// --- protocol handler -------------------------------------------------------

/// Builds the `linxiv-api/1` handler: member gate at the transport, the role
/// gate in front of `route()`, and the PDF byte lane. `transfer_log` is
/// wrapped to also close the per-member rate bookkeeping.
pub fn build_api_proto(
    state: Host,
    member_check: MemberCheckFn<Member>,
    knock_log: KnockLogFn,
    transfer_log: TransferLogFn,
    rate_bps: u64,
) -> ApiProtocol<Member> {
    // Active byte-lane transfers per endpoint id: a member's rate is split
    // across their concurrent streams at admission time.
    // ponytail: rate/active split is fixed at stream start; a true shared
    // token bucket only if mid-transfer fairness ever matters.
    let active: Arc<Mutex<HashMap<String, u64>>> = Default::default();
    let active_dec = active.clone();
    let transfer_log: TransferLogFn = Arc::new(move |peer: &str, outcome| {
        // Endpoint ids compare case-insensitively; the increment keys by the
        // Member List's stored casing, this decrement by the transport's —
        // lowercase both so the bookkeeping always matches.
        let key = peer.to_ascii_lowercase();
        let mut a = active_dec.lock().unwrap();
        if let Some(n) = a.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                a.remove(&key);
            }
        }
        drop(a);
        transfer_log(peer, outcome);
    });
    let handler: ApiHandlerFn<Member> = Arc::new(move |member: Member, body: Vec<u8>| {
        let state = state.clone();
        let active = active.clone();
        Box::pin(async move { handle(&state, member, &body, rate_bps, &active).await })
    });
    ApiProtocol::new(
        member_check,
        knock_log,
        transfer_log,
        handler,
        Arc::new(|m: &Member| match m.role {
            Role::ReadWrite => MAX_API_REQUEST_RW,
            _ => MAX_API_REQUEST,
        }),
    )
}

fn to_env(env: ApiEnvelope) -> Value {
    serde_json::to_value(env).expect("envelope is plain JSON")
}

fn err_env(status: u16, detail: &str) -> Value {
    to_env(ApiEnvelope {
        status,
        detail: Some(detail.into()),
        ..Default::default()
    })
}

async fn handle(
    state: &Host,
    member: Member,
    body: &[u8],
    rate_bps: u64,
    active: &Arc<Mutex<HashMap<String, u64>>>,
) -> ApiResponse {
    let req: ApiRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return ApiResponse::Json(err_env(400, &format!("invalid request: {e}"))),
    };
    if let Some(reason) = deny_reason(member.role, &req.method, &req.path) {
        return ApiResponse::Json(err_env(403, reason));
    }
    // PDF byte lane ([`GetPdf`]), resolved via the same resolver the
    // `pdf path` op uses. Errors answer as a bare envelope
    // (no newline, no bytes) — the client's byte-lane reader handles both.
    let (segs, query) = route::split_path(&req.path);
    let version = None;
    let get = segs.get(2).map(|source_id| GetPdf { source_id, version });
    if get
        .is_some_and(|get| req.method == get.method() && segs == route::split_segments(&get.url()))
    {
        return match PdfPath::from_route(PdfPath::ROUTE.1, &segs, query, None) {
            Ok(p) => pdf_lane(state, p, &member.id, rate_bps, active).await,
            // Only `version` can fail to read.
            Err(e) => ApiResponse::Json(err_env(e.http_status(), &version_rule("version"))),
        };
    }
    // Mutating requests journal their delta under the member's endpoint id
    // (a valid actor), so remote writes need no manual actor pairing.
    let result = if req.method == "GET" {
        route::route_remote(state, req).await
    } else {
        let actor = member.id.to_ascii_lowercase();
        crate::journal::attribute_remote_write(
            state,
            &crate::journal::journal_dir(),
            &actor,
            || route::route_remote(state, req),
        )
        .await
    };
    ApiResponse::Json(match result {
        Ok(body) => to_env(ApiEnvelope {
            status: 200,
            body: Some(body),
            ..Default::default()
        }),
        Err(e) => err_env(e.status, &e.detail),
    })
}

async fn pdf_lane(
    state: &Host,
    PdfPath { source_id, version }: PdfPath,
    peer: &str,
    rate_bps: u64,
    active: &Arc<Mutex<HashMap<String, u64>>>,
) -> ApiResponse {
    let path = match pdf_ops::resolve_pdf(state, &source_id, version) {
        Ok(found) => found.path,
        Err(e) => {
            let e = route::ApiError::from(e);
            return ApiResponse::Json(err_env(e.status, &e.detail));
        }
    };
    let (file, size) = match tokio::fs::File::open(&path).await {
        Ok(f) => match f.metadata().await {
            Ok(m) => (f, m.len()),
            Err(e) => return ApiResponse::Json(err_env(500, &format!("stat pdf: {e}"))),
        },
        Err(e) => return ApiResponse::Json(err_env(500, &format!("open pdf: {e}"))),
    };
    // Admit the transfer: split the member's rate across their concurrent
    // streams. The wrapped transfer_log decrements — it fires exactly once
    // for every Bytes response the transport takes from here.
    let rate = {
        let mut a = active.lock().unwrap();
        // Lowercased to match the transfer_log decrement's key.
        let n = a.entry(peer.to_ascii_lowercase()).or_insert(0);
        *n += 1;
        (rate_bps / *n).max(1)
    };
    ApiResponse::Bytes {
        header: api::byte_header(size, rate),
        source: Box::new(file),
        size,
        rate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(id: &str, role: Role) -> Member {
        Member {
            id: id.into(),
            role,
            ..Default::default()
        }
    }

    #[test]
    fn relay_allow_is_presence_based_and_fail_closed() {
        let id = "ab".repeat(32);
        // Any role admits to the relay — including none.
        for role in [Role::None, Role::Read, Role::ReadWrite, Role::Admin] {
            assert!(relay_allow(&[m(&id, role)], Some(&id)));
        }
        assert!(relay_allow(&[m(&id, Role::None)], Some(&id.to_uppercase())));
        // Missing file => empty list => deny everyone.
        assert!(!relay_allow(&[], Some(&id)));
        // Absent or malformed id => deny.
        let list = vec![m(&id, Role::Read)];
        assert!(!relay_allow(&list, None));
        assert!(!relay_allow(&list, Some("")));
        assert!(!relay_allow(&list, Some("not-hex-garbage")));
        assert!(!relay_allow(&list, Some(&id[..40]))); // too short
    }

    /// The full role × surface matrix `deny_reason` enforces.
    #[test]
    fn enforcement_matrix() {
        let ok = |role, method, path| assert_eq!(deny_reason(role, method, path), None);
        let denied = |role, method, path| assert!(deny_reason(role, method, path).is_some());
        // Closed ops and the admin group: operator-only for EVERY role. pdf-path leaks the
        // node's filesystem layout — remote clients use the byte lane.
        for role in [Role::None, Role::Read, Role::ReadWrite, Role::Admin] {
            denied(role, "GET", "/api/settings");
            denied(role, "PATCH", "/api/settings");
            denied(role, "PATCH", "/api/env");
            denied(role, "PUT", "/api/settings/theme");
            denied(role, "GET", "/api/storage/pre-migration-backups");
            denied(role, "GET", "/api/admin/db/backup");
            denied(role, "POST", "/api/admin/db/import");
            denied(role, "GET", "/api/papers/2204.12985/pdf-path");
            denied(role, "GET", "/api/papers/2204.12985/pdf-path?version=2");
            denied(role, "POST", "/api/storage/restore");
            denied(role, "GET", "/api/pdfs/storage");
        }
        denied(Role::Read, "POST", "/api/pdfs/arxiv:1");
        ok(Role::Read, "GET", "/api/pdfs");
        // read: GET only, no Provider Access (provider groups + the feed
        // fetch, whose url= is a node-side fetch of an arbitrary URL).
        ok(Role::Read, "GET", "/api/papers");
        ok(Role::Read, "GET", "/api/papers/2204.12985/pdf?version=2");
        ok(Role::Read, "GET", "/api/feed/rules");
        denied(Role::Read, "POST", "/api/projects");
        denied(Role::Read, "DELETE", "/api/papers/x");
        denied(Role::Read, "GET", "/api/feed?url=http%3A%2F%2F10.0.0.5%2F");
        // an alias answers by its op's policy
        for path in [
            "/api/sources/arxiv/search",
            "/api/arxiv/search",
            "/api/doi/resolve",
        ] {
            assert!(deny_reason(Role::Read, "GET", path).is_some(), "{path}");
        }
        // read-write: data-plane writes + provider fetches, still no
        // operator groups.
        ok(Role::ReadWrite, "POST", "/api/projects");
        ok(Role::ReadWrite, "GET", "/api/arxiv/search");
        ok(Role::ReadWrite, "GET", "/api/feed?url=http%3A%2F%2Fx%2F");
        // none: nothing (belt — the transport refuses it first).
        denied(Role::None, "GET", "/api/papers");
        denied(Role::Admin, "GET", "/api/papers");
        // Declared ops answer by their `remote` policy.
        ok(Role::Read, "GET", "/api/tags/Neural%20Nets");
        denied(Role::Read, "POST", "/api/papers/x/tags");
        ok(Role::ReadWrite, "DELETE", "/api/tags/3");
        denied(Role::Admin, "GET", "/api/tags");
    }
}

/// In-process protocol round trips: this crate's node handler served over the
/// real transport, driven with the p2p crate's client — the same pairing the
/// headless bin and a remote app will run.
#[cfg(test)]
mod proto_tests {
    use super::*;
    use iroh::{endpoint::presets, protocol::Router, Endpoint};
    use linxiv_core::models::PaperMetadata;
    use linxiv_core::service::db_admin::Db;
    use linxiv_core::service::paper as svc_paper;
    use serde_json::json;

    const RATE: u64 = 1_000_000;

    fn state(pdf_dir: &std::path::Path) -> Host {
        let conn = linxiv_core::storage::open_in_memory().unwrap();
        linxiv_core::storage::init_db(&conn).unwrap();
        Host::new(Db::held(conn), pdf_dir.to_path_buf(), std::env::temp_dir())
    }

    struct Node {
        router: Router,
        addr: iroh::EndpointAddr,
        knocks: Arc<Mutex<Vec<String>>>,
        transfers: Arc<Mutex<TransferLog>>,
    }

    /// Serve `state` behind an injected member list, never the on-disk one.
    async fn serve(state: Host, members: Vec<Member>) -> Node {
        let knocks: Arc<Mutex<Vec<String>>> = Default::default();
        let transfers: Arc<Mutex<TransferLog>> = Default::default();
        let member_check: MemberCheckFn<Member> = Arc::new(move |peer| {
            members
                .iter()
                .find(|m| m.id.eq_ignore_ascii_case(peer) && m.role != Role::None)
                .cloned()
        });
        let k = knocks.clone();
        let t = transfers.clone();
        let proto = build_api_proto(
            state,
            member_check,
            Arc::new(move |peer: &str| k.lock().unwrap().push(peer.to_string())),
            Arc::new(move |peer: &str, outcome| t.lock().unwrap().record(peer, outcome)),
            RATE,
        );
        let server = Endpoint::builder(presets::Minimal).bind().await.unwrap();
        let router = Router::builder(server).accept(api::ALPN, proto).spawn();
        let addr = router.endpoint().addr();
        Node {
            router,
            addr,
            knocks,
            transfers,
        }
    }

    async fn client() -> Endpoint {
        Endpoint::builder(presets::Minimal).bind().await.unwrap()
    }

    fn req(method: &str, path: &str, body: Value) -> Value {
        json!({ "method": method, "path": path, "body": body })
    }

    /// Share's node, as headless installs it: the api ALPN is refused until set, then served.
    #[tokio::test(flavor = "multi_thread")]
    async fn share_node_serves_the_api_once_set() {
        let dir = tempfile::tempdir().unwrap();
        let ep = client().await;
        let id = ep.id().to_string();
        let member = Member {
            id,
            role: Role::Read,
            ..Default::default()
        };
        let check: MemberCheckFn<Member> =
            Arc::new(move |peer| member.id.eq_ignore_ascii_case(peer).then(|| member.clone()));
        let (knock, transfer) = (Arc::new(|_: &str| {}), Arc::new(|_: &str, _| {}));
        let proto = build_api_proto(state(dir.path()), check, knock, transfer, RATE);
        let (share, p2p) = (dir.path().join("share"), dir.path().join("p2p"));
        let node = linxiv_share::ShareNode::bind(share, &p2p, true, None, None)
            .await
            .unwrap();
        let addr = node.endpoint().addr();
        let papers = req("GET", "/api/papers", Value::Null);
        let conn = api::connect(&ep, addr.clone()).await.unwrap();
        let refused = api::request(&conn, &papers)
            .await
            .expect_err("no api set yet");
        assert!(matches!(refused, linxiv_p2p::ApiClientError::Refused));
        node.set_api_protocol(Box::new(proto));
        let conn = api::connect(&ep, addr).await.unwrap();
        assert_eq!(api::request(&conn, &papers).await.unwrap()["status"], 200);
        node.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_id_refused_at_transport_and_knock_logged() {
        let dir = tempfile::tempdir().unwrap();
        let node = serve(state(dir.path()), vec![]).await;
        let ep = client().await;
        let conn = api::connect(&ep, node.addr.clone()).await.unwrap();
        let err = api::request(&conn, &req("GET", "/api/papers", Value::Null))
            .await
            .expect_err("stranger must get no answer");
        assert!(matches!(err, linxiv_p2p::ApiClientError::Refused));
        assert_eq!(*node.knocks.lock().unwrap(), vec![ep.id().to_string()]);
        node.router.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_member_is_get_only_and_gated() {
        let dir = tempfile::tempdir().unwrap();
        let ep = client().await;
        let node = serve(
            state(dir.path()),
            vec![Member {
                id: ep.id().to_string(),
                role: Role::Read,
                ..Default::default()
            }],
        )
        .await;
        let conn = api::connect(&ep, node.addr.clone()).await.unwrap();
        // GET papers: through the gate, answered by route().
        let env = api::request(&conn, &req("GET", "/api/papers", Value::Null))
            .await
            .unwrap();
        assert_eq!(env["status"], 200, "got {env}");
        assert!(env["body"].is_array(), "got {env}");
        // Writes, operator groups and provider fetches: 403 before route()
        // runs (no network touched).
        for (method, path) in [
            ("POST", "/api/projects"),
            ("GET", "/api/settings"),
            ("PATCH", "/api/env"),
            ("GET", "/api/storage/pre-migration-backups"),
            ("GET", "/api/arxiv/search"),
            ("GET", "/api/feed?url=http%3A%2F%2F10.0.0.5%2F"),
            ("GET", "/api/papers/2204.12985/pdf-path"),
        ] {
            let env = api::request(&conn, &req(method, path, json!({ "name": "P" })))
                .await
                .unwrap();
            assert_eq!(env["status"], 403, "{method} {path}: {env}");
        }
        assert!(node.knocks.lock().unwrap().is_empty());
        node.router.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_write_member_can_write_and_reach_sources() {
        let dir = tempfile::tempdir().unwrap();
        let ep = client().await;
        let node = serve(
            state(dir.path()),
            vec![Member {
                id: ep.id().to_string(),
                role: Role::ReadWrite,
                ..Default::default()
            }],
        )
        .await;
        let conn = api::connect(&ep, node.addr.clone()).await.unwrap();
        let env = api::request(&conn, &req("POST", "/api/projects", json!({ "name": "P" })))
            .await
            .unwrap();
        assert_eq!(env["status"], 200, "got {env}");
        // Past the Provider Access gate: an unrouted provider path is a plain
        // 404 from route(), not the gate's 403 (no network touched).
        let env = api::request(&conn, &req("GET", "/api/arxiv/nope", Value::Null))
            .await
            .unwrap();
        assert_eq!(env["status"], 404, "got {env}");
        // Operator groups stay closed even for read-write.
        for (method, path) in [("PATCH", "/api/settings"), ("PATCH", "/api/env")] {
            let env = api::request(&conn, &req(method, path, json!({})))
                .await
                .unwrap();
            assert_eq!(env["status"], 403, "{method} {path}: {env}");
        }
        node.router.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn request_cap_is_role_aware() {
        let dir = tempfile::tempdir().unwrap();
        // ~2 MiB body: past the read cap, well under the read-write cap.
        let big = json!({ "pad": "x".repeat(2 * 1024 * 1024) });
        // read: the transport answers 413 before any routing.
        let ep = client().await;
        let node = serve(
            state(dir.path()),
            vec![Member {
                id: ep.id().to_string(),
                role: Role::Read,
                ..Default::default()
            }],
        )
        .await;
        let conn = api::connect(&ep, node.addr.clone()).await.unwrap();
        let env = api::request(&conn, &req("GET", "/api/papers", big.clone()))
            .await
            .unwrap();
        assert_eq!(env["status"], 413, "got {env}");
        node.router.shutdown().await.unwrap();
        // read-write: the same body clears the cap — an unrouted path is
        // route()'s 404, proving the request was read and dispatched.
        let ep = client().await;
        let node = serve(
            state(dir.path()),
            vec![Member {
                id: ep.id().to_string(),
                role: Role::ReadWrite,
                ..Default::default()
            }],
        )
        .await;
        let conn = api::connect(&ep, node.addr.clone()).await.unwrap();
        let env = api::request(&conn, &req("POST", "/api/nope", big))
            .await
            .unwrap();
        assert_eq!(env["status"], 404, "got {env}");
        node.router.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pdf_lane_delivers_exact_bytes_and_logs_the_transfer() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        // A saved paper whose managed PDF exists on disk.
        let meta: PaperMetadata = serde_json::from_value(json!({
            "source_id": "arxiv:2204.12985",
            "version": 1,
            "title": "T",
            "authors": ["A"],
            "published": "2024-01-01",
            "summary": "S",
        }))
        .unwrap();
        st.db
            .with(|conn| svc_paper::save_paper_metadata(conn, &meta, None))
            .unwrap();
        let bytes: Vec<u8> = (0..30_000u32).map(|i| (i % 251) as u8).collect();
        let name = svc_paper::pdf_on_disk_name("arxiv:2204.12985", 1);
        std::fs::write(dir.path().join(name), &bytes).unwrap();

        let ep = client().await;
        let node = serve(
            st,
            vec![Member {
                id: ep.id().to_string(),
                role: Role::Read, // GET: the lane is open to readers
                ..Default::default()
            }],
        )
        .await;
        let conn = api::connect(&ep, node.addr.clone()).await.unwrap();
        let (header, lane) = api::request_bytes(
            &conn,
            &req("GET", "/api/papers/arxiv%3A2204.12985/pdf", Value::Null),
        )
        .await
        .unwrap();
        assert_eq!(header["status"], 200, "got {header}");
        assert_eq!(header["size"], bytes.len() as u64);
        assert_eq!(header["rate"], RATE);
        assert!(header["eta_seconds"].as_f64().unwrap() > 2.0);
        assert_eq!(lane.size(), bytes.len() as u64);
        assert_eq!(lane.read_to_vec().await.unwrap(), bytes);
        // The sender logs Delivered after its own finish(), which races our
        // read completing; poll briefly like the p2p crate's lane test.
        for _ in 0..50 {
            if !node.transfers.lock().unwrap().entries.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        {
            let transfers = node.transfers.lock().unwrap();
            let entry = transfers.entries.back().expect("a logged transfer");
            let entry = serde_json::to_value(entry).unwrap();
            assert_eq!(entry["endpoint_id"], ep.id().to_string());
            assert_eq!(entry["outcome"], "delivered");
            assert_eq!(entry["bytes"], bytes.len() as u64);
        }

        // Error case: bare error envelope, no bytes, nothing logged.
        let (header, lane) =
            api::request_bytes(&conn, &req("GET", "/api/papers/nope/pdf", Value::Null))
                .await
                .unwrap();
        assert_eq!(header["status"], 404, "got {header}");
        assert_eq!(lane.size(), 0);
        assert_eq!(node.transfers.lock().unwrap().entries.len(), 1);
        node.router.shutdown().await.unwrap();
    }

    /// The stream accounting increments by the Member List's stored casing
    /// and decrements by the transport's: with an UPPERCASE list entry the
    /// count must still return to zero, so a second transfer gets the full
    /// rate instead of a forever-shrunk share.
    #[tokio::test(flavor = "multi_thread")]
    async fn pdf_lane_bookkeeping_survives_member_id_casing() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let meta: PaperMetadata = serde_json::from_value(json!({
            "source_id": "arxiv:2204.12985",
            "version": 1,
            "title": "T",
            "authors": ["A"],
            "published": "2024-01-01",
            "summary": "S",
        }))
        .unwrap();
        st.db
            .with(|conn| svc_paper::save_paper_metadata(conn, &meta, None))
            .unwrap();
        let name = svc_paper::pdf_on_disk_name("arxiv:2204.12985", 1);
        std::fs::write(dir.path().join(name), b"%PDF-tiny").unwrap();

        let ep = client().await;
        let node = serve(
            st,
            vec![Member {
                id: ep.id().to_string().to_ascii_uppercase(),
                role: Role::Read,
                ..Default::default()
            }],
        )
        .await;
        let conn = api::connect(&ep, node.addr.clone()).await.unwrap();
        for done in 0..2u64 {
            // Wait for the previous transfer's decrement (the wrapped
            // transfer_log decrements before it logs) so admissions never
            // legitimately overlap.
            for _ in 0..50 {
                if node.transfers.lock().unwrap().entries.len() as u64 == done {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let (header, lane) = api::request_bytes(
                &conn,
                &req("GET", "/api/papers/arxiv%3A2204.12985/pdf", Value::Null),
            )
            .await
            .unwrap();
            assert_eq!(header["status"], 200, "got {header}");
            assert_eq!(header["rate"], RATE, "transfer {done}: count leaked");
            lane.read_to_vec().await.unwrap();
        }
        node.router.shutdown().await.unwrap();
    }
}
