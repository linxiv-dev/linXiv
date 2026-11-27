//! Paper sources: one [`Source`] literal each, collected in [`SOURCES`] at link time.
//! Names, ids, sorts and capabilities are read off the literal; nothing lists the sources.

use std::borrow::Cow;
use std::ops::Deref;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::NaiveDate;
use clap::builder::{PossibleValuesParser, TypedValueParser, ValueParserFactory};
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize, Serializer};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::{strip_provider_prefix, PaperMetadata};
use crate::op::BoxFuture;

// Every file here is a module, listed by build.rs.
include!("../sources.mods.rs");

// rustfmt can't see through `include!`.
#[cfg(rustfmt)]
#[path = "../sources.mods.rs"]
mod listed;

/// Every declared source, collected at link time.
#[linkme::distributed_slice]
pub static SOURCES: [Source];

/// Every source by rank; the first is the default.
pub fn all() -> &'static [SourceName] {
    static ALL: LazyLock<Vec<SourceName>> = LazyLock::new(|| {
        let mut all: Vec<SourceName> = SOURCES.iter().map(SourceName).collect();
        all.sort_by_key(|s| (s.rank, s.name));
        all
    });
    &ALL
}

/// The source whose namespace `source_id` is in.
pub fn of_id(source_id: &str) -> Option<SourceName> {
    all()
        .iter()
        .find(|s| source_id.starts_with(s.id_prefix))
        .copied()
}

/// Link to the PDF of a stored id, where its source lets the app stream PDFs.
pub fn pdf_link(source_id: &str, version: i64) -> Option<String> {
    let source = of_id(source_id)?;
    let id = &source_id[source.id_prefix.len()..];
    Some((source.pdfs.as_ref()?.link)(id, version))
}

/// Sources that look papers up by DOI, in the order they are asked.
pub fn by_doi() -> Vec<(SourceName, &'static ByDoi)> {
    let mut found: Vec<_> = all()
        .iter()
        .filter_map(|s| Some((*s, s.0.by_doi.as_ref()?)))
        .collect();
    found.sort_by_key(|(_, d)| d.order);
    found
}

/// The paper a source's own DOI names: that source and the bare id.
pub fn of_doi(doi: &str) -> Option<(SourceName, String)> {
    let lower = doi.to_ascii_lowercase();
    all().iter().find_map(|s| {
        let issuer = s.doi_issuer.as_ref()?;
        let prefix = issuer.prefix.to_ascii_lowercase();
        let at = lower.find(&prefix)? + prefix.len();
        Some((*s, (issuer.id)(&doi[at..])?))
    })
}

/// Sources whose ids are recognizable on their own, by rank.
pub fn ids() -> impl Iterator<Item = (SourceName, &'static Ids)> {
    all().iter().filter_map(|s| Some((*s, s.0.ids.as_ref()?)))
}

/// The source whose bare id `s` is.
pub fn of_bare_id(s: &str) -> Option<(SourceName, &'static Ids)> {
    ids().find(|(_, ids)| (ids.matches)(s))
}

/// The stored form of `id`; a bare id no source can tell is the default source's.
pub fn stored_id(id: &str) -> String {
    if of_id(id).is_some() {
        return id.to_string();
    }
    let source = of_bare_id(id).map(|(s, _)| s).unwrap_or_default();
    format!("{}{id}", source.id_prefix)
}

/// The source whose host `url` is at, with its policy.
pub fn host_policy(url: &str) -> Option<(SourceName, &'static HostPolicy)> {
    all()
        .iter()
        .filter_map(|s| Some((*s, s.0.host_policy.as_ref()?)))
        .find(|(_, p)| http::assert_host_allowed(url, p.hosts).is_ok())
}

/// Settings keys of the contact addresses, one per source that takes one.
pub fn mailto_keys() -> impl Iterator<Item = &'static str> {
    all().iter().filter_map(|s| s.mailto_key)
}

