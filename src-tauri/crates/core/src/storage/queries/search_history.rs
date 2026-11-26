//! Recent-search-term autocomplete. The enabled flag and max-size cap live in
//! user_settings, so the caller gates `add_term` on the flag and passes
//! `max_history`. The suggestions are the `SearchHistory` op's statement.

use junc_opt::{Delete, Insert};
use rusqlite::Connection;

use crate::error::Result;
use crate::storage::query::DbStatement;

#[derive(Insert)]
#[table("SEARCH_HISTORY")]
#[set("USE_COUNT", "1")]
#[set("LAST_USED_AT", "datetime('now')")]
#[on_conflict(
    "TERM",
    "USE_COUNT = USE_COUNT + 1",
    "LAST_USED_AT = excluded.LAST_USED_AT"
)]
struct UsedTerm<'a> {
    term: &'a str,
}

/// All but the `kept` most recently used.
#[derive(Delete)]
#[table("SEARCH_HISTORY")]
#[filter(
    "HISTORY_ID NOT IN (SELECT HISTORY_ID FROM SEARCH_HISTORY \
     ORDER BY LAST_USED_AT DESC, USE_COUNT DESC LIMIT :kept)"
)]
struct OldTerms {
    kept: i64,
}

/// Upsert TERM (exact, case-sensitive `UNIQUE`), bump USE_COUNT, then
/// prune to the `max_history` most-recently-used rows. A blank term is a no-op.
pub fn add_term(conn: &Connection, term: &str, max_history: i64) -> Result<()> {
    let stripped = term.trim();
    if stripped.is_empty() {
        return Ok(());
    }
    UsedTerm { term: stripped }.execute(conn)?;
    OldTerms { kept: max_history }.execute(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::{Job, Op};
    use crate::service::search_state::SearchHistory;
    use crate::storage::{self, db};

    /// The history op's reply, run as a door runs it.
    fn get_suggestions(c: &mut Connection, prefix: &str, limit: i64) -> Vec<String> {
        let Job::Db(run) = SearchHistory::run(SearchHistory {
            prefix: prefix.into(),
            limit,
        }) else {
            unreachable!("a db op")
        };
        serde_json::from_value(run(c).unwrap()["suggestions"].take()).unwrap()
    }

    fn conn() -> Connection {
        let c = db::open_in_memory().unwrap();
        storage::init_db(&c).unwrap();
        c
    }

    #[test]
    fn blank_term_and_prefix_are_noops() {
        let mut c = conn();
        add_term(&c, "   ", 200).unwrap();
        let cnt: i64 = c
            .query_row("SELECT COUNT(*) FROM SEARCH_HISTORY", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 0);
        assert_eq!(get_suggestions(&mut c, "  ", 10), Vec::<String>::new());
    }

    #[test]
    fn prefix_match_is_case_insensitive_ranked_by_use_count() {
        let mut c = conn();
        add_term(&c, "Manifold learning", 200).unwrap();
        add_term(&c, "manifold hypothesis", 200).unwrap();
        add_term(&c, "manifold hypothesis", 200).unwrap(); // use_count 2 → ranks first
        add_term(&c, "quantum", 200).unwrap();

        let s = get_suggestions(&mut c, "man", 10);
        assert_eq!(
            s,
            vec![
                "manifold hypothesis".to_string(),
                "Manifold learning".to_string()
            ]
        );
        // case-insensitive prefix
        assert_eq!(get_suggestions(&mut c, "MAN", 10).len(), 2);
        // exact, case-sensitive dedup: the two distinct-case "manifold ..." stay distinct rows
        let total: i64 = c
            .query_row("SELECT COUNT(*) FROM SEARCH_HISTORY", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, 3);
    }

    #[test]
    fn prune_keeps_only_max_history_most_recent() {
        let c = conn();
        for t in ["a", "b", "c"] {
            add_term(&c, t, 2).unwrap(); // cap 2 → oldest pruned each insert
        }
        let cnt: i64 = c
            .query_row("SELECT COUNT(*) FROM SEARCH_HISTORY", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 2);
    }
}
