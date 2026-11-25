//! Headless linXiv node (containerized / self-hosted): the full `/api/*` router
//! over HTTP, plus the iroh share node, the background sync, `/mcp`, and the ops
//! only this bin has (status, the admin page and its routes, the relay's check).
//!
//! Auth: `LINXIV_API_TOKEN` gates every request but `GET /admin` behind
//! `Authorization: Bearer <token>`. Fail-closed: a non-loopback
//! `LINXIV_HTTP_ADDR` without a token refuses to start (the container image
//! binds `0.0.0.0:8000`, so it always needs one); loopback without a token
//! stays open for the dev loop. Relay settings are the app's own on-disk
//! settings (`p2p_relay_url` / `p2p_relay_auth_token` / `p2p_relay_only`):
//! set via `PATCH /api/settings`, then `POST /api/share/relay/reconnect`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
    routing::any,
    Router,
};

use base64::Engine;
use clap::Args;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing_subscriber::EnvFilter;
use ts_rs::TS;

use linxiv_core::error::{CoreError, Result};
use linxiv_core::op::{self, op_state, register_op, FileOut, Host, Op};
use linxiv_core::service::{db_admin, feed};
use linxiv_core::storage::ImportReport;
use linxiv_server::http::{self, detail, MAX_BODY};
use linxiv_server::remote_query::{
    self, load_members, relay_allow, save_members, valid_endpoint_id, Member, Role, TransferEntry,
    TransferLog,
};
use linxiv_server::route::share::ShareState;
use linxiv_server::route::{reply, share};
use linxiv_server::state::AppState;
use linxiv_server::{full_text_worker, journal, p2p_config, share_sync};

/// Static admin page. Secretless, so served without auth; its calls carry the token
/// from sessionStorage.
const ADMIN_HTML: &str = include_str!("../headless_admin.html");

#[derive(Clone)]
struct Ctx {
    /// Its host has the [`ShareState`], the [`Node`] and the [`Mcp`].
    state: AppState,
    /// Bearer token; `None` only on loopback. `GET /admin` is exempt.
    token: Option<Arc<str>>,
}

impl Ctx {
    fn new(
        library: AppState,
        share: Arc<ShareState>,
        node: Arc<Node>,
        token: Option<Arc<str>>,
    ) -> Self {
        let state = library.with(share).with(node);
        let mcp = linxiv_mcp::http::service(state.host(), share_sync::nudge_write);
        Self {
            state: state.with(Arc::new(Mcp(mcp))),
            token,
        }
    }
}

/// What this bin's ops reach, besides the library and the share node.
struct Node {
    started: Instant,
    /// Relay access log + serialization of member-list file writes.
    /// ponytail: one Mutex around list+log; split if relay checks ever contend.
    relay: Mutex<RelayLog>,
    /// Byte-lane transfer outcomes (Remote Query Mode PDF lane).
    transfers: Mutex<TransferLog>,
}

op_state!(Node);

impl Node {
    fn new(relay_log: std::path::PathBuf) -> Self {
        Self {
            started: Instant::now(),
            relay: Mutex::new(RelayLog::open(relay_log)),
            transfers: Mutex::new(TransferLog::default()),
        }
    }
}

/// Seed `p2p_relay_url` / `p2p_relay_auth_token` from `LINXIV_P2P_RELAY_URL` /
/// `LINXIV_P2P_RELAY_TOKEN` when blank — a fresh (or `--rm`) container has no
/// settings file, and with no relay URL the node can't mint a Node Address.
/// First boot only; `PATCH /api/settings` wins afterward.
fn seed_relay_from_env() {
    let url = std::env::var("LINXIV_P2P_RELAY_URL").unwrap_or_default();
    if url.is_empty() {
        return;
    }
    let Ok(mut settings) = linxiv_core::config::UserSettings::load() else {
        eprintln!("warning: settings unreadable; LINXIV_P2P_RELAY_URL not applied");
        return;
    };
    let blank = |s: &linxiv_core::config::UserSettings, k: &str| {
        s.read(k).is_none_or(|v: String| v.is_empty())
    };
    if !blank(&settings, "p2p_relay_url") {
        return;
    }
    let mut apply = || -> Result<()> {
        settings.set("p2p_relay_url", url.clone().into())?;
        let token = std::env::var("LINXIV_P2P_RELAY_TOKEN").unwrap_or_default();
        if !token.is_empty() && blank(&settings, "p2p_relay_auth_token") {
            settings.set("p2p_relay_auth_token", token.into())?;
        }
        Ok(())
    };
    match apply() {
        Ok(()) => eprintln!("linxiv headless: relay seeded from env: {url}"),
        Err(e) => eprintln!("warning: seeding relay from env failed: {e}"),
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let data_dir = linxiv_core::config::init_data_dir().expect("init data dir");
    eprintln!("linxiv headless: data dir {}", data_dir.display());
    seed_relay_from_env();
    let node = Arc::new(Node::new(data_dir.join("relay_access_log.jsonl")));
    // For the loops and the API installed on the share node: without the share state, which
    // holds that API and so would hold itself.
    let library = AppState::new().expect("init app state");
    // Keychain access is sync (and absent in containers, where the
    // LINXIV_P2P_PASSPHRASE fallback applies) — keep it off the async runtime.
    let dek = tokio::task::spawn_blocking(p2p_config::p2p_dek)
        .await
        .expect("resolve p2p dek");
    let (share_state, node_bound) = share::startup_share_state(dek)
        .await
        .expect("init share state");
    let share = Arc::new(share_state);
    let addr = std::env::var("LINXIV_HTTP_ADDR").unwrap_or_else(|_| "127.0.0.1:8000".into());
    let token: Option<Arc<str>> = std::env::var("LINXIV_API_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
        .map(Into::into);
    // Fail closed: an unauthenticated API is only acceptable on loopback.
    // An unparseable addr (e.g. a hostname) counts as non-loopback.
    let loopback = addr
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|a| a.ip().is_loopback());
    if token.is_none() && !loopback {
        eprintln!(
            "error: LINXIV_HTTP_ADDR={addr} is not loopback and LINXIV_API_TOKEN is unset; \
             refusing to serve an unauthenticated API beyond localhost"
        );
        std::process::exit(1);
    }

    let ctx = Ctx::new(library.clone(), share.clone(), node.clone(), token);
    if node_bound && share.mark_sync_started() {
        tokio::spawn(share_sync::interval_sync(library.host(), share.clone()));
    }
    let library = Arc::new(library);
    // Unconditional: history/undo must journal even with the p2p node unbound.
    journal::spawn_journal_loop(library.clone());
    install_remote_query(library.clone(), &share, node).await;
    // Idles until `full_text_worker_enabled` is switched on, same as the app.
    full_text_worker::spawn_headless(library.clone());
    spawn_feed_poll(library);
    // An always-on node on a laptop/desktop must not suspend out from under
    // its peers.
    #[cfg(target_os = "linux")]
    let _sleep_inhibitor = inhibit_sleep().await;

    let auth = if ctx.token.is_some() {
        "bearer auth"
    } else {
        "UNAUTHENTICATED (loopback)"
    };
    let app = app(ctx);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind headless server");
    eprintln!("linxiv headless on http://{addr} (node bound: {node_bound}, {auth})");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("headless serve");
    // Close the iroh endpoint + router explicitly — Drop is not enough.
    if let Err(e) = share.shutdown().await {
        eprintln!("warning: share node shutdown: {e}");
    }
}

/// The full router: every path through `dispatch`, gzip on negotiation.
fn app(ctx: Ctx) -> Router {
    Router::new()
        .fallback(any(dispatch))
        .layer(tower_http::compression::CompressionLayer::new())
        .with_state(ctx)
}

/// Take a systemd-logind sleep+idle inhibitor for the process lifetime (opt out:
/// `LINXIV_ALLOW_SLEEP=1`). The lock is a pipe fd — logind releases it however
/// this process exits; where login1 is absent, one stderr line.
#[cfg(target_os = "linux")]
async fn inhibit_sleep() -> Option<zbus::zvariant::OwnedFd> {
    if std::env::var("LINXIV_ALLOW_SLEEP").as_deref() == Ok("1") {
        eprintln!("linxiv headless: LINXIV_ALLOW_SLEEP=1 set; system sleep settings apply");
        return None;
    }
    let take = async {
        let conn = zbus::Connection::system().await?;
        let reply = conn
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Inhibit",
                &(
                    "sleep:idle",
                    "linxiv-headless",
                    "serving the linXiv API and p2p node",
                    "block",
                ),
            )
            .await?;
        reply.body().deserialize::<zbus::zvariant::OwnedFd>()
    };
    // A wedged (present but unresponsive) system bus must not block startup.
    match tokio::time::timeout(Duration::from_secs(10), take).await {
        Ok(Ok(fd)) => {
            eprintln!("linxiv headless: sleep/idle inhibited while running (LINXIV_ALLOW_SLEEP=1 to opt out)");
            Some(fd)
        }
        Ok(Err(e)) => {
            eprintln!(
                "linxiv headless: sleep inhibit unavailable ({e}); system sleep settings apply"
            );
            None
        }
        Err(_) => {
            eprintln!("linxiv headless: sleep inhibit timed out; system sleep settings apply");
            None
        }
    }
}

