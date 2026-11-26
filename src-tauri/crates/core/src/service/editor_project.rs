//! editor_project service.
//!
//! An *editor project* is a NOTE whose `content` carries a small frontmatter block
//! declaring it owns an on-disk LaTeX vault:
//!
//! ```text
//! ---
//! linxiv-editor-vault: true
//! projectName: My Draft
//! mainFile: main.tex
//! ---
//! <optional body>
//! ```
//!
//! Note access goes through the sibling note service; vault FS access through
//! `service::vault`, whose `safe_path` is the trust-boundary guard. Standalone
//! projects attach to the sentinel root `texbrain:local`; vault roots are
//! `vault_dir/note_<id>`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{NaiveDateTime, Timelike};
use clap::Args;
use junc_opt::{Fields, FromRow, Select};
use rusqlite::types::{FromSqlResult, ValueRef};
use schemars::JsonSchema;
use serde::de::value::MapDeserializer;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::Seconds;
use crate::op::{json_arg, register_op, Host, Op};
use crate::service::note;
use crate::service::note::NoteCreate;
use crate::service::vault::{self, FsOp, FsResult};
use crate::storage::db::{or_default, timestamp_from_sql};
use crate::storage::queries::{note as note_q, paper};
use crate::storage::query::DbStatement;

/// Sentinel paper root for standalone editor projects (not about a specific paper).
pub const STANDALONE_SOURCE_ID: &str = "texbrain:local";

/// Frontmatter key flagging a note as an editor project owning a vault.
pub const VAULT_FLAG: &str = Frontmatter::FIELDS[0];

/// Starter main file written into a fresh vault.
pub const DEFAULT_TEX: &str = r#"\documentclass{article}

\title{Untitled Document}
\author{Author}
\date{\today}

\begin{document}
\maketitle

\section{Introduction}
Hello, world!

\end{document}
"#;

// ── frontmatter parse / build ───────────────────────────────────────────────────

/// A note's frontmatter; a key it lacks is empty.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize, Fields)]
#[serde(default, rename_all = "camelCase")]
pub struct Frontmatter {
    #[serde(rename = "linxiv-editor-vault")]
    vault: String,
    project_name: String,
    main_file: String,
}

/// Parse a note body's frontmatter. No leading `---` fence, or an unterminated
/// one, yields an empty one.
pub fn parse_frontmatter(content: &str) -> Frontmatter {
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Frontmatter::default();
    }
    let mut meta = HashMap::new();
    for line in lines {
        if line.trim() == "---" {
            let meta = MapDeserializer::<_, serde::de::value::Error>::new(meta.into_iter());
            return Frontmatter::deserialize(meta).unwrap_or_default();
        }
        if let Some((k, v)) = line.split_once(':') {
            meta.insert(k.trim(), v.trim());
        }
    }
    // Unterminated fence: not frontmatter at all.
    Frontmatter::default()
}

/// Collapse CR/LF to spaces and trim. Frontmatter is line-oriented, so a newline
/// in a value would terminate/forge the block — never let one through.
fn sanitize_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_string()
}

/// Serialize the frontmatter fence + optional body. Sanitizes the values so a
/// stray newline can never break or forge the fence.
pub fn build_content(project_name: &str, main_file: &str, body: &str) -> String {
    let meta = Frontmatter {
        vault: "true".into(),
        project_name: sanitize_line(project_name),
        main_file: sanitize_line(main_file),
    };
    let meta = serde_json::to_value(meta).and_then(serde_json::from_value);
    let meta: HashMap<String, String> = meta.expect("a struct of strings");
    let line = |key: &str| format!("{key}: {}\n", meta[key]);
    let lines: String = Frontmatter::FIELDS.iter().copied().map(line).collect();
    format!("---\n{lines}---\n{body}")
}

fn is_editor_project(meta: &Frontmatter) -> bool {
    meta.vault.eq_ignore_ascii_case("true")
}

fn whole_seconds(v: ValueRef<'_>) -> FromSqlResult<Option<Seconds>> {
    Ok(timestamp_from_sql(v)?
        .and_then(|t| t.with_nanosecond(0))
        .map(Seconds))
}

