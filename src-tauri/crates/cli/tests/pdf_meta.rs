use std::process::Command;

fn pdf_meta(path: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_linxiv-cli"))
        .arg(linxiv_core::service::paper_import::PDF_META_SUBCOMMAND)
        .arg(path)
        .output()
        .expect("failed to run pdf-meta")
}

#[test]
fn pdf_meta_reports_missing_and_garbage_paths() {
    let missing = pdf_meta("/nonexistent/path/that/does/not/exist.pdf".as_ref());
    assert!(!missing.status.success());
    assert!(!String::from_utf8_lossy(&missing.stderr).is_empty());

    // Garbage file in the temp dir, PID-suffixed to avoid conflicts.
    let temp_file =
        std::env::temp_dir().join(format!("linxiv_test_garbage_{}.bin", std::process::id()));
    std::fs::write(&temp_file, b"not a pdf").expect("failed to write temp file");

    let output = pdf_meta(&temp_file);

    // Cleanup before assertions to remove temp file even if test fails.
    let _ = std::fs::remove_file(&temp_file);

    assert!(output.status.success());

    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("expected valid JSON");
    assert!(json["title"].is_null());
    assert!(json["authors"].is_null());
}
