//! Authors: the author ops over `storage::queries::author`, and the lookups they share.
//! DB-touching fns take `conn` first.

use clap::Args;
use junc_opt::{Delete, FromRow, Insert, Select, Update};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{
    AuthorMergeResponse, AuthorWithCount, AuthorWithPapers, BasicAuthorDetails, OkReceipt,
};
use crate::op::{not_found, register_op, Op};
use crate::service::paper::{self, PaperRef};
use crate::storage::queries::author as store;
use crate::storage::query::DbStatement;

use store::{author_by_id, LinkedPapers, PapersOfAuthor, SharingName, SharingOrcid};
pub use store::{merge_authors as merge, paper_author_orcids};

/// Authors with their active-paper counts.
// By design the floor differs: the CLI lists paperless authors (weblx deletes them),
// the route and MCP hide them (trash-linked or orphaned rows, ADR-0009).
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/authors", remote = Read, alias(mcp = list_authors))]
#[table("AUTHOR")]
#[row(AuthorWithCount)]
#[join(
    "author_paper_counts",
    "author_paper_counts.author_fk",
    "AUTHOR.AUTHOR_FK"
)]
#[filter("paper_count >= :min_papers")]
#[order_by(
    "AUTHOR_LAST IS NULL",
    "AUTHOR_LAST",
    "AUTHOR_FIRST IS NULL",
    "AUTHOR_FIRST"
)]
pub struct AuthorList {
    /// Fewest active papers an author needs to be listed.
    #[arg(long, default_value_t)]
    #[serde(default = "crate::op::one")]
    #[ts(as = "Option<i64>", optional)]
    pub min_papers: i64,
}

/// An author's details with a preview of their papers.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/authors/{author_id}", remote = Read, alias(mcp = get_author),
     run = detail(conn, p.author_id))]
pub struct AuthorGet {
    /// Numeric author id.
    pub author_id: i64,
}

fn detail(conn: &Connection, author_id: i64) -> Result<AuthorWithPapers> {
    let base = author_by_id(conn, author_id)?;
    let author_fk = author_id;
    let papers = PapersOfAuthor { author_fk }.rows(conn)?;
    Ok(AuthorWithPapers {
        base,
        paper_count: papers.len(),
        papers,
    })
}

/// Likely duplicates of an author: same ORCID, then same full name (case-insensitive).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/authors/{author_id}/merge-candidates", verb = merge_candidates,
     run = merge_candidates, remote = Read)]
pub struct AuthorMergeCandidates {
    /// Numeric author id.
    pub author_id: i64,
}

pub fn merge_candidates(conn: &Connection, p: &AuthorMergeCandidates) -> Result<MergeCandidates> {
    author_by_id(conn, p.author_id)?;
    let author_fk = p.author_id;
    let candidates = SharingOrcid { author_fk }.rows(conn)?;
    let mut name_candidates = SharingName { author_fk }.rows(conn)?;
    // An author matching both buckets surfaces once, as an ORCID match.
    name_candidates.retain(|n| candidates.iter().all(|c| c.author_id != n.author_id));
    Ok(MergeCandidates {
        candidates,
        name_candidates,
        author_id: p.author_id,
    })
}

/// Update an author's fields; at least one is required.
#[derive(Op, Update, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(PATCH "/api/authors/{author_id}", run = update, remote = Write, alias(mcp = update_author))]
#[table("AUTHOR")]
#[set(
    "AUTHOR_FULL_NAME",
    "COALESCE(NULLIF(:full_name, ''), AUTHOR_FULL_NAME)"
)]
#[set("AUTHOR_FIRST", "COALESCE(NULLIF(:first_name, ''), AUTHOR_FIRST)")]
#[set("AUTHOR_LAST", "COALESCE(NULLIF(:last_name, ''), AUTHOR_LAST)")]
#[set("AUTHOR_ORCID", "COALESCE(NULLIF(:orcid, ''), AUTHOR_ORCID)")]
pub struct AuthorUpdate {
    /// Numeric author id.
    #[key]
    #[column("AUTHOR_FK")]
    pub author_id: i64,
    /// New full name.
    #[arg(long)]
    pub full_name: Option<String>,
    /// New first name.
    #[arg(long)]
    pub first_name: Option<String>,
    /// New last name.
    #[arg(long)]
    pub last_name: Option<String>,
    /// New ORCID identifier.
    #[arg(long)]
    pub orcid: Option<String>,
}

