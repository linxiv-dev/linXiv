//! Output + error helpers: byte-stable JSON on stdout/stderr.
use std::fmt::Display;
use std::io::Write;

/// Pretty JSON (2-space indent) to stdout + trailing "\n".
pub fn output(v: &serde_json::Value) {
    let mut stdout = std::io::stdout();
    serde_json::to_writer_pretty(&mut stdout, v).expect("serialize value to stdout");
    let _ = stdout.write_all(b"\n");
}

/// Print `{"error": MSG}` to stderr and `exit(1)`, with the `": "` the error format keeps.
pub fn fail(msg: impl Display) -> ! {
    let error = serde_json::to_string(&msg.to_string()).expect("serialize error");
    eprintln!("{{\"error\": {error}}}");
    std::process::exit(1);
}
