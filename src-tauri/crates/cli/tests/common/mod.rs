use std::path::Path;
use std::process::{Command, Output};

use linxiv_core::models::PaperMetadata;

/// Run the CLI against `dir` with `args`.
pub fn run<S: AsRef<std::ffi::OsStr>>(dir: &Path, args: &[S]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_linxiv-cli"))
        .env("LINXIV_DATA_DIR", dir)
        .args(args)
        .output()
        .expect("failed to run linxiv-cli")
}

/// A minimal arXiv paper row, shared by the CLI dispatch tests.
#[allow(dead_code)]
pub fn arxiv_meta(source_id: &str, version: i64, url: &str) -> PaperMetadata {
    PaperMetadata {
        version,
        category: Some("cs.LG".into()),
        url: Some(url.into()),
        source: Some("arxiv".into()),
        ..PaperMetadata::new(
            source_id,
            "T",
            vec!["Alice".into()],
            "2024-01-01".parse().unwrap(),
            "s",
        )
    }
}
