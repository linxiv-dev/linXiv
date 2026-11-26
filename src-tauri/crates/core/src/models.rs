//! Domain models + the API serializers. Plan §5.1/§5.2, D16.
//! D16 NON-NEGOTIABLE: `SearchResultOut` and `PaperDetails` are TWO DISTINCT
//! serializers and must NOT be unified — their JSON contracts differ
//! (`paper_url`/`primary_category`/`entry_id` + `published=""` sentinel vs.
//! `url`/`category` + `published: null`).
//!
//! Dates/datetimes serialize as ISO strings. LIST columns (categories/authors/
//! tags) are `Vec<String>` here — JSON-string (de)serialization is storage's concern.

use chrono::{DateTime, NaiveDate, NaiveDateTime, ParseResult, Timelike, Utc};
use clap::ValueEnum;
use junc_opt::{FromRow, Insert};
use rusqlite::types::{FromSqlResult, ValueRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::sources;
use crate::storage::db::{
    color_from_sql, count_from_sql, date_from_sql, list_from_sql, or_default, timestamp_from_sql,
    Now,
};
use crate::storage::query::DbStatement;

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

// A UTC time cut to the second, a plain string in the schema. Not a doc comment:
// schemars would publish it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema, TS)]
#[serde(transparent)]
#[schemars(inline)]
#[ts(type = "string", rename = "string")]
pub struct Seconds(#[schemars(with = "String")] pub NaiveDateTime);

/// The date, or today for an undated record.
pub(crate) fn or_today(date: Option<NaiveDate>) -> NaiveDate {
    date.unwrap_or_else(|| Utc::now().date_naive())
}

/// The date of its parts; a missing month or day is 1, one that can't be is `None`.
pub(crate) fn date_of(year: i64, month: Option<i64>, day: Option<i64>) -> Option<NaiveDate> {
    let part = |p: Option<i64>| p.unwrap_or(1).try_into().ok();
    NaiveDate::from_ymd_opt(year.try_into().ok()?, part(month)?, part(day)?)
}

/// `s` split at `sep`, each part trimmed, blank ones dropped.
pub(crate) fn parts(s: &str, sep: char) -> impl Iterator<Item = &str> {
    s.split(sep).map(str::trim).filter(|p| !p.is_empty())
}

/// Each 4-digit window of `s` as a year, in order: "D:20210315" starts 2021, 0210.
pub(crate) fn years(s: &str) -> impl Iterator<Item = i32> + '_ {
    let digits = |w: &&[u8]| w.iter().all(u8::is_ascii_digit);
    let value = |w: &[u8]| w.iter().fold(0, |y, d| y * 10 + i32::from(d - b'0'));
    s.as_bytes().windows(4).filter(digits).map(value)
}

/// The date of its parts, less an impossible day or month; 1900-01-01 if there is no such year.
pub(crate) fn date_or_unknown(
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
) -> NaiveDate {
    [(month, day), (month, None), (None, None)]
        .into_iter()
        .find_map(|(month, day)| date_of(year?, month, day))
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(1900, 1, 1).expect("1900-01-01 is a valid date"))
}

/// An RFC 3339 time.
pub fn parse_time(s: &str) -> ParseResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).map(|t| t.to_utc())
}

/// A feed entry's time in whole seconds: RSS is RFC 822, Atom is RFC 3339.
pub(crate) fn parse_feed_time(s: &str) -> Option<NaiveDateTime> {
    DateTime::parse_from_rfc2822(s)
        .map(|t| t.to_utc())
        .or_else(|_| parse_time(s))
        .ok()
        .and_then(|t| t.naive_utc().with_nanosecond(0))
}

// ---------------------------------------------------------------------------
// PaperMetadata — normalized, source-agnostic record
// ---------------------------------------------------------------------------

/// Normalized paper shape the `sources/` fetchers produce.
/// `categories`/`tags` stay `Option` here, unlike the DB-row `PaperDetails`
/// where they default to an empty `Vec`.
// Inserted as the PAPER_META row of the PAPER version last inserted.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS, Insert)]
#[table("PAPER_META")]
#[set("PAPER_ID", "last_insert_rowid()")]
#[set("PROVIDER", "COALESCE(:source, '')")]
#[set("DOWNLOADED_SOURCE", "NULL")]
pub struct PaperMetadata {
    /// Namespaced ID, e.g. "arxiv:2204.12985", "openalex:W31...", "local:{hash}".
    #[skip]
    pub source_id: String,
    /// Defaults to 1 for non-arxiv sources.
    #[skip]
    pub version: i64,
    #[skip]
    pub title: String,
    pub authors: Vec<String>,
    pub published: NaiveDate,
    #[serde(default)]
    pub updated: Option<NaiveDate>,
    pub summary: String,
    #[serde(default)]
    #[skip]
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
    #[skip]
    pub author_orcids: Option<Vec<Option<String>>>,
}

