//! CRDT document model: autosurgeon `Reconcile`/`Hydrate` over automerge,
//! projected from core's read views. `color` widens i32→i64, timestamps are
//! `NaiveDateTime` strings — automerge has no i32/date scalar.

use autosurgeon::{Hydrate, Reconcile};
use junc_opt::{FromRow, Select};
use rusqlite::types::{FromSqlResult, ValueRef};
use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

use crate::storage::db::{or_default, timestamp_from_sql};
use crate::storage::queries::note::of_project;
use crate::storage::query::DbStatement;

fn time_from_sql(v: ValueRef<'_>) -> FromSqlResult<Option<String>> {
    Ok(timestamp_from_sql(v)?.map(|t| t.to_string()))
}

#[derive(Debug, Clone, Default, PartialEq, Reconcile, Hydrate)]
pub struct SharedProject {
    pub share_id: String,
    pub name: String,
    pub description: String,
    pub color: Option<i64>,
    pub tags: Vec<String>,
    pub papers: Vec<SharedPaper>,
    pub notes: Vec<SharedNote>,
    pub annotations: Vec<SharedAnnotation>,
}

#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate)]
pub struct SharedPaper {
    /// Stable identity within a project; `#[key]` so autosurgeon merges
    /// list edits by paper, not by position.
    #[key]
    pub source_id: String,
    pub version: i64,
    pub published: Option<String>,
    pub title: String,
    pub summary: String,
    pub authors: Vec<String>,
    pub tags: Vec<String>,
    /// Blob ticket for the paper's PDF, minted by an e2ee hoster
    /// (`ShareNode::store_pdf_blob`).
    #[autosurgeon(missing = "Default::default")]
    pub pdf_blob: Option<String>,
    /// Index-aligned with `authors`; absent in pre-upgrade docs.
    #[autosurgeon(missing = "Default::default")]
    pub author_orcids: Vec<Option<String>>,
}

/// A paper of a received share: display fields, and whether its PDF was shared.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct ReceivedPaper {
    pub source_id: String,
    pub version: i64,
    pub title: String,
    pub summary: String,
    pub authors: Vec<String>,
    pub tags: Vec<String>,
    pub has_pdf: bool,
}

impl From<SharedPaper> for ReceivedPaper {
    fn from(p: SharedPaper) -> Self {
        Self {
            source_id: p.source_id,
            version: p.version,
            title: p.title,
            summary: p.summary,
            authors: p.authors,
            tags: p.tags,
            has_pdf: p.pdf_blob.is_some(),
        }
    }
}

of_project!(SharedNotes, #[table("NOTE")] #[row(SharedNote)]);

#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate, FromRow)]
#[table("NOTE")]
pub struct SharedNote {
    /// Stable canonical identity (NOTE.NOTE_UUID); `#[key]` so autosurgeon merges
    /// list edits by note, not by position.
    #[key]
    #[column("NOTE_UUID")]
    #[from_sql(or_default)]
    pub uuid: String,
    /// Paper the note hangs off; absent in pre-upgrade docs.
    #[autosurgeon(missing = "Default::default")]
    #[expr("(SELECT r.SOURCE_ID FROM PAPER_ROOTS r WHERE r.SOURCE_FK = NOTE.SOURCE_FK)")]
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

of_project!(SharedAnnotations, #[table("ANNOTATION")] #[row(SharedAnnotation)]);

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
    #[expr("(SELECT r.SOURCE_ID FROM PAPER_ROOTS r WHERE r.SOURCE_FK = ANNOTATION.SOURCE_FK)")]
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
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate, serde::Serialize, serde::Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Reconcile, Hydrate, serde::Serialize, serde::Deserialize)]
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
#[derive(Debug, Clone, PartialEq)]
pub struct SharedSummary {
    pub share_id: String,
    pub name: String,
    pub description: String,
    pub paper_count: usize,
    pub note_count: usize,
    pub annotation_count: usize,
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
            serde_json::to_string(&ReceivedPaper::from(p)).unwrap(),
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
