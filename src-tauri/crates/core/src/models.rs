//! Domain models + the API serializers. Plan §5.1/§5.2, D16.
//! D16 NON-NEGOTIABLE: `SearchResultOut` and `PaperDetails` are TWO DISTINCT
//! serializers and must NOT be unified — their JSON contracts differ
//! (`paper_url`/`primary_category`/`entry_id` + `published=""` sentinel vs.
//! `url`/`category` + `published: null`).
//!
//! Dates/datetimes serialize as ISO strings. LIST columns (categories/authors/
//! tags) are `Vec<String>` here — JSON-string (de)serialization is storage's concern.

use chrono::{DateTime, NaiveDate, NaiveDateTime, ParseResult, Utc};
use junc_opt::FromRow;
use rusqlite::types::{FromSqlResult, ValueRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::storage::db::{
    color_from_sql, count_from_sql, date_from_sql, enum_from_sql, list_from_sql, or_default,
    timestamp_from_sql,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Bare paper ID with the source namespace prefix removed:
/// `"arxiv:2204.12985"` -> `"2204.12985"`; no colon -> unchanged.
pub fn strip_namespace(source_id: &str) -> String {
    source_id
        .split_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(source_id)
        .to_string()
}

pub const OPENALEX_ID_PREFIX: &str = "openalex:";
pub const DOI_ID_PREFIX: &str = "doi:";
pub const LOCAL_ID_PREFIX: &str = "local:";

/// Namespaced `source_id` construction (CONTEXT.md § source_id, ADR 0002) —
/// the inverse of [`strip_namespace`].
pub fn openalex_source_id(work_id: &str) -> String {
    format!("{OPENALEX_ID_PREFIX}{work_id}")
}

pub fn doi_source_id(doi: &str) -> String {
    format!("{DOI_ID_PREFIX}{doi}")
}

pub fn local_source_id(hash: &str) -> String {
    format!("{LOCAL_ID_PREFIX}{hash}")
}

/// Strip one leading provider prefix if present (at most once, never
/// mid-string), else return the id unchanged.
pub fn strip_provider_prefix<'a>(source_id: &'a str, prefix: &str) -> &'a str {
    source_id.strip_prefix(prefix).unwrap_or(source_id)
}

pub fn color_to_hex(color: i32) -> String {
    format!("#{color:06x}")
}

fn color_hex_from_sql(v: ValueRef<'_>) -> FromSqlResult<Option<String>> {
    Ok(color_from_sql(v)?.map(color_to_hex))
}

/// The `0001-01-01` sentinel marking "no published date": smallest date, so it
/// sinks under DESC but reads as a real year-1 date wherever forwarded raw.
pub const NO_PUBLISHED_DATE: &str = "0001-01-01";

pub(crate) fn date_min() -> NaiveDate {
    NaiveDate::from_ymd_opt(1, 1, 1).expect("0001-01-01 is a valid date")
}

/// A `YYYY-MM-DD` date.
pub(crate) fn parse_date(s: &str) -> ParseResult<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
}

/// `YYYY[-MM[-DD]]`; what it lacks is 1.
pub(crate) fn parse_partial_date(s: &str) -> Option<NaiveDate> {
    let mut parts = s.splitn(3, '-');
    let year = parts.next()?.parse().ok()?;
    let mut part = || parts.next().map_or(Some(1), |p| p.parse().ok());
    date_of(year, Some(part()?), Some(part()?))
}

/// The date of its parts; a missing month or day is 1, one that can't be is `None`.
pub(crate) fn date_of(year: i64, month: Option<i64>, day: Option<i64>) -> Option<NaiveDate> {
    let part = |p: Option<i64>| p.unwrap_or(1).try_into().ok();
    NaiveDate::from_ymd_opt(year.try_into().ok()?, part(month)?, part(day)?)
}

/// What an import without a date gets.
pub(crate) fn date_unknown() -> NaiveDate {
    NaiveDate::from_ymd_opt(1900, 1, 1).expect("1900-01-01 is a valid date")
}

