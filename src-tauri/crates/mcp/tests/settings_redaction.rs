//! `settings_get` over stdio against the built binary: stored secrets never
//! appear in the tool result, only their `<KEY>_SET` flags.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::Value;

#[test]
fn get_settings_redacts_every_stored_secret() {
    let dir = std::env::temp_dir().join(format!("linxiv-mcp-redact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("user_settings.json"),
        r#"{"ANTHROPIC_API_KEY":"sk-secret-a","GENAI_API_KEY_TAG_GEN":"sk-secret-b",
            "NCBI_API_KEY":"sk-secret-c","web_mcp_token_hash":"sk-secret-d",
            "p2p_relay_auth_token":"sk-secret-e","GEMINI_API_KEY":"sk-secret-f",
            "home_feed_url":"https://feed"}"#,
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_linxiv-mcp"))
        .env("LINXIV_DATA_DIR", &dir)
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut send = |line: &str| writeln!(stdin, "{line}").unwrap();
    send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
    );
    send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    send(
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"settings_get","arguments":{}}}"#,
    );
    let reply: Value = loop {
        let msg: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        if msg["id"] == 2 {
            break msg;
        }
    };
    child.kill().ok();
    child.wait().ok();
    let _ = std::fs::remove_dir_all(&dir);

    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("sk-secret"), "secret leaked: {text}");
    let settings: Value = serde_json::from_str(text).unwrap();
    for key in [
        "ANTHROPIC_API_KEY",
        "GENAI_API_KEY_TAG_GEN",
        "NCBI_API_KEY",
        "web_mcp_token_hash",
        "p2p_relay_auth_token",
        "GEMINI_API_KEY",
    ] {
        assert!(settings.get(key).is_none(), "{key} present");
        assert_eq!(
            settings[format!("{key}_SET")],
            Value::Bool(true),
            "{key}_SET"
        );
    }
    assert_eq!(settings["OPENAI_API_KEY_SET"], Value::Bool(false));
    assert_eq!(settings["home_feed_url"], "https://feed");
}
