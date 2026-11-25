//! The Member List (CONTEXT.md: Member): admitted devices, their roles and names.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::config;

/// A member's query role (CONTEXT.md: Member). `None` still grants relay
/// admission — presence on the list is the relay door, the role is the
/// query door.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    #[default]
    None,
    Read,
    ReadWrite,
    /// Reserved operator tier: no route grants it yet, `deny_reason` refuses it.
    Admin,
}

impl Role {
    /// Provider Access (CONTEXT.md): may this role make the node fetch from
    /// external providers (the `route/sources.rs` groups and the feed fetch)?
    /// read-write by default, read not.
    pub fn provider_access(self) -> bool {
        matches!(self, Role::ReadWrite)
    }
}

/// One Member List entry: an admitted device (p2p endpoint id) + its role,
/// plus attribution — an optional display name and the journal actor ids the
/// operator paired with it in the admin panel.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema, TS)]
#[serde(from = "MemberEntry")]
pub struct Member {
    pub id: String,
    pub role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actors: Vec<String>,
}

/// Wire forms: an object (`id` + optional `role`/`name`/`actors`), or a
/// pre-role bare string, which parses as role `none` — same relay admission,
/// no query rights.
#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum MemberEntry {
    Legacy(String),
    Full {
        id: String,
        #[serde(default)]
        role: Role,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        actors: Vec<String>,
    },
}

impl From<MemberEntry> for Member {
    fn from(entry: MemberEntry) -> Self {
        match entry {
            MemberEntry::Legacy(id) => Member {
                id,
                ..Default::default()
            },
            MemberEntry::Full {
                id,
                role,
                name,
                actors,
            } => Member {
                id,
                role,
                name,
                actors,
            },
        }
    }
}

/// 64 hex chars — an iroh endpoint id (ed25519 public key).
pub fn valid_endpoint_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Journal actor id (automerge `ActorId`): non-empty even-length hex,
/// bounded so hand-entered garbage can't bloat the list.
pub fn valid_actor_hex(s: &str) -> bool {
    !s.is_empty() && s.len() % 2 == 0 && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn member_list_path() -> PathBuf {
    config::data_dir().join("relay_allowlist.json")
}

/// Missing file => empty list (deny everyone). A present-but-unparseable file
/// is an error so access still denies (`unwrap_or_default`) while admin writes
/// refuse to clobber it — a botched hand-edit must not become an empty list.
pub fn load_members() -> Result<Vec<Member>, String> {
    match std::fs::read_to_string(member_list_path()) {
        Err(_) => Ok(Vec::new()),
        Ok(s) => parse_members(&s),
    }
}

fn parse_members(s: &str) -> Result<Vec<Member>, String> {
    serde_json::from_str(s)
        .map_err(|e| format!("relay_allowlist.json is unparseable ({e}); fix or delete it"))
}

/// Sibling tmp + rename, same atomic-write pattern as `sources/download.rs`.
/// Always writes the object form — a legacy file upgrades on first save.
pub fn save_members(list: &[Member]) -> std::io::Result<()> {
    let path = member_list_path();
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(list).unwrap_or_default())?;
    std::fs::rename(&tmp, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(id: &str, role: Role) -> Member {
        Member {
            id: id.to_string(),
            role,
            ..Default::default()
        }
    }

    #[test]
    fn member_list_parses_legacy_new_and_mixed_entries() {
        let id_a = "aa".repeat(32);
        let id_b = "bb".repeat(32);
        // Legacy bare strings => role none.
        let legacy: Vec<Member> = serde_json::from_str(&format!(r#"["{id_a}","{id_b}"]"#)).unwrap();
        assert_eq!(legacy, vec![m(&id_a, Role::None), m(&id_b, Role::None)]);
        // New objects, role optional (defaults to none), mixed with legacy.
        let mixed: Vec<Member> = serde_json::from_str(&format!(
            r#"[{{"id":"{id_a}","role":"read-write"}},{{"id":"{id_b}"}},"cc"]"#
        ))
        .unwrap();
        assert_eq!(
            mixed,
            vec![
                m(&id_a, Role::ReadWrite),
                m(&id_b, Role::None),
                m("cc", Role::None),
            ]
        );
        // Round trip is always the object form; absent name/actors stay absent.
        let json = serde_json::to_value(&mixed).unwrap();
        assert_eq!(
            json[0],
            serde_json::json!({"id": id_a, "role": "read-write"})
        );
        assert_eq!(json[2], serde_json::json!({"id": "cc", "role": "none"}));
        // Attribution fields parse and round trip.
        let named: Vec<Member> = serde_json::from_str(&format!(
            r#"[{{"id":"{id_a}","role":"read","name":"Ada","actors":["dd{}"]}}]"#,
            "ee".repeat(15)
        ))
        .unwrap();
        assert_eq!(named[0].name.as_deref(), Some("Ada"));
        assert_eq!(named[0].actors.len(), 1);
        let json = serde_json::to_value(&named).unwrap();
        assert_eq!(json[0]["name"], "Ada");
        assert!(json[0]["actors"].is_array());
    }

    #[test]
    fn actor_hex_validation() {
        assert!(valid_actor_hex(&"ab".repeat(16))); // random automerge actor
        assert!(valid_actor_hex("00ff"));
        assert!(!valid_actor_hex(""));
        assert!(!valid_actor_hex("abc")); // odd length
        assert!(!valid_actor_hex("zz"));
        assert!(!valid_actor_hex(&"ab".repeat(65))); // too long
    }

    #[test]
    fn corrupt_member_list_is_an_error_not_an_empty_list() {
        assert!(parse_members("{ not json").is_err());
        assert!(parse_members(r#"[{"role":"read"}]"#).is_err()); // no id
        assert!(parse_members(r#"[{"id":"aa","role":"owner"}]"#).is_err()); // bad role
                                                                            // `admin` parses (reserved tier) but `deny_reason` refuses it everywhere.
        assert_eq!(
            parse_members(r#"[{"id":"aa","role":"admin"}]"#).unwrap()[0].role,
            Role::Admin
        );
    }
}