/// One editor project's listing summary (camelCase wire keys).
#[derive(Debug, Clone, Serialize, PartialEq, JsonSchema, ts_rs::TS, FromRow)]
#[serde(rename_all = "camelCase")]
#[table("NOTE")]
pub struct EditorProjectSummary {
    #[column("NOTE_SK")]
    pub note_id: i64,
    #[skip]
    pub project_name: String,
    #[skip]
    pub main_file: String,
    pub source_fk: i64,
    #[column("PROJECT_FK")]
    pub project_id: Option<i64>,
    #[from_sql(whole_seconds)]
    pub updated_at: Option<Seconds>,
}

/// A note read as an editor project: its summary columns, title and body.
#[derive(FromRow)]
#[table("NOTE")]
pub struct EditorNote {
    #[serde(flatten)]
    pub summary: EditorProjectSummary,
    #[from_sql(or_default)]
    pub title: String,
    #[column("NOTE")]
    #[from_sql(or_default)]
    pub content: String,
    // Read only so a corrupt row fails as the note read does.
    #[column("NOTE_UUID")]
    #[from_sql(or_default)]
    pub uuid: String,
    pub paper_id_fk: Option<i64>,
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
}

#[derive(Select)]
#[table("NOTE")]
#[row(EditorNote)]
struct EditorNoteGet {
    #[column("NOTE_SK")]
    note_id: i64,
}

/// `instr`, not LIKE: NOTE has BLOB affinity, and instr searches blob and text
/// rows alike.
#[derive(Select)]
#[table("NOTE")]
#[row(EditorNote)]
#[filter("instr(NOTE, :needle) > 0")]
#[filter(":project_fk IS NULL OR PROJECT_FK = :project_fk")]
#[order_by("CREATED_AT")]
struct NotesContaining<'a> {
    needle: &'a str,
    project_fk: Option<i64>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, ts_rs::TS)]
pub struct EditorProjectsResponse {
    pub projects: Vec<EditorProjectSummary>,
}

fn to_summary(note: EditorNote, meta: Frontmatter) -> EditorProjectSummary {
    let note_id = note.summary.note_id;
    let names = [meta.project_name, note.title];
    let project_name = names.into_iter().find(|s| !s.is_empty());
    let main_file = Some(meta.main_file).filter(|s| !s.is_empty());
    EditorProjectSummary {
        project_name: project_name.unwrap_or_else(|| format!("project {note_id}")),
        main_file: main_file.unwrap_or_else(default_main_file),
        ..note.summary
    }
}

/// Body of `GET /api/editor/projects/{id}/doc`. `files` is empty: the guest
/// pulls each file over the vault FS RPC instead.
#[derive(Debug, Clone, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct DocOpenPayload {
    pub main_file: String,
    pub files: HashMap<String, String>,
    pub project_name: String,
}

/// Directory backing one editor project's vault.
fn vault_root(vault_dir: &Path, note_id: i64) -> PathBuf {
    vault_dir.join(format!("note_{note_id}"))
}

// ── operations ──────────────────────────────────────────────────────────────────

/// Editor-project notes (frontmatter-flagged), newest first, optionally scoped
/// to a linXiv project.
pub fn list_projects(
    conn: &rusqlite::Connection,
    project_id: Option<i64>,
) -> Result<Vec<EditorProjectSummary>> {
    let mut out: Vec<EditorProjectSummary> = Vec::new();
    // SQL prefilters on the flag substring + project scope so we never load every
    // note body; parse_frontmatter then rejects notes that merely mention the flag.
    let flagged = NotesContaining {
        needle: VAULT_FLAG,
        project_fk: project_id,
    };
    for note in flagged.rows(conn)? {
        let meta = parse_frontmatter(&note.content);
        if !is_editor_project(&meta) {
            continue;
        }
        out.push(to_summary(note, meta));
    }
    // Newest first; None updatedAt sorts last.
    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(out)
}

/// Result of `create_project` — the 3-key wire shape, not a full summary.
#[derive(Debug, Clone, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreatedProject {
    pub note_id: i64,
    pub project_name: String,
    pub main_file: String,
}

