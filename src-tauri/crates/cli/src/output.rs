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
