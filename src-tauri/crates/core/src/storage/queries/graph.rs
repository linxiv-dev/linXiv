//! The Knowledge Graph's nodes.

use junc_opt::{FromRow, Select};
use rusqlite::types::{FromSql, FromSqlResult, ValueRef};
use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

use crate::models::NO_PUBLISHED_DATE;
use crate::storage::db::list_from_sql;
use crate::storage::query::DbStatement;

/// One paper on the canvas: the latest version of an active root.
#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("latest_papers")]
pub struct GraphPaper {
    /// Node id — `latest_papers.source_fk` as a string, so every id in the payload is
    /// one comparable type; [`Self::source_fk`] is the `/library/:sfk` route param.
    #[expr("CAST(source_fk AS TEXT)")]
    pub id: String,
    pub source_fk: i64,
    /// `latest_papers.source_id` — the vocabulary the project picker speaks.
    pub source_id: String,
    /// `latest_papers.title` (never NULL); an empty string stays empty so the title
    /// filter can compare it unguarded.
    #[column("title")]
    pub label: String,
    pub category: Option<String>,
    /// Display spellings of this paper's tags, deduped on `norm_tag` and resolved
    /// to the TAG table's casing — the canvas chips, in [`Self::tag_keys`] order.
    #[from_sql(list_from_sql)]
    pub tags: Vec<String>,
    /// `norm_tag` of each entry in [`Self::tags`] — what a tag filter row is
    /// compared against, so the client needs no normalization pass.
    #[skip]
    pub tag_keys: Vec<String>,
    pub has_pdf: bool,
    /// `latest_papers.published`, with the [`NO_PUBLISHED_DATE`] sentinel folded to
    /// `None` so a Date-range filter cannot drop undated papers as year-1 "too old".
    #[from_sql(graph_date)]
    pub published: Option<String>,
    pub url: Option<String>,
    pub doi: Option<String>,
    pub summary: Option<String>,
    /// Ids of the ACTIVE projects holding this paper, ascending.
    #[skip]
    pub project_ids: Vec<i64>,
    /// Lowercased names of this paper's authors — what the Author highlight
    /// filter substring-matches.
    #[skip]
    pub author_keys: Vec<String>,
}

/// One AUTHOR row linked to at least one paper on the canvas.
#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("AUTHOR")]
pub struct GraphAuthor {
    /// `author::<AUTHOR_FK>`.
    #[expr("'author::' || AUTHOR.AUTHOR_FK")]
    pub id: String,
    /// AUTHOR_FK, the `/authors/:id` route param.
    #[column("AUTHOR_FK")]
    pub author_id: i64,
    /// `AUTHOR.AUTHOR_FULL_NAME` — the canonical spelling, so it follows renames
    /// and merges that `PAPER_META.AUTHORS` does not see.
    #[column("AUTHOR_FULL_NAME")]
    pub label: String,
    /// Papers on THIS canvas joined to this author — the hover inspector's degree line.
    #[skip]
    pub paper_count: usize,
}

/// "" and the sentinel read as no date.
fn graph_date(v: ValueRef<'_>) -> FromSqlResult<Option<String>> {
    let date: Option<String> = FromSql::column_result(v)?;
    Ok(date.filter(|p| !p.is_empty() && p != NO_PUBLISHED_DATE))
}

/// The latest version of each active root. The view picks it by SOURCE_ID, so this relies on
/// every PAPER row carrying its root's.
#[derive(Select)]
#[table("latest_papers")]
#[row(GraphPaper)]
#[order_by("source_fk")]
pub struct GraphPapers;

#[derive(FromRow)]
#[table("latest_papers")]
pub struct PaperAuthor {
    pub source_fk: i64,
    #[serde(flatten)]
    pub author: GraphAuthor,
}

/// One row per (latest active paper, linked author), in the paper's own author order,
/// via PAPER_TO_AUTHOR. `exclude_single_authors` asks `author_paper_counts`, the Authors-page view.
#[derive(Select)]
#[table("latest_papers")]
#[row(PaperAuthor)]
#[join("PAPER_TO_AUTHOR", "PAPER_TO_AUTHOR.PAPER_ID", "paper_id")]
#[join("AUTHOR", "AUTHOR.AUTHOR_FK", "PAPER_TO_AUTHOR.AUTHOR_FK")]
#[filter("AUTHOR_FULL_NAME IS NOT NULL")]
#[filter(
    "NOT :exclude_single_authors OR AUTHOR.AUTHOR_FK IN \
     (SELECT author_fk FROM author_paper_counts WHERE paper_count > 1)"
)]
#[order_by(
    "source_fk",
    "PAPER_TO_AUTHOR.AUTHOR_INDEX",
    "CASE WHEN :exclude_single_authors THEN AUTHOR.AUTHOR_FK END"
)]
pub struct PaperAuthors {
    pub exclude_single_authors: bool,
}
