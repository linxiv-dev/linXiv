//! Author operations: each op struct sits beside its run fn.

use std::collections::HashSet;

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{AuthorMergeResponse, AuthorWithCount, AuthorWithPapers, OkReceipt};
use crate::op::{register_op, Op};
use crate::service::author::{self, Author, Authors, MergeCandidates};
use crate::service::paper::{self, PaperRef};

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
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/authors", run = list, remote = Read, alias(mcp = list_authors))]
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

pub fn list(conn: &Connection, p: &AuthorList) -> Result<Vec<AuthorWithCount>> {
    author::list_with_paper_count(conn, p.min_papers)
}

/// An author's details with a preview of their papers.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/authors/{author_id}", run = get, remote = Read, alias(mcp = get_author))]
pub struct AuthorGet {
    /// Numeric author id.
    pub author_id: i64,
}

pub fn get(conn: &Connection, p: &AuthorGet) -> Result<AuthorWithPapers> {
    detail(conn, p.author_id)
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
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(PATCH "/api/authors/{author_id}", run = update, remote = Write, alias(mcp = update_author))]
pub struct AuthorUpdate {
    /// Numeric author id.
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

pub fn update(conn: &mut Connection, p: &AuthorUpdate) -> Result<AuthorUpdated> {
    author::update_fields(
        conn,
        p.author_id,
        p.full_name.as_deref(),
        p.first_name.as_deref(),
        p.last_name.as_deref(),
        p.orcid.as_deref(),
    )?;
    Ok(AuthorUpdated {
        detail: detail(conn, p.author_id)?,
        updated_author_id: p.author_id,
    })
}

/// Delete an author; blocked while it is linked to papers.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/authors/{author_id}", run = delete, remote = Write, alias(mcp = delete_author))]
pub struct AuthorDelete {
    /// Numeric author id.
    pub author_id: i64,
}

/// [`AuthorDelete`] reply.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct DeletedAuthor {
    pub deleted_author_id: i64,
}

pub fn delete(conn: &mut Connection, p: &AuthorDelete) -> Result<DeletedAuthor> {
    require(conn, p.author_id)?;
    author::delete(conn, &by_id(p.author_id))?;
    Ok(DeletedAuthor {
        deleted_author_id: p.author_id,
    })
}

/// Merge duplicate authors into one, re-pointing their papers; absent ids merge to nothing.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/authors/{canonical_id}/merge", verb = merge, run = merge, remote = Write,
     alias(mcp = merge_authors))]
pub struct AuthorMerge {
    /// The author that survives.
    pub canonical_id: i64,
    /// Authors folded into it and deleted.
    #[arg(required = true, num_args = 1..)]
    #[serde(default)]
    #[ts(optional, as = "Option<Vec<i64>>")]
    pub duplicate_ids: Vec<i64>,
}

pub fn merge(conn: &mut Connection, p: &AuthorMerge) -> Result<AuthorMergeResponse> {
    require(conn, p.canonical_id)?;
    let merged_ids = author::merge(conn, p.canonical_id, &p.duplicate_ids)?;
    Ok(AuthorMergeResponse {
        detail: detail(conn, p.canonical_id)?,
        canonical_id: p.canonical_id,
        merged_ids,
    })
}

/// Attach one paper to an author without merging authors; relinking is a no-op.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/authors/{author_id}/papers/{paper_id}", verb = link_paper,
     run = link_paper, remote = Write)]
pub struct AuthorLinkPaper {
    /// Numeric author id.
    pub author_id: i64,
    /// Any stored version's paper id.
    pub paper_id: i64,
}

pub fn link_paper(conn: &mut Connection, p: &AuthorLinkPaper) -> Result<OkReceipt> {
    require(conn, p.author_id)?;
    if paper::get(conn, &PaperRef::Id(p.paper_id))?.is_none() {
        return Err(CoreError::NotFound(format!(
            "Paper {} not found",
            p.paper_id
        )));
    }
    author::link_author_to_paper(conn, p.author_id, p.paper_id, None)?;
    Ok(OkReceipt { ok: true })
}

/// Detach a paper (every stored version) from an author; an absent link is a no-op.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/authors/{author_id}/papers/{paper_id}", verb = unlink_paper,
     run = unlink_paper, remote = Write)]
pub struct AuthorUnlinkPaper {
    /// Numeric author id.
    pub author_id: i64,
    /// Any stored version's paper id.
    pub paper_id: i64,
}

pub fn unlink_paper(conn: &mut Connection, p: &AuthorUnlinkPaper) -> Result<OkReceipt> {
    require(conn, p.author_id)?;
    if !author::unlink_author_from_paper(conn, p.author_id, p.paper_id)? {
        return Err(CoreError::NotFound(format!(
            "Paper {} not found",
            p.paper_id
        )));
    }
    Ok(OkReceipt { ok: true })
}
