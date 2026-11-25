//! arxiv_downloads — fetch a PDF (mirror first) or the TeX-source tarball's `.tex` text.
//! Plan §5.4. Fetches lean on `arxiv::get` for pacing + the host guard;
//! the tarball goes to a temp dir. Three size ceilings bound upstream cost:
//! `MAX_DOWNLOAD_BYTES` (streamed body), `MAX_DECOMPRESSED_BYTES` (gzip output),
//! `MAX_TEX_BYTES` (TeX kept). Only the first is untested: the host guard
//! keeps a loopback wiremock off the download path.

use std::io::Read;
use std::path::{Component, Path};
use std::time::Duration;

use flate2::read::GzDecoder;
use tar::Archive;

use crate::error::{CoreError, Result};
use crate::sources::{arxiv, download, http, Ctx};

// ---------------------------------------------------------------------------
// URL / filename helpers
// ---------------------------------------------------------------------------

/// Host of the free public arXiv mirror on Google Cloud Storage (`gs://arxiv-dataset`).
const GCS_HOSTS: &[&str] = &["storage.googleapis.com"];
/// Cap the GCS mirror attempt so a mirror that connects but hangs pre-headers
/// (unbounded by the connect timeout) degrades to arXiv inside the proxy budget.
const GCS_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(8);

/// Fetch an arXiv PDF, preferring the free GCS mirror (doesn't count against arXiv's
/// rate limit); on any miss fall back to the arXiv host. Both hops are host-guarded.
pub async fn get_pdf(pdf_url: String) -> Result<reqwest::Response> {
    if let Some(gcs) = gcs_pdf_url(&pdf_url) {
        let get = async { http::ok(http::get_guarded(&gcs, GCS_HOSTS).await?, |_| String::new()) };
        if let Ok(Ok(resp)) = tokio::time::timeout(GCS_ATTEMPT_TIMEOUT, get).await {
            return Ok(resp);
        }
    }
    http::get_guarded(&pdf_url, arxiv::HOSTS).await
}

/// The path segment an arXiv PDF link carries.
pub(crate) const PDF_MARKER: &str = "/pdf/";

/// Map an arXiv `…/pdf/<id>v<n>` URL to its object on the free public GCS
/// mirror (`gs://arxiv-dataset`), so a PDF view skips arXiv's rate limit.
/// `None` unless an arXiv `/pdf/` link with a version (no version-less alias).
pub(crate) fn gcs_pdf_url(pdf_url: &str) -> Option<String> {
    // Only an arXiv-hosted URL may be mapped onto the mirror; otherwise the proxy
    // would fetch an attacker-chosen storage.googleapis.com object.
    http::assert_host_allowed(pdf_url, arxiv::HOSTS).ok()?;
    let after = pdf_url.split_once(PDF_MARKER)?.1;
    let after = after
        .split(['?', '#'])
        .next()
        .unwrap_or(after)
        .trim_matches('/');
    let (archive_path, last) = after.rsplit_once('/').unwrap_or(("", after));
    // Tolerate the canonical `.pdf` suffix on the object id.
    let last = last.strip_suffix(".pdf").unwrap_or(last);
    let vpos = last.rfind('v')?;
    let (base, vdigits) = (&last[..vpos], &last[vpos + 1..]);
    if base.is_empty() || vdigits.is_empty() || !vdigits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (archive, yymm) = match base.split_once('.') {
        // New-style "YYMM.NNNNN": the archive path is literally "arxiv".
        Some((yymm, _)) => ("arxiv", yymm),
        // Old-style "<archive>/NNNNNNN": the archive is a single path segment —
        // reject a multi-segment or `..` path so it can't escape the bucket.
        None => {
            if archive_path.contains('/') || archive_path.contains("..") {
                return None;
            }
            (archive_path, base.get(..4)?)
        }
    };
    if archive.is_empty() || yymm.len() != 4 || !yymm.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "https://storage.googleapis.com/arxiv-dataset/arxiv/{archive}/pdf/{yymm}/{last}.pdf"
    ))
}