/// [`AuthorUpdate`] reply: the updated detail and its id.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct AuthorUpdated {
    #[serde(flatten)]
    pub detail: AuthorWithPapers,
    pub updated_author_id: i64,
}

pub fn update(conn: &Connection, p: &AuthorUpdate) -> Result<AuthorUpdated> {
    author_by_id(conn, p.author_id)?;
    if [&p.full_name, &p.first_name, &p.last_name, &p.orcid]
        .iter()
        .all(|f| f.is_none())
    {
        return Err(CoreError::Validation(
            "at least one of full_name, first_name, last_name, or orcid must be provided".into(),
        ));
    }
    p.execute(conn)?;
    Ok(AuthorUpdated {
        detail: detail(conn, p.author_id)?,
        updated_author_id: p.author_id,
    })
}

/// Delete an author; blocked while it is linked to papers.
#[derive(Op, Delete, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/authors/{author_id}", check = unlinked(conn, p.author_id), remote = Write,
     alias(mcp = delete_author))]
#[table("AUTHOR")]
#[row(DeletedAuthor)]
pub struct AuthorDelete {
    /// Numeric author id.
    #[column("AUTHOR_FK")]
    pub author_id: i64,
}

/// `Conflict` while the author is linked to papers.
fn unlinked(conn: &Connection, author_id: i64) -> Result<()> {
    let links = LinkedPapers {
        author_fk: author_id,
    };
    match links.scalar(conn)?.unwrap_or(0) {
        0 => Ok(()),
        links => Err(CoreError::Conflict(format!(
            "Author is linked to {links} paper(s); unlink before deleting."
        ))),
    }
}

/// [`AuthorDelete`] reply.
#[derive(Debug, Serialize, JsonSchema, TS, FromRow)]
#[table("AUTHOR")]
pub struct DeletedAuthor {
    #[column("AUTHOR_FK")]
    pub deleted_author_id: i64,
}

/// Merge duplicate authors into one, re-pointing their papers; absent ids merge to nothing.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/authors/{canonical_id}/merge", verb = merge, run = {
         let merged_ids = merge(conn, p.canonical_id, &p.duplicate_ids)?;
         Ok(AuthorMergeResponse {
             detail: detail(conn, p.canonical_id)?,
             canonical_id: p.canonical_id,
             merged_ids,
         })
     }, remote = Write, alias(mcp = merge_authors))]
pub struct AuthorMerge {
    /// The author that survives.
    pub canonical_id: i64,
    /// Authors folded into it and deleted.
    #[arg(required = true, num_args = 1..)]
    #[serde(default)]
    #[ts(optional, as = "Option<Vec<i64>>")]
    pub duplicate_ids: Vec<i64>,
}

fn require_both(conn: &Connection, author_id: i64, paper_id: i64) -> Result<()> {
    author_by_id(conn, author_id)?;
    paper::get(conn, &PaperRef::Id(paper_id))?
        .map(|_| ())
        .ok_or_else(|| not_found("paper", &paper_id))
}

/// Attach one paper to an author without merging authors; relinking is a no-op.
#[junc_opt::internal]
#[derive(Op, Insert, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/authors/{author_id}/papers/{paper_id}", verb = link_paper,
     check = require_both(conn, p.author_id, p.paper_id), reply = OkReceipt { ok: true },
     remote = Write)]
#[table("PAPER_TO_AUTHOR")]
#[or_ignore]
pub struct AuthorLinkPaper {
    /// Numeric author id.
    #[column("AUTHOR_FK")]
    pub author_id: i64,
    /// Any stored version's paper id.
    pub paper_id: i64,
    /// Its place among the paper's authors.
    #[internal]
    pub author_index: Option<i64>,
}

/// Detach a paper (every stored version) from an author; an absent link is a no-op.
#[derive(Op, Delete, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/authors/{author_id}/papers/{paper_id}", verb = unlink_paper,
     check = require_both(conn, p.author_id, p.paper_id), reply = OkReceipt { ok: true },
     remote = Write)]
#[table("PAPER_TO_AUTHOR")]
#[filter(
    "PAPER_ID IN (SELECT paper_id FROM papers WHERE source_id = \
     (SELECT source_id FROM papers WHERE paper_id = :paper_id))"
)]
pub struct AuthorUnlinkPaper {
    /// Numeric author id.
    #[column("AUTHOR_FK")]
    pub author_id: i64,
    /// Any stored version's paper id.
    pub paper_id: i64,
}

