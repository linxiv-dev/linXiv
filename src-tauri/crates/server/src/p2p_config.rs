//! p2p node config from the OS keychain + on-disk user settings: the at-rest DEK
//! and the relay override. Shared by app + headless startup and `route::share`.

use linxiv_core::config;
use linxiv_core::error::CoreError;
use linxiv_share::CustomRelay;

/// 32-byte DEK for the p2p key store (write-enforcement spec §8): the at-rest
/// encryption key for `device.key` / `auth.key` / keyhive `state.bin`.
///
/// Resolution order (spec §8): fetch-or-create in the OS keychain (service
/// "linXiv", account "p2p-dek") is primary; keychain or RNG failure
/// (headless/CI) → Argon2id-derive from `LINXIV_P2P_PASSPHRASE` if set; else
/// `None` with a logged warning, keeping today's plaintext key store.
pub fn p2p_dek() -> Option<[u8; 32]> {
    let unavailable = |e: &dyn std::fmt::Display| {
        passphrase_dek().or_else(|| {
            eprintln!("warning: OS keychain unavailable, p2p key store stays plaintext: {e}");
            None
        })
    };
    let entry = match keyring::Entry::new("linXiv", "p2p-dek") {
        Ok(entry) => entry,
        Err(e) => return unavailable(&e),
    };
    let parse = |text: &str| -> Option<[u8; 32]> {
        let mut dek = [0; 32];
        hex::decode_to_slice(text, &mut dek).ok().map(|()| dek)
    };
    let malformed = || {
        // Never clobber an entry we can't read — regenerating would orphan
        // any files sealed under the old DEK.
        eprintln!("warning: keychain p2p-dek entry is malformed, p2p key store stays plaintext");
        None
    };
    match entry.get_password() {
        Ok(hex) => parse(&hex).or_else(malformed),
        Err(keyring::Error::NoEntry) => {
            let mut dek = [0u8; 32];
            if let Err(e) = getrandom::fill(&mut dek) {
                return unavailable(&e);
            }
            if let Err(e) = entry.set_password(&hex::encode(dek)) {
                // A DEK that isn't persisted must not encrypt anything; the
                // passphrase fallback is fine here — it's re-derivable.
                return unavailable(&e);
            }
            // First-run mint race: two instances can both see NoEntry and set
            // different DEKs (last write wins). Seal only under the READ-BACK
            // value — the local mint can leave state.bin under a key the
            // keychain no longer holds, unrecoverable on the next launch.
            match entry.get_password() {
                Ok(stored) => parse(&stored).or_else(malformed),
                Err(e) => unavailable(&e),
            }
        }
        Err(e) => unavailable(&e),
    }
}

/// Keychain fallback (spec §8): Argon2id-derive the DEK from
/// `LINXIV_P2P_PASSPHRASE`, default params. The passphrase is per-deployment,
/// so the fixed app-level salt only domain-separates this derivation; there
/// is no per-install salt to store.
fn passphrase_dek() -> Option<[u8; 32]> {
    let pass = std::env::var("LINXIV_P2P_PASSPHRASE").ok()?;
    let mut dek = [0u8; 32];
    match argon2::Argon2::default().hash_password_into(
        pass.as_bytes(),
        b"linxiv-p2p-dek-v1",
        &mut dek,
    ) {
        Ok(()) => Some(dek),
        Err(e) => {
            eprintln!("warning: LINXIV_P2P_PASSPHRASE derivation failed, p2p key store stays plaintext: {e}");
            None
        }
    }
}

/// Relay config from Settings → Sharing (`p2p_relay_url` / `p2p_relay_auth_token`
/// / `p2p_relay_only`): bind with this relay only, else n0's defaults; unreadable
/// settings mean n0's defaults too. An error, "only" without a valid relay, must never
/// resolve to n0's public relay: the caller refuses to bind the node instead. Re-read
/// from disk on every call; no cache.
pub fn relay_setting() -> Result<Option<CustomRelay>, CoreError> {
    let Ok(settings) = config::UserSettings::load() else {
        return Ok(None);
    };
    let text = |key| settings.read(key).filter(|t: &String| !t.is_empty());
    let parse = |url: String| {
        CustomRelay::parse(&url, text("p2p_relay_auth_token"))
            .inspect_err(|e| eprintln!("warning: invalid p2p_relay_url {url:?}: {e}"))
            .ok()
    };
    let relay = text("p2p_relay_url").and_then(parse);
    if relay.is_none() && settings.read("p2p_relay_only").unwrap_or(false) {
        return Err(CoreError::BadRequest("\"Only use this relay\" is on but no valid relay is configured; refusing to fall back to the public n0 relay".into()));
    }
    Ok(relay)
}
