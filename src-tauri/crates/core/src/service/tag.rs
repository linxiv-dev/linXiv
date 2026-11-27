//! tag service. Ops that are one statement carry it; the rest is in `storage::queries::tag`.

use clap::Args;
use junc_opt::{FromRow, Insert, Select};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{PaperDetails, ProjectOut, Status, TagDetails};
use crate::op::{not_found, register_op, Op};
use crate::service::paper::{self, GivenId};
use crate::storage::db::list_from_sql;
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
#[bind(active = Status::Active)]
pub struct TagWithCount {
    pub label: String,
    #[expr(
        "(SELECT COUNT(DISTINCT p.SOURCE_FK) FROM PAPER_TO_TAG ptt \
         JOIN PAPER p ON p.PAPER_ID = ptt.PAPER_ID \
         JOIN PAPER_ROOTS r ON r.SOURCE_FK = p.SOURCE_FK \
         WHERE ptt.TAG_FK = visible_tags.tag_fk AND r.STATUS = :active)"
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
#[table("project_lists")]
#[row(ProjectOut)]
#[filter("STATUS = :active")]
struct ActiveProjects {
    #[column("PROJECT_FK")]
    project_fks: Vec<i64>,
    active: Status,
}

/// Create a tag; an existing label (any case) returns its id.
#[derive(Op, Insert, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/tags", run = {
         let label = p.label.trim().to_string();
         if label.is_empty() {
             return Err(CoreError::Validation("label must not be empty".into()));
         }
         Ok(CreatedTag { tag_id: q::tag_fk_for_label(conn, &label)?, label })
     }, remote = Write, alias(mcp = create_tag))]
#[table("TAG")]
#[row(TagDetails)]
#[set("TAG_FK", "(SELECT TAG_FK FROM TAG WHERE TAG = :label COLLATE NOCASE)")]
#[on_conflict("TAG_FK", "TAG = TAG")]
pub struct TagCreate {
    /// Tag label.
    #[column("TAG")]
    pub label: String,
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
         false => Err(not_found("tag", &p.tag_id)),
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
pub struct PaperTagList {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    #[first_of("PAPER_ROOTS.SOURCE_ID")]
    pub source_id: GivenId,
}

// No doc comment: clap and schemars would show it for the four tag ops. On the
// wire it is its list, so the ops still read a JSON array as well as an object.
#[derive(Args, Deserialize, JsonSchema, TS)]
#[serde(transparent)]
#[schemars(inline)]
pub struct TagsIn {
    /// Tag labels.
    #[arg(required = true, num_args = 1..)]
    pub tags: Vec<String>,
}

/// Add tags to a paper.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/papers/{source_id}/tags", noun = tag, verb = add,
     run = tags_after(conn, &p.source_id, &p.tags.tags, paper::add_paper_tags),
     remote = Write, alias(mcp = add_tags_to_paper))]
pub struct PaperTagAdd {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    #[command(flatten)]
    #[ts(flatten)]
    pub tags: TagsIn,
}

/// Remove tags from a paper.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/papers/{source_id}/tags", noun = tag, verb = remove,
     run = tags_after(conn, &p.source_id, &p.tags.tags, paper::remove_paper_tags),
     remote = Write, alias(mcp = remove_tags_from_paper))]
pub struct PaperTagRemove {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    #[command(flatten)]
    #[ts(flatten)]
    pub tags: TagsIn,
}

/// `change` run on the cleaned `tags` of the paper `source_id` names, and its tags after it.
fn tags_after(
    conn: &mut Connection,
    source_id: &str,
    tags: &[String],
    change: fn(&mut Connection, &str, &[String]) -> Result<Vec<String>>,
) -> Result<PaperTags> {
    let source_id = paper::canonical_source_id(conn, source_id);
    let tags = change(conn, &source_id, &clean_tags(tags)?)?;
    Ok(PaperTags::new(source_id, tags))
}

/// Trimmed, blanks dropped, case-deduped; nothing left is a validation error.
pub(crate) fn clean_tags(tags: &[String]) -> Result<Vec<String>> {
    let tags = q::normalize_tags(tags);
    if tags.is_empty() {
        return Err(CoreError::Validation("tags must not be empty".into()));
    }
    Ok(tags)
}

/// Canonical label, tagged papers, active tagged projects.
pub fn detail(conn: &Connection, p: &TagGet) -> Result<TagDetail> {
    let label = p.label.as_str();
    let canonical = q::VisibleLabel { label }.scalar(conn)?;
    let papers = (crate::service::paper::PapersTagged { label }).rows(conn)?;

    // Active-only: PROJECT_TO_TAG rows survive soft-delete.
    let project_fks = q::ProjectsTagged { label }.scalars(conn)?;
    let projects = ActiveProjects {
        project_fks,
        active: Status::Active,
    }
    .rows(conn)?;

    Ok(TagDetail {
        label: canonical.unwrap_or_else(|| label.to_string()),
        papers,
        projects,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::project_ops::{ProjectTagAdd, ProjectTagRemove};
    use crate::storage::{self, db};

    #[test]
    fn tag_ops_read_a_json_array_or_object() {
        use serde_json::{from_value, json};
        let add: PaperTagAdd = from_value(json!(["arxiv:1", ["a"]])).unwrap();
        let remove: PaperTagRemove =
            from_value(json!({"paper_id": "arxiv:1", "tags": ["b"]})).unwrap();
        assert_eq!(
            (add.tags.tags, remove.tags.tags),
            (vec!["a".into()], vec!["b".into()])
        );
        let add: ProjectTagAdd = from_value(json!([1, ["c"]])).unwrap();
        let remove: ProjectTagRemove = from_value(json!([2, ["d"]])).unwrap();
        assert_eq!((add.project_id, remove.tags.tags), (1, vec!["d".into()]));
        let missing = from_value::<PaperTagAdd>(json!({"source_id": "arxiv:1"}));
        assert_eq!(missing.err().unwrap().to_string(), "missing field `tags`");
    }

    fn seeded() -> Connection {
        let conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        q::tag_fk_for_label(&conn, "Neural").unwrap();
        q::tag_fk_for_label(&conn, "RL").unwrap();
        q::tag_fk_for_label(&conn, "Vision").unwrap();
        conn
    }

    #[test]
    fn detail_label_is_the_stored_casing_or_the_queried_one() {
        let conn = seeded();
        let of = |label: &str| {
            let label = label.into();
            detail(&conn, &TagGet { label }).unwrap().label
        };
        assert_eq!(of("neural"), "Neural");
        assert_eq!(of("nope"), "nope");
    }

    #[test]
    fn list_all_tags_ordered() {
        let conn = seeded();
        assert_eq!(
            crate::storage::query::fetch::<TagLabel>(&conn, [])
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
        let db = |job| match job {
            crate::op::Job::Db(run) => run,
            _ => unreachable!(),
        };
        let mut create = |label: &str| {
            let label = label.into();
            db(TagCreate::run(TagCreate { label }))(&mut conn)
        };
        assert_eq!(create("  Graphs ").unwrap()["label"], "Graphs");
        assert!(matches!(create(" "), Err(CoreError::Validation(_))));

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
