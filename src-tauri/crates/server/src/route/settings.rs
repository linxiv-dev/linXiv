//! `/api/settings` + `PATCH /api/env`. GET: the redacted settings object with
//! the mailto env keys overlaid (no wrapper key); PATCH: batch `set`.

use serde::Deserialize;
use serde_json::{Map, Value};

use linxiv_core::config::{is_redaction_flag, UserSettings};
use linxiv_core::models::OkReceipt;

use crate::route::{to_value, ApiError, ReqCtx};
use crate::state::AppState;

/// Env values merged into the GET body.
const SETTINGS_ENV_KEYS: [&str; 3] = ["CROSSREF_MAILTO", "OPENALEX_MAILTO", "ARXIV_MAILTO"];

/// The only keys `PATCH /api/env` may set.
const ALLOWED_ENV_KEYS: [&str; 5] = [
    "CROSSREF_MAILTO",
    "OPENALEX_MAILTO",
    "ARXIV_MAILTO",
    "GEMINI_API_KEY",
    "OPENAI_API_KEY",
];

pub(crate) async fn handle(_state: &AppState, ctx: &ReqCtx<'_>) -> Option<Result<Value, ApiError>> {
    match (ctx.method, ctx.segs) {
        ("GET", ["api", "settings"]) => Some(get()),
        ("PATCH", ["api", "settings"]) => Some(patch(ctx)),
        ("PATCH", ["api", "env"]) => Some(env_patch(ctx)),
        _ => None,
    }
}

#[derive(Deserialize, ts_rs::TS)]
pub struct EnvPatchBody {
    pub key: String,
    pub value: String,
}

/// `PATCH /api/env` — allowlist-gated (400 otherwise). Sets the live process env
/// var (source clients + the GET overlay read via `std::env::var`) and persists
/// to user settings. `set_var` mutates global process env: a concurrent GET can
/// race it (values are short ASCII — old-or-new, never torn). The persisted copy
/// is NOT reloaded into the env at startup.
fn env_patch(ctx: &ReqCtx<'_>) -> Result<Value, ApiError> {
    let b: EnvPatchBody = ctx.parse_body()?;
    if !ALLOWED_ENV_KEYS.contains(&b.key.as_str()) {
        return Err(ApiError::new(
            400,
            format!("Key '{}' is not settable via this endpoint", b.key),
        ));
    }
    std::env::set_var(&b.key, &b.value);
    UserSettings::load()?.set(b.key, Value::String(b.value))?;
    to_value(&OkReceipt { ok: true })
}

/// `GET /api/settings` — redacted settings, then each present env key overlaid;
/// missing env keys are skipped. Secrets become `<KEY>_SET` booleans.
fn get() -> Result<Value, ApiError> {
    let settings = UserSettings::load()?.redacted();
    let env: Vec<(&str, Option<String>)> = SETTINGS_ENV_KEYS
        .iter()
        .map(|&k| (k, std::env::var(k).ok()))
        .collect();
    Ok(Value::Object(overlay_env(settings, &env)))
}

/// `PATCH /api/settings` — loops `set(k, v)` over the body, skipping the
/// `<KEY>_SET` flags GET emits so a read-modify-write echo is harmless.
fn patch(ctx: &ReqCtx<'_>) -> Result<Value, ApiError> {
    #[derive(Deserialize)]
    struct Body {
        updates: Map<String, Value>,
    }
    let b: Body = ctx.parse_body()?;
    let mut settings = UserSettings::load()?;
    for (key, value) in writable_updates(b.updates) {
        settings.set(key, value)?;
    }
    to_value(&OkReceipt { ok: true })
}

/// The PATCH body minus redaction flags, which are computed, never stored.
fn writable_updates(updates: Map<String, Value>) -> impl Iterator<Item = (String, Value)> {
    updates.into_iter().filter(|(k, _)| !is_redaction_flag(k))
}

/// Overlay present env values onto the settings map. Insert keeps an existing
/// key's position and appends a new one, so merge order is stable.
fn overlay_env(
    mut settings: Map<String, Value>,
    env: &[(&str, Option<String>)],
) -> Map<String, Value> {
    for (key, value) in env {
        if let Some(v) = value {
            settings.insert((*key).to_string(), Value::String(v.clone()));
        }
    }
    settings
}

