//! tag service — lookup seam (D17): the `Tag` / `Tags` query objects are the ONE
//! lookup form. All DB access delegates to `storage::queries::tag`; no raw SQL here.

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{PaperDetails, ProjectOut, Status, TagDetails, TagWithCount};
use crate::op::{register_op, Op};
use crate::service::paper::{self, PaperRef};
use crate::storage::queries::tag as q;

#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct TagsResponse {
    pub tags: Vec<TagWithCount>,
}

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
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct PaperTags {
    pub source_id: String,
    pub tags: Vec<String>,
    /// Old name of `source_id`, kept for one release.
    #[ts(skip)]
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
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/tags", verb = counts, run = counts, remote = Read)]
pub struct TagCounts {}

pub fn counts(conn: &Connection) -> Result<TagsResponse> {
    Ok(TagsResponse {
        tags: q::list_tags_with_count(conn)?,
    })
}

/// Every tag label, ordered.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/tag-labels", run = list_all_tags, remote = Read, alias(tag, list_all),
     alias(mcp = list_all_tags))]
pub struct TagLabels {}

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
#[op(DELETE "/api/tags/{tag_id}", run = delete, remote = Write, alias(mcp = delete_tag))]
pub struct TagDelete {
    /// Numeric tag id.
    pub tag_id: i64,
}

pub fn delete(conn: &mut Connection, p: &TagDelete) -> Result<DeletedTag> {
    if q::get_tag(conn, p.tag_id)?.is_none() {
        return Err(CoreError::NotFound(format!("Tag {} not found", p.tag_id)));
    }
    q::delete_tag(conn, p.tag_id)?;
    Ok(DeletedTag {
        deleted_tag_id: p.tag_id,
        deleted: p.tag_id,
    })
}

/// A paper's tags; an unknown paper has none.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/{source_id}/tags", noun = tag, run = paper_tags, remote = Read,
     alias(mcp = get_paper_tags))]
pub struct PaperTagList {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
}

pub fn paper_tags(conn: &Connection, p: &PaperTagList) -> Result<PaperTags> {
    let source_id = paper::canonical_source_id(conn, &p.source_id);
    let tags = paper::get(conn, &PaperRef::source(source_id.clone()))?
        .map(|d| d.tags)
        .unwrap_or_default();
    Ok(PaperTags::new(source_id, tags))
}

/// Add tags to a paper.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/papers/{source_id}/tags", noun = tag, verb = add, run = add_to_paper,
     remote = Write, alias(mcp = add_tags_to_paper))]
pub struct PaperTagAdd {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Tag labels.
    #[arg(required = true, num_args = 1..)]
    pub tags: Vec<String>,
}

pub fn add_to_paper(conn: &mut Connection, p: &PaperTagAdd) -> Result<PaperTags> {
    let tags = clean_tags(&p.tags)?;
    let source_id = paper::canonical_source_id(conn, &p.source_id);
    let tags = paper::add_paper_tags(conn, &source_id, &tags)?;
    Ok(PaperTags::new(source_id, tags))
}

/// Remove tags from a paper.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/papers/{source_id}/tags", noun = tag, verb = remove,
     run = remove_from_paper, remote = Write, alias(mcp = remove_tags_from_paper))]
pub struct PaperTagRemove {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Tag labels.
    #[arg(required = true, num_args = 1..)]
    pub tags: Vec<String>,
}

