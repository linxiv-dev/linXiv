//! Output + error helpers: byte-stable JSON on stdout/stderr.
use std::fmt::Display;
use std::io::Write;

use serde::Serialize;

/// Pretty JSON (2-space indent) to stdout + trailing "\n".
pub fn output(v: &serde_json::Value) {
    let mut stdout = std::io::stdout();
    serde_json::to_writer_pretty(&mut stdout, v).expect("serialize value to stdout");
    let _ = stdout.write_all(b"\n");
}

/// Print `{"error": MSG}` to stderr and `exit(1)`, with the `": "` the error format keeps.
pub fn fail(msg: impl Display) -> ! {
    #[derive(Serialize)]
    struct Failed {
        error: String,
    }
    let mut line = serde_json::Serializer::with_formatter(Vec::new(), Spaced);
    let error = msg.to_string();
    Failed { error }
        .serialize(&mut line)
        .expect("serialize error");
    eprintln!("{}", String::from_utf8_lossy(&line.into_inner()));
    std::process::exit(1);
}

/// Compact JSON with a space after each `:`.
struct Spaced;

impl serde_json::ser::Formatter for Spaced {
    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        w.write_all(b": ")
    }
}
