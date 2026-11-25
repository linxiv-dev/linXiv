//! CRDT document model: autosurgeon `Reconcile`/`Hydrate` over automerge,
//! projected from core's read views. `color` widens i32→i64, timestamps are
//! `NaiveDateTime` strings — automerge has no i32/date scalar.

use autosurgeon::{Hydrate, Reconcile};
use junc_opt::{FromRow, Select};
use rusqlite::types::{FromSqlResult, ValueRef};
use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

use crate::storage::db::{
    color_from_sql, date_from_sql, list_from_sql, or_default, timestamp_from_sql,
};
use crate::storage::queries::note::of_project;
use crate::storage::query::DbStatement;

fn day_from_sql(v: ValueRef<'_>) -> FromSqlResult<Option<String>> {
    Ok(date_from_sql(v)?.map(|d| d.to_string()))
}

fn time_from_sql(v: ValueRef<'_>) -> FromSqlResult<Option<String>> {
    Ok(timestamp_from_sql(v)?.map(|t| t.to_string()))
}

fn wide_color(v: ValueRef<'_>) -> FromSqlResult<Option<i64>> {
    Ok(color_from_sql(v)?.map(i64::from))
}

// Serializes, with its papers and notes, as a received mirror's reply.
/// One received mirror's full subgraph.
#[derive(
    Debug, Clone, Default, PartialEq, Reconcile, Hydrate, FromRow, Serialize, JsonSchema, TS,
)]
#[table("project_lists")]
#[schemars(rename = "ReceivedDetail")]
#[ts(rename = "ReceivedDetail")]
pub struct SharedProject {
    #[skip]
    pub share_id: String,
    pub name: String,
    #[from_sql(or_default)]
    pub description: String,
    #[from_sql(wide_color)]
    pub color: Option<i64>,
    #[from_sql(list_from_sql)]
    pub tags: Vec<String>,
    #[skip]
    pub papers: Vec<SharedPaper>,
    #[skip]
    pub notes: Vec<SharedNote>,
    #[serde(skip)]
    #[skip]
    pub annotations: Vec<SharedAnnotation>,
}

/// A project's name, description, color and tags, any status.
#[derive(Select)]
#[table("project_lists")]
#[row(SharedProject)]
pub(crate) struct ProjectHead {
    pub project_fk: i64,
}

fn is_some<S: serde::Serializer>(v: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_bool(v.is_some())
}

/// A paper of a received share: display fields, and whether its PDF was shared.
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate, FromRow, Serialize, JsonSchema, TS)]
#[table("latest_papers")]
#[schemars(rename = "ReceivedPaper")]
#[ts(rename = "ReceivedPaper")]
pub struct SharedPaper {
    // Stable identity within a project; `#[key]` so autosurgeon merges
    // list edits by paper, not by position.
    #[key]
    pub source_id: String,
    pub version: i64,
    #[serde(skip)]
    #[from_sql(day_from_sql)]
    pub published: Option<String>,
    pub title: String,
    #[from_sql(or_default)]
    pub summary: String,
    #[from_sql(list_from_sql)]
    pub authors: Vec<String>,
    #[from_sql(list_from_sql)]
    pub tags: Vec<String>,
    // Blob ticket for the paper's PDF, minted by an e2ee hoster
    // (`ShareNode::store_pdf_blob`); the reply says only that there is one.
    #[autosurgeon(missing = "Default::default")]
    #[serde(rename = "has_pdf", serialize_with = "is_some")]
    #[schemars(with = "bool")]
    #[ts(as = "bool")]
    #[skip]
    pub pdf_blob: Option<String>,
    /// Index-aligned with `authors`; absent in pre-upgrade docs.
    #[autosurgeon(missing = "Default::default")]
    #[serde(skip)]
    #[skip]
    pub author_orcids: Vec<Option<String>>,
}

#[derive(FromRow)]
#[table("latest_papers")]
pub struct PaperRow {
    pub paper_id: i64,
    #[serde(flatten)]
    pub paper: SharedPaper,
}

/// A project's active papers, or (None) the library's, newest first.
#[derive(Select)]
#[table("latest_papers")]
#[row(PaperRow)]
#[filter(
    "source_fk IN (SELECT SOURCE_FK FROM PROJECT_TO_PAPER WHERE PROJECT_FK = :project_fk \
     UNION ALL SELECT SOURCE_FK FROM PAPER_ROOTS WHERE :project_fk IS NULL)"
)]
#[order_by("+published DESC", "paper_id DESC")]
pub struct SharedPapers {
    pub project_fk: Option<i64>,
}

of_project!(SharedNotes in PAPER_ROOTS, #[table("NOTE")] #[row(SharedNote)]);

/// One note of a received mirror; `id` is the CRDT note uuid.
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate, FromRow, Serialize, JsonSchema, TS)]
#[table("NOTE")]
#[schemars(rename = "ReceivedNote")]
#[ts(rename = "ReceivedNote")]
pub struct SharedNote {
    // Stable canonical identity (NOTE.NOTE_UUID); `#[key]` so autosurgeon merges
    // list edits by note, not by position.
    #[key]
    #[serde(rename = "id")]
    #[column("NOTE_UUID")]
    #[from_sql(or_default)]
    pub uuid: String,
    /// Paper the note hangs off; absent in pre-upgrade docs.
    #[autosurgeon(missing = "Default::default")]
    #[serde(skip)]
    #[column("PAPER_ROOTS.SOURCE_ID")]
    pub paper_source_id: Option<String>,
    #[from_sql(or_default)]
    pub title: String,
    #[column("NOTE")]
    #[from_sql(or_default)]
    pub body: String,
    #[from_sql(time_from_sql)]
    pub created_at: Option<String>,
    #[from_sql(time_from_sql)]
    pub updated_at: Option<String>,
}

