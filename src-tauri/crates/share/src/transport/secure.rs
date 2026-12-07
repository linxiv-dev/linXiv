//! Encrypted live docs: a live doc whose text only the members of an e2ee
//! share can read.
//!
//! What the node serves on the live pipe for such a doc is a placeholder
//! holding one field, the share it belongs to. The text lives in a
//! [`SecureLive`] engine and crosses the pipe only as sealed frames on the
//! relay lane, so a ticket holder who is not a member gets ciphertext, and so
//! does the host if it is only relaying. Roles come from the share: editors
//! type, viewers follow.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use automerge::{Automerge, ReadDoc};
use linxiv_p2p::live_seal::Rejected;
use linxiv_p2p::live_seal::{is_sealed, open_at_rest, seal_at_rest};
use linxiv_p2p::live_secure::{Event, SecureLive};
use linxiv_p2p::{LiveMessage, MemberId, Role};

use super::{
    live_dir, live_hosted, live_path, member_id_hex, net, valid_live_id, write_atomic, CursorWire,
    Result, ShareNode, LIVE_TEXT,
};
use crate::ShareError;

/// Root field of the placeholder doc, naming the e2ee share.
const SECURE_KEY: &str = "secure";
/// How often a member re-announces itself while anyone is connected.
const HELLO_EVERY: Duration = Duration::from_secs(20);
/// How long a session on a hosted encrypted doc may go without showing that
/// a member is behind it. A member's client says hello the moment it
/// connects, so this only ever runs out for someone who is not one.
const PROOF_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });

/// One encrypted live doc on this device.
pub(super) struct SecureDoc {
    pub(super) live: SecureLive,
    /// Local edits not yet offered to peers.
    dirty: AtomicBool,
    /// Ephemeral payloads (cursors) waiting to be sealed and sent.
    outbox: Mutex<Vec<Vec<u8>>>,
    hello: Mutex<Option<Instant>>,
    /// This device's role on the share, as of the last pump pass. The outer
    /// `None` means not looked up yet.
    role: Mutex<Option<Option<Role>>>,
    saved: Mutex<Option<Vec<automerge::ChangeHash>>>,
    /// Hosted docs: which member each inbound session has proved to be.
    proofs: Mutex<HashMap<u64, MemberId>>,
}

impl SecureDoc {
    fn new(live: SecureLive) -> Self {
        Self {
            live,
            dirty: AtomicBool::new(false),
            outbox: Mutex::default(),
            hello: Mutex::default(),
            role: Mutex::default(),
            saved: Mutex::default(),
            proofs: Mutex::default(),
        }
    }

    /// May this device type? False until the role is known.
    pub(super) fn can_edit(&self) -> bool {
        matches!(*self.role.lock().unwrap(), Some(Some(role)) if role >= Role::Edit)
    }

    /// Known to have no role on the share: the doc will never open here.
    pub(super) fn denied(&self) -> bool {
        matches!(*self.role.lock().unwrap(), Some(None))
    }

    pub(super) fn touched(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    pub(super) fn queue(&self, ephemeral: Vec<u8>) {
        self.outbox.lock().unwrap().push(ephemeral);
    }
}

pub(super) type SecureDocs = Mutex<HashMap<String, Arc<SecureDoc>>>;

/// The share an encrypted live doc's placeholder names, if it is one.
fn marker(doc: &Automerge) -> Option<String> {
    let (value, _) = doc.get(automerge::ROOT, SECURE_KEY).ok()??;
    value.into_string().ok()
}

impl ShareNode {
    /// The engine for an encrypted live doc, created on first use from the
    /// placeholder (and the saved copy, if any). `Ok(None)` for a plain doc
    /// or an unknown id. `Err` when the doc is encrypted but its saved copy
    /// will not open (the key-store key is gone or changed, or the file is
    /// corrupt): an empty engine would serve empty text, and the next sweep
    /// would seal it over the copy that is still there — so the doc is
    /// refused instead, and the copy is left alone.
    pub(super) fn secure_doc(&self, id: &str) -> Result<Option<Arc<SecureDoc>>> {
        let Some(identity) = self.auth_identity.as_ref() else {
            return Ok(None);
        };
        let mut docs = self.secure.lock().unwrap();
        if let Some(doc) = docs.get(id) {
            return Ok(Some(doc.clone()));
        }
        if !valid_live_id(id) {
            return Ok(None);
        }
        let Some(share) = self.inner.read_doc(id, marker).flatten() else {
            return Ok(None);
        };
        let path = live_path(&self.share_dir, id, "sdoc");
        let saved = match std::fs::read(&path) {
            Ok(bytes) => match self
                .unseal_doc(&bytes)
                .and_then(|b| Automerge::load(&b).ok())
            {
                Some(doc) => doc,
                None => {
                    let mut warned = self.unopenable_warned.lock().unwrap();
                    if warned.insert(id.to_string()) {
                        tracing::warn!(
                            "encrypted live doc {id}: saved copy will not open; \
                             not hosting it until it does"
                        );
                    }
                    return Err(ShareError::Transport(format!(
                        "encrypted live doc {id}: saved copy will not open"
                    )));
                }
            },
            // No copy yet: a fresh host writes it on the first sweep, and an
            // empty engine is what a new doc starts as.
            Err(_) => Automerge::default(),
        };
        let doc = Arc::new(SecureDoc::new(SecureLive::new(identity, &share, id, saved)));
        docs.insert(id.to_string(), doc.clone());
        drop(docs);
        // Have the pump introduce us.
        self.secure_wake.notify_one();
        Ok(Some(doc))
    }