/// Resolves on SIGTERM (docker/podman stop — this bin is PID 1, which gets no
/// default signal handling) or ctrl-c.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .expect("install ctrl-c handler");
    eprintln!("linxiv headless: shutting down");
}

/// Constant-time byte comparison (length still leaks; that's standard for
/// bearer tokens).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `Some(response)` when the request must be rejected.
fn check_auth(ctx: &Ctx, req: &Request) -> Option<Response> {
    let Some(token) = &ctx.token else { return None };
    let presented = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match presented {
        Some(p) if ct_eq(p.as_bytes(), token.as_bytes()) => None,
        _ => Some(detail(
            StatusCode::UNAUTHORIZED,
            "missing or invalid bearer token",
        )),
    }
}

/// Remote Query Mode: serve `linxiv-api/1` on the share node's endpoint.
/// Registered through `install_api` so a relay-reconnect rebind re-applies
/// the handler; refused knocks log with `source: "api"`.
async fn install_remote_query(state: Arc<AppState>, share: &ShareState, node: Arc<Node>) {
    let log = node.clone();
    let knock: linxiv_p2p::KnockLogFn = Arc::new(move |peer: &str| {
        log.relay.lock().unwrap().push(Some(peer), false, "api");
    });
    let transfer: linxiv_p2p::TransferLogFn = Arc::new(move |peer: &str, outcome| {
        node.transfers.lock().unwrap().push(peer, outcome);
    });
    let proto = remote_query::build_api_proto(
        state,
        remote_query::file_member_check(),
        knock,
        transfer,
        remote_query::pdf_rate_bps(),
    );
    share
        .install_api(Arc::new(move |node| {
            node.set_api_protocol(Box::new(proto.clone()));
        }))
        .await;
}

/// Feed poll default. Cadence comes from `headless_feed_poll_minutes` (default
/// 30), re-read every tick so a settings PATCH applies without a restart;
/// no-op while `home_feed_url` is unset.
const FEED_POLL_DEFAULT: Duration = Duration::from_secs(30 * 60);

/// `headless_feed_poll_minutes` → sleep duration. Missing / non-positive /
/// overflowing falls back to the default rather than a hot loop.
fn feed_poll_period(minutes: Option<i64>) -> Duration {
    minutes
        .filter(|&m| m > 0)
        .and_then(|m| (m as u64).checked_mul(60))
        .map(Duration::from_secs)
        .unwrap_or(FEED_POLL_DEFAULT)
}

fn spawn_feed_poll(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            let mut period = FEED_POLL_DEFAULT;
            match linxiv_core::config::UserSettings::load() {
                Ok(s) => {
                    period = feed_poll_period(s.read("headless_feed_poll_minutes"));
                    let url: String = s.read("home_feed_url").unwrap_or_default();
                    let url = Some(url.trim().to_string()).filter(|u| !u.is_empty());
                    if let Some(url) = url {
                        let p = feed::FeedGet { url: url.clone() };
                        if let Err(e) = feed::get(state.host(), p).await {
                            eprintln!("feed poll {url}: {e}");
                        }
                    }
                }
                Err(e) => eprintln!("feed poll: settings unreadable: {e}"),
            }
            tokio::time::sleep(period).await;
        }
    });
}

// --- Relay access control + Member List ------------------------------------
// iroh-relay's `access.http` POSTs `/api/relay-access` with an
// `X-Iroh-NodeId` header per connecting endpoint (1.0.2's X_IROH_ENDPOINT_ID
// const; we also accept `X-Iroh-Endpoint-Id`, the name its docs use, in case
// a later release renames it). Only a 200 with the body `true` allows.
// Decision source: the Member List at `<data_dir>/relay_allowlist.json`
// (`remote_query::Member`; legacy bare strings = role none) — missing/empty
// file denies everyone. Relay admission is presence-based; the role only
// governs Remote Query Mode rights.

const RELAY_LOG_CAP: usize = 200;

/// Rotate the on-disk audit file past this size (one `.1` generation kept),
/// so a hammered public node can't grow it without bound.
const RELAY_LOG_FILE_CAP: u64 = 5 * 1024 * 1024;

/// One access decision, also the JSONL line persisted on disk. Loads default
/// missing fields.
#[derive(Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
#[serde(default)]
struct RelayLogEntry {
    seq: u64,
    at: String,
    endpoint_id: Option<String>,
    allowed: bool,
    source: String,
}

/// Recent relay decisions plus refused api knocks (`source`: "relay" vs
/// "api"), appended as JSONL under the data dir so the trail survives
/// restarts; the in-memory tail serves the admin route.
struct RelayLog {
    seq: u64,
    entries: VecDeque<RelayLogEntry>,
    /// Append handle; `None` when the file can't be opened (warned once at
    /// startup) — the in-memory log keeps working.
    file: Option<std::fs::File>,
    path: std::path::PathBuf,
}

/// Knock ids are attacker-controlled bytes (a real endpoint id is 64 hex
/// chars): strip control characters and clamp before storing and rendering.
fn clean_log_id(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(128).collect()
}

