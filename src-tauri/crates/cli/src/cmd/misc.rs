//! Group `misc` — the flat top-level commands `stats`, `categories`, `settings`.

use clap::Subcommand;
use serde_json::json;

use crate::ctx::Ctx;
use crate::output::output;

#[derive(Subcommand)]
pub enum SettingsCmd {
    // Route parity: `GET /api/settings`.
    /// Show all current settings
    Get,
    // Route parity: `PATCH /api/settings`.
    /// Set a setting value
    Update {
        key: String,
        /// New value (JSON-parsed if valid JSON, else string)
        value: String,
    },
}

// `service::stats` owns the envelope (includes `recent_papers`).
// Set JSON-parses the value, else keeps it as a string.
pub async fn settings(cmd: SettingsCmd, ctx: &mut Ctx) -> anyhow::Result<()> {
    match cmd {
        // Unredacted on purpose: a local operator tool (the web clone reads its
        // API keys and MCP token hash through it). Remote surfaces use `redacted()`.
        SettingsCmd::Get => output(&ctx.settings.all()),
        SettingsCmd::Update { key, value } => {
            let parsed = ctx.settings.set_from_str(key.clone(), value)?;
            output(&json!({ key: parsed }));
        }
    }
    Ok(())
}