    pub(super) fn seal_doc(&self, plain: &[u8]) -> Vec<u8> {
        match &self.dek {
            Some(dek) => [&[1u8][..], &seal_at_rest(dek, plain)].concat(),
            // No key store key on this device: same posture as its key files.
            None => [&[0u8][..], plain].concat(),
        }
    }

    pub(super) fn unseal_doc(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        match bytes.split_first()? {
            (0, plain) => Some(plain.to_vec()),
            (1, sealed) => open_at_rest(self.dek.as_ref()?, sealed),
            _ => None,
        }
    }

    /// Starts hosting an encrypted live doc for the members of e2ee share
    /// `share_id`, seeded with `text`. Returns its id.
    pub fn live_host_secure(&self, share_id: &str, text: &str) -> Result<String> {
        use automerge::transaction::Transactable;
        let known = self.beelay()?.auth().doc_id(share_id).is_some();
        if !known || self.auth_identity.is_none() {
            return Err(ShareError::NotFound(share_id.to_string()));
        }
        let id = format!("live-{}", automerge::ActorId::random().to_hex_string());
        let mut placeholder = Automerge::new();
        placeholder
            .transact(|tx| tx.put(automerge::ROOT, SECURE_KEY, share_id))
            .map_err(|e| crate::crdt(e.error))?;
        let mut doc = Automerge::new();
        doc.transact(|tx| {
            let obj = tx.put_object(automerge::ROOT, LIVE_TEXT, automerge::ObjType::Text)?;
            tx.splice_text(&obj, 0, 0, text)
        })
        .map_err(|e| crate::crdt(e.error))?;
        std::fs::create_dir_all(live_dir(&self.share_dir))?;
        // The text first: a crash after the placeholder would host an empty doc.
        write_atomic(
            &live_path(&self.share_dir, &id, "sdoc"),
            &self.seal_doc(&doc.save()),
        )?;
        write_atomic(
            &live_path(&self.share_dir, &id, "automerge"),
            &placeholder.save(),
        )?;
        self.inner.register(id.clone(), placeholder);
        self.secure_doc(&id)?
            .ok_or_else(|| ShareError::NotFound(id.clone()))?;
        Ok(id)
    }

    /// Notified when an encrypted doc has something to send; the pump then
    /// calls [`Self::live_secure_flush`].
    pub fn live_secure_wake(&self) -> Arc<tokio::sync::Notify> {
        self.secure_wake.clone()
    }