impl RelayLog {
    /// Open (or create) the JSONL audit file and seed the in-memory tail +
    /// `seq` from it, so restarts continue the sequence instead of resetting.
    fn open(path: std::path::PathBuf) -> Self {
        let mut seq = 0;
        let mut entries = VecDeque::new();
        // Rotated generation first, so a restart right after rotation still
        // shows the recent tail, not just the few post-rotation entries.
        let rotated = std::fs::read_to_string(path.with_extension("jsonl.1")).unwrap_or_default();
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        for e in rotated
            .lines()
            .chain(current.lines())
            .filter_map(|l| serde_json::from_str::<RelayLogEntry>(l).ok())
        {
            seq = seq.max(e.seq);
            if entries.len() >= RELAY_LOG_CAP {
                entries.pop_front();
            }
            entries.push_back(e);
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| eprintln!("warning: access log {} unwritable: {e}", path.display()))
            .ok();
        // A crash mid-write leaves a torn final line; terminate it so the
        // next entry doesn't merge into it and take both down at parse time.
        if !current.is_empty() && !current.ends_with('\n') {
            if let Some(f) = &mut file {
                use std::io::Write;
                let _ = f.write_all(b"\n");
            }
        }
        Self {
            seq,
            entries,
            file,
            path,
        }
    }

    fn push(&mut self, endpoint_id: Option<&str>, allowed: bool, source: &str) {
        self.seq += 1;
        let entry = RelayLogEntry {
            seq: self.seq,
            at: chrono::Utc::now().to_rfc3339(),
            endpoint_id: endpoint_id.map(clean_log_id),
            allowed,
            source: source.to_string(),
        };
        if self
            .file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .is_some_and(|m| m.len() > RELAY_LOG_FILE_CAP)
        {
            // A failed rename would regrow the same file forever; dropping
            // the handle keeps disk bounded and the warning one-time.
            self.file = std::fs::rename(&self.path, self.path.with_extension("jsonl.1"))
                .and_then(|()| {
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&self.path)
                })
                .map_err(|e| {
                    eprintln!(
                        "warning: access log {} rotation failed; disk logging off: {e}",
                        self.path.display()
                    )
                })
                .ok();
        }
        if let Some(f) = &mut self.file {
            use std::io::Write;
            let line = serde_json::to_string(&entry).expect("plain fields");
            if let Err(e) = writeln!(f, "{line}") {
                eprintln!(
                    "warning: access log {} write failed; disk logging off: {e}",
                    self.path.display()
                );
                self.file = None;
            }
        }
        if self.entries.len() >= RELAY_LOG_CAP {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }
}

/// Whether iroh-relay may admit the endpoint its `X-Iroh-NodeId` or `X-Iroh-Endpoint-Id`
/// header names.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/relay-access", noun = relay, verb = access, mutates = Nothing, run = relay_access)]
struct RelayAccess {}

// text/plain `true`/`false`, never JSON: the relay string-matches the body.
async fn relay_access(host: Host, _: RelayAccess) -> Result<FileOut> {
    let (node, req) = (host.state::<Node>()?, host.state::<op::Request>()?);
    let headers = http::header_map(&req.headers);
    let id = headers
        .get("x-iroh-nodeid")
        .or_else(|| headers.get("x-iroh-endpoint-id"))
        .and_then(|v| v.to_str().ok());
    let allowed = relay_allow(&load_members().unwrap_or_default(), id);
    node.relay.lock().unwrap().push(id, allowed, "relay");
    Ok(FileOut::new("text/plain", allowed.to_string()))
}

/// The node's admin page.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/admin", noun = admin, verb = page, run = admin_page)]
struct AdminPage {}

async fn admin_page(_: Host, _: AdminPage) -> Result<FileOut> {
    Ok(FileOut::new("text/html; charset=utf-8", ADMIN_HTML))
}

/// The service behind [`McpCall`].
struct Mcp(linxiv_mcp::http::Service);

op_state!(Mcp);

/// The op tools over MCP.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(ANY "/mcp", noun = mcp, verb = call, mutates = Nothing, run = mcp)]
struct McpCall {}

// rmcp's own statuses and headers. The service is stateless and replies in JSON, so its body ends.
async fn mcp(host: Host, _: McpCall) -> Result<FileOut> {
    let (service, req) = (host.state::<Mcp>()?, host.state::<op::Request>()?);
    let call = Request::builder().method(&*req.method).uri(&*req.uri);
    let mut call = call
        .body(Body::from(req.body.clone()))
        .map_err(|e| CoreError::Internal(e.to_string()))?;
    *call.headers_mut() = http::header_map(&req.headers);
    let (parts, body) = service.0.handle(call).await.into_parts();
    let bytes = axum::body::to_bytes(Body::new(body), usize::MAX)
        .await
        .map_err(|e| CoreError::Internal(e.to_string()))?;
    Ok(FileOut {
        status: parts.status.as_u16(),
        headers: http::op_headers(&parts.headers),
        bytes: bytes.into(),
    })
}

/// The whole Member List, after a change to it.
#[derive(Serialize, JsonSchema, TS)]
struct MembersResponse {
    members: Vec<Member>,
}

/// Newest-last tail of log entries.
#[derive(Serialize, JsonSchema, TS)]
struct EntriesResponse<T> {
    entries: Vec<T>,
}

/// Every member this node's relay and Remote Query admit.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/admin/relay/members", noun = member, verb = list, run = members)]
struct MemberList {}

async fn members(_: Host, _: MemberList) -> Result<MembersResponse> {
    let members = load_members().map_err(CoreError::Conflict)?;
    Ok(MembersResponse { members })
}

/// Change the Member List, one caller at a time. A corrupt list is an error and is
/// refused, rather than clobbered.
fn edit_members(host: &Host, edit: impl FnOnce(&mut Vec<Member>)) -> Result<MembersResponse> {
    let node = host.state::<Node>()?;
    let _guard = node.relay.lock().unwrap();
    let mut members = load_members().map_err(CoreError::Conflict)?;
    edit(&mut members);
    save_members(&members).map_err(|e| CoreError::Internal(format!("persist member list: {e}")))?;
    Ok(MembersResponse { members })
}

// `mutates = Nothing` here and on the removal: no share carries the Member List.
/// Add a member, or change one. What isn't given stays.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/admin/relay/members", noun = member, verb = set, mutates = Nothing,
     run = set_member)]
struct MemberUpsertBody {
    endpoint_id: String,
    #[arg(skip)]
    #[serde(default)]
    role: Option<Role>,
    #[arg(long)]
    #[serde(default)]
    name: Option<String>,
    /// Journal actors of this member; a list replaces the stored one.
    #[arg(long)]
    #[serde(default)]
    actors: Option<Vec<String>>,
}