/// The host of an `https://` URL with no path.
const fn host_of(url: &'static str) -> &'static str {
    url.split_at("https://".len()).1
}

/// `text` with each run of whitespace as one space.
fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The digits of a record id: bare, prefixed, or what follows `page` in its URL.
fn record_number(id: &str, prefix: &str, page: &str) -> Option<String> {
    let bare = strip_provider_prefix(id, prefix);
    let in_page = bare.split_once(page);
    let bare = in_page.map_or(bare, |(_, rest)| rest.trim_end_matches('/'));
    (!bare.is_empty() && bare.bytes().all(|b| b.is_ascii_digit())).then(|| bare.to_string())
}

/// `"Doe, Jane"` -> `"Jane Doe"`.
fn given_first(name: &str) -> String {
    match name.split_once(',') {
        Some((last, given)) => format!("{} {}", given.trim(), last.trim()),
        None => name.trim().to_string(),
    }
}

/// `s` without its XML/HTML tags. Maths stays: `x < y`, and `<pT>`, which nothing closes.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        rest = &rest[lt + 1..];
        match after_tag(rest) {
            Some(after) => rest = after,
            None => out.push('<'),
        }
    }
    out.push_str(rest);
    out
}

/// What follows the tag whose `<` comes just before `s`; `None` if it isn't a tag.
fn after_tag(s: &str) -> Option<&str> {
    let name_end = |s: &str| s.find(|c: char| !c.is_ascii_alphanumeric() && !":._-".contains(c));
    let body = s.strip_prefix('/').unwrap_or(s);
    let (name, mut rest) = body.split_at(name_end(body)?);
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    // Only a lone opening tag could be maths.
    let mut sure = body.len() < s.len();
    loop {
        let next = rest.trim_start();
        if let Some(after) = next.strip_prefix("/>") {
            return Some(after);
        }
        if let Some(after) = next.strip_prefix('>') {
            sure = sure || after.contains(&format!("</{name}>"));
            return sure.then_some(after);
        }
        // ` key="value"`
        let (key, value) = next.split_at(name_end(next)?);
        if key.is_empty() || next.len() == rest.len() {
            return None;
        }
        let value = value.trim_start().strip_prefix('=')?.trim_start();
        let quote = value.chars().next().filter(|c| "\"'".contains(*c))?;
        rest = value[1..].split_once(quote)?.1;
        sure = true;
    }
}

/// What one source is and can do.
// Declared as one literal over [`Source::new`].
#[derive(Serialize, JsonSchema, TS)]
#[serde(rename = "SourceInfo")]
#[ts(rename = "SourceInfo")]
pub struct Source {
    /// The `source` value every other op takes.
    // Its name on every surface, lowercase.
    pub name: &'static str,
    // Its name as people write it.
    pub label: &'static str,
    /// Used when no source is named.
    // Place in lists, lowest first (link order varies); the lowest is the default.
    #[serde(rename = "default", serialize_with = "lowest")]
    #[schemars(with = "bool")]
    #[ts(as = "bool")]
    pub rank: u32,
    /// Namespace of its stored ids.
    pub id_prefix: &'static str,
    // An id as this source's API takes it; refuses what can't be one.
    #[serde(skip)]
    pub canonical_id: fn(&str) -> Result<String>,
    // One paper by canonical id; a miss is an error.
    #[serde(skip)]
    pub fetch: fn(Ctx, String) -> BoxFuture<Result<PaperMetadata>>,
    /// Settings key of its contact address, if it takes one.
    pub mailto_key: Option<&'static str>,
    /// Null when it has no keyword search.
    pub search: Option<Search>,
    /// `version check` polls its papers.
    #[serde(serialize_with = "is_some")]
    #[schemars(with = "bool")]
    #[ts(as = "bool")]
    pub versions: Option<Versions>,
    /// `paper full-text` can fetch its papers' text.
    #[serde(serialize_with = "is_some")]
    #[schemars(with = "bool")]
    #[ts(as = "bool")]
    pub full_text: Option<FullText>,
    /// Its PDF links stream through the app.
    #[serde(serialize_with = "is_some")]
    #[schemars(with = "bool")]
    #[ts(as = "bool")]
    pub pdfs: Option<Pdfs>,
    /// The `kind` that `paper recognize` gives its ids; null when it can't tell them.
    #[serde(rename = "id_kind", serialize_with = "kind_of")]
    #[schemars(with = "Option<String>")]
    #[ts(as = "Option<String>")]
    pub ids: Option<Ids>,
    /// It looks papers up by DOI.
    #[serde(serialize_with = "is_some")]
    #[schemars(with = "bool")]
    #[ts(as = "bool")]
    pub by_doi: Option<ByDoi>,
    /// What the DOIs it issues start with, if it issues any.
    #[serde(rename = "doi_prefix", serialize_with = "prefix_of")]
    #[schemars(with = "Option<String>")]
    #[ts(as = "Option<String>")]
    pub doi_issuer: Option<DoiIssuer>,
    // The bare id behind an exported BibTeX key, in which `.` and `/` became `_`.
    #[serde(skip)]
    pub id_of_bib_key: fn(&str) -> Option<String>,
    // A feed entry's summary without the boilerplate this source's feeds add.
    #[serde(skip)]
    pub feed_summary: fn(&str) -> &str,
    // Its ids' key in Semantic Scholar's `externalIds`.
    #[serde(skip)]
    pub s2_key: Option<&'static str>,
    #[serde(skip)]
    pub host_policy: Option<HostPolicy>,
}

