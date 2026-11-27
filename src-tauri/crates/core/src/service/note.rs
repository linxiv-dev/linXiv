//! Notes on a paper, optionally scoped to a project: the note ops, and the lookups and
//! writes the rest of the app uses.

use clap::Args;
use junc_opt::{Insert, Select, Update};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Deserialize;
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{resolve_uuid, NoteDetails};
use crate::op::{not_found, register_op, Host, Op};
use crate::service::paper::GivenId;
use crate::service::{editor_project as svc_editor, paper as svc_paper, project as svc_project};
use crate::storage::db::Now;
use crate::storage::queries::note as q;
use crate::storage::query::{DbCommand, DbStatement};

pub use q::{delete_note as delete, IdsOfUuids};

/// The declaration notes and annotations share: a list by paper and/or project.
// A bare array (weblx reads it); an unknown paper is `[]`.
macro_rules! scoped_list {
    ($name:ident, $(#[$($attr:tt)*])*) => {
        #[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
        #[ts(optional_fields = nullable)]
        #[dynamic]
        $(#[$($attr)*])*
        pub struct $name {
            /// Paper source id; alone it spans the library and every project.
            #[arg(long = "paper-id")]
            #[serde(alias = "paper_id")]
            #[column("SOURCE_FK")]
            #[first_of("PAPER_ROOTS.SOURCE_ID")]
            pub source_id: Option<GivenId>,
            /// Numeric project id.
            #[arg(long)]
            #[column("PROJECT_FK")]
            #[order_by(Some(_) => "SOURCE_FK, CREATED_AT", None => "CREATED_AT")]
            pub project_id: Option<i64>,
        }
    };
}
pub(crate) use scoped_list;

/// How notes and annotations are created, each under a uuid of its own. `on_paper`
/// is checked before the op looks its paper up, `always` for every new row.
macro_rules! scoped_create {
    ($new:ident -> $row:ident, $table:literal, $uuid:literal,
     on_paper = $on_paper:expr, always = $always:expr) => {
        #[derive(Select)]
        #[table($table)]
        #[columns($uuid)]
        struct TakenUuid<'a> {
            #[column($uuid)]
            uuid: &'a str,
        }

        pub fn uuid_taken(conn: &Connection, uuid: &str) -> Result<bool> {
            Ok(TakenUuid { uuid }.scalar::<String>(conn)?.is_some())
        }

        fn create_on_paper(conn: &Connection, p: &$new) -> Result<$row> {
            if p.source_id.is_empty() {
                return Err(CoreError::Validation("source_id must not be empty".into()));
            }
            $on_paper(conn, p)?;
            let new = $new {
                source_fk: svc_paper::resolve_source_fk(conn, &p.source_id)?,
                ..p.clone()
            };
            create(conn, &new)
        }

        /// The stored row.
        pub fn create(conn: &Connection, new: &$new) -> Result<$row> {
            $always(conn, new)?;
            let uuid = resolve_uuid(new.uuid.as_deref(), |u| uuid_taken(conn, u))?;
            let new = $new {
                uuid: Some(uuid),
                ..new.clone()
            };
            Ok(new.row(conn)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?)
        }
    };
}
pub(crate) use scoped_create;

/// `ProjectNotFound` if it names a project that isn't there.
pub(crate) fn check_project(conn: &Connection, project_id: Option<i64>) -> Result<()> {
    project_id.map_or(Ok(()), |pid| svc_project::require(conn, pid))
}

scoped_create!(
    NoteCreate -> NoteDetails, "NOTE", "NOTE_UUID",
    on_paper = |conn, p: &NoteCreate| check_project(conn, p.project_id),
    always = |_, _| Ok::<_, CoreError>(())
);

scoped_list!(
    NoteList,
    /// List notes, by paper and/or project; neither lists every note.
    #[op(GET "/api/notes", remote = Read, alias(mcp = list_notes),
         alias(mcp = get_notes_for_paper), alias(mcp = get_notes_for_project))]
    #[table("NOTE")]
    #[row(NoteDetails)]
);

/// Get one note by id.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/notes/{note_id}", remote = Read, alias(mcp = get_note))]
#[table("NOTE")]
#[row(NoteDetails)]
pub struct NoteGet {
    /// Numeric note id.
    #[column("NOTE_SK")]
    pub note_id: i64,
}