/// Safe default filename from a paper id or URL: take the last path segment,
/// replace every char outside `[A-Za-z0-9_.-]` with `_`, append `.<extension>`.
pub fn default_filename(id_or_url: &str, extension: &str) -> String {
    let tail = id_or_url.rsplit('/').next().unwrap_or(id_or_url);
    let safe: String = tail
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.{extension}")
}

// ---------------------------------------------------------------------------
// TeX noise stripping  (regex-free: `regex` is not a dependency, and the
// un-escaped-`%` pattern needs a lookbehind it doesn't support anyway)
// ---------------------------------------------------------------------------

/// Drop a TeX line comment: everything from the first un-escaped `%` to EOL;
/// `\%` (escaped percent) is preserved.
fn strip_line_comment(line: &str) -> &str {
    let b = line.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'%' && (i == 0 || b[i - 1] != b'\\') {
            return &line[..i];
        }
    }
    line
}

/// The boilerplate commands removed wholesale (`\cmd{...}`). The required `{`
/// keeps `bibliography` from eating `\bibliographystyle{...}`.
const TEX_COMMANDS: &[&str] = &[
    "bibliographystyle",
    "documentclass",
    "bibliography",
    "usepackage",
    "include",
    "input",
    "label",
    "cite",
    "ref",
];

