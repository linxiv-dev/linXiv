//! VERSION_CHECK queries — per-root version-poll bookkeeping (one row per
//! PAPER_ROOTS root: LAST_CHECKED_AT + un-acknowledged NEW_VERSION flag). The
//! poll pass, and the list and ack ops' statements, are in `service::version_monitor`.

use junc_opt::{FromRow, Insert, Select};
use rusqlite::Connection;
use serde::Serialize;

use crate::error::Result;
use crate::models::Status;
use crate::storage::query::DbStatement;

pub const MAX_VERSION_CHECK_BATCH: i64 = 100;

/// One saved paper due for a check: its root + the newest stored version.
#[derive(FromRow)]
#[table("PAPER_ROOTS")]
pub struct Candidate {
    pub source_id: String,
    #[expr("(SELECT MAX(VERSION) FROM PAPER WHERE PAPER.SOURCE_FK = PAPER_ROOTS.SOURCE_FK)")]
    pub known_version: i64,
}

/// A newly discovered (and now captured) version, for the poll report / badge list.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, ts_rs::TS, FromRow)]
#[table("VERSION_CHECK")]
pub struct NewVersion {
    pub source_fk: i64,
    #[column("PAPER_ROOTS.SOURCE_ID")]
    pub source_id: String,
    #[column("PAPER.TITLE")]
    pub title: String,
    #[column("NEW_VERSION")]
    pub version: i64,
}

/// GLOB, not LIKE (LIKE is ASCII-case-insensitive).
#[derive(Select)]
#[table("PAPER_ROOTS")]
#[row(Candidate)]
#[filter("STATUS = :active")]
#[filter("EXISTS (SELECT 1 FROM PAPER WHERE PAPER.SOURCE_FK = PAPER_ROOTS.SOURCE_FK)")]
#[filter(
    "EXISTS (WITH wanted AS MATERIALIZED (SELECT value || '*' AS ids FROM json_each(:prefixes)) \
     SELECT 1 FROM wanted WHERE SOURCE_ID GLOB ids)"
)]
#[order_by(
    "(SELECT LAST_CHECKED_AT FROM VERSION_CHECK v WHERE v.SOURCE_FK = PAPER_ROOTS.SOURCE_FK)",
    "SOURCE_FK"
)]
struct StaleRoots<'a> {
    prefixes: &'a [&'a str],
    active: Status,
    #[limit]
    limit: i64,
}

/// One check: bump LAST_CHECKED_AT; set NEW_VERSION on a discovery, else keep
/// any still-unacknowledged flag from an earlier pass.
#[derive(Insert)]
#[table("VERSION_CHECK")]
#[set("LAST_CHECKED_AT", "datetime('now')")]
#[on_conflict(
    "SOURCE_FK",
    "LAST_CHECKED_AT = excluded.LAST_CHECKED_AT",
    "NEW_VERSION = COALESCE(excluded.NEW_VERSION, NEW_VERSION)"
)]
pub struct Check {
    pub source_fk: i64,
    pub new_version: Option<i64>,
}

