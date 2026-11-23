//! Note ops: notes on a paper, optionally scoped to a project.

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Deserialize;
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{NoteDetails, NoteIn, NoteUpdateIn};
use crate::op::{register_op, Host, Op};
use crate::service::editor_project as svc_editor;
use crate::service::note::{self as svc_note, DeletedNote};
use crate::service::paper as svc_paper;
use crate::service::project as svc_project;

/// List notes, by paper and/or project; neither lists every note.
// Differs by design: a bare array (weblx reads it); an unknown paper is `[]`.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/notes", run = list, remote = Read, alias(mcp = list_notes),
     alias(mcp = get_notes_for_paper), alias(mcp = get_notes_for_project))]
pub struct NoteList {
    /// Paper source id; alone it spans the library and every project.
    #[arg(long = "paper-id")]
    #[serde(alias = "paper_id")]
    pub source_id: Option<String>,
    /// Numeric project id.
    #[arg(long)]
    pub project_id: Option<i64>,
}

pub fn list(conn: &Connection, p: &NoteList) -> Result<Vec<NoteDetails>> {
    let source_fk = match &p.source_id {
        Some(sid) => {
            match svc_paper::get_paper_root(conn, &svc_paper::canonical_source_id(conn, sid))? {
                Some(root) => Some(root.source_fk),
                None => return Ok(Vec::new()),
            }
        }
        None => None,
    };
    svc_note::list_filtered(conn, source_fk, p.project_id)
}

/// Get one note by id.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/notes/{note_id}", run = get, remote = Read, alias(mcp = get_note))]
pub struct NoteGet {
    /// Numeric note id.
    pub note_id: i64,
}

pub fn get(conn: &Connection, p: &NoteGet) -> Result<NoteDetails> {
    svc_note::get_required(conn, p.note_id)
}

/// Create a note on a paper in the library; returns the stored row.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/notes", run = create, remote = Write, alias(mcp = create_note))]
pub struct NoteCreate {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Note body.
    #[arg(default_value = "")]
    #[serde(default)]
    #[ts(as = "Option<String>", optional)]
    pub content: String,
    /// Note title.
    #[arg(long, default_value = "")]
    #[serde(default)]
    #[ts(as = "Option<String>", optional)]
    pub title: String,
    /// Scope the note to this project.
    #[arg(long)]
    pub project_id: Option<i64>,
}

pub fn create(conn: &Connection, p: &NoteCreate) -> Result<NoteDetails> {
    if p.source_id.is_empty() {
        return Err(CoreError::Validation("source_id must not be empty".into()));
    }
    if let Some(pid) = p.project_id {
        svc_project::require(conn, pid)?;
    }
    let source_fk = svc_paper::resolve_source_fk(conn, &p.source_id)?;
    svc_note::create(
        conn,
        &NoteIn {
            source_fk,
            project_fk: p.project_id,
            paper_id: None,
            title: p.title.clone(),
            content: p.content.clone(),
            uuid: None,
        },
    )
}

/// Set a note's title and/or content; returns the updated row.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(PATCH "/api/notes/{note_id}", run = update, remote = Write, alias(mcp = update_note))]
pub struct NoteUpdate {
    /// Numeric note id.
    pub note_id: i64,
    /// New title.
    #[arg(long)]
    pub title: Option<String>,
    /// New content.
    #[arg(long)]
    pub content: Option<String>,
}

pub fn update(conn: &Connection, p: &NoteUpdate) -> Result<NoteDetails> {
    svc_note::get_required(conn, p.note_id)?;
    svc_note::update(
        conn,
        &NoteUpdateIn {
            note_id: p.note_id,
            title: p.title.clone(),
            content: p.content.clone(),
        },
    )?
    .ok_or_else(|| svc_note::not_found(p.note_id))
}

/// Delete a note and its vault tree. Permanent: notes have no trash.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/notes/{note_id}", run = delete, remote = Write, alias(mcp = delete_note))]
pub struct NoteDelete {
    /// Numeric note id.
    pub note_id: i64,
}

pub async fn delete(host: Host, p: NoteDelete) -> Result<DeletedNote> {
    let vault_dir = host.vault_dir.clone();
    host.blocking(move |conn| {
        if !svc_editor::delete_note(conn, &vault_dir, p.note_id)? {
            return Err(svc_note::not_found(p.note_id));
        }
        Ok(DeletedNote {
            deleted_note_id: p.note_id,
        })
    })
    .await
}