type Ser<S> = std::result::Result<<S as Serializer>::Ok, <S as Serializer>::Error>;

fn lowest<S: Serializer>(rank: &u32, s: S) -> Ser<S> {
    s.serialize_bool(*rank == SourceName::default().rank)
}

fn is_some<T, S: Serializer>(part: &Option<T>, s: S) -> Ser<S> {
    s.serialize_bool(part.is_some())
}

/// The kind of the registered source whose `ids` these are.
fn kind_of<S: Serializer>(ids: &Option<Ids>, s: S) -> Ser<S> {
    let source = all().iter().find(|n| std::ptr::eq(&n.ids, ids));
    ids.as_ref()
        .and(source)
        .map(SourceName::id_kind)
        .serialize(s)
}

fn prefix_of<S: Serializer>(issuer: &Option<DoiIssuer>, s: S) -> Ser<S> {
    issuer.as_ref().map(|d| d.prefix).serialize(s)
}

/// The parts every source names; leaving one out is a compile error.
pub struct Required {
    pub name: &'static str,
    pub label: &'static str,
    pub rank: u32,
    pub id_prefix: &'static str,
    pub canonical_id: fn(&str) -> Result<String>,
    pub fetch: fn(Ctx, String) -> BoxFuture<Result<PaperMetadata>>,
}

impl Source {
    /// `parts` and no optional part; a source's literal names its own over it.
    pub const fn new(parts: Required) -> Self {
        Self {
            name: parts.name,
            label: parts.label,
            rank: parts.rank,
            id_prefix: parts.id_prefix,
            canonical_id: parts.canonical_id,
            fetch: parts.fetch,
            mailto_key: None,
            search: None,
            versions: None,
            full_text: None,
            by_doi: None,
            doi_issuer: None,
            ids: None,
            id_of_bib_key: |key| (!key.contains('_')).then(|| key.to_string()),
            feed_summary: |summary| summary,
            s2_key: None,
            pdfs: None,
            host_policy: None,
        }
    }
}

/// Newest versions of stored papers.
pub struct Versions {
    /// Most ids one request takes.
    pub max_batch: usize,
    /// Newest record of each stored id; unknown ids are absent.
    pub latest: fn(Ctx, Vec<String>) -> BoxFuture<Result<Vec<PaperMetadata>>>,
}

/// Full text of stored papers, found from their URL.
pub struct FullText {
    /// What a stored URL must contain to lead to the text.
    pub url_marker: &'static str,
    /// The text behind a stored URL; empty when there is none.
    pub fetch: fn(Ctx, String) -> BoxFuture<Result<String>>,
}

/// Lookup by DOI.
pub struct ByDoi {
    /// Place among the DOI lookups, lowest asked first.
    pub order: u32,
    /// The paper with that DOI; `None` when the source has none.
    pub lookup: fn(Ctx, String) -> BoxFuture<Result<Option<PaperMetadata>>>,
}

/// DOIs that carry a paper's id at their issuer.
pub struct DoiIssuer {
    /// What its DOIs start with.
    pub prefix: &'static str,
    /// The bare id at the start of what follows the prefix.
    pub id: fn(&str) -> Option<String>,
}

/// Ids recognizable on their own: in pastes, links, BibTeX and PDF text.
pub struct Ids {
    /// Whether a string is a bare id, version included.
    pub matches: fn(&str) -> bool,
    /// `(id, version)` of a bare id that may carry a version.
    pub split_version: fn(&str) -> (String, i64),
    /// Hosts whose links are its papers (subdomains included).
    pub hosts: &'static [&'static str],
    /// The bare id in the path of such a link.
    pub in_path: fn(&str) -> Option<String>,
    /// The paper's page.
    pub page: fn(&str) -> String,
    /// BibTeX `archivePrefix` and `eprint` of an id and version.
    pub eprint: fn(&str, i64) -> (&'static str, String),
    /// The date an id holds.
    pub date: fn(&str) -> Option<NaiveDate>,
    /// The first id in a PDF page's text, as `canonical_id` takes it.
    pub in_text: fn(&str) -> Option<String>,
}