async fn set_member(host: Host, p: MemberUpsertBody) -> Result<MembersResponse> {
    let id = p.endpoint_id.to_ascii_lowercase();
    if !valid_endpoint_id(&id) {
        return Err(CoreError::BadRequest(
            "endpoint_id must be 64 hex chars".into(),
        ));
    }
    // `admin` deserializes but is reserved: no route grants it.
    if p.role == Some(Role::Admin) {
        return Err(CoreError::Validation(
            "role must be none|read|read-write".into(),
        ));
    }
    // Absent/null preserves; a string sets (empty after cleanup clears).
    let name = p.name.as_deref().map(clean_member_name);
    // Absent/null preserves; an array replaces wholesale (empty clears).
    let actors = match p.actors {
        None => None,
        Some(a) => {
            let mut out: Vec<String> = Vec::new();
            for s in a {
                let s = s.trim().to_ascii_lowercase();
                if !remote_query::valid_actor_hex(&s) {
                    return Err(CoreError::BadRequest(format!(
                        "invalid actor id {:?}: must be non-empty even-length hex (max 128 chars)",
                        clean_log_id(&s)
                    )));
                }
                if !out.contains(&s) {
                    out.push(s);
                }
            }
            Some(out)
        }
    };
    edit_members(&host, |members| {
        upsert_member(members, id, p.role, name, actors)
    })
}

/// Remove a member.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/admin/relay/members/{id}", noun = member, verb = remove, mutates = Nothing,
     run = remove_member)]
struct MemberRemove {
    id: String,
}

async fn remove_member(host: Host, p: MemberRemove) -> Result<MembersResponse> {
    edit_members(&host, |members| {
        members.retain(|m| !m.id.eq_ignore_ascii_case(&p.id))
    })
}

/// Recent relay decisions and refused knocks.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/admin/relay/log", noun = relay, verb = log, run = relay_log)]
struct RelayLogGet {}

async fn relay_log(host: Host, _: RelayLogGet) -> Result<EntriesResponse<RelayLogEntry>> {
    let node = host.state::<Node>()?;
    let entries = node.relay.lock().unwrap().entries.clone().into();
    Ok(EntriesResponse { entries })
}

/// Recent PDF transfers to members.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/admin/transfers", noun = transfer, verb = list, run = transfers)]
struct TransferList {}

async fn transfers(host: Host, _: TransferList) -> Result<EntriesResponse<TransferEntry>> {
    let node = host.state::<Node>()?;
    let entries = node.transfers.lock().unwrap().entries().clone().into();
    Ok(EntriesResponse { entries })
}

/// Display names are operator input that history UIs render later: strip
/// control characters, trim, cap at 64 chars. Empty result = clear the name.
fn clean_member_name(s: &str) -> Option<String> {
    let cleaned: String = s.chars().filter(|c| !c.is_control()).collect();
    let cleaned: String = cleaned.trim().chars().take(64).collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Member-list upsert. Absent fields preserve an existing member's values, so
/// old idempotent add scripts can't silently strip query rights or attribution.
/// New members default to role `none`. `name`: `None` preserves, `Some(None)`
/// clears; `actors`: `None` preserves, `Some` replaces wholesale (empty clears).
fn upsert_member(
    members: &mut Vec<Member>,
    id: String,
    role: Option<Role>,
    name: Option<Option<String>>,
    actors: Option<Vec<String>>,
) {
    match members.iter_mut().find(|m| m.id.eq_ignore_ascii_case(&id)) {
        Some(m) => {
            if let Some(role) = role {
                m.role = role;
            }
            if let Some(name) = name {
                m.name = name;
            }
            if let Some(actors) = actors {
                m.actors = actors;
            }
        }
        None => members.push(Member {
            id,
            role: role.unwrap_or_default(),
            name: name.flatten(),
            actors: actors.unwrap_or_default(),
        }),
    }
}

/// One journal actor seen in this node's docs.
#[derive(Serialize, JsonSchema, TS)]
struct ActorRow {
    actor: String,
    changes: u64,
    last_time: i64,
}

#[derive(Serialize, JsonSchema, TS)]
struct ActorsList {
    actors: Vec<ActorRow>,
}

/// Every journal actor seen in this node's docs, to pair with members.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/admin/actors", noun = actor, verb = list, run = actors)]
struct ActorList {}

// ponytail: full doc scan per request; cache per-dir mtimes if doc counts ever make
// this route noticeable.
async fn actors(host: Host, _: ActorList) -> Result<ActorsList> {
    let share = host.state::<ShareState>()?;
    let share_dir = share.share_dir();
    let dirs = [
        journal::journal_dir(),
        share_dir.to_path_buf(),
        linxiv_share::received_dir(share_dir),
        linxiv_share::e2ee_dir(share_dir),
        linxiv_share::e2ee_received_dir(share_dir),
    ];
    Ok(ActorsList {
        actors: scan_actors(&dirs),
    })
}

/// Per-actor change count and newest change time across every doc in `dirs`,
/// newest first. Unreadable docs are skipped, not fatal to the whole table.
fn scan_actors(dirs: &[std::path::PathBuf]) -> Vec<ActorRow> {
    let mut acc: std::collections::HashMap<String, (u64, i64)> = std::collections::HashMap::new();
    for dir in dirs {
        for id in share_sync::doc_ids(dir) {
            let Ok(history) = linxiv_share::doc_history(dir, &id) else {
                continue;
            };
            for c in history {
                let e = acc.entry(c.actor).or_insert((0, i64::MIN));
                e.0 += 1;
                e.1 = e.1.max(c.time);
            }
        }
    }
    let mut rows: Vec<_> = acc.into_iter().collect();
    rows.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(&b.0)));
    rows.into_iter()
        .map(|(actor, (changes, last_time))| ActorRow {
            actor,
            changes,
            last_time,
        })
        .collect()
}

#[derive(Serialize, JsonSchema, TS)]
struct NodeAddressResponse {
    node_address: String,
}

/// The address members dial this node at.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/admin/node-address", noun = node, verb = address, run = node_address)]
struct NodeAddressGet {}

/// Endpoint id + relay URL; not a capability. 409 until the node is bound to a configured
/// custom relay — n0's default relay set has no single URL to encode.
async fn node_address(host: Host, _: NodeAddressGet) -> Result<NodeAddressResponse> {
    let id = host
        .state::<ShareState>()?
        .endpoint_id()
        .await
        .ok_or_else(|| CoreError::Conflict("share node is not bound".into()))?;
    let p2p_config::RelaySetting::Custom(relay) = p2p_config::relay_setting() else {
        return Err(CoreError::Conflict(
            "node-address needs a configured relay (p2p_relay_url)".into(),
        ));
    };
    let id: linxiv_p2p::EndpointId = id
        .parse()
        .map_err(|e| CoreError::Internal(format!("endpoint id: {e}")))?;
    let addr = linxiv_p2p::NodeAddress::new(id, relay.url().clone());
    Ok(NodeAddressResponse {
        node_address: addr.to_string(),
    })
}

// --- database backup / import ----------------------------------------------
// The operator of a container or Pi node usually cannot reach its filesystem,
// so the whole data layer (`core::service::db_admin`) is driven over the
// browser: a snapshot downloads, a `.db` file uploads. Both are blocking
// multi-hundred-MB file operations, so both run on a blocking thread.

/// Would this base64 string decode to more than `limit` bytes? Checked BEFORE
/// decoding (the `route/uploads.rs` idiom), so a doomed upload never
/// materializes hundreds of MB just to be thrown away. `len/4*3` is the
/// decoded-size upper bound.
fn decoded_len_over(file_b64: &str, limit: usize) -> bool {
    file_b64.len() / 4 * 3 > limit
}