/// Create a note on a paper in the library; returns the stored row.
#[junc_opt::internal]
#[derive(Op, Insert, Args, Clone, Default, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/notes", run = create_on_paper, remote = Write, alias(mcp = create_note))]
#[table("NOTE")]
#[row(NoteDetails)]
#[set("CREATED_AT", ":now")]
#[set("UPDATED_AT", ":now")]
#[bind(now = Now)]
pub struct NoteCreate {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    #[skip]
    pub source_id: String,
    /// Note body.
    #[arg(default_value_t)]
    #[serde(default)]
    #[column("NOTE")]
    #[ts(as = "Option<String>", optional)]
    pub content: String,
    /// Note title.
    #[arg(long, default_value_t)]
    #[serde(default)]
    #[ts(as = "Option<String>", optional)]
    pub title: String,
    /// Scope the note to this project.
    #[arg(long)]
    #[column("PROJECT_FK")]
    pub project_id: Option<i64>,
    /// The paper, when its `source_id` is already resolved.
    #[internal]
    pub source_fk: i64,
    /// The version it is pinned to.
    #[internal]
    pub paper_id_fk: Option<i64>,
    /// An imported note's; [`create`] makes one up without it.
    #[internal]
    #[column("NOTE_UUID")]
    pub uuid: Option<String>,
}

/// Set a note's title and/or content; returns the updated row.
#[derive(Op, Update, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(PATCH "/api/notes/{note_id}", check = get_required(conn, p.note_id).and_then(|_| {
         match (&p.title, &p.content) {
             (None, None) => Err(CoreError::Validation(
                 "at least one of title or content must be provided".into(),
             )),
             _ => Ok(()),
         }
     }), remote = Write, alias(mcp = update_note))]
#[table("NOTE")]
#[row(NoteDetails)]
#[set("TITLE", "COALESCE(:title, TITLE)")]
#[set("NOTE", "COALESCE(:content, NOTE)")]
#[set("UPDATED_AT", ":now")]
#[bind(now = Now)]
pub struct NoteUpdate {
    /// Numeric note id.
    #[key]
    #[column("NOTE_SK")]
    pub note_id: i64,
    /// New title.
    #[arg(long)]
    pub title: Option<String>,
    /// New content.
    #[arg(long)]
    pub content: Option<String>,
}

/// Delete a note and its vault tree. Permanent: notes have no trash.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/notes/{note_id}", run = delete_with_vault, remote = Write, alias(mcp = delete_note))]
pub struct NoteDelete {
    /// Numeric note id.
    pub note_id: i64,
}

async fn delete_with_vault(host: Host, p: NoteDelete) -> Result<DeletedNote> {
    let vault_dir = host.vault_dir.clone();
    host.blocking(move |conn| {
        if !svc_editor::delete_note(conn, &vault_dir, p.note_id)? {
            return Err(not_found("note", &p.note_id));
        }
        Ok(DeletedNote {
            deleted_note_id: p.note_id,
        })
    })
    .await
}

/// `get`, but an absent note is a typed `NotFound` error — the shared missing-note
/// contract for route/CLI/MCP (404 / exit 1 / invalid-params respectively).
pub fn get_required(conn: &Connection, note_id: i64) -> Result<NoteDetails> {
    NoteGet { note_id }
        .row(conn)?
        .ok_or_else(|| not_found("note", &note_id))
}

/// Delete-note wire envelope, shared by all three surfaces.
#[derive(serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
pub struct DeletedNote {
    pub deleted_note_id: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::Job;

    use crate::storage::query::DbCommand;
    use crate::test_support::db;

    #[test]
    fn note_create_takes_no_resolved_ids_from_callers() {
        use clap::Args;
        let note: NoteCreate =
            serde_json::from_value(serde_json::json!({"source_id": "a"})).unwrap();
        assert_eq!(
            (note.source_fk, note.paper_id_fk, note.uuid),
            (0, None, None)
        );
        let cli = NoteCreate::augment_args(clap::Command::new("create"));
        let ids: Vec<_> = cli
            .get_arguments()
            .map(|a| a.get_id().to_string())
            .collect();
        assert_eq!(ids, ["source_id", "content", "title", "project_id"]);
    }