/// PDF links the app may stream.
pub struct Pdfs {
    /// Hosts whose links it serves (subdomains included).
    pub hosts: &'static [&'static str],
    /// Link to the PDF of a bare id and version.
    pub link: fn(&str, i64) -> String,
    pub get: fn(String) -> BoxFuture<Result<reqwest::Response>>,
}

/// How requests to a source's hosts behave, whoever sends them.
pub struct HostPolicy {
    /// Hosts it covers (subdomains included).
    pub hosts: &'static [&'static str],
    /// Least time between two requests.
    pub spacing: Duration,
    /// Host to fetch from in place of the one in a link.
    pub mirror: Option<&'static str>,
    /// User-Agent of requests to them while no contact address is set.
    pub user_agent: &'static str,
    /// What a 429 with this body (cut to its start) tells the user.
    pub rate_limited: fn(&Source, &str) -> String,
    /// What a 403 means, if it refuses the client and not one request.
    pub blocked: Option<Block>,
}

impl HostPolicy {
    /// No hosts; a policy names its own over `..HostPolicy::DEFAULT`.
    pub const DEFAULT: Self = Self {
        hosts: &[],
        spacing: Duration::ZERO,
        mirror: None,
        user_agent: http::GENERIC_USER_AGENT,
        rate_limited: returned_429,
        blocked: None,
    };
}

fn returned_429(source: &Source, _: &str) -> String {
    let (label, secs) = (source.label, http::COOLDOWN.as_secs());
    format!("{label} returned 429, rate limited; retry in {secs}s.")
}

/// A refusal of the client: how long to send nothing, and what to tell the user.
pub struct Block {
    pub wait: Duration,
    pub message: &'static str,
}

/// How one source's keyword search works.
#[derive(Serialize, JsonSchema, TS)]
#[serde(rename = "SearchInfo")]
#[ts(rename = "SearchInfo")]
pub struct Search {
    pub sorts: &'static [Sort],
    /// Null when it takes plain keywords only.
    // Structured query syntax, for a query builder.
    pub syntax: Option<QuerySyntax>,
    // Up to so many papers for a query; the sort is one of `sorts`.
    #[serde(skip)]
    pub run: fn(Ctx, String, u32, &'static Sort) -> BoxFuture<Result<Vec<PaperMetadata>>>,
}

/// What a source's calls are handed: its own configuration.
pub struct Ctx {
    pub data_dir: PathBuf,
    /// The user-set contact address, or empty; `None` if the source takes none.
    pub mailto: Option<String>,
}

/// Where each source's [`Ctx`] comes from.
pub struct Env {
    pub data_dir: PathBuf,
    /// The contact address under a settings key, or empty.
    pub mailto: fn(&str) -> String,
}

impl Env {
    pub fn ctx(&self, source: SourceName) -> Ctx {
        Ctx {
            data_dir: self.data_dir.clone(),
            mailto: source.mailto_key.map(self.mailto),
        }
    }

