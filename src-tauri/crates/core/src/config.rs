//! Runtime paths + user settings. ADR-0014 (all state resolves through
//! `data_dir()`) + D24 (data-dir parity with Tauri).

use std::env;
use std::path::PathBuf;

use directories::BaseDirs;
use serde_json::{Map, Value};

use crate::error::{CoreError, Result};

const ENV_DATA_DIR: &str = "LINXIV_DATA_DIR";
/// Must match `src-tauri/tauri.conf.json` "identifier".
const APP_IDENTIFIER: &str = "com.linxiv.app";
const USER_SETTINGS_FILE: &str = "user_settings.json";

/// Bundled defaults, compiled in from the canonical `assets/default_settings.json`.
const BUNDLED_DEFAULTS: &str = include_str!("../assets/default_settings.json");

/// Runtime data dir (DB, PDFs, user settings, vaults). Resolved on every call so it tracks
/// LINXIV_DATA_DIR; the fallback byte-matches Tauri's `app_data_dir()` for the identifier.
//
// `BaseDirs::data_dir()` — the base the identifier is appended to:
//   Linux   $XDG_DATA_HOME or ~/.local/share
//   macOS   ~/Library/Application Support
//   Windows %APPDATA% (Roaming)
pub fn data_dir() -> PathBuf {
    match env::var_os(ENV_DATA_DIR) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => BaseDirs::new()
            .expect("no home directory: cannot resolve the OS data dir")
            .data_dir()
            .join(APP_IDENTIFIER),
    }
}

/// Resolve, pin, and create the data dir; call once at startup before any DB/PDF/vault access.
/// Writes the path back to LINXIV_DATA_DIR so it is stable and inherited by children (ADR-0014).
pub fn init_data_dir() -> Result<PathBuf> {
    let path = data_dir();
    // edition-2021: env::set_var is safe (becomes `unsafe` only under edition-2024).
    env::set_var(ENV_DATA_DIR, &path);
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

// Path helpers — each resolves through data_dir() per call.
pub fn db_path() -> PathBuf {
    data_dir().join("papers.db")
}

pub fn pdf_dir() -> PathBuf {
    data_dir().join("pdfs")
}

/// Root of the embedded-editor LaTeX vaults (one subdir per editor project).
pub fn vault_dir() -> PathBuf {
    data_dir().join("vaults")
}

/// OpenAlex polite-pool address (`OPENALEX_MAILTO`).
pub fn openalex_mailto() -> String {
    mailto_setting("OPENALEX_MAILTO")
}

/// CrossRef polite-pool address (`CROSSREF_MAILTO`).
pub fn crossref_mailto() -> String {
    mailto_setting("CROSSREF_MAILTO")
}

/// arXiv contact address (`ARXIV_MAILTO`), sent in the User-Agent.
pub fn arxiv_mailto() -> String {
    mailto_setting("ARXIV_MAILTO")
}

/// Env var wins, user settings the fallback — the CLI and MCP server are separate
/// processes, never seeing `PATCH /api/env`. `polite_user_agent` keeps printable ASCII.
fn mailto_setting(key: &str) -> String {
    match std::env::var(key) {
        Ok(v) if !v.is_empty() => v,
        _ => UserSettings::load()
            .ok()
            .and_then(|s| s.get(key).and_then(Value::as_str).map(String::from))
            .unwrap_or_default(),
    }
}

/// User settings: bundled defaults overlaid by the user's overrides (shallow merge).
/// Only the overrides are persisted, never the defaults.
pub struct UserSettings {
    defaults: &'static Map<String, Value>,
    overrides: Map<String, Value>,
}

/// The bundled defaults, parsed once per process (settings reads are hot: feed polls,
/// uploads, the full-text worker). Expect is safe: the JSON is compiled in.
fn bundled_defaults() -> &'static Map<String, Value> {
    static DEFAULTS: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    DEFAULTS.get_or_init(|| {
        parse_obj(BUNDLED_DEFAULTS).expect("bundled default_settings.json is a JSON object")
    })
}