/// An RFC 3339 time.
pub fn parse_time(s: &str) -> ParseResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).map(|t| t.to_utc())
}

// ---------------------------------------------------------------------------
// PaperMetadata — normalized, source-agnostic record
// ---------------------------------------------------------------------------

/// Normalized paper shape the `sources/` fetchers produce.
/// `categories`/`tags` stay `Option` here, unlike the DB-row `PaperDetails`
/// where they default to an empty `Vec`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct PaperMetadata {
    /// Namespaced ID, e.g. "arxiv:2204.12985", "openalex:W31...", "local:{hash}".
    pub source_id: String,
    /// Defaults to 1 for non-arxiv sources.
    pub version: i64,
    pub title: String,
    pub authors: Vec<String>,
    pub published: NaiveDate,
    #[serde(default)]
    pub updated: Option<NaiveDate>,
    pub summary: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub categories: Option<Vec<String>>,
    #[serde(default)]
    pub doi: Option<String>,
    #[serde(default)]
    pub journal_ref: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// Backend that produced this record; stored as PAPER_META.PROVIDER.
    #[serde(default)]
    pub source: Option<String>,
    /// Index-aligned with `authors` (same length when present); `None` per-author
    /// where the source didn't carry one. crossref/openalex + import set it.
    #[serde(default)]
    pub author_orcids: Option<Vec<Option<String>>>,
}

impl PaperMetadata {
    /// Version 1 of a paper, with what every paper has.
    pub fn new(
        source_id: impl Into<String>,
        title: impl Into<String>,
        authors: Vec<String>,
        published: NaiveDate,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            source_id: source_id.into(),
            version: 1,
            title: title.into(),
            authors,
            published,
            updated: None,
            summary: summary.into(),
            category: None,
            categories: None,
            doi: None,
            journal_ref: None,
            comment: None,
            url: None,
            tags: None,
            source: None,
            author_orcids: None,
        }
    }
}

/// Strip an `http(s)://orcid.org/` prefix + trailing slash/query/fragment,
/// uppercase the checksum digit. `None` if not `\d{4}-\d{4}-\d{4}-\d{3}[\dX]`.
pub fn normalize_orcid(raw: &str) -> Option<String> {
    let t = raw.trim();
    let t = ["https://orcid.org/", "http://orcid.org/"]
        .iter()
        .find_map(|p| t.strip_prefix(p))
        .unwrap_or(t);
    let t = t.split(['?', '#']).next().unwrap_or(t);
    let t = t.trim_end_matches('/');
    let up = t.to_uppercase();
    is_orcid_shaped(&up).then_some(up)
}

/// `\d{4}-\d{4}-\d{4}-\d{3}[\dX]` — the ORCID iD checksum-digit shape.
fn is_orcid_shaped(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 19
        && b[4] == b'-'
        && b[9] == b'-'
        && b[14] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..9].iter().all(u8::is_ascii_digit)
        && b[10..14].iter().all(u8::is_ascii_digit)
        && b[15..18].iter().all(u8::is_ascii_digit)
        && (b[18].is_ascii_digit() || b[18] == b'X')
}

// ---------------------------------------------------------------------------
// SERIALIZER 1 — SearchResultOut
// ---------------------------------------------------------------------------

/// Search-result wire shape. D16: distinct from `PaperDetails`; do not unify.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct SearchResultOut {
    pub source_id: String,
    pub version: i64,
    pub title: String,
    pub summary: String,
    pub authors: Vec<String>,
    /// "" when published is the `0001-01-01` sentinel; else ISO date.
    pub published: String,
    pub paper_url: String,
    pub primary_category: String,
    /// The `source_id` verbatim; `source_id` above is namespace-stripped.
    pub entry_id: String,
}