    /// One paper from `source` by any form of its id; a miss is an `Err`.
    pub async fn fetch(&self, source: SourceName, id: &str) -> Result<PaperMetadata> {
        let id = (source.canonical_id)(id)?;
        (source.fetch)(self.ctx(source), id).await
    }
}

/// A sort a source offers; `by` and `order` are its API's words for it.
#[derive(Serialize, JsonSchema, TS)]
pub struct Sort {
    pub value: &'static str,
    pub label: &'static str,
    #[serde(skip)]
    pub by: &'static str,
    #[serde(skip)]
    pub order: &'static str,
}

impl Sort {
    pub(crate) const fn new([value, label, by, order]: [&'static str; 4]) -> Self {
        Self {
            value,
            label,
            by,
            order,
        }
    }

    pub fn find(sorts: &'static [Sort], value: &str) -> Option<&'static Sort> {
        sorts.iter().find(|s| s.value == value)
    }
}

/// How a source writes structured queries: `<field prefix><term> <operator> ...`.
#[derive(Serialize, JsonSchema, TS)]
pub struct QuerySyntax {
    pub fields: &'static [QueryWord],
    pub operators: &'static [QueryWord],
}

/// A query builder choice and the text it writes into the query.
#[derive(Serialize, JsonSchema, TS)]
pub struct QueryWord {
    pub value: &'static str,
    pub label: &'static str,
    pub text: &'static str,
}

// A source's bare id; on the wire `{kind: "<source>_id", value: id}`. Not a doc comment: schemars would publish it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(inline)]
pub struct FoundId {
    #[serde(rename = "kind", serialize_with = "id_kind")]
    #[schemars(schema_with = "id_kinds")]
    pub source: SourceName,
    #[serde(rename = "value")]
    pub id: String,
}

fn id_kind<S: Serializer>(source: &SourceName, s: S) -> Ser<S> {
    s.serialize_str(&source.id_kind())
}

fn id_kinds(_: &mut SchemaGenerator) -> Schema {
    json_schema!({ "type": "string", "enum": FoundId::kinds() })
}

impl FoundId {
    /// The stored `(source_id, version)`.
    pub fn stored(&self) -> (String, i64) {
        let (id, version) = match &self.source.ids {
            Some(ids) => (ids.split_version)(&self.id),
            None => (self.id.clone(), 1),
        };
        (format!("{}{id}", self.source.id_prefix), version)
    }

    fn kinds() -> Vec<String> {
        ids().map(|(s, _)| s.id_kind()).collect()
    }
}

impl TS for FoundId {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;
    fn name(cfg: &ts_rs::Config) -> String {
        Self::inline(cfg)
    }
    fn inline(_: &ts_rs::Config) -> String {
        let kinds: Vec<String> = Self::kinds().iter().map(|k| format!("{k:?}")).collect();
        format!("{{ \"kind\": {}, \"value\": string }}", kinds.join(" | "))
    }
}

/// A registered source, by name.
#[derive(Clone, Copy, Deserialize)]
#[serde(try_from = "String")]
pub struct SourceName(&'static Source);

impl SourceName {
    /// What a recognized id of its is called on the wire.
    pub fn id_kind(&self) -> String {
        format!("{}_id", self.name)
    }
}

impl Deref for SourceName {
    type Target = Source;
    fn deref(&self) -> &Source {
        self.0
    }
}

impl Default for SourceName {
    fn default() -> Self {
        all()[0]
    }
}

impl PartialEq for SourceName {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for SourceName {}

impl std::fmt::Debug for SourceName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl std::fmt::Display for SourceName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl FromStr for SourceName {
    type Err = CoreError;
    fn from_str(s: &str) -> Result<Self> {
        all().iter().find(|n| n.name == s).copied().ok_or_else(|| {
            let names: Vec<String> = all().iter().map(|n| format!("'{n}'")).collect();
            CoreError::Validation(format!("Unknown source '{s}'. Use {}.", names.join(", ")))
        })
    }
}

impl TryFrom<String> for SourceName {
    type Error = CoreError;
    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

impl JsonSchema for SourceName {
    fn schema_name() -> Cow<'static, str> {
        "SourceName".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let names: Vec<&str> = all().iter().map(|n| n.name).collect();
        json_schema!({ "type": "string", "enum": names })
    }
}

impl ValueParserFactory for SourceName {
    type Parser = clap::builder::ValueParser;
    fn value_parser() -> Self::Parser {
        PossibleValuesParser::new(all().iter().map(|n| n.name))
            .try_map(|s| s.parse::<SourceName>())
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_tags_drops_markup_and_keeps_maths() {
        for (from, to) in [
            (
                "<jats:p>Clean <b>text</b> here<br/></jats:p>",
                "Clean text here",
            ),
            ("<math a=\"x>y\" b='z'><mn>3</mn></math>", "3"),
        ] {
            assert_eq!(strip_tags(from), to);
        }
        for maths in [
            "a<>b",
            "<unclosed",
            "$x < y$ and $a > b$",
            "$x<y$ and $a>b$",
            "0<x<y and z>1",
            "mean <pT> of <P_{T}> for m=1",
            "a<b c=1>d",
        ] {
            assert_eq!(strip_tags(maths), maths);
        }
    }

    #[test]
    fn source_names_parse_and_unknown_is_422() {
        for s in all() {
            assert_eq!(s.name.parse::<SourceName>().unwrap(), *s);
        }
        let e = "nowhere".parse::<SourceName>().unwrap_err();
        assert_eq!(e.http_status(), 422);
        assert!(e.to_string().contains("'openalex'"), "{e}");
    }

    /// A shared name or rank would hide a source or make the order vary by build.
    #[test]
    fn source_names_and_ranks_are_unique() {
        for w in all().windows(2) {
            assert!(w[0].rank < w[1].rank, "{} and {}", w[0], w[1]);
        }
        let names: std::collections::HashSet<_> = all().iter().map(|s| s.name).collect();
        assert_eq!(names.len(), all().len());
    }
}
