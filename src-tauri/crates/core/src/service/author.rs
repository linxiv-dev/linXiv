//! Authors: the author ops over `storage::queries::author`, and the lookups they share.
//! DB-touching fns take `conn` first. D17: `get(Author)` / `get_many(Authors)`
//! are the ONE lookup seam; no narrower forwarding wrappers.

use std::collections::HashSet;

use clap::Args;
use junc_opt::{Delete, FromRow, Select, Update};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{
    AuthorMergeResponse, AuthorWithCount, AuthorWithPapers, BasicAuthorDetails, OkReceipt,
};
use crate::op::{register_op, Op};
use crate::service::paper::{self, PaperRef};
use crate::storage::queries::author as store;
use crate::storage::query::DbStatement;

pub use store::{
    create_author as create, link_author_to_paper, merge_authors as merge, orcid_merge_candidates,
    paper_author_orcids,
};

fn not_found(author_id: i64) -> CoreError {
    CoreError::NotFound(format!("Author {author_id} not found"))
}

fn by_id(author_id: i64) -> Author {
    Author {
        author_id: Some(author_id),
        ..Default::default()
    }
}

fn require(conn: &Connection, author_id: i64) -> Result<()> {
    get(conn, &by_id(author_id))?
        .map(|_| ())
        .ok_or_else(|| not_found(author_id))
}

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
    #[arg(long, default_value_t = 0)]
    #[serde(default = "one")]
    #[ts(as = "Option<i64>", optional)]
    pub min_papers: i64,
}

fn one() -> i64 {
    1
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
    get_with_papers(conn, author_id)?.ok_or_else(|| not_found(author_id))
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
    let found = get(conn, &by_id(p.author_id))?.ok_or_else(|| not_found(p.author_id))?;
    let candidates = orcid_merge_candidates(conn, p.author_id)?;
    let mut name_candidates = match found.full_name {
        Some(name) => get_many(
            conn,
            &Authors {
                name: Some(vec![name]),
                ..Default::default()
            },
        )?,
        None => Vec::new(),
    };
    // An author matching both buckets surfaces once, as an ORCID match.
    let taken: HashSet<i64> = candidates
        .iter()
        .map(|c| c.author_id)
        .chain([p.author_id])
        .collect();
    name_candidates.retain(|c| !taken.contains(&c.author_id));
    name_candidates.sort_by_key(|c| c.author_id);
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
    require(conn, p.author_id)?;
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
#[op(DELETE "/api/authors/{author_id}", run = delete, remote = Write, alias(mcp = delete_author))]
#[table("AUTHOR")]
#[row(DeletedAuthor)]
pub struct AuthorDelete {
    /// Numeric author id.
    #[column("AUTHOR_FK")]
    pub author_id: i64,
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
         require(conn, p.canonical_id)?;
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

fn require_paper(conn: &Connection, paper_id: i64) -> Result<()> {
    paper::get(conn, &PaperRef::Id(paper_id))?
        .map(|_| ())
        .ok_or_else(|| CoreError::NotFound(format!("Paper {paper_id} not found")))
}

/// Attach one paper to an author without merging authors; relinking is a no-op.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/authors/{author_id}/papers/{paper_id}", verb = link_paper, run = {
         require(conn, p.author_id)?;
         require_paper(conn, p.paper_id)?;
         link_author_to_paper(conn, p.author_id, p.paper_id, None)?;
         Ok(OkReceipt { ok: true })
     }, remote = Write)]
pub struct AuthorLinkPaper {
    /// Numeric author id.
    pub author_id: i64,
    /// Any stored version's paper id.
    pub paper_id: i64,
}

/// Detach a paper (every stored version) from an author; an absent link is a no-op.
#[derive(Op, Delete, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/authors/{author_id}/papers/{paper_id}", verb = unlink_paper,
     run = { require(conn, p.author_id)?; require_paper(conn, p.paper_id)?; p.execute(conn)?; Ok(OkReceipt { ok: true }) }, remote = Write)]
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

