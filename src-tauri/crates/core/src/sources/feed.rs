//! feed — generic RSS 2.0 / Atom parser for the user-configurable home feed; one
//! quick-xml pass handles both dialects. A source's links carry its extracted
//! `source_id` for the save-flow deep link. The fetch takes an arbitrary user URL,
//! so it is guarded: http(s) only, hosts must resolve to public addresses
//! (re-checked per redirect hop), a total timeout, and a streamed body cap.

use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::error::{CoreError, Result};
use crate::recognize::{recognize, RecognizedInput};
use crate::sources::{self, http, reply};

/// Body ceiling — arXiv daily feeds run ~1 MB; anything bigger is not a feed.
const MAX_FEED_BYTES: usize = 2 * 1024 * 1024;
/// Total fetch budget (connect + redirects + transfer).
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Default, Serialize)]
pub struct FeedEntry {
    pub title: String,
    pub link: String,
    pub authors: Vec<String>,
    pub summary: String,
    pub published: String,
    /// Stored id of the paper the link is, if a source knows the link.
    pub source_id: Option<String>,
    /// Alias for one release: see [`arxiv_alias`].
    pub arxiv_id: Option<String>,
    /// Version in the link (absent -> `1`). `None` when `source_id` is `None`.
    pub version: Option<i64>,
}

/// Alias for one release: value of the old arXiv-only keys, the bare arXiv id.
pub(crate) fn arxiv_alias(source_id: &str) -> Option<String> {
    source_id.strip_prefix("arxiv:").map(String::from)
}

#[derive(Debug, Serialize)]
pub struct Feed {
    pub title: String,
    pub entries: Vec<FeedEntry>,
}

/// The base letter following a LaTeX accent command at `at`: `{X}` or, when
/// `allow_bare`, a bare `X`. Returns the letter and how many chars it consumed.
fn accented_base(chars: &[char], at: usize, allow_bare: bool) -> Option<(char, usize)> {
    if chars.get(at) == Some(&'{') {
        let close = chars[at + 1..].iter().position(|&c| c == '}')?;
        let mut inner = chars[at + 1..at + 1 + close].iter();
        let base = *inner.next()?;
        if inner.next().is_some() {
            return None; // more than one char inside the braces -- not a simple accent
        }
        return base.is_ascii_alphabetic().then_some((base, 2 + close));
    }
    if !allow_bare {
        return None;
    }
    let base = *chars.get(at)?;
    base.is_ascii_alphabetic().then_some((base, 1))
}

/// The single-letter ligature a no-argument LaTeX control word collapses to
/// (`\o` -> `ø`), or `None` if `cmd` isn't one of the four ligature commands.
fn compute_ligature(cmd: char) -> Option<char> {
    match cmd {
        'o' => Some('ø'),
        'O' => Some('Ø'),
        'l' => Some('ł'),
        'L' => Some('Ł'),
        _ => None,
    }
}

