//! Subprocess integration tests for `paper fetch-source` and `paper set-text` via the real clap dispatch.
//! Both cases resolve before any network await, so neither needs a live connection.

use linxiv_core::service::paper as svc_paper;
use linxiv_core::storage;

mod common;
use common::{arxiv_meta, run};

#[test]
fn fetch_source_via_cli_dispatch() {
    let dir = std::env::temp_dir().join(format!(
        "linxiv-cli-fetch-source-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut conn = storage::open(&dir.join("papers.db")).unwrap();
    storage::init_db(&conn).unwrap();

    // Already indexed: fetch-source without --force should report indexed: false.
    svc_paper::save_paper_metadata(
        &mut conn,
        &arxiv_meta("arxiv:already", 1, "http://arxiv.org/pdf/1v1"),
        None,
    )
    .unwrap();
    svc_paper::set_full_text(&mut conn, "arxiv:already", 1, "already have this").unwrap();

    // Abs-only URL: no /pdf/ source URL to derive a tarball from.
    svc_paper::save_paper_metadata(
        &mut conn,
        &arxiv_meta("arxiv:absonly", 1, "http://arxiv.org/abs/2v1"),
        None,
    )
    .unwrap();
    drop(conn);

    let output = run(&dir, &["paper", "fetch-source", "arxiv:already"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "stderr: {:?}", output.stderr);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("expected valid JSON");
    assert_eq!(json["indexed"], false);

    let output = run(&dir, &["paper", "fetch-source", "arxiv:absonly"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let json: serde_json::Value = serde_json::from_str(&stderr).expect("expected valid JSON");
    assert!(json["error"].is_string());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_text_indexes_a_local_paper() {
    let dir = std::env::temp_dir().join(format!("linxiv-cli-set-text-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut conn = storage::open(&dir.join("papers.db")).unwrap();
    storage::init_db(&conn).unwrap();
    let mut meta = arxiv_meta("local:abc", 1, "");
    meta.url = None;
    svc_paper::save_paper_metadata(&mut conn, &meta, None).unwrap();
    drop(conn);

    let body = dir.join("body.tex");
    std::fs::write(&body, "the rare word zymurgy").unwrap();
    let empty = dir.join("empty.tex");
    std::fs::write(&empty, "  \n").unwrap();

    let output = run(
        &dir,
        &["paper", "set-text", "local:abc", body.to_str().unwrap()],
    );
    assert!(output.status.success(), "stderr: {:?}", output.stderr);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["indexed"], true);
    assert_eq!(json["chars"], 21);

    // Empty input never clobbers the indexed body.
    assert!(!run(
        &dir,
        &["paper", "set-text", "local:abc", empty.to_str().unwrap()]
    )
    .status
    .success());

    let output = run(&dir, &["paper", "search", "zymurgy"]);
    assert!(output.status.success(), "stderr: {:?}", output.stderr);
    assert!(String::from_utf8_lossy(&output.stdout).contains("local:abc"));

    let _ = std::fs::remove_dir_all(&dir);
}