impl PaperMetadata {
    /// Version 1 of a paper, from the source whose namespace its id is in.
    pub fn new(
        source_id: impl Into<String>,
        title: impl Into<String>,
        authors: Vec<String>,
        published: NaiveDate,
        summary: impl Into<String>,
    ) -> Self {
        let source_id = source_id.into();
        let source = sources::of_id(&source_id);
        Self {
            source_id,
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
            source: source.map(|s| s.name.into()),
            author_orcids: None,
        }
    }
}

/// The ORCIDs beside their authors; none for a record with no authors.
pub(crate) fn orcids_of(
    authors: &[String],
    orcids: Vec<Option<String>>,
) -> Option<Vec<Option<String>>> {
    (!authors.is_empty()).then_some(orcids)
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
#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("papers", "latest_papers")]
pub struct PaperDetails {
    pub paper_id: i64,
    pub source_id: String,
    pub version: i64,
    pub title: String,
    pub summary: Option<String>,
    #[from_sql(date_from_sql)]
    pub published: Option<NaiveDate>,
    #[from_sql(date_from_sql)]
    pub updated: Option<NaiveDate>,
    pub url: Option<String>,
    pub doi: Option<String>,
    pub category: Option<String>,
    #[from_sql(list_from_sql)]
    pub categories: Vec<String>,
    pub journal_ref: Option<String>,
    pub comment: Option<String>,
    #[from_sql(list_from_sql)]
    pub authors: Vec<String>,
    #[from_sql(list_from_sql)]
    pub tags: Vec<String>,
    pub has_pdf: bool,
    pub pdf_path: Option<String>,
    pub source: Option<String>,
    #[from_sql(or_default)]
    pub downloaded_source: bool,
    /// Never null: PAPER.SOURCE_FK is NOT NULL and every reader selects from
    /// the `papers` view.
    pub source_fk: i64,
}

/// Aggregate of all stored versions. Latest version's display fields, except
/// `published` (oldest); `versions` is oldest-first.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, TS, FromRow)]
#[table("papers")]
pub struct PaperDetailsAll {
    pub source_id: String,
    #[column("version")]
    pub latest_version: i64,
    pub title: String,
    #[from_sql(list_from_sql)]
    pub authors: Vec<String>,
    pub summary: Option<String>,
    #[expr(
        "(SELECT v.published FROM papers v WHERE v.source_id = papers.source_id \
         ORDER BY v.version LIMIT 1)"
    )]
    #[from_sql(date_from_sql)]
    pub published: Option<NaiveDate>,
    #[from_sql(date_from_sql)]
    pub updated: Option<NaiveDate>,
    pub doi: Option<String>,
    pub url: Option<String>,
    pub category: Option<String>,
    #[from_sql(list_from_sql)]
    pub categories: Vec<String>,
    pub journal_ref: Option<String>,
    pub comment: Option<String>,
    #[from_sql(list_from_sql)]
    pub tags: Vec<String>,
    pub source: Option<String>,
    #[skip]
    pub versions: Vec<PaperDetails>,
}

// ---------------------------------------------------------------------------
// Authors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("AUTHOR")]
pub struct BasicAuthorDetails {
    #[column("AUTHOR_FK")]
    pub author_id: i64,
    #[column("AUTHOR_ORCID")]
    pub orcid: Option<String>,
    #[column("AUTHOR_FULL_NAME")]
    pub full_name: Option<String>,
    #[column("AUTHOR_FIRST")]
    pub first_name: Option<String>,
    #[column("AUTHOR_LAST")]
    pub last_name: Option<String>,
}

/// Flattened `BasicAuthorDetails` base + `paper_count`.
#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("AUTHOR")]
pub struct AuthorWithCount {
    #[serde(flatten)]
    pub base: BasicAuthorDetails,
    #[column("author_paper_counts.paper_count")]
    pub paper_count: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("latest_papers")]
pub struct AuthorPaperPreview {
    pub paper_id: i64,
    pub source_id: String,
    pub source_fk: i64,
    pub version: i64,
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
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema, TS, ValueEnum,
)]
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
        named(s, format!("status {}", crate::formats::pyrepr(s)))
    }
}

/// The variant of that name, or a refusal of `what` that lists them all.
pub(crate) fn named<T: ValueEnum>(name: &str, what: String) -> crate::error::Result<T> {
    T::from_str(name, false).map_err(|_| {
        let values = T::value_variants().iter();
        let names = values.filter_map(|v| Some(format!("'{}'", v.to_possible_value()?.get_name())));
        let mut names: Vec<String> = names.collect();
        let last = names.pop().unwrap_or_default();
        let names = names.join(", ");
        crate::error::CoreError::Validation(format!("Invalid {what}. Use {names}, or {last}."))
    })
}