impl From<PaperMetadata> for SearchResultOut {
    fn from(m: PaperMetadata) -> Self {
        SearchResultOut {
            source_id: strip_namespace(&m.source_id),
            version: m.version,
            title: m.title,
            summary: m.summary,
            authors: m.authors,
            published: if m.published == date_min() {
                String::new()
            } else {
                m.published.to_string() // ISO "YYYY-MM-DD"
            },
            paper_url: m.url.unwrap_or_default(),
            primary_category: m.category.unwrap_or_default(),
            entry_id: m.source_id,
        }
    }
}

/// `doi save` reply.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct DoiSaveResponse {
    pub metadata: PaperMetadata,
    pub saved: bool,
    /// Whether the requested publisher PDF was attached; null when none was asked for.
    pub pdf_saved: Option<bool>,
}

/// `{"ok": true}` — the bare acknowledgement for writes with nothing else to report.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct OkReceipt {
    pub ok: bool,
}

// ---------------------------------------------------------------------------
// SERIALIZER 2 — PaperDetails
// ---------------------------------------------------------------------------

/// Full paper view. D16: distinct from `SearchResultOut`; do not unify.
/// `published`/`updated` are `Option<NaiveDate>` -> ISO string or `null`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS, FromRow)]
#[table("papers", "latest_papers")]
pub struct PaperDetails {
    pub paper_id: i64,
    pub source_id: String,
    pub version: i64,
    pub title: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    #[from_sql(date_from_sql)]
    pub published: Option<NaiveDate>,
    #[serde(default)]
    #[from_sql(date_from_sql)]
    pub updated: Option<NaiveDate>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub doi: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    #[from_sql(list_from_sql)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub journal_ref: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    #[from_sql(list_from_sql)]
    pub authors: Vec<String>,
    #[serde(default)]
    #[from_sql(list_from_sql)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub has_pdf: bool,
    #[serde(default)]
    pub pdf_path: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// Search-index payload, not a display field: megabytes of TeX per paper
    /// once ingestion runs. `ts(skip)` mirrors `skip_serializing` — ts-rs's
    /// serde-compat only understands the unconditional `skip`.
    #[serde(default, skip_serializing)]
    #[ts(skip)]
    #[skip]
    pub full_text: Option<String>,
    #[serde(default)]
    #[from_sql(or_default)]
    pub downloaded_source: bool,
    /// Never null: PAPER.SOURCE_FK is NOT NULL and every reader selects from
    /// the `papers` view.
    pub source_fk: i64,
}

/// Aggregate of all stored versions. Latest version's display fields, except
/// `published` (oldest); `versions` is oldest-first.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, TS)]
pub struct PaperDetailsAll {
    pub source_id: String,
    pub latest_version: i64,
    pub title: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub published: Option<NaiveDate>,
    #[serde(default)]
    pub updated: Option<NaiveDate>,
    #[serde(default)]
    pub doi: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub journal_ref: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub versions: Vec<PaperDetails>,
}

// ---------------------------------------------------------------------------
// Authors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS, FromRow)]
#[table("AUTHOR")]
pub struct BasicAuthorDetails {
    #[column("AUTHOR_FK")]
    pub author_id: i64,
    #[serde(default)]
    #[column("AUTHOR_ORCID")]
    pub orcid: Option<String>,
    #[serde(default)]
    #[column("AUTHOR_FULL_NAME")]
    pub full_name: Option<String>,
    #[serde(default)]
    #[column("AUTHOR_FIRST")]
    pub first_name: Option<String>,
    #[serde(default)]
    #[column("AUTHOR_LAST")]
    pub last_name: Option<String>,
}

/// Flattened `BasicAuthorDetails` base + `paper_count`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS, FromRow)]
#[table("AUTHOR")]
pub struct AuthorWithCount {
    #[serde(flatten)]
    pub base: BasicAuthorDetails,
    #[serde(default)]
    #[column("author_paper_counts.paper_count")]
    pub paper_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS, FromRow)]
#[table("latest_papers")]
pub struct AuthorPaperPreview {
    pub paper_id: i64,
    pub source_id: String,
    pub source_fk: i64,
    pub version: i64,
    #[serde(default)]
    pub title: Option<String>,
}

