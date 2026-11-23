//! Settings and env ops: the user settings file plus the allowlisted process env keys.

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};
use ts_rs::TS;

use crate::config::{is_redaction_flag, UserSettings};
use crate::error::{CoreError, Result};
use crate::models::OkReceipt;
use crate::op::{json_arg, register_op, Host, Op};

/// Env values overlaid onto `settings get`.
const SETTINGS_ENV_KEYS: [&str; 3] = ["CROSSREF_MAILTO", "OPENALEX_MAILTO", "ARXIV_MAILTO"];

/// The only keys `env update` may set.
const ALLOWED_ENV_KEYS: [&str; 5] = [
    "CROSSREF_MAILTO",
    "OPENALEX_MAILTO",
    "ARXIV_MAILTO",
    "GEMINI_API_KEY",
    "OPENAI_API_KEY",
];

fn yes() -> bool {
    true
}

/// Show all current settings, with the mailto env keys overlaid
// Differs by design: route and MCP redact secrets to `<KEY>_SET` flags; the CLI
// (a local operator tool weblx reads keys through) prints them unredacted.
#[derive(Op, Args, Deserialize, JsonSchema)]
#[op(GET "/api/settings", noun = settings, verb = get, run = get)]
pub struct SettingsGet {
    #[arg(skip = false)]
    #[serde(skip, default = "yes")]
    pub redact: bool,
}

pub async fn get(_: Host, p: SettingsGet) -> Result<Map<String, Value>> {
    let settings = UserSettings::load()?;
    let settings = if p.redact {
        settings.redacted()
    } else {
        settings.all()
    };
    let env: Vec<(&str, Option<String>)> = SETTINGS_ENV_KEYS
        .iter()
        .map(|&k| (k, std::env::var(k).ok()))
        .collect();
    Ok(overlay_env(settings, &env))
}

/// Set several settings at once; `<KEY>_SET` flags are skipped
// Differs by design from `settings update` (one key, raw string value): the GUI
// echoes a whole edited object back.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(PATCH "/api/settings", noun = settings, verb = patch, run = patch)]
pub struct SettingsPatch {
    /// JSON object of key to new value.
    #[arg(long, value_parser = json_arg::<Map<String, Value>>)]
    #[ts(type = "Record<string, unknown>")]
    pub updates: Map<String, Value>,
}

pub async fn patch(_: Host, p: SettingsPatch) -> Result<OkReceipt> {
    let mut settings = UserSettings::load()?;
    for (key, value) in writable_updates(p.updates) {
        settings.set(key, value)?;
    }
    Ok(OkReceipt { ok: true })
}

/// Set a setting value; replies `{key: stored}`
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(PUT "/api/settings/{key}", noun = settings, verb = update, run = update)]
pub struct SettingsUpdate {
    /// Setting key.
    pub key: String,
    /// New value (JSON-parsed if valid JSON, else string)
    pub value: String,
}

pub async fn update(_: Host, p: SettingsUpdate) -> Result<Map<String, Value>> {
    let parsed = UserSettings::load()?.set_from_str(p.key.clone(), p.value)?;
    Ok(Map::from_iter([(p.key, parsed)]))
}

/// Set an allowlisted env key for this process and persist it to settings
// `set_var` is process-global: a concurrent `settings get` sees old or new, never torn.
// The persisted copy is not reloaded into the env at startup.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(PATCH "/api/env", run = env_update)]
pub struct EnvUpdate {
    /// Env key (a mailto or provider API key).
    pub key: String,
    /// New value.
    pub value: String,
}

pub async fn env_update(_: Host, p: EnvUpdate) -> Result<OkReceipt> {
    if !ALLOWED_ENV_KEYS.contains(&p.key.as_str()) {
        return Err(CoreError::BadRequest(format!(
            "Key '{}' is not settable via this endpoint",
            p.key
        )));
    }
    std::env::set_var(&p.key, &p.value);
    UserSettings::load()?.set(p.key, Value::String(p.value))?;
    Ok(OkReceipt { ok: true })
}

/// The patch minus redaction flags, which are computed, never stored.
fn writable_updates(updates: Map<String, Value>) -> impl Iterator<Item = (String, Value)> {
    updates.into_iter().filter(|(k, _)| !is_redaction_flag(k))
}

/// Overlay present env values; insert keeps an existing key's position and appends a new one.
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
    // `get` reads the real settings file, so only the pure helpers are pinned here.
    use super::*;
    use crate::config::{redact_secrets, ENV_SECRET_KEYS};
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
        // Redaction, then the overlay: flags sit before the mailtos.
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
        // Echoing a get body back must not store `_SET` flags.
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
        // An unclassified key would be echoed by get (if secret) or dropped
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

    #[test]
    fn get_redacts_except_on_the_cli() {
        let p: SettingsGet = crate::op::input::query("", None).unwrap();
        assert!(p.redact);
        let m = <SettingsGet as clap::Args>::augment_args(clap::Command::new("get"))
            .try_get_matches_from(["get"])
            .unwrap();
        assert!(
            !<SettingsGet as clap::FromArgMatches>::from_arg_matches(&m)
                .unwrap()
                .redact
        );
    }
}