#[derive(Debug, Clone, FromRow)]
#[table("project_lists")]
pub struct ProjectDetails {
    #[column("PROJECT_FK")]
    pub id: i64,
    pub name: String,
    #[from_sql(or_default)]
    pub description: String,
    #[from_sql(color_from_sql)]
    pub color: Option<i32>,
    #[column("tags")]
    #[from_sql(list_from_sql)]
    pub project_tags: Vec<String>,
    #[from_sql(list_from_sql)]
    pub source_fks: Vec<i64>,
    pub status: Status,
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub updated_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub archived_at: Option<NaiveDateTime>,
    /// Share identity (uuid v4); NULL until publish or import.
    pub share_id: Option<String>,
}

// The one project wire shape: `ProjectDetails` is NOT Serialize, so no surface can
// bypass its namespaced `source_ids` and `color_hex`.
#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("project_lists")]
pub struct ProjectOut {
    #[column("PROJECT_FK")]
    pub id: i64,
    pub name: String,
    #[from_sql(or_default)]
    pub description: String,
    #[column("COLOR")]
    #[from_sql(color_hex_from_sql)]
    pub color_hex: Option<String>,
    #[column("tags")]
    #[from_sql(list_from_sql)]
    pub project_tags: Vec<String>,
    #[from_sql(list_from_sql)]
    pub source_ids: Vec<String>,
    #[from_sql(count_from_sql)]
    pub paper_count: usize,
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

#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("NOTE")]
pub struct NoteDetails {
    /// NOTE_SK is the primary key; a read row always has one.
    #[serde(rename = "id")]
    #[column("NOTE_SK")]
    pub note_id: i64,
    /// Stable identity (uuid v4) surviving export/import + share.
    #[column("NOTE_UUID")]
    #[from_sql(or_default)]
    pub uuid: String,
    pub source_fk: i64,
    pub paper_id_fk: Option<i64>,
    #[column("PROJECT_FK")]
    pub project_id: Option<i64>,
    #[from_sql(or_default)]
    pub title: String,
    #[column("NOTE")]
    #[from_sql(or_default)]
    pub content: String,
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub updated_at: Option<NaiveDateTime>,
}

// ---------------------------------------------------------------------------
// Annotation (PDF highlights) — `annotation_id` serializes as "id", like
// NoteDetails. ANCHOR is opaque JSON (size-capped by validate_anchor; the
// frontend renderer reads its structure); COMMENT defaults "".
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, JsonSchema, TS, FromRow)]
#[table("ANNOTATION")]
pub struct AnnotationDetails {
    #[serde(rename = "id")]
    #[column("ANNOTATION_SK")]
    pub annotation_id: i64,
    /// Stable identity (uuid v4) surviving export/import + share.
    #[column("ANNOTATION_UUID")]
    #[from_sql(or_default)]
    pub uuid: String,
    pub source_fk: i64,
    #[column("PROJECT_FK")]
    pub project_id: Option<i64>,
    pub anchor: String,
    pub comment: String,
    #[from_sql(timestamp_from_sql)]
    pub created_at: Option<NaiveDateTime>,
    #[from_sql(timestamp_from_sql)]
    pub updated_at: Option<NaiveDateTime>,
}

/// Reject an empty/whitespace-only or over-cap (64 KiB) ANCHOR. The live write
/// boundary raises the message; imports skip the row instead.
pub fn validate_anchor(anchor: &str) -> crate::error::Result<()> {
    let why = match anchor.len() {
        _ if anchor.trim().is_empty() => "anchor must not be empty",
        65_537.. => "anchor exceeds maximum size",
        _ => return Ok(()),
    };
    Err(crate::error::CoreError::Validation(why.into()))
}

/// `u` canonicalized if it parses and isn't taken (checked on the canonical form);
/// otherwise a fresh v4.
pub(crate) fn resolve_uuid(
    u: Option<&str>,
    taken: impl FnOnce(&str) -> crate::error::Result<bool>,
) -> crate::error::Result<String> {
    match u.map(uuid::Uuid::parse_str) {
        None => {}
        Some(Err(_)) => tracing::warn!("invalid uuid format: {}", u.unwrap_or_default()),
        Some(Ok(parsed)) => {
            let normalized = parsed.to_string();
            if !taken(&normalized)? {
                return Ok(normalized);
            }
            tracing::debug!("uuid collision: {}", normalized);
        }
    }
    Ok(uuid::Uuid::new_v4().to_string())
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

#[derive(Debug, Clone, Insert)]
#[table("PROJECT")]
#[set("STATUS", "'active'")]
#[set("CREATED_AT", ":now")]
#[set("UPDATED_AT", ":now")]
pub struct ProjectIn {
    pub name: String,
    pub description: String,
    pub color: Option<i32>,
    #[skip]
    pub tags: Vec<String>,
    pub now: Now,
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
    fn given_distinguishes_absent_null_value() {
        #[derive(Deserialize)]
        struct Body {
            #[serde(default, deserialize_with = "given")]
            color: Option<Option<i32>>,
        }
        for (body, color) in [
            ("{}", None),
            (r#"{"color":null}"#, Some(None)),
            (r#"{"color":42}"#, Some(Some(42))),
        ] {
            let read: Body = serde_json::from_str(body).unwrap();
            assert_eq!(read.color, color, "{body}");
        }
    }
}
