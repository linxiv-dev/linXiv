//! version_monitor — polling sources for new versions, separate from the
//! opportunistic capture that happens on refetch. Each pass checks the stalest N
//! saved papers of sources that have versions (tracked per-root in VERSION_CHECK) and records any version
//! newer than the max already stored via the EXISTING write path
//! (`write_paper_version_in_tx`, what `save_paper_metadata` wraps).
//!
//! The `version check` op runs one pass as single flight on `CHECK` →
//! `stale_candidates` → one `fetch_latest` → `apply_results`.
//! Everything but that one network hop is sync + unit-testable offline.

use clap::Args;
use junc_opt::{Select, Update};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::Mutex;
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{OkReceipt, PaperMetadata, Status};
use crate::op::{register_op, up_to, Host, Op};
use crate::service::paper::{resolve_source_fk, GivenId};
use crate::service::source::env;
use crate::sources;
use crate::storage::db::transaction;
use crate::storage::queries::paper as store;
use crate::storage::queries::version_check;
pub use crate::storage::queries::version_check::{Candidate, NewVersion, MAX_VERSION_CHECK_BATCH};
use crate::storage::query::DbStatement;

// ponytail: process-wide flag, per-DB slot if one process ever serves several DBs.
pub static CHECK: Mutex<()> = Mutex::const_new(());

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct VersionCheckResponse {
    pub checked: usize,
    pub new_versions: Vec<NewVersion>,
}

/// The stalest `limit` papers of the sources that have versions.
pub fn stale_candidates(conn: &Connection, limit: i64) -> Result<Vec<Candidate>> {
    let prefixes: Vec<&str> = sources::all()
        .iter()
        .filter(|s| s.versions.is_some())
        .map(|s| s.id_prefix)
        .collect();
    version_check::stale_candidates(conn, limit, &prefixes)
}

/// Newest metadata for the candidates, one request per source batch. Hold no DB
/// lock across it.
pub async fn fetch_latest(candidates: &[Candidate]) -> Result<Vec<PaperMetadata>> {
    let mut fetched = Vec::new();
    for source in sources::all() {
        let Some(versions) = &source.versions else {
            continue;
        };
        let ids: Vec<String> = candidates
            .iter()
            .map(|c| &c.source_id)
            .filter(|id| sources::of_id(id) == Some(*source))
            .cloned()
            .collect();
        for batch in ids.chunks(versions.max_batch) {
            fetched.extend((versions.latest)(env().ctx(*source), batch.to_vec()).await?);
        }
    }
    Ok(fetched)
}

/// Process one candidate: for active, resolvable roots save any newer version and
/// record the check (new version or None). Deleted/inactive roots skip both, as
/// does an error — leaving the candidate at the front of the staleness queue.
fn process_candidate(
    conn: &mut Connection,
    cand: &Candidate,
    fetched: &[PaperMetadata],
) -> Result<Option<NewVersion>> {
    let Some(root) = store::RootById {
        source_id: &cand.source_id,
    }
    .row(conn)?
    else {
        return Ok(None);
    };
    if root.status != Status::Active {
        return Ok(None);
    }
    let newer = fetched
        .iter()
        .find(|m| m.source_id == cand.source_id)
        .filter(|m| m.version > cand.known_version);
    if let Some(m) = newer {
        // Save + flag as one transaction: either both land or neither does, so a
        // crash can't raise known_version with the discovery unflagged.
        transaction(conn, |tx| {
            store::write_paper_version_in_tx(tx, m, None)?;
            version_check::Check {
                source_fk: root.source_fk,
                new_version: Some(m.version),
            }
            .execute(tx)
        })?;
        let result = NewVersion {
            source_fk: root.source_fk,
            source_id: cand.source_id.clone(),
            title: m.title.clone(),
            version: m.version,
        };
        return Ok(Some(result));
    }
    version_check::Check {
        source_fk: root.source_fk,
        new_version: None,
    }
    .execute(conn)?;
    Ok(None)
}

/// Apply one pass's fetched metadata: capture each candidate's newer-than-known
/// version and record the check; per-candidate errors are logged and swallowed.
pub fn apply_results(
    conn: &mut Connection,
    candidates: &[Candidate],
    fetched: &[PaperMetadata],
) -> Result<Vec<NewVersion>> {
    let mut found = Vec::new();
    for cand in candidates {
        match process_candidate(conn, cand, fetched) {
            Ok(Some(new_version)) => found.push(new_version),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("error checking candidate {}: {}", cand.source_id, e);
            }
        }
    }
    Ok(found)
}

/// Poll sources for new versions of the stalest saved papers
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/versions/check", verb = check, run = check, remote = Provider,
     alias(versions, check), alias(mcp = check_versions))]