/// Flattened author + `paper_count` + `papers` — the author-detail composite every
/// surface of the author get op emits.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct AuthorWithPapers {
    #[serde(flatten)]
    pub base: BasicAuthorDetails,
    pub paper_count: usize,
    pub papers: Vec<AuthorPaperPreview>,
}

/// Author merge reply: the canonical author's detail, its id and the ids folded in.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct AuthorMergeResponse {
    #[serde(flatten)]
    pub detail: AuthorWithPapers,
    pub canonical_id: i64,
    pub merged_ids: Vec<i64>,
}

// ---------------------------------------------------------------------------
// Project
// ---------------------------------------------------------------------------

/// One of "active"/"archived"/"deleted" — validates at deserialize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Active,
    Archived,
    Deleted,
}

/// The one parse of a user-supplied status string, and the one message a bad one
/// gets. Route, CLI and MCP all come through here (ADR 0010 — locality).
impl std::str::FromStr for Status {
    type Err = crate::error::CoreError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        enum_from_sql(s.into()).map_err(|_| {
            crate::error::CoreError::Validation(format!(
                "Invalid status {}. Use 'active', 'archived', or 'deleted'.",
                crate::formats::pyrepr(s)
            ))
        })
    }
}

#[derive(Debug, Clone, Deserialize, FromRow)]
#[table("PROJECT")]
pub struct ProjectDetails {
    #[serde(default)]
    #[column("PROJECT_FK")]
    pub id: Option<i64>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    #[from_sql(or_default)]
    pub description: String,
    #[serde(default)]
    #[from_sql(color_from_sql)]
    pub color: Option<i32>,
    #[serde(default)]
    #[skip]
    pub project_tags: Vec<String>,
    #[serde(default)]
    #[skip]
    pub source_fks: Vec<i64>,
    #[serde(default)]
    #[from_sql(enum_from_sql)]
    pub status: Status,
    #[serde(default)]
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
    #[serde(default)]
    #[from_sql(timestamp_from_sql)]
    pub updated_at: Option<NaiveDateTime>,
    #[serde(default)]
    #[from_sql(timestamp_from_sql)]
    pub archived_at: Option<NaiveDateTime>,
    /// Share identity (uuid v4); NULL until publish or import.
    #[serde(default)]
    pub share_id: Option<String>,
}