impl UserSettings {
    /// Load overrides from `data_dir()/user_settings.json` over the bundled defaults.
    /// A missing user file yields no overrides (pure defaults).
    pub fn load() -> Result<Self> {
        let defaults = bundled_defaults();
        let path = data_dir().join(USER_SETTINGS_FILE);
        let overrides = match std::fs::read_to_string(&path) {
            Ok(s) => parse_obj(&s)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            defaults,
            overrides,
        })
    }

    /// Override value if set, else the bundled default. `None` if the key exists nowhere.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.overrides.get(key).or_else(|| self.defaults.get(key))
    }

    /// The effective settings: defaults with overrides layered on top.
    pub fn all(&self) -> Map<String, Value> {
        let mut merged = (*self.defaults).clone();
        for (k, v) in &self.overrides {
            merged.insert(k.clone(), v.clone());
        }
        merged
    }

    /// The effective settings with every secret replaced by its `<KEY>_SET` flag.
    /// Every surface that returns settings uses this, never `all()`.
    pub fn redacted(&self) -> Map<String, Value> {
        let env: Vec<(&str, bool)> = ENV_SECRET_KEYS
            .iter()
            .map(|&k| (k, env::var(k).is_ok_and(|v| !v.is_empty())))
            .collect();
        redact_secrets(self.all(), &env)
    }

    /// Set an override and persist immediately (write-through). Refuses a
    /// `<secret>_SET` key: those are computed by `redacted`, never stored.
    pub fn set(&mut self, key: impl Into<String>, value: Value) -> Result<()> {
        let key = key.into();
        if is_redaction_flag(&key) {
            return Err(CoreError::BadRequest(format!(
                "'{key}' is a read-only redaction flag; set '{}' instead",
                &key[..key.len() - REDACTION_SUFFIX.len()]
            )));
        }
        self.overrides.insert(key, value);
        self.save()
    }

    /// Set an override from a raw string: parsed as JSON when valid, else stored verbatim;
    /// returns what was stored. Shared by `linxiv settings update` and MCP `update_setting`.
    pub fn set_from_str(&mut self, key: impl Into<String>, raw: String) -> Result<Value> {
        let parsed = serde_json::from_str::<Value>(&raw).unwrap_or(Value::String(raw));
        self.set(key, parsed.clone())?;
        Ok(parsed)
    }

    /// Persist only the overrides (pretty-printed).
    pub fn save(&self) -> Result<()> {
        let path = data_dir().join(USER_SETTINGS_FILE);
        let body = serde_json::to_string_pretty(&self.overrides)?;
        std::fs::write(path, body)?;
        Ok(())
    }

    /// `pdf_save_limit_mb` as bytes — the TOTAL cap across all managed PDFs, checked by
    /// every new-PDF write path. Non-positive or non-integer falls back to 1024 MiB, so
    /// a hand-edited settings file can't disable the cap.
    pub fn pdf_save_limit_bytes(&self) -> u64 {
        let mb = self
            .get("pdf_save_limit_mb")
            .and_then(Value::as_i64)
            .filter(|&v| v > 0)
            .unwrap_or(1024) as u64;
        mb.saturating_mul(1024 * 1024)
    }

    /// Days `RSS_CACHE_ENTRY` rows are kept; also floors `rss::prune_dismissed`'s VER and
    /// DOI cutoffs, so a dismissal outlives the entry it hides. Defaults to 30.
    pub fn rss_cache_retention_days(&self) -> i64 {
        self.get("rss_cache_retention_days")
            .and_then(Value::as_i64)
            .filter(|&v| v > 0)
            .unwrap_or(30)
    }

    /// Whether `resolve_from_extracted` may make its one lookup to confirm a text-scanned
    /// arXiv id/DOI as dedupe identity. Does not gate enrichment. Defaults true.
    pub fn pdf_import_verify_identity_enabled(&self) -> bool {
        self.get("pdf_import_verify_identity_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }
}

/// Secrets also read from the process env: their flag is always present and
/// true when either the stored value or the env var is non-empty.
pub const ENV_SECRET_KEYS: [&str; 2] = ["GEMINI_API_KEY", "OPENAI_API_KEY"];

/// Appended to a secret's key to name its presence flag.
pub const REDACTION_SUFFIX: &str = "_SET";

/// Secret key: a non-leading `_`-segment `KEY` or `TOKEN`, or a trailing `_hash`
/// (case-insensitive). A redaction flag (`<secret>_SET`) is not itself a secret.
pub fn is_secret_key(key: &str) -> bool {
    !is_redaction_flag(key) && matches_secret_pattern(key)
}

/// `<secret>_SET`: the computed flag `redacted` emits in a secret's place.
pub fn is_redaction_flag(key: &str) -> bool {
    key.len() > REDACTION_SUFFIX.len()
        && key.is_char_boundary(key.len() - REDACTION_SUFFIX.len())
        && key[key.len() - REDACTION_SUFFIX.len()..].eq_ignore_ascii_case(REDACTION_SUFFIX)
        && matches_secret_pattern(&key[..key.len() - REDACTION_SUFFIX.len()])
}

fn matches_secret_pattern(key: &str) -> bool {
    let mut segs = key.split('_').skip(1).peekable();
    while let Some(seg) = segs.next() {
        let last = segs.peek().is_none();
        if seg.eq_ignore_ascii_case("key")
            || seg.eq_ignore_ascii_case("token")
            || (last && seg.eq_ignore_ascii_case("hash"))
        {
            return true;
        }
    }
    false
}

/// Drop stored flags, then replace each secret with an appended `<KEY>_SET`
/// bool: env-backed keys (`env`) first in their order, then the rest in map order.
pub fn redact_secrets(
    mut settings: Map<String, Value>,
    env: &[(&str, bool)],
) -> Map<String, Value> {
    settings.retain(|k, _| !is_redaction_flag(k));
    let present = |v: Option<Value>| v.is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
    for (key, in_env) in env {
        let stored = present(settings.shift_remove(*key));
        settings.insert(
            format!("{key}{REDACTION_SUFFIX}"),
            Value::Bool(stored || *in_env),
        );
    }
    let secrets: Vec<String> = settings
        .keys()
        .filter(|k| is_secret_key(k))
        .cloned()
        .collect();
    for key in secrets {
        let stored = present(settings.shift_remove(&key));
        settings.insert(format!("{key}{REDACTION_SUFFIX}"), Value::Bool(stored));
    }
    settings
}

fn parse_obj(s: &str) -> Result<Map<String, Value>> {
    Ok(serde_json::from_str(s)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test: env-var mutation is process-global, so keep all data_dir-touching assertions
    // sequential in a single function to avoid races with the test runner's threads.
    #[test]
    fn data_dir_settings_roundtrip() {
        // Default (no env): byte-matches Tauri's app_data_dir leaf.
        env::remove_var(ENV_DATA_DIR);
        assert_eq!(
            data_dir().file_name().unwrap().to_str().unwrap(),
            APP_IDENTIFIER
        );
        // And the whole path, not just the leaf.
        let expect = BaseDirs::new().unwrap().data_dir().join(APP_IDENTIFIER);
        assert_eq!(data_dir(), expect);

        // Redirect to a scratch dir and init it.
        let scratch = env::temp_dir().join(format!("linxiv-cfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        env::set_var(ENV_DATA_DIR, &scratch);
        assert_eq!(data_dir(), scratch);
        let made = init_data_dir().unwrap();
        assert!(made.is_dir());
        assert_eq!(db_path(), scratch.join("papers.db"));
        assert_eq!(pdf_dir(), scratch.join("pdfs"));
        assert_eq!(vault_dir(), scratch.join("vaults"));

        // Defaults present; no user file yet.
        let s = UserSettings::load().unwrap();
        assert_eq!(s.get("pdf_save_limit_mb").unwrap().as_i64().unwrap(), 1024);
        assert!(s.get("tex_rendering_enabled").unwrap().as_bool().unwrap());
        assert_eq!(s.rss_cache_retention_days(), 30);
        assert!(s.pdf_import_verify_identity_enabled());
        assert!(s.get("nope").is_none());

        // Override + save persists ONLY the override, then reloads merged.
        let mut s = s;
        s.set("pdf_save_limit_mb", Value::from(42)).unwrap();
        let raw: Map<String, Value> = serde_json::from_str(
            &std::fs::read_to_string(scratch.join(USER_SETTINGS_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(raw.len(), 1);
        assert_eq!(raw["pdf_save_limit_mb"], Value::from(42));

        // Override flips it off; falls back to true if the stored value isn't a bool.
        s.set("pdf_import_verify_identity_enabled", Value::from(false))
            .unwrap();
        assert!(!UserSettings::load()
            .unwrap()
            .pdf_import_verify_identity_enabled());
        s.set(
            "pdf_import_verify_identity_enabled",
            Value::from("not a bool"),
        )
        .unwrap();
        assert!(UserSettings::load()
            .unwrap()
            .pdf_import_verify_identity_enabled());

        let s = UserSettings::load().unwrap();
        assert_eq!(s.get("pdf_save_limit_mb").unwrap().as_i64().unwrap(), 42);
        // Untouched default still resolves through the merge.
        assert!(s.all()["tex_rendering_enabled"].as_bool().unwrap());

        // openalex_mailto precedence: unset env -> settings override; a set env wins.
        env::remove_var("OPENALEX_MAILTO");
        assert_eq!(openalex_mailto(), "");
        let mut s = s;
        s.set("OPENALEX_MAILTO", Value::from("settings@example.org"))
            .unwrap();
        assert_eq!(openalex_mailto(), "settings@example.org");
        env::set_var("OPENALEX_MAILTO", "env@example.org");
        assert_eq!(openalex_mailto(), "env@example.org");
        // Empty env var is treated as unset, not as an override of the settings value.
        env::set_var("OPENALEX_MAILTO", "");
        assert_eq!(openalex_mailto(), "settings@example.org");
        env::remove_var("OPENALEX_MAILTO");

        // redacted(): stored secrets never leave; flags can't be stored.
        env::remove_var("GEMINI_API_KEY");
        env::remove_var("OPENAI_API_KEY");
        s.set("ANTHROPIC_API_KEY", Value::from("sk-ant")).unwrap();
        s.set("p2p_relay_auth_token", Value::from("relay")).unwrap();
        let r = UserSettings::load().unwrap().redacted();
        assert!(!serde_json::to_string(&r).unwrap().contains("sk-ant"));
        assert_eq!(r["ANTHROPIC_API_KEY_SET"], Value::Bool(true));
        assert_eq!(r["p2p_relay_auth_token_SET"], Value::Bool(true));
        assert_eq!(r["GEMINI_API_KEY_SET"], Value::Bool(false));
        assert_eq!(r["pdf_save_limit_mb"], Value::from(42));
        env::set_var("GEMINI_API_KEY", "g");
        assert_eq!(s.redacted()["GEMINI_API_KEY_SET"], Value::Bool(true));
        env::remove_var("GEMINI_API_KEY");
        assert!(matches!(
            s.set("ANTHROPIC_API_KEY_SET", Value::Bool(false)),
            Err(CoreError::BadRequest(_))
        ));
        assert_eq!(
            UserSettings::load().unwrap().get("ANTHROPIC_API_KEY"),
            Some(&Value::from("sk-ant"))
        );

        let _ = std::fs::remove_dir_all(&scratch);
        env::remove_var(ENV_DATA_DIR);
    }

    #[test]
    fn secret_pattern_matches_keys_tokens_hashes_case_insensitively() {
        for k in [
            "GEMINI_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "NCBI_API_KEY",
            "GENAI_API_KEY_TAG_GEN",
            "web_mcp_token_hash",
            "p2p_relay_auth_token",
            "some_Token_value",
            "a_key_b",
            "x_HASH",
            "lower_key",
        ] {
            assert!(is_secret_key(k), "{k} should be secret");
        }
        for k in [
            "pdf_save_limit_mb",
            "home_feed_url",
            "keyboard",
            "token",
            "hash_seed",
            "monkey",
            "sort_keys",
            "relay_tokens",
            "x_hash_y",
            "GEMINI_API_KEY_SET",
            "p2p_relay_auth_token_SET",
            "web_mcp_token_hash_set",
        ] {
            assert!(!is_secret_key(k), "{k} should not be secret");
        }
        assert!(is_redaction_flag("GEMINI_API_KEY_SET"));
        assert!(is_redaction_flag("web_mcp_token_hash_set"));
        assert!(!is_redaction_flag("theme_SET"));
        assert!(!is_redaction_flag("_SET"));
    }

    #[test]
    fn redact_keeps_route_shape_and_hides_every_secret() {
        let base: Map<String, Value> = serde_json::from_str(
            r#"{"GEMINI_API_KEY":"g","theme":"dark","OPENAI_API_KEY":"",
                "NCBI_API_KEY":"n","web_mcp_token_hash":"h","p2p_relay_auth_token":"",
                "GENAI_API_KEY_TAG_GEN":"t","ANTHROPIC_API_KEY":null,
                "GEMINI_API_KEY_SET":false,"theme_SET":1}"#,
        )
        .unwrap();
        let env = [("GEMINI_API_KEY", false), ("OPENAI_API_KEY", true)];
        let out = redact_secrets(base, &env);
        assert_eq!(
            serde_json::to_string(&out).unwrap(),
            concat!(
                r#"{"theme":"dark","theme_SET":1,"GEMINI_API_KEY_SET":true,"OPENAI_API_KEY_SET":true,"#,
                r#""NCBI_API_KEY_SET":true,"web_mcp_token_hash_SET":true,"p2p_relay_auth_token_SET":false,"#,
                r#""GENAI_API_KEY_TAG_GEN_SET":true,"ANTHROPIC_API_KEY_SET":false}"#
            )
        );
        // Env-backed flags appear even when nothing is stored.
        let out = redact_secrets(Map::new(), &[("GEMINI_API_KEY", false)]);
        assert_eq!(
            serde_json::to_string(&out).unwrap(),
            r#"{"GEMINI_API_KEY_SET":false}"#
        );
    }
}