/// Likely duplicates of an author, split by evidence strength.
#[derive(Debug, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct MergeCandidates {
    /// Shares this author's ORCID — near-certain duplicate.
    pub candidates: Vec<BasicAuthorDetails>,
    /// Shares only the exact full name — weak evidence, never overlaps `candidates`.
    pub name_candidates: Vec<BasicAuthorDetails>,
    /// The author asked for, kept for one release.
    #[ts(skip)]
    pub author_id: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::Job;
    use crate::test_support::{create_author, db};
    use rusqlite::params;
    use store::AuthorById;

    #[test]
    fn min_papers_is_0_on_the_cli_and_1_on_the_wire() {
        use clap::{Args, FromArgMatches};
        let m = AuthorList::augment_args(clap::Command::new("list")).get_matches_from(["list"]);
        assert_eq!(AuthorList::from_arg_matches(&m).unwrap().min_papers, 0);
        let wire: AuthorList = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(wire.min_papers, 1);
    }

    fn delete(conn: &mut Connection, author_id: i64) -> Result<serde_json::Value> {
        match AuthorDelete::run(AuthorDelete { author_id }) {
            Job::Db(run) => run(conn),
            _ => unreachable!(),
        }
    }

    fn unlink(conn: &Connection, author_id: i64, paper_id: i64) {
        let link = AuthorUnlinkPaper {
            author_id,
            paper_id,
        };
        link.execute(conn).unwrap();
    }

    fn link_author_to_paper(
        conn: &Connection,
        author_id: i64,
        paper_id: i64,
        author_index: Option<i64>,
    ) -> Result<()> {
        let link = AuthorLinkPaper {
            author_id,
            paper_id,
            author_index,
        };
        link.execute(conn).map(drop)
    }

    fn link_count(conn: &Connection, paper_id: i64) -> i64 {
        let sql = "SELECT COUNT(*) FROM PAPER_TO_AUTHOR WHERE PAPER_ID = ?";
        conn.query_row(sql, [paper_id], |r| r.get(0)).unwrap()
    }

    // One active paper root, two linked authors. Returns (paper_id, bob, alice).
    fn seed(conn: &Connection) -> (i64, i64, i64) {
        conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:1')", [])
            .unwrap();
        let fk = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES ('arxiv:1', 1, 'T1', ?)",
            params![fk],
        )
        .unwrap();
        let pid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED) VALUES (?, '2024-01-01')",
            params![pid],
        )
        .unwrap();
        let bob = create_author(conn, "Bob Stone", Some("Bob"), Some("Stone"), None).unwrap();
        let alice = create_author(
            conn,
            "Alice Cole",
            Some("Alice"),
            Some("Cole"),
            Some("0000-1"),
        )
        .unwrap();
        link_author_to_paper(conn, bob, pid, Some(0)).unwrap();
        link_author_to_paper(conn, alice, pid, Some(1)).unwrap();
        (pid, bob, alice)
    }

    #[test]
    fn create_update_delete() {
        let mut conn = db();
        let id = create_author(&conn, "Jane Doe", None, None, None).unwrap();
        assert!(id > 0);

        let mut patch = AuthorUpdate {
            author_id: id,
            full_name: Some("Jane Q Doe".into()),
            first_name: None,
            last_name: Some("Doe".into()),
            orcid: Some("0000-2".into()),
        };
        update(&conn, &patch).unwrap();
        let a = AuthorById { author_fk: id }.row(&conn).unwrap().unwrap();
        assert_eq!(a.full_name.as_deref(), Some("Jane Q Doe"));
        assert_eq!(a.last_name.as_deref(), Some("Doe"));
        assert_eq!(a.orcid.as_deref(), Some("0000-2"));

        // partial update: change only orcid, leave full_name/last untouched
        (patch.full_name, patch.last_name) = (None, None);
        patch.orcid = Some("0000-9".into());
        update(&conn, &patch).unwrap();
        let a = AuthorById { author_fk: id }.row(&conn).unwrap().unwrap();
        assert_eq!(
            a.full_name.as_deref(),
            Some("Jane Q Doe"),
            "full_name unchanged by partial update"
        );
        assert_eq!(a.orcid.as_deref(), Some("0000-9"));

        // a key that resolves to no author errors; with id it removes the row
        assert!(delete(&mut conn, 0).is_err());
        assert!(AuthorById { author_fk: id }.row(&conn).unwrap().is_some());
        delete(&mut conn, id).unwrap();
        assert!(AuthorById { author_fk: id }.row(&conn).unwrap().is_none());
    }

    #[test]
    fn merge_repoints_papers_and_removes_duplicate() {
        let mut conn = db();
        // Shared paper (both authors) + one paper each, to exercise dedupe.
        let (shared, bob, alice) = seed(&conn);
        conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:2')", [])
            .unwrap();
        let fk = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES ('arxiv:2', 1, 'T2', ?)",
            params![fk],
        )
        .unwrap();
        let solo = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED) VALUES (?, '2024-01-02')",
            params![solo],
        )
        .unwrap();
        link_author_to_paper(&conn, alice, solo, Some(0)).unwrap();

        merge(&mut conn, bob, &[alice]).unwrap();

        // Duplicate author is gone; canonical remains.
        assert!(AuthorById { author_fk: alice }
            .row(&conn)
            .unwrap()
            .is_none());
        assert!(AuthorById { author_fk: bob }.row(&conn).unwrap().is_some());

        // Bob now covers both paper roots, with exactly one link row per paper
        // (the shared paper did not double-link).
        assert_eq!(
            LinkedPapers { author_fk: bob }.scalar(&conn).unwrap(),
            Some(2)
        );
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM PAPER_TO_AUTHOR WHERE AUTHOR_FK = ?",
                params![bob],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(link_count(&conn, shared), 1);
    }

    #[test]
    fn links_previews_and_counts() {
        let conn = db();
        let (pid, bob, _alice) = seed(&conn);

        assert_eq!(
            LinkedPapers { author_fk: bob }.scalar(&conn).unwrap(),
            Some(1)
        );

        let prev = (PapersOfAuthor { author_fk: bob }).rows(&conn).unwrap();
        assert_eq!(prev.len(), 1);
        assert_eq!(prev[0].source_id, "arxiv:1");
        assert_eq!(prev[0].title.as_deref(), Some("T1"));

        let withc = AuthorList { min_papers: 1 }.rows(&conn).unwrap();
        assert_eq!(withc.len(), 2);
        assert_eq!(withc[0].base.last_name.as_deref(), Some("Cole")); // ordered by last name

        // unlink drops the link + one paper author
        unlink(&conn, bob, pid);
        assert_eq!(
            LinkedPapers { author_fk: bob }.scalar(&conn).unwrap(),
            Some(0)
        );
        assert_eq!(link_count(&conn, pid), 1);
    }

    /// Wire-shape pin: the composite is the flattened author + paper_count + papers.
    #[test]
    fn author_with_papers_wire_shape() {
        let conn = db();
        let (_pid, bob, _alice) = seed(&conn);
        let v = serde_json::to_value(detail(&conn, bob).unwrap()).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "author_id",
                "orcid",
                "full_name",
                "first_name",
                "last_name",
                "paper_count",
                "papers"
            ]
        );
        assert_eq!(v["paper_count"], 1);
        assert_eq!(v["papers"][0]["source_id"], "arxiv:1");
        assert_eq!(detail(&conn, 99_999).unwrap_err().http_status(), 404);
    }

    #[test]
    fn delete_rejects_missing_and_still_linked_authors() {
        let mut conn = db();
        let (pid, bob, _alice) = seed(&conn);

        assert_eq!(delete(&mut conn, 99_999).unwrap_err().http_status(), 404);
        assert_eq!(delete(&mut conn, bob).unwrap_err().http_status(), 409);
        assert!(AuthorById { author_fk: bob }.row(&conn).unwrap().is_some());

        unlink(&conn, bob, pid);
        delete(&mut conn, bob).unwrap();
        assert!(AuthorById { author_fk: bob }.row(&conn).unwrap().is_none());
    }

    #[test]
    fn update_rejects_missing_author_and_empty_patch() {
        let conn = db();
        let (_pid, bob, _alice) = seed(&conn);
        let mut patch = AuthorUpdate {
            author_id: 99_999,
            full_name: Some("X".into()),
            first_name: None,
            last_name: None,
            orcid: None,
        };

        let e = update(&conn, &patch).err().unwrap();
        assert_eq!(e.http_status(), 404);
        (patch.author_id, patch.full_name) = (bob, None);
        let e = update(&conn, &patch).err().unwrap();
        assert_eq!(e.http_status(), 422);
    }
}
