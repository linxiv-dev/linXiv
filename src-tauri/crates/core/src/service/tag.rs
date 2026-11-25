//! tag service — lookup seam (D17): the `Tag` query object is the ONE lookup form.
//! Ops that are one statement carry it; the rest is in `storage::queries::tag`.

use clap::Args;
use junc_opt::{FromRow, Select};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{PaperDetails, ProjectOut, TagDetails};
use crate::op::{register_op, Op};
use crate::service::paper::{self, GivenId};
use crate::storage::db::{list_from_sql, list_to_sql};
use crate::storage::queries::tag as q;
use crate::storage::query::DbStatement;

/// [`TagGet`] reply; `label` is the stored casing, or the queried one when unknown.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct TagDetail {
    pub label: String,
    pub papers: Vec<PaperDetails>,
    pub projects: Vec<ProjectOut>,
}

/// [`TagCreate`] reply.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct CreatedTag {
    pub tag_id: i64,
    pub label: String,
}

/// [`TagDelete`] reply.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct DeletedTag {
    pub deleted_tag_id: i64,
    /// Old name of `deleted_tag_id`, kept for one release.
    #[ts(skip)]
    pub deleted: i64,
}

/// A paper's tags, after any change.
#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("PAPER_ROOTS")]
pub struct PaperTags {
    pub source_id: String,
    #[expr("(SELECT l.tags FROM latest_papers l WHERE l.source_id = PAPER_ROOTS.SOURCE_ID)")]
    #[from_sql(list_from_sql)]
    pub tags: Vec<String>,
    /// Old name of `source_id`, kept for one release.
    #[ts(skip)]
    #[column("SOURCE_ID")]
    pub paper_id: String,
}

impl PaperTags {
    fn new(source_id: String, tags: Vec<String>) -> Self {
        Self {
            paper_id: source_id.clone(),
            source_id,
            tags,
        }
    }
}

/// Every tag with its active-paper count.
#[derive(Op, Select, Serialize, JsonSchema, TS)]
#[op(GET "/api/tags", verb = counts, remote = Read, reply = TagsResponse { tags })]
#[table("visible_tags")]
#[order_by("label")]
pub struct TagWithCount {
    pub label: String,
    #[expr(
        "(SELECT COUNT(DISTINCT p.SOURCE_FK) FROM PAPER_TO_TAG ptt \
         JOIN PAPER p ON p.PAPER_ID = ptt.PAPER_ID \
         JOIN PAPER_ROOTS r ON r.SOURCE_FK = p.SOURCE_FK \
         WHERE ptt.TAG_FK = visible_tags.tag_fk AND r.STATUS = 'active')"
    )]
    pub paper_count: i64,
}

/// Every tag label, ordered.
#[derive(Op, Select, Serialize, JsonSchema, TS)]
#[op(GET "/api/tag-labels", remote = Read, alias(tag, list_all), alias(mcp = list_all_tags))]
#[table("visible_tags")]
#[order_by("label")]
#[serde(transparent)]
#[schemars(inline, description = "")]
#[ts(type = "string", rename = "string")]
pub struct TagLabel {
    pub label: String,
}

#[derive(Select)]
#[table("PROJECT")]
#[row(ProjectOut)]
#[filter("STATUS = 'active' AND PROJECT_FK IN (SELECT value FROM json_each(:project_fks))")]
struct ActiveProjects {
    project_fks: String,
}

/// Create a tag; an existing label (any case) returns its id.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/tags", run = create, remote = Write, alias(mcp = create_tag))]
pub struct TagCreate {
    /// Tag label.
    pub label: String,
}

pub fn create(conn: &mut Connection, p: &TagCreate) -> Result<CreatedTag> {
    let label = p.label.trim();
    if label.is_empty() {
        return Err(CoreError::Validation("label must not be empty".into()));
    }
    let tag_id = q::create_tag(conn, label)?;
    Ok(CreatedTag {
        tag_id,
        label: label.to_string(),
    })
}