// ── query objects ───────────────────────────────────────────────────────────

/// Single-author lookup key. Resolution order: `author_id` → `orcid`.
#[derive(Debug, Default, Clone)]
pub struct Author {
    pub author_id: Option<i64>,
    pub orcid: Option<String>,
}

/// Multi-author filter. Any combination of fields narrows the result.
#[derive(Debug, Default, Clone)]
pub struct Authors {
    pub paper_id: Option<i64>,
    pub name: Option<Vec<String>>,
    pub author_ids: Option<Vec<i64>>,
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

// Priority: paper_id wins (name ignored), else name exact-match (NOCASE in
// storage), else every author.
fn list_authors(
    conn: &Connection,
    paper_id: Option<i64>,
    name: Option<&str>,
) -> Result<Vec<BasicAuthorDetails>> {
    match paper_id {
        Some(pid) => store::get_paper_authors(conn, pid),
        None => store::get_many(conn, name),
    }
}

// ── lookup seam ─────────────────────────────────────────────────────────────

/// Fetch a single author. Resolution order: `author_id` → `orcid`.
pub fn get(conn: &Connection, author: &Author) -> Result<Option<BasicAuthorDetails>> {
    if let Some(id) = author.author_id {
        return store::get_author(conn, id);
    }
    if let Some(orcid) = author.orcid.as_deref() {
        return store::get_author_by_orcid(conn, orcid);
    }
    Ok(None)
}

/// Fetch authors matching any combination of `Authors` filter fields — the seam
/// behind the same-name half of `GET /merge-candidates`: a single `name` pushes
/// down to the storage exact-match (NOCASE).
pub fn get_many(conn: &Connection, authors: &Authors) -> Result<Vec<BasicAuthorDetails>> {
    // A single name pushes down to the SQL exact-match; multiple names are
    // post-filtered (storage takes one name only).
    let single_name = match authors.name.as_deref() {
        Some([only]) => Some(only.as_str()),
        _ => None,
    };
    let mut rows = list_authors(conn, authors.paper_id, single_name)?;

    if let Some(names) = authors.name.as_deref() {
        if names.len() > 1 {
            let set: std::collections::HashSet<&str> = names.iter().map(String::as_str).collect();
            rows.retain(|r| r.full_name.as_deref().is_some_and(|f| set.contains(f)));
        }
    }
    // Empty id list is a no-op filter, mirroring the names>1 guard above —
    // an empty Some(vec![]) must not drop all rows.
    if let Some(ids) = authors.author_ids.as_deref() {
        if !ids.is_empty() {
            let set: std::collections::HashSet<i64> = ids.iter().copied().collect();
            rows.retain(|r| set.contains(&r.author_id));
        }
    }
    Ok(rows)
}

// ── writes ──────────────────────────────────────────────────────────────────

/// Delete an author; `Conflict` while it is linked to papers.
pub fn delete(conn: &Connection, author: &AuthorDelete) -> Result<DeletedAuthor> {
    let links = store::count_paper_links(conn, author.author_id)?;
    if links > 0 {
        return Err(CoreError::Conflict(format!(
            "Author is linked to {links} paper(s); unlink before deleting."
        )));
    }
    let deleted = author.row(conn)?;
    deleted.ok_or_else(|| CoreError::NotFound(format!("Author {} not found", author.author_id)))
}

// ── PAPER_TO_AUTHOR links ───────────────────────────────────────────────────

// ── derived reads ───────────────────────────────────────────────────────────

/// The author-detail composite (`AuthorWithPapers`) all three surfaces emit:
/// base fields + `paper_count` + `papers` previews. `Ok(None)` if absent.
pub fn get_with_papers(conn: &Connection, author_id: i64) -> Result<Option<AuthorWithPapers>> {
    let Some(base) = store::get_author(conn, author_id)? else {
        return Ok(None);
    };
    let papers = store::get_paper_previews(conn, author_id)?;
    Ok(Some(AuthorWithPapers {
        base,
        paper_count: papers.len(),
        papers,
    }))
}

#[cfg(test)]
mod tests {
    use super::store::{count_paper_links, get_paper_authors, get_paper_previews};
    use super::*;
    use crate::test_support::db;
    use rusqlite::params;