/// Download name of a snapshot: UTC-stamped, so successive
/// snapshots don't collide in the operator's download folder.
fn backup_filename() -> String {
    format!("linxiv-{}.db", chrono::Utc::now().format("%Y%m%d-%H%M%S"))
}

/// What an import does with the library; always explicit, so a dropped field can never
/// turn a merge into a destructive replace.
#[derive(
    Deserialize, Serialize, Clone, Copy, PartialEq, Debug, clap::ValueEnum, JsonSchema, TS,
)]
#[serde(rename_all = "lowercase")]
enum DbImportMode {
    Merge,
    Replace,
}

/// What an import did; a replace has no counts to report.
#[derive(Serialize, Debug, JsonSchema, TS)]
struct DbImportResponse {
    mode: DbImportMode,
    report: Option<ImportReport>,
}

/// A snapshot of the library database.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/admin/db/backup", noun = node_db, verb = backup, run = db_backup)]
struct DbBackup {}

async fn db_backup(host: Host, _: DbBackup) -> Result<FileOut> {
    let bytes = tokio::task::spawn_blocking(move || {
        let dir = tempfile::tempdir().map_err(|e| CoreError::Internal(format!("temp dir: {e}")))?;
        // `db_admin::backup` VACUUMs INTO a path that must not exist yet, so
        // the destination is named but never created here.
        let dest = dir.path().join("snapshot.db");
        host.db.with(|conn| db_admin::backup(conn, &dest))?;
        std::fs::read(&dest).map_err(|e| CoreError::Internal(format!("read snapshot: {e}")))
    })
    .await
    .map_err(|e| CoreError::Internal(format!("backup task: {e}")))??;
    let saved = format!("attachment; filename=\"{}\"", backup_filename());
    let mut file = FileOut::new("application/octet-stream", bytes);
    file.headers
        .push(("content-disposition".into(), saved.into()));
    Ok(file)
}

/// Merge a snapshot into the library, or replace the library with it.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/admin/db/import", noun = node_db, verb = import, run = db_import)]
struct DbImportBody {
    /// The snapshot's bytes, base64-encoded.
    file_b64: String,
    /// `merge` inserts what is missing; `replace` is destructive.
    mode: DbImportMode,
}

/// `validate_backup_source` runs before the live library is touched, so a junk upload is
/// a 400 that changes nothing.
async fn db_import(host: Host, b: DbImportBody) -> Result<DbImportResponse> {
    if decoded_len_over(&b.file_b64, MAX_BODY) {
        return Err(CoreError::TooLarge(format!(
            "snapshot exceeds the {} MB limit",
            MAX_BODY / 1024 / 1024
        )));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&b.file_b64)
        .map_err(|e| CoreError::BadRequest(format!("invalid base64: {e}")))?;
    let mode = b.mode;
    tokio::task::spawn_blocking(move || {
        let dir = tempfile::tempdir().map_err(|e| CoreError::Internal(format!("temp dir: {e}")))?;
        let src = dir.path().join("upload.db");
        std::fs::write(&src, &bytes)
            .map_err(|e| CoreError::Internal(format!("spill upload: {e}")))?;
        // Cheap refusal first: nothing below this line runs for a junk file.
        db_admin::validate_backup_source(&src)?;
        let report = match mode {
            DbImportMode::Merge => Some(host.db.with(|conn| db_admin::import_merge(conn, &src))?),
            DbImportMode::Replace => {
                host.db
                    .with(|conn| db_admin::restore_in_place(conn, &src))?;
                None
            }
        };
        Ok(DbImportResponse { mode, report })
    })
    .await
    .map_err(|e| CoreError::Internal(format!("import task: {e}")))?
}

async fn dispatch(State(ctx): State<Ctx>, mut req: Request) -> Response {
    // Static, secretless: the only route outside bearer auth, and its body isn't read.
    let open = AdminPage::ROUTE == (req.method().as_str(), req.uri().path());
    if open {
        *req.body_mut() = Body::empty();
    } else if let Some(rejection) = check_auth(&ctx, &req) {
        return rejection;
    }
    let result = match http::read_request(&ctx.state, req).await {
        Ok((state, api_req)) => reply(&state, api_req).await,
        Err(e) => Err(e),
    };
    http::api_response(result)
}

/// Most recent `synced_at` across share listings. All values come from one
/// `to_rfc3339` (UTC, fixed offset), so lexicographic max is chronological.
fn latest_synced_at<'a>(stamps: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    stamps.into_iter().flatten().max()
}

#[derive(Serialize, JsonSchema, TS)]
struct StatusResponse {
    node_bound: bool,
    endpoint_id: Option<String>,
    relay: String,
    hosted_shares: Option<usize>,
    received_shares: Option<usize>,
    last_synced_at: Option<String>,
    full_text_worker_enabled: bool,
    home_feed_url_set: bool,
    uptime_secs: u64,
    version: &'static str,
}

/// Health and configuration of this node.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/status", noun = node, verb = status, run = status)]
struct NodeStatus {}

async fn status(host: Host, _: NodeStatus) -> Result<StatusResponse> {
    let (node, share) = (host.state::<Node>()?, host.state::<ShareState>()?);
    let endpoint_id = share.endpoint_id().await;
    let settings = linxiv_core::config::UserSettings::load().ok();
    let text = |k: &str| settings.as_ref().and_then(|s| s.read::<String>(k));
    let relay = match p2p_config::relay_setting() {
        // Named, not bare "default": the admin page renders this verbatim and
        // "default" alone reads as "unset" rather than "iroh's public relays".
        p2p_config::RelaySetting::Default => "default (iroh public relays)".to_string(),
        p2p_config::RelaySetting::RequireCustomButMissing => "require-custom-missing".into(),
        // `CustomRelay` also carries the auth token, so report the URL setting
        // it was parsed from — never the relay struct itself.
        p2p_config::RelaySetting::Custom(_) => {
            text("p2p_relay_url").unwrap_or_else(|| "default".into())
        }
    };
    // Reuse the share listings; a failed listing degrades to null counts.
    let hosted = share::shared_rows(&host, &share).ok();
    let received = share::received_rows(&host, &share).ok();
    let listed = hosted.iter().flatten().chain(received.iter().flatten());
    Ok(StatusResponse {
        node_bound: endpoint_id.is_some(),
        endpoint_id,
        relay,
        hosted_shares: hosted.as_ref().map(Vec::len),
        received_shares: received.as_ref().map(Vec::len),
        last_synced_at: latest_synced_at(listed.map(|r| r.synced_at.as_deref())).map(str::to_owned),
        full_text_worker_enabled: settings
            .as_ref()
            .and_then(|s| s.read("full_text_worker_enabled"))
            .unwrap_or(false),
        home_feed_url_set: text("home_feed_url").is_some_and(|u| !u.trim().is_empty()),
        uptime_secs: node.started.elapsed().as_secs(),
        version: env!("CARGO_PKG_VERSION"),
    })
}

#[cfg(test)]
mod tests {
    use super::latest_synced_at;
    use serde_json::json;