    fn bump_rev(&self) {
        self.live_rev.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Feeds one message from the relay lane to its encrypted doc, if it is
    /// a sealed frame for one. Replies go straight back out.
    pub async fn live_secure_received(&self, msg: &LiveMessage) {
        if !msg.is_remote() || !is_sealed(&msg.bytes) {
            return;
        }
        // A doc whose saved copy will not open takes no frames here: its
        // engine never starts, so nothing is served and nothing is saved
        // over the copy (secure_doc has said so, once).
        let Ok(Some(doc)) = self.secure_doc(&msg.project_id) else {
            return;
        };
        let Ok(beelay) = self.beelay() else {
            return;
        };
        let out = doc.live.receive(beelay.auth(), &msg.bytes).await;
        if live_hosted(&self.share_dir, &msg.project_id) {
            if let Some(member) = out.verified {
                doc.proofs.lock().unwrap().insert(msg.session(), member);
            }
            // A well-signed frame from someone with no role: an outsider, or
            // a member who was removed. Either way, not on this pipe.
            if out.rejected == Some(Rejected::NotMember) {
                self.inner.live_kick(msg.session());
            }
        }
        for frame in out.frames {
            self.inner.live_send(&msg.project_id, frame);
        }
        for event in out.events {
            match event {
                Event::Changed => self.bump_rev(),
                Event::Ephemeral { sender, bytes } => {
                    // The peer id is the verified sender, never the payload's claim.
                    if let Ok(wire) = serde_json::from_slice::<CursorWire>(&bytes) {
                        self.record_cursor(&msg.project_id, member_id_hex(&sender), wire);
                    }
                }
            }
        }
    }

    /// Sends what every encrypted doc owes its peers: a hello when due, local
    /// edits, queued cursors. With `sweep`, also writes changed docs to disk.
    pub async fn live_secure_flush(&self, sweep: bool) {
        let Ok(beelay) = self.beelay() else { return };
        let auth = beelay.auth();
        let docs: Vec<(String, Arc<SecureDoc>)> = self
            .secure
            .lock()
            .unwrap()
            .iter()
            .map(|(id, doc)| (id.clone(), doc.clone()))
            .collect();
        for (id, doc) in docs {
            let role = doc.live.role(auth).await;
            if doc.role.lock().unwrap().replace(role) != Some(role) {
                self.bump_rev();
                if role.is_some_and(|role| role < Role::Edit) {
                    // A reader, maybe demoted mid-typing: say hello now, so
                    // an editor's reply drops what we typed and nobody took.
                    *doc.hello.lock().unwrap() = None;
                }
            }
            if role.is_none() {
                continue;
            }
            let mut frames = Vec::new();
            let result: std::result::Result<(), linxiv_p2p::AnyError> = async {
                let due = doc
                    .hello
                    .lock()
                    .unwrap()
                    .is_none_or(|at| at.elapsed() >= HELLO_EVERY);
                if due && self.inner.live_peers(&id) > 0 {
                    frames.extend(doc.live.hello(auth).await?);
                    *doc.hello.lock().unwrap() = Some(Instant::now());
                }
                if doc.dirty.swap(false, Ordering::AcqRel) {
                    frames.extend(doc.live.flush(auth).await?);
                }
                let queued = std::mem::take(&mut *doc.outbox.lock().unwrap());
                for bytes in queued {
                    frames.extend(doc.live.ephemeral(auth, bytes).await?);
                }
                Ok(())
            }
            .await;
            if let Err(e) = result {
                tracing::warn!("encrypted live doc {id}: sealing failed: {e}");
            }
            for frame in frames {
                self.inner.live_send(&id, frame);
            }
            if live_hosted(&self.share_dir, &id) {
                self.police(&id, &doc, auth).await;
            }
            if sweep {
                if let Err(e) = self.save_secure(&id, &doc) {
                    tracing::warn!("encrypted live doc {id}: save failed: {e}");
                }
            }
        }
    }

    /// Host side of an encrypted doc: ends every inbound session that is not
    /// (or is no longer) a member's. Whoever is cut off can of course ignore
    /// the hint and dial again; they are turned away for a while, and when
    /// let back in they face the same check. Staying costs more than leaving.
    async fn police(&self, id: &str, doc: &SecureDoc, auth: &linxiv_p2p::ProjectAuth) {
        let sessions = self.inner.live_sessions(id);
        let proofs = {
            let mut proofs = doc.proofs.lock().unwrap();
            let (open, closed): (HashMap<u64, MemberId>, HashMap<u64, MemberId>) = proofs
                .drain()
                .partition(|(session, _)| sessions.iter().any(|s| s.id == *session));
            // A member whose session is gone is not here any more, unless it
            // is also on another session.
            for member in closed.values() {
                if !open.values().any(|m| m == member) {
                    doc.live.forget(*member);
                }
            }
            *proofs = open.clone();
            open
        };
        for session in sessions.iter().filter(|s| s.inbound) {
            let stays = match proofs.get(&session.id) {
                Some(member) => auth
                    .query_access(doc.live.project(), *member)
                    .await
                    .is_ok_and(|role| role.is_some()),
                None => session.since.elapsed() < PROOF_DEADLINE,
            };
            if !stays {
                self.inner.live_kick(session.id);
                if let Some(member) = proofs.get(&session.id) {
                    doc.live.forget(*member);
                }
                self.bump_rev();
            }
        }
    }

    fn save_secure(&self, id: &str, doc: &SecureDoc) -> Result<()> {
        let (heads, bytes) = doc.live.read(|d| (d.get_heads(), d.save()));
        let mut saved = doc.saved.lock().unwrap();
        // Closed meanwhile: don't resurrect the file.
        let path = live_path(&self.share_dir, id, "sdoc");
        if saved.as_ref() == Some(&heads) || !live_path(&self.share_dir, id, "automerge").is_file()
        {
            return Ok(());
        }
        write_atomic(&path, &self.seal_doc(&bytes)).map_err(net)?;
        *saved = Some(heads);
        Ok(())
    }

    pub(super) fn forget_secure(&self, id: &str) {
        self.secure.lock().unwrap().remove(id);
    }
}