/// The stalest `limit` active roots in the `prefixes` namespaces: never-checked
/// first (NULL sorts first), then oldest LAST_CHECKED_AT; version-less and
/// deleted roots excluded.
pub fn stale_candidates(
    conn: &Connection,
    limit: i64,
    prefixes: &[&str],
) -> Result<Vec<Candidate>> {
    StaleRoots {
        prefixes,
        active: Status::Active,
        limit: limit.clamp(1, MAX_VERSION_CHECK_BATCH),
    }
    .rows(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::paper::GivenId;
    use crate::service::version_monitor::VersionAck;
    use crate::service::version_monitor::VersionNew;
    use crate::test_support::{db, one, value};
    use rusqlite::params;

    /// Insert an active root + one PAPER row per version. Returns the SOURCE_FK.
    fn seed_root(conn: &Connection, source_id: &str, versions: &[i64]) -> i64 {
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES (?1)",
            [source_id],
        )
        .unwrap();
        let fk = conn.last_insert_rowid();
        for v in versions {
            conn.execute(
                "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK)
                 VALUES (?1, ?2, ?3, ?4)",
                params![source_id, v, format!("{source_id} v{v}"), fk],
            )
            .unwrap();
        }
        fk
    }

    fn candidate_ids(conn: &Connection) -> Vec<String> {
        stale_candidates(conn, MAX_VERSION_CHECK_BATCH, &["arxiv:"])
            .unwrap()
            .into_iter()
            .map(|c| c.source_id)
            .collect()
    }

    fn ack(conn: &Connection, source_fk: i64) -> Result<bool> {
        let root = "SELECT SOURCE_ID FROM PAPER_ROOTS WHERE SOURCE_FK = ?1";
        let source_id = conn.query_row(root, [source_fk], |r| r.get(0));
        let source_id = GivenId(source_id.unwrap_or_default());
        VersionAck { source_id }.changed(conn)
    }

    /// The `GLOB 'arxiv:*'` filter is an ANCHORED, CASE-SENSITIVE prefix match —
    /// this fails if GLOB is "simplified" back to the case-insensitive LIKE.
    /// Anchoring, case, and GLOB metacharacters in a stored id are all literal.
    #[test]
    fn stale_candidates_glob_is_anchored_case_sensitive_and_literal() {
        let conn = db();
        for id in ["arxiv:2401.00001", "arxiv:*"] {
            seed_root(&conn, id, &[1]);
        }
        for reject in [
            "ARXIV:2401.00002",             // LIKE would match this; GLOB must not
            "arXiv:2401.00003",             // the canonical arXiv branding spelling
            "doi:10.1000/arxiv:2401.00004", // contains the prefix, doesn't start with it
            "arxiv-sanity:2401.00005",      // near-miss prefix, no colon after `arxiv`
            "arxivlike:2401.00006",         // near-miss prefix, no separator at all
            "openalex:W123",
            "local:deadbeef",
            ":arxiv:2401.00007",  // prefix present but not at position 0
            "arxi?:2401.00001",   // `?` must not stand in for a character
            "[a]rxiv:2401.00002", // `[…]` must not act as a class
        ] {
            seed_root(&conn, reject, &[1]);
        }

        assert_eq!(
            candidate_ids(&conn),
            vec!["arxiv:2401.00001".to_string(), "arxiv:*".to_string()]
        );
    }

    /// Deleted roots and roots with no stored PAPER row are excluded,
    /// `known_version` is the newest stored version, and `limit` clamps into
    /// `1..=MAX_VERSION_CHECK_BATCH`.
    #[test]
    fn stale_candidates_filter_and_clamp_the_limit() {
        let conn = db();
        seed_root(&conn, "arxiv:kept", &[1, 3, 2]);
        seed_root(&conn, "arxiv:no-versions", &[]);
        let deleted = seed_root(&conn, "arxiv:deleted", &[1]);
        conn.execute(
            "UPDATE PAPER_ROOTS SET STATUS = 'deleted' WHERE SOURCE_FK = ?1",
            [deleted],
        )
        .unwrap();
        for id in ["arxiv:b", "arxiv:c"] {
            seed_root(&conn, id, &[1]);
        }

        let got = stale_candidates(&conn, MAX_VERSION_CHECK_BATCH, &["arxiv:"]).unwrap();
        assert_eq!(got.len(), 3, "deleted and version-less roots excluded");
        let kept = got.iter().find(|c| c.source_id == "arxiv:kept").unwrap();
        assert_eq!(kept.known_version, 3, "known_version must be MAX(VERSION)");

        assert_eq!(stale_candidates(&conn, 0, &["arxiv:"]).unwrap().len(), 1);
        assert_eq!(stale_candidates(&conn, -7, &["arxiv:"]).unwrap().len(), 1);
        assert_eq!(stale_candidates(&conn, 2, &["arxiv:"]).unwrap().len(), 2);
        assert_eq!(
            stale_candidates(&conn, i64::MAX, &["arxiv:"])
                .unwrap()
                .len(),
            3
        );
    }

    /// Never-checked roots come first, then the stalest LAST_CHECKED_AT; ties
    /// (including the never-checked bucket) break on SOURCE_FK so the rotation
    /// is deterministic rather than whatever order the join happens to emit.
    #[test]
    fn stale_candidates_orders_never_checked_first_then_stalest() {
        let conn = db();

        let recent = seed_root(&conn, "arxiv:recent", &[1]);
        let old = seed_root(&conn, "arxiv:old", &[1]);
        seed_root(&conn, "arxiv:fresh-a", &[1]);
        seed_root(&conn, "arxiv:fresh-b", &[1]);

        // datetime('now') has second resolution, so pin the timestamps explicitly
        // rather than relying on two Check inserts landing apart.
        for (fk, at) in [
            (recent, "2026-01-02 00:00:00"),
            (old, "2026-01-01 00:00:00"),
        ] {
            Check {
                source_fk: fk,
                new_version: None,
            }
            .execute(&conn)
            .unwrap();
            conn.execute(
                "UPDATE VERSION_CHECK SET LAST_CHECKED_AT = ?2 WHERE SOURCE_FK = ?1",
                params![fk, at],
            )
            .unwrap();
        }

        let got: Vec<String> = stale_candidates(&conn, MAX_VERSION_CHECK_BATCH, &["arxiv:"])
            .unwrap()
            .into_iter()
            .map(|c| c.source_id)
            .collect();
        assert_eq!(
            got,
            ["fresh-a", "fresh-b", "old", "recent"].map(|id| format!("arxiv:{id}"))
        );
    }

    /// A repeat check bumps LAST_CHECKED_AT but must not silently drop a flag the
    /// user hasn't acknowledged yet (the COALESCE in the upsert) — that's the
    /// difference between "you have a new version" and a badge that vanishes on
    /// the next poll pass.
    #[test]
    fn record_check_upserts_and_preserves_unacked_flag() {
        let conn = db();
        let fk = seed_root(&conn, "arxiv:2401.00001", &[1, 2]);

        Check {
            source_fk: fk,
            new_version: None,
        }
        .execute(&conn)
        .unwrap();
        let flag: Option<i64> = value(&conn, "SELECT NEW_VERSION FROM VERSION_CHECK");
        assert_eq!(flag, None);

        Check {
            source_fk: fk,
            new_version: Some(2),
        }
        .execute(&conn)
        .unwrap();
        conn.execute(
            "UPDATE VERSION_CHECK SET LAST_CHECKED_AT = '2026-01-01 00:00:00'",
            [],
        )
        .unwrap();

        // A later no-discovery pass keeps the un-acked 2 and still bumps the clock.
        Check {
            source_fk: fk,
            new_version: None,
        }
        .execute(&conn)
        .unwrap();
        let (flag, checked): (Option<i64>, String) = one(
            &conn,
            "SELECT NEW_VERSION, LAST_CHECKED_AT FROM VERSION_CHECK",
        );
        assert_eq!(flag, Some(2), "an un-acked flag must survive a quiet pass");
        assert_ne!(checked, "2026-01-01 00:00:00");

        // Exactly one row per root: the ON CONFLICT is an update, not an insert.
        let rows: i64 = value(&conn, "SELECT COUNT(*) FROM VERSION_CHECK");
        assert_eq!(rows, 1);
    }

    /// The badge list shows only un-acked discoveries on active roots whose new
    /// version was actually captured as a PAPER row, newest check first.
    #[test]
    fn list_new_versions_filters_and_orders() {
        let conn = db();

        let a = seed_root(&conn, "arxiv:a", &[1, 2]);
        let b = seed_root(&conn, "arxiv:b", &[1, 5]);
        let acked = seed_root(&conn, "arxiv:acked", &[1, 2]);
        let deleted = seed_root(&conn, "arxiv:deleted", &[1, 2]);
        let uncaptured = seed_root(&conn, "arxiv:uncaptured", &[1]);

        for (fk, v, at) in [
            (a, 2, "2026-01-01 00:00:00"),
            (b, 5, "2026-01-02 00:00:00"),
            (acked, 2, "2026-01-03 00:00:00"),
            (deleted, 2, "2026-01-04 00:00:00"),
            (uncaptured, 2, "2026-01-05 00:00:00"), // flagged, no PAPER row at v2
        ] {
            Check {
                source_fk: fk,
                new_version: Some(v),
            }
            .execute(&conn)
            .unwrap();
            conn.execute(
                "UPDATE VERSION_CHECK SET LAST_CHECKED_AT = ?2 WHERE SOURCE_FK = ?1",
                params![fk, at],
            )
            .unwrap();
        }
        assert!(ack(&conn, acked).unwrap());
        conn.execute(
            "UPDATE PAPER_ROOTS SET STATUS = 'deleted' WHERE SOURCE_FK = ?1",
            [deleted],
        )
        .unwrap();

        let got = VersionNew {}.rows(&conn).unwrap();
        assert_eq!(
            got.iter().map(|n| n.source_id.as_str()).collect::<Vec<_>>(),
            vec!["arxiv:b", "arxiv:a"],
            "newest check first; acked / deleted / uncaptured excluded"
        );
        assert_eq!(got[0].version, 5);
        assert_eq!(got[0].source_fk, b);
        assert_eq!(
            got[0].title, "arxiv:b v5",
            "title comes from the new version"
        );
    }

    #[test]
    fn ack_clears_once_and_reports_whether_it_did() {
        let conn = db();
        let fk = seed_root(&conn, "arxiv:2401.00001", &[1, 2]);

        assert!(!ack(&conn, fk).unwrap(), "no VERSION_CHECK row yet");
        Check {
            source_fk: fk,
            new_version: None,
        }
        .execute(&conn)
        .unwrap();
        assert!(!ack(&conn, fk).unwrap(), "row exists but nothing flagged");

        Check {
            source_fk: fk,
            new_version: Some(2),
        }
        .execute(&conn)
        .unwrap();
        assert!(ack(&conn, fk).unwrap());
        assert!(!ack(&conn, fk).unwrap(), "second ack is a no-op");
        assert!(VersionNew {}.rows(&conn).unwrap().is_empty());
        assert!(!ack(&conn, 9999).unwrap(), "unknown root");
    }

    /// VERSION_CHECK rows are per-root bookkeeping, not user data: hard-deleting
    /// the root must take the poll state with it (ON DELETE CASCADE), or the next
    /// root to reuse that SOURCE_FK inherits a stale flag.
    #[test]
    fn version_check_row_cascades_with_its_root() {
        let conn = db();
        let fk = seed_root(&conn, "arxiv:2401.00001", &[1, 2]);
        Check {
            source_fk: fk,
            new_version: Some(2),
        }
        .execute(&conn)
        .unwrap();

        conn.execute("DELETE FROM PAPER_ROOTS WHERE SOURCE_FK = ?1", [fk])
            .unwrap();

        let rows: i64 = value(&conn, "SELECT COUNT(*) FROM VERSION_CHECK");
        assert_eq!(rows, 0);
    }
}
