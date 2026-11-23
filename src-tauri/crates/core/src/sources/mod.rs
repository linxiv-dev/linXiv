//! Paper sources: one [`Source`] impl each, collected in [`SOURCES`] at link time.
//! Names, ids, sorts and capabilities are read off the impl; nothing lists the sources.

use std::borrow::Cow;
use std::ops::Deref;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::NaiveDate;
use clap::builder::{PossibleValuesParser, TypedValueParser, ValueParserFactory};
use rusqlite::Connection;
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{CoreError, Result};
use crate::models::PaperMetadata;
use crate::op::BoxFuture;

// Every file here is a module, listed by build.rs.
include!("../sources.mods.rs");

// rustfmt can't see through `include!`.
#[cfg(rustfmt)]
#[path = "../sources.mods.rs"]
mod listed;

/// Every declared source, collected at link time.
#[linkme::distributed_slice]
pub static SOURCES: [&'static dyn Source];

/// Every source by rank; the first is the default.
pub fn all() -> &'static [SourceName] {
    static ALL: LazyLock<Vec<SourceName>> = LazyLock::new(|| {
        let mut all: Vec<SourceName> = SOURCES.iter().map(|s| SourceName(*s)).collect();
        all.sort_by_key(|s| (s.rank(), s.name()));
        all
    });
    &ALL
}

/// The source whose namespace `source_id` is in.
pub fn of_id(source_id: &str) -> Option<SourceName> {
    all()
        .iter()
        .find(|s| source_id.starts_with(s.id_prefix()))
        .copied()
}

/// Link to the PDF of a stored id, where its source lets the app stream PDFs.
pub fn pdf_link(source_id: &str, version: i64) -> Option<String> {
    let source = of_id(source_id)?;
    let id = &source_id[source.id_prefix().len()..];
    Some(source.0.pdfs()?.link(id, version))
}

/// Sources that look papers up by DOI, in the order they are asked.
pub fn by_doi() -> Vec<(SourceName, &'static dyn ByDoi)> {
    let mut found: Vec<_> = all()
        .iter()
        .filter_map(|s| Some((*s, s.0.by_doi()?)))
        .collect();
    found.sort_by_key(|(_, d)| d.order());
    found
}

/// The paper a source's own DOI names: that source and the bare id.
pub fn of_doi(doi: &str) -> Option<(SourceName, String)> {
    let lower = doi.to_ascii_lowercase();
    all().iter().find_map(|s| {
        let issuer = s.doi_issuer()?;
        let prefix = issuer.prefix().to_ascii_lowercase();
        let at = lower.find(&prefix)? + prefix.len();
        Some((*s, issuer.id(&doi[at..])?))
    })
}

/// Sources whose ids are recognizable on their own, by rank.
pub fn ids() -> impl Iterator<Item = (SourceName, &'static dyn Ids)> {
    all().iter().filter_map(|s| Some((*s, s.0.ids()?)))
}

/// The source whose bare id `s` is.
pub fn of_bare_id(s: &str) -> Option<(SourceName, &'static dyn Ids)> {
    ids().find(|(_, ids)| ids.matches(s))
}

/// The stored form of `id`; a bare id no source can tell is the default source's.
pub fn stored_id(id: &str) -> String {
    if of_id(id).is_some() {
        return id.to_string();
    }
    let source = of_bare_id(id).map(|(s, _)| s).unwrap_or_default();
    format!("{}{id}", source.id_prefix())
}

/// The policy of the source whose host `url` is at.
pub fn host_policy(url: &str) -> Option<&'static dyn HostPolicy> {
    all()
        .iter()
        .filter_map(|s| s.0.host_policy())
        .find(|p| http::assert_host_allowed(url, p.hosts()).is_ok())
}

/// Settings keys of the contact addresses, one per source that takes one.
pub fn mailto_keys() -> impl Iterator<Item = &'static str> {
    all().iter().filter_map(|s| s.mailto_key())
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

