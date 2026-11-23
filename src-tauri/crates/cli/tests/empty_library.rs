//! The JSON weblx reads from the leaves that answer on an empty library.

use std::process::Command;

use serde_json::{json, Value};

#[test]
fn empty_library_json_has_the_keys_weblx_reads() {
    let dir = std::env::temp_dir().join(format!("linxiv-cli-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let run = |call: &str| -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_linxiv-cli"))
            .args(call.split(' '))
            .env("LINXIV_DATA_DIR", &dir)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "`{call}`: {err}");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("`{call}`: {e}"))
    };
    for call in [
        "author list",
        "categories",
        "list",
        "note list",
        "project list",
        "tag list-all",
    ] {
        assert_eq!(run(call), json!([]), "`{call}`");
    }
    assert_eq!(run("trash list"), json!({"papers": [], "projects": []}));
    let stats = json!({
        "paper_count": 0,
        "tag_count": 0,
        "category_count": 0,
        "pdf_count": 0,
        "recent_papers": [],
    });
    assert_eq!(run("stats"), stats);
    let settings = run("settings get");
    for key in [
        "pdf_save_limit_mb",
        "tex_rendering_enabled",
        "rss_cache_retention_days",
        "search_history_enabled",
        "search_history_max",
        "full_text_worker_enabled",
    ] {
        assert!(settings.get(key).is_some(), "settings get: {key}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