/// Create an editor-project note + scaffold its vault with a starter main file.
pub fn create_project(
    conn: &mut rusqlite::Connection,
    vault_dir: &Path,
    p: &EditorCreate,
) -> Result<CreatedProject> {
    let line_or = |s: &str, blank: fn() -> String| {
        Some(sanitize_line(s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(blank)
    };
    let name = line_or(&p.project_name, || "Untitled".to_string());
    let main = line_or(&p.main_file, default_main_file);
    // Validate main BEFORE creating the note, so a bad name fails clean instead of
    // orphaning a vault-less note. Note 0's root stands in; only the shape matters.
    vault::safe_path(&vault_root(vault_dir, 0), &main)?;

    // Only "" (not whitespace) falls back to the standalone sentinel.
    let source_id = p.source_id.as_deref();
    let source_id = source_id
        .filter(|s| !s.is_empty())
        .unwrap_or(STANDALONE_SOURCE_ID);
    let source_fk = paper::ensure_paper_root(conn, source_id.trim())?;

    let note_id = note::create(
        conn,
        &NoteCreate {
            source_fk,
            project_id: p.project_id,
            title: name.clone(),
            content: build_content(&name, &main, ""),
            ..Default::default()
        },
    )?
    .note_id;

    // Scaffold the vault; on failure roll back the note so no flagged project is left
    // without a vault.
    if let Err(e) = vault::write_file(&vault_root(vault_dir, note_id), &main, DEFAULT_TEX, false) {
        let _ = note::delete(conn, note_id);
        return Err(e);
    }

    Ok(CreatedProject {
        note_id,
        project_name: name,
        main_file: main,
    })
}

/// `(note, frontmatter)` for an editor-project note, or `None` if the note is
/// missing or is not an editor project.
pub fn get_meta(
    conn: &rusqlite::Connection,
    note_id: i64,
) -> Result<Option<(EditorNote, Frontmatter)>> {
    let Some(note) = (EditorNoteGet { note_id }).row(conn)? else {
        return Ok(None);
    };
    let meta = parse_frontmatter(&note.content);
    if !is_editor_project(&meta) {
        return Ok(None);
    }
    Ok(Some((note, meta)))
}

/// `true` iff the note exists and is an editor project. Reads only the content
/// column instead of hydrating the full row like `get_meta`.
pub fn is_editor_project_note(conn: &rusqlite::Connection, note_id: i64) -> Result<bool> {
    Ok(note_q::get_note_content(conn, note_id)?
        .is_some_and(|c| is_editor_project(&parse_frontmatter(&c))))
}

/// Assemble the DocOpenPayload, or `None` if not an editor project. A missing
/// recorded main file falls back to `main.tex`, else the first `.tex` present.
pub fn get_doc(
    conn: &rusqlite::Connection,
    vault_dir: &Path,
    note_id: i64,
) -> Result<Option<DocOpenPayload>> {
    let (note, meta) = match get_meta(conn, note_id)? {
        Some(x) => x,
        None => return Ok(None),
    };
    let summary = to_summary(note, meta);
    let mut main = summary.main_file;

    let existing = vault::list_files(&vault_root(vault_dir, note_id))?;
    if !existing.contains(&main) {
        if existing.contains(&default_main_file()) {
            main = default_main_file();
        } else if let Some(first) = existing
            .iter()
            .filter(|p| p.to_lowercase().ends_with(".tex"))
            .min()
        {
            main = first.clone();
        }
    }

    Ok(Some(DocOpenPayload {
        main_file: main,
        files: HashMap::new(),
        project_name: summary.project_name,
    }))
}

/// Delete a note and, if it is an editor project, its vault tree. The frontmatter
/// is read first — after the row is gone the vault can no longer be identified.
/// `false` if no note matched (nothing deleted).
pub fn delete_note(conn: &rusqlite::Connection, vault_dir: &Path, note_id: i64) -> Result<bool> {
    let is_editor_project = is_editor_project_note(conn, note_id)?;
    if !note::delete(conn, note_id)? {
        return Ok(false);
    }
    if is_editor_project {
        vault::delete_vault(&vault_root(vault_dir, note_id));
    }
    Ok(true)
}

// ── ops ─────────────────────────────────────────────────────────────────────────

/// List editor projects, newest first, optionally scoped to a linXiv project.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/editor/projects", remote = Read, run = Ok(EditorProjectsResponse { projects: list_projects(conn, p.project_id)? }))]
pub struct EditorList {
    /// Only projects in this linXiv project.
    #[arg(long)]
    pub project_id: Option<i64>,
}

/// Create an editor project: a note plus its scaffolded vault.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(POST "/api/editor/projects", remote = Write, run = {
         // Only "" is a 422; whitespace passes and is sanitized to "Untitled".
         if p.project_name.is_empty() {
             let message = "project_name must not be empty";
             return Err(CoreError::Validation(message.into()));
         }
         let vault_dir = host.vault_dir.clone();
         host.blocking(move |c| create_project(c, &vault_dir, &p)).await
     })]