/// A paper source: identity, ids and fetch; what else it can do it declares by override.
pub trait Source: Send + Sync {
    /// Its name on every surface, lowercase.
    fn name(&self) -> &'static str;
    /// Its name as people write it.
    fn label(&self) -> &'static str;
    /// Place in lists, lowest first (link order varies).
    fn rank(&self) -> u32;
    /// Namespace of the ids it stores, e.g. `openalex:`.
    fn id_prefix(&self) -> &'static str;
    /// Settings key of the contact address the user may set for it.
    fn mailto_key(&self) -> Option<&'static str> {
        None
    }
    /// `id` as this source's API takes it; refuses what can't be one.
    fn canonical_id(&self, id: &str) -> Result<String>;
    /// One paper by canonical id; a miss is an error.
    fn fetch(&self, cx: Ctx, id: String) -> BoxFuture<Result<PaperMetadata>>;
    /// Store a fetched paper: its stored id and version.
    fn save(&self, conn: &mut Connection, meta: &PaperMetadata) -> Result<(String, i64)> {
        crate::service::paper::save_paper_metadata(conn, meta, None)
    }
    /// Keyword search, if the API has one.
    fn search(&self) -> Option<&dyn Search> {
        None
    }
    /// Batch lookup of newest versions, if its papers have versions.
    fn versions(&self) -> Option<&dyn Versions> {
        None
    }
    /// Full text it serves for papers of its own.
    fn full_text(&self) -> Option<&dyn FullText> {
        None
    }
    /// Lookup by DOI, if the API has one.
    fn by_doi(&self) -> Option<&dyn ByDoi> {
        None
    }
    /// DOIs it issues for its own papers.
    fn doi_issuer(&self) -> Option<&dyn DoiIssuer> {
        None
    }
    /// How its ids are recognized in pastes, links, BibTeX and PDF text.
    fn ids(&self) -> Option<&dyn Ids> {
        None
    }
    /// The bare id behind an exported BibTeX key, in which `.` and `/` became `_`.
    fn id_of_bib_key(&self, key: &str) -> Option<String> {
        (!key.contains('_')).then(|| key.to_string())
    }
    /// A feed entry's summary without the boilerplate this source's feeds add.
    fn feed_summary<'a>(&self, summary: &'a str) -> &'a str {
        summary
    }
    /// Its ids' key in Semantic Scholar's `externalIds`.
    fn s2_key(&self) -> Option<&'static str> {
        None
    }
    /// PDFs it lets the app stream.
    fn pdfs(&self) -> Option<&dyn Pdfs> {
        None
    }
    /// How requests to its hosts are paced, if it limits them.
    fn host_policy(&self) -> Option<&dyn HostPolicy> {
        None
    }
}

/// Newest versions of stored papers.
pub trait Versions: Send + Sync {
    /// Most ids one request takes.
    fn max_batch(&self) -> usize;
    /// Newest record of each stored id; unknown ids are absent.
    fn latest(&self, cx: Ctx, ids: Vec<String>) -> BoxFuture<Result<Vec<PaperMetadata>>>;
}

/// Full text of stored papers, found from their URL.
pub trait FullText: Send + Sync {
    /// What a stored URL must contain to lead to the text.
    fn url_marker(&self) -> &'static str;
    /// The text behind a stored URL; empty when there is none.
    fn fetch(&self, cx: Ctx, url: String) -> BoxFuture<Result<String>>;
}

/// Lookup by DOI.
pub trait ByDoi: Send + Sync {
    /// Place among the DOI lookups, lowest asked first.
    fn order(&self) -> u32;
    /// The paper with that DOI; `None` when the source has none.
    fn lookup(&self, cx: Ctx, doi: String) -> BoxFuture<Result<Option<PaperMetadata>>>;
}

/// DOIs that carry a paper's id at their issuer.
pub trait DoiIssuer: Send + Sync {
    /// What its DOIs start with.
    fn prefix(&self) -> &'static str;
    /// The bare id at the start of what follows the prefix.
    fn id(&self, rest: &str) -> Option<String>;
}

