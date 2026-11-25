//! The share ops: quarantined CRDT "shared projects". Publishing only READS
//! `papers.db`; the CRDT docs live under the injected share directory. They run in
//! a process whose `Host` has a [`ShareState`], and have no such route elsewhere.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clap::Args;
use futures_util::TryFutureExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedMutexGuard};
use ts_rs::TS;

/// Cap on a single network op (mint ticket / fetch); past it the request returns
/// 504 instead of hanging on an unreachable peer.
pub(crate) const SHARE_NET_TIMEOUT: Duration = Duration::from_secs(30);

use linxiv_core::config;
use linxiv_core::error::CoreError;
use linxiv_core::models::{given, parse_time, OkReceipt};
use linxiv_core::op::{op_state, register_op, Host, Op};
use linxiv_core::service::paper::{self as paper_svc, pdf_on_disk_name};
use linxiv_core::service::project as project_svc;
use linxiv_core::service::{files, paper_import};
use linxiv_share::{
    build_shared_project, check_share_id, doc_dir, doc_ids, doc_path, e2ee_dir, e2ee_received_dir,
    has_doc, load, member_id_from_hex, member_id_hex, received_dir, save, share_not_found,
    valid_share_id, AutoCommit, CustomRelay, MemberId, MemberMeta, ProjectInvite, Role, ShareError,
    ShareNode, ShareTicket, SharedProject,
};

use crate::p2p_config::{self, RelaySetting};
use crate::share_sync::{self, ShareSettings, SyncDirection, SyncReceipt};

/// Owns the share directory and, in the packaged app, the iroh `ShareNode`.
/// `None` in store-only tests, where the network ops return 503.
pub struct ShareState {
    share_dir: PathBuf,
    // `Option`: store-only tests skip the async bind. `Mutex<Arc>`: a network arm
    // clones the `Arc` and drops the guard before `.await`, and `shutdown` can
    // take the node out of a shared (`tauri::State`) value.
    node: Mutex<Option<Arc<ShareNode>>>,
    // Entries persist for the process lifetime.
    write_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    // Flipped once, by whichever of {startup, a later `rebind`} first finds a
    // bound node — guards against spawning the background interval-sync loop
    // twice (or never, if startup found no node but a reconnect later does).
    sync_started: AtomicBool,
    // Remote Query Mode (headless only): re-applied to every fresh node, so
    // a relay reconnect's rebind doesn't silently drop the api handler.
    api_installer: std::sync::Mutex<Option<ApiInstallFn>>,
    // Redial tasks for joined live docs (route/live.rs).
    pub(crate) live_dials: super::live::Dials,
    // Throttle for each bound live doc's source bridge.
    pub(crate) live_bridged: super::live::Bridged,
}

/// Installs the `linxiv-api/1` handler on a freshly bound node (headless bin;
/// the desktop app never sets one).
pub type ApiInstallFn = Arc<dyn Fn(&ShareNode) + Send + Sync>;

op_state!(ShareState);

impl ShareState {
    /// Store-only state (no network node). Used by the Phase-0 sync unit tests.
    pub fn new(share_dir: impl Into<PathBuf>) -> Self {
        Self {
            share_dir: share_dir.into(),
            node: Mutex::new(None),
            write_locks: Mutex::new(HashMap::new()),
            sync_started: AtomicBool::new(false),
            api_installer: std::sync::Mutex::new(None),
            live_dials: Default::default(),
            live_bridged: Default::default(),
        }
    }

    /// Full state with a live iroh node serving the same share directory.
    pub fn with_node(share_dir: impl Into<PathBuf>, node: ShareNode) -> Self {
        Self {
            node: Mutex::new(Some(Arc::new(node))),
            ..Self::new(share_dir)
        }
    }

    /// Share directory backing this state (docs + settings/ticket sidecars).
    pub fn share_dir(&self) -> &Path {
        &self.share_dir
    }

    /// Clone the live node out from under the lock (`None` while store-only).
    /// `pub`: the app's remote_backend dials linxiv-api/1 over this node.
    pub async fn node(&self) -> Option<Arc<ShareNode>> {
        self.node.lock().await.clone()
    }

    /// This node's iroh endpoint id (`None` while unbound). Status reporting.
    pub async fn endpoint_id(&self) -> Option<String> {
        self.node().await.map(|n| n.endpoint_id())
    }