// SERIALIZER 3 — ProjectOut: the one project wire shape, emitted identically by
// the route, the CLI and MCP (ADR-0011 scope). `ProjectDetails` itself is
// deliberately NOT Serialize so no surface can bypass this shape: `source_fks` →
// namespaced `source_ids`, `color` → `color_hex`.
#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("PROJECT")]
pub struct ProjectOut {
    /// Never null: `ProjectDetails.id` is optional only because that struct
    /// doubles as the pre-insert shape.
    #[column("PROJECT_FK")]
    pub id: i64,
    pub name: String,
    #[from_sql(or_default)]
    pub description: String,
    #[column("COLOR")]
    #[from_sql(color_hex_from_sql)]
    pub color_hex: Option<String>,
    // Linked tags always carry a label in practice; nulls are dropped.
    #[expr(
        "(SELECT json_group_array(t.TAG ORDER BY t.TAG) FROM PROJECT_TO_TAG ptt \
         JOIN TAG t ON t.TAG_FK = ptt.TAG_FK \
         WHERE ptt.PROJECT_FK = PROJECT.PROJECT_FK AND t.TAG IS NOT NULL)"
    )]
    #[from_sql(list_from_sql)]
    pub project_tags: Vec<String>,
    #[expr(
        "(SELECT json_group_array(r.SOURCE_ID ORDER BY ptp.PROJECT_TO_PAPER_FK) \
         FROM PROJECT_TO_PAPER ptp JOIN PAPER_ROOTS r ON r.SOURCE_FK = ptp.SOURCE_FK \
         WHERE ptp.PROJECT_FK = PROJECT.PROJECT_FK AND r.STATUS = 'active')"
    )]
    #[from_sql(list_from_sql)]
    pub source_ids: Vec<String>,
    #[expr(
        "(SELECT COUNT(*) FROM PROJECT_TO_PAPER ptp \
         JOIN PAPER_ROOTS r ON r.SOURCE_FK = ptp.SOURCE_FK \
         WHERE ptp.PROJECT_FK = PROJECT.PROJECT_FK AND r.STATUS = 'active')"
    )]
    #[from_sql(count_from_sql)]
    pub paper_count: usize,
    #[from_sql(enum_from_sql)]
    pub status: Status,
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub updated_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub archived_at: Option<NaiveDateTime>,
    pub share_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Note — `note_id` serializes as "id"
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS, FromRow)]
#[table("NOTE")]
pub struct NoteDetails {
    /// NOTE_SK is the primary key; a read row always has one.
    #[serde(rename = "id")]
    #[column("NOTE_SK")]
    pub note_id: i64,
    /// Stable identity (uuid v4) surviving export/import + share.
    #[serde(default)]
    #[column("NOTE_UUID")]
    #[from_sql(or_default)]
    pub uuid: String,
    pub source_fk: i64,
    #[serde(default)]
    pub paper_id_fk: Option<i64>,
    #[serde(default)]
    #[column("PROJECT_FK")]
    pub project_id: Option<i64>,
    #[from_sql(or_default)]
    pub title: String,
    #[column("NOTE")]
    #[from_sql(or_default)]
    pub content: String,
    #[serde(default)]
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
    #[serde(default)]
    #[from_sql(timestamp_from_sql)]
    pub updated_at: Option<NaiveDateTime>,
}

// ---------------------------------------------------------------------------
// Annotation (PDF highlights) — `annotation_id` serializes as "id", like
// NoteDetails. ANCHOR is opaque JSON (size-capped by validate_anchor; the
// frontend renderer reads its structure); COMMENT defaults "".
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS, FromRow)]
#[table("ANNOTATION")]
pub struct AnnotationDetails {
    #[serde(rename = "id")]
    #[column("ANNOTATION_SK")]
    pub annotation_id: i64,
    /// Stable identity (uuid v4) surviving export/import + share.
    #[serde(default)]
    #[column("ANNOTATION_UUID")]
    #[from_sql(or_default)]
    pub uuid: String,
    pub source_fk: i64,
    #[serde(default)]
    #[column("PROJECT_FK")]
    pub project_id: Option<i64>,
    pub anchor: String,
    pub comment: String,
    #[serde(default)]
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
    #[serde(default)]
    #[from_sql(timestamp_from_sql)]
    pub updated_at: Option<NaiveDateTime>,
}

/// Reject an empty/whitespace-only or over-cap (64 KiB) ANCHOR. The live write
/// boundary raises the message; imports skip the row instead.
pub fn validate_anchor(anchor: &str) -> std::result::Result<(), &'static str> {
    if anchor.trim().is_empty() {
        return Err("anchor must not be empty");
    }
    if anchor.len() > 65_536 {
        return Err("anchor exceeds maximum size");
    }
    Ok(())
}

/// Resolve a UUID string to `Some(canonical_uuid)` only if it parses and the
/// normalized form is not taken; `taken` is checked against the canonical string.
pub(crate) fn resolve_uuid(
    u: &str,
    taken: impl FnOnce(&str) -> crate::error::Result<bool>,
) -> crate::error::Result<Option<String>> {
    let Ok(parsed) = uuid::Uuid::parse_str(u) else {
        tracing::warn!("invalid uuid format: {}", u);
        return Ok(None);
    };
    let normalized = parsed.to_string();
    if taken(&normalized)? {
        tracing::debug!("uuid collision: {}", normalized);
        return Ok(None);
    }
    Ok(Some(normalized))
}

