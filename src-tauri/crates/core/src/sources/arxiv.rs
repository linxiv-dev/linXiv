//! arXiv provider: quick-xml Atom parse of export.arxiv.org, normalized into
//! `models::PaperMetadata`. Plan §5.4.
//!
//! Field mapping:
//!   <id>                       -> source_id/version via `parse_arxiv_id`
//!   <title>                    -> title (whitespace-collapsed)
//!   <author><name>             -> authors
//!   <published>/<updated>      -> published / updated (date only)
//!   <summary>                  -> summary
//!   <arxiv:primary_category>   -> category   (term attr)
//!   <category term=..>         -> categories
//!   <arxiv:doi> | link@doi     -> doi        (bare arxiv:doi preferred)
//!   <arxiv:journal_ref>        -> journal_ref
//!   <arxiv:comment>            -> comment
//!   <link title="pdf">         -> url

use std::path::Path;
use std::time::Duration;

use chrono::NaiveDate;
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::error::{CoreError, Result};
use crate::models::{strip_namespace, strip_provider_prefix, PaperMetadata};
use crate::op::BoxFuture;
use crate::sources::feed::{attr, local};
use crate::sources::{
    arxiv_downloads, http, Block, Ctx, DoiIssuer, FullText, HostPolicy, Ids, Pdfs, QuerySyntax,
    QueryWord, Search, Sort, Source, Versions, SOURCES,
};
use tracing::warn;

// ---------------------------------------------------------------------------
// Ids
// ---------------------------------------------------------------------------

/// The namespace every arXiv `source_id` carries. Identity, not provenance:
/// `PAPER_META.PROVIDER` is blank on some import paths and defaults to `'arxiv'`
/// for rows predating the column, so it cannot answer "is this an arXiv paper".
const ARXIV_ID_PREFIX: &str = "arxiv:";

fn arxiv_source_id(bare_id: &str) -> String {
    format!("{ARXIV_ID_PREFIX}{bare_id}")
}

/// arXiv id: `^\d{4}\.\d{4,5}(v\d+)?$ | ^[a-z\-]+(\.[A-Z]{2})?/\d{7}(v\d+)?$`.
fn is_arxiv_id(sid: &str) -> bool {
    new_style(sid) || old_style(sid)
}

fn new_style(sid: &str) -> bool {
    let head = match sid.split_once('v') {
        Some((h, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) => h,
        Some(_) => return false,
        None => sid,
    };
    let Some((a, b)) = head.split_once('.') else {
        return false;
    };
    a.len() == 4
        && a.chars().all(|c| c.is_ascii_digit())
        && (4..=5).contains(&b.len())
        && b.chars().all(|c| c.is_ascii_digit())
}

/// Strips an optional `.XX` archive-class suffix (e.g. "math.NT") from a
/// category part: stripped only when it's exactly 2 uppercase letters.
fn compute_cat(cat_part: &str) -> &str {
    match cat_part.rfind('.') {
        Some(i)
            if cat_part[i + 1..].len() == 2
                && cat_part[i + 1..].chars().all(|c| c.is_ascii_uppercase()) =>
        {
            &cat_part[..i]
        }
        _ => cat_part,
    }
}

fn old_style(sid: &str) -> bool {
    let Some((cat_part, rest)) = sid.split_once('/') else {
        return false;
    };
    let cat = compute_cat(cat_part);
    if cat.is_empty() || !cat.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
        return false;
    }
    // Optional `vN` version suffix, matching the regex's trailing `(v\d+)?`.
    let num = match rest.split_once('v') {
        Some((n, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) => n,
        Some(_) => return false,
        None => rest,
    };
    num.len() == 7 && num.chars().all(|c| c.is_ascii_digit())
}

/// Length (bytes) of an arXiv id at the start of `b`, or None.
fn match_scanned(b: &[u8]) -> Option<usize> {
    if b.len() < 5 || !b[..4].iter().all(u8::is_ascii_digit) || b[4] != b'.' {
        return None;
    }
    let ds = 5;
    let mut j = ds;
    while j < b.len() && b[j].is_ascii_digit() && j - ds < 5 {
        j += 1;
    }
    if j - ds < 4 {
        return None; // \d{4,5}
    }
    if j < b.len() && b[j] == b'v' {
        let mut m = j + 1;
        while m < b.len() && b[m].is_ascii_digit() {
            m += 1;
        }
        if m > j + 1 {
            j = m; // only consume `v` if followed by \d+
        }
    }
    Some(j)
}

/// Split `".../abs/2204.12985v4"` -> `("arxiv:2204.12985", 4)`; old-style
/// `hep-th/9901001v1` too. A trailing `v<digits>` is the version (default 1).
pub fn parse_arxiv_id(entry_id: &str) -> (String, i64) {
    // Strip URL prefix by finding the last /abs/ or /pdf/ and taking everything after.
    // If neither is present, fall back to the current rsplit behavior for bare ids.
    let raw = if let Some((_, after_abs)) = entry_id.rsplit_once("/abs/") {
        after_abs
    } else if let Some((_, after_pdf)) = entry_id.rsplit_once("/pdf/") {
        after_pdf
    } else {
        entry_id.rsplit('/').next().unwrap_or(entry_id)
    };

    if let Some(vpos) = raw.rfind('v') {
        let (base, vpart) = raw.split_at(vpos);
        let digits = &vpart[1..];
        if !base.is_empty() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(v) = digits.parse::<i64>() {
                return (arxiv_source_id(base), v);
            }
        }
    }
    (arxiv_source_id(raw), 1)
}