pub struct VersionCheck {
    /// Papers to poll in this pass (1 to 100)
    #[arg(long, default_value_t = crate::op::twenty())]
    #[serde(default = "crate::op::twenty")]
    #[ts(as = "Option<i64>", optional)]
    pub limit: i64,
}

/// One pass: candidates, the source calls with no DB lock held, then apply.
pub async fn check(host: Host, p: VersionCheck) -> Result<VersionCheckResponse> {
    let limit = up_to(MAX_VERSION_CHECK_BATCH, "limit must be", p.limit)?;
    let (checked, new_versions, ()) = crate::op::pass(
        &host,
        (&CHECK, "version check already in progress"),
        move |conn| stale_candidates(conn, limit),
        async |candidates| Ok((fetch_latest(candidates).await?, ())),
        |conn, candidates, fetched: &Vec<_>| apply_results(conn, candidates, fetched),
    )
    .await?;
    Ok(VersionCheckResponse {
        checked,
        new_versions,
    })
}

/// List papers with an unacknowledged new version
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/versions/new", verb = new, remote = Read,
     reply = NewVersionsResponse { new_versions },
     alias(versions, new), alias(mcp = list_new_versions))]
#[table("VERSION_CHECK")]
#[row(NewVersion)]
#[join("PAPER_ROOTS", "PAPER_ROOTS.SOURCE_FK", "VERSION_CHECK.SOURCE_FK")]
#[join("PAPER", "PAPER.SOURCE_FK", "VERSION_CHECK.SOURCE_FK")]
#[filter("PAPER.VERSION = NEW_VERSION AND STATUS = :active")]
#[bind(active = Status::Active)]
#[order_by("LAST_CHECKED_AT DESC")]
#[limit(100)]
pub struct VersionNew {}

/// Clear the new-version flag on one paper
#[derive(Op, Update, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/versions/ack", verb = ack, remote = Write,
     check = resolve_source_fk(conn, &p.source_id.0).map(drop), reply = OkReceipt { ok: true },
     missing = CoreError::NotFound("no new version flagged for this paper".into()),
     alias(versions, ack), alias(mcp = ack_version))]
#[table("VERSION_CHECK")]
#[set("NEW_VERSION", "NULL")]
#[filter("NEW_VERSION IS NOT NULL")]
pub struct VersionAck {
    /// Paper source id (e.g. arxiv:2204.12985).
    #[serde(alias = "paper_id")]
    #[column("SOURCE_FK")]
    #[first_of("PAPER_ROOTS.SOURCE_ID")]
    pub source_id: GivenId,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_versions_take_no_params() {
        let decl = <VersionNew as ts_rs::TS>::decl(&ts_rs::Config::default());
        assert_eq!(decl, "type VersionNew = Record<symbol, never>;");
        assert!(!<VersionNew as DbStatement>::SQL.contains("'active'"));
    }

    fn ack(conn: &Connection, source_id: &str) -> bool {
        let source_id = GivenId(source_id.into());
        VersionAck { source_id }.execute(conn).unwrap() > 0
    }

    fn new_listed(conn: &Connection) -> Result<Vec<NewVersion>> {
        VersionNew {}.rows(conn)
    }
    use crate::test_support::{db, meta};

    fn save(conn: &mut Connection, source_id: &str, version: i64) {
        store::save_paper_metadata(conn, &meta(source_id, version), None).unwrap();
    }

    fn fk(conn: &Connection, source_id: &str) -> i64 {
        store::RootById { source_id }
            .row(conn)
            .unwrap()
            .unwrap()
            .source_fk
    }