/// A tag's papers and active projects, by label (any case).
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/tags/{label}", run = detail, remote = Read)]
pub struct TagGet {
    /// Tag label, any case.
    pub label: String,
}

/// Delete a tag by id.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/tags/{tag_id}", run = match q::delete_tag(conn, p.tag_id)? {
         true => Ok(DeletedTag { deleted_tag_id: p.tag_id, deleted: p.tag_id }),
         false => Err(CoreError::NotFound(format!("Tag {} not found", p.tag_id))),
     }, remote = Write, alias(mcp = delete_tag))]
pub struct TagDelete {
    /// Numeric tag id.
    pub tag_id: i64,
}

/// A paper's tags; an unknown paper has none.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/{source_id}/tags", noun = tag, run = Ok(p.row(conn)?.unwrap_or_else(|| {
         PaperTags::new(p.source_id.to_string(), Vec::new())
     })), remote = Read, alias(mcp = get_paper_tags))]
#[table("PAPER_ROOTS")]
#[row(PaperTags)]
#[filter(
    "SOURCE_ID = (SELECT r.SOURCE_ID FROM json_each(:source_id) c \
     JOIN PAPER_ROOTS r ON r.SOURCE_ID = c.value ORDER BY c.key LIMIT 1)"
)]
pub struct PaperTagList {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: GivenId,
}

/// Add tags to a paper.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/papers/{source_id}/tags", noun = tag, verb = add, run = {
         let source_id = paper::canonical_source_id(conn, &p.source_id);
         let tags = paper::add_paper_tags(conn, &source_id, &clean_tags(&p.tags)?)?;
         Ok(PaperTags::new(source_id, tags))
     },
     remote = Write, alias(mcp = add_tags_to_paper))]
pub struct PaperTagAdd {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Tag labels.
    #[arg(required = true, num_args = 1..)]
    pub tags: Vec<String>,
}

/// Remove tags from a paper.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/papers/{source_id}/tags", noun = tag, verb = remove,
     run = {
         let source_id = paper::canonical_source_id(conn, &p.source_id);
         let tags = paper::remove_paper_tags(conn, &source_id, &clean_tags(&p.tags)?)?;
         Ok(PaperTags::new(source_id, tags))
     }, remote = Write, alias(mcp = remove_tags_from_paper))]
pub struct PaperTagRemove {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Tag labels.
    #[arg(required = true, num_args = 1..)]
    pub tags: Vec<String>,
}

/// Trimmed, blanks dropped, case-deduped; nothing left is a validation error.
pub(crate) fn clean_tags(tags: &[String]) -> Result<Vec<String>> {
    let mut seen = std::collections::HashSet::new();
    let tags: Vec<String> = tags
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty() && seen.insert(t.to_lowercase()))
        .map(str::to_string)
        .collect();
    if tags.is_empty() {
        return Err(CoreError::Validation("tags must not be empty".into()));
    }
    Ok(tags)
}

/// Single-tag lookup. Resolution order: tag_id -> label.
#[derive(Debug, Default, Clone)]
pub struct Tag {
    pub tag_id: Option<i64>,
    pub label: Option<String>,
}

/// Resolve a single tag. tag_id wins; else a case-insensitive label match
/// returns a sentinel `tag_id = -1` row. `None` when nothing matches.
pub fn get(conn: &Connection, tag: &Tag) -> Result<Option<TagDetails>> {
    if let Some(id) = tag.tag_id {
        return q::get_tag(conn, id);
    }
    if let Some(label) = &tag.label {
        // NOCASE is ASCII in sqlite default collation — same fold as eq_ignore_ascii_case.
        return Ok(
            q::canonical_tag_label(conn, label)?.map(|existing| TagDetails {
                tag_id: -1,
                label: Some(existing),
            }),
        );
    }
    Ok(None)
}

/// PROJECT_FKs of every project carrying `label` (COLLATE NOCASE), any status.
pub fn project_fks_by_label(conn: &Connection, label: &str) -> Result<Vec<i64>> {
    q::project_fks_by_tag(conn, label)
}