// ---------------------------------------------------------------------------
// Atom parse
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Entry {
    entry_id: String,
    title: String,
    summary: String,
    published: String,
    updated: String,
    authors: Vec<String>,
    categories: Vec<String>,
    category: Option<String>,
    doi_bare: Option<String>,
    doi_link: Option<String>,
    journal_ref: Option<String>,
    comment: Option<String>,
    url: Option<String>,
}

fn parse_date(s: &str) -> Result<chrono::NaiveDate> {
    let prefix = s.get(..10).unwrap_or(s);
    chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d")
        .map_err(|e| CoreError::Upstream(format!("arXiv bad date {s:?}: {e}")))
}

fn finalize(b: Entry) -> Result<PaperMetadata> {
    let (source_id, version) = parse_arxiv_id(&b.entry_id);
    Ok(PaperMetadata {
        source_id,
        version,
        title: b.title.split_whitespace().collect::<Vec<_>>().join(" "),
        authors: b.authors,
        published: parse_date(&b.published)?,
        updated: if b.updated.trim().is_empty() {
            None
        } else {
            Some(parse_date(&b.updated)?)
        },
        summary: b.summary.trim().to_string(),
        category: b.category,
        categories: Some(b.categories),
        doi: b.doi_bare.or(b.doi_link),
        journal_ref: b.journal_ref,
        comment: b.comment,
        url: b.url,
        tags: None,
        source: Some("arxiv".to_string()),
        author_orcids: None,
    })
}

