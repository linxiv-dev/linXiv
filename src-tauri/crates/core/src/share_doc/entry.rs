//! What a share document lists by key, and the rows its notes and annotations are kept as.

use std::borrow::Cow;
use std::collections::HashSet;
use std::hash::Hash;

use autosurgeon::reconcile::LoadKey;
use autosurgeon::Reconcile;
use chrono::NaiveDateTime;
use rusqlite::{Connection, Row};

use super::{truncate_text, SharedAnnotation, SharedNote};
use crate::error::Result;
use crate::models::{validate_anchor, AnnotationDetails, NoteDetails};
use crate::service::annotation::{AnnotationCreate, AnnotationDelete, AnnotationUpdate};
use crate::service::note::{NoteCreate, NoteUpdate};
use crate::service::{annotation as annotation_svc, note as note_svc};
use crate::storage::db::Now;
use crate::storage::queries::{annotation::AnnotationsOfProject, note::NotesOfProject};
use crate::storage::query::DbStatement;

/// The `#[key]` of a list member.
pub fn key_of<T: Reconcile>(item: &T) -> Option<T::Key<'_>> {
    match item.key() {
        LoadKey::Found(key) => Some(key),
        LoadKey::NoKey | LoadKey::KeyNotFound => None,
    }
}

/// Those of `a` that `b` lacks.
pub fn missing<'a, T>(a: &'a [T], b: &'a [T]) -> impl Iterator<Item = &'a T>
where
    T: Reconcile<Key<'a>: Eq + Hash>,
{
    let has: HashSet<_> = b.iter().map(key_of).collect();
    a.iter().filter(move |x| !has.contains(&key_of(*x)))
}

/// A shared note or annotation.
pub trait Entry: for<'k> Reconcile<Key<'k> = Cow<'k, String>> {
    const KIND: &'static str;
    /// Its library row.
    type Row: for<'r> TryFrom<&'r Row<'r>, Error = rusqlite::Error>;
    /// What a diff heads it with: an annotation has only its paper's source id.
    fn title(&self) -> &str;
    fn text(&self) -> &str;
    fn changed(&self, old: &Self) -> bool {
        self.text() != old.text()
    }
    fn updated_at(&self) -> Option<&String>;
    /// The paper to create it on, if it can be created.
    fn paper(&self) -> Option<&str>;
    /// Uuid and last update.
    fn stamp(row: &Self::Row) -> (&String, Option<NaiveDateTime>);
    /// The rows in a project, or (None) the library's project-less ones.
    fn rows(conn: &Connection, project_fk: Option<i64>) -> Result<Vec<Self::Row>> {
        Self::scope(project_fk).rows(conn)
    }
    fn scope(project_fk: Option<i64>) -> impl DbStatement<Row = Self::Row>;
    fn taken(conn: &Connection, uuid: &str) -> Result<bool>;
    fn create(&self, conn: &Connection, source_fk: i64, project_fk: Option<i64>) -> Result<()>;
    /// Writes only what differs.
    fn update(&self, conn: &Connection, row: &Self::Row) -> Result<()>;
    fn delete(conn: &Connection, row: &Self::Row) -> Result<()>;
}

impl Entry for SharedNote {
    const KIND: &'static str = "note";
    type Row = NoteDetails;

    fn title(&self) -> &str {
        &self.title
    }
    fn text(&self) -> &str {
        &self.body
    }
    fn changed(&self, old: &Self) -> bool {
        self.title != old.title || self.body != old.body
    }
    fn updated_at(&self) -> Option<&String> {
        self.updated_at.as_ref()
    }
    fn paper(&self) -> Option<&str> {
        self.paper_source_id.as_deref()
    }
    fn stamp(row: &NoteDetails) -> (&String, Option<NaiveDateTime>) {
        (&row.uuid, row.updated_at)
    }
    fn scope(project_fk: Option<i64>) -> impl DbStatement<Row = NoteDetails> {
        NotesOfProject { project_fk }
    }
    fn taken(conn: &Connection, uuid: &str) -> Result<bool> {
        note_svc::uuid_taken(conn, uuid)
    }
    fn create(&self, conn: &Connection, source_fk: i64, project_fk: Option<i64>) -> Result<()> {
        let note = NoteCreate {
            source_fk,
            title: truncate_text(&self.title),
            content: truncate_text(&self.body),
            project_id: project_fk,
            uuid: Some(self.uuid.clone()),
            ..Default::default()
        };
        note_svc::create(conn, &note).map(drop)
    }
    fn update(&self, conn: &Connection, row: &NoteDetails) -> Result<()> {
        let (title, content) = (truncate_text(&self.title), truncate_text(&self.body));
        if row.title == title && row.content == content {
            return Ok(());
        }
        let note = NoteUpdate {
            now: Now,
            note_id: row.note_id,
            title: Some(title),
            content: Some(content),
        };
        note.row(conn).map(drop)
    }
    fn delete(conn: &Connection, row: &NoteDetails) -> Result<()> {
        note_svc::delete(conn, row.note_id).map(drop)
    }
}

impl Entry for SharedAnnotation {
    const KIND: &'static str = "annotation";
    type Row = AnnotationDetails;

    fn title(&self) -> &str {
        &self.paper_source_id
    }
    fn text(&self) -> &str {
        &self.comment
    }
    fn updated_at(&self) -> Option<&String> {
        self.updated_at.as_ref()
    }
    /// Bad anchor: skip, don't fail (export_import).
    fn paper(&self) -> Option<&str> {
        let valid = validate_anchor(&self.anchor).is_ok();
        valid.then_some(&self.paper_source_id)
    }
    fn stamp(row: &AnnotationDetails) -> (&String, Option<NaiveDateTime>) {
        (&row.uuid, row.updated_at)
    }
    fn scope(project_fk: Option<i64>) -> impl DbStatement<Row = AnnotationDetails> {
        AnnotationsOfProject { project_fk }
    }
    fn taken(conn: &Connection, uuid: &str) -> Result<bool> {
        annotation_svc::uuid_taken(conn, uuid)
    }
    fn create(&self, conn: &Connection, source_fk: i64, project_fk: Option<i64>) -> Result<()> {
        let annotation = AnnotationCreate {
            source_fk,
            anchor: self.anchor.clone(),
            comment: truncate_text(&self.comment),
            project_id: project_fk,
            uuid: Some(self.uuid.clone()),
            ..Default::default()
        };
        annotation_svc::create(conn, &annotation).map(drop)
    }
    /// The anchor is canonically immutable; only the comment updates.
    fn update(&self, conn: &Connection, row: &AnnotationDetails) -> Result<()> {
        let comment = truncate_text(&self.comment);
        if row.comment == comment {
            return Ok(());
        }
        let annotation = AnnotationUpdate {
            now: Now,
            annotation_id: row.annotation_id,
            comment,
            anchor: None,
        };
        annotation.row(conn).map(drop)
    }
    fn delete(conn: &Connection, row: &AnnotationDetails) -> Result<()> {
        let annotation_id = row.annotation_id;
        AnnotationDelete { annotation_id }.row(conn).map(drop)
    }
}