/// Remove `\<cmd>{...}` for each command in `TEX_COMMANDS`, the `{...}` running
/// to the first `}`. A `\cmd` not followed by `{` is left untouched.
fn strip_commands(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    'outer: while i < b.len() {
        if b[i] == b'\\' {
            for cmd in TEX_COMMANDS {
                let start = i + 1;
                let end = start + cmd.len();
                if end < b.len() && b[end] == b'{' && &s[start..end] == *cmd {
                    if let Some(rel) = s[end + 1..].find('}') {
                        i = end + 1 + rel + 1; // skip the whole `\cmd{...}`
                        continue 'outer;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Append `text` to `out` with each line's TeX comment removed.
fn push_stripped_lines(out: &mut String, text: &str) {
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(strip_line_comment(line));
    }
}

// ---------------------------------------------------------------------------
// TeX source extraction
// ---------------------------------------------------------------------------

/// PATH-GUARD: skip a tar member whose path is absolute or holds a `..`
/// component. Nothing is written to disk; the guard is defence in depth.
fn member_is_safe(name: &str) -> bool {
    let p = Path::new(name);
    !p.is_absolute()
        && !name.starts_with('/')
        && !p.components().any(|c| matches!(c, Component::ParentDir))
}

/// Ceiling on `.tex` bytes kept for the FTS index — a shrinking allowance
/// counted on bytes actually read, never the archive's own sizes.
const MAX_TEX_BYTES: u64 = 16 * 1024 * 1024;

/// Ceiling on bytes pulled through the gzip decoder for the whole tarball,
/// including non-`.tex` members the tar walk inflates to seek past.
const MAX_DECOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

/// Extract TeX source from a `.tar.gz`: `.tex` members only, root files before
/// nested (stable sort by `/` depth), unsafe paths skipped; noise-stripped
/// concat. Kept members are read whole (bounded by `max_decompressed`) before the
/// sort; `max_tex` caps output. Both ceilings are injected, so the bomb guards can be
/// exercised at kilobyte scale instead of allocating the real 256 MiB.
fn extract_capped(tarpath: &Path, max_decompressed: u64, max_tex: u64) -> Result<String> {
    let file = std::fs::File::open(tarpath)
        .map_err(|e| CoreError::Internal(format!("open {tarpath:?}: {e}")))?;
    let mut archive = Archive::new(GzDecoder::new(file).take(max_decompressed));

    let mut tex: Vec<(String, Vec<u8>)> = Vec::new();
    let entries = archive
        .entries()
        .map_err(|e| CoreError::Internal(format!("read tar: {e}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| CoreError::Internal(format!("tar entry: {e}")))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry
            .path()
            .map_err(|e| CoreError::Internal(format!("tar path: {e}")))?
            .to_string_lossy()
            .into_owned();
        if !name.ends_with(".tex") || !member_is_safe(&name) {
            continue;
        }
        let mut bytes = Vec::new();
        // Bounded only by the archive-level `MAX_DECOMPRESSED_BYTES` cap; the
        // MAX_TEX_BYTES budget is applied below, after the root-first sort.
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| CoreError::Internal(format!("read member {name:?}: {e}")))?;
        tex.push((name, bytes));
    }

    if tex.is_empty() {
        return Ok(String::new());
    }
    tex.sort_by_key(|(name, _)| name.matches('/').count()); // stable: root first

    // Comment-strip each member straight into one pre-sized buffer, separators
    // inline, instead of per-member strings + a joined copy + a stripped rejoin:
    // this path runs to MAX_TEX_BYTES, so each copy avoided is up to 16 MiB.
    let total: u64 = tex.iter().map(|(_, b)| b.len() as u64).sum();
    let mut clean = String::with_capacity(total.min(max_tex) as usize + 2 * tex.len());
    let mut remaining = max_tex;
    let mut first = true;
    for (_, bytes) in &tex {
        if remaining == 0 {
            break;
        }
        let take = (bytes.len() as u64).min(remaining) as usize;
        remaining -= take as u64;
        if !first {
            clean.push_str("\n\n");
        }
        first = false;
        push_stripped_lines(&mut clean, &String::from_utf8_lossy(&bytes[..take]));
    }
    Ok(strip_commands(&clean))
}

// ---------------------------------------------------------------------------
// PDF / source download  (async, streamed)
// ---------------------------------------------------------------------------

/// Ceiling on a streamed download, counted on bytes actually written (never
/// trusting `Content-Length`) so a hostile response can't fill the disk.
const MAX_DOWNLOAD_BYTES: u64 = download::MAX_PDF_BYTES;

/// Fetch a paper's arXiv TeX source and return the extracted, noise-stripped
/// text; the tarball lives in a temp dir deleted before return. An empty string
/// means no usable `.tex` (a PDF-only submission): no full text, not an error.
pub async fn fetch_source_text(cx: Ctx, pdf_url: String) -> Result<String> {
    let scratch = tempfile::tempdir()
        .map_err(|e| CoreError::Internal(format!("create temp dir for TeX source: {e}")))?;
    // The TeX tarball is the PDF's `/src/` sibling.
    let url = pdf_url.replace(PDF_MARKER, "/src/");
    let resp = http::ok(arxiv::get(&url, &cx.data_dir).await?, |r| {
        format!("GET {url:?} -> HTTP {}", r.status().as_u16())
    })?;
    let over = CoreError::Upstream(format!(
        "{url:?} exceeds the {MAX_DOWNLOAD_BYTES} byte download limit"
    ));
    let tarball = scratch.path().join(default_filename(&pdf_url, "tar.gz"));
    let reading = format!("stream {url:?}");
    http::save_body(resp, &tarball, MAX_DOWNLOAD_BYTES, over, &reading).await?;
    // Gunzip + tar walk is CPU-bound and can inflate to MAX_DECOMPRESSED_BYTES,
    // so keep it off the async worker; `scratch` is moved in and drops here.
    tokio::task::spawn_blocking(move || {
        let text = extract_capped(&tarball, MAX_DECOMPRESSED_BYTES, MAX_TEX_BYTES);
        drop(scratch);
        text.unwrap_or_default()
    })
    .await
    .map_err(|e| CoreError::Internal(format!("extract TeX source: {e}")))
}

// ---------------------------------------------------------------------------
// Tests — parsers + FS helpers on synthetic fixtures (no network).
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::path::PathBuf;

    fn make_tarball(files: &[(&str, &str)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let enc = GzEncoder::new(&mut bytes, Compression::default());
            let mut builder = tar::Builder::new(enc);
            for (name, content) in files {
                let data = content.as_bytes();
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(0o644);
                builder.append_data(&mut header, name, data).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
        }
        bytes
    }

    fn write_tarball(dir: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, make_tarball(files)).unwrap();
        p
    }

    // -- default_filename ---------------------------------------------------

    #[test]
    fn default_filename_stem_and_extension() {
        assert_eq!(
            default_filename("http://arxiv.org/abs/2204.12985v4", "pdf"),
            "2204.12985v4.pdf"
        );
        assert!(default_filename("x/2204.12985v4", "tar.gz").ends_with(".tar.gz"));
    }

    #[test]
    fn default_filename_sanitizes_unsafe_chars() {
        let out = default_filename("http://arxiv.org/abs/bad id:here", "pdf");
        assert!(!out.contains(' '));
        assert!(!out.contains(':'));
        assert_eq!(out, "bad_id_here.pdf");
    }

    #[test]
    fn gcs_pdf_url_maps_new_and_old_style() {
        assert_eq!(
            gcs_pdf_url("http://arxiv.org/pdf/2204.12985v4").as_deref(),
            Some("https://storage.googleapis.com/arxiv-dataset/arxiv/arxiv/pdf/2204/2204.12985v4.pdf")
        );
        assert_eq!(
            gcs_pdf_url("https://arxiv.org/pdf/hep-th/9901001v1").as_deref(),
            Some(
                "https://storage.googleapis.com/arxiv-dataset/arxiv/hep-th/pdf/9901/9901001v1.pdf"
            )
        );
        // Canonical `.pdf`-suffixed form maps to the same object.
        assert_eq!(
            gcs_pdf_url("https://arxiv.org/pdf/2204.12985v4.pdf").as_deref(),
            Some("https://storage.googleapis.com/arxiv-dataset/arxiv/arxiv/pdf/2204/2204.12985v4.pdf")
        );
        // No explicit version -> unmappable -> the caller uses the arXiv host.
        assert_eq!(gcs_pdf_url("http://arxiv.org/pdf/2204.12985"), None);
        // Non-arXiv host must NOT be mapped onto the mirror (SSRF host guard).
        assert_eq!(gcs_pdf_url("https://evil.com/pdf/9901001v1"), None);
        // A traversing path can't escape the arxiv-dataset bucket.
        assert_eq!(
            gcs_pdf_url("https://arxiv.org/pdf/a/../../x/9901001v1"),
            None
        );
        // Not an arXiv /pdf/ link.
        assert_eq!(gcs_pdf_url("https://example.com/foo.pdf"), None);
    }

    fn extract_source(tarpath: &Path) -> String {
        extract_capped(tarpath, MAX_DECOMPRESSED_BYTES, MAX_TEX_BYTES).unwrap_or_default()
    }

    // -- what extract_source strips -----------------------------------------

    fn strip(text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        extract_source(&write_tarball(dir.path(), "x.tar.gz", &[("x.tex", text)]))
    }

    /// A link with no host is refused by name, before any request.
    #[tokio::test]
    async fn source_text_is_asked_for_at_src() {
        let dir = tempfile::tempdir().unwrap();
        let cx = Ctx {
            data_dir: dir.path().to_path_buf(),
            mailto: None,
        };
        let refused = fetch_source_text(cx, "/pdf/2204.12985v4".into()).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains(r#""/src/2204.12985v4""#), "{refused}");
    }

    #[test]
    fn strips_comment_keeps_next_line() {
        let out = strip("some text % this is a comment\nnext line");
        assert!(!out.contains("this is a comment"));
        assert!(out.contains("next line"));
    }

    #[test]
    fn preserves_escaped_percent() {
        assert!(strip(r"50\% of the time").contains(r"50\%"));
    }

    #[test]
    fn removes_boilerplate_commands() {
        assert!(!strip(r"\usepackage{amsmath} some text").contains(r"\usepackage"));
        assert!(strip(r"\usepackage{amsmath} some text").contains("some text"));
        assert!(!strip(r"\documentclass{article} rest").contains(r"\documentclass"));
        assert!(!strip(r"See \cite{smith2020} for details.").contains(r"\cite"));
        assert!(!strip(r"\label{fig:main} caption").contains(r"\label"));
        assert!(!strip(r"Figure \ref{fig:main} shows").contains(r"\ref"));
        assert!(!strip(r"\input{sections/intro} rest").contains(r"\input"));
        assert!(!strip(r"\include{appendix} content").contains(r"\include"));
        let bib = strip(r"\bibliographystyle{plain}\bibliography{refs}");
        assert!(!bib.contains(r"\bibliographystyle"));
        assert!(!bib.contains(r"\bibliography"));
    }

    #[test]
    fn keeps_surrounding_prose() {
        let out = strip(r"See \cite{smith2020} for details.");
        assert!(out.contains("See"));
        assert!(out.contains("for details."));
        let prose = "This is a normal paragraph about deep learning.";
        assert_eq!(strip(prose), prose);
    }

    // -- member_is_safe (PATH-GUARD) ---------------------------------------

    #[test]
    fn path_guard_rejects_escapes_accepts_normal() {
        assert!(!member_is_safe("../malicious.tex"));
        assert!(!member_is_safe("/etc/evil.tex"));
        assert!(!member_is_safe("a/../../etc/x.tex"));
        assert!(member_is_safe("main.tex"));
        assert!(member_is_safe("subdir/section.tex"));
    }

    // -- extract_source -----------------------------------------------------

    #[test]
    fn extract_returns_tex_content() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_tarball(
            dir.path(),
            "src.tar.gz",
            &[("main.tex", "Hello world in TeX.")],
        );
        assert!(extract_source(&p).contains("Hello world in TeX."));
    }

    #[test]
    fn extract_strips_comments() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_tarball(
            dir.path(),
            "src.tar.gz",
            &[("main.tex", "content % inline comment\nnext line")],
        );
        let out = extract_source(&p);
        assert!(!out.contains("inline comment"));
        assert!(out.contains("next line"));
    }

    #[test]
    fn extract_root_before_nested_and_concatenates() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_tarball(
            dir.path(),
            "src.tar.gz",
            &[("subdir/section.tex", "NESTED"), ("main.tex", "ROOT")],
        );
        let out = extract_source(&p);
        assert_eq!(out, "ROOT\n\nNESTED");
    }

    #[test]
    fn extract_member_boundary_comment_does_not_eat_next_member() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_tarball(
            dir.path(),
            "src.tar.gz",
            &[("main.tex", "ROOT % trailing"), ("z.tex", "NEXT")],
        );
        assert_eq!(extract_source(&p), "ROOT \n\nNEXT");
    }

    #[test]
    fn extract_empty_when_no_tex() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_tarball(dir.path(), "src.tar.gz", &[("readme.txt", "no tex here")]);
        assert_eq!(extract_source(&p), "");
    }

    // Both ceilings are exercised through `extract_capped` at kilobyte scale.

    #[test]
    fn extract_stops_at_the_tex_byte_cap() {
        // Two members, each already at the cap: the allowance carries across
        // members rather than resetting per member.
        let dir = tempfile::tempdir().unwrap();
        let big = "a".repeat(4096);
        let p = write_tarball(
            dir.path(),
            "big.tar.gz",
            &[("main.tex", &big), ("more.tex", &big)],
        );
        let out = extract_capped(&p, 1 << 20, 4096).unwrap();
        assert!(
            out.len() <= 4096,
            "extracted {} bytes, cap is 4096",
            out.len()
        );
        // Truncated, not discarded.
        assert!(!out.is_empty());
    }

    #[test]
    fn extract_bounds_decompressed_bytes_against_zip_bomb() {
        // A member that inflates well past the decompression allowance, and a
        // non-.tex member ahead of it — the tar crate inflates skipped members to
        // seek past them, so the guard has to sit on the shared reader.
        let dir = tempfile::tempdir().unwrap();
        let huge = "a".repeat(4 * 1024 * 1024);
        let p = write_tarball(
            dir.path(),
            "bomb.tar.gz",
            &[("padding.bin", &huge), ("main.tex", &huge)],
        );
        // Compresses to a few KB, so the cap — not the file size — is what binds.
        assert!(std::fs::metadata(&p).unwrap().len() < 64 * 1024);
        // The reader runs dry mid-skip, so the tar walk aborts instead of
        // inflating the member: the allowance, not the archive, decides.
        let err = extract_capped(&p, 64 * 1024, 4 * 1024 * 1024).unwrap_err();
        assert!(
            err.to_string().contains("tar entry"),
            "expected the capped reader to cut the tar walk short, got {err}"
        );
    }

    #[test]
    fn extract_empty_for_corrupt_tar() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("bad.tar.gz");
        std::fs::write(&p, b"this is not a tarball").unwrap();
        assert_eq!(extract_source(&p), "");
    }
}