    /// Acquire the per-share-id write lock.
    pub(crate) async fn lock_writes(&self, share_id: &str) -> OwnedMutexGuard<()> {
        let mut locks = self.write_locks.lock().await;
        let arc = locks
            .entry(share_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        drop(locks);
        arc.lock_owned().await
    }

    /// Tear the iroh endpoint + router down explicitly (Drop is not enough — the
    /// async close must run). Idempotent: a second call finds `None` and no-ops.
    pub async fn shutdown(&self) -> Result<(), ShareError> {
        if let Some(node) = self.node.lock().await.take() {
            node.shutdown().await?;
        }
        Ok(())
    }

    /// Flips the interval-sync-loop latch. `true` only for the caller that wins
    /// it, so exactly one loop ever runs.
    pub fn mark_sync_started(&self) -> bool {
        self.sync_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Tears the current node down (if any) and binds a fresh one with `relay` —
    /// the "Save & Reconnect" flow. A bind failure leaves the node unbound
    /// (sharing disabled) rather than silently keeping the previous relay.
    pub async fn rebind(
        &self,
        p2p_dir: &Path,
        dek: Option<[u8; 32]>,
        relay: Option<CustomRelay>,
    ) -> Result<(), ShareError> {
        let mut guard = self.node.lock().await;
        if let Some(old) = guard.take() {
            old.shutdown().await?;
        }
        let fresh = ShareNode::bind_with_dek(&self.share_dir, p2p_dir, dek, relay).await?;
        if let Some(install) = self.api_installer.lock().unwrap().clone() {
            install(&fresh);
        }
        let fresh = Arc::new(fresh);
        super::live::spawn_tasks(&fresh);
        *guard = Some(fresh);
        Ok(())
    }

    /// Registers the Remote Query Mode installer and applies it to the
    /// current node (if bound). `rebind` re-applies it to every fresh node.
    pub async fn install_api(&self, install: ApiInstallFn) {
        *self.api_installer.lock().unwrap() = Some(install.clone());
        if let Some(node) = self.node().await {
            install(&node);
        }
    }
}

/// Resolve relay settings + bind the startup share node (app + headless bin).
/// Bind failure or a required-but-missing relay warns and degrades to a
/// store-only state (sharing disabled). `dek` comes from the caller (keychain
/// access is sync). Returns `(state, node_bound)`.
pub async fn startup_share_state(dek: Option<[u8; 32]>) -> std::io::Result<(ShareState, bool)> {
    let share_dir = config::data_dir().join("share");
    std::fs::create_dir_all(&share_dir)?;
    // Persisted device key lives beside (not inside) the served share dir.
    let p2p_dir = config::data_dir().join("p2p");
    let relay = match p2p_config::relay_setting() {
        RelaySetting::RequireCustomButMissing => {
            eprintln!(
                "warning: \"only use this relay\" is on but no valid custom relay is configured; refusing to fall back to the public n0 relay, sharing disabled"
            );
            return Ok((ShareState::new(share_dir), false));
        }
        RelaySetting::Custom(relay) => Some(relay),
        RelaySetting::Default => None,
    };
    Ok(match ShareNode::bind_with_dek(share_dir.clone(), &p2p_dir, dek, relay).await {
        Ok(node) => {
            let state = ShareState::with_node(share_dir, node);
            if let Some(node) = state.node().await {
                super::live::spawn_tasks(&node);
            }
            (state, true)
        }
        Err(e) => {
            eprintln!(
                "warning: share node bind failed, sharing (plain and e2ee) and background sync disabled: {e}"
            );
            (ShareState::new(share_dir), false)
        }
    })
}

// ── typed envelopes ──────────────────────────────────────────────────────────
// They render into src/types/generated.ts with their ops; src/api/share.ts
// import-aliases them (SummaryRow → SharedSummary, …).
// Serialize field order IS the wire key order (preserve_order) — never reorder.

/// One row of `GET /api/share/{projects,received}` (`SharedSummary` in src/api/share.ts).
#[derive(Debug, Default, Serialize, JsonSchema, TS)]
#[ts(optional_fields)]
pub struct SummaryRow {
    share_id: String,
    name: String,
    // Omitted (not "") when the project has no description.
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    paper_count: usize,
    note_count: usize,
    tag_count: usize,
    #[ts(optional = false)]
    pub synced_at: Option<String>,
    paused: bool,
    // Always serialized, but optional in the TS contract so partial rows
    // (tests, optimistic caches) can omit it.
    #[ts(optional = nullable)]
    project_fk: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    e2ee: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    member_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<MemberRole>,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct SharedProjectsListing {
    shared_projects: Vec<SummaryRow>,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct ReceivedListing {
    received: Vec<SummaryRow>,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct ImportedReceipt {
    project_fk: i64,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct UnpublishedReceipt {
    unpublished: bool,
    share_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    e2ee: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct LeftReceipt {
    left: bool,
    forgotten: bool,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct UnlinkedReceipt {
    unlinked: bool,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct PublishedReceipt {
    share_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    e2ee: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct TicketMinted {
    ticket: String,
    share_id: String,
}

/// What a join gave: the share, or an invite whose content is still to come.
#[derive(Debug, Serialize, JsonSchema, TS)]
#[serde(untagged)]
pub enum JoinReply {
    Joined(JoinedSummary),
    Pending(JoinPending),
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct JoinedSummary {
    share_id: String,
    name: String,
    paper_count: usize,
    note_count: usize,
    tag_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    e2ee: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct JoinPending {
    share_id: String,
    #[ts(type = "true")]
    e2ee: bool,
    #[ts(type = "true")]
    pending: bool,
    reason: &'static str,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct MemberCode {
    code: String,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct InviteMinted {
    invite: String,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
#[ts(optional_fields)]
pub struct MembersListing {
    members: Vec<MemberRow>,
    /// This device's member id — how the UI finds "this device" in `members`.
    /// Absent on the store-only legacy path (no live node).
    #[serde(skip_serializing_if = "Option::is_none")]
    self_member_id: Option<String>,
    /// This device's admin-tier standing; member routes require admin-tier.
    #[serde(skip_serializing_if = "Option::is_none")]
    self_role: Option<MemberRole>,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct MemberRow {
    member_id: String,
    name: Option<String>,
    // "admin" is THE ADMIN (singleton, from the doc marker), "co-admin" any
    // other keyhive-Admin member; hosting is a device property, not a role.
    role: MemberRole,
    invited_at: String,
    revoked: bool,
    verified: bool,
    /// Re-sendable while the grant stands; `None` once revoked. Only the
    /// device that minted the invite has it (bearer secret, never synced).
    invite: Option<String>,
}

/// Every member's last heartbeat. Open to
/// all members (unlike `members`, which is admin-tier).
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct PresenceListing {
    members: Vec<PresenceRow>,
    self_member_id: String,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct PresenceRow {
    member_id: String,
    name: Option<String>,
    /// RFC 3339 of the member's last sync pass.
    last_seen: String,
    /// Heartbeat within two sync intervals.
    online: bool,
    /// Shared paper being read (opt-in); `None` unless online.
    reading: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct AdminTransferred {
    transferred: bool,
    /// The new THE ADMIN's member id (hex).
    admin: String,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct RoleChanged {
    member_id: String,
    role: MemberRole,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct RevokedReceipt {
    revoked: bool,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct RekeyedReceipt {
    rekeyed: bool,
    members: usize,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct RemovedReceipt {
    removed: bool,
    member_id: String,
}

#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct SharedPdfSaved {
    source_id: String,
    version: i64,
    path: String,
}

/// Doc-file mtime = the last local save/fetch of the CRDT doc, as ISO 8601.
fn synced_at(doc: &Path) -> Option<String> {
    std::fs::metadata(doc)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339())
}

fn summary_row(
    s: &linxiv_share::SharedSummary,
    doc: &Path,
    share_dir: &Path,
    project_fk: Option<i64>,
) -> SummaryRow {
    SummaryRow {
        share_id: s.share_id.clone(),
        name: s.name.clone(),
        description: (!s.description.is_empty()).then(|| s.description.clone()),
        paper_count: s.paper_count,
        note_count: s.note_count,
        tag_count: s.tag_count,
        synced_at: synced_at(doc),
        paused: share_sync::load_settings(share_dir, &s.share_id).paused,
        project_fk,
        ..Default::default()
    }
}

/// Every shared project published from this device.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/share/projects", run = list_shared)]
pub struct ShareList {}

async fn list_shared(host: Host, _: ShareList) -> Result<SharedProjectsListing, CoreError> {
    let share = host.state::<ShareState>()?;
    Ok(SharedProjectsListing {
        shared_projects: shared_rows(&host, &share)?,
    })
}

/// A row per readable doc in `docs`.
fn doc_rows(
    host: &Host,
    share_dir: &Path,
    docs: &Path,
    e2ee: bool,
) -> Result<Vec<SummaryRow>, CoreError> {
    let shared = linxiv_share::list_shared(docs)?.into_iter().map(|s| {
        let fk = share_sync::project_of(host, &s.share_id)?;
        let mut row = summary_row(&s, &doc_path(docs, &s.share_id), share_dir, fk);
        row.e2ee = e2ee.then_some(true);
        Ok(row)
    });
    shared.collect()
}

/// The `shared_projects` rows; `pub` for the headless bin.
pub fn shared_rows(host: &Host, share: &ShareState) -> Result<Vec<SummaryRow>, CoreError> {
    let dir = share.share_dir();
    let mut out = doc_rows(host, dir, dir, false)?;
    for mut row in doc_rows(host, dir, &e2ee_dir(dir), true)? {
        row.member_count = Some(live_member_count(dir, &row.share_id));
        out.push(row);
    }
    Ok(out)
}

/// The `received` rows: every `join`-materialized mirror plus the pending placeholders;
/// `pub` for the headless bin.
pub fn received_rows(host: &Host, share: &ShareState) -> Result<Vec<SummaryRow>, CoreError> {
    let dir = share.share_dir();
    let mut out = doc_rows(host, dir, &received_dir(dir), false)?;
    out.extend(doc_rows(host, dir, &e2ee_received_dir(dir), true)?);
    let pending = pending_received(dir, &out);
    out.extend(pending);
    Ok(out)
}

/// Mirrors under `e2ee/received` whose doc holds no content yet: `accept_invite`
/// writes an empty placeholder when the host is unreachable, and an empty doc
/// never hydrates, so the listing above drops it and the join vanishes. Surfaced
/// as `pending` so the user can retry the sync (or leave) by hand.
fn pending_received(dir: &Path, listed: &[SummaryRow]) -> Vec<SummaryRow> {
    doc_ids(&e2ee_received_dir(dir))
        .into_iter()
        .filter(|id| !listed.iter().any(|r| r.share_id == *id))
        .map(|id| SummaryRow {
            paused: share_sync::load_settings(dir, &id).paused,
            share_id: id,
            // The placeholder's mtime is the join, not a sync — report none.
            synced_at: None,
            e2ee: Some(true),
            pending: Some(true),
            ..Default::default()
        })
        .collect()
}

/// Every shared project this device has joined.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/share/received", verb = list_received, run = list_received)]
pub struct ShareListReceived {}

/// [`received_rows`] plus the reader's own capability (spec §7): each e2ee entry
/// gets its `role` from a live `query_role` against this device's member id.
/// Absent when the node is offline or on plain mirrors — the GUI treats an
/// unknown role as editable; enforcement is server+crypto, this field is UX only.
async fn list_received(host: Host, _: ShareListReceived) -> Result<ReceivedListing, CoreError> {
    let share = host.state::<ShareState>()?;
    let mut rows = received_rows(&host, &share)?;
    if let Some(node) = share.node().await {
        if let Ok(me) = node.self_member_id() {
            // Pending mirrors are skipped: no content for a role to gate, and
            // one unanswered query each would stall the whole listing.
            let targets: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.e2ee == Some(true) && r.pending != Some(true))
                .map(|(i, _)| i)
                .collect();
            // Concurrent so a slow relay can't stall the listing by
            // (entries × budget); each query keeps its own timeout budget.
            let roles = futures_util::future::join_all(
                targets
                    .iter()
                    .map(|&i| e2ee_timeout(node.query_role(&rows[i].share_id, me), "role query")),
            )
            .await;
            for (&i, res) in targets.iter().zip(roles) {
                // A failed or empty query leaves `role` unset (degrades editable).
                if let Ok(Some(role)) = res {
                    // Admin tier splits on THE-ADMIN standing. Derived from the
                    // same validated path the member routes use
                    // (admin_standing), so the label can't disagree with
                    // enforcement when the marker is garbage or forged.
                    let mut the_admin = false;
                    if role == Role::Admin {
                        let sid = &rows[i].share_id;
                        let roster = fetch_roster(&node, share.share_dir(), sid).await;
                        the_admin = admin_standing(&node, E2eeSide::Received, sid, &roster)
                            .await
                            .is_ok_and(|s| s.the_admin);
                    }
                    rows[i].role = MemberRole::of(role, the_admin);
                }
            }
        }
    }
    Ok(ReceivedListing { received: rows })
}

/// One share's sync settings.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/share/{id}/settings", verb = settings, run = get_settings)]
pub struct ShareSettingsGet {
    pub id: String,
}

/// The per-share sidecar (defaults if unset).
async fn get_settings(host: Host, p: ShareSettingsGet) -> Result<ShareSettings, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir();
    doc_dir(dir, id)?;
    Ok(share_sync::load_settings(dir, id))
}

/// Change a share's sync settings; what isn't given stays.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(PUT "/api/share/{id}/settings", verb = set_settings, mutates = Share,
     run = put_settings, alias(POST "/api/share/{id}/settings"))]
#[ts(optional_fields)]
pub struct ShareSettingsSet {
    pub id: String,
    #[arg(long)]
    #[serde(default, deserialize_with = "given")]
    pub paused: Option<bool>,
    #[arg(long)]
    #[serde(default, deserialize_with = "given")]
    pub direction: Option<SyncDirection>,
}

async fn put_settings(host: Host, p: ShareSettingsSet) -> Result<ShareSettings, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir();
    doc_dir(dir, id)?;
    let _lock = share.lock_writes(id).await;
    let mut s = share_sync::load_settings(dir, id);
    s.paused = p.paused.unwrap_or(s.paused);
    s.direction = p.direction.unwrap_or(s.direction);
    share_sync::save_settings(dir, id, &s)
        .map_err(|e| CoreError::Internal(format!("could not persist share settings: {e}")))?;
    Ok(s)
}

// ── e2ee members sidecar (`share_dir/members/<id>.json`) ────────────────────

/// One device invited FROM this device on an e2ee share. The sidecar is the
/// local bookkeeping half of the members list (invite strings live only here);
/// the doc's synced roster covers members invited elsewhere, and `query_role`
/// is the live truth-check for both.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MemberEntry {
    pub member_id_hex: String,
    #[serde(default)]
    pub name: Option<String>,
    pub role: EntryRole,
    pub invited_at: String,
    #[serde(default)]
    pub revoked: bool,
    /// The last invite string minted for this member, so the host can re-send it
    /// without asking for the member code again. Absent on pre-upgrade sidecars;
    /// cleared when the grant changes (revoke / role change) — it goes stale.
    // ponytail: a bearer capability at rest in the share dir, beside the doc
    // and key store it grants against; upgrade: store it in the key store.
    #[serde(default)]
    pub invite: Option<String>,
}

/// Devices this share is granted to, for the hoster sync line: the local
/// invite sidecar unioned with the roster mirror (see [`fetch_roster`]), so
/// members invited on a co-admin's device still count here. Locally-known
/// revocations and the hoster row are excluded from both sides.
pub(crate) fn live_member_count(share_dir: &Path, share_id: &str) -> usize {
    let sidecar = shown(load_members(share_dir, share_id));
    let dead: std::collections::HashSet<&str> = sidecar
        .iter()
        .filter(|m| m.revoked || m.role == EntryRole::Hoster)
        .map(|m| m.member_id_hex.as_str())
        .collect();
    let mut ids: std::collections::HashSet<String> = sidecar
        .iter()
        .filter(|m| !m.revoked && m.role != EntryRole::Hoster)
        .map(|m| m.member_id_hex.clone())
        .collect();
    for m in load_roster_cache(share_dir, share_id) {
        // The root entry (invited_by: None) is the creator/hosting device,
        // seeded by publish — not a device the share was granted to.
        if m.invited_by.is_some() && !dead.contains(m.member_id.as_str()) {
            ids.insert(m.member_id);
        }
    }
    ids.len()
}

// ── roster mirror (`share_dir/members/<id>.roster.json`) ────────────────────
// The synced roster lives in the beelay doc, reachable only through the live
// node; these keep a local mirror beside the invite sidecar so node-less
// paths (live_member_count) still see members invited on other devices.

fn roster_cache_path(share_dir: &Path, share_id: &str) -> PathBuf {
    share_dir
        .join("members")
        .join(format!("{share_id}.roster.json"))
}

/// A JSON sidecar; missing is the default.
fn read_sidecar<T: Default + serde::de::DeserializeOwned>(path: &Path) -> std::io::Result<T> {
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        read => Ok(serde_json::from_slice(&read?)?),
    }
}

/// Write to a sibling temp file then rename.
fn write_sidecar(path: &Path, v: &(impl Serialize + ?Sized)) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).expect("sidecar serialize");
    files::replace(path, &body)
}

/// Missing or corrupt mirror → empty list.
pub(crate) fn load_roster_cache(share_dir: &Path, share_id: &str) -> Vec<linxiv_share::MemberMeta> {
    shown(read_sidecar(&roster_cache_path(share_dir, share_id)))
}

fn save_roster_cache(share_dir: &Path, share_id: &str, roster: &[linxiv_share::MemberMeta]) {
    // Best-effort mirror: a failed write only staled the count, never the op.
    let _ = write_sidecar(&roster_cache_path(share_dir, share_id), roster);
}

/// The doc's synced roster via the live node, mirrored to disk on success.
/// Errors read as an empty roster, matching the old call sites.
pub(crate) async fn fetch_roster(
    node: &linxiv_share::ShareNode,
    share_dir: &Path,
    share_id: &str,
) -> Vec<linxiv_share::MemberMeta> {
    match e2ee_timeout(node.member_meta(share_id), "roster").await {
        Ok(roster) => {
            save_roster_cache(share_dir, share_id, &roster);
            roster
        }
        Err(_) => Vec::new(),
    }
}

fn members_path(share_dir: &Path, share_id: &str) -> PathBuf {
    share_dir.join("members").join(format!("{share_id}.json"))
}

/// Missing sidecar → empty list. One that can't be read (a role this build doesn't
/// know, say) is an error, so a save can't replace it.
fn load_members(share_dir: &Path, share_id: &str) -> Result<Vec<MemberEntry>, CoreError> {
    let path = members_path(share_dir, share_id);
    read_sidecar(&path)
        .map_err(|e| CoreError::Internal(format!("could not read {}: {e}", path.display())))
}

/// A sidecar that is only counted: unreadable is empty.
fn shown<T: Default>(read: Result<T, impl std::fmt::Display>) -> T {
    read.unwrap_or_else(|e| {
        eprintln!("share sidecar: {e}");
        T::default()
    })
}

fn save_members(share_dir: &Path, share_id: &str, list: &[MemberEntry]) -> Result<(), CoreError> {
    write_sidecar(&members_path(share_dir, share_id), list)
        .map_err(|e| CoreError::Internal(format!("could not persist members sidecar: {e}")))
}

/// 404 unless `share_id` is a hoster-owned e2ee doc.
fn ensure_e2ee_hosted(share_dir: &Path, share_id: &str) -> Result<(), CoreError> {
    match e2ee_side(share_dir, share_id) {
        Ok(E2eeSide::Hosted) => Ok(()),
        _ => Err(e2ee_not_found(share_id)),
    }
}

/// Which side of an e2ee share this device is on. Member-management routes
/// accept both: co-admin devices run keyhive delegation/PCS rotation
/// themselves; only doc hosting stays a device property.
#[derive(Debug, Clone, Copy, PartialEq)]
enum E2eeSide {
    Hosted,
    Received,
}

/// 404 unless `share_id` is an e2ee doc on this device (either side).
fn e2ee_side(share_dir: &Path, share_id: &str) -> Result<E2eeSide, CoreError> {
    if valid_share_id(share_id) {
        if has_doc(&e2ee_dir(share_dir), share_id) {
            return Ok(E2eeSide::Hosted);
        }
        if has_doc(&e2ee_received_dir(share_dir), share_id) {
            return Ok(E2eeSide::Received);
        }
    }
    Err(e2ee_not_found(share_id))
}

fn e2ee_not_found(share_id: &str) -> CoreError {
    CoreError::NotFound(format!("e2ee share {share_id:?} not found"))
}

fn received_not_found(share_id: &str) -> CoreError {
    CoreError::NotFound(format!("received share {share_id:?} not found"))
}

/// The acting device's admin standing on an e2ee share. THE ADMIN is named by
/// the doc's marker; a pre-co-admin doc (no marker, no roster) falls back to
/// "the hosting device is THE ADMIN".
struct Standing {
    self_hex: String,
    /// THE ADMIN's member id, from marker → roster root → hosted-self.
    admin_hex: Option<String>,
    /// Holds keyhive Admin (THE ADMIN or co-admin).
    keyhive_admin: bool,
    the_admin: bool,
}

async fn admin_standing(
    node: &ShareNode,
    side: E2eeSide,
    id: &str,
    roster: &[MemberMeta],
) -> Result<Standing, CoreError> {
    let self_id = node.self_member_id().map_err(fetch_error)?;
    let self_hex = member_id_hex(&self_id);
    // Fail closed: an authorization input that can't be read is an error,
    // never a silent fallback to a weaker answer.
    let marker = e2ee_timeout(node.admin_marker(id), "admin lookup").await?;
    // The register is member-writable, so the marker only counts when its
    // holder actually holds keyhive Admin: a garbage or editor-forged value
    // is ignored (falling back to the creator root = the repair path). A
    // keyhive-Admin holder is indistinguishable from a real transfer here;
    // that residual needs signed transfers (deferred).
    let marker = match marker {
        Some(hex) => {
            if is_keyhive_admin(node, id, &hex).await? {
                Some(hex)
            } else {
                eprintln!("share {id}: admin marker holder {hex} lacks keyhive Admin; ignoring");
                None
            }
        }
        None => None,
    };
    let mut admin_hex = marker;
    if admin_hex.is_none() {
        // Roster root (invited_by: None) is the project creator — but the
        // roster is member-writable too, so the root gets the same
        // keyhive-Admin validation as the marker before it counts.
        if let Some(root) = roster.iter().find(|m| m.invited_by.is_none()) {
            if is_keyhive_admin(node, id, &root.member_id).await? {
                admin_hex = Some(root.member_id.clone());
            } else {
                eprintln!(
                    "share {id}: roster root {} lacks keyhive Admin; ignoring",
                    root.member_id
                );
            }
        }
    }
    let admin_hex = admin_hex.or_else(|| (side == E2eeSide::Hosted).then(|| self_hex.clone()));
    let keyhive_admin = match side {
        // The creator's root delegation is Admin and irrevocable.
        E2eeSide::Hosted => true,
        E2eeSide::Received => is_keyhive_admin(node, id, &self_hex).await?,
    };
    let the_admin = admin_hex.as_deref() == Some(self_hex.as_str());
    Ok(Standing {
        self_hex,
        admin_hex,
        keyhive_admin,
        the_admin,
    })
}

/// Whether `hex` currently holds keyhive Admin on this share. Malformed ids
/// are simply not admins; read failures propagate (fail closed).
async fn is_keyhive_admin(node: &ShareNode, id: &str, hex: &str) -> Result<bool, CoreError> {
    let Some(mid) = member_id_from_hex(hex) else {
        return Ok(false);
    };
    Ok(matches!(
        e2ee_timeout(node.query_role(id, mid), "role check").await?,
        Some(Role::Admin)
    ))
}

impl Standing {
    fn require_admin_tier(&self) -> Result<(), CoreError> {
        if self.keyhive_admin {
            Ok(())
        } else {
            Err(CoreError::Forbidden(
                "only admins and co-admins can manage members".into(),
            ))
        }
    }

    /// The role `hex` holds with a keyhive one.
    fn label_for(&self, role: Role, hex: &str) -> Option<MemberRole> {
        MemberRole::of(role, self.admin_hex.as_deref() == Some(hex))
    }
}

/// Keyhive revocation (and role change, which revokes + regrants) needs causal
/// seniority: the signer must be an ancestor issuer in the target's delegation
/// lineage. The synced roster's `invited_by` chain mirrors that lineage, so
/// this pre-empts a doomed op with a clear 409 instead of a keyhive NoProof.
/// The hosted device is the creator (every lineage roots at it): always true.
/// Unknown lineage (roster gap) → attempt anyway and let keyhive decide.
fn lineage_allows(
    roster: &[MemberMeta],
    side: E2eeSide,
    actor_hex: &str,
    target_hex: &str,
) -> bool {
    if side == E2eeSide::Hosted {
        return true;
    }
    let mut cur = target_hex.to_string();
    // Bounded walk: a corrupt roster with an invited_by cycle must not spin.
    for _ in 0..roster.len() + 1 {
        let Some(entry) = roster.iter().find(|m| m.member_id == cur) else {
            return true;
        };
        match &entry.invited_by {
            Some(inviter) if inviter == actor_hex => return true,
            Some(inviter) => cur = inviter.clone(),
            None => return false,
        }
    }
    false
}

fn seniority_err() -> CoreError {
    CoreError::Conflict(
        "keyhive causal seniority: only the device that invited this member \
         (or the project host) can revoke or demote them"
            .into(),
    )
}

/// `<doc>.unpublished` — where `unpublish` parks a doc's CRDT history.
fn unpublished_path(doc: &Path) -> PathBuf {
    let mut p = doc.as_os_str().to_owned();
    p.push(".unpublished");
    PathBuf::from(p)
}

/// Move a parked doc back to the live name when no live doc exists.
fn restore_unpublished(dir: &Path, share_id: &str) {
    let doc = doc_path(dir, share_id);
    if !doc.is_file() {
        let _ = std::fs::rename(unpublished_path(&doc), &doc);
    }
}

/// Parks a published doc and drops its settings.
fn park(share_dir: &Path, docs: &Path, share_id: &str) -> Result<(), CoreError> {
    let doc = doc_path(docs, share_id);
    std::fs::rename(&doc, unpublished_path(&doc))
        .map_err(|e| CoreError::Internal(format!("could not unpublish: {e}")))?;
    let _ = std::fs::remove_file(share_sync::settings_path(share_dir, share_id));
    Ok(())
}

/// Revokes a member; `false` when keyhive already dropped them.
async fn drop_member(node: &ShareNode, id: &str, member: MemberId) -> Result<bool, CoreError> {
    if let Ok(None) = e2ee_timeout(node.query_role(id, member), "member query").await {
        return Ok(false);
    }
    e2ee_timeout(node.revoke(id, member), "revoke").await?;
    Ok(true)
}

/// Stop serving a published share and revoke its members.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/{id}/unpublish", verb = unpublish, mutates = Share, run = unpublish)]
pub struct ShareUnpublish {
    pub id: String,
}

/// Parks the published doc as `<id>.automerge.unpublished` and deletes its settings
/// sidecar. An e2ee doc revokes every active member first, which stops the beelay node
/// serving it.
async fn unpublish(host: Host, p: ShareUnpublish) -> Result<UnpublishedReceipt, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    check_share_id(id)?;
    let dir = share.share_dir();
    let _lock = share.lock_writes(id).await;
    if has_doc(dir, id) {
        park(dir, dir, id)?;
        return Ok(UnpublishedReceipt {
            unpublished: true,
            share_id: id.into(),
            e2ee: None,
        });
    }
    if !has_doc(&e2ee_dir(dir), id) {
        return Err(share_not_found(id));
    }
    // Revocation runs against the live node (content lives in beelay state).
    let node = live_node(&share).await?;
    // Unpublish is the delete lever, and only THE ADMIN deletes: a hosting
    // device that transferred the role away is a co-admin and may not revoke
    // the whole membership (including THE ADMIN) on its way out.
    let roster = fetch_roster(&node, dir, id).await;
    let standing = admin_standing(&node, E2eeSide::Hosted, id, &roster).await?;
    if !standing.the_admin {
        return Err(CoreError::Forbidden(
            "only THE ADMIN can unpublish; transfer the admin role back first".into(),
        ));
    }
    let mut list = load_members(dir, id)?;
    let mut failed = Vec::new();
    for m in list
        .iter_mut()
        .filter(|m| !m.revoked && m.role != EntryRole::Hoster)
    {
        let Some(mid) = member_id_from_hex(&m.member_id_hex) else {
            eprintln!(
                "share {id}: marking malformed member id {} revoked",
                m.member_id_hex
            );
            m.revoked = true;
            continue;
        };
        match drop_member(&node, id, mid).await {
            Ok(_) => m.revoked = true,
            Err(e) => failed.push(format!("{}: {}", m.member_id_hex, e)),
        }
    }
    // Members granted from co-admin devices exist only in the synced roster,
    // not this sidecar — revoke them too, or their keyhive grant outlives the
    // unpublish and a later republish silently serves them again.
    let sidecar_ids: std::collections::HashSet<&str> =
        list.iter().map(|m| m.member_id_hex.as_str()).collect();
    for m in fetch_roster(&node, dir, id).await {
        // invited_by: None is the creator's own root entry — never revocable
        // (and never a granted device), even if the hoster sidecar row was
        // lost to a failed write.
        if m.invited_by.is_none() || sidecar_ids.contains(m.member_id.as_str()) {
            continue;
        }
        let Some(mid) = member_id_from_hex(&m.member_id) else {
            continue;
        };
        match drop_member(&node, id, mid).await {
            Ok(false) => {}
            Ok(true) => {
                let _ = e2ee_timeout(node.remove_member_meta(id, &m.member_id), "roster").await;
            }
            Err(e) => failed.push(format!("{}: {}", m.member_id, e)),
        }
    }
    // Mirror the post-revoke roster so counts don't read the parked members.
    fetch_roster(&node, dir, id).await;
    if let Err(e) = save_members(dir, id, &list) {
        eprintln!("share {id}: {e}");
    }
    if !failed.is_empty() {
        return Err(CoreError::Upstream(format!(
            "unpublish aborted, could not revoke: {}",
            failed.join("; ")
        )));
    }
    park(dir, &e2ee_dir(dir), id)?;
    let _ = std::fs::remove_file(members_path(dir, id));
    Ok(UnpublishedReceipt {
        unpublished: true,
        share_id: id.into(),
        e2ee: Some(true),
    })
}

/// Leave a received share and forget its mirror; the imported project stays.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/received/{id}/leave", verb = leave, mutates = Share, run = leave)]
pub struct ShareLeave {
    pub id: String,
}

/// Deletes the mirror, ticket and settings, and drops the beelay registration behind an
/// e2ee mirror so a later rejoin adopts from scratch. `forgotten: false` = node down, so a
/// rejoin reuses the old doc.
async fn leave(host: Host, p: ShareLeave) -> Result<LeftReceipt, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    check_share_id(id)?;
    let dir = share.share_dir();
    let _lock = share.lock_writes(id).await;
    let mirrors = [received_dir(dir), e2ee_received_dir(dir)];
    let was_e2ee = has_doc(&mirrors[1], id);
    let Some(mirror) = mirrors.iter().find(|d| has_doc(d, id)) else {
        return Err(received_not_found(id));
    };
    // Beelay first: deleting the mirror while the registration survives is the
    // half-state that makes a rejoin silently reuse the old doc.
    let mut forgotten = !was_e2ee;
    if was_e2ee {
        match share.node().await {
            Some(node) => {
                // THE ADMIN leaving strands the admin tier: unpublish and
                // transfer both need the marker-holder. Transfer first. If
                // standing can't be read (doc missing from beelay — reset
                // p2p dir, parked join), there's nothing to guard: leave is
                // cleanup of this device, and forget_e2ee handles absence.
                let roster = fetch_roster(&node, dir, id).await;
                match admin_standing(&node, E2eeSide::Received, id, &roster).await {
                    Ok(standing) if standing.the_admin => {
                        return Err(CoreError::Conflict(
                            "this device holds THE ADMIN role; transfer it before leaving".into(),
                        ));
                    }
                    Ok(_) => {}
                    // Only the doc-absent case skips the guard; a transient
                    // read failure fails closed, or THE ADMIN could leave
                    // during a timeout and strand the marker forever.
                    Err(e) if e.http_status() == 404 => {
                        eprintln!("share {id}: leave admin check skipped: {}", e)
                    }
                    Err(e) => return Err(e),
                }
                e2ee_timeout(node.forget_e2ee(id), "leave share").await?;
                forgotten = true;
            }
            // Not fatal: the user asked to leave, and the files below are what
            // the interval loop reads. The response says the undo is partial.
            // (Offline we also cannot check the admin marker — a marker-holder
            // leaving offline is a known hole, recoverable by rejoining.)
            None => eprintln!("share {id}: leaving with p2p offline; beelay entry survives"),
        }
    }
    std::fs::remove_file(doc_path(mirror, id))
        .map_err(|e| CoreError::Internal(format!("could not leave share: {e}")))?;
    let _ = std::fs::remove_file(share_sync::ticket_path(dir, id));
    let _ = std::fs::remove_file(share_sync::settings_path(dir, id));
    // Re-accepting the same invite in this session merges the host's doc back
    // with our stale `reading` in it; owe that rejoin a fresh boot clear.
    share_sync::forget_presence_pass(id);
    // Deletion-propagation baselines must not outlive the mirror: a stale one
    // would seed bogus local deletions on a later rejoin.
    for mirror in &mirrors {
        let _ = std::fs::remove_file(doc_path(&share_sync::applied_dir(mirror), id));
    }
    Ok(LeftReceipt {
        left: true,
        forgotten,
    })
}

/// Merge a received share into the library, as a linked project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/received/{id}/import", verb = import, mutates = Share, run = import_received)]
pub struct ShareImport {
    pub id: String,
}

async fn import_received(host: Host, p: ShareImport) -> Result<ImportedReceipt, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    check_share_id(id)?;
    let _lock = share.lock_writes(id).await;
    let project_fk = share_sync::import_received(&host, share.share_dir(), id)?;
    Ok(ImportedReceipt { project_fk })
}

/// Sync one share now, honoring its settings.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/{id}/sync", verb = sync, mutates = Share, run = sync)]
pub struct ShareSync {
    pub id: String,
}

async fn sync(host: Host, p: ShareSync) -> Result<SyncReceipt, CoreError> {
    let share = host.state::<ShareState>()?;
    share_sync::sync_share(&host, &share, &p.id).await
}

/// Detach the local project from a received share; both stay.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/received/{id}/unlink", verb = unlink, mutates = Share, run = unlink)]
pub struct ShareUnlink {
    pub id: String,
}

/// The interval sync keeps refreshing the mirror but stops importing (its import legs are
/// gated on `find_by_share_id`). Re-importing creates a fresh link.
async fn unlink(host: Host, p: ShareUnlink) -> Result<UnlinkedReceipt, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    check_share_id(id)?;
    let dir = share.share_dir();
    // Received mirrors only: clearing a hoster project's SHARE_ID would drop
    // its publish identity.
    if !has_doc(&received_dir(dir), id) && !has_doc(&e2ee_received_dir(dir), id) {
        return Err(received_not_found(id));
    }
    let _lock = share.lock_writes(id).await;
    let unlinked = host.db.with(|c| project_svc::release_share_id(c, id))? > 0;
    Ok(UnlinkedReceipt { unlinked })
}

/// A received share's papers, notes and tags.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/share/received/{id}", run = get_received)]
pub struct ShareGet {
    pub id: String,
}

/// The plain mirror, falling back to the e2ee mirror of the same id.
async fn get_received(host: Host, p: ShareGet) -> Result<SharedProject, CoreError> {
    let share = host.state::<ShareState>()?;
    let dir = share.share_dir();
    Ok(match load(&received_dir(dir), &p.id) {
        Err(ShareError::NotFound(_)) => load(&e2ee_received_dir(dir), &p.id),
        other => other,
    }?)
}

/// Share a project, readable by anyone with its ticket.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/project/{project_id}/publish", verb = publish, mutates = Share, run = publish)]
pub struct SharePublish {
    pub project_id: i64,
}

/// Snapshots the canonical project into the CRDT store (read-only over its connection).
async fn publish(host: Host, p: SharePublish) -> Result<PublishedReceipt, CoreError> {
    let share = host.state::<ShareState>()?;
    let (sp, doc, _lock) = publish_plain(&host, &share, p.project_id).await?;
    if let Some(node) = share.node().await {
        node.register_doc(&sp.share_id, doc)?;
    }
    Ok(PublishedReceipt {
        share_id: sp.share_id,
        e2ee: None,
    })
}

/// Snapshot the project, refuse ids owned by a received or e2ee share, and save
/// the plain doc under the returned write-lock guard — the shared half of
/// `publish` and `ticket`.
async fn publish_plain(
    host: &Host,
    share: &ShareState,
    project_id: i64,
) -> Result<(SharedProject, AutoCommit, OwnedMutexGuard<()>), CoreError> {
    let sp = host.db.with(|c| build_shared_project(c, project_id))?;
    let dir = share.share_dir();
    if has_doc(&received_dir(dir), &sp.share_id) {
        return Err(linked_to_received());
    }
    if has_doc(&e2ee_dir(dir), &sp.share_id) || has_doc(&e2ee_received_dir(dir), &sp.share_id) {
        return Err(CoreError::Conflict(
            "project is published as an encrypted share; unpublish it before publishing plain"
                .into(),
        ));
    }
    let lock = share.lock_writes(&sp.share_id).await;
    restore_unpublished(dir, &sp.share_id);
    let doc = save(dir, &sp)?;
    Ok((sp, doc, lock))
}

fn linked_to_received() -> CoreError {
    CoreError::Conflict(
        "project is linked to a received share; leave the share before publishing".into(),
    )
}

fn offline() -> CoreError {
    CoreError::Unavailable("share transport not initialized".into())
}

/// The node, cloned out from under the lock: a network op must not hold the guard
/// `shutdown()` also needs.
async fn live_node(share: &ShareState) -> Result<Arc<ShareNode>, CoreError> {
    share.node().await.ok_or_else(offline)
}

/// An e2ee share's side, the node and its write lock. The side is read again under the
/// lock: a concurrent unpublish or leave may have parked the doc.
async fn open_e2ee(
    share: &ShareState,
    id: &str,
) -> Result<(E2eeSide, Arc<ShareNode>, OwnedMutexGuard<()>), CoreError> {
    e2ee_side(share.share_dir(), id)?;
    let node = live_node(share).await?;
    let lock = share.lock_writes(id).await;
    Ok((e2ee_side(share.share_dir(), id)?, node, lock))
}

/// Publish a project if needed and mint a ticket to join it with.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/project/{project_id}/ticket", verb = ticket, mutates = Share, run = ticket)]
pub struct ShareTicketMint {
    pub project_id: i64,
}

/// The ticket carries the sender's address + share id. Access is gated by whether that id
/// is currently published, not a per-recipient secret.
async fn ticket(host: Host, p: ShareTicketMint) -> Result<TicketMinted, CoreError> {
    let share = host.state::<ShareState>()?;
    // `_` (not `_doc`): drop the saved doc now rather than holding it across the
    // network call — `ticket` re-reads it from disk anyway.
    let (sp, _, _lock) = publish_plain(&host, &share, p.project_id).await?;

    let node = live_node(&share).await?;
    let minted = node.ticket(&sp.share_id);
    let ticket = timed(SHARE_NET_TIMEOUT, minted, "share ticket").await?;
    Ok(TicketMinted {
        ticket: ticket.to_string(),
        share_id: sp.share_id,
    })
}

/// Join a shared project by its ticket or invite.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/join", verb = join, mutates = Share, run = join)]
pub struct ShareJoin {
    pub ticket: String,
}

/// A ticket: dials its sender, fetches the CRDT doc and materializes it as a read-only
/// mirror under the receiver's share dir.
async fn join(host: Host, p: ShareJoin) -> Result<JoinReply, CoreError> {
    let share = host.state::<ShareState>()?;
    let raw = p.ticket.as_str();
    let ticket: ShareTicket = match raw.parse() {
        Ok(t) => t,
        // Not a plain ticket — maybe an e2ee invite.
        Err(ticket_err) => return join_invite(&share, raw, ticket_err).await,
    };

    let node = live_node(&share).await?;
    // Held across the fetch, covering the mirror write for this share id.
    let _lock = share.lock_writes(ticket.project_id()).await;
    let fetched = node.fetch(&ticket, share.share_dir()).map_err(fetch_error);
    let sp = timed(SHARE_NET_TIMEOUT, fetched, "share join").await?;
    // Ticket sidecar: re-sync needs the origin address. Failed write is logged.
    let tpath = share_sync::ticket_path(share.share_dir(), &sp.share_id);
    if let Err(e) = files::replace(&tpath, raw.as_bytes()) {
        eprintln!("share join: could not persist ticket sidecar: {e}");
    }
    Ok(joined(sp, None))
}

fn joined(sp: SharedProject, e2ee: Option<bool>) -> JoinReply {
    JoinReply::Joined(JoinedSummary {
        share_id: sp.share_id,
        name: sp.name,
        paper_count: sp.papers.len(),
        note_count: sp.notes.len(),
        tag_count: sp.tags.len(),
        e2ee,
    })
}

/// `join` fall-through for e2ee invites: accept the invite (adopts + one sync +
/// mirror under `e2ee/received/`) and return the same joined-summary shape. No
/// ticket sidecar — the host address lives in beelay state.
async fn join_invite(
    share: &ShareState,
    raw: &str,
    ticket_err: impl std::fmt::Display,
) -> Result<JoinReply, CoreError> {
    let invite: ProjectInvite = raw.parse().map_err(|invite_err| {
        CoreError::BadRequest(format!(
            "not a share ticket or invite: {ticket_err}; {invite_err}"
        ))
    })?;
    if !valid_share_id(invite.project_id()) {
        return Err(CoreError::BadRequest(
            "invite has a malformed project id".into(),
        ));
    }
    let node = live_node(share).await?;
    let _lock = share.lock_writes(invite.project_id()).await;
    if doc_dir(share.share_dir(), invite.project_id()).is_ok() {
        return Err(CoreError::Conflict(
            "share id is already published or mirrored here; unpublish or leave it first".into(),
        ));
    }
    let accepted = e2ee_timeout(node.accept_invite(raw), "share join").await?;
    // Host asleep: the invite is saved and syncs on a later pass — a success with
    // nothing to summarize yet (the mirror is an empty placeholder).
    let pending = |share_id, reason| {
        Ok(JoinReply::Pending(JoinPending {
            share_id,
            e2ee: true,
            pending: true,
            reason,
        }))
    };
    if accepted.pending {
        return pending(
            accepted.share_id,
            "host unreachable; the invite is saved and will finish syncing when the host is online",
        );
    }
    let share_id = accepted.share_id;
    let sp = match linxiv_share::load(&e2ee_received_dir(share.share_dir()), &share_id) {
        Ok(sp) => sp,
        // Dialled the host, but nothing decrypted into the mirror yet (no key
        // for our epoch). Same shape as the asleep-host case: adopted, pending.
        Err(ShareError::NotFound(_)) => {
            return pending(
                share_id,
                "joined, but no content has decrypted yet; it will finish syncing shortly",
            )
        }
        Err(e) => return Err(e.into()),
    };
    Ok(joined(sp, Some(true)))
}

/// Map a `fetch` failure to a status: refused/unknown capability → 404 (the peer
/// answered, the doc just isn't served to us); typed capability conflicts keep
/// their 409; anything else in the live dial is a transport fault → 502, never 500.
fn fetch_error(e: ShareError) -> CoreError {
    match e {
        ShareError::NotFound(_) => CoreError::NotFound(e.to_string()),
        ShareError::RoleConflict | ShareError::LastReader => CoreError::Conflict(e.to_string()),
        _ => CoreError::Upstream(e.to_string()),
    }
}

// ── W4: e2ee arms ────────────────────────────────────────────────────────────

/// Keyhive/BeeKEM ops run slower than plain sync; e2ee arms double the budget.
async fn e2ee_timeout<T>(
    fut: impl Future<Output = Result<T, ShareError>>,
    what: &str,
) -> Result<T, CoreError> {
    timed(SHARE_NET_TIMEOUT * 2, fut.map_err(fetch_error), what).await
}

/// `fut`, or a timeout naming `what`.
async fn timed<T, E: Into<CoreError>>(
    limit: Duration,
    fut: impl Future<Output = Result<T, E>>,
    what: &str,
) -> Result<T, CoreError> {
    let done = tokio::time::timeout(limit, fut).await;
    done.map_err(|_| CoreError::Timeout(format!("{what} timed out")))?
        .map_err(Into::into)
}

/// This device's member code, for an inviter to paste.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/share/member_code", verb = member_code, run = member_code)]
pub struct ShareMemberCode {}

async fn member_code(host: Host, _: ShareMemberCode) -> Result<MemberCode, CoreError> {
    let share = host.state::<ShareState>()?;
    let node = live_node(&share).await?;
    let code = e2ee_timeout(node.member_code(), "member code").await?;
    Ok(MemberCode { code })
}

/// Rebind the share node to the relay saved in settings.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/relay/reconnect", verb = reconnect, mutates = Share, run = reconnect_relay)]
pub struct ShareReconnect {}

async fn reconnect_relay(host: Host, _: ShareReconnect) -> Result<OkReceipt, CoreError> {
    let share = host.state::<ShareState>()?;
    let p2p_dir = config::data_dir().join("p2p");
    let relay = match p2p_config::relay_setting() {
        RelaySetting::RequireCustomButMissing => {
            share.shutdown().await?;
            return Err(CoreError::BadRequest("\"Only use this relay\" is on but no valid relay is configured; refusing to fall back to the public n0 relay".into()));
        }
        RelaySetting::Custom(relay) => Some(relay),
        RelaySetting::Default => None,
    };
    // Keychain access is sync (the Linux backend block_ons its own runtime and
    // panics on a tokio worker thread), so the DEK resolves off the worker. Join
    // failure degrades to no DEK, as an unavailable keychain would.
    let dek = tokio::task::spawn_blocking(p2p_config::p2p_dek)
        .await
        .unwrap_or(None);
    share.rebind(&p2p_dir, dek, relay).await?;
    if share.mark_sync_started() {
        // The loop outlives this request: it gets the library, not what the request carries.
        let library = Host::new(host.db, host.pdf_dir, host.vault_dir);
        tokio::spawn(share_sync::interval_sync(library, share));
    }
    Ok(OkReceipt { ok: true })
}

/// Share a project encrypted, for invited members only.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/project/{project_id}/publish_secure", verb = publish_secure, mutates = Share, run = publish_secure)]
pub struct SharePublishSecure {
    pub project_id: i64,
}

/// The doc goes under `share_dir/e2ee`, beelay-registered, with PDF blobs for papers that
/// have a local file; seeds the members sidecar with this device as hoster.
async fn publish_secure(host: Host, p: SharePublishSecure) -> Result<PublishedReceipt, CoreError> {
    let share = host.state::<ShareState>()?;
    let mut sp = host.db.with(|c| build_shared_project(c, p.project_id))?;
    let dir = share.share_dir().to_path_buf();
    if has_doc(&received_dir(&dir), &sp.share_id) || has_doc(&e2ee_received_dir(&dir), &sp.share_id)
    {
        return Err(linked_to_received());
    }
    if has_doc(&dir, &sp.share_id) {
        return Err(CoreError::Conflict(
            "project is published as a plain share; unpublish it before publishing encrypted"
                .into(),
        ));
    }
    let node = live_node(&share).await?;
    let _lock = share.lock_writes(&sp.share_id).await;
    let mut list = load_members(&dir, &sp.share_id)?;
    restore_unpublished(&e2ee_dir(&dir), &sp.share_id);
    if has_doc(&e2ee_dir(&dir), &sp.share_id) {
        // Republish: populate reads the doc's tickets before publish overwrites it.
        share_sync::populate_pdf_blobs(&host, &node, &dir, &mut sp, false).await?;
        e2ee_timeout(node.publish_secure(&sp), "secure publish").await?;
    } else {
        // Brand-new share: the beelay project must exist before blob storage
        // can succeed. A populate failure after this point still errors the
        // request; the share exists and a retry recovers via the republish arm.
        e2ee_timeout(node.publish_secure(&sp), "secure publish").await?;
        share_sync::populate_pdf_blobs(&host, &node, &dir, &mut sp, false).await?;
        if sp.papers.iter().any(|p| p.pdf_blob.is_some()) {
            e2ee_timeout(node.publish_secure(&sp), "secure publish").await?;
        }
    }
    if !list.iter().any(|m| m.role == EntryRole::Hoster) {
        list.push(MemberEntry {
            member_id_hex: node
                .self_member_id()
                .map(|m| member_id_hex(&m))
                .unwrap_or_default(),
            name: None,
            role: EntryRole::Hoster,
            invited_at: chrono::Utc::now().to_rfc3339(),
            revoked: false,
            invite: None,
        });
        if let Err(e) = save_members(&dir, &sp.share_id, &list) {
            eprintln!("share {}: {e}", sp.share_id);
        }
    }
    // Seed the co-admin metadata riding the doc: THE-ADMIN marker (this
    // device) and the roster root (invited_by: None = the creator). Both
    // best-effort — a missing marker reads as "the hosting device is THE
    // ADMIN" anyway, and the next publish retries.
    if let Ok(self_hex) = node.self_member_id().map(|m| member_id_hex(&m)) {
        match e2ee_timeout(node.admin_marker(&sp.share_id), "admin lookup").await {
            Ok(None) => {
                if let Err(e) =
                    e2ee_timeout(node.set_admin_marker(&sp.share_id, &self_hex), "admin seed").await
                {
                    eprintln!("share {}: seeding admin marker: {}", sp.share_id, e);
                }
            }
            Ok(Some(_)) => {}
            Err(e) => eprintln!("share {}: reading admin marker: {}", sp.share_id, e),
        }
        let roster = fetch_roster(&node, &dir, &sp.share_id).await;
        if !roster.iter().any(|m| m.member_id == self_hex) {
            let meta = MemberMeta {
                member_id: self_hex,
                name: None,
                invited_at: chrono::Utc::now().to_rfc3339(),
                invited_by: None,
            };
            if let Err(e) =
                e2ee_timeout(node.upsert_member_meta(&sp.share_id, meta), "roster").await
            {
                eprintln!("share {}: seeding roster root: {}", sp.share_id, e);
            }
        }
    }
    Ok(PublishedReceipt {
        share_id: sp.share_id,
        e2ee: Some(true),
    })
}

/// A member's role. `admin` is one device's, and moves by transfer.
#[derive(
    Debug, Clone, Copy, PartialEq, Serialize, Deserialize, clap::ValueEnum, JsonSchema, TS,
)]
#[serde(rename_all = "kebab-case")]
pub enum MemberRole {
    Admin,
    CoAdmin,
    Editor,
    Viewer,
}

impl MemberRole {
    /// The wire role of a keyhive one; a relay has none.
    fn of(role: Role, the_admin: bool) -> Option<Self> {
        Some(match role {
            Role::Read => Self::Viewer,
            Role::Edit => Self::Editor,
            Role::Admin if the_admin => Self::Admin,
            Role::Admin => Self::CoAdmin,
            Role::Relay => return None,
        })
    }

    fn keyhive(self) -> Role {
        match self {
            Self::Viewer => Role::Read,
            Self::Editor => Role::Edit,
            Self::Admin | Self::CoAdmin => Role::Admin,
        }
    }
}

/// A members sidecar's role: the hosting device's own row, or a member's.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum EntryRole {
    Hoster,
    #[serde(untagged)]
    Member(MemberRole),
}

/// Grant a device access to an encrypted share and mint its invite.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/{id}/invite", verb = invite, mutates = Share, run = invite)]
#[ts(optional_fields = nullable)]
pub struct ShareInvite {
    pub id: String,
    /// The invited device's member code.
    pub member_code: String,
    /// `editor` or `viewer`.
    pub role: MemberRole,
    #[arg(long)]
    #[serde(default)]
    pub name: Option<String>,
}

/// An admin-tier op from either side: a co-admin's invite points the invitee at the
/// co-admin's own address, and the grant reaches the host via the preamble.
async fn invite(host: Host, p: ShareInvite) -> Result<InviteMinted, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir().to_path_buf();
    e2ee_side(&dir, id)?;
    let code = p.member_code.as_str();
    let lowercase = code.bytes().all(|b| !b.is_ascii_uppercase());
    if code.is_empty() || !lowercase || hex::decode(code).is_err() {
        return Err(CoreError::Validation(
            "`member_code` must be lowercase hex".into(),
        ));
    }
    if matches!(p.role, MemberRole::CoAdmin | MemberRole::Admin) {
        return Err(CoreError::Validation(
            "invite as \"editor\" or \"viewer\"; promote to co-admin after they join".into(),
        ));
    }
    let role = p.role.keyhive();
    // Standing checks run under the write lock (see set_member_role): a
    // concurrent transfer/demotion must not act on a stale snapshot.
    let (side, node, _lock) = open_e2ee(&share, id).await?;
    let roster = fetch_roster(&node, &dir, id).await;
    let standing = admin_standing(&node, side, id, &roster).await?;
    standing.require_admin_tier()?;
    let mut list = load_members(&dir, id)?;
    // A typed ShareError::RoleConflict surfaces as 409 via fetch_error.
    let (member, invite) = e2ee_timeout(node.invite_member(id, code, role), "invite").await?;
    // Keyhive accepted the grant, so a sidecar entry disagreeing on role is
    // stale — overwritten below, never a post-grant 409.
    let hex = member_id_hex(&member);
    let label = standing.label_for(role, &hex).expect("not a relay");
    // Active if the local sidecar says so OR the synced roster carries them
    // (invited from another device): the compensating revoke below must never
    // strip access this request didn't create.
    let was_active = list.iter().any(|m| m.member_id_hex == hex && !m.revoked)
        || roster.iter().any(|m| m.member_id == hex);
    // Blobs stored before this grant are keyed to a pre-grant epoch: re-store and
    // republish under the post-grant one. The grant already happened, so a re-key
    // failure must not abort the invite — the interval hoster leg retries. Only
    // the hosting device holds the doc + PDFs; after a co-admin invite the
    // host's Re-key repairs blob epochs if the invitee's PDFs stay locked.
    if side == E2eeSide::Hosted {
        rekey_blobs(&host, &node, &dir, id, "invite").await?;
    }
    if let Some(m) = list.iter_mut().find(|m| m.member_id_hex == hex) {
        m.role = EntryRole::Member(label);
        // Blank name on a re-mint keeps the stored one.
        if p.name.is_some() {
            m.name = p.name;
        }
        m.revoked = false;
        m.invite = Some(invite.clone());
    } else {
        list.push(MemberEntry {
            member_id_hex: hex.clone(),
            name: p.name,
            role: EntryRole::Member(label),
            invited_at: chrono::Utc::now().to_rfc3339(),
            revoked: false,
            invite: Some(invite.clone()),
        });
    }
    if let Err(e) = save_members(&dir, id, &list) {
        if !was_active {
            // Undo the fresh grant the sidecar failed to record.
            let _ = e2ee_timeout(node.revoke(id, member), "revoke").await;
        }
        return Err(e);
    }
    // Shared roster entry so other admin-tier devices can list + manage this
    // member; `invited_by` records the delegation lineage revocations need.
    // A re-invite preserves the existing entry's name fallback, timestamp,
    // and lineage — the upsert replaces the whole entry, and rewriting
    // `invited_by` would corrupt the chain `lineage_allows` checks.
    let prior = roster.iter().find(|m| m.member_id == hex);
    let meta = MemberMeta {
        member_id: hex.clone(),
        name: list
            .iter()
            .find(|m| m.member_id_hex == hex)
            .and_then(|m| m.name.clone())
            .or_else(|| prior.and_then(|p| p.name.clone())),
        invited_at: prior
            .map(|p| p.invited_at.clone())
            .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
        invited_by: match prior {
            Some(p) => p.invited_by.clone(),
            None => Some(standing.self_hex.clone()),
        },
    };
    if let Err(e) = e2ee_timeout(node.upsert_member_meta(id, meta), "roster").await {
        eprintln!("share {id}: roster entry for {hex}: {}", e);
    }
    push_membership_change(&node, side, id, "invite").await;
    Ok(InviteMinted { invite })
}

/// Re-stores a hosted share's PDF blobs under the current epoch and republishes.
async fn rekey_blobs(
    host: &Host,
    node: &ShareNode,
    dir: &Path,
    id: &str,
    after: &str,
) -> Result<(), CoreError> {
    let mut sp = linxiv_share::load(&e2ee_dir(dir), id).map_err(fetch_error)?;
    if sp.papers.iter().any(|p| p.pdf_blob.is_some()) {
        match share_sync::populate_pdf_blobs(host, node, dir, &mut sp, true).await {
            Ok(()) => e2ee_timeout(node.publish_secure(&sp), "secure publish").await?,
            Err(e) => eprintln!("share {id}: blob re-key after {after}: {e}"),
        }
    }
    Ok(())
}

/// An encrypted share's members, as an admin sees them.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/share/{id}/members", verb = members, run = members)]
pub struct ShareMembers {
    pub id: String,
}

/// The roster (synced doc metadata ∪ the local invite sidecar), each entry truth-checked
/// with a live `query_role`.
///
/// Co-admin: management ops run on whichever admin-tier device issues them —
/// keyhive delegation and PCS rotation happen locally and propagate through
/// the session preamble — so this and the other member routes accept hosted
/// AND received e2ee shares. A hosted store-only state (no node; tests)
/// degrades to the sidecar-only legacy listing.
async fn members(host: Host, p: ShareMembers) -> Result<MembersListing, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir().to_path_buf();
    let side = e2ee_side(&dir, id)?;
    let sidecar = load_members(&dir, id)?;
    let Some(node) = share.node().await else {
        if side == E2eeSide::Received {
            return Err(offline());
        }
        let out = sidecar
            .into_iter()
            .map(|m| MemberRow {
                member_id: m.member_id_hex,
                name: m.name,
                // No marker readable without the node; the hosting device is
                // THE ADMIN on the legacy path.
                verified: m.role == EntryRole::Hoster,
                role: match m.role {
                    EntryRole::Hoster => MemberRole::Admin,
                    EntryRole::Member(role) => role,
                },
                invited_at: m.invited_at,
                revoked: m.revoked,
                invite: if m.revoked { None } else { m.invite },
            })
            .collect();
        return Ok(MembersListing {
            members: out,
            self_member_id: None,
            self_role: None,
        });
    };
    let roster = fetch_roster(&node, &dir, id).await;
    let standing = admin_standing(&node, side, id, &roster).await?;
    standing.require_admin_tier()?;

    // Union keyed by member id: roster (synced) first, then sidecar-only rows
    // (pre-roster invites). Local sidecar names win over synced ones.
    struct Entry {
        meta: MemberMeta,
        sidecar: Option<MemberEntry>,
        in_roster: bool,
    }
    let in_roster = |meta| Entry {
        meta,
        sidecar: None,
        in_roster: true,
    };
    let mut entries: Vec<Entry> = roster.into_iter().map(in_roster).collect();
    let self_hex = &standing.self_hex;
    let found = |entries: &[Entry], hex: &str| entries.iter().position(|e| e.meta.member_id == hex);
    for s in sidecar {
        match found(&entries, &s.member_id_hex) {
            Some(i) => {
                let e = &mut entries[i];
                e.meta.name = s.name.clone().or(e.meta.name.take());
                e.sidecar = Some(s);
            }
            None => entries.push(Entry {
                meta: MemberMeta {
                    member_id: s.member_id_hex.clone(),
                    name: s.name.clone(),
                    invited_at: s.invited_at.clone(),
                    invited_by: (s.member_id_hex != *self_hex).then(|| self_hex.clone()),
                },
                sidecar: Some(s),
                in_roster: false,
            }),
        }
    }
    if found(&entries, self_hex).is_none() {
        entries.push(Entry {
            meta: MemberMeta {
                member_id: self_hex.clone(),
                name: None,
                invited_at: String::new(),
                invited_by: None,
            },
            sidecar: None,
            in_roster: false,
        });
    }
    // Migration self-heal: hosted sidecar rows predating the synced roster get
    // written into it, so co-admins elsewhere see the full membership.
    if side == E2eeSide::Hosted {
        for e in entries.iter().filter(|e| !e.in_roster) {
            let hex = &e.meta.member_id;
            if e.sidecar.as_ref().is_some_and(|s| s.revoked) || hex.is_empty() {
                continue;
            }
            let backfill = node.upsert_member_meta(id, e.meta.clone());
            if let Err(err) = e2ee_timeout(backfill, "roster").await {
                eprintln!("share {id}: roster backfill for {hex}: {err}");
            }
        }
    }

    // One concurrent truth-check per entry, so budgets don't stack
    // (entries × budget). `Some(role)` = answered; `None` = keep fallbacks.
    let checks = futures_util::future::join_all(entries.iter().map(|e| async {
        let mid = member_id_from_hex(&e.meta.member_id)?;
        e2ee_timeout(node.query_role(id, mid), "member query")
            .await
            .ok()
    }))
    .await;
    let mut out = Vec::new();
    for (e, check) in entries.into_iter().zip(checks) {
        let Entry { meta, sidecar, .. } = e;
        let mut revoked = sidecar.as_ref().is_some_and(|s| s.revoked);
        let mut verified = false;
        let the_admin = standing.admin_hex.as_deref() == Some(meta.member_id.as_str());
        let mut role = match sidecar.as_ref().map(|s| s.role) {
            Some(EntryRole::Hoster) if the_admin => MemberRole::Admin,
            Some(EntryRole::Hoster) => MemberRole::CoAdmin,
            Some(EntryRole::Member(role)) => role,
            // Roster-only with no live answer below: least privilege, and
            // `verified: false` says the key layer hasn't confirmed it.
            None => MemberRole::Viewer,
        };
        if let Some(live) = check {
            verified = true;
            match live.and_then(|r| MemberRole::of(r, the_admin)) {
                Some(label) => {
                    revoked = false;
                    role = label;
                }
                None => revoked = true,
            }
        }
        out.push(MemberRow {
            member_id: meta.member_id,
            name: meta.name,
            role,
            invited_at: meta.invited_at,
            revoked,
            verified,
            invite: sidecar.filter(|_| !revoked).and_then(|s| s.invite),
        });
    }
    Ok(MembersListing {
        members: out,
        self_member_id: Some(standing.self_hex.clone()),
        self_role: MemberRole::of(Role::Admin, standing.the_admin),
    })
}

/// Heartbeat freshness window: two interval passes, so one missed pass
/// doesn't flip a member offline.
fn presence_window() -> chrono::Duration {
    chrono::Duration::from_std(share_sync::INTERVAL_SYNC_PERIOD * 2).expect("small duration")
}

/// Online iff `last_seen` is inside the window in the past, or no further than
/// the skew grace in the future. `last_seen` is member-self-reported: symmetric
/// bounds mark a live member with a fast clock offline and mask their reading,
/// unbounded future ones never expire at all.
/// ponytail: fixed grace; a clock more than an hour ahead still reads offline.
fn presence_online(now: chrono::DateTime<chrono::Utc>, last_seen: &str) -> bool {
    let skew_grace = chrono::Duration::hours(1);
    parse_time(last_seen).is_ok_and(|t| {
        let age = now - t;
        age < presence_window() && age > -skew_grace
    })
}

/// Every member's last heartbeat on an encrypted share.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/share/{id}/presence", verb = presence, run = presence)]
pub struct SharePresence {
    pub id: String,
}

async fn presence(host: Host, p: SharePresence) -> Result<PresenceListing, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir().to_path_buf();
    e2ee_side(&dir, id)?;
    let node = live_node(&share).await?;
    let roster = fetch_roster(&node, &dir, id).await;
    let list = e2ee_timeout(node.presence(id), "presence").await?;
    let now = chrono::Utc::now();
    let members = list
        .into_iter()
        .map(|p| {
            let online = presence_online(now, &p.last_seen);
            PresenceRow {
                name: roster
                    .iter()
                    .find(|m| m.member_id == p.member_id)
                    .and_then(|m| m.name.clone()),
                member_id: p.member_id,
                last_seen: p.last_seen,
                online,
                reading: if online { p.reading } else { None },
            }
        })
        .collect();
    Ok(PresenceListing {
        members,
        self_member_id: member_id_hex(&node.self_member_id().map_err(fetch_error)?),
    })
}