/// Insert DTO. `comment` defaults to "" (highlight with no written comment).
#[derive(Debug, Clone, Deserialize)]
pub struct AnnotationIn {
    pub source_fk: i64,
    pub anchor: String,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub project_fk: Option<i64>,
    /// None = generate a fresh uuid at insert; Some = preserve (import path).
    #[serde(default)]
    pub uuid: Option<String>,
}

// ---------------------------------------------------------------------------
// Tag
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
#[table("TAG")]
pub struct TagDetails {
    #[column("TAG_FK")]
    pub tag_id: i64,
    #[serde(default)]
    #[column("TAG")]
    pub label: Option<String>,
}

// ---------------------------------------------------------------------------
// Service input DTOs
// ---------------------------------------------------------------------------

/// D16 UNSET sentinel: an `Option` field that is `None` only when absent. A `null` reads as
/// the inner type, so it clears an `Option` and is an error elsewhere. Pair with `#[serde(default, ...)]`.
pub fn given<'de, T, D>(de: D) -> std::result::Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(de).map(Some)
}

#[derive(Debug, Clone, Deserialize)]
pub struct NoteIn {
    pub source_fk: i64,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub paper_id: Option<i64>,
    #[serde(default)]
    pub project_fk: Option<i64>,
    /// None = generate a fresh uuid at insert; Some = preserve (import path).
    #[serde(default)]
    pub uuid: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaperIn {
    pub title: String,
    pub published: NaiveDate,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub version: Option<i64>,
    #[serde(default)]
    pub authors: Option<Vec<String>>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub doi: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProjectIn {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub color: Option<i32>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub source_fks: Vec<i64>,
}

/// Project PATCH DTO. `color` is the D16 UNSET case: absent -> unchanged, `null` ->
/// clear, value -> set. Other fields are plain `Option` (absent/null -> unchanged).
#[derive(Debug, Clone, Deserialize)]
pub struct ProjectUpdateIn {
    pub project_fk: i64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "given")]
    pub color: Option<Option<i32>>,
    #[serde(default)]
    pub project_tags: Option<Vec<String>>,
    #[serde(default)]
    pub status: Option<Status>,
}

