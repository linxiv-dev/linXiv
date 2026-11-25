//! Author operations: each op struct sits beside its run fn.

use std::collections::HashSet;

use clap::Args;
use junc_opt::{Delete, FromRow, Select, Update};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{AuthorMergeResponse, AuthorWithCount, AuthorWithPapers, OkReceipt};
use crate::op::{register_op, Op};
use crate::service::author::{self, Author, Authors, MergeCandidates};
use crate::service::paper::{self, PaperRef};
use crate::storage::query::DbStatement;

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
    author::get(conn, &by_id(author_id))?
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
    author::get_with_papers(conn, author_id)?.ok_or_else(|| not_found(author_id))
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
    let found = author::get(conn, &by_id(p.author_id))?.ok_or_else(|| not_found(p.author_id))?;
    let candidates = author::orcid_merge_candidates(conn, p.author_id)?;
    let mut name_candidates = match found.full_name {
        Some(name) => author::get_many(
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
#[op(DELETE "/api/authors/{author_id}", run = author::delete, remote = Write, alias(mcp = delete_author))]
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
         let merged_ids = author::merge(conn, p.canonical_id, &p.duplicate_ids)?;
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
         author::link_author_to_paper(conn, p.author_id, p.paper_id, None)?;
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