/// Show the paper being read to the members of its shares, or clear it.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/presence", verb = set_presence, mutates = Nothing, run = set_reading)]
#[schemars(extend("required" = ["reading"]))]
pub struct PresenceUpdate {
    /// `source_id` of the paper being read; `null` clears the indicator.
    #[arg(long)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub reading: Option<String>,
}

/// The opt-in "reading ..." indicator. Written only into e2ee docs that contain the paper,
/// so a read outside a share never leaks into it; reaches others on their next sync pass.
// It fires on every paper open and close: nudging on it would turn ordinary browsing into
// a full pass (every share dialed, every e2ee doc sealed) every ~3s.
// ponytail: presence still rides the interval pass, which is its whole SLA.
async fn set_reading(host: Host, p: PresenceUpdate) -> Result<OkReceipt, CoreError> {
    let share = host.state::<ShareState>()?;
    let dir = share.share_dir().to_path_buf();
    let node = live_node(&share).await?;
    let dirs = [e2ee_dir(&dir), e2ee_received_dir(&dir)];
    let ids = dirs.iter().flat_map(|d| doc_ids(d));
    // The opt-in is enforced here, not in the UI. A member who has opted out
    // clears the indicator instead of publishing one, whatever the caller sent.
    let want = p.reading.filter(|_| share_sync::reading_opt_in());
    for id in ids {
        let reading = match &want {
            None => None,
            Some(sid) => {
                let has = e2ee_timeout(node.e2ee_paper_ids(&id), "presence")
                    .await
                    .is_ok_and(|papers| papers.iter().any(|p| p == sid));
                has.then(|| sid.clone())
            }
        };
        // Same lock the sync pass takes: unserialized, a boot clear parked
        // inside beelay lands after this write and wipes it, and the UI effect
        // never re-fires. ponytail: this POST can queue behind a whole pass.
        let _lock = share.lock_writes(&id).await;
        match e2ee_timeout(node.touch_presence(&id, Some(reading)), "presence").await {
            // Claim only on a landed write: a failed one must leave the boot
            // clear owed, or a stale reading stays pinned for the process life.
            Ok(()) => share_sync::commit_presence_pass(&id),
            // A failed write leaves the doc holding the PREVIOUS reading. Put
            // the boot clear back on the debt so the next heartbeat wipes it,
            // instead of pinning "reading X" for the life of the process.
            Err(e) => {
                share_sync::forget_presence_pass(&id);
                eprintln!("share {id}: presence reading: {}", e);
            }
        }
    }
    Ok(OkReceipt { ok: true })
}