// ---------------------------------------------------------------------------
// Checks — the parsers (`SearchResultOut::from`, `normalize_orcid`, Status,
// the D16 UNSET color) and the pinned wire shapes.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_id_constructors_round_trip() {
        assert_eq!(strip_namespace("arxiv:2204.12985"), "2204.12985");
        assert_eq!(strip_namespace(&openalex_source_id("W123")), "W123");
        assert_eq!(
            strip_namespace(&doi_source_id("10.1000/xyz")),
            "10.1000/xyz"
        );
        assert_eq!(strip_namespace(&local_source_id("deadbeef")), "deadbeef");
        // At most one leading prefix comes off.
        assert_eq!(strip_provider_prefix("doi:doi:1", DOI_ID_PREFIX), "doi:1");
        assert_eq!(
            strip_provider_prefix("10.1000/xyz", DOI_ID_PREFIX),
            "10.1000/xyz"
        );
    }

    #[test]
    fn normalize_orcid_strips_prefix_trailing_slash_and_uppercases() {
        assert_eq!(
            normalize_orcid("https://orcid.org/0000-0002-1825-0097"),
            Some("0000-0002-1825-0097".to_string())
        );
        assert_eq!(
            normalize_orcid("http://orcid.org/0000-0002-1825-0097/"),
            Some("0000-0002-1825-0097".to_string())
        );
        assert_eq!(
            normalize_orcid("https://orcid.org/0000-0002-1825-0097/?foo=1"),
            Some("0000-0002-1825-0097".to_string())
        );
        assert_eq!(
            normalize_orcid("0000-0002-1825-009x"),
            Some("0000-0002-1825-009X".to_string())
        );
    }

    #[test]
    fn normalize_orcid_rejects_malformed_values() {
        assert_eq!(normalize_orcid(""), None);
        assert_eq!(normalize_orcid("not-an-orcid"), None);
        assert_eq!(normalize_orcid("0000-0002-1825-00977"), None); // too long
        assert_eq!(normalize_orcid("0000-0002-1825-009"), None); // too short
    }

    fn meta(source_id: &str, published: NaiveDate) -> PaperMetadata {
        PaperMetadata::new(source_id, "T", vec!["A".into()], published, "S")
    }

    #[test]
    fn search_result_strips_namespace_keeps_entry_id_and_sentinels() {
        let out = SearchResultOut::from(meta("arxiv:2204.12985", date_min()));
        assert_eq!(out.source_id, "2204.12985");
        assert_eq!(out.entry_id, "arxiv:2204.12985");
        assert_eq!(out.published, ""); // date.min -> ""
        assert_eq!(out.paper_url, ""); // None -> ""
        assert_eq!(out.primary_category, ""); // None -> ""
    }

    #[test]
    fn search_result_passes_through_bare_id_and_real_values() {
        let mut m = meta("1234.5678", NaiveDate::from_ymd_opt(2024, 3, 5).unwrap());
        m.url = Some("http://x".into());
        m.category = Some("cs.LG".into());
        let out = SearchResultOut::from(m);
        assert_eq!(out.source_id, "1234.5678");
        assert_eq!(out.entry_id, "1234.5678"); // no namespace to strip
        assert_eq!(out.published, "2024-03-05");
        assert_eq!(out.paper_url, "http://x");
        assert_eq!(out.primary_category, "cs.LG");
    }

    #[test]
    fn status_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&Status::Archived).unwrap(),
            "\"archived\""
        );
        assert_eq!(
            serde_json::from_str::<Status>("\"deleted\"").unwrap(),
            Status::Deleted
        );
    }

    #[test]
    fn note_id_field_serializes_as_id() {
        let n = NoteDetails {
            note_id: 7,
            uuid: "u-7".into(),
            source_fk: 1,
            paper_id_fk: None,
            project_id: None,
            title: "t".into(),
            content: "c".into(),
            created_at: None,
            updated_at: None,
        };
        let v = serde_json::to_value(&n).unwrap();
        assert_eq!(v["id"], 7);
        assert!(v.get("note_id").is_none());
    }

    #[test]
    fn project_out_wire_shape_is_pinned() {
        let p = ProjectOut {
            id: 5,
            name: "n".into(),
            description: String::new(),
            color_hex: Some("#00ff00".into()),
            project_tags: vec![],
            source_ids: vec!["arxiv:2204.12985".into()],
            paper_count: 1,
            status: Status::Active,
            created_at: None,
            updated_at: None,
            archived_at: None,
            share_id: None,
        };
        let v = serde_json::to_value(&p).unwrap();
        // Exact keys in exact order — the canonical shape all three surfaces emit.
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "id",
                "name",
                "description",
                "color_hex",
                "project_tags",
                "source_ids",
                "paper_count",
                "status",
                "created_at",
                "updated_at",
                "archived_at",
                "share_id",
            ]
        );
        assert_eq!(v["color_hex"], serde_json::json!("#00ff00"));
        assert_eq!(v["source_ids"], serde_json::json!(["arxiv:2204.12985"]));
        assert_eq!(v["paper_count"], serde_json::json!(1));
        assert_eq!(v["status"], serde_json::json!("active"));
    }

    #[test]
    fn project_update_color_distinguishes_absent_null_value() {
        // ABSENT key -> None (unchanged)
        let absent: ProjectUpdateIn = serde_json::from_str(r#"{"project_fk":1}"#).unwrap();
        assert_eq!(absent.color, None);
        // explicit null -> Some(None) (clear)
        let null: ProjectUpdateIn =
            serde_json::from_str(r#"{"project_fk":1,"color":null}"#).unwrap();
        assert_eq!(null.color, Some(None));
        // value -> Some(Some(v)) (set)
        let val: ProjectUpdateIn = serde_json::from_str(r#"{"project_fk":1,"color":42}"#).unwrap();
        assert_eq!(val.color, Some(Some(42)));
    }
}