    #[test]
    fn stale_candidates_selects_arxiv_never_checked_then_oldest() {
        let mut conn = db();
        save(&mut conn, "arxiv:a", 1);
        save(&mut conn, "arxiv:b", 2);
        save(&mut conn, "arxiv:c", 1);
        save(&mut conn, "local:x", 1); // non-arXiv: excluded
        save(&mut conn, "arxiv:gone", 1);
        store::soft_delete_paper(&mut conn, "arxiv:gone").unwrap(); // deleted: excluded

        // b checked long ago, c checked just now, a never checked.
        version_check::Check {
            source_fk: fk(&conn, "arxiv:b"),
            new_version: None,
        }
        .execute(&conn)
        .unwrap();
        conn.execute(
            "UPDATE VERSION_CHECK SET LAST_CHECKED_AT = '2000-01-01 00:00:00' WHERE SOURCE_FK = ?1",
            [fk(&conn, "arxiv:b")],
        )
        .unwrap();
        version_check::Check {
            source_fk: fk(&conn, "arxiv:c"),
            new_version: None,
        }
        .execute(&conn)
        .unwrap();

        let ids: Vec<String> = stale_candidates(&conn, 10)
            .unwrap()
            .into_iter()
            .map(|c| c.source_id)
            .collect();
        assert_eq!(ids, vec!["arxiv:a", "arxiv:b", "arxiv:c"]);

        // known_version is the max stored version; limit is respected.
        let top = stale_candidates(&conn, 1).unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].source_id, "arxiv:a");
        assert_eq!(top[0].known_version, 1);
    }

    #[test]
    fn apply_results_captures_only_newer_and_rotates_all() {
        let mut conn = db();
        save(&mut conn, "arxiv:up", 1);
        save(&mut conn, "arxiv:same", 3);
        save(&mut conn, "arxiv:silent", 1); // arXiv returns nothing for it

        let cands = stale_candidates(&conn, 10).unwrap();
        let fetched = vec![meta("arxiv:up", 2), meta("arxiv:same", 3)];
        let found = apply_results(&mut conn, &cands, &fetched).unwrap();

        // Only the strictly-newer version was captured + flagged.
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].source_id, "arxiv:up");
        assert_eq!(found[0].version, 2);
        assert_eq!(
            crate::test_support::get_all_versions(&conn, "arxiv:up")
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            crate::test_support::get_all_versions(&conn, "arxiv:same")
                .unwrap()
                .len(),
            1
        );

        // Every candidate (even the unanswered one) got LAST_CHECKED_AT, so a
        // fresh never-checked paper now outranks all three.
        save(&mut conn, "arxiv:fresh", 1);
        let next = stale_candidates(&conn, 1).unwrap();
        assert_eq!(next[0].source_id, "arxiv:fresh");

        // The discovery is listed until acked; a later no-news pass keeps it.
        let listed = new_listed(&conn).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].source_id, "arxiv:up");
        assert_eq!(listed[0].version, 2);
        version_check::Check {
            source_fk: fk(&conn, "arxiv:up"),
            new_version: None,
        }
        .execute(&conn)
        .unwrap();
        assert_eq!(new_listed(&conn).unwrap().len(), 1);

        assert!(ack(&conn, "arxiv:up"));
        assert!(new_listed(&conn).unwrap().is_empty());
        assert!(!ack(&conn, "arxiv:up"));
    }

    #[test]
    fn apply_results_skips_deleted_candidates_no_fk_crash() {
        let mut conn = db();
        save(&mut conn, "arxiv:live", 1);
        save(&mut conn, "arxiv:deleted", 1);

        let cands = stale_candidates(&conn, 10).unwrap();
        assert_eq!(cands.len(), 2);

        // Delete one root's row (CASCADE deletes VERSION_CHECK and PAPER dependents).
        conn.execute(
            "DELETE FROM PAPER_ROOTS WHERE SOURCE_ID = ?1",
            ["arxiv:deleted"],
        )
        .unwrap();

        // apply_results with metadata for both: should skip the deleted one, not crash.
        let fetched = vec![meta("arxiv:live", 2), meta("arxiv:deleted", 2)];
        let found = apply_results(&mut conn, &cands, &fetched).unwrap();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].source_id, "arxiv:live");
        assert_eq!(found[0].version, 2);
    }

    #[test]
    fn limit_validation_and_single_flight_guard() {
        let checked = |limit| up_to(MAX_VERSION_CHECK_BATCH, "", limit);
        assert!(checked(0).is_err());
        assert!(checked(MAX_VERSION_CHECK_BATCH + 1).is_err());
        assert_eq!(checked(crate::op::twenty()).unwrap(), crate::op::twenty());

        let first = crate::op::single_flight(&CHECK, "busy").expect("slot free");
        assert!(
            crate::op::single_flight(&CHECK, "busy").is_err(),
            "second claim while held"
        );
        drop(first);
        assert!(
            crate::op::single_flight(&CHECK, "busy").is_ok(),
            "slot released on drop"
        );
    }

    /// Real transaction, not just careful ordering: if the second write in the
    /// pair (the Check insert) fails, the first (the version save) is rolled back
    /// too, instead of being left committed with the flag never set.
    #[test]
    fn save_and_record_check_are_one_atomic_transaction() {
        let mut conn = db();
        save(&mut conn, "arxiv:x", 1);
        let good_fk = fk(&conn, "arxiv:x");
        let bad_fk = good_fk + 999; // no matching PAPER_ROOTS row -> FK violation

        let m = meta("arxiv:x", 2);
        let result = crate::storage::db::transaction(&mut conn, |tx| {
            store::write_paper_version_in_tx(tx, &m, None)?;
            version_check::Check {
                source_fk: bad_fk,
                new_version: Some(m.version),
            }
            .execute(tx)
        });
        assert!(result.is_err());

        // The version write ran first but must not have survived the rollback.
        assert_eq!(
            crate::test_support::get_all_versions(&conn, "arxiv:x")
                .unwrap()
                .len(),
            1
        );
    }
}