/// Parse an arXiv Atom feed into one `PaperMetadata` per `<entry>`.
/// Pure + sync — the highest-risk parser, fixture-tested below.
pub fn parse_atom(xml: &[u8]) -> Result<Vec<PaperMetadata>> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut cur: Option<Entry> = None;
    let mut in_author = false;
    let mut text = String::new();
    let mut last_err: Option<CoreError> = None;

    loop {
        let ev = reader
            .read_event_into(&mut buf)
            .map_err(|e| CoreError::Upstream(format!("arXiv XML parse: {e}")))?;
        match ev {
            Event::Start(e) | Event::Empty(e) => {
                let name = e.name();
                let n = name.as_ref();
                let l = local(n);
                if l == b"entry" {
                    cur = Some(Entry::default());
                } else if let Some(b) = cur.as_mut() {
                    match l {
                        // primary_category/category/link carry data in attributes (Start or Empty tags)
                        b"primary_category" => b.category = attr(&e, b"term"),
                        b"category" => {
                            if let Some(t) = attr(&e, b"term") {
                                b.categories.push(t);
                            }
                        }
                        b"link" => match attr(&e, b"title").as_deref() {
                            Some("pdf") => b.url = attr(&e, b"href"),
                            Some("doi") => b.doi_link = attr(&e, b"href"),
                            _ => {}
                        },
                        b"author" => in_author = true,
                        _ => {}
                    }
                }
                text.clear();
            }
            Event::Text(e) => {
                if cur.is_some() {
                    match e.decode() {
                        Ok(t) => text.push_str(&t),
                        Err(err) => {
                            warn!("arXiv XML text decode failed: {}", err);
                        }
                    }
                }
            }
            // quick-xml emits entities (`&amp;`, `&#38;`) as their own events.
            Event::GeneralRef(e) => {
                if cur.is_some() {
                    match e.resolve_char_ref() {
                        Ok(Some(c)) => text.push(c),
                        Ok(None) => match e.decode() {
                            Ok(name) => match quick_xml::escape::resolve_predefined_entity(&name) {
                                Some(s) => text.push_str(s),
                                None => warn!("Unknown XML entity: &{};", name),
                            },
                            Err(err) => warn!("arXiv XML entity decode failed: {}", err),
                        },
                        Err(err) => warn!("arXiv XML char ref resolution failed: {}", err),
                    }
                }
            }
            Event::End(e) => {
                let name = e.name();
                let n = name.as_ref();
                let l = local(n);
                if let Some(b) = cur.as_mut() {
                    if in_author && l == b"name" {
                        b.authors.push(text.trim().to_string());
                    } else if l == b"author" {
                        in_author = false;
                    } else {
                        match l {
                            b"id" => b.entry_id = text.trim().to_string(),
                            b"title" => b.title = text.clone(),
                            b"published" => b.published = text.trim().to_string(),
                            b"updated" => b.updated = text.trim().to_string(),
                            b"summary" => b.summary = text.clone(),
                            b"journal_ref" => b.journal_ref = Some(text.trim().to_string()),
                            b"comment" => b.comment = Some(text.trim().to_string()),
                            b"doi" => b.doi_bare = Some(text.trim().to_string()),
                            _ => {}
                        }
                    }
                }
                if l == b"entry" {
                    if let Some(b) = cur.take() {
                        let entry_id = b.entry_id.clone();
                        match finalize(b) {
                            Ok(metadata) => out.push(metadata),
                            Err(e) => {
                                warn!("Skipping malformed arXiv entry {entry_id:?}: {}", e);
                                last_err = Some(e);
                            }
                        }
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    if out.is_empty() {
        if let Some(e) = last_err {
            return Err(e);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Network fetch
// ---------------------------------------------------------------------------

/// Most ids one `id_list` query takes.
const MAX_ID_LIST: usize = 100;

/// Its hosts; subdomains count, and a refused link's error prints the list.
pub(super) const HOSTS: &[&str] = &["arxiv.org", "ar5iv.labs.arxiv.org", "export.arxiv.org"];

const QUERY_URL: &str = "https://export.arxiv.org/api/query";

#[linkme::distributed_slice(SOURCES)]
static ARXIV: &'static dyn Source = &Arxiv;

struct Arxiv;

impl Source for Arxiv {
    fn name(&self) -> &'static str {
        "arxiv"
    }
    fn label(&self) -> &'static str {
        "arXiv"
    }
    fn rank(&self) -> u32 {
        10
    }
    fn id_prefix(&self) -> &'static str {
        ARXIV_ID_PREFIX
    }
    fn mailto_key(&self) -> Option<&'static str> {
        Some("ARXIV_MAILTO")
    }
    fn canonical_id(&self, id: &str) -> Result<String> {
        let bare = strip_provider_prefix(id, ARXIV_ID_PREFIX);
        if !is_arxiv_id(bare) {
            return Err(CoreError::Validation(format!(
                "Invalid arXiv ID format: '{id}'"
            )));
        }
        Ok(bare.to_string())
    }
    fn fetch(&self, cx: Ctx, id: String) -> BoxFuture<Result<PaperMetadata>> {
        Box::pin(async move { fetch_by_id(&id, &cx.data_dir).await })
    }
    fn search(&self) -> Option<&dyn Search> {
        Some(self)
    }
    fn versions(&self) -> Option<&dyn Versions> {
        Some(self)
    }
    fn full_text(&self) -> Option<&dyn FullText> {
        Some(self)
    }
    fn pdfs(&self) -> Option<&dyn Pdfs> {
        Some(self)
    }
    fn host_policy(&self) -> Option<&dyn HostPolicy> {
        Some(self)
    }
    fn doi_issuer(&self) -> Option<&dyn DoiIssuer> {
        Some(self)
    }
    /// Drops `arXiv:...v1 Announce Type: new\nAbstract: `.
    fn feed_summary<'a>(&self, summary: &'a str) -> &'a str {
        match summary
            .strip_prefix("arXiv:")
            .and_then(|rest| rest.split_once("Abstract:"))
        {
            Some((head, body)) if head.contains("Announce Type:") => body.trim_start(),
            _ => summary,
        }
    }
    fn ids(&self) -> Option<&dyn Ids> {
        Some(self)
    }
    /// New-style ids had one `.`, old-style a `/` before the number
    /// (`math_NT_0309136` -> `math.NT/0309136`).
    fn id_of_bib_key(&self, key: &str) -> Option<String> {
        let dotted = key.replace('_', ".");
        let slashed = dotted
            .rsplit_once('.')
            .map(|(a, b)| format!("{a}/{b}"))
            .unwrap_or_default();
        [dotted, slashed].into_iter().find(|id| is_arxiv_id(id))
    }
    fn s2_key(&self) -> Option<&'static str> {
        Some("ArXiv")
    }
}