of_project!(SharedAnnotations in PAPER_ROOTS, #[table("ANNOTATION")] #[row(SharedAnnotation)]);

/// PDF highlight annotation projected into the snapshot. `anchor` is the opaque
/// highlight-geometry JSON; `comment` is the written comment ("" = highlight-only).
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate, FromRow)]
#[table("ANNOTATION")]
pub struct SharedAnnotation {
    /// Stable canonical identity (ANNOTATION.ANNOTATION_UUID); CRDT list key.
    #[key]
    #[column("ANNOTATION_UUID")]
    #[from_sql(or_default)]
    pub uuid: String,
    #[column("PAPER_ROOTS.SOURCE_ID")]
    pub paper_source_id: String,
    pub anchor: String,
    pub comment: String,
    #[from_sql(time_from_sql)]
    pub created_at: Option<String>,
    #[from_sql(time_from_sql)]
    pub updated_at: Option<String>,
}

/// One member's shared roster entry, living beside the content in the e2ee doc
/// so every admin-tier device can list and manage the full membership. Names
/// here are visible to all members. Bearer secrets (invite strings) never go
/// in the doc — they stay in the inviting device's local sidecar.
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate, Serialize, serde::Deserialize)]
pub struct MemberMeta {
    /// Keyhive member id, lowercase hex; CRDT list key.
    #[key]
    pub member_id: String,
    pub name: Option<String>,
    pub invited_at: String,
    /// Member id (hex) of the inviting device; `None` = the project creator.
    /// Mirrors the keyhive delegation lineage: revocation needs causal
    /// seniority, so this chain is what says who can revoke whom.
    #[autosurgeon(missing = "Default::default")]
    pub invited_by: Option<String>,
}

/// One member's live-presence entry, a root prop beside [`MemberMeta`] in the
/// e2ee doc. Written by the member itself: `last_seen` on every sync pass,
/// `reading` only when the member opted in. Viewer-role writes are served
/// from a scratch core by the host and never land (write-enforcement §2.4).
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate, Serialize, serde::Deserialize)]
pub struct PresenceMeta {
    /// Keyhive member id, lowercase hex; CRDT list key.
    #[key]
    pub member_id: String,
    /// RFC 3339 UTC of the member's last sync pass.
    pub last_seen: String,
    /// `source_id` of the shared paper the member is reading, if opted in.
    #[autosurgeon(missing = "Default::default")]
    pub reading: Option<String>,
}

/// Lightweight listing view — counts only, never a hydrated subgraph.
#[derive(Debug, Default, Clone, PartialEq, Serialize, JsonSchema, TS)]
pub struct SharedSummary {
    pub share_id: String,
    pub name: String,
    // Omitted (not "") when the project has no description.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    pub paper_count: usize,
    pub note_count: usize,
    pub tag_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin the received-share paper summary: display fields + `has_pdf`, never
    /// the blob ticket or ORCIDs.
    #[test]
    fn paper_summary_pins_the_wire_shape() {
        let p = SharedPaper {
            source_id: "arxiv:2401.00001".into(),
            version: 2,
            published: Some("2024-01-01".into()),
            title: "T".into(),
            summary: "S".into(),
            authors: vec!["A".into()],
            tags: vec!["t".into()],
            pdf_blob: Some("ticket".into()),
            author_orcids: vec![None],
        };
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"source_id":"arxiv:2401.00001","version":2,"title":"T","summary":"S","authors":["A"],"tags":["t"],"has_pdf":true}"#
        );
    }

    /// Pre-upgrade docs lack `pdf_blob` / `paper_source_id` keys; hydrate must
    /// default them to `None` instead of erroring.
    #[test]
    fn hydrates_doc_missing_optional_keys() {
        // Old-schema shapes: same fields minus the later additions.
        #[derive(Reconcile)]
        struct OldPaper {
            source_id: String,
            version: i64,
            published: Option<String>,
            title: String,
            summary: String,
            authors: Vec<String>,
            tags: Vec<String>,
        }
        #[derive(Reconcile)]
        struct OldNote {
            uuid: String,
            title: String,
            body: String,
            created_at: Option<String>,
            updated_at: Option<String>,
        }

        let mut doc = automerge::AutoCommit::new();
        autosurgeon::reconcile(
            &mut doc,
            OldPaper {
                source_id: "2401.00001".into(),
                version: 1,
                published: None,
                title: "t".into(),
                summary: "s".into(),
                authors: vec![],
                tags: vec![],
            },
        )
        .unwrap();
        let paper: SharedPaper = autosurgeon::hydrate(&doc).unwrap();
        assert_eq!(paper.pdf_blob, None);
        assert_eq!(paper.author_orcids, Vec::<Option<String>>::new());

        let mut doc = automerge::AutoCommit::new();
        autosurgeon::reconcile(
            &mut doc,
            OldNote {
                uuid: "u".into(),
                title: "t".into(),
                body: "b".into(),
                created_at: None,
                updated_at: None,
            },
        )
        .unwrap();
        let note: SharedNote = autosurgeon::hydrate(&doc).unwrap();
        assert_eq!(note.paper_source_id, None);
    }
}