/// Change a member's role on an encrypted share.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/{id}/member/{mid}/role", verb = set_role, mutates = Share, run = set_member_role)]
pub struct ShareSetRole {
    pub id: String,
    pub mid: String,
    /// `editor`, `viewer` or `co-admin`.
    pub role: MemberRole,
}

/// Runs from any admin-tier device. The capability layer revokes + regrants (a downgrade
/// rotates the project key), so on the hosting device stored PDF blobs re-key + republish
/// afterwards. Admin-tier targets and the co-admin grant are THE ADMIN's alone; THE ADMIN
/// itself only changes role via `transfer_admin`.
async fn set_member_role(host: Host, p: ShareSetRole) -> Result<RoleChanged, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir().to_path_buf();
    e2ee_side(&dir, id)?;
    if p.role == MemberRole::Admin {
        return Err(CoreError::Conflict(
            "THE ADMIN role moves via POST /api/share/{id}/transfer_admin".into(),
        ));
    }
    let role = p.role.keyhive();
    let (member, canon_hex) = member_id(&p.mid, "member id")?;
    // Standing and target checks all run under the write lock: a concurrent
    // local transfer_admin must not leave a just-demoted device acting on a
    // stale THE-ADMIN snapshot.
    let (side, node, _lock) = open_e2ee(&share, id).await?;
    let roster = fetch_roster(&node, &dir, id).await;
    let standing = admin_standing(&node, side, id, &roster).await?;
    standing.require_admin_tier()?;
    if canon_hex == standing.self_hex {
        return Err(CoreError::Conflict("cannot change your own role".into()));
    }
    if standing.admin_hex.as_deref() == Some(canon_hex.as_str()) {
        return Err(CoreError::Conflict(
            "cannot change THE ADMIN's role; transfer the admin role first".into(),
        ));
    }
    if role == Role::Admin && !standing.the_admin {
        return Err(CoreError::Forbidden(
            "only THE ADMIN can promote a member to co-admin".into(),
        ));
    }
    // Live truth under the lock: after a concurrent revoke, set_role on a
    // member with no delegation is a fresh grant, silently re-admitting them.
    let current = e2ee_timeout(node.query_role(id, member), "member query").await?;
    let Some(current) = current else {
        return Err(CoreError::NotFound("member not found on this share".into()));
    };
    if current == Role::Admin && !standing.the_admin {
        return Err(CoreError::Forbidden(
            "only THE ADMIN can demote a co-admin".into(),
        ));
    }
    let label = standing.label_for(role, &canon_hex).expect("not a relay");
    let changed = RoleChanged {
        member_id: canon_hex.clone(),
        role: label,
    };
    if current == role {
        // Idempotent no-op: set_role would revoke + regrant (rotating the
        // project key) for no state change, and outside the caller's lineage
        // it would surface as a raw keyhive error instead of a clean 409.
        return Ok(changed);
    }
    // set_role revokes + regrants, which keyhive only lets causal ancestors do.
    if !lineage_allows(&roster, side, &standing.self_hex, &canon_hex) {
        return Err(seniority_err());
    }
    let mut list = load_members(&dir, id)?;
    // ShareError::LastReader surfaces as 409 via fetch_error.
    e2ee_timeout(node.set_role(id, member, role), "role change").await?;
    // A downgrade rotated the project key, so old-epoch blobs must re-key +
    // republish. The role change already happened, so a re-key failure must not
    // abort the request — the interval hoster leg retries (as in `invite`).
    // Only the hosting device holds the doc + PDFs; elsewhere the host's
    // interval leg (or its Re-key button) repairs blob epochs.
    if side == E2eeSide::Hosted {
        rekey_blobs(&host, &node, &dir, id, "role change").await?;
    }
    for m in list.iter_mut().filter(|m| m.member_id_hex == canon_hex) {
        m.role = EntryRole::Member(label);
        // The regrant behind set_role invalidates the stored invite string.
        m.invite = None;
    }
    if let Err(e) = save_members(&dir, id, &list) {
        eprintln!("share {id}: {e}");
    }
    // Push the rotation to the host now (received side), so the revoke+regrant
    // and any key rotation don't sit local-only until the interval sync.
    push_membership_change(&node, side, id, "role change").await;
    Ok(changed)
}

