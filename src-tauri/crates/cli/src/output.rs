//! Output + error helpers: byte-stable JSON on stdout/stderr, id resolution.
use std::fmt::Display;
use std::io::Write;

use serde::Serialize;

/// Pretty JSON (2-space indent) to stdout + trailing "\n".
pub fn output<T: Serialize>(v: &T) {
    let mut stdout = std::io::stdout();
    serde_json::to_writer_pretty(&mut stdout, v).expect("serialize value to stdout");
    let _ = stdout.write_all(b"\n");
}

/// Print `{"error": MSG}` to stderr and `exit(1)`. Built by hand (not the compact
/// `serde_json` form) to keep the `": "` separator in the byte-stable error format.
pub fn fail(msg: impl Display) -> ! {
    // serde_json handles the message-string escaping.
    let body = serde_json::to_string(&msg.to_string()).unwrap_or_else(|_| "\"\"".to_string());
    eprintln!("{{\"error\": {}}}", body);
    std::process::exit(1);
}

/// Canonicalize a bare CLI id: matched verbatim first, then under each provider
/// namespace, so DOI- and BibTeX-imported papers stay addressable.
pub fn as_source_id(conn: &rusqlite::Connection, raw: &str) -> String {
    linxiv_core::service::paper::canonical_source_id(conn, raw)
}

/// Resolve an optional CLI paper id to its SOURCE_FK; `Err(NotFound)` on a miss
/// (`main` routes it through `fail`, same `{"error": ...}` body).
pub fn resolve_source_fk(
    conn: &rusqlite::Connection,
    raw: Option<String>,
) -> anyhow::Result<Option<i64>> {
    Ok(match raw {
        Some(raw) => Some(linxiv_core::service::paper::resolve_source_fk(conn, &raw)?),
        None => None,
    })
}