/// Ids recognizable on their own.
pub trait Ids: Send + Sync {
    /// Whether `s` is a bare id, version included.
    fn matches(&self, s: &str) -> bool;
    /// `(id, version)` of a bare id that may carry a version.
    fn split_version(&self, id: &str) -> (String, i64) {
        (id.to_string(), 1)
    }
    /// Hosts whose links are its papers (subdomains included).
    fn hosts(&self) -> &'static [&'static str];
    /// The bare id in the path of such a link.
    fn in_path(&self, path: &str) -> Option<String>;
    /// The paper's page.
    fn page(&self, id: &str) -> String;
    /// BibTeX `archivePrefix` and `eprint`.
    fn eprint(&self, _id: &str, _version: i64) -> Option<(&'static str, String)> {
        None
    }
    /// The date an id holds.
    fn date(&self, _id: &str) -> Option<NaiveDate> {
        None
    }
    /// The first id in a PDF page's text, as `canonical_id` takes it.
    fn in_text(&self, _text: &str) -> Option<String> {
        None
    }
}

/// PDF links the app may stream.
pub trait Pdfs: Send + Sync {
    /// Hosts whose links it serves (subdomains included).
    fn hosts(&self) -> &'static [&'static str];
    /// Link to the PDF of a bare id.
    fn link(&self, id: &str, version: i64) -> String;
    fn get(&self, url: String) -> BoxFuture<Result<reqwest::Response>>;
}

/// How requests to a source's hosts behave, whoever sends them.
pub trait HostPolicy: Source {
    /// Hosts it covers (subdomains included).
    fn hosts(&self) -> &'static [&'static str];
    /// Host to fetch from in place of the one in a link.
    fn mirror(&self) -> Option<&'static str> {
        None
    }
    /// User-Agent of requests to them while no contact address is set.
    fn user_agent(&self) -> &'static str {
        http::GENERIC_USER_AGENT
    }
    /// Least time between two requests.
    fn spacing(&self) -> Duration;
    /// How long a 429 holds requests back.
    fn cooldown(&self) -> Duration {
        Duration::from_secs(60)
    }
    /// What a 429 with this body (cut to its start) tells the user.
    fn rate_limited(&self, _body: &str) -> String {
        let secs = self.cooldown().as_secs();
        format!(
            "{} returned 429, rate limited; retry in {secs}s.",
            self.label()
        )
    }
    /// What a 403 means, if it refuses the client and not one request.
    fn blocked(&self) -> Option<Block> {
        None
    }
}

/// A refusal of the client: how long to send nothing, and what to tell the user.
pub struct Block {
    pub wait: Duration,
    pub message: &'static str,
}

/// Keyword search at one source.
pub trait Search: Send + Sync {
    fn sorts(&self) -> &'static [Sort];
    /// Structured query syntax, for a query builder.
    fn syntax(&self) -> Option<QuerySyntax> {
        None
    }
    /// Up to `max` papers; `sort` is one of [`Search::sorts`].
    fn run(
        &self,
        cx: Ctx,
        query: String,
        max: u32,
        sort: String,
    ) -> BoxFuture<Result<Vec<PaperMetadata>>>;
}

/// What a source's calls are handed: its own configuration.
pub struct Ctx {
    pub data_dir: PathBuf,
    /// The user-set contact address, or empty.
    pub mailto: String,
}

/// Where each source's [`Ctx`] comes from.
#[derive(Clone)]
pub struct Env {
    pub data_dir: PathBuf,
    /// The contact address under a settings key, or empty.
    pub mailto: fn(&str) -> String,
}

impl Env {
    pub fn ctx(&self, source: SourceName) -> Ctx {
        Ctx {
            data_dir: self.data_dir.clone(),
            mailto: source.mailto_key().map(self.mailto).unwrap_or_default(),
        }
    }

    /// One paper from `source` by any form of its id; a miss is an `Err`.
    pub async fn fetch(&self, source: SourceName, id: &str) -> Result<PaperMetadata> {
        let id = source.canonical_id(id)?;
        source.fetch(self.ctx(source), id).await
    }
}