/// Canonical label, tagged papers, active tagged projects.
pub fn detail(conn: &Connection, p: &TagGet) -> Result<TagDetail> {
    let label = p.label.as_str();
    let canonical = get(
        conn,
        &Tag {
            label: Some(label.to_string()),
            ..Default::default()
        },
    )?
    .and_then(|t| t.label)
    .unwrap_or_else(|| label.to_string());

    let papers = crate::service::paper::get_papers_by_tag(conn, label)?;

    // Active-only: PROJECT_TO_TAG rows survive soft-delete.
    let project_fks = list_to_sql(&project_fks_by_label(conn, label)?);
    let projects = ActiveProjects { project_fks }.rows(conn)?;

    Ok(TagDetail {
        label: canonical,
        papers,
        projects,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{self, db};

    fn seeded() -> Connection {
        let mut conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        q::create_tag(&mut conn, "Neural").unwrap();
        q::create_tag(&mut conn, "RL").unwrap();
        q::create_tag(&mut conn, "Vision").unwrap();
        conn
    }

    #[test]
    fn get_by_id_returns_real_row() {
        let mut conn = seeded();
        let id = q::create_tag(&mut conn, "Graphs").unwrap();
        let got = get(
            &conn,
            &Tag {
                tag_id: Some(id),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.tag_id, id);
        assert_eq!(got.label.as_deref(), Some("Graphs"));
    }

    #[test]
    fn get_by_label_is_case_insensitive_sentinel() {
        let conn = seeded();
        let got = get(
            &conn,
            &Tag {
                label: Some("neural".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.tag_id, -1, "label-only path has no TAG_FK");
        assert_eq!(
            got.label.as_deref(),
            Some("Neural"),
            "returns the stored casing"
        );
        // missing label -> None
        assert!(get(
            &conn,
            &Tag {
                label: Some("nope".into()),
                ..Default::default()
            }
        )
        .unwrap()
        .is_none());
        // empty Tag -> None
        assert!(get(&conn, &Tag::default()).unwrap().is_none());
    }

    #[test]
    fn list_all_tags_ordered() {
        let conn = seeded();
        assert_eq!(
            crate::storage::query::fetch::<TagLabel>(&conn, &[])
                .unwrap()
                .into_iter()
                .map(|t| t.label)
                .collect::<Vec<_>>(),
            vec!["Neural", "RL", "Vision"]
        );
    }

    #[test]
    fn ops_apply_one_rule_on_every_surface() {
        let mut conn = seeded();
        paper::ensure_paper_root(&mut conn, "arxiv:1").unwrap();
        let label = |l: &str| TagCreate { label: l.into() };
        assert_eq!(
            create(&mut conn, &label("  Graphs ")).unwrap().label,
            "Graphs"
        );
        assert!(matches!(
            create(&mut conn, &label(" ")),
            Err(CoreError::Validation(_))
        ));

        let db = |job| match job {
            crate::op::Job::Db(run) => run,
            crate::op::Job::Host(_) => unreachable!(),
        };
        let gone = TagDelete { tag_id: 999 };
        let err = db(TagDelete::run(gone))(&mut conn).unwrap_err();
        assert_eq!(err.to_string(), "Tag 999 not found");

        // a bare id resolves; an unknown paper lists no tags
        let mut listed = |id: &str| {
            let source_id = GivenId(id.into());
            db(PaperTagList::run(PaperTagList { source_id }))(&mut conn).unwrap()
        };
        assert_eq!(listed("1")["source_id"], "arxiv:1");
        assert_eq!(listed("1")["tags"], serde_json::json!([]));
        assert_eq!(listed("nope")["tags"], serde_json::json!([]));
        let blank = vec![" ".to_string()];
        assert!(matches!(clean_tags(&blank), Err(CoreError::Validation(_))));
        let dupes = vec![" a".to_string(), "A".into(), "b ".into()];
        assert_eq!(clean_tags(&dupes).unwrap(), ["a", "b"]);
    }
}