    /// The ops behind the admin page.
    fn admin_ops() -> impl Iterator<Item = &'static linxiv_core::op::OpEntry> {
        linxiv_core::op::OPS
            .iter()
            .filter(|op| op.path.starts_with("/api/admin/") || op.path == "/api/status")
    }

    // relay_allow / member-list parsing tests live with the code in
    // `linxiv_server::remote_query`.

    /// The admin page is a blind consumer of these routes; renaming one must
    /// break this test, not the page at runtime. sessionStorage, not
    /// localStorage, is the token-storage contract.
    #[test]
    fn admin_html_matches_api_surface() {
        let shared = ["/api/settings", "/api/env", "/api/share/relay/reconnect"];
        let own = admin_ops().map(|op| op.path.split('{').next().unwrap());
        for needle in own.chain(shared) {
            assert!(super::ADMIN_HTML.contains(needle), "missing {needle}");
        }
        assert!(super::ADMIN_HTML.contains("sessionStorage"));
        assert!(!super::ADMIN_HTML.contains("localStorage"));
    }

    /// Shape failures are serde errors (the route's 422); null reads as absent.
    #[test]
    fn member_upsert_body_rejects_shape_failures() {
        use super::{MemberUpsertBody, Role};
        use serde::Deserialize;
        let parse = |v: serde_json::Value| MemberUpsertBody::deserialize(&v);
        for bad in [
            json!(null),
            json!([1]),
            json!({}),
            json!({ "endpoint_id": 5 }),
            json!({ "endpoint_id": "ab", "role": "bogus" }),
            json!({ "endpoint_id": "ab", "name": 5 }),
            json!({ "endpoint_id": "ab", "actors": "aa" }),
            json!({ "endpoint_id": "ab", "actors": [5] }),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
        let b = parse(json!({ "endpoint_id": "AB", "role": null, "name": null, "actors": null }))
            .unwrap();
        assert_eq!(b.endpoint_id, "AB");
        assert!(b.role.is_none() && b.name.is_none() && b.actors.is_none());
        let b = parse(json!({ "endpoint_id": "ab", "role": "read-write" })).unwrap();
        assert_eq!(b.role, Some(Role::ReadWrite));
    }

    #[test]
    fn upsert_absent_role_preserves_existing_and_defaults_new_to_none() {
        use super::{upsert_member, Member, Role};
        let id = "ab".repeat(32);
        let mut members = Vec::new();
        // New member, no role: defaults to none.
        upsert_member(&mut members, id.clone(), None, None, None);
        assert_eq!(
            members,
            vec![Member {
                id: id.clone(),
                role: Role::None,
                ..Default::default()
            }]
        );
        // Role grant sticks (case-insensitive id match, no duplicate).
        upsert_member(
            &mut members,
            id.to_uppercase(),
            Some(Role::Read),
            None,
            None,
        );
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].role, Role::Read);
        // Idempotent re-add without a role: rights are preserved, not reset.
        upsert_member(&mut members, id, None, None, None);
        assert_eq!(members[0].role, Role::Read);
    }

    /// Attribution fields mirror the role contract: absent preserves,
    /// `Some(None)` name / empty actors clears, present actors replaces.
    #[test]
    fn upsert_name_and_actors_preserve_clear_and_replace() {
        use super::{upsert_member, Role};
        let id = "cd".repeat(32);
        let mut members = Vec::new();
        upsert_member(
            &mut members,
            id.clone(),
            None,
            Some(Some("Ada".into())),
            Some(vec!["aa11".into()]),
        );
        assert_eq!(members[0].name.as_deref(), Some("Ada"));
        assert_eq!(members[0].actors, vec!["aa11"]);
        // Absent name + actors (a bare role change) preserves both.
        upsert_member(&mut members, id.clone(), Some(Role::Read), None, None);
        assert_eq!(members[0].name.as_deref(), Some("Ada"));
        assert_eq!(members[0].actors, vec!["aa11"]);
        assert_eq!(members[0].role, Role::Read);
        // Present actors replaces wholesale; empty clears. Name clear is
        // Some(None) — what an empty-after-trim input parses to.
        upsert_member(
            &mut members,
            id.clone(),
            None,
            None,
            Some(vec!["bb22".into(), "cc33".into()]),
        );
        assert_eq!(members[0].actors, vec!["bb22", "cc33"]);
        upsert_member(&mut members, id.clone(), None, Some(None), Some(Vec::new()));
        assert_eq!(members[0].name, None);
        assert!(members[0].actors.is_empty());
        assert_eq!(members[0].role, Role::Read); // untouched throughout
        assert_eq!(members.len(), 1);
    }

    #[test]
    fn clean_member_name_trims_strips_and_caps() {
        use super::clean_member_name;
        assert_eq!(
            clean_member_name("  Ada \x1b[31m Lovelace\n "),
            Some("Ada [31m Lovelace".into())
        );
        assert_eq!(clean_member_name("   "), None);
        assert_eq!(clean_member_name("\x07\x00"), None);
        assert_eq!(clean_member_name(&"x".repeat(200)).unwrap().len(), 64);
    }

    /// One readable doc yields its actors; a corrupt doc and a missing dir
    /// are skipped rather than failing the scan.
    #[test]
    fn scan_actors_aggregates_and_skips_unreadable_docs() {
        let dir = tempfile::tempdir().unwrap();
        let sp = linxiv_share::SharedProject {
            share_id: "s1".into(),
            name: "P".into(),
            description: String::new(),
            color: None,
            tags: Vec::new(),
            papers: Vec::new(),
            notes: Vec::new(),
            annotations: Vec::new(),
        };
        linxiv_share::save(dir.path(), &sp).unwrap();
        std::fs::write(dir.path().join("bad.automerge"), b"not automerge").unwrap();
        let rows = super::scan_actors(&[dir.path().to_path_buf(), dir.path().join("missing")]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].changes, 1);
        assert!(super::remote_query::valid_actor_hex(&rows[0].actor));
        assert!(rows[0].last_time > 0, "save() stamps wall-clock time");
    }

    /// Restart survival: a reopened log continues the sequence and still
    /// holds the persisted entries.
    #[test]
    fn relay_log_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay_access_log.jsonl");
        let mut log = super::RelayLog::open(path.clone());
        log.push(Some("aa"), false, "relay");
        log.push(None, true, "api");
        drop(log);
        let mut reopened = super::RelayLog::open(path);
        assert_eq!(reopened.entries.len(), 2);
        assert_eq!(reopened.seq, 2);
        reopened.push(Some("bb"), true, "relay");
        assert_eq!(reopened.entries.back().unwrap().seq, 3);
    }

    /// A restart right after rotation still seeds the tail (and seq) from the
    /// rotated generation.
    #[test]
    fn relay_log_reads_rotated_generation_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay_access_log.jsonl");
        let mut log = super::RelayLog::open(path.clone());
        log.push(Some("aa"), false, "relay");
        log.push(None, true, "api");
        drop(log);
        std::fs::rename(&path, path.with_extension("jsonl.1")).unwrap();
        let reopened = super::RelayLog::open(path);
        assert_eq!(reopened.entries.len(), 2);
        assert_eq!(reopened.seq, 2);
    }

    /// A torn final line (crash mid-write) is newline-terminated on open so
    /// the next entry doesn't merge into it.
    #[test]
    fn relay_log_heals_torn_final_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay_access_log.jsonl");
        std::fs::write(&path, "{\"seq\":1,\"allowed\":true}\n{\"seq\":2,\"allo").unwrap();
        let mut log = super::RelayLog::open(path.clone());
        assert_eq!(log.seq, 1);
        log.push(None, true, "api");
        drop(log);
        let reopened = super::RelayLog::open(path);
        assert_eq!(reopened.entries.len(), 2);
        assert_eq!(reopened.seq, 2);
    }

    #[test]
    fn feed_poll_period_defaults_and_rejects_nonpositive() {
        use super::{feed_poll_period, FEED_POLL_DEFAULT};
        use std::time::Duration;
        assert_eq!(feed_poll_period(None), FEED_POLL_DEFAULT);
        assert_eq!(feed_poll_period(Some(0)), FEED_POLL_DEFAULT);
        assert_eq!(feed_poll_period(Some(-5)), FEED_POLL_DEFAULT);
        assert_eq!(feed_poll_period(Some(i64::MAX)), FEED_POLL_DEFAULT);
        assert_eq!(feed_poll_period(Some(5)), Duration::from_secs(300));
    }

    #[test]
    fn clean_log_id_strips_control_chars_and_clamps() {
        assert_eq!(super::clean_log_id("ab\x1b[31m\ncd\r\0"), "ab[31mcd");
        assert_eq!(super::clean_log_id(&"x".repeat(500)).len(), 128);
    }

    /// An in-memory library with the schema and one paper per id — the DI
    /// shape `AppState::from_parts` exists for.
    fn library(source_ids: &[&str]) -> super::Arc<super::AppState> {
        let conn = linxiv_core::storage::open_in_memory().unwrap();
        linxiv_core::storage::init_db(&conn).unwrap();
        let st = super::Arc::new(super::AppState::from_parts(
            conn,
            std::env::temp_dir(),
            std::env::temp_dir(),
        ));
        for sid in source_ids {
            // Synthetic PaperMetadata via serde, like route/uploads.rs's tests.
            let meta = serde_json::from_value(json!({
                "source_id": sid,
                "version": 1,
                "title": "T",
                "authors": ["A"],
                "published": "2024-01-01",
                "summary": "S",
            }))
            .unwrap();
            st.db
                .with(|c| linxiv_core::service::paper::save_paper_metadata(c, &meta, None))
                .unwrap();
        }
        st
    }

    /// A `Ctx` over an empty in-memory library, its files under `dir`.
    fn ctx(dir: &std::path::Path, token: Option<&str>) -> super::Ctx {
        super::Ctx::new(
            library(&[]).as_ref().clone(),
            super::Arc::new(super::ShareState::new(dir)),
            super::Arc::new(super::Node::new(dir.join("relay.jsonl"))),
            token.map(Into::into),
        )
    }

    /// One JSON-RPC call to `/mcp`: the status, and the reply (null when not JSON).
    async fn mcp_call(
        ctx: &super::Ctx,
        headers: &[(&str, &str)],
        method: &str,
        params: serde_json::Value,
    ) -> (super::StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let mut req = super::Request::post("/mcp")
            .header("host", "node.example")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let resp = super::app(ctx.clone())
            .oneshot(req.body(super::Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    const BEARER: (&str, &str) = ("authorization", "Bearer t");

    #[tokio::test]
    async fn mcp_needs_the_token_and_a_local_origin() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Some("t"));
        let status = async |headers: &[(&str, &str)]| {
            mcp_call(&ctx, headers, "tools/list", json!({})).await.0
        };
        assert_eq!(status(&[]).await, super::StatusCode::UNAUTHORIZED);
        assert_eq!(status(&[BEARER]).await, super::StatusCode::OK);
        for origin in ["https://evil.example", "http://node.example"] {
            assert_eq!(
                status(&[BEARER, ("origin", origin)]).await,
                super::StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            status(&[BEARER, ("origin", "http://localhost:6274")]).await,
            super::StatusCode::OK
        );
    }

    #[tokio::test]
    async fn mcp_serves_tools_but_never_the_local_only_ones() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Some("t"));
        let call = async |method: &str, params: serde_json::Value| {
            mcp_call(&ctx, &[BEARER], method, params).await.1
        };

        let list = call("tools/list", json!({})).await;
        let names: Vec<_> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        for op in linxiv_core::op::OPS.iter() {
            for tool in op.tools() {
                let name = tool.name;
                assert_eq!(names.contains(&name), !op.local_only(), "{name}");
            }
        }

        let made = call(
            "tools/call",
            json!({"name": "project_create", "arguments": {"name": "P"}}),
        )
        .await;
        assert!(made["error"].is_null(), "{made}");
        let shown = call(
            "tools/call",
            json!({"name": "project_list", "arguments": {}}),
        )
        .await;
        let text = shown["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(r#""P""#), "{text}");

        let blocked = call(
            "tools/call",
            json!({"name": "settings_get", "arguments": {}}),
        )
        .await;
        assert_eq!(blocked["error"]["code"], -32602, "{blocked}");
        assert!(blocked["result"].is_null());
    }

    /// rmcp's own refusals reach the client, and a body it can't read is not the door's 400.
    #[tokio::test]
    async fn mcp_answers_every_method_itself() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Some("t"));
        let json = "application/json";
        let both = "application/json, text/event-stream";
        let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        for (method, accept, kind, body, status) in [
            ("GET", both, json, "", 405),
            ("DELETE", both, json, "", 405),
            ("POST", json, json, "{}", 406),
            ("POST", both, "text/plain", "{}", 415),
            ("POST", both, json, "not json", 415),
            ("POST", both, json, note, 202),
        ] {
            let req = super::Request::builder().method(method).uri("/mcp");
            let req = req.header("host", "node.example").header("accept", accept);
            let req = req.header("content-type", kind).header(BEARER.0, BEARER.1);
            let req = req.body(super::Body::from(body)).unwrap();
            let resp = super::app(ctx.clone()).oneshot(req).await.unwrap();
            assert_eq!(resp.status().as_u16(), status, "{method} {body}");
            assert_eq!(resp.headers().contains_key("allow"), status == 405);
            assert!(!resp.headers().contains_key("content-type"));
        }
    }

    #[tokio::test]
    async fn openapi_lists_bodies_that_are_not_json() {
        let req = linxiv_server::route::ApiRequest {
            method: "GET".into(),
            path: "/api/openapi.json".into(),
            body: None,
        };
        let doc = linxiv_server::route::route(&library(&[]), req).await;
        let paths = &doc.unwrap()["paths"];
        let mcp = &paths["/mcp"]["post"];
        let backup = &paths["/api/admin/db/backup"]["get"];
        for at in [
            &mcp["requestBody"],
            &mcp["responses"]["200"],
            &backup["responses"]["200"],
        ] {
            assert_eq!(at["content"]["*/*"]["schema"]["format"], "binary", "{at}");
        }
    }

    fn paper_count(st: &super::AppState) -> i64 {
        st.db
            .with(|c| c.query_row("SELECT count(*) FROM PAPER", [], |r| r.get(0)))
            .unwrap()
    }

    async fn import(
        st: &super::AppState,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, linxiv_server::route::ApiError> {
        let req = linxiv_server::route::ApiRequest {
            method: "POST".into(),
            path: "/api/admin/db/import".into(),
            body,
        };
        linxiv_server::route::route(st, req).await
    }

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// `validate_backup_source` runs before any `db.with`, so junk is a 400
    /// and the live library still has its paper — in either mode, so a junk
    /// "replace" never reaches `restore_in_place`.
    #[tokio::test]
    async fn db_import_refuses_junk_without_touching_the_live_db() {
        let st = library(&["arxiv:2204.11111"]);
        for mode in ["merge", "replace"] {
            let body = json!({ "file_b64": b64(b"this is not a database"), "mode": mode });
            let err = import(&st, Some(body)).await.unwrap_err();
            assert_eq!(err.status, 400, "{mode}");
            assert_eq!(paper_count(&st), 1, "{mode}");
        }
    }

    /// A merge answers with its `ImportReport`, insert-only: the paper both
    /// sides hold is not counted or duplicated.
    #[tokio::test]
    async fn db_import_merge_returns_its_report() {
        let source = library(&["arxiv:2204.11111", "arxiv:2204.22222"]);
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("snap.db");
        source
            .db
            .with(|c| super::db_admin::backup(c, &snapshot))
            .unwrap();

        let live = library(&["arxiv:2204.11111"]);
        let body = json!({
            "file_b64": b64(&std::fs::read(&snapshot).unwrap()),
            "mode": "merge",
        });
        let out = import(&live, Some(body)).await.unwrap();
        let report = &out["report"];
        assert_eq!(
            (&report["roots"], &report["papers"]),
            (&json!(1), &json!(1))
        );
        assert_eq!(paper_count(&live), 2);
    }

    /// The mode is always explicit: a body without one is a 422, never a
    /// silent replace.
    #[tokio::test]
    async fn db_import_requires_an_explicit_mode() {
        let st = library(&[]);
        for body in [Some(json!({ "file_b64": "" })), None] {
            let err = import(&st, body).await.unwrap_err();
            assert_eq!(err.status, 422);
        }
    }

    /// A JSON route gzips when the client negotiates it and stays plain
    /// otherwise.
    #[tokio::test]
    async fn json_routes_gzip_on_accept_encoding() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), None);
        let req = |gzip: bool| {
            let b = super::Request::builder().uri("/api/stats");
            let b = if gzip {
                b.header("accept-encoding", "gzip")
            } else {
                b
            };
            b.body(axum::body::Body::empty()).unwrap()
        };
        let resp = super::app(ctx.clone()).oneshot(req(true)).await.unwrap();
        assert_eq!(resp.status(), super::StatusCode::OK);
        assert_eq!(resp.headers()["content-encoding"], "gzip");
        let resp = super::app(ctx).oneshot(req(false)).await.unwrap();
        assert!(resp.headers().get("content-encoding").is_none());
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        assert!(serde_json::from_slice::<serde_json::Value>(&body).is_ok());
    }

    /// The size guard reads the base64 length, so an over-limit upload is
    /// refused before it is decoded.
    #[test]
    fn decoded_len_over_reads_the_base64_length() {
        // 8 base64 chars carry 6 bytes; 4 carry 3.
        assert!(super::decoded_len_over("AAAAAAAA", 5));
        assert!(!super::decoded_len_over("AAAAAAAA", 6));
        assert!(!super::decoded_len_over("AAAA", 3));
    }

    /// This bin's ops share no name, and a request's state has all they ask it for.
    #[tokio::test]
    async fn ops_have_their_own_names_and_their_state() {
        assert_eq!(linxiv_core::op::claimed_twice(), None);
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), None);
        let read = super::http::read_request(&ctx.state, super::Request::default()).await;
        let (state, _) = read.ok().unwrap();
        for (name, has) in linxiv_core::op::STATES {
            assert!(has(&state), "no {name}");
        }
    }

    /// The admin ops are in this bin's registry, so the gate in front of `route()` is
    /// what keeps members off them, and `local_only` keeps them off `/mcp`.
    #[test]
    fn admin_ops_are_closed_to_remote_callers() {
        use super::Role;
        let mcp = linxiv_core::op::find("POST", &["mcp"]).unwrap().op;
        for op in admin_ops().chain([mcp]) {
            for role in [Role::None, Role::Read, Role::ReadWrite, Role::Admin] {
                let denied = super::remote_query::deny_reason(role, op.method, op.path);
                assert!(denied.is_some(), "{op:?} for {role:?}");
            }
            assert!(op.local_only(), "{op:?}");
        }
    }

    /// Without a token only the admin page answers; with one, the replies that are not
    /// JSON come as their own content.
    #[tokio::test]
    async fn only_the_admin_page_is_open() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Some("t"));
        let send = async |method: &str, path: &str, token: bool| {
            let mut req = super::Request::builder().method(method).uri(path);
            if token {
                req = req.header(BEARER.0, BEARER.1);
            }
            let req = req.body(super::Body::empty()).unwrap();
            let resp = super::app(ctx.clone()).oneshot(req).await.unwrap();
            let kind = resp.headers()["content-type"].to_str().unwrap().to_owned();
            let saved = resp.headers().contains_key("content-disposition");
            let status = resp.status().as_u16();
            let body = axum::body::to_bytes(resp.into_body(), 1 << 24).await;
            (status, kind, saved, body.unwrap())
        };
        for op in linxiv_core::op::OPS.iter().filter(|op| op.path != "/admin") {
            assert_eq!(send(op.method, op.path, false).await.0, 401, "{op:?}");
        }
        assert_eq!(send("GET", "/admin/", false).await.0, 401);
        assert_eq!(send("POST", "/admin", false).await.0, 401);
        let (status, kind, _, body) = send("GET", "/admin", false).await;
        assert_eq!((status, &*kind), (200, "text/html; charset=utf-8"));
        assert_eq!(body, super::ADMIN_HTML);
        let (status, kind, _, body) = send("POST", "/api/relay-access", true).await;
        assert_eq!(
            (status, &*kind, &body[..]),
            (200, "text/plain", &b"false"[..])
        );
        let (status, kind, saved, body) = send("GET", "/api/admin/db/backup", true).await;
        assert_eq!(
            (status, &*kind, saved),
            (200, "application/octet-stream", true)
        );
        assert!(body.starts_with(b"SQLite format 3"));
        let (status, kind, _, _) = send("GET", "/api/status", true).await;
        assert_eq!((status, &*kind), (200, "application/json"));
    }

    #[test]
    fn latest_synced_at_picks_max_and_skips_nulls() {
        let stamps = [
            Some("2026-08-01T00:00:00+00:00"),
            None, // pending mirror
            Some("2026-09-01T12:30:00+00:00"),
        ];
        assert_eq!(latest_synced_at(stamps), Some("2026-09-01T12:30:00+00:00"));
        assert_eq!(latest_synced_at([]), None);
    }
}