impl Ids for Arxiv {
    fn matches(&self, s: &str) -> bool {
        is_arxiv_id(s)
    }
    /// `"2204.12985v3"` -> `("2204.12985", 3)`; no suffix -> v1.
    fn split_version(&self, id: &str) -> (String, i64) {
        match id.rsplit_once('v') {
            Some((r, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) => {
                (r.to_string(), v.parse().unwrap_or(1))
            }
            _ => (id.to_string(), 1),
        }
    }
    fn hosts(&self) -> &'static [&'static str] {
        HOSTS
    }
    /// From an `/abs/…`, `/pdf/…(.pdf)`, or `/html/…` path.
    fn in_path(&self, path: &str) -> Option<String> {
        let (section, id) = path.trim_start_matches('/').split_once('/')?;
        if !matches!(section, "abs" | "pdf" | "html") {
            return None;
        }
        let id = id.trim_end_matches('/');
        let id = id.strip_suffix(".pdf").unwrap_or(id);
        is_arxiv_id(id).then(|| id.to_string())
    }
    fn page(&self, id: &str) -> String {
        format!("https://arxiv.org/abs/{id}")
    }
    fn eprint(&self, id: &str, version: i64) -> Option<(&'static str, String)> {
        Some(("arXiv", format!("{id}v{version}")))
    }
    /// A new-style id (`YYMM.NNNNN`) encodes submission year+month in its first
    /// 4 digits (scheme started 0704, so YY -> 20YY); day unknown, lands on the 1st.
    fn date(&self, id: &str) -> Option<NaiveDate> {
        let b = id.as_bytes();
        if b.len() < 4 || !b[..4].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let yy: i32 = std::str::from_utf8(&b[..2]).ok()?.parse().ok()?;
        let mm: u32 = std::str::from_utf8(&b[2..4]).ok()?.parse().ok()?;
        NaiveDate::from_ymd_opt(2000 + yy, mm, 1)
    }
    /// `arXiv:` then a new-style id, case-insensitive.
    fn in_text(&self, text: &str) -> Option<String> {
        let lower = text.to_ascii_lowercase();
        lower.match_indices("arxiv:").find_map(|(i, label)| {
            let rest = &lower[i + label.len()..];
            Some(rest[..match_scanned(rest.as_bytes())?].to_string())
        })
    }
}

impl DoiIssuer for Arxiv {
    fn prefix(&self) -> &'static str {
        "10.48550/arXiv."
    }
    /// New-style `\d{4}\.\d{4,5}` first, else old-style `category/number`.
    fn id(&self, rest: &str) -> Option<String> {
        let b = rest.as_bytes();

        // new-style: NNNN.NNNN or NNNN.NNNNN (\d{4}\.\d{4,5})
        if b.len() >= 9
            && b[..4].iter().all(u8::is_ascii_digit)
            && b[4] == b'.'
            && b[5..9].iter().all(u8::is_ascii_digit)
        {
            let end = if b.len() >= 10 && b[9].is_ascii_digit() {
                10
            } else {
                9
            };
            return Some(rest[..end].to_string());
        }

        // old-style: [A-Za-z-]+/\d+
        let cat = b
            .iter()
            .take_while(|&&c| c.is_ascii_alphabetic() || c == b'-')
            .count();
        if cat == 0 || b.get(cat) != Some(&b'/') {
            return None;
        }
        let digits = b[cat + 1..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        Some(rest[..cat + 1 + digits].to_string())
    }
}

impl Versions for Arxiv {
    fn max_batch(&self) -> usize {
        MAX_ID_LIST
    }
    fn latest(&self, cx: Ctx, ids: Vec<String>) -> BoxFuture<Result<Vec<PaperMetadata>>> {
        Box::pin(async move { fetch_by_ids(&ids, &cx.data_dir).await })
    }
}

/// TeX source, whose URL is the PDF link with `/pdf/` swapped for `/src/`.
impl FullText for Arxiv {
    fn url_marker(&self) -> &'static str {
        arxiv_downloads::PDF_MARKER
    }
    fn fetch(&self, cx: Ctx, url: String) -> BoxFuture<Result<String>> {
        Box::pin(async move { arxiv_downloads::fetch_source_text(&url, &cx.data_dir).await })
    }
}

impl Pdfs for Arxiv {
    fn hosts(&self) -> &'static [&'static str] {
        HOSTS
    }
    fn link(&self, id: &str, version: i64) -> String {
        format!("https://arxiv.org/pdf/{id}v{version}")
    }
    fn get(&self, url: String) -> BoxFuture<Result<reqwest::Response>> {
        Box::pin(async move { arxiv_downloads::get_pdf(&url).await })
    }
}