/// Decode common LaTeX accent/ligature macros (`\'e` -> é, `\o` -> ø) that arXiv's
/// RSS leaks into author names; accents map to combining marks folded via NFC.
/// Only safe on plain-text fields (author names) — NOT titles/abstracts, which carry
/// real math macros: a bare letter adjacent to a letter-named command is treated as
/// part of a longer macro name and left untouched.
/// ponytail: accents + four single-letter ligatures only; multi-letter ligatures
/// (`\ss`, `\ae`, `\oe`) and nested macros are out of scope -- extend if one shows up.
fn decode_latex_accents(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            let cmd = chars[i + 1];
            let ligature = compute_ligature(cmd);
            // No-argument control word: word-boundary check so `\oint`-style macros
            // aren't mistaken for `\o` + "int"; a boundary space is the terminator
            // and is swallowed too, not printed (`S\o rensen` -> "Sørensen").
            if let Some(lig) = ligature {
                if !chars.get(i + 2).is_some_and(|c| c.is_ascii_alphabetic()) {
                    out.push(lig);
                    i += 2;
                    if chars.get(i) == Some(&' ') {
                        i += 1;
                    }
                    continue;
                }
            }
            let combining = match cmd {
                '\'' => Some('\u{0301}'), // acute
                '`' => Some('\u{0300}'),  // grave
                '^' => Some('\u{0302}'),  // circumflex
                '"' => Some('\u{0308}'),  // diaeresis
                '~' => Some('\u{0303}'),  // tilde
                'c' => Some('\u{0327}'),  // cedilla
                'v' => Some('\u{030C}'),  // caron
                'u' => Some('\u{0306}'),  // breve
                '=' => Some('\u{0304}'),  // macron
                '.' => Some('\u{0307}'),  // dot above
                'r' => Some('\u{030A}'),  // ring above
                'H' => Some('\u{030B}'),  // double acute
                'k' => Some('\u{0328}'),  // ogonek
                _ => None,
            };
            if let Some(mark) = combining {
                let is_word = cmd.is_ascii_alphabetic();
                // Control symbol: bare adjacent base is always unambiguous. Control
                // word: only braced or space-terminated bare forms are unambiguous --
                // a bare adjacent letter with neither belongs to a longer macro name
                // (`\cos`, `\rho`, `\vec`, `\kappa`, `\check{x}`) and is left alone.
                let (base_at, allow_bare, cmd_len) = if !is_word {
                    (i + 2, true, 2)
                } else if chars.get(i + 2) == Some(&' ') {
                    (i + 3, true, 3)
                } else {
                    (i + 2, false, 2)
                };
                if let Some((base, consumed)) = accented_base(&chars, base_at, allow_bare) {
                    out.push(base);
                    out.push(mark);
                    i += cmd_len + consumed;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out.nfc().collect()
}

fn finalize(mut e: FeedEntry) -> FeedEntry {
    e.title = e.title.split_whitespace().collect::<Vec<_>>().join(" ");
    e.summary = sources::all()
        .iter()
        .fold(e.summary.trim(), |text, s| s.feed_summary(text))
        .to_string();
    e.authors = e.authors.iter().map(|a| decode_latex_accents(a)).collect();
    // Reject non-http(s) links (guard against javascript:/data: URIs).
    if !e.link.is_empty() {
        let lower = e.link.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            e.link = String::new();
        }
    }
    let found = match recognize(&e.link) {
        RecognizedInput::SourceId(found) => Some(found.stored()),
        _ => None,
    };
    (e.source_id, e.version) = found.unzip();
    e.arxiv_id = e.source_id.as_deref().and_then(arxiv_alias);
    e
}

/// What a feed is read for, at any depth.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Node {
    Title(String),
    #[serde(alias = "entry")]
    Item(Item),
}

#[derive(Deserialize)]
struct Item {
    #[serde(rename = "$value", default)]
    parts: Vec<Part>,
}

/// An RSS or Atom element of an entry, in document order.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Part {
    Title(String),
    Link(Link),
    Guid(Guid),
    #[serde(alias = "summary")]
    Description(String),
    Content(String),
    Author(Author),
    Creator(String),
    #[serde(alias = "published")]
    PubDate(String),
    Updated(String),
    /// `<media:group>`.
    Group(Item),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Link {
    #[serde(rename = "@href")]
    href: Option<String>,
    #[serde(rename = "@rel")]
    rel: Option<String>,
    #[serde(rename = "$text", default)]
    text: String,
}

#[derive(Deserialize)]
struct Guid {
    #[serde(rename = "@isPermaLink")]
    is_permalink: Option<String>,
    #[serde(rename = "$text", default)]
    text: String,
}