pub struct EditorCreate {
    /// Project name; empty is refused, whitespace becomes "Untitled".
    pub project_name: String,
    /// Main file inside the vault.
    #[arg(long, default_value_t = default_main_file())]
    #[serde(default = "default_main_file")]
    #[ts(as = "Option<String>", optional)]
    pub main_file: String,
    /// Paper the project is about (default: standalone).
    #[arg(long)]
    pub source_id: Option<String>,
    /// linXiv project to file it under.
    #[arg(long)]
    pub project_id: Option<i64>,
}

const NOT_EDITOR: &str = "Editor project not found";

fn default_main_file() -> String {
    "main.tex".to_string()
}

/// The doc the editor opens: main file and project name.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/editor/projects/{note_id}/doc", verb = doc, remote = Read, run = {
         let vault_dir = host.vault_dir.clone();
         host.blocking(move |c| get_doc(c, &vault_dir, p.note_id))
             .await?
             .ok_or_else(|| CoreError::NotFound(NOT_EDITOR.into()))
     })]
pub struct EditorDoc {
    pub note_id: i64,
}

/// Run one filesystem op inside an editor project's vault.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/editor/vault/{note_id}/fs", verb = fs, remote = Write, run = fs)]
pub struct EditorFs {
    pub note_id: i64,
    /// The op as JSON, e.g. `{"kind": "list", "path": ""}`.
    #[arg(long, value_parser = json_arg::<FsOp>)]
    #[serde(flatten)]
    pub op: FsOp,
}