impl HostPolicy for Arxiv {
    fn hosts(&self) -> &'static [&'static str] {
        HOSTS
    }
    /// The polite mirror.
    fn mirror(&self) -> Option<&'static str> {
        Some("export.arxiv.org")
    }
    fn user_agent(&self) -> &'static str {
        http::USER_AGENT
    }
    /// Plan §5.4 pins 7 s to avoid an arXiv ban-risk regression.
    fn spacing(&self) -> Duration {
        Duration::from_secs(7)
    }
    /// Per arXiv's guidance, a 429 whose body says "Rate exceeded" means the API is
    /// down for everyone, not that this client tripped its own limit.
    fn rate_limited(&self, body: &str) -> String {
        const NUDGE: &str = "Setting your arXiv contact email in Settings helps arXiv \
             tell botted traffic from real users; optional, but encouraged.";
        if body.contains("Rate exceeded") {
            format!("arXiv API is temporarily unavailable for all users, retry later. {NUDGE}")
        } else {
            format!("arXiv returned 429, rate limited; retry in 60s. {NUDGE}")
        }
    }
    /// A 403 is a deliberate block on this client's User-Agent; retrying deepens it.
    /// ponytail: fixed 60 min ceiling; a block that outlives it re-probes hourly.
    fn blocked(&self) -> Option<Block> {
        Some(Block {
            wait: Duration::from_secs(60 * 60),
            message: "arXiv is refusing this app's User-Agent (HTTP 403). Set your arXiv \
                      contact email in Settings; if this persists, contact arXiv support at \
                      http://arxiv.org/support/general_help",
        })
    }
}

impl Search for Arxiv {
    fn sorts(&self) -> &'static [Sort] {
        SORTS
    }
    fn syntax(&self) -> Option<QuerySyntax> {
        Some(SYNTAX)
    }
    fn run(
        &self,
        cx: Ctx,
        query: String,
        max: u32,
        sort: String,
    ) -> BoxFuture<Result<Vec<PaperMetadata>>> {
        Box::pin(async move { search(&query, max, &sort, &cx.data_dir).await })
    }
}

const SORTS: &[Sort] = &[
    Sort::new("relevance", "Relevance", "relevance", "descending"),
    Sort::new("newest", "Newest", "submittedDate", "descending"),
    Sort::new("oldest", "Oldest", "submittedDate", "ascending"),
    Sort::new(
        "lastUpdated",
        "Last updated",
        "lastUpdatedDate",
        "descending",
    ),
];

const fn word(value: &'static str, label: &'static str, text: &'static str) -> QueryWord {
    QueryWord { value, label, text }
}

const SYNTAX: QuerySyntax = QuerySyntax {
    fields: &[
        word("all", "All fields", ""),
        word("ti", "Title", "ti:"),
        word("au", "Author", "au:"),
        word("abs", "Abstract", "abs:"),
    ],
    operators: &[
        word("AND", "AND", "AND"),
        word("OR", "OR", "OR"),
        word("AND NOT", "AND NOT", "ANDNOT"),
    ],
};

/// (sortBy, sortOrder) for the public sort keys.
fn sort_params(sort: &str) -> Result<(&'static str, &'static str)> {
    Sort::find(SORTS, sort)
        .map(|s| (s.by, s.order))
        .ok_or_else(|| CoreError::Validation(format!("unknown sort {sort:?}")))
}

/// Paced GET at arXiv's hosts.
pub(super) async fn get(url: &str, data_dir: &Path) -> Result<reqwest::Response> {
    http::source_get(&Arxiv, url, data_dir).await
}

async fn body(resp: reqwest::Response) -> Result<String> {
    resp.text()
        .await
        .map_err(|e| CoreError::Upstream(format!("arXiv read body: {e}")))
}

/// Query export.arxiv.org and parse the Atom feed.
pub async fn search(
    query: &str,
    max_results: u32,
    sort: &str,
    data_dir: &Path,
) -> Result<Vec<PaperMetadata>> {
    let (sort_by, sort_order) = sort_params(sort)?;
    let mut url = reqwest::Url::parse(QUERY_URL).expect("static URL");
    url.query_pairs_mut()
        .append_pair("search_query", query)
        .append_pair("start", "0")
        .append_pair("max_results", &max_results.to_string())
        .append_pair("sortBy", sort_by)
        .append_pair("sortOrder", sort_order);
    let resp = get(url.as_str(), data_dir).await?;
    parse_atom(body(resp).await?.as_bytes())
}