/// A request's member id, and the hex it is stored as.
fn member_id(hex: &str, what: &str) -> Result<(MemberId, String), CoreError> {
    let id = member_id_from_hex(hex)
        .ok_or_else(|| CoreError::Validation(format!("malformed {what}")))?;
    Ok((id, member_id_hex(&id)))
}

/// Shared admission for revoke/remove: parse the target, resolve standing, and
/// run the co-admin role matrix (self/THE-ADMIN/tier/seniority checks).
async fn revocation_checks(
    node: &ShareNode,
    side: E2eeSide,
    id: &str,
    hex: &str,
) -> Result<(MemberId, String, Vec<MemberMeta>, Option<Role>), CoreError> {
    let (mid, canon_hex) = member_id(hex, "member id")?;
    let roster = e2ee_timeout(node.member_meta(id), "roster")
        .await
        .unwrap_or_default();
    let standing = admin_standing(node, side, id, &roster).await?;
    standing.require_admin_tier()?;
    if canon_hex == standing.self_hex {
        return Err(CoreError::Conflict("cannot revoke yourself".into()));
    }
    if standing.admin_hex.as_deref() == Some(canon_hex.as_str()) {
        return Err(CoreError::Conflict(
            "cannot revoke THE ADMIN; transfer the admin role first".into(),
        ));
    }
    let target_role = e2ee_timeout(node.query_role(id, mid), "member query").await?;
    if target_role == Some(Role::Admin) && !standing.the_admin {
        return Err(CoreError::Forbidden(
            "only THE ADMIN can revoke a co-admin".into(),
        ));
    }
    if target_role.is_some() && !lineage_allows(&roster, side, &standing.self_hex, &canon_hex) {
        return Err(seniority_err());
    }
    Ok((mid, canon_hex, roster, target_role))
}

/// Push a received-side membership change (and its PCS rotation) to the host
/// now instead of waiting for the interval sync. Best-effort.
async fn push_membership_change(node: &ShareNode, side: E2eeSide, id: &str, what: &str) {
    if side == E2eeSide::Received {
        if let Err(e) = e2ee_timeout(node.sync_e2ee(id), what).await {
            eprintln!("share {id}: pushing {what} to host: {}", e);
        }
    }
}

/// Takes a revoked member off the synced roster, and off its mirror now so
/// `live_member_count` stops counting them.
async fn drop_from_roster(
    node: &ShareNode,
    side: E2eeSide,
    dir: &Path,
    id: &str,
    hex: &str,
    what: &str,
) {
    if let Err(e) = e2ee_timeout(node.remove_member_meta(id, hex), "roster").await {
        eprintln!("share {id}: roster removal for {hex}: {e}");
    }
    fetch_roster(node, dir, id).await;
    push_membership_change(node, side, id, what).await;
}

/// Revoke a member's access to an encrypted share.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/{id}/revoke", verb = revoke, mutates = Share, run = revoke_member)]
pub struct ShareRevoke {
    pub id: String,
    pub member_id: String,
}

/// The project key rotates; marks the sidecar entry and drops them from the synced roster.
/// Admin-tier op, from the hosting device or a co-admin's.
async fn revoke_member(host: Host, p: ShareRevoke) -> Result<RevokedReceipt, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir().to_path_buf();
    let (side, node, _lock) = open_e2ee(&share, id).await?;
    // The whole matrix runs under the write lock: a concurrent promotion or
    // admin transfer must not let a stale snapshot revoke an admin-tier
    // member (same window set_member_role re-checks under its lock).
    let (mid, canon_hex, _, target_role) = revocation_checks(&node, side, id, &p.member_id).await?;
    // query_role == None: keyhive already dropped them (a concurrent revoke
    // elsewhere); skip the revoke and just mark the rows, like remove_member.
    if target_role.is_some() {
        e2ee_timeout(node.revoke(id, mid), "revoke").await?;
    }
    // Access is already withdrawn: a sidecar that can't be read or saved is left as it is.
    let marked = load_members(&dir, id).and_then(|mut list| {
        for m in list.iter_mut().filter(|m| m.member_id_hex == canon_hex) {
            m.revoked = true;
            m.invite = None;
        }
        save_members(&dir, id, &list)
    });
    if let Err(e) = marked {
        eprintln!("share {id}: {e}");
    }
    drop_from_roster(&node, side, &dir, id, &canon_hex, "revoke").await;
    Ok(RevokedReceipt { revoked: true })
}

/// Hand the admin role to a co-admin.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/{id}/transfer_admin", verb = transfer_admin, mutates = Share, run = transfer_admin)]
pub struct ShareTransferAdmin {
    pub id: String,
    pub member_id: String,
}

/// One marker write in the doc: an automerge LWW register, so two concurrent transfers
/// still converge to exactly one THE ADMIN. The old admin keeps keyhive Admin and is a
/// co-admin from here on — powers travel with the marker, hosting stays where it is.
async fn transfer_admin(host: Host, p: ShareTransferAdmin) -> Result<AdminTransferred, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir().to_path_buf();
    e2ee_side(&dir, id)?;
    let (mid, canon_hex) = member_id(&p.member_id, "`member_id`")?;
    // Checked under the write lock, symmetric with revoke_member: a revoke
    // landing between check and marker write would crown a revoked member and
    // strand the admin tier.
    let (side, node, _lock) = open_e2ee(&share, id).await?;
    let roster = fetch_roster(&node, &dir, id).await;
    let standing = admin_standing(&node, side, id, &roster).await?;
    // Excluding self keeps THE ADMIN naming itself on the 409 below instead
    // of a pointless full re-seal through the idempotent branch.
    if standing.admin_hex.as_deref() == Some(canon_hex.as_str()) && canon_hex != standing.self_hex {
        // A prior transfer already moved the marker (its flush may have
        // failed): re-flush and report success — true idempotence. Admin-tier
        // only, so non-admins can't probe the marker through this route.
        standing.require_admin_tier()?;
        flush_admin_marker(&node, side, id).await?;
        return Ok(AdminTransferred {
            transferred: true,
            admin: canon_hex,
        });
    }
    if !standing.the_admin {
        return Err(CoreError::Forbidden(
            "only THE ADMIN can transfer the role".into(),
        ));
    }
    if canon_hex == standing.self_hex {
        return Err(CoreError::Conflict(
            "this device already holds THE ADMIN role".into(),
        ));
    }
    if e2ee_timeout(node.query_role(id, mid), "member query").await? != Some(Role::Admin) {
        return Err(CoreError::Conflict(
            "the transfer target must be a co-admin; promote them first".into(),
        ));
    }
    e2ee_timeout(node.set_admin_marker(id, &canon_hex), "admin transfer").await?;
    // A flush failure here leaves the transfer effective in memory; the retry
    // takes the marker-already-moved branch above and re-flushes.
    flush_admin_marker(&node, side, id).await?;
    Ok(AdminTransferred {
        transferred: true,
        admin: canon_hex,
    })
}

/// Make a moved admin marker durable + visible now, not on the next interval
/// pass: member side pushes a sync; the hosting side has no dial target, so
/// it re-seals (the one exposed op that flushes a hosted doc).
async fn flush_admin_marker(node: &ShareNode, side: E2eeSide, id: &str) -> Result<(), CoreError> {
    match side {
        E2eeSide::Received => e2ee_timeout(node.sync_e2ee(id), "admin transfer")
            .await
            .map(|_| ())?,
        E2eeSide::Hosted => e2ee_timeout(node.rekey_e2ee(id), "admin transfer").await?,
    }
    Ok(())
}

/// Re-encrypt a hosted share so every current member can read all of it.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/{id}/rekey", verb = rekey, mutates = Share, run = rekey)]
pub struct ShareRekey {
    pub id: String,
}

/// Re-encrypts the history under the current epoch, then republishes it (and re-keys its
/// PDF blobs).
///
/// Invites re-seal on their own; this repairs shares sealed before a member was
/// invited, which leaves them fetching commits they hold no key for
/// (keyhive #136) with no way out but this.
async fn rekey(host: Host, p: ShareRekey) -> Result<RekeyedReceipt, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir().to_path_buf();
    ensure_e2ee_hosted(&dir, id)?;
    let node = live_node(&share).await?;
    let _lock = share.lock_writes(id).await;
    ensure_e2ee_hosted(&dir, id)?;
    e2ee_timeout(node.rekey_e2ee(id), "re-key").await?;
    // Blobs are sealed per epoch too, so a doc-only re-key would leave every
    // shared PDF unreadable to the same members.
    let mut sp = linxiv_share::load(&e2ee_dir(&dir), id).map_err(fetch_error)?;
    if sp.papers.iter().any(|p| p.pdf_blob.is_some()) {
        share_sync::populate_pdf_blobs(&host, &node, &dir, &mut sp, true)
            .await
            .map_err(fetch_error)?;
    }
    e2ee_timeout(node.publish_secure(&sp), "secure publish").await?;
    println!(
        "share {id}: re-keyed and republished papers={} members={}",
        sp.papers.len(),
        live_member_count(&dir, id),
    );
    Ok(RekeyedReceipt {
        rekeyed: true,
        members: live_member_count(&dir, id),
    })
}