async fn fs(host: Host, p: EditorFs) -> Result<FsResult> {
    let vault_dir = host.vault_dir.clone();
    host.blocking(move |conn| {
        if !is_editor_project_note(conn, p.note_id)? {
            return Err(CoreError::NotFound(NOT_EDITOR.into()));
        }
        // run_fs_op only fails NotFound / BadRequest / Internal; all but NotFound answer 400.
        vault::run_fs_op(&vault_root(&vault_dir, p.note_id), &p.op).map_err(|e| match e {
            CoreError::NotFound(s) => CoreError::NotFound(format!("Not found: {s}")),
            other => CoreError::BadRequest(other.to_string()),
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CoreError;
    use crate::models::NoteDetails;
    use crate::service::note::NoteList;
    use crate::storage::query::DbCommand;
    use crate::test_support::db;

    fn all_notes(conn: &rusqlite::Connection) -> Result<Vec<NoteDetails>> {
        NoteList {
            source_id: None,
            project_id: None,
        }
        .rows(conn)
    }

    /// Standalone, so the texbrain:local root is created.
    fn draft(project_name: &str, main_file: &str) -> EditorCreate {
        EditorCreate {
            project_name: project_name.into(),
            main_file: main_file.into(),
            source_id: None,
            project_id: None,
        }
    }

    #[test]
    fn parse_frontmatter_variants() {
        // Full block: meta parsed, body after the closing fence ignored.
        let m = parse_frontmatter(
            "---\nlinxiv-editor-vault: true\nprojectName: My Draft\n---\nhello\nworld",
        );
        assert_eq!(m.vault, "true");
        assert_eq!(m.project_name, "My Draft");

        // No leading fence.
        assert_eq!(parse_frontmatter("just a note"), Frontmatter::default());

        // Unterminated fence: no partial parse.
        let unterminated = parse_frontmatter("---\nprojectName: X\nno closing fence");
        assert_eq!(unterminated, Frontmatter::default());

        // Empty.
        assert_eq!(parse_frontmatter(""), Frontmatter::default());
    }

    #[test]
    fn build_content_sanitizes_and_roundtrips() {
        // A newline in the project name must not forge/terminate the fence.
        let c = build_content("evil\n---\nmainFile: hacked.tex", "main.tex", "body");
        let m = parse_frontmatter(&c);
        assert!(is_editor_project(&m));
        assert_eq!(m.project_name, "evil --- mainFile: hacked.tex");
        assert_eq!(m.main_file, "main.tex");
        assert!(c.ends_with("\n---\nbody"));
    }

    /// Seed two editor-project notes (one project-scoped) + one plain note.
    fn seed_notes(conn: &rusqlite::Connection) {
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID) VALUES (1, 'arxiv:1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO PROJECT (PROJECT_FK, NAME) VALUES (5, 'P')",
            [],
        )
        .unwrap();
        let ed = build_content("Draft A", "main.tex", "");
        conn.execute(
            "INSERT INTO NOTE (SOURCE_FK, PROJECT_FK, TITLE, NOTE, CREATED_AT, UPDATED_AT) \
             VALUES (1, NULL, 'Draft A', ?1, '2024-01-01 10:00:00', '2024-01-01 10:00:00')",
            [&ed],
        )
        .unwrap();
        let ed2 = build_content("Draft B", "main.tex", "");
        conn.execute(
            "INSERT INTO NOTE (SOURCE_FK, PROJECT_FK, TITLE, NOTE, CREATED_AT, UPDATED_AT) \
             VALUES (1, 5, 'Draft B', ?1, '2024-02-02 10:00:00', '2024-02-02 10:00:00')",
            [&ed2],
        )
        .unwrap();
        // Plain note, not an editor project — must be skipped.
        conn.execute(
            "INSERT INTO NOTE (SOURCE_FK, PROJECT_FK, TITLE, NOTE, CREATED_AT, UPDATED_AT) \
             VALUES (1, NULL, 'plain', 'just an annotation', '2024-03-03 10:00:00', '2024-03-03 10:00:00')",
            [],
        )
        .unwrap();
        // Mentions the flag in its body but has no frontmatter — the SQL prefilter
        // matches it, so this pins that parse_frontmatter still excludes it.
        conn.execute(
            "INSERT INTO NOTE (SOURCE_FK, PROJECT_FK, TITLE, NOTE, CREATED_AT, UPDATED_AT) \
             VALUES (1, NULL, 'impostor', 'talking about linxiv-editor-vault: true in prose', \
             '2024-04-04 10:00:00', '2024-04-04 10:00:00')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn list_projects_filters_and_sorts() {
        let conn = db();
        conn.execute("INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (5, 'P')", [])
            .unwrap();
        seed_notes(&conn);

        // All editor projects, newest first (Draft B updated after Draft A).
        let all = list_projects(&conn, None).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].project_name, "Draft B");
        assert_eq!(all[1].project_name, "Draft A");
        let wire = serde_json::to_value(all[0].updated_at).unwrap();
        assert_eq!(wire, "2024-02-02T10:00:00");
        assert_eq!(all[0].main_file, "main.tex");

        // Scoped to project 5: only Draft B.
        let scoped = list_projects(&conn, Some(5)).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].project_name, "Draft B");
    }

    /// The vault step is why note deletes route through here:
    /// dropping the row alone leaves `note_<id>/` on disk forever.
    #[test]
    fn delete_note_removes_the_vault_tree() {
        let mut conn = db();
        let vault = tempfile::tempdir().unwrap();
        let created = create_project(&mut conn, vault.path(), &draft("Draft", "main.tex")).unwrap();
        let root = vault.path().join(format!("note_{}", created.note_id));
        assert!(root.is_dir());

        assert!(delete_note(&conn, vault.path(), created.note_id).unwrap());
        assert!(!root.exists());
        assert!(get_meta(&conn, created.note_id).unwrap().is_none());
        // Second delete finds no row.
        assert!(!delete_note(&conn, vault.path(), created.note_id).unwrap());
    }

    /// A plain note owns no vault, so the delete must not touch the vault dir.
    #[test]
    fn delete_note_leaves_non_editor_vault_alone() {
        let conn = db();
        let vault = tempfile::tempdir().unwrap();
        seed_notes(&conn);
        let plain_id = all_notes(&conn)
            .unwrap()
            .into_iter()
            .find(|n| n.title == "plain")
            .unwrap()
            .note_id;
        let stray = vault.path().join(format!("note_{plain_id}"));
        std::fs::create_dir_all(&stray).unwrap();

        assert!(delete_note(&conn, vault.path(), plain_id).unwrap());
        assert!(stray.is_dir());
    }

    #[test]
    fn create_scaffolds_vault_and_get_doc_reads_it() {
        let mut conn = db();
        let vault = tempfile::tempdir().unwrap();

        let created =
            create_project(&mut conn, vault.path(), &draft("My Paper", "main.tex")).unwrap();
        assert_eq!(created.project_name, "My Paper");
        assert_eq!(created.main_file, "main.tex");

        // The note is a real editor project, attached to the sentinel root.
        let (note, meta) = get_meta(&conn, created.note_id).unwrap().unwrap();
        assert!(is_editor_project(&meta));
        let sid = paper::RootByFk {
            source_fk: note.summary.source_fk,
        }
        .scalar::<String>(&conn)
        .unwrap()
        .unwrap();
        assert_eq!(sid, STANDALONE_SOURCE_ID);

        // The starter file is really on disk under the note's vault root.
        let f = vault
            .path()
            .join(format!("note_{}", created.note_id))
            .join("main.tex");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), DEFAULT_TEX);

        // get_doc returns the recorded main file + an empty files map.
        let doc = get_doc(&conn, vault.path(), created.note_id)
            .unwrap()
            .unwrap();
        assert_eq!(doc.main_file, "main.tex");
        assert!(doc.files.is_empty());
        assert_eq!(doc.project_name, "My Paper");
    }

    #[test]
    fn create_rejects_unsafe_main_before_touching_db() {
        let mut conn = db();
        let vault = tempfile::tempdir().unwrap();
        let err =
            create_project(&mut conn, vault.path(), &draft("X", "../escape.tex")).unwrap_err();
        // vault::safe_path maps traversal to BadRequest (HTTP 400).
        assert!(matches!(err, CoreError::BadRequest(_)));
        // No note was created (validation happens before any insert).
        assert!(all_notes(&conn).unwrap().is_empty());
    }

    #[test]
    fn create_rolls_back_note_when_scaffold_fails() {
        let mut conn = db();
        // vault_dir is a regular FILE, so the vault scaffold fails -> rollback.
        let tmp = tempfile::tempdir().unwrap();
        let bogus = tmp.path().join("not_a_dir");
        std::fs::write(&bogus, b"x").unwrap();

        let err = create_project(&mut conn, &bogus, &draft("X", "main.tex")).unwrap_err();
        assert!(matches!(err, CoreError::Internal(_)));
        // The note was deleted on the scaffold failure.
        assert!(all_notes(&conn).unwrap().is_empty());
    }

    #[test]
    fn get_doc_falls_back_to_present_tex() {
        let mut conn = db();
        let vault = tempfile::tempdir().unwrap();
        let created = create_project(&mut conn, vault.path(), &draft("P", "main.tex")).unwrap();

        // Simulate an in-editor rename: remove main.tex, drop a different .tex.
        let root = vault.path().join(format!("note_{}", created.note_id));
        std::fs::remove_file(root.join("main.tex")).unwrap();
        std::fs::write(root.join("zebra.tex"), b"\\documentclass{article}").unwrap();

        // Recorded main (main.tex) is gone -> falls back to the present .tex.
        let doc = get_doc(&conn, vault.path(), created.note_id)
            .unwrap()
            .unwrap();
        assert_eq!(doc.main_file, "zebra.tex");
    }

    #[test]
    fn get_meta_none_for_missing_and_plain_notes() {
        let conn = db();
        seed_notes(&conn);
        assert!(get_meta(&conn, 9999).unwrap().is_none()); // missing
                                                           // The plain note is not an editor project.
        let plain = all_notes(&conn)
            .unwrap()
            .into_iter()
            .find(|n| n.title == "plain")
            .unwrap();
        assert!(get_meta(&conn, plain.note_id).unwrap().is_none());
        assert!(get_doc(&conn, Path::new("/nope"), plain.note_id)
            .unwrap()
            .is_none());
    }
}