#[cfg(test)]
mod tests {
    // The GET arm calls UserSettings::load() (real settings file) and the test
    // rule forbids redirecting the data dir, so GET has no isolated test; the
    // redact/overlay/PATCH-filter helpers — the only nontrivial parts — are pinned below.
    use super::*;
    use linxiv_core::config::{redact_secrets, ENV_SECRET_KEYS};
    use serde_json::json;

    #[test]
    fn overlay_appends_present_env_keys_in_order_after_settings() {
        let mut base = Map::new();
        base.insert("theme".into(), json!("dark"));
        let env = [
            ("CROSSREF_MAILTO", Some("a@b.c".to_string())),
            ("OPENALEX_MAILTO", None),
        ];
        let merged = overlay_env(base, &env);
        assert_eq!(
            serde_json::to_string(&Value::Object(merged)).unwrap(),
            r#"{"theme":"dark","CROSSREF_MAILTO":"a@b.c"}"#
        );
    }

    #[test]
    fn get_body_redacts_every_secret_then_overlays_mailtos() {
        // GET = core's redaction, then the overlay: flags sit before the mailtos.
        let mut base = Map::new();
        base.insert("GEMINI_API_KEY".into(), json!("g"));
        base.insert("theme".into(), json!("dark"));
        base.insert("OPENAI_API_KEY".into(), json!(""));
        base.insert("ANTHROPIC_API_KEY".into(), json!("sk"));
        let redacted = redact_secrets(
            base,
            &[("GEMINI_API_KEY", false), ("OPENAI_API_KEY", false)],
        );
        let env = [
            ("CROSSREF_MAILTO", Some("a@b.c".to_string())),
            ("OPENALEX_MAILTO", None),
        ];
        let merged = overlay_env(redacted, &env);
        assert_eq!(
            serde_json::to_string(&Value::Object(merged)).unwrap(),
            r#"{"theme":"dark","GEMINI_API_KEY_SET":true,"OPENAI_API_KEY_SET":false,"ANTHROPIC_API_KEY_SET":true,"CROSSREF_MAILTO":"a@b.c"}"#
        );
    }

    #[test]
    fn patch_skips_redaction_flags_but_keeps_real_keys() {
        // Echoing a GET body back must not store `_SET` flags.
        let mut body = Map::new();
        body.insert("theme".into(), json!("dark"));
        body.insert("GEMINI_API_KEY_SET".into(), json!(true));
        body.insert("p2p_relay_auth_token_SET".into(), json!(true));
        body.insert("p2p_relay_url".into(), json!("https://r"));
        let keys: Vec<String> = writable_updates(body).map(|(k, _)| k).collect();
        assert_eq!(keys, ["theme", "p2p_relay_url"]);
    }

    #[test]
    fn every_allowed_env_key_is_settings_or_secret() {
        // A new ALLOWED_ENV_KEYS entry must land in exactly one sub-array: an
        // unclassified key would either be echoed by GET (if secret) or dropped
        // from the overlay (if a mailto).
        for k in ALLOWED_ENV_KEYS {
            assert!(
                SETTINGS_ENV_KEYS.contains(&k) ^ ENV_SECRET_KEYS.contains(&k),
                "{k} must be in exactly one of SETTINGS_ENV_KEYS / ENV_SECRET_KEYS"
            );
        }
    }

    #[test]
    fn overlay_present_key_updates_in_place_keeping_position() {
        let mut base = Map::new();
        base.insert("CROSSREF_MAILTO".into(), json!("old"));
        base.insert("theme".into(), json!("dark"));
        let env = [
            ("CROSSREF_MAILTO", Some("new".to_string())),
            ("OPENALEX_MAILTO", None),
        ];
        let merged = overlay_env(base, &env);
        assert_eq!(
            serde_json::to_string(&Value::Object(merged)).unwrap(),
            r#"{"CROSSREF_MAILTO":"new","theme":"dark"}"#
        );
    }
}