/// Revoke a member and drop them from the list.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/{id}/member/{mid}/remove", verb = remove_member, mutates = Share, run = remove_member)]
pub struct ShareRemoveMember {
    pub id: String,
    pub mid: String,
}

/// Drops the sidecar row and roster entry entirely, so a re-invite of the same device starts
/// clean (a revoked row keeps its stale role and dead invite string). Revoking is what
/// withdraws the capability; the rows are bookkeeping. Already-revoked members skip to the
/// row delete. Same admin-tier matrix as `revoke_member`.
async fn remove_member(host: Host, p: ShareRemoveMember) -> Result<RemovedReceipt, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let dir = share.share_dir().to_path_buf();
    let (side, node, _lock) = open_e2ee(&share, id).await?;
    // Under the write lock, like revoke_member: the tier/seniority matrix
    // must see any concurrent promotion, not a pre-lock snapshot.
    let (member, canon_hex, roster, target_role) =
        revocation_checks(&node, side, id, &p.mid).await?;
    let mut list = load_members(&dir, id)?;
    let known = list.iter().any(|m| m.member_id_hex == canon_hex)
        || roster.iter().any(|m| m.member_id == canon_hex)
        || target_role.is_some();
    if !known {
        return Err(CoreError::NotFound("member not found on this share".into()));
    }
    // target_role == None: keyhive already dropped them; just clear the rows.
    // (Queried by revocation_checks under this same lock.)
    if target_role.is_some() {
        e2ee_timeout(node.revoke(id, member), "revoke").await?;
    }
    list.retain(|m| m.member_id_hex != canon_hex);
    save_members(&dir, id, &list)?;
    drop_from_roster(&node, side, &dir, id, &canon_hex, "remove").await;
    Ok(RemovedReceipt {
        removed: true,
        member_id: canon_hex,
    })
}

/// Download the PDF a received share carries for a paper.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/share/{id}/pdf", verb = pdf, mutates = Share, run = shared_pdf)]
pub struct SharePdf {
    pub id: String,
    pub source_id: String,
}

/// Fetches + decrypts the blob into the managed PDF dir, under the same `pdf_save_limit_mb`
/// total-storage cap the downloader/import paths enforce.
async fn shared_pdf(host: Host, p: SharePdf) -> Result<SharedPdfSaved, CoreError> {
    let (share, id) = (host.state::<ShareState>()?, &p.id);
    let source_id = p.source_id;
    let sp = linxiv_share::load(&e2ee_received_dir(share.share_dir()), id)?;
    let paper = sp
        .papers
        .iter()
        .find(|p| p.source_id == source_id)
        .ok_or_else(|| CoreError::NotFound(format!("paper {source_id:?} not in share")))?;
    let ticket = paper
        .pdf_blob
        .clone()
        .ok_or_else(|| CoreError::NotFound("no PDF shared for this paper".into()))?;
    let version = paper.version;
    let pdf_dir = host.pdf_dir.clone();
    let dest = pdf_dir.join(pdf_on_disk_name(&source_id, version));
    // The paper row only exists once the share has been imported; the
    // crash-recovery re-register below needs it too.
    let row_exists = host
        .db
        .with(|c| {
            paper_svc::get(
                c,
                &paper_svc::PaperRef::Source {
                    source_id: source_id.clone(),
                    version: Some(version),
                },
            )
        })?
        .is_some();
    if !row_exists {
        return Err(CoreError::Conflict(
            "import the share before downloading PDFs".into(),
        ));
    }
    let saved = SharedPdfSaved {
        source_id,
        version,
        path: dest.to_string_lossy().into_owned(),
    };
    let mark = |c: &mut _| paper_svc::mark_pdf_saved(c, &saved.source_id, &saved.path, version);
    if dest.is_file() {
        // Re-registers a file left by a crash between rename and mark.
        host.db.with(mark)?;
        return Ok(saved);
    }
    let node = live_node(&share).await?;
    // Remaining pdf quota caps the transport fetch (413 past it).
    let max = config::UserSettings::load()?.pdf_save_limit_bytes();
    let remaining = max.saturating_sub(files::pdf_storage_bytes(&pdf_dir));
    let read = node.read_pdf_blob(id, &ticket, remaining);
    let bytes = timed(SHARE_NET_TIMEOUT * 2, read, "shared PDF fetch").await?;
    let _lock = share.lock_writes(id).await;
    let mut wrote = false;
    if !dest.is_file() {
        paper_import::check_pdf_storage_quota(&pdf_dir, bytes.len(), max)?;
        files::replace(&dest, &bytes)
            .map_err(|e| CoreError::Internal(format!("could not save shared PDF: {e}")))?;
        files::note_pdf_written(&dest, bytes.len() as u64);
        wrote = true;
    }
    if let Err(e) = host.db.with(mark) {
        // Only clean up a file this request wrote, not one a concurrent request saved.
        if wrote {
            files::remove_pdf_counted(&dest);
        }
        return Err(CoreError::Internal(e.to_string()));
    }
    Ok(saved)
}