#[derive(Deserialize)]
struct Author {
    #[serde(rename = "$value", default)]
    parts: Vec<AuthorPart>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum AuthorPart {
    Name(String),
    #[serde(rename = "$text")]
    Text(String),
    #[serde(other)]
    Other,
}

impl Item {
    /// Put its parts into `e`, and its links into `link` and, of `<guid>`, `guid`.
    fn fill(self, e: &mut FeedEntry, link: &mut String, guid: &mut String) {
        for part in self.parts {
            match part {
                Part::Title(t) => e.title = t,
                // RSS `<link>` is element text; Atom's is @href (prefer the
                // alternate/plain link over enclosure/self rels).
                Part::Link(l) if !l.text.is_empty() => *link = l.text,
                Part::Link(Link {
                    href: Some(href),
                    rel,
                    ..
                }) if matches!(rel.as_deref(), None | Some("alternate")) => *link = href,
                Part::Guid(g)
                    if g.is_permalink.as_deref() != Some("false") && !g.text.is_empty() =>
                {
                    *guid = g.text
                }
                Part::Description(t) => e.summary = t,
                Part::Content(t) if e.summary.is_empty() => e.summary = t,
                Part::Author(a) => e.authors.extend(a.names()),
                // `<dc:creator>` holds a comma-separated author list.
                Part::Creator(t) => {
                    let names = t.split(',').map(str::trim).filter(|s| !s.is_empty());
                    e.authors.extend(names.map(str::to_string));
                }
                Part::PubDate(t) => e.published = t,
                Part::Updated(t) if e.published.is_empty() => e.published = t,
                Part::Group(group) => group.fill(e, link, guid),
                _ => {}
            }
        }
    }
}

impl Author {
    /// Atom `<name>`s, or else RSS's plain text.
    fn names(self) -> Vec<String> {
        let (mut names, mut plain) = (Vec::new(), String::new());
        for part in self.parts {
            match part {
                AuthorPart::Name(name) => names.push(name),
                AuthorPart::Text(text) => plain += &text,
                AuthorPart::Other => {}
            }
        }
        if names.is_empty() && !plain.is_empty() {
            names.push(plain);
        }
        names
    }
}

/// Parse RSS 2.0 or Atom bytes into a `Feed`; a malformed entry is dropped
/// (`arxiv::parse_atom` aborts).
pub fn parse_feed(xml: &[u8]) -> Result<Feed> {
    let (mut title, mut entries) = (String::new(), Vec::new());
    let leaves = ["title", "description", "summary", "content"];
    for node in reply::elements(xml, &["item", "entry", "title"], &leaves) {
        match node {
            // First title outside any item/entry: the channel/feed title.
            Ok(Node::Title(t)) if title.is_empty() => title = t,
            Ok(Node::Item(item)) => {
                let (mut e, mut link, mut guid) = Default::default();
                item.fill(&mut e, &mut link, &mut guid);
                // Explicit <link>/Atom @href wins; <guid isPermaLink> is the fallback.
                e.link = if link.is_empty() { guid } else { link };
                entries.push(finalize(e));
            }
            _ => {}
        }
    }
    Ok(Feed { title, entries })
}

/// Reject anything but http(s) — this endpoint fetches arbitrary user URLs.
fn assert_scheme_http(url: &str) -> Result<()> {
    let parsed =
        Url::parse(url).map_err(|e| CoreError::BadRequest(format!("invalid url {url:?}: {e}")))?;
    match parsed.scheme() {
        "http" | "https" => Ok(()),
        s => Err(CoreError::BadRequest(format!(
            "unsupported scheme {s:?} — only http(s) feed URLs are allowed"
        ))),
    }
}

/// SSRF guard for user-supplied feed URLs: http(s) only, host must resolve to
/// public addresses per `download::is_public_addr`; `get_checked` re-runs this
/// on every redirect hop. Lookup via `tokio::net::lookup_host` stays
/// preemptible by the caller's `FETCH_TIMEOUT`.
/// ponytail: first-cut — resolution here and reqwest's connect are separate
/// lookups, so DNS-rebinding can slip through; pinning needs a custom resolver.
async fn assert_feed_url(url: &str) -> Result<()> {
    assert_scheme_http(url)?;
    // Tests fetch from a loopback wiremock — this crate's own under cfg(test),
    // downstream crates' via the allow-private-feeds dev-only feature. The
    // reject step stays covered by `non_public_addrs_rejected`.
    if cfg!(any(test, feature = "allow-private-feeds")) {
        return Ok(());
    }
    let parsed = Url::parse(url).expect("checked by assert_scheme_http");
    let host = parsed.host_str().expect("http(s) URLs always carry a host");
    // host_str keeps brackets on IPv6 literals ("[::1]"); strip them before
    // parsing. IP-literal hosts are judged directly, no DNS.
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    let addrs: Vec<IpAddr> = if let Ok(ip) = bare.parse::<IpAddr>() {
        vec![ip]
    } else {
        let port = parsed.port_or_known_default().unwrap_or(80);
        tokio::net::lookup_host((bare, port))
            .await
            .map_err(|e| CoreError::Upstream(format!("resolve feed host for {url:?}: {e}")))?
            .map(|a| a.ip())
            .collect()
    };
    reject_non_public(&addrs)
}

/// The reject step of the guard, split from the resolve step so it stays testable
/// under the test escapes above. Unresolved (empty) counts as unsafe.
fn reject_non_public(addrs: &[IpAddr]) -> Result<()> {
    if addrs.is_empty() || addrs.iter().any(|ip| !super::download::is_public_addr(*ip)) {
        return Err(CoreError::BadRequest(
            "feed URL resolves to a private address".into(),
        ));
    }
    Ok(())
}

/// Fetch and parse a feed URL under `FETCH_TIMEOUT`. `data_dir` carries the pacing
/// stamps, so a feed on a source's host coordinates with every other call there.
pub async fn fetch_feed(url: &str, data_dir: &Path) -> Result<Feed> {
    let body = tokio::time::timeout(FETCH_TIMEOUT, fetch_body(url, data_dir))
        .await
        .map_err(|_| {
            CoreError::Upstream(format!("feed fetch timed out after {FETCH_TIMEOUT:?}"))
        })??;
    parse_feed(&body)
}

/// GET via the shared redirect-follow helper (guards re-checked per hop; hops to a
/// source's host follow its policy, so a 429 there is the typed rate-limit error,
/// never a status here), then stream the body under a cap (Content-Length may lie).
async fn fetch_body(url: &str, data_dir: &Path) -> Result<Vec<u8>> {
    let mut resp = http::get_checked(
        url,
        &[],
        |u| async move { assert_feed_url(&u).await },
        Some(data_dir),
    )
    .await?;
    if !resp.status().is_success() {
        return Err(CoreError::Upstream(format!(
            "feed GET {:?} returned {}",
            resp.url().as_str(),
            resp.status()
        )));
    }
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_FEED_BYTES as u64)
    {
        return Err(CoreError::Upstream(format!(
            "feed larger than {MAX_FEED_BYTES} bytes"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CoreError::Upstream(format!("feed read body: {e}")))?
    {
        if body.len() + chunk.len() > MAX_FEED_BYTES {
            return Err(CoreError::Upstream(format!(
                "feed larger than {MAX_FEED_BYTES} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // fixtures live in testdata/feed/, whitespace inside is load-bearing --
    // never run a formatter over them.
    /// Trimmed real shape of `https://rss.arxiv.org/rss/cs.LG` (RSS 2.0 + dc).
    const ARXIV_RSS: &str = include_str!("testdata/feed/arxiv_rss.xml");

    const ATOM: &str = include_str!("testdata/feed/atom.xml");

    #[test]
    fn parses_arxiv_rss_items() {
        let feed = parse_feed(ARXIV_RSS.as_bytes()).unwrap();
        assert_eq!(feed.title, "cs.LG updates on arXiv.org");
        assert_eq!(feed.entries.len(), 2);

        let e = &feed.entries[0];
        assert_eq!(e.title, "Attention & Memory in Deep Learning");
        assert_eq!(e.link, "https://arxiv.org/abs/2401.12345");
        assert_eq!(e.authors, vec!["Ada Lovelace", "Alan Turing"]);
        // "arXiv:2401.12345v1 Announce Type: new" boilerplate prefix is stripped.
        assert_eq!(e.summary, "We study attention.");
        assert_eq!(e.published, "Mon, 15 Jan 2024 00:00:00 -0500");
        assert_eq!(e.source_id.as_deref(), Some("arxiv:2401.12345"));
        assert_eq!(e.arxiv_id.as_deref(), Some("2401.12345"));
        // Link has no explicit vN suffix -> first appearance, version 1.
        assert_eq!(e.version, Some(1));

        let e = &feed.entries[1];
        assert_eq!(e.summary, "Abstract: CDATA body.");
        // Old-style id: version stripped, category prefix kept.
        assert_eq!(e.source_id.as_deref(), Some("arxiv:math-ph/0309136"));
        assert_eq!(e.version, Some(2));
    }

    #[test]
    fn version_none_for_non_arxiv_entries() {
        let feed = parse_feed(ATOM.as_bytes()).unwrap();
        assert_eq!(feed.entries[0].version, None);
    }

    #[test]
    fn parses_atom_entries() {
        let feed = parse_feed(ATOM.as_bytes()).unwrap();
        assert_eq!(feed.title, "Example Atom Feed");
        assert_eq!(feed.entries.len(), 1);
        let e = &feed.entries[0];
        assert_eq!(e.title, "Non-arXiv Post");
        assert_eq!(e.link, "https://example.com/post/1");
        assert_eq!(e.authors, vec!["Grace Hopper"]);
        assert_eq!(e.summary, "A blog post.");
        assert_eq!(e.published, "2024-02-01T00:00:00Z");
        assert_eq!(e.source_id, None);
        assert_eq!(e.arxiv_id, None);
    }

    #[test]
    fn links_give_the_stored_id_and_version() {
        let found = |link: &str| {
            let e = finalize(FeedEntry {
                link: link.into(),
                ..Default::default()
            });
            e.source_id.zip(e.version)
        };
        for (link, id, version) in [
            ("https://arxiv.org/abs/2401.12345v2", "arxiv:2401.12345", 2),
            (
                "https://arxiv.org/pdf/2401.12345v2.pdf",
                "arxiv:2401.12345",
                2,
            ),
            // Archive name containing 'v' must not be truncated.
            (
                "https://arxiv.org/abs/solv-int/9509007",
                "arxiv:solv-int/9509007",
                1,
            ),
            (
                "https://export.arxiv.org/abs/2401.12345",
                "arxiv:2401.12345",
                1,
            ),
        ] {
            assert_eq!(found(link), Some((id.into(), version)), "{link}");
        }
        for link in [
            "https://example.com/abs/2401.12345",
            "https://arxiv.org/list/cs.LG/recent",
            "not a url",
        ] {
            assert_eq!(found(link), None, "{link}");
        }
    }

    #[test]
    fn decode_latex_accents_covers_common_macros() {
        assert_eq!(decode_latex_accents("R\\^omulo"), "Rômulo");
        assert_eq!(decode_latex_accents("M\\\"oller"), "Möller");
        assert_eq!(decode_latex_accents("Erd\\H{o}s"), "Erdős");
        assert_eq!(decode_latex_accents("Ren\\'e"), "René");
        // Space-terminated control word: the terminator space is swallowed, not printed.
        assert_eq!(decode_latex_accents("S\\o rensen"), "Sørensen");
        assert_eq!(decode_latex_accents("Fran\\c{c}ois"), "François");
        // Space-separated bare accent argument (no braces).
        assert_eq!(decode_latex_accents("Fran\\c cois"), "François");
        // Braced multi-char content isn't a simple accent -- left alone.
        assert_eq!(decode_latex_accents("\\'{ab}"), "\\'{ab}");
        // A non-letter base (braced or bare) isn't a simple accent either.
        assert_eq!(decode_latex_accents("\\'{1}"), "\\'{1}");
        assert_eq!(decode_latex_accents("\\'1"), "\\'1");
        // No backslash -> untouched (and the common case, so it takes the fast path).
        assert_eq!(decode_latex_accents("Ada Lovelace"), "Ada Lovelace");
    }

    #[test]
    fn decode_latex_accents_leaves_real_math_macros_alone() {
        // Letter-named accent commands (c, v, u, r, H, k) must not eat the first
        // letter of a longer macro name with no space/braces to disambiguate.
        assert_eq!(decode_latex_accents("$\\cos x$"), "$\\cos x$");
        assert_eq!(decode_latex_accents("$\\rho$"), "$\\rho$");
        assert_eq!(decode_latex_accents("$\\vec{v}$"), "$\\vec{v}$");
        assert_eq!(decode_latex_accents("$\\kappa$"), "$\\kappa$");
        assert_eq!(decode_latex_accents("$\\check{x}$"), "$\\check{x}$");
        assert_eq!(decode_latex_accents("$\\underline{x}$"), "$\\underline{x}$");
    }

    #[test]
    fn scheme_guard_rejects_non_http() {
        assert!(assert_scheme_http("https://rss.arxiv.org/rss/cs.LG").is_ok());
        assert!(assert_scheme_http("http://example.com/feed").is_ok());
        for bad in ["file:///etc/passwd", "ftp://x/y", "gopher://x", "not a url"] {
            let err = assert_scheme_http(bad).unwrap_err();
            assert_eq!(err.http_status(), 400, "{bad}");
        }
    }

    #[test]
    fn non_public_addrs_rejected() {
        // Classification breadth lives with the shared classifier
        // (`download::is_public_addr_classifies_ssrf_vectors`); this covers
        // the feed guard's reject wiring.
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(reject_non_public(&[ip("93.184.216.34"), ip("2606:2800::1")]).is_ok());
        // One private address among publics is enough to reject.
        let err = reject_non_public(&[ip("93.184.216.34"), ip("127.0.0.1")]).unwrap_err();
        assert!(matches!(err, CoreError::BadRequest(_)), "got {err:?}");
        assert!(err.to_string().contains("private address"));
        // CGNAT comes from the shared classifier, not the old local one.
        assert!(reject_non_public(&[ip("100.64.0.5")]).is_err());
        // Unresolved == unsafe.
        assert!(reject_non_public(&[]).is_err());
    }

    #[tokio::test]
    async fn fetch_follows_redirect_and_parses() {
        let server = MockServer::start().await;
        let final_url = format!("{}/feed.xml", server.uri());
        Mock::given(method("GET"))
            .and(path("/feed"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", final_url.as_str()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/feed.xml"))
            .respond_with(ResponseTemplate::new(200).set_body_string(ARXIV_RSS))
            .mount(&server)
            .await;

        let feed = fetch_feed(&format!("{}/feed", server.uri()), &std::env::temp_dir())
            .await
            .unwrap();
        assert_eq!(feed.entries.len(), 2);
    }

    #[tokio::test]
    async fn fetch_rejects_oversized_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/big"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; MAX_FEED_BYTES + 1]))
            .mount(&server)
            .await;

        let err = fetch_feed(&format!("{}/big", server.uri()), &std::env::temp_dir())
            .await
            .unwrap_err();
        assert_eq!(err.http_status(), 502);
    }

    #[tokio::test]
    async fn fetch_rejects_redirect_loop() {
        let server = MockServer::start().await;
        let loop_url = format!("{}/loop", server.uri());
        Mock::given(method("GET"))
            .and(path("/loop"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", loop_url.as_str()))
            .mount(&server)
            .await;

        let err = fetch_feed(&format!("{}/loop", server.uri()), &std::env::temp_dir())
            .await
            .unwrap_err();
        assert_eq!(err.http_status(), 502);
    }

    #[test]
    fn parses_title_with_nested_markup() {
        const RSS_WITH_MARKUP: &str = include_str!("testdata/feed/rss_with_markup.xml");

        let feed = parse_feed(RSS_WITH_MARKUP.as_bytes()).unwrap();
        assert_eq!(feed.entries.len(), 1);
        // Nested tags ignored; text before and after them accumulates.
        assert_eq!(feed.entries[0].title, "Foo Bar Baz");
    }

    #[test]
    fn parses_feed_with_invalid_char_ref() {
        // An invalid numeric char ref must not abort the parse.
        const RSS_WITH_BAD_REF: &str = include_str!("testdata/feed/rss_with_bad_ref.xml");

        let feed = parse_feed(RSS_WITH_BAD_REF.as_bytes()).unwrap();
        assert_eq!(feed.entries.len(), 1);
        // Invalid ref &#0; is dropped; the spaces around it stay.
        assert_eq!(feed.entries[0].summary, "Before  after");
    }

    #[test]
    fn feed_title_not_corrupted_by_preceding_sibling_elements() {
        // Real Atom feeds (e.g. GitHub's commits.atom) put <id>/<link> before
        // <title>; their text must not leak into the feed title.
        const ATOM_WITH_ID_BEFORE_TITLE: &str =
            include_str!("testdata/feed/atom_with_id_before_title.xml");

        let feed = parse_feed(ATOM_WITH_ID_BEFORE_TITLE.as_bytes()).unwrap();
        assert_eq!(feed.title, "My Feed");
        assert_eq!(feed.entries.len(), 1);
        assert_eq!(feed.entries[0].title, "Entry One");
    }

    #[test]
    fn malformed_entry_is_skipped_and_the_rest_survive() {
        // A stray end tag inside the middle item is a hard quick-xml error; the
        // parser must skip that entry and still return its good siblings.
        const RSS_WITH_BAD_ITEM: &str = include_str!("testdata/feed/rss_with_bad_item.xml");

        let feed = parse_feed(RSS_WITH_BAD_ITEM.as_bytes()).unwrap();
        let titles: Vec<&str> = feed.entries.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, vec!["Good One", "Good Two"]);
        assert_eq!(feed.entries[1].link, "https://example.com/3");
    }

    #[test]
    fn guid_before_link_prefers_explicit_link() {
        // Regression: when <guid isPermaLink> appears before <link>,
        // the explicit <link> should take precedence, not the guid.
        const RSS_GUID_BEFORE_LINK: &str = include_str!("testdata/feed/rss_guid_before_link.xml");

        let feed = parse_feed(RSS_GUID_BEFORE_LINK.as_bytes()).unwrap();
        assert_eq!(feed.entries.len(), 1);
        assert_eq!(feed.entries[0].link, "https://example.com/real-link");
    }
}