/// Strip the `arxiv:` prefix, fetch by id_list; `NotFound` on an empty feed.
pub async fn fetch_by_id(source_id: &str, data_dir: &Path) -> Result<PaperMetadata> {
    let bare = strip_namespace(source_id);
    if bare.is_empty() {
        return Err(CoreError::Validation(format!(
            "source_id '{source_id}' resolves to an empty arXiv ID."
        )));
    }
    let mut url = reqwest::Url::parse(QUERY_URL).expect("static URL");
    url.query_pairs_mut().append_pair("id_list", &bare);
    let resp = get(url.as_str(), data_dir).await?;
    parse_atom(body(resp).await?.as_bytes())?
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::NotFound(format!("Paper '{source_id}' not found on arXiv.")))
}

/// id_list for a batch query: cap at `MAX_ID_LIST`, strip namespaces,
/// drop empties, join with commas. `None` when none survive.
fn prepare_id_list(source_ids: &[String]) -> Option<(String, usize)> {
    let bare: Vec<String> = source_ids
        .iter()
        .take(MAX_ID_LIST)
        .map(|s| strip_namespace(s))
        .filter(|s| !s.is_empty())
        .collect();
    if bare.is_empty() {
        None
    } else {
        let count = bare.len();
        Some((bare.join(","), count))
    }
}

/// Fetch metadata for many ids in ONE rate-limited request. Ids arXiv doesn't
/// recognize are simply absent — the caller matches results back by `source_id`.
pub async fn fetch_by_ids(source_ids: &[String], data_dir: &Path) -> Result<Vec<PaperMetadata>> {
    let (id_list, count) = match prepare_id_list(source_ids) {
        Some(pair) => pair,
        None => return Ok(Vec::new()),
    };
    let mut url = reqwest::Url::parse(QUERY_URL).expect("static URL");
    url.query_pairs_mut()
        .append_pair("id_list", &id_list)
        .append_pair("max_results", &count.to_string());
    let resp = get(url.as_str(), data_dir).await?;
    parse_atom(body(resp).await?.as_bytes())
}