/// Serve a `/api/share/live` request through the hand-written live dispatcher.
///
/// The caller is [`crate::route::reply`], this process's own app instance, and
/// the [`ShareState`] it reaches comes from that instance's host — a Remote
/// Query peer's host carries none, so live docs never answer off-device.
pub(crate) async fn dispatch_live(
    host: linxiv_core::op::Host,
    req: crate::route::ApiRequest,
) -> Result<serde_json::Value, crate::route::ApiError> {
    use crate::route::ApiError;
    let share = host.state::<ShareState>().map_err(ApiError::from)?;
    let res = super::live::dispatch_request(&host, &share, &req).await;
    if res.is_ok() && req.method != "GET" {
        crate::share_sync::nudge();
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::testutil::{self, state};
    use crate::route::{split_segments, ApiError};
    use linxiv_core::op::Host;
    use linxiv_core::op::{self, Mutates};
    use linxiv_core::service::db_admin::Db;
    use serde_json::{json, Value};

    use chrono::NaiveDate;
    use linxiv_core::models::{PaperMetadata, ProjectIn};
    use linxiv_core::storage::query::DbCommand;

    /// A fast clock stays online (its reading would otherwise be masked), a far
    /// future one does not (it would never expire), and the past window holds.
    #[test]
    fn presence_online_tolerates_clock_skew_but_not_forever() {
        let now = chrono::Utc::now();
        let at = |d: chrono::Duration| (now + d).to_rfc3339();
        assert!(presence_online(now, &at(chrono::Duration::minutes(15))));
        assert!(!presence_online(now, &at(chrono::Duration::hours(2))));
        assert!(presence_online(now, &at(-chrono::Duration::minutes(7))));
        assert!(!presence_online(now, &at(-chrono::Duration::minutes(30))));
        assert!(!presence_online(now, "not a timestamp"));
    }

    /// Presence POSTs fire on every paper open/close: they must not drive a
    /// sync pass. Every other share mutation forces one.
    #[test]
    fn presence_post_does_not_nudge_sync() {
        let mutates = |method, path: &str| {
            let segs = split_segments(path);
            let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
            op::find(method, &segs).unwrap().op.mutates
        };
        assert_eq!(mutates("POST", "/api/share/presence"), Mutates::Nothing);
        assert_eq!(mutates("POST", "api/share/presence/"), Mutates::Nothing);
        let segs = ["api", "share", "presence"];
        let post = |body| {
            op::find("POST", &segs)
                .unwrap()
                .job(&segs, "", body)
                .map(|_| ())
        };
        let clear = json!({ "reading": null });
        assert!(post(Some(&clear)).is_ok());
        assert_eq!(post(None).unwrap_err().http_status(), 422);
        for op in op::OPS.iter().filter(|o| o.path.starts_with("/api/share/")) {
            let want = match op.method {
                _ if op.path == "/api/share/presence" => Mutates::Nothing,
                "GET" => Mutates::Nothing,
                _ => Mutates::Share,
            };
            assert_eq!(op.mutates, want, "{op:?}");
        }
    }
    /// A share op that claimed a core op's name would hide it, or be hidden.
    #[test]
    fn ops_never_share_a_route_cli_leaf_or_tool() {
        assert_eq!(op::claimed_twice(), None);
    }

    /// Every route the hand-written dispatcher had reaches its op, also where an id
    /// is one of the fixed words beside ids.
    #[test]
    fn every_share_route_reaches_its_op() {
        let old = [
            ("POST", "project/3/ticket", "ticket"),
            ("POST", "join", "join"),
            ("POST", "project/3/publish", "publish"),
            ("POST", "s-1/unpublish", "unpublish"),
            ("POST", "received/s-1/import", "import"),
            ("POST", "received/s-1/leave", "leave"),
            ("POST", "received/s-1/unlink", "unlink"),
            ("POST", "s-1/sync", "sync"),
            ("PUT", "s-1/settings", "set_settings"),
            ("POST", "s-1/settings", "set_settings"),
            ("GET", "member_code", "member_code"),
            ("POST", "relay/reconnect", "reconnect"),
            ("GET", "received", "list_received"),
            ("POST", "project/3/publish_secure", "publish_secure"),
            ("POST", "s-1/invite", "invite"),
            ("GET", "s-1/members", "members"),
            ("GET", "s-1/presence", "presence"),
            ("POST", "presence", "set_presence"),
            ("POST", "s-1/member/ab/role", "set_role"),
            ("POST", "s-1/revoke", "revoke"),
            ("POST", "s-1/transfer_admin", "transfer_admin"),
            ("POST", "s-1/member/ab/remove", "remove_member"),
            ("POST", "s-1/rekey", "rekey"),
            ("POST", "s-1/pdf", "pdf"),
            ("GET", "projects", "list"),
            ("GET", "received/s-1", "get"),
            ("GET", "s-1/settings", "settings"),
        ];
        let words = [
            "member_code",
            "received",
            "projects",
            "project",
            "relay",
            "presence",
            "join",
            "settings",
        ];
        for (method, path, verb) in old {
            let mut paths = vec![path.to_string()];
            if path.contains("s-1") {
                paths.extend(words.map(|word| path.replace("s-1", word)));
            }
            for path in paths {
                let verb = match (method, &*path) {
                    // Both `received/{id}` and an op on a share named `received`: the
                    // former, as before for settings (members and presence took the latter).
                    ("GET", "received/settings" | "received/members" | "received/presence") => {
                        "get"
                    }
                    _ => verb,
                };
                let segs = split_segments(&format!("/api/share/{path}"));
                let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
                let found = op::find(method, &segs).unwrap().op;
                assert_eq!(found.mcp, format!("share_{verb}"), "{method} {path}");
            }
        }
    }
    use linxiv_core::service::{
        annotation as annotation_svc, note as note_svc, paper as paper_svc,
    };
    use linxiv_core::storage;

    // Seed a canonical in-memory DB via the real service WRITE APIs. Returns
    // (Host, project_id).
    fn seeded_state() -> (Host, i64) {
        let mut conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();

        let pin = |sid: &str, title: &str, authors: &[&str], tags: &[&str]| PaperMetadata {
            category: Some("cs.LG".into()),
            tags: Some(tags.iter().map(|s| s.to_string()).collect()),
            source: Some("arxiv".into()),
            ..PaperMetadata::new(
                sid,
                title,
                authors.iter().map(|s| s.to_string()).collect(),
                NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
                format!("summary of {title}"),
            )
        };
        paper_svc::save_paper_metadata(
            &mut conn,
            &pin("arxiv:1", "First", &["Alice"], &["ml"]),
            None,
        )
        .unwrap();
        paper_svc::save_paper_metadata(
            &mut conn,
            &pin("arxiv:2", "Second", &["Bob"], &["cv"]),
            None,
        )
        .unwrap();
        let fk1 = paper_svc::ensure_paper_root(&mut conn, "arxiv:1").unwrap();
        let fk2 = paper_svc::ensure_paper_root(&mut conn, "arxiv:2").unwrap();

        let project_id = project_svc::create(
            &mut conn,
            &ProjectIn {
                name: "My Project".into(),
                description: "a project".into(),
                color: Some(0x00ff00),
                tags: vec!["RL".into(), "Robotics".into()],
                now: Default::default(),
            },
        )
        .unwrap();
        storage::queries::project::add_papers(&conn, project_id, &[fk1, fk2]).unwrap();

        let state = Host::new(Db::held(conn), std::env::temp_dir(), std::env::temp_dir());
        (state, project_id)
    }

    /// One share request, through the door the app uses.
    async fn call(
        state: &Host,
        share: &Arc<ShareState>,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, ApiError> {
        testutil::req(&state.clone().with(share.clone()), method, path, body).await
    }

    /// Wire-shape pin: optional tail keys keep legacy order and vanish when unset.
    #[test]
    fn summary_row_wire_shape() {
        let hosted = SummaryRow {
            share_id: "s-1".into(),
            name: "P".into(),
            description: Some("d".into()),
            paper_count: 2,
            note_count: 1,
            tag_count: 3,
            synced_at: None,
            paused: false,
            project_fk: Some(7),
            e2ee: Some(true),
            member_count: Some(1),
            pending: None,
            role: None,
        };
        assert_eq!(
            serde_json::to_string(&hosted).unwrap(),
            r#"{"share_id":"s-1","name":"P","description":"d","paper_count":2,"note_count":1,"tag_count":3,"synced_at":null,"paused":false,"project_fk":7,"e2ee":true,"member_count":1}"#
        );
        let pending = SummaryRow {
            share_id: "s-2".into(),
            name: String::new(),
            description: None,
            paper_count: 0,
            note_count: 0,
            tag_count: 0,
            synced_at: None,
            paused: true,
            project_fk: None,
            e2ee: Some(true),
            member_count: None,
            pending: Some(true),
            role: Some(MemberRole::Viewer),
        };
        assert_eq!(
            serde_json::to_string(&pending).unwrap(),
            r#"{"share_id":"s-2","name":"","paper_count":0,"note_count":0,"tag_count":0,"synced_at":null,"paused":true,"project_fk":null,"e2ee":true,"pending":true,"role":"viewer"}"#
        );
    }

    #[tokio::test]
    async fn list_publish_list_envelopes() {
        let (state, pid) = seeded_state();
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));

        // Empty before any publish.
        assert_eq!(
            call(&state, &share, "GET", "/api/share/projects", None)
                .await
                .unwrap(),
            json!({ "shared_projects": [] })
        );

        // Publish (async arm; nodeless state skips the registry refresh) returns
        // the persisted uuid share_id.
        let resp = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/project/{}/publish", pid),
            None,
        )
        .await
        .unwrap();
        let share_id = resp["share_id"].as_str().unwrap().to_string();
        assert_eq!(share_id.len(), 36, "uuid v4 share_id");

        // The summary now lists the published project with sync status fields.
        let listed = call(&state, &share, "GET", "/api/share/projects", None)
            .await
            .unwrap();
        let entry = &listed["shared_projects"][0];
        assert_eq!(entry["share_id"], json!(share_id));
        assert_eq!(entry["name"], json!("My Project"));
        assert_eq!(entry["paper_count"], json!(2));
        assert_eq!(entry["note_count"], json!(0));
        assert_eq!(entry["tag_count"], json!(2));
        assert_eq!(entry["paused"], json!(false));
        assert!(
            entry["synced_at"].as_str().is_some(),
            "doc mtime as ISO8601"
        );
        assert!(
            entry.get("project_fk").is_some(),
            "project_fk field present"
        );
    }

    #[tokio::test]
    async fn publish_missing_project_is_404() {
        let (state, _pid) = seeded_state();
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));

        let err = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/project/{}/publish", "9999"),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);
    }

    /// A placeholder mirror from an offline join holds an empty doc that never
    /// hydrates; it must still list, flagged pending, or the join is invisible.
    #[tokio::test]
    async fn pending_mirror_is_listed() {
        let (state, _pid) = seeded_state();
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));
        let id = "11111111-2222-4333-8444-555555555555";
        let rec = e2ee_received_dir(dir.path());
        std::fs::create_dir_all(&rec).unwrap();
        std::fs::write(doc_path(&rec, id), automerge::AutoCommit::new().save()).unwrap();

        let listed = call(&state, &share, "GET", "/api/share/received", None)
            .await
            .unwrap();
        let entries = listed["received"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "pending mirror must surface");
        assert_eq!(entries[0]["share_id"], json!(id));
        assert_eq!(entries[0]["pending"], json!(true));
        assert_eq!(entries[0]["synced_at"], Value::Null);
    }

    // Needs one bound endpoint for its own loopback addr; relays/discovery are off
    // (bind_offline), so it never contacts an external host. Gated like the
    // crate's network tests: multi-thread runtime, no n0 relay.
    #[tokio::test(flavor = "multi_thread")]
    async fn ticket_route_mints_parseable_ticket() {
        let (state, pid) = seeded_state();
        let dir = tempfile::tempdir().unwrap();
        let node = ShareNode::bind_offline(dir.path(), &dir.path().join("p2p"))
            .await
            .unwrap();
        let share = Arc::new(ShareState::with_node(dir.path(), node));

        let resp = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/project/{}/ticket", pid),
            None,
        )
        .await
        .unwrap();
        let encoded = resp.get("ticket").and_then(Value::as_str).unwrap();
        // The minted ticket round-trips through the pasteable encoding.
        let parsed: ShareTicket = encoded.parse().unwrap();
        assert_eq!(parsed.to_string(), encoded);

        share.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn join_rejects_bad_ticket_with_400() {
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));

        let body = json!({ "ticket": "not-a-valid-ticket" });
        let err = call(
            &state(),
            &share,
            "POST",
            "/api/share/join",
            Some(body.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 400);
    }

    // ── W3: import / sync / settings / leave / unpublish ────────────────────

    const ANCHOR: &str = r##"{"v":1,"version":1,"page":1,"color":"#ffd400","quote":"q","rects":[{"x":0,"y":0,"w":0.5,"h":0.1}]}"##;

    const SID: &str = "33333333-3333-4333-8333-333333333333";

    // A remote doc as a reader would have mirrored it after join.
    fn remote_shared(share_id: &str, note_body: &str) -> linxiv_share::SharedProject {
        linxiv_share::SharedProject {
            share_id: share_id.into(),
            name: "Shared P".into(),
            description: "from remote".into(),
            color: Some(0x123456),
            tags: vec!["RL".into()],
            papers: vec![linxiv_share::SharedPaper {
                source_id: "arxiv:9".into(),
                version: 1,
                published: None,
                title: "Remote Paper".into(),
                summary: "s".into(),
                authors: vec!["Zed".into()],
                tags: vec!["remote-tag".into()],
                pdf_blob: None,
                author_orcids: vec![],
            }],
            notes: vec![linxiv_share::SharedNote {
                uuid: "11111111-1111-4111-8111-111111111111".into(),
                paper_source_id: Some("arxiv:9".into()),
                title: "remote note".into(),
                body: note_body.into(),
                created_at: None,
                updated_at: None,
            }],
            annotations: vec![linxiv_share::SharedAnnotation {
                uuid: "22222222-2222-4222-8222-222222222222".into(),
                paper_source_id: "arxiv:9".into(),
                anchor: ANCHOR.into(),
                comment: "remote highlight".into(),
                created_at: None,
                updated_at: None,
            }],
        }
    }

    #[test]
    fn import_creates_project_papers_notes_tags_canonically() {
        let state = state();
        let dir = tempfile::tempdir().unwrap();
        save(
            &received_dir(dir.path()),
            &remote_shared(SID, "remote body"),
        )
        .unwrap();

        let fk = share_sync::import_received(&state, dir.path(), SID).unwrap();

        state.db.with(|c| {
            assert_eq!(project_svc::find_by_share_id(c, SID).unwrap(), Some(fk));
            let p = project_svc::get(c, fk).unwrap().unwrap();
            assert_eq!(p.name, "Shared P");
            assert_eq!(p.project_tags, vec!["RL".to_string()]);
            assert_eq!(p.source_fks.len(), 1, "paper linked to project");

            let paper = paper_svc::get(c, &paper_svc::PaperRef::source("arxiv:9".into()))
                .unwrap()
                .expect("paper row created");
            assert_eq!(paper.title, "Remote Paper");
            assert_eq!(paper.tags, vec!["remote-tag".to_string()]);

            let notes = note_svc::NoteList {
                source_id: None,
                project_id: Some(fk),
            }
            .rows(c)
            .unwrap();
            assert_eq!(notes.len(), 1);
            assert_eq!(notes[0].content, "remote body");

            let anns = annotation_svc::AnnotationList {
                source_id: None,
                project_id: Some(fk),
            }
            .rows(c)
            .unwrap();
            assert_eq!(anns.len(), 1);
            assert_eq!(anns[0].comment, "remote highlight");
        });
    }

    #[test]
    fn reimport_updates_changed_note_without_duplicating() {
        let state = state();
        let dir = tempfile::tempdir().unwrap();
        let rec = received_dir(dir.path());
        save(&rec, &remote_shared(SID, "v1 body")).unwrap();
        let fk = share_sync::import_received(&state, dir.path(), SID).unwrap();

        // Remote edit arrives: same uuid, new body.
        save(&rec, &remote_shared(SID, "v2 body")).unwrap();
        let fk2 = share_sync::import_received(&state, dir.path(), SID).unwrap();
        assert_eq!(fk, fk2, "re-import links the same project");

        state.db.with(|c| {
            let notes = note_svc::NoteList {
                source_id: None,
                project_id: Some(fk),
            }
            .rows(c)
            .unwrap();
            assert_eq!(notes.len(), 1, "matched by uuid, not duplicated");
            assert_eq!(notes[0].content, "v2 body");
            let p = project_svc::get(c, fk).unwrap().unwrap();
            assert_eq!(p.source_fks.len(), 1, "paper not re-linked twice");
        });
    }

    #[tokio::test]
    async fn unlink_clears_link_keeps_project_and_mirror() {
        let state = state();
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));
        save(&received_dir(dir.path()), &remote_shared(SID, "b")).unwrap();
        let fk = share_sync::import_received(&state, dir.path(), SID).unwrap();

        let v = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/received/{}/unlink", SID),
            None,
        )
        .await
        .unwrap();

        assert_eq!(v["unlinked"], json!(true));
        state.db.with(|c| {
            assert_eq!(project_svc::find_by_share_id(c, SID).unwrap(), None);
            // The project itself survives the unlink.
            assert!(project_svc::get(c, fk,).unwrap().is_some());
        });
        assert!(doc_path(&received_dir(dir.path()), SID).exists());
        // Idempotent: a second unlink reports no link; unknown id → 404.
        let v = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/received/{}/unlink", SID),
            None,
        )
        .await
        .unwrap();
        assert_eq!(v["unlinked"], json!(false));
        assert_eq!(
            call(
                &state,
                &share,
                "POST",
                &format!(
                    "/api/share/received/{}/unlink",
                    "44444444-4444-4444-8444-444444444444"
                ),
                None
            )
            .await
            .unwrap_err()
            .status,
            404
        );
    }

    #[tokio::test]
    async fn unlink_refuses_hoster_share() {
        // A hosted doc lives at the share-dir root, not under received/ —
        // unlink must 404 and leave the publish-identity link intact.
        let mut conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        let fk = project_svc::create(
            &mut conn,
            &linxiv_core::models::ProjectIn {
                name: "Hosted".into(),
                description: String::new(),
                color: None,
                tags: vec![],
                now: Default::default(),
            },
        )
        .unwrap();
        project_svc::adopt_share_id(&conn, fk, SID).unwrap();
        let state = Host::new(Db::held(conn), std::env::temp_dir(), std::env::temp_dir());
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));
        save(dir.path(), &remote_shared(SID, "b")).unwrap();

        assert_eq!(
            call(
                &state,
                &share,
                "POST",
                &format!("/api/share/received/{}/unlink", SID),
                None
            )
            .await
            .unwrap_err()
            .status,
            404
        );
        state.db.with(|c| {
            assert_eq!(project_svc::find_by_share_id(c, SID).unwrap(), Some(fk));
        });
    }

    #[tokio::test]
    async fn leave_removes_mirror_ticket_and_settings() {
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));
        save(&received_dir(dir.path()), &remote_shared("s-1", "b")).unwrap();
        std::fs::write(share_sync::ticket_path(dir.path(), "s-1"), "tkt").unwrap();
        share_sync::save_settings(dir.path(), "s-1", &share_sync::ShareSettings::default())
            .unwrap();

        call(
            &state(),
            &share,
            "POST",
            &format!("/api/share/received/{}/leave", "s-1"),
            None,
        )
        .await
        .unwrap();

        assert!(!doc_path(&received_dir(dir.path()), "s-1").exists());
        assert!(!share_sync::ticket_path(dir.path(), "s-1").exists());
        assert!(!share_sync::settings_path(dir.path(), "s-1").exists());
        // Second leave: mirror is gone → 404.
        assert_eq!(
            call(
                &testutil::state(),
                &share,
                "POST",
                &format!("/api/share/received/{}/leave", "s-1"),
                None
            )
            .await
            .unwrap_err()
            .status,
            404
        );
    }

    #[tokio::test]
    async fn settings_roundtrip_and_validation() {
        let state = state();
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));
        save(&received_dir(dir.path()), &remote_shared("s-1", "b")).unwrap();

        // Defaults before any write.
        assert_eq!(
            call(&state, &share, "GET", "/api/share/s-1/settings", None)
                .await
                .unwrap(),
            json!({ "paused": false, "direction": "two_way" })
        );

        let body = json!({ "paused": true, "direction": "shared_to_local" });
        call(
            &testutil::state(),
            &share,
            "PUT",
            &format!("/api/share/{}/settings", "s-1"),
            Some(body.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            call(&state, &share, "GET", "/api/share/s-1/settings", None)
                .await
                .unwrap(),
            json!({ "paused": true, "direction": "shared_to_local" })
        );

        let bad = json!({ "direction": "upstream" });
        let err = call(
            &testutil::state(),
            &share,
            "PUT",
            &format!("/api/share/{}/settings", "s-1"),
            Some(bad.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 422);
    }

    // Route-level revocation: unpublish parks the doc file, so a held ticket's
    // fetch is refused (existence-based access check) — offline loopback only.
    #[tokio::test(flavor = "multi_thread")]
    async fn unpublish_then_fetch_is_not_found() {
        let (state, pid) = seeded_state();
        let a_dir = tempfile::tempdir().unwrap();
        let node = ShareNode::bind_offline(a_dir.path(), &a_dir.path().join("p2p"))
            .await
            .unwrap();
        let share = Arc::new(ShareState::with_node(a_dir.path(), node));

        let resp = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/project/{}/ticket", pid),
            None,
        )
        .await
        .unwrap();
        let parsed: ShareTicket = resp["ticket"].as_str().unwrap().parse().unwrap();
        let share_id = resp["share_id"].as_str().unwrap().to_string();

        let resp = call(
            &testutil::state(),
            &share,
            "POST",
            &format!("/api/share/{}/unpublish", share_id),
            None,
        )
        .await
        .unwrap();
        assert_eq!(resp["unpublished"], json!(true));
        // Unpublishing twice is a 404 (doc already gone).
        assert_eq!(
            call(
                &testutil::state(),
                &share,
                "POST",
                &format!("/api/share/{}/unpublish", share_id),
                None
            )
            .await
            .unwrap_err()
            .status,
            404
        );

        let b_dir = tempfile::tempdir().unwrap();
        let b = ShareNode::bind_offline(b_dir.path(), &b_dir.path().join("p2p"))
            .await
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            b.fetch(&parsed, b_dir.path()),
        )
        .await
        .expect("loopback fetch should not hang");
        assert!(
            matches!(result, Err(ShareError::NotFound(_))),
            "unpublished share must refuse fetch, got {result:?}"
        );

        b.shutdown().await.unwrap();
        share.shutdown().await.unwrap();
    }

    // ── W4: e2ee arms ────────────────────────────────────────────────────────

    // Keyhive/BeeKEM ops are slow in debug builds; generous per-op budget.
    async fn slow<T>(fut: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(60), fut)
            .await
            .expect("e2ee op should not hang on loopback")
    }

    #[test]
    fn unreadable_members_sidecar_is_an_error_and_counts_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_members(dir.path(), "s-1").unwrap().is_empty());
        std::fs::create_dir_all(dir.path().join("members")).unwrap();
        let unknown_role = br#"[{"member_id_hex":"aa","role":"auditor","invited_at":""}]"#;
        for bytes in [&b"{ not json"[..], unknown_role] {
            std::fs::write(members_path(dir.path(), "s-1"), bytes).unwrap();
            let err = load_members(dir.path(), "s-1").unwrap_err().to_string();
            assert!(err.contains("s-1.json"), "{err}");
            assert_eq!(live_member_count(dir.path(), "s-1"), 0);
        }
    }

    #[tokio::test]
    async fn join_garbage_is_400_with_both_parse_errors() {
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));
        let err = call(
            &state(),
            &share,
            "POST",
            "/api/share/join",
            Some(json!({ "ticket": "garbage" })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 400);
        assert!(
            err.detail.contains("not a share ticket or invite"),
            "{}",
            err.detail
        );
    }

    // Role-route input validation, cheap (no node, store-only state).
    #[tokio::test]
    async fn set_member_role_validates_before_network() {
        let state = state();
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));
        let viewer = json!({ "role": "viewer" });

        // Not an e2ee share on this device → 404.
        let err = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/{}/member/{}/role", SID, "ab"),
            Some(viewer.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);

        save(&e2ee_dir(dir.path()), &remote_shared(SID, "b")).unwrap();
        // THE ADMIN never moves through the role route — transfer only.
        let err = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/{}/member/{}/role", SID, "ab"),
            Some(json!({ "role": "admin" })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 409);
        assert!(err.detail.contains("transfer_admin"), "{}", err.detail);
        // Unknown / unsupported role words → 422.
        for word in ["owner", "hoster", "relay"] {
            let err = call(
                &state,
                &share,
                "POST",
                &format!("/api/share/{}/member/{}/role", SID, "ab"),
                Some(json!({ "role": word })),
            )
            .await
            .unwrap_err();
            assert_eq!(err.status, 422, "role {word:?}");
        }
        // Malformed member id → 422.
        let err = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/{}/member/{}/role", SID, "zz"),
            Some(viewer.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 422);
        // Any real change (co-admin promotion included) needs the live key
        // layer — membership truth is keyhive, not the sidecar → 503 here.
        let hex = "aa".repeat(32);
        for role in ["viewer", "co-admin"] {
            let err = call(
                &state,
                &share,
                "POST",
                &format!("/api/share/{}/member/{}/role", SID, hex),
                Some(json!({ "role": role })),
            )
            .await
            .unwrap_err();
            assert_eq!(err.status, 503, "role {role:?}");
        }
        // Received-side e2ee docs take the same route (co-admin devices manage
        // members too): validation reaches the node requirement, not a 404.
        let dir2 = tempfile::tempdir().unwrap();
        let share2 = Arc::new(ShareState::new(dir2.path()));
        save(&e2ee_received_dir(dir2.path()), &remote_shared(SID, "b")).unwrap();
        let err = call(
            &state,
            &share2,
            "POST",
            &format!("/api/share/{}/member/{}/role", SID, hex),
            Some(viewer.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 503);
    }

    // Transfer-route input validation, cheap (no node, store-only state).
    #[tokio::test]
    async fn transfer_admin_validates_before_network() {
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));

        let body = json!({ "member_id": "aa".repeat(32) });
        // Not an e2ee share on this device → 404.
        let err = call(
            &state(),
            &share,
            "POST",
            &format!("/api/share/{}/transfer_admin", SID),
            Some(body.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);

        save(&e2ee_dir(dir.path()), &remote_shared(SID, "b")).unwrap();
        // Missing / malformed member id → 422.
        let err = call(
            &state(),
            &share,
            "POST",
            &format!("/api/share/{}/transfer_admin", SID),
            Some(json!({})),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 422);
        let err = call(
            &state(),
            &share,
            "POST",
            &format!("/api/share/{}/transfer_admin", SID),
            Some(json!({ "member_id": "zz" })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 422);
        // The marker lives in the live doc → 503 on a store-only state.
        let err = call(
            &state(),
            &share,
            "POST",
            &format!("/api/share/{}/transfer_admin", SID),
            Some(body.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 503);
    }

    /// Wire pins: members-listing self fields vanish on the legacy path and
    /// append after `members`; the transfer receipt shape.
    #[test]
    fn members_listing_and_transfer_wire_shapes() {
        let legacy = MembersListing {
            members: vec![],
            self_member_id: None,
            self_role: None,
        };
        assert_eq!(serde_json::to_string(&legacy).unwrap(), r#"{"members":[]}"#);
        let live = MembersListing {
            members: vec![],
            self_member_id: Some("aa".into()),
            self_role: Some(MemberRole::CoAdmin),
        };
        assert_eq!(
            serde_json::to_string(&live).unwrap(),
            r#"{"members":[],"self_member_id":"aa","self_role":"co-admin"}"#
        );
        let receipt = AdminTransferred {
            transferred: true,
            admin: "bb".into(),
        };
        assert_eq!(
            serde_json::to_string(&receipt).unwrap(),
            r#"{"transferred":true,"admin":"bb"}"#
        );
    }

    #[tokio::test]
    async fn shared_pdf_without_blob_is_404() {
        let state = state();
        let dir = tempfile::tempdir().unwrap();
        let share = Arc::new(ShareState::new(dir.path()));
        save(&e2ee_received_dir(dir.path()), &remote_shared(SID, "b")).unwrap();

        let body = json!({ "source_id": "arxiv:9" });
        let err = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/{}/pdf", SID),
            Some(body.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);
        assert!(err.detail.contains("no PDF"), "{}", err.detail);

        let body = json!({ "source_id": "nope" });
        let err = call(
            &state,
            &share,
            "POST",
            &format!("/api/share/{}/pdf", SID),
            Some(body.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 404);
    }

    // Full e2ee arm flow over loopback: publish_secure (storing the PDF blob),
    // invite, join-by-invite through the shared join arm, members truth-check,
    // shared_pdf save on the reader, revoke.
    #[tokio::test(flavor = "multi_thread")]
    async fn e2ee_arms_roundtrip_over_loopback() {
        let a_dir = tempfile::tempdir().unwrap();
        let b_dir = tempfile::tempdir().unwrap();
        let a_pdf = tempfile::tempdir().unwrap();
        let b_pdf = tempfile::tempdir().unwrap();

        // A's canonical project: one paper whose managed PDF is on disk.
        let mut conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        let pid = linxiv_share::import_shared_project(&mut conn, &remote_shared(SID, "b")).unwrap();
        let state_a = Host::new(
            Db::held(conn),
            a_pdf.path().to_path_buf(),
            std::env::temp_dir(),
        );
        let pdf_bytes = b"%PDF-1.7 shared".to_vec();
        std::fs::write(
            a_pdf.path().join(pdf_on_disk_name("arxiv:9", 1)),
            &pdf_bytes,
        )
        .unwrap();
        let mut conn_b = storage::open_in_memory().unwrap();
        storage::init_db(&conn_b).unwrap();
        // B's row for the shared paper, as `join` + import would leave it, so the
        // download gate in `shared_pdf` finds it.
        linxiv_share::import_shared_project(&mut conn_b, &remote_shared(SID, "b")).unwrap();
        let state_b = Host::new(
            Db::held(conn_b),
            b_pdf.path().to_path_buf(),
            std::env::temp_dir(),
        );

        let node_a = ShareNode::bind_offline(a_dir.path(), &a_dir.path().join("p2p"))
            .await
            .unwrap();
        let node_b = ShareNode::bind_offline(b_dir.path(), &b_dir.path().join("p2p"))
            .await
            .unwrap();
        let share_a = Arc::new(ShareState::with_node(a_dir.path(), node_a));
        let share_b = Arc::new(ShareState::with_node(b_dir.path(), node_b));

        // publish_secure: e2ee doc with the blob ticket + hoster sidecar entry.
        let resp = slow(call(
            &state_a,
            &share_a,
            "POST",
            &format!("/api/share/project/{}/publish_secure", pid),
            None,
        ))
        .await
        .unwrap();
        assert_eq!(resp["share_id"], json!(SID));
        assert_eq!(resp["e2ee"], json!(true));
        let doc = linxiv_share::load(&linxiv_share::e2ee_dir(a_dir.path()), SID).unwrap();
        assert!(doc.papers[0].pdf_blob.is_some(), "pdf blob ticket stored");
        let sidecar = load_members(a_dir.path(), SID).unwrap();
        assert_eq!(sidecar.len(), 1);
        assert_eq!(sidecar[0].role, EntryRole::Hoster);

        // Summary carries the e2ee flag + member_count (invited members only,
        // hoster excluded).
        let listed = call(&state_a, &share_a, "GET", "/api/share/projects", None)
            .await
            .unwrap();
        let entry = &listed["shared_projects"][0];
        assert_eq!(entry["e2ee"], json!(true));
        assert_eq!(entry["member_count"], json!(0));

        // Invite B as viewer using B's member code.
        let code = call(&state(), &share_b, "GET", "/api/share/member_code", None)
            .await
            .unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string();
        let body = json!({ "member_code": code, "role": "viewer", "name": "Bee" });
        let inv = slow(call(
            &state_a,
            &share_a,
            "POST",
            &format!("/api/share/{}/invite", SID),
            Some(body.clone()),
        ))
        .await
        .unwrap()["invite"]
            .as_str()
            .unwrap()
            .to_string();

        // B pastes the invite into the SAME join arm the plain flow uses.
        let joined = slow(call(
            &state(),
            &share_b,
            "POST",
            "/api/share/join",
            Some(json!({ "ticket": inv })),
        ))
        .await
        .unwrap();
        assert_eq!(joined["share_id"], json!(SID));
        assert_eq!(joined["e2ee"], json!(true));

        // B's received listing annotates the live-checked role (spec §7).
        let listed = slow(call(&state_b, &share_b, "GET", "/api/share/received", None))
            .await
            .unwrap();
        let entry = &listed["received"][0];
        assert_eq!(entry["e2ee"], json!(true));
        assert_eq!(entry["role"], json!("viewer"));

        // members: hoster + live-checked viewer. The hoster device is THE
        // ADMIN (marker seeded at publish), so its row and self_role say so.
        let m = slow(call(
            &state(),
            &share_a,
            "GET",
            &format!("/api/share/{}/members", SID),
            None,
        ))
        .await
        .unwrap();
        assert_eq!(m["self_role"], json!("admin"));
        let list = m["members"].as_array().unwrap().clone();
        assert_eq!(list.len(), 2);
        let admin = list.iter().find(|m| m["role"] == json!("admin")).unwrap();
        assert_eq!(admin["member_id"], m["self_member_id"]);
        let viewer = list.iter().find(|m| m["role"] == json!("viewer")).unwrap();
        assert_eq!(viewer["name"], json!("Bee"));
        assert_eq!(viewer["revoked"], json!(false));
        let member_id = viewer["member_id"].as_str().unwrap().to_string();

        // §3.3 role route: promote the viewer to editor and back; the
        // sidecar reflects each change (query_role verified via members()).
        for target in ["editor", "viewer"] {
            let changed = slow(call(
                &state_a,
                &share_a,
                "POST",
                &format!("/api/share/{}/member/{}/role", SID, member_id),
                Some(json!({ "role": target })),
            ))
            .await
            .unwrap();
            assert_eq!(changed["role"], json!(target));
            let m = slow(call(
                &state(),
                &share_a,
                "GET",
                &format!("/api/share/{}/members", SID),
                None,
            ))
            .await
            .unwrap();
            let bee = m["members"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["member_id"] == json!(member_id.clone()))
                .unwrap()
                .clone();
            assert_eq!(bee["role"], json!(target));
            assert_eq!(bee["revoked"], json!(false));
        }

        // B saves the shared PDF through the cap-checked path.
        let body = json!({ "source_id": "arxiv:9" });
        let saved = slow(call(
            &state_b,
            &share_b,
            "POST",
            &format!("/api/share/{}/pdf", SID),
            Some(body.clone()),
        ))
        .await
        .unwrap();
        let path = saved["path"].as_str().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), pdf_bytes);
        assert!(path.starts_with(b_pdf.path().to_str().unwrap()));

        // Revoke the viewer; the members list reports it.
        let body = json!({ "member_id": member_id });
        slow(call(
            &state(),
            &share_a,
            "POST",
            &format!("/api/share/{}/revoke", SID),
            Some(body.clone()),
        ))
        .await
        .unwrap();
        let m = slow(call(
            &state(),
            &share_a,
            "GET",
            &format!("/api/share/{}/members", SID),
            None,
        ))
        .await
        .unwrap();
        let viewer = m["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == json!("viewer"))
            .unwrap()
            .clone();
        assert_eq!(viewer["revoked"], json!(true));

        share_a.shutdown().await.unwrap();
        share_b.shutdown().await.unwrap();
    }

    // The co-admin role matrix end-to-end over loopback: promotion, a
    // co-admin device inviting a third member itself (keyhive delegation off
    // the hosting device — the distributed-admin core), the THE-ADMIN
    // transfer with its demote-to-co-admin semantics, a co-admin-side revoke
    // with local PCS rotation, and the seniority/tier refusals.
    // Three devices' worth of delegations + reseals make keyhive's event-graph
    // rebuild recurse past the default 2 MiB thread stacks in debug builds, so
    // the scenario gets its own runtime with roomier threads.
    #[test]
    fn co_admin_promote_transfer_and_manage_over_loopback() {
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .thread_stack_size(16 * 1024 * 1024)
                    .build()
                    .unwrap()
                    .block_on(co_admin_scenario())
            })
            .unwrap()
            .join()
            .unwrap();
    }

    async fn co_admin_scenario() {
        let a_dir = tempfile::tempdir().unwrap();
        let b_dir = tempfile::tempdir().unwrap();
        let c_dir = tempfile::tempdir().unwrap();

        let mut conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        let pid = linxiv_share::import_shared_project(&mut conn, &remote_shared(SID, "b")).unwrap();
        let state_a = Host::new(Db::held(conn), std::env::temp_dir(), std::env::temp_dir());
        let state_b = state();
        let state_c = state();

        let share_a = Arc::new(ShareState::with_node(
            a_dir.path(),
            ShareNode::bind_offline(a_dir.path(), &a_dir.path().join("p2p"))
                .await
                .unwrap(),
        ));
        let share_b = Arc::new(ShareState::with_node(
            b_dir.path(),
            ShareNode::bind_offline(b_dir.path(), &b_dir.path().join("p2p"))
                .await
                .unwrap(),
        ));
        let share_c = Arc::new(ShareState::with_node(
            c_dir.path(),
            ShareNode::bind_offline(c_dir.path(), &c_dir.path().join("p2p"))
                .await
                .unwrap(),
        ));

        slow(call(
            &state_a,
            &share_a,
            "POST",
            &format!("/api/share/project/{}/publish_secure", pid),
            None,
        ))
        .await
        .unwrap();

        // Invite B as editor and join.
        let code_b = call(&state(), &share_b, "GET", "/api/share/member_code", None)
            .await
            .unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string();
        let body = json!({ "member_code": code_b, "role": "editor", "name": "Bee" });
        let inv = slow(call(
            &state_a,
            &share_a,
            "POST",
            &format!("/api/share/{}/invite", SID),
            Some(body.clone()),
        ))
        .await
        .unwrap()["invite"]
            .as_str()
            .unwrap()
            .to_string();
        slow(call(
            &state(),
            &share_b,
            "POST",
            "/api/share/join",
            Some(json!({ "ticket": inv })),
        ))
        .await
        .unwrap();
        let m = slow(call(
            &state(),
            &share_a,
            "GET",
            &format!("/api/share/{}/members", SID),
            None,
        ))
        .await
        .unwrap();
        let b_hex = m["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == json!("Bee"))
            .unwrap()["member_id"]
            .as_str()
            .unwrap()
            .to_string();

        // An editor is not admin-tier: B cannot list or manage members yet.
        let err = slow(call(
            &state(),
            &share_b,
            "GET",
            &format!("/api/share/{}/members", SID),
            None,
        ))
        .await
        .unwrap_err();
        assert_eq!(err.status, 403);

        // Promote B to co-admin; B learns its Admin delegation on sync.
        let changed = slow(call(
            &state_a,
            &share_a,
            "POST",
            &format!("/api/share/{}/member/{}/role", SID, b_hex),
            Some(json!({ "role": "co-admin" })),
        ))
        .await
        .unwrap();
        assert_eq!(changed["role"], json!("co-admin"));
        slow(share_sync::sync_share(&state_b, &share_b, SID))
            .await
            .unwrap();
        let m = slow(call(
            &state(),
            &share_b,
            "GET",
            &format!("/api/share/{}/members", SID),
            None,
        ))
        .await
        .unwrap();
        assert_eq!(m["self_role"], json!("co-admin"));
        assert_eq!(m["self_member_id"], json!(b_hex.clone()));

        // The distributed-admin core: B (co-admin, NOT the hosting device)
        // invites C itself — keyhive delegation runs on B and the invite
        // points C at B's own address.
        let code_c = call(&state(), &share_c, "GET", "/api/share/member_code", None)
            .await
            .unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string();
        let body = json!({ "member_code": code_c, "role": "viewer", "name": "Cee" });
        let inv_c = slow(call(
            &state_b,
            &share_b,
            "POST",
            &format!("/api/share/{}/invite", SID),
            Some(body.clone()),
        ))
        .await
        .unwrap()["invite"]
            .as_str()
            .unwrap()
            .to_string();
        let joined = slow(call(
            &state(),
            &share_c,
            "POST",
            "/api/share/join",
            Some(json!({ "ticket": inv_c })),
        ))
        .await
        .unwrap();
        assert_eq!(joined["share_id"], json!(SID));
        assert_eq!(joined["paper_count"], json!(1), "content served by B");
        let m = slow(call(
            &state(),
            &share_b,
            "GET",
            &format!("/api/share/{}/members", SID),
            None,
        ))
        .await
        .unwrap();
        let c_hex = m["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == json!("Cee"))
            .unwrap()["member_id"]
            .as_str()
            .unwrap()
            .to_string();

        // A co-admin cannot mint co-admins or transfer THE ADMIN.
        let err = slow(call(
            &state_b,
            &share_b,
            "POST",
            &format!("/api/share/{}/member/{}/role", SID, c_hex),
            Some(json!({ "role": "co-admin" })),
        ))
        .await
        .unwrap_err();
        assert_eq!(err.status, 403);
        let err = slow(call(
            &state(),
            &share_b,
            "POST",
            &format!("/api/share/{}/transfer_admin", SID),
            Some(json!({ "member_id": c_hex })),
        ))
        .await
        .unwrap_err();
        assert_eq!(err.status, 403);

        // Transfer THE ADMIN to B: the marker moves, A demotes to co-admin.
        slow(call(
            &state(),
            &share_a,
            "POST",
            &format!("/api/share/{}/transfer_admin", SID),
            Some(json!({ "member_id": b_hex })),
        ))
        .await
        .unwrap();
        let m = slow(call(
            &state(),
            &share_a,
            "GET",
            &format!("/api/share/{}/members", SID),
            None,
        ))
        .await
        .unwrap();
        assert_eq!(m["self_role"], json!("co-admin"), "old admin demoted");
        let a_hex = m["self_member_id"].as_str().unwrap().to_string();
        slow(share_sync::sync_share(&state_b, &share_b, SID))
            .await
            .unwrap();
        let m = slow(call(
            &state(),
            &share_b,
            "GET",
            &format!("/api/share/{}/members", SID),
            None,
        ))
        .await
        .unwrap();
        assert_eq!(
            m["self_role"],
            json!("admin"),
            "powers travel with the role"
        );

        // A (now co-admin) cannot touch the admin tier.
        let err = slow(call(
            &state_a,
            &share_a,
            "POST",
            &format!("/api/share/{}/member/{}/role", SID, b_hex),
            Some(json!({ "role": "editor" })),
        ))
        .await
        .unwrap_err();
        assert_eq!(err.status, 409, "THE ADMIN only changes via transfer");
        let err = slow(call(
            &state(),
            &share_a,
            "POST",
            &format!("/api/share/{}/revoke", SID),
            Some(json!({ "member_id": b_hex })),
        ))
        .await
        .unwrap_err();
        assert_eq!(err.status, 409);
        // A (now co-admin) cannot transfer the role onward…
        let err = slow(call(
            &state(),
            &share_a,
            "POST",
            &format!("/api/share/{}/transfer_admin", SID),
            Some(json!({ "member_id": c_hex })),
        ))
        .await
        .unwrap_err();
        assert_eq!(err.status, 403);
        // …but re-requesting the transfer that already happened is an
        // idempotent success (the retry path after a failed flush).
        let again = slow(call(
            &state(),
            &share_a,
            "POST",
            &format!("/api/share/{}/transfer_admin", SID),
            Some(json!({ "member_id": b_hex })),
        ))
        .await
        .unwrap();
        assert_eq!(again["admin"], *b_hex);

        // An unreadable sidecar fails B's member list, but not a revoke.
        let sidecar = members_path(b_dir.path(), SID);
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(&sidecar, b"{ not json").unwrap();
        let err = slow(call(
            &state(),
            &share_b,
            "GET",
            &format!("/api/share/{}/members", SID),
            None,
        ))
        .await
        .unwrap_err();
        assert_eq!(err.status, 500);

        // B (THE ADMIN) revokes C from B's device: keyhive revocation + PCS
        // rotation run on the co-admin side. C's next sync is refused.
        slow(call(
            &state(),
            &share_b,
            "POST",
            &format!("/api/share/{}/revoke", SID),
            Some(json!({ "member_id": c_hex })),
        ))
        .await
        .unwrap();
        let err = slow(share_sync::sync_share(&state_c, &share_c, SID))
            .await
            .unwrap_err();
        assert_eq!(err.http_status(), 404, "revoked member is refused");
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"{ not json");

        // B (THE ADMIN) revoking A pre-empts on keyhive causal seniority: A's
        // root delegation is not in B's subtree, so the op cannot succeed and
        // the route says so instead of surfacing a NoProof transport error.
        let err = slow(call(
            &state(),
            &share_b,
            "POST",
            &format!("/api/share/{}/revoke", SID),
            Some(json!({ "member_id": a_hex })),
        ))
        .await
        .unwrap_err();
        assert_eq!(err.status, 409);
        assert!(err.detail.contains("seniority"), "{}", err.detail);

        share_a.shutdown().await.unwrap();
        share_b.shutdown().await.unwrap();
        share_c.shutdown().await.unwrap();
    }
}
