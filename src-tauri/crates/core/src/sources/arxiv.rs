//! arXiv provider: the Atom feeds of export.arxiv.org, normalized into
//! `models::PaperMetadata`. Plan §5.4.

use std::path::Path;
use std::time::Duration;

use chrono::NaiveDate;
use junc_opt::GET;
use serde::Deserialize;

use crate::error::{CoreError, Result};
use crate::models::{date_of, parse_date, strip_namespace, strip_provider_prefix, PaperMetadata};
use crate::sources::http::{self, ApiCommand};
use crate::sources::{
    arxiv_downloads, reply, Block, Ctx, DoiIssuer, FullText, HostPolicy, Ids, Pdfs, QuerySyntax,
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

#[derive(Deserialize, Default)]
#[serde(default)]
struct Entry {
    id: String,
    title: String,
    summary: String,
    published: String,
    updated: String,
    author: Vec<Author>,
    category: Vec<Category>,
    primary_category: Option<Category>,
    doi: Option<String>,
    link: Vec<Link>,
    journal_ref: Option<String>,
    comment: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Author {
    name: Vec<String>,
}

#[derive(Deserialize)]
struct Category {
    #[serde(rename = "@term")]
    term: Option<String>,
}

#[derive(Deserialize)]
struct Link {
    #[serde(rename = "@title")]
    title: Option<String>,
    #[serde(rename = "@href")]
    href: Option<String>,
}

impl Entry {
    /// The target of its last link with that title.
    fn link(&self, title: &str) -> Option<String> {
        let mut links = self.link.iter().rev();
        links
            .find(|l| l.title.as_deref() == Some(title))?
            .href
            .clone()
    }
}

fn day(time: &str) -> Result<NaiveDate> {
    let prefix = time.get(..10).unwrap_or(time);
    parse_date(prefix).map_err(|e| CoreError::Upstream(format!("arXiv bad date {time:?}: {e}")))
}

fn finalize(b: Entry) -> Result<PaperMetadata> {
    let (source_id, version) = parse_arxiv_id(&b.id);
    let (pdf, doi) = (b.link("pdf"), b.link("doi"));
    Ok(PaperMetadata {
        version,
        updated: match b.updated.as_str() {
            "" => None,
            time => Some(day(time)?),
        },
        category: b.primary_category.and_then(|c| c.term),
        categories: Some(b.category.into_iter().filter_map(|c| c.term).collect()),
        doi: b.doi.or(doi),
        journal_ref: b.journal_ref,
        comment: b.comment,
        url: pdf,
        source: Some("arxiv".to_string()),
        ..PaperMetadata::new(
            source_id,
            b.title.split_whitespace().collect::<Vec<_>>().join(" "),
            b.author.into_iter().flat_map(|a| a.name).collect(),
            day(&b.published)?,
            b.summary,
        )
    })
}

/// Parse an arXiv Atom feed into one `PaperMetadata` per `<entry>`.
pub fn parse_atom(xml: &[u8]) -> Result<Vec<PaperMetadata>> {
    let mut out = Vec::new();
    let mut last_err: Option<CoreError> = None;
    let bad = |e: String| CoreError::Upstream(format!("arXiv XML parse: {e}"));
    for entry in reply::elements(xml, &["entry"]) {
        let entry: Result<Entry> = entry.map_err(bad)?.read().map_err(|e| bad(e.to_string()));
        let id = entry.as_ref().map_or("", |e| &e.id).to_string();
        match entry.and_then(finalize) {
            Ok(metadata) => out.push(metadata),
            Err(e) => {
                warn!("Skipping malformed arXiv entry {id:?}: {e}");
                last_err = Some(e);
            }
        }
    }
    match last_err {
        Some(e) if out.is_empty() => Err(e),
        _ => Ok(out),
    }
}

// ---------------------------------------------------------------------------
// Network fetch
// ---------------------------------------------------------------------------

/// Most ids one `id_list` query takes.
const MAX_ID_LIST: usize = 100;

/// Its hosts; subdomains count, and a refused link's error prints the list.
pub(super) const HOSTS: &[&str] = &["arxiv.org", "ar5iv.labs.arxiv.org", "export.arxiv.org"];

#[derive(GET, Default)]
#[endpoint(GET "/api/query", host = "https://export.arxiv.org")]
struct Query {
    search_query: Option<String>,
    id_list: Option<String>,
    start: Option<u32>,
    max_results: Option<usize>,
    #[serde(rename = "sortBy")]
    sort_by: Option<&'static str>,
    #[serde(rename = "sortOrder")]
    sort_order: Option<&'static str>,
}

#[linkme::distributed_slice(SOURCES)]
static ARXIV: Source = Source {
    mailto_key: Some("ARXIV_MAILTO"),
    search: Some(Search {
        sorts: SORTS,
        syntax: Some(SYNTAX),
        run: |cx, query, max, sort| Box::pin(search(cx, query, max, sort)),
    }),
    versions: Some(Versions {
        max_batch: MAX_ID_LIST,
        latest: |cx, ids| Box::pin(fetch_by_ids(cx, ids)),
    }),
    // TeX source, whose URL is the PDF link with `/pdf/` swapped for `/src/`.
    full_text: Some(FullText {
        url_marker: arxiv_downloads::PDF_MARKER,
        fetch: |cx, url| {
            Box::pin(async move { arxiv_downloads::fetch_source_text(&url, &cx.data_dir).await })
        },
    }),
    doi_issuer: Some(DoiIssuer {
        prefix: "10.48550/arXiv.",
        id: doi_id,
    }),
    ids: Some(Ids {
        matches: is_arxiv_id,
        split_version,
        hosts: HOSTS,
        in_path,
        page: |id| format!("https://arxiv.org/abs/{id}"),
        eprint: |id, version| ("arXiv", format!("{id}v{version}")),
        date: id_date,
        in_text,
    }),
    id_of_bib_key,
    feed_summary,
    s2_key: Some("ArXiv"),
    pdfs: Some(Pdfs {
        hosts: HOSTS,
        link: |id, version| format!("https://arxiv.org/pdf/{id}v{version}"),
        get: |url| Box::pin(async move { arxiv_downloads::get_pdf(&url).await }),
    }),
    host_policy: Some(POLICY),
    ..Source::new(
        "arxiv",
        "arXiv",
        10,
        ARXIV_ID_PREFIX,
        canonical_id,
        |cx, id| Box::pin(fetch_by_id(cx, id)),
    )
};

const POLICY: HostPolicy = HostPolicy {
    // The polite mirror.
    mirror: Some("export.arxiv.org"),
    user_agent: http::USER_AGENT,
    rate_limited: |_, body| rate_limited(body),
    // A 403 is a deliberate block on this client's User-Agent; retrying deepens it.
    // ponytail: fixed 60 min ceiling; a block that outlives it re-probes hourly.
    blocked: Some(Block {
        wait: Duration::from_secs(60 * 60),
        message: "arXiv is refusing this app's User-Agent (HTTP 403). Set your arXiv \
                  contact email in Settings; if this persists, contact arXiv support at \
                  http://arxiv.org/support/general_help",
    }),
    // Plan §5.4 pins 7 s to avoid an arXiv ban-risk regression.
    ..HostPolicy::new(HOSTS, Duration::from_secs(7))
};

fn canonical_id(id: &str) -> Result<String> {
    let bare = strip_provider_prefix(id, ARXIV_ID_PREFIX);
    if !is_arxiv_id(bare) {
        return Err(CoreError::Validation(format!(
            "Invalid arXiv ID format: '{id}'"
        )));
    }
    Ok(bare.to_string())
}

/// Drops `arXiv:...v1 Announce Type: new\nAbstract: `.
fn feed_summary(summary: &str) -> &str {
    match summary
        .strip_prefix("arXiv:")
        .and_then(|rest| rest.split_once("Abstract:"))
    {
        Some((head, body)) if head.contains("Announce Type:") => body.trim_start(),
        _ => summary,
    }
}

/// New-style ids had one `.`, old-style a `/` before the number
/// (`math_NT_0309136` -> `math.NT/0309136`).
fn id_of_bib_key(key: &str) -> Option<String> {
    let dotted = key.replace('_', ".");
    let slashed = dotted
        .rsplit_once('.')
        .map(|(a, b)| format!("{a}/{b}"))
        .unwrap_or_default();
    [dotted, slashed].into_iter().find(|id| is_arxiv_id(id))
}

/// `"2204.12985v3"` -> `("2204.12985", 3)`; no suffix -> v1.
fn split_version(id: &str) -> (String, i64) {
    match id.rsplit_once('v') {
        Some((r, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) => {
            (r.to_string(), v.parse().unwrap_or(1))
        }
        _ => (id.to_string(), 1),
    }
}

/// From an `/abs/…`, `/pdf/…(.pdf)`, or `/html/…` path.
fn in_path(path: &str) -> Option<String> {
    let (section, id) = path.trim_start_matches('/').split_once('/')?;
    if !matches!(section, "abs" | "pdf" | "html") {
        return None;
    }
    let id = id.trim_end_matches('/');
    let id = id.strip_suffix(".pdf").unwrap_or(id);
    is_arxiv_id(id).then(|| id.to_string())
}

/// A new-style id (`YYMM.NNNNN`) encodes submission year+month in its first
/// 4 digits (scheme started 0704, so YY -> 20YY); day unknown, lands on the 1st.
fn id_date(id: &str) -> Option<NaiveDate> {
    let digits = id.get(..4)?;
    let yymm: i64 = digits.parse().ok().filter(|_| !digits.starts_with('+'))?;
    date_of(2000 + yymm / 100, Some(yymm % 100), None)
}

/// `arXiv:` then a new-style id, case-insensitive.
fn in_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    lower.match_indices("arxiv:").find_map(|(i, label)| {
        let rest = &lower[i + label.len()..];
        Some(rest[..match_scanned(rest.as_bytes())?].to_string())
    })
}

/// New-style `\d{4}\.\d{4,5}` first, else old-style `category/number`.
fn doi_id(rest: &str) -> Option<String> {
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

/// Per arXiv's guidance, a 429 whose body says "Rate exceeded" means the API is
/// down for everyone, not that this client tripped its own limit.
fn rate_limited(body: &str) -> String {
    const NUDGE: &str = "Setting your arXiv contact email in Settings helps arXiv \
         tell botted traffic from real users; optional, but encouraged.";
    if body.contains("Rate exceeded") {
        format!("arXiv API is temporarily unavailable for all users, retry later. {NUDGE}")
    } else {
        format!("arXiv returned 429, rate limited; retry in 60s. {NUDGE}")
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
    http::source_get(&POLICY, url, &[], data_dir).await
}

/// Ask export.arxiv.org and parse the Atom feed.
async fn query(request: Query, cx: Ctx) -> Result<Vec<PaperMetadata>> {
    let resp = http::send(&request, &cx).await?;
    parse_atom(&http::body(resp, "arXiv").await?)
}

/// Search arXiv.
pub async fn search(
    cx: Ctx,
    search_query: String,
    max_results: u32,
    sort: String,
) -> Result<Vec<PaperMetadata>> {
    let (sort_by, sort_order) = sort_params(&sort)?;
    let request = Query {
        search_query: Some(search_query),
        start: Some(0),
        max_results: Some(max_results as usize),
        sort_by: Some(sort_by),
        sort_order: Some(sort_order),
        ..Default::default()
    };
    query(request, cx).await
}

/// Strip the `arxiv:` prefix, fetch by id_list; `NotFound` on an empty feed.
pub async fn fetch_by_id(cx: Ctx, source_id: String) -> Result<PaperMetadata> {
    let bare = strip_namespace(&source_id);
    if bare.is_empty() {
        return Err(CoreError::Validation(format!(
            "source_id '{source_id}' resolves to an empty arXiv ID."
        )));
    }
    let request = Query {
        id_list: Some(bare),
        ..Default::default()
    };
    query(request, cx)
        .await?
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
    (!bare.is_empty()).then(|| (bare.join(","), bare.len()))
}

/// Fetch metadata for many ids in ONE rate-limited request. Ids arXiv doesn't
/// recognize are simply absent — the caller matches results back by `source_id`.
pub async fn fetch_by_ids(cx: Ctx, source_ids: Vec<String>) -> Result<Vec<PaperMetadata>> {
    let Some((id_list, count)) = prepare_id_list(&source_ids) else {
        return Ok(Vec::new());
    };
    let request = Query {
        id_list: Some(id_list),
        max_results: Some(count),
        ..Default::default()
    };
    query(request, cx).await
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
            let told = rate_limited(body);
            assert!(told.contains(text), "{told}");
            assert!(told.contains("arXiv contact email in Settings"), "{told}");
        }
    }

    /// Easing these risks an arXiv ban.
    #[test]
    fn its_limits_stay_as_agreed() {
        assert_eq!(POLICY.spacing, Duration::from_secs(7));
        assert_eq!(http::COOLDOWN, Duration::from_secs(60));
        let block = POLICY.blocked.expect("a 403 blocks the client");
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
    fn parse_atom_keeps_an_odd_entry() {
        let papers = parse_atom(include_bytes!("testdata/arxiv/atom_odd_entry.xml")).unwrap();
        let [odd, plain] = &papers[..] else {
            panic!("{papers:?}")
        };
        assert_eq!(
            (odd.source_id.as_str(), odd.version),
            ("arxiv:2204.12985", 2)
        );
        assert_eq!(odd.title, "Odd Paper");
        assert_eq!(odd.authors, ["Alice Smith"]);
        assert_eq!(odd.published.to_string(), "2022-04-27");
        let pdf = "http://arxiv.org/pdf/2204.12985v2?a=1&b=2";
        assert_eq!(odd.url.as_deref(), Some(pdf));
        assert_eq!(odd.doi.as_deref(), Some("10.1/one"));
        assert_eq!(plain.title, "Plain");
        assert!(parse_atom(b"<feed><entry></b></feed>").is_err());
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
            in_text("arXiv:2411.10406v2").as_deref(),
            Some("2411.10406v2")
        );
        assert_eq!(in_text("arXiv:2204.12985").as_deref(), Some("2204.12985"));
        assert_eq!(
            in_text("arxiv:2204.12985v1").as_deref(),
            Some("2204.12985v1")
        );
        assert_eq!(
            in_text("Submitted to arXiv:2411.10406v2 for review").as_deref(),
            Some("2411.10406v2")
        );
        assert_eq!(in_text("No arXiv ID here."), None);
        assert_eq!(
            in_text("arXiv:2204.12345v1").as_deref(),
            Some("2204.12345v1")
        );
    }

    /// The scan's id goes to `canonical_id`, which takes a lowercase `v` only.
    #[test]
    fn a_scanned_version_is_lowercase() {
        let id = in_text("arXiv:2411.10406V2 [cs]").unwrap();
        assert_eq!(id, "2411.10406v2");
        assert!(canonical_id(&id).is_ok());
    }

    #[test]
    fn new_style_ids_carry_a_date() {
        let april = |y| NaiveDate::from_ymd_opt(y, 4, 1);
        assert_eq!(id_date("2604.21547v1"), april(2026));
        assert_eq!(id_date("0704.0001"), april(2007));
        assert_eq!(id_date("bad"), None);
    }

    #[test]
    fn feed_summary_only_drops_real_boilerplate() {
        assert_eq!(
            feed_summary("arXiv:2401.12345v1 Announce Type: new\nAbstract: Body text."),
            "Body text."
        );
        assert_eq!(
            feed_summary("arXiv:2401.12345v1 Announce Type: replace-cross\nAbstract: X."),
            "X."
        );
        // No "Announce Type:" -> not our boilerplate, left untouched.
        assert_eq!(
            feed_summary("arXiv preprint, Abstract: foo"),
            "arXiv preprint, Abstract: foo"
        );
        // Doesn't start with "arXiv:" -> untouched.
        assert_eq!(
            feed_summary("Abstract: CDATA body."),
            "Abstract: CDATA body."
        );
    }
}