pub fn remove_from_paper(conn: &mut Connection, p: &PaperTagRemove) -> Result<PaperTags> {
    let tags = clean_tags(&p.tags)?;
    let source_id = paper::canonical_source_id(conn, &p.source_id);
    let tags = paper::remove_paper_tags(conn, &source_id, &tags)?;
    Ok(PaperTags::new(source_id, tags))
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

/// Multi-tag filter (any combination of fields).
#[derive(Debug, Default, Clone)]
pub struct Tags {
    pub paper_id: Option<i64>,
    pub project_id: Option<i64>,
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

/// Tags matching the `Tags` filter. Priority: `paper_id` wins (the real tags
/// linked via PAPER_TO_TAG), else `project_id`/`label` narrow the full set in-service.
pub fn get_tags(conn: &Connection, tags: &Tags) -> Result<Vec<TagDetails>> {
    if let Some(pid) = tags.paper_id {
        return q::list_tags_by_paper(conn, pid);
    }
    let mut rows = q::list_tags(conn)?;
    if let Some(pid) = tags.project_id {
        let proj = q::get_project_tags(conn, pid)?;
        rows.retain(|t| {
            t.label
                .as_deref()
                .is_some_and(|l| proj.iter().any(|p| p.eq_ignore_ascii_case(l)))
        });
    }
    if let Some(label) = &tags.label {
        rows.retain(|t| {
            t.label
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case(label))
        });
    }
    Ok(rows)
}

/// Filtered tags — alias of [`get_tags`].
pub fn get_many(conn: &Connection, tags: &Tags) -> Result<Vec<TagDetails>> {
    get_tags(conn, tags)
}

/// Tag labels, ordered. Nulls and `reading-list` excluded.
pub fn list_all_tags(conn: &Connection) -> Result<Vec<String>> {
    Ok(q::list_tags(conn)?
        .into_iter()
        .filter_map(|t| t.label)
        .collect())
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

    // Active-only: PROJECT_TO_TAG rows survive soft-delete, so an unfiltered
    // lookup would leak archived/deleted projects the API excludes. Empty fks
    // must short-circuit: get_many treats an empty project_fks filter as
    // "no filter" and would return every active project.
    let fks = project_fks_by_label(conn, label)?;
    let tagged = if fks.is_empty() {
        Vec::new()
    } else {
        let active = crate::service::project::Projects {
            project_fks: Some(fks),
            status: Some(Status::Active),
        };
        crate::service::project::get_many(conn, &active)?
    };
    let projects = crate::service::project::to_out_many(conn, tagged)?;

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
            list_all_tags(&conn).unwrap(),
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

        let gone = TagDelete { tag_id: 999 };
        let err = delete(&mut conn, &gone).unwrap_err();
        assert_eq!(err.to_string(), "Tag 999 not found");

        // a bare id resolves; an unknown paper lists no tags
        let listed = paper_tags(
            &conn,
            &PaperTagList {
                source_id: "1".into(),
            },
        )
        .unwrap();
        assert_eq!(listed.source_id, "arxiv:1");
        assert!(paper_tags(
            &conn,
            &PaperTagList {
                source_id: "nope".into()
            }
        )
        .unwrap()
        .tags
        .is_empty());
        let blank = vec![" ".to_string()];
        assert!(matches!(clean_tags(&blank), Err(CoreError::Validation(_))));
        let dupes = vec![" a".to_string(), "A".into(), "b ".into()];
        assert_eq!(clean_tags(&dupes).unwrap(), ["a", "b"]);
    }

    #[test]
    fn get_tags_filters_by_label_and_project() {
        let mut conn = seeded();
        conn.execute("INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (1, 'p')", [])
            .unwrap();
        q::add_project_tags(&mut conn, 1, &["RL".into(), "Vision".into()]).unwrap();

        // label filter (NOCASE) -> the single Neural row, real id
        let by_label = get_tags(
            &conn,
            &Tags {
                label: Some("NEURAL".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_label.len(), 1);
        assert_eq!(by_label[0].label.as_deref(), Some("Neural"));
        assert!(by_label[0].tag_id > 0);

        // project filter -> only the two linked tags, ordered by label
        let by_proj = get_tags(
            &conn,
            &Tags {
                project_id: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        let labels: Vec<_> = by_proj.iter().filter_map(|t| t.label.clone()).collect();
        assert_eq!(labels, vec!["RL", "Vision"]);

        // no filter -> all tags (get_many delegates here)
        assert_eq!(get_many(&conn, &Tags::default()).unwrap().len(), 3);

        // paper_id filter -> the paper's REAL tags via PAPER_TO_TAG.
        conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES ('arxiv:1')", [])
            .unwrap();
        let src_fk = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES ('arxiv:1', 1, 'T', ?1)",
            [src_fk],
        )
        .unwrap();
        let paper_id = conn.last_insert_rowid();
        // link Neural + Vision (not RL) to the paper.
        let neural_fk: i64 = conn
            .query_row("SELECT TAG_FK FROM TAG WHERE TAG = 'Neural'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let vision_fk: i64 = conn
            .query_row("SELECT TAG_FK FROM TAG WHERE TAG = 'Vision'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO PAPER_TO_TAG (PAPER_ID, TAG_FK) VALUES (?1, ?2), (?1, ?3)",
            [paper_id, neural_fk, vision_fk],
        )
        .unwrap();

        let by_paper = get_tags(
            &conn,
            &Tags {
                paper_id: Some(paper_id),
                ..Default::default()
            },
        )
        .unwrap();
        let labels: Vec<_> = by_paper.iter().filter_map(|t| t.label.clone()).collect();
        assert_eq!(labels, vec!["Neural", "Vision"]); // ORDER BY label, RL excluded
        assert!(
            by_paper.iter().all(|t| t.tag_id > 0),
            "real TAG_FKs, not sentinels"
        );
        // a paper with no links -> []
        assert!(get_tags(
            &conn,
            &Tags {
                paper_id: Some(999),
                ..Default::default()
            }
        )
        .unwrap()
        .is_empty());
    }
}