    fn unlink(conn: &Connection, author_id: i64, paper_id: i64) {
        let link = AuthorUnlinkPaper {
            author_id,
            paper_id,
        };
        link.execute(conn).unwrap();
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
        let bob = create(conn, "Bob Stone", Some("Bob"), Some("Stone"), None).unwrap();
        let alice = create(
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
    fn get_resolves_by_id_then_orcid() {
        let conn = db();
        let (_pid, bob, alice) = seed(&conn);

        // by id
        let a = get(
            &conn,
            &Author {
                author_id: Some(bob),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(a.full_name.as_deref(), Some("Bob Stone"));

        // by orcid
        let a = get(
            &conn,
            &Author {
                author_id: None,
                orcid: Some("0000-1".into()),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(a.author_id, alice);

        // id wins over orcid when both present
        let a = get(
            &conn,
            &Author {
                author_id: Some(bob),
                orcid: Some("0000-1".into()),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(a.author_id, bob);

        // misses
        assert!(get(
            &conn,
            &Author {
                orcid: Some("nope".into()),
                ..Default::default()
            }
        )
        .unwrap()
        .is_none());
        assert!(get(&conn, &Author::default()).unwrap().is_none());
    }

    #[test]
    fn get_many_filters() {
        let conn = db();
        let (pid, bob, _alice) = seed(&conn);

        // all, ordered by full name -> Alice, Bob
        let all = get_many(&conn, &Authors::default()).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].full_name.as_deref(), Some("Alice Cole"));

        // single name pushes to SQL exact match (NOCASE)
        let one = get_many(
            &conn,
            &Authors {
                name: Some(vec!["bob stone".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].full_name.as_deref(), Some("Bob Stone"));

        // multiple names post-filtered
        let multi = get_many(
            &conn,
            &Authors {
                name: Some(vec!["Bob Stone".into(), "Ghost".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(multi.len(), 1);
        assert_eq!(multi[0].full_name.as_deref(), Some("Bob Stone"));

        // author_ids filter
        let byid = get_many(
            &conn,
            &Authors {
                author_ids: Some(vec![bob]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(byid.len(), 1);
        assert_eq!(byid[0].author_id, bob);

        // empty author_ids is a no-op filter (returns all), not "match nothing"
        let empty = get_many(
            &conn,
            &Authors {
                author_ids: Some(vec![]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(empty.len(), 2);

        // paper_id path -> ordered by AUTHOR_INDEX (Bob 0, Alice 1)
        let bypaper = get_many(
            &conn,
            &Authors {
                paper_id: Some(pid),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(bypaper.len(), 2);
        assert_eq!(bypaper[0].full_name.as_deref(), Some("Bob Stone"));
    }

    #[test]
    fn create_update_delete() {
        let conn = db();
        let id = create(&conn, "Jane Doe", None, None, None).unwrap();
        assert!(id > 0);

        let mut patch = AuthorUpdate {
            author_id: id,
            full_name: Some("Jane Q Doe".into()),
            first_name: None,
            last_name: Some("Doe".into()),
            orcid: Some("0000-2".into()),
        };
        update(&conn, &patch).unwrap();
        let a = get(
            &conn,
            &Author {
                author_id: Some(id),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(a.full_name.as_deref(), Some("Jane Q Doe"));
        assert_eq!(a.last_name.as_deref(), Some("Doe"));
        assert_eq!(a.orcid.as_deref(), Some("0000-2"));

        // partial update: change only orcid, leave full_name/last untouched
        (patch.full_name, patch.last_name) = (None, None);
        patch.orcid = Some("0000-9".into());
        update(&conn, &patch).unwrap();
        let a = get(
            &conn,
            &Author {
                author_id: Some(id),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            a.full_name.as_deref(),
            Some("Jane Q Doe"),
            "full_name unchanged by partial update"
        );
        assert_eq!(a.orcid.as_deref(), Some("0000-9"));

        // a key that resolves to no author errors; with id it removes the row
        assert!(delete(&conn, &AuthorDelete { author_id: 0 }).is_err());
        assert!(get(
            &conn,
            &Author {
                author_id: Some(id),
                ..Default::default()
            }
        )
        .unwrap()
        .is_some());
        delete(&conn, &AuthorDelete { author_id: id }).unwrap();
        assert!(get(
            &conn,
            &Author {
                author_id: Some(id),
                ..Default::default()
            }
        )
        .unwrap()
        .is_none());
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
        assert!(get(
            &conn,
            &Author {
                author_id: Some(alice),
                ..Default::default()
            }
        )
        .unwrap()
        .is_none());
        assert!(get(
            &conn,
            &Author {
                author_id: Some(bob),
                ..Default::default()
            }
        )
        .unwrap()
        .is_some());

        // Bob now covers both paper roots, with exactly one link row per paper
        // (the shared paper did not double-link).
        assert_eq!(count_paper_links(&conn, bob).unwrap(), 2);
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM PAPER_TO_AUTHOR WHERE AUTHOR_FK = ?",
                params![bob],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(get_paper_authors(&conn, shared).unwrap().len(), 1);
    }

    #[test]
    fn links_previews_and_counts() {
        let conn = db();
        let (pid, bob, _alice) = seed(&conn);

        assert_eq!(count_paper_links(&conn, bob).unwrap(), 1);

        let prev = get_paper_previews(&conn, bob).unwrap();
        assert_eq!(prev.len(), 1);
        assert_eq!(prev[0].source_id, "arxiv:1");
        assert_eq!(prev[0].title.as_deref(), Some("T1"));

        let withc = AuthorList { min_papers: 1 }.rows(&conn).unwrap();
        assert_eq!(withc.len(), 2);
        assert_eq!(withc[0].base.last_name.as_deref(), Some("Cole")); // ordered by last name

        // unlink drops the link + one paper author
        unlink(&conn, bob, pid);
        assert_eq!(count_paper_links(&conn, bob).unwrap(), 0);
        assert_eq!(get_paper_authors(&conn, pid).unwrap().len(), 1);
    }

    /// Wire-shape pin: the composite is the flattened author + paper_count + papers.
    #[test]
    fn author_with_papers_wire_shape() {
        let conn = db();
        let (_pid, bob, _alice) = seed(&conn);
        let v = serde_json::to_value(get_with_papers(&conn, bob).unwrap().unwrap()).unwrap();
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
        assert!(get_with_papers(&conn, 99_999).unwrap().is_none());
    }

    fn by_id(id: i64) -> Author {
        Author {
            author_id: Some(id),
            ..Default::default()
        }
    }

    #[test]
    fn delete_rejects_missing_and_still_linked_authors() {
        let conn = db();
        let (pid, bob, _alice) = seed(&conn);

        assert_eq!(
            delete(&conn, &AuthorDelete { author_id: 99_999 })
                .unwrap_err()
                .http_status(),
            404
        );
        assert_eq!(
            delete(&conn, &AuthorDelete { author_id: bob })
                .unwrap_err()
                .http_status(),
            409
        );
        assert!(get(&conn, &by_id(bob)).unwrap().is_some());

        unlink(&conn, bob, pid);
        delete(&conn, &AuthorDelete { author_id: bob }).unwrap();
        assert!(get(&conn, &by_id(bob)).unwrap().is_none());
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