/// A sort a source offers; `by` and `order` are its API's words for it.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema, TS)]
pub struct Sort {
    pub value: &'static str,
    pub label: &'static str,
    #[serde(skip)]
    pub by: &'static str,
    #[serde(skip)]
    pub order: &'static str,
}

impl Sort {
    pub const fn new(
        value: &'static str,
        label: &'static str,
        by: &'static str,
        order: &'static str,
    ) -> Self {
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
#[derive(Debug, Clone, Copy, Serialize, JsonSchema, TS)]
pub struct QuerySyntax {
    pub fields: &'static [QueryWord],
    pub operators: &'static [QueryWord],
}

/// A query builder choice and the text it writes into the query.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema, TS)]
pub struct QueryWord {
    pub value: &'static str,
    pub label: &'static str,
    pub text: &'static str,
}

/// A source's bare id; on the wire `{kind: "<source>_id", value: id}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundId {
    pub source: SourceName,
    pub id: String,
}

impl FoundId {
    /// The stored `(source_id, version)`.
    pub fn stored(&self) -> (String, i64) {
        let (id, version) = match self.source.ids() {
            Some(ids) => ids.split_version(&self.id),
            None => (self.id.clone(), 1),
        };
        (format!("{}{id}", self.source.id_prefix()), version)
    }

    fn kinds() -> Vec<String> {
        ids().map(|(s, _)| s.id_kind()).collect()
    }
}

impl Serialize for FoundId {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> std::result::Result<S::Ok, S::Error> {
        let mut out = ser.serialize_struct("FoundId", 2)?;
        out.serialize_field("kind", &self.source.id_kind())?;
        out.serialize_field("value", &self.id)?;
        out.end()
    }
}

impl JsonSchema for FoundId {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> Cow<'static, str> {
        "FoundId".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "properties": {
                "kind": { "type": "string", "enum": Self::kinds() },
                "value": { "type": "string" },
            },
            "required": ["kind", "value"],
        })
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
#[derive(Clone, Copy)]
pub struct SourceName(&'static dyn Source);

impl SourceName {
    /// What a recognized id of its is called on the wire.
    pub fn id_kind(&self) -> String {
        format!("{}_id", self.name())
    }
}

impl Deref for SourceName {
    type Target = dyn Source;
    fn deref(&self) -> &Self::Target {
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
        self.name() == other.name()
    }
}

impl Eq for SourceName {}

impl std::fmt::Debug for SourceName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::fmt::Display for SourceName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for SourceName {
    type Err = CoreError;
    fn from_str(s: &str) -> Result<Self> {
        all()
            .iter()
            .find(|n| n.name() == s)
            .copied()
            .ok_or_else(|| {
                let names: Vec<String> = all().iter().map(|n| format!("'{n}'")).collect();
                CoreError::Validation(format!("Unknown source '{s}'. Use {}.", names.join(", ")))
            })
    }
}

impl<'de> Deserialize<'de> for SourceName {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(de)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for SourceName {
    fn schema_name() -> Cow<'static, str> {
        "SourceName".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let names: Vec<&str> = all().iter().map(|n| n.name()).collect();
        json_schema!({ "type": "string", "enum": names })
    }
}

impl ValueParserFactory for SourceName {
    type Parser = clap::builder::ValueParser;
    fn value_parser() -> Self::Parser {
        PossibleValuesParser::new(all().iter().map(|n| n.name()))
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
            assert_eq!(s.name().parse::<SourceName>().unwrap(), *s);
        }
        let e = "nowhere".parse::<SourceName>().unwrap_err();
        assert_eq!(e.http_status(), 422);
        assert!(e.to_string().contains("'openalex'"), "{e}");
    }

    /// A shared name or rank would hide a source or make the order vary by build.
    #[test]
    fn source_names_and_ranks_are_unique() {
        for w in all().windows(2) {
            assert!(w[0].rank() < w[1].rank(), "{} and {}", w[0], w[1]);
        }
        let names: std::collections::HashSet<_> = all().iter().map(|s| s.name()).collect();
        assert_eq!(names.len(), all().len());
    }
}