// ---------------------------------------------------------------------------
// Tests — parser + helpers against recorded arXiv Atom feeds.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // fixtures live in testdata/arxiv/, whitespace inside is load-bearing —
    // never run a formatter over them.
    const ATOM: &[u8] = include_bytes!("testdata/arxiv/atom_full_entry.xml");

    // A feed for a non-existent id: no <entry> elements.
    const ATOM_EMPTY: &[u8] = include_bytes!("testdata/arxiv/atom_empty.xml");

    // A feed with two entries to verify non-cross-contamination.
    const ATOM_TWO: &[u8] = include_bytes!("testdata/arxiv/atom_two_entries.xml");

    // A feed with one good entry and one malformed entry (missing published date).
    const ATOM_MIXED_GOOD_BAD: &[u8] = include_bytes!("testdata/arxiv/atom_mixed_good_bad.xml");

    // A feed where all entries fail finalize (all missing published date).
    const ATOM_ALL_BAD: &[u8] = include_bytes!("testdata/arxiv/atom_all_bad.xml");

    #[test]
    fn rate_limited_tells_a_service_wide_outage() {
        // Both variants nudge toward setting the contact email.
        for (body, text) in [
            ("Rate exceeded", "all users"),
            ("<html>slow down</html>", "retry in 60s"),
            ("", "retry in 60s"),
        ] {
            let told = Arxiv.rate_limited(body);
            assert!(told.contains(text), "{told}");
            assert!(told.contains("arXiv contact email in Settings"), "{told}");
        }
    }

    /// Easing these risks an arXiv ban.
    #[test]
    fn its_limits_stay_as_agreed() {
        assert_eq!(Arxiv.spacing(), Duration::from_secs(7));
        assert_eq!(Arxiv.cooldown(), Duration::from_secs(60));
        let block = Arxiv.blocked().expect("a 403 blocks the client");
        assert_eq!(block.wait, Duration::from_secs(3600));
    }

    #[test]
    fn parse_arxiv_id_matches_python_cases() {
        assert_eq!(
            parse_arxiv_id("http://arxiv.org/abs/2204.12985v4"),
            ("arxiv:2204.12985".into(), 4)
        );
        assert_eq!(
            parse_arxiv_id("https://arxiv.org/abs/2204.12985v2"),
            ("arxiv:2204.12985".into(), 2)
        );
        assert_eq!(
            parse_arxiv_id("2204.12985v3"),
            ("arxiv:2204.12985".into(), 3)
        );
        // no version -> default 1
        assert_eq!(parse_arxiv_id("2204.12985"), ("arxiv:2204.12985".into(), 1));
        // five+ digit id
        assert_eq!(
            parse_arxiv_id("http://arxiv.org/abs/2204.123456v1"),
            ("arxiv:2204.123456".into(), 1)
        );
        // old-style id with archive prefix
        assert_eq!(
            parse_arxiv_id("http://arxiv.org/abs/hep-th/9901001v1"),
            ("arxiv:hep-th/9901001".into(), 1)
        );
        // /pdf/ URL fallback
        assert_eq!(
            parse_arxiv_id("http://arxiv.org/pdf/2204.12985v4"),
            ("arxiv:2204.12985".into(), 4)
        );
    }

    #[test]
    fn its_dois_give_the_id() {
        let id = |doi: &str| crate::sources::of_doi(doi).map(|(_, id)| id);
        for (doi, want) in [
            ("10.48550/arXiv.2204.12985", "2204.12985"),
            // case-insensitive prefix.
            ("10.48550/ARXIV.2204.12985", "2204.12985"),
            // old-style category/number id.
            ("10.48550/arXiv.hep-th/9901001", "hep-th/9901001"),
            // a 5th minor digit is greedily taken.
            ("10.48550/arXiv.2101.00001", "2101.00001"),
        ] {
            assert_eq!(id(doi).as_deref(), Some(want), "{doi}");
        }
        assert!(id("10.1000/xyz123").is_none());
        assert!(id("").is_none());
    }

    #[test]
    fn parse_atom_maps_every_field() {
        let papers = parse_atom(ATOM).unwrap();
        assert_eq!(papers.len(), 1);
        let p = &papers[0];

        // id -> source_id + version
        assert_eq!(p.source_id, "arxiv:2204.12985");
        assert_eq!(p.version, 4);
        // title whitespace collapsed
        assert_eq!(p.title, "Attention Is All You Need Again");
        // authors in order
        assert_eq!(p.authors, vec!["Alice Smith", "Bob Jones"]);
        // dates are date-only
        assert_eq!(p.published, NaiveDate::from_ymd_opt(2022, 4, 27).unwrap());
        assert_eq!(
            p.updated,
            Some(NaiveDate::from_ymd_opt(2023, 8, 14).unwrap())
        );
        // summary: entities unescaped, surrounding ws trimmed, body kept
        assert!(p
            .summary
            .starts_with("We propose a new architecture & show it works."));
        assert!(p.summary.contains("Second line"));
        // arxiv: ext elements
        assert_eq!(p.category.as_deref(), Some("cs.LG"));
        assert_eq!(
            p.categories.as_deref(),
            Some(&["cs.LG".to_string(), "cs.AI".to_string()][..])
        );
        assert_eq!(p.journal_ref.as_deref(), Some("J. Test 12 (2022) 1-15"));
        assert_eq!(p.comment.as_deref(), Some("15 pages, 3 figures"));
        // bare arxiv:doi preferred over the doi.org link form
        assert_eq!(p.doi.as_deref(), Some("10.1234/test.2022.12985"));
        // url == pdf link href
        assert_eq!(p.url.as_deref(), Some("http://arxiv.org/pdf/2204.12985v4"));
        // source tag
        assert_eq!(p.source.as_deref(), Some("arxiv"));
    }

    #[test]
    fn parse_atom_empty_feed_yields_no_entries() {
        // drives fetch_by_id's NotFound branch.
        assert!(parse_atom(ATOM_EMPTY).unwrap().is_empty());
    }

    #[test]
    fn parse_atom_multi_entry_no_cross_contamination() {
        let papers = parse_atom(ATOM_TWO).unwrap();
        assert_eq!(papers.len(), 2);

        // First entry
        let p1 = &papers[0];
        assert_eq!(p1.source_id, "arxiv:2204.12985");
        assert_eq!(p1.version, 1);
        assert_eq!(p1.title, "First Paper");
        assert_eq!(p1.authors, vec!["Alice Smith"]);
        assert_eq!(p1.summary, "First summary text.");
        assert_eq!(p1.category.as_deref(), Some("cs.LG"));

        // Second entry — verify no field leakage from first
        let p2 = &papers[1];
        assert_eq!(p2.source_id, "arxiv:2301.00123");
        assert_eq!(p2.version, 2);
        assert_eq!(p2.title, "Second Paper");
        assert_eq!(p2.authors, vec!["Bob Jones", "Charlie Brown"]);
        assert_eq!(p2.summary, "Second summary text.");
        assert_eq!(p2.category.as_deref(), Some("cs.AI"));
    }

    #[test]
    fn sort_params_rejects_unknown_sort() {
        assert!(sort_params("relevance").is_ok());
        assert!(sort_params("bogus").is_err());
    }

    #[test]
    fn prepare_id_list_strips_namespace() {
        let input = vec!["arxiv:2204.12985".to_string()];
        let (ids, count) = prepare_id_list(&input).unwrap();
        assert_eq!(ids, "2204.12985");
        assert_eq!(count, 1);
    }

    #[test]
    fn prepare_id_list_filters_empty() {
        let input = vec!["arxiv:2204.12985".to_string(), "".to_string()];
        let (ids, count) = prepare_id_list(&input).unwrap();
        assert_eq!(ids, "2204.12985");
        assert_eq!(count, 1);
    }

    #[test]
    fn prepare_id_list_joins_with_comma() {
        let input = vec![
            "arxiv:2204.12985".to_string(),
            "arxiv:2301.00123".to_string(),
        ];
        let (ids, count) = prepare_id_list(&input).unwrap();
        assert_eq!(ids, "2204.12985,2301.00123");
        assert_eq!(count, 2);
    }

    #[test]
    fn prepare_id_list_empty_input_returns_none() {
        let input: Vec<String> = vec![];
        assert!(prepare_id_list(&input).is_none());
    }

    #[test]
    fn prepare_id_list_all_empty_returns_none() {
        let input = vec!["".to_string(), "".to_string()];
        assert!(prepare_id_list(&input).is_none());
    }

    #[test]
    fn parse_atom_skips_malformed_entries_returns_good_ones() {
        let papers = parse_atom(ATOM_MIXED_GOOD_BAD).unwrap();
        assert_eq!(papers.len(), 1);
        let p = &papers[0];
        assert_eq!(p.source_id, "arxiv:2204.12985");
        assert_eq!(p.title, "Good Paper");
        assert_eq!(p.authors, vec!["Alice Smith"]);
    }

    #[test]
    fn parse_atom_all_entries_fail_returns_error() {
        let result = parse_atom(ATOM_ALL_BAD);
        assert!(result.is_err());
    }

    #[test]
    fn arxiv_id_matcher() {
        assert!(is_arxiv_id("2204.12985"));
        assert!(is_arxiv_id("2204.12985v3"));
        assert!(is_arxiv_id("math-ph/0309136"));
        assert!(is_arxiv_id("math.NT/0309136")); // archive-class suffix
        assert!(is_arxiv_id("hep-th/9901001v2")); // old-style with version
        assert!(!is_arxiv_id("math.nt/0309136")); // suffix must be uppercase
        assert!(!is_arxiv_id("2204.123456")); // suffix too long
        assert!(!is_arxiv_id("openalex:W123"));
    }

    #[test]
    fn arxiv_scanner() {
        assert_eq!(
            Arxiv.in_text("arXiv:2411.10406v2").as_deref(),
            Some("2411.10406v2")
        );
        assert_eq!(
            Arxiv.in_text("arXiv:2204.12985").as_deref(),
            Some("2204.12985")
        );
        assert_eq!(
            Arxiv.in_text("arxiv:2204.12985v1").as_deref(),
            Some("2204.12985v1")
        );
        assert_eq!(
            Arxiv
                .in_text("Submitted to arXiv:2411.10406v2 for review")
                .as_deref(),
            Some("2411.10406v2")
        );
        assert_eq!(Arxiv.in_text("No arXiv ID here."), None);
        assert_eq!(
            Arxiv.in_text("arXiv:2204.12345v1").as_deref(),
            Some("2204.12345v1")
        );
    }

    /// The scan's id goes to `canonical_id`, which takes a lowercase `v` only.
    #[test]
    fn a_scanned_version_is_lowercase() {
        let id = Arxiv.in_text("arXiv:2411.10406V2 [cs]").unwrap();
        assert_eq!(id, "2411.10406v2");
        assert!(Arxiv.canonical_id(&id).is_ok());
    }

    #[test]
    fn new_style_ids_carry_a_date() {
        let april = |y| NaiveDate::from_ymd_opt(y, 4, 1);
        assert_eq!(Arxiv.date("2604.21547v1"), april(2026));
        assert_eq!(Arxiv.date("0704.0001"), april(2007));
        assert_eq!(Arxiv.date("bad"), None);
    }

    #[test]
    fn feed_summary_only_drops_real_boilerplate() {
        assert_eq!(
            Arxiv.feed_summary("arXiv:2401.12345v1 Announce Type: new\nAbstract: Body text."),
            "Body text."
        );
        assert_eq!(
            Arxiv.feed_summary("arXiv:2401.12345v1 Announce Type: replace-cross\nAbstract: X."),
            "X."
        );
        // No "Announce Type:" -> not our boilerplate, left untouched.
        assert_eq!(
            Arxiv.feed_summary("arXiv preprint, Abstract: foo"),
            "arXiv preprint, Abstract: foo"
        );
        // Doesn't start with "arXiv:" -> untouched.
        assert_eq!(
            Arxiv.feed_summary("Abstract: CDATA body."),
            "Abstract: CDATA body."
        );
    }
}