    #[test]
    fn note_update_binds_the_time_as_chrono_text() {
        use rusqlite::types::{ToSqlOutput, Value};
        assert!(!<NoteUpdate as DbStatement>::SQL.contains("strftime"));
        let (note_id, title, content) = (1, None, None);
        let update = NoteUpdate {
            note_id,
            title,
            content,
        };
        let text = |v: &Box<dyn rusqlite::ToSql + '_>| match v.to_sql().ok()? {
            ToSqlOutput::Owned(Value::Text(t)) => Some(t),
            _ => None,
        };
        let params = update.params();
        let time = params.iter().find_map(text).unwrap();
        assert!(chrono::NaiveDateTime::parse_from_str(&time, "%Y-%m-%dT%H:%M:%S%.f").is_ok());
    }

    fn setup() -> Connection {
        let conn = db();
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1'), (2, 'arxiv:2')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (10, 'P')",
            [],
        )
        .unwrap();
        conn
    }

    /// A note on paper `source_fk` with body "c".
    fn add(conn: &Connection, source_fk: i64, title: &str, project_id: Option<i64>) -> NoteDetails {
        let content = "c".into();
        let title = title.into();
        let note = NoteCreate {
            source_fk,
            title,
            content,
            project_id,
            ..Default::default()
        };
        create(conn, &note).unwrap()
    }

    #[test]
    fn create_get_update_delete_roundtrip() {
        let conn = setup();
        let created = create(
            &conn,
            &NoteCreate {
                source_fk: 1,
                title: "t1".into(),
                content: "body1".into(),
                project_id: Some(10),
                ..Default::default()
            },
        )
        .unwrap();
        let id = created.note_id;
        assert_eq!(created.title, "t1");

        let got = NoteGet { note_id: id }.row(&conn).unwrap().unwrap();
        assert_eq!(got.title, "t1");
        assert_eq!(got.project_id, Some(10));

        // partial update: None leaves title; Some replaces content; the
        // returned row is the post-update state.
        let updated = NoteUpdate {
            note_id: id,
            title: None,
            content: Some("body2".into()),
        }
        .row(&conn)
        .unwrap()
        .unwrap();
        assert_eq!(updated.title, "t1");
        assert_eq!(updated.content, "body2");
        let got = NoteGet { note_id: id }.row(&conn).unwrap().unwrap();
        assert_eq!(got.title, "t1");
        assert_eq!(got.content, "body2");

        assert!(delete(&conn, id).unwrap());
        assert!(NoteGet { note_id: id }.row(&conn).unwrap().is_none());
    }

    #[test]
    fn get_required_returns_note_or_typed_not_found() {
        let conn = setup();
        let created = add(&conn, 1, "t", None);
        assert_eq!(get_required(&conn, created.note_id).unwrap().title, "t");
        let err = get_required(&conn, 999).unwrap_err();
        assert_eq!(err.http_status(), 404);
        assert_eq!(err.to_string(), "Note 999 not found");
    }

    /// Wire-shape pin: the delete envelope is exactly `{"deleted_note_id": n}`.
    #[test]
    fn deleted_note_wire_shape() {
        assert_eq!(
            serde_json::to_string(&DeletedNote { deleted_note_id: 7 }).unwrap(),
            r#"{"deleted_note_id":7}"#
        );
    }

    #[test]
    fn absent_note_is_none_or_false() {
        let conn = setup();
        assert!(NoteGet { note_id: 999 }.row(&conn).unwrap().is_none());
        assert!(!delete(&conn, 999).unwrap());
    }

    #[test]
    fn update_requires_a_field() {
        let mut conn = setup();
        let note = NoteCreate {
            source_fk: 1,
            ..Default::default()
        };
        let id = create(&conn, &note).unwrap().note_id;
        let mut update = |note_id| {
            let (title, content) = (None, None);
            match NoteUpdate::run(NoteUpdate {
                note_id,
                title,
                content,
            }) {
                Job::Db(run) => run(&mut conn).unwrap_err(),
                _ => unreachable!(),
            }
        };
        assert!(matches!(update(id), CoreError::Validation(_)));
        assert!(matches!(update(999), CoreError::NotFound(_)));
    }

    #[test]
    fn counts_and_list_all() {
        let conn = setup();
        add(&conn, 1, "a", Some(10));
        add(&conn, 1, "b", None);
        add(&conn, 2, "c", Some(10));

        let all = NoteList {
            source_id: None,
            project_id: None,
        }
        .rows(&conn)
        .unwrap();
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn uuid_preserved_on_first_create_and_fallback_on_duplicate() {
        let conn = setup();
        let fixed_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

        let id1 = create(
            &conn,
            &NoteCreate {
                source_fk: 1,
                title: "first".into(),
                content: "x".into(),
                project_id: Some(10),
                uuid: Some(fixed_uuid.into()),
                ..Default::default()
            },
        )
        .unwrap()
        .note_id;

        let got1 = NoteGet { note_id: id1 }.row(&conn).unwrap().unwrap();
        assert_eq!(got1.uuid, fixed_uuid);

        let id2 = create(
            &conn,
            &NoteCreate {
                source_fk: 1,
                title: "second".into(),
                content: "y".into(),
                project_id: Some(10),
                uuid: Some(fixed_uuid.into()),
                ..Default::default()
            },
        )
        .unwrap()
        .note_id;

        let got2 = NoteGet { note_id: id2 }.row(&conn).unwrap().unwrap();
        assert_ne!(got2.uuid, fixed_uuid);
        assert!(!got2.uuid.is_empty());

        // uppercase spelling of the stored uuid: collision detected on the
        // normalized form, fresh-uuid fallback fires.
        let id3 = create(
            &conn,
            &NoteCreate {
                source_fk: 1,
                title: "third".into(),
                content: "z".into(),
                project_id: Some(10),
                uuid: Some(fixed_uuid.to_uppercase()),
                ..Default::default()
            },
        )
        .unwrap()
        .note_id;

        let got3 = NoteGet { note_id: id3 }.row(&conn).unwrap().unwrap();
        assert_ne!(got3.uuid.to_lowercase(), fixed_uuid);
        assert!(!got3.uuid.is_empty());
    }

    /// `uuid_taken` is the collision probe `create` feeds to
    /// `models::resolve_uuid` — taken => the caller drops the requested uuid.
    #[test]
    fn uuid_taken_reports_existing_note_uuids() {
        let conn = setup();
        let uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        assert!(!uuid_taken(&conn, uuid).unwrap());

        create(
            &conn,
            &NoteCreate {
                source_fk: 1,
                title: "t".into(),
                content: "c".into(),
                project_id: None,
                uuid: Some(uuid.into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(uuid_taken(&conn, uuid).unwrap());
        assert!(!uuid_taken(&conn, "11111111-2222-3333-4444-555555555555").unwrap());
        // Raw string compare, no normalization here: an uppercase spelling of a
        // stored uuid reads as free. `resolve_uuid` normalizes BEFORE probing,
        // which is what makes the collision check case-insensitive in practice.
        assert!(!uuid_taken(&conn, &uuid.to_uppercase()).unwrap());
        // Not a uuid at all -> just an absent row, not an error.
        assert!(!uuid_taken(&conn, "not-a-uuid").unwrap());
    }

    /// `note list` and `annotation list` are sibling commands: the same
    /// (paper, project) pair must scope both the same way.
    #[test]
    fn list_filtered_scopes_notes_and_annotations_alike() {
        use crate::service::annotation as ann;
        use crate::service::annotation::AnnotationList;

        const ANCHOR: &str = r##"{"v":1,"version":1,"page":1,"color":"#ffd400","quote":"q","rects":[{"x":0,"y":0,"w":0.5,"h":0.1}]}"##;
        let conn = setup();
        for project_fk in [None, Some(10)] {
            add(&conn, 1, "n", project_fk);
            ann::create(
                &conn,
                &ann::AnnotationCreate {
                    source_fk: 1,
                    anchor: ANCHOR.into(),
                    comment: String::new(),
                    project_id: project_fk,
                    ..Default::default()
                },
            )
            .unwrap();
        }

        let notes = |source_id: Option<&str>, project_id| {
            let source_id = source_id.map(|id| GivenId(id.into()));
            let list = NoteList {
                source_id,
                project_id,
            };
            list.rows(&conn).unwrap().len()
        };
        let anns = |source_id: Option<&str>, project_id| {
            let source_id = source_id.map(|id| GivenId(id.into()));
            let list = AnnotationList {
                source_id,
                project_id,
            };
            list.rows(&conn).unwrap().len()
        };
        let counts: [&dyn Fn(Option<&str>, Option<i64>) -> usize; 2] = [&notes, &anns];
        for count in counts {
            // Paper with no project filter spans library + every project.
            assert_eq!(count(Some("arxiv:1"), None), 2);
            // A bare id is found through its list of candidate ids.
            assert_eq!(count(Some("1"), None), 2);
            // Paper + project narrows to that project on both.
            assert_eq!(count(Some("arxiv:1"), Some(10)), 1);
            // Neither filter lists everything; an unknown paper nothing.
            assert_eq!(count(None, None), 2);
            assert_eq!(count(Some("ghost"), None), 0);
        }
    }
}
