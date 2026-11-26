//! http — shared async client, host-allowlist + redirect guard, per-host pacing. Plan §5.4.

use std::collections::BTreeMap;
use std::future::{ready, Ready};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use percent_encoding::percent_decode_str;
use reqwest::header::LOCATION;
use reqwest::Url;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::error::{CoreError, Result};
use crate::models::parse_time;
use crate::sources::{self, Ctx, HostPolicy, SourceName};

/// Retries on a failed [`source_get`].
const NUM_RETRIES: usize = 1;
/// Redirect-follow ceiling for the guarded GET.
const MAX_REDIRECTS: usize = 10;

pub(crate) const USER_AGENT: &str = concat!(
    "linXiv/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/linxiv-dev/linXiv)"
);

/// UA for a source's hosts unless its policy names another; names no project.
pub(crate) const GENERIC_USER_AGENT: &str = "paper-client/1.0";

/// Base UA for the polite pools (they key off a mailto).
const POLITE_USER_AGENT: &str = "linXiv/1.0";

/// Polite-pool UA: `linXiv/1.0 (mailto:<addr>)`, or the bare UA when no address.
/// The mailto is user-editable, so it is reduced to visible ASCII: CR/LF would
/// inject headers, and non-ASCII fails `HeaderValue`, silently poisoning every
/// request to that pool.
pub(crate) fn polite_user_agent(mailto: &str) -> String {
    let addr: String = mailto
        .chars()
        .filter(|&c| (' '..='~').contains(&c))
        .collect();
    let addr = addr.trim();
    if addr.is_empty() {
        POLITE_USER_AGENT.to_string()
    } else {
        format!("{POLITE_USER_AGENT} (mailto:{addr})")
    }
}

/// UA for a hop to a source's host: the contact address in the polite-pool shape,
/// else the policy's own. `None` when the caller sent a User-Agent (reqwest
/// appends, so a second one would duplicate the header).
fn source_ua(mailto: &str, own: &str, headers: &[(&str, &str)]) -> Option<String> {
    let caller_has_ua = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"));
    if caller_has_ua {
        None
    } else if mailto.trim().is_empty() {
        Some(own.to_string())
    } else {
        Some(polite_user_agent(mailto))
    }
}

/// Shared async client (UA + timeouts), cheap to clone. Redirects are disabled at the
/// client level: `get_guarded` follows them by hand, re-checking the allowlist per hop.
pub fn client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .connect_timeout(Duration::from_secs(10))
                // Per-read, not total: a slow-but-steady large PDF stream must not be killed.
                .read_timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                // Each test has its own runtime: a kept connection may outlive the one it runs on.
                .pool_max_idle_per_host(if cfg!(test) { 0 } else { usize::MAX })
                .build()
                .expect("reqwest client build")
        })
        .clone()
}

pub(crate) fn parse_url(url: &str) -> Result<Url> {
    Url::parse(url).map_err(|e| CoreError::BadRequest(format!("invalid url {url:?}: {e}")))
}

/// An http or https URL: the only schemes fetched or recognized.
pub(crate) fn is_web(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// Allow a host iff it equals an entry or is a `.<entry>` subdomain of one.
pub fn assert_host_allowed(url: &str, allow: &[&str]) -> Result<()> {
    let parsed = parse_url(url)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| CoreError::BadRequest(format!("url has no host: {url:?}")))?;
    let ok = allow
        .iter()
        .any(|a| host == *a || host.ends_with(&format!(".{a}")));
    if ok {
        Ok(())
    } else {
        Err(CoreError::BadRequest(format!(
            "host {host:?} is not in the allowlist {allow:?}"
        )))
    }
}

/// GET with the allowlist enforced on the initial URL and every redirect hop —
/// a hostile redirect is rejected BEFORE the next request is sent. Non-3xx
/// responses (including 429) are returned as-is.
pub async fn get_guarded(url: &str, allow: &[&str]) -> Result<reqwest::Response> {
    get_checked(url, &[], at(allow), None).await
}

/// A check that a hop's host is one of `allow`.
fn at<'a>(allow: &'a [&'a str]) -> impl Fn(String) -> Ready<Result<()>> + 'a {
    move |url: String| ready(assert_host_allowed(&url, allow))
}

/// Shared redirect-follow GET: `check` guards the initial URL and every hop
/// before the request is sent. `pace = Some(data_dir)` makes hops to a source's
/// hosts follow its [`HostPolicy`]: they wait out cool-down and spacing and fail
/// fast while blocked; a 429 or 403 there is recorded and returned as its typed
/// error. Other hops return non-3xx as-is.
pub(crate) async fn get_checked<F, Fut>(
    url: &str,
    headers: &[(&str, &str)],
    check: F,
    pace: Option<&Path>,
) -> Result<reqwest::Response>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let client = client();
    let mut current = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        check(current.clone()).await?;
        let policy = sources::host_policy(&current);
        let paced = policy.zip(pace);
        if let Some(((source, policy), dir)) = paced {
            if let Some(block) = &policy.blocked {
                let file = stamp(dir, source.name, UA_BLOCK);
                if stamp_remaining(&file, block.wait, Utc::now()).is_some() {
                    return Err(CoreError::SourceBlocked(block.message.into()));
                }
            }
            let file = stamp(dir, source.name, RATELIMIT);
            if let Some(w) = stamp_remaining(&file, COOLDOWN, Utc::now()) {
                tokio::time::sleep(w).await;
            }
            enforce_spacing(source, policy.spacing, dir).await;
        }
        let mut req = client.get(&current);
        if let Some((source, policy)) = policy {
            let mailto = source.mailto_key.map(crate::config::mailto_setting);
            let mailto = mailto.unwrap_or_default();
            if let Some(ua) = source_ua(&mailto, policy.user_agent, headers) {
                req = req.header("User-Agent", ua);
            }
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| CoreError::Upstream(format!("GET {current:?} failed: {e}")))?;
        if let Some((own @ (source, policy), dir)) = paced {
            if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(paced_ratelimit(own, dir, resp).await);
            }
            if resp.status() == reqwest::StatusCode::FORBIDDEN {
                if let Some(block) = &policy.blocked {
                    record(&stamp(dir, source.name, UA_BLOCK));
                    return Err(CoreError::SourceBlocked(block.message.into()));
                }
            }
        }
        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    CoreError::Upstream(format!("redirect from {current:?} without Location"))
                })?;
            // Resolve relative Locations against the URL we just fetched.
            let next = Url::parse(&current)
                .and_then(|base| base.join(loc))
                .map_err(|e| CoreError::Upstream(format!("bad redirect target {loc:?}: {e}")))?;
            current = next.into();
            continue;
        }
        return Ok(resp);
    }
    Err(CoreError::Upstream(format!(
        "too many redirects (>{MAX_REDIRECTS}) starting at {url:?}"
    )))
}

/// Consume a paced 429: record the cool-down under `data_dir`, then read at most
/// 1 KiB of the body for the policy's wording (an arbitrarily large body must
/// not be buffered just to build an error string).
async fn paced_ratelimit(
    (source, policy): (SourceName, &HostPolicy),
    data_dir: &Path,
    mut resp: reqwest::Response,
) -> CoreError {
    record(&stamp(data_dir, source.name, RATELIMIT));
    let mut buf = Vec::new();
    while buf.len() < 1024 {
        match resp.chunk().await {
            Ok(Some(c)) => buf.extend_from_slice(&c),
            _ => break,
        }
    }
    buf.truncate(1024);
    CoreError::SourceRateLimited((policy.rate_limited)(
        &source,
        &String::from_utf8_lossy(&buf),
    ))
}

/// Decode `%XX` escapes (and nothing else: `encodeURIComponent` never emits `+` for
/// space).
pub fn pct_decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// Replace a URL's host, preserving scheme/path/query.
fn substitute_domain(url: &str, domain: &str) -> Result<String> {
    let mut parsed = parse_url(url)?;
    parsed
        .set_host(Some(domain))
        .map_err(|e| CoreError::BadRequest(format!("cannot set host {domain:?}: {e}")))?;
    Ok(parsed.into())
}

/// Remaining wait if the rfc3339 stamp in `file` was written within `wait` of
/// `now`; `None` otherwise (including unreadable/garbage stamps). Pure for tests.
fn stamp_remaining(file: &Path, wait: Duration, now: DateTime<Utc>) -> Option<Duration> {
    let contents = std::fs::read_to_string(file).ok()?;
    let last = parse_time(contents.trim()).ok()?;
    let elapsed = now.signed_duration_since(last).to_std().ok()?;
    wait.checked_sub(elapsed)
}

/// How long a 429 holds a source's requests back.
pub(super) const COOLDOWN: Duration = Duration::from_secs(60);

/// Stamp of a source's last 429.
const RATELIMIT: &str = "ratelimit";
/// Stamp of its last 403 that blocked the client.
const UA_BLOCK: &str = "ua_block";
/// Stamp of the last request any process sent it.
const LAST_REQUEST: &str = "last_request";

/// A source's stamp file under `data_dir`, e.g. `.arxiv_ratelimit`.
fn stamp(data_dir: &Path, source: &str, what: &str) -> PathBuf {
    data_dir.join(format!(".{source}_{what}"))
}

/// Write "now" to a stamp so other processes see it. Best-effort: an unwritable
/// stamp degrades to per-process behaviour and never masks the request's outcome.
fn record(file: &Path) {
    let dir = file.parent().unwrap_or(Path::new("."));
    let _ =
        std::fs::create_dir_all(dir).and_then(|_| std::fs::write(file, Utc::now().to_rfc3339()));
}

/// Block until `spacing` has elapsed since the source's previous GET.
/// Callers claim their slot while still holding the lock, so concurrent callers
/// queue one spacing apart instead of firing together. The `last_request` stamp
/// under `data_dir` adds a cross-process floor on top: the app, CLI, and MCP
/// server divide the budget instead of multiplying it.
async fn enforce_spacing(source: SourceName, spacing: Duration, data_dir: &Path) {
    static NEXT: Mutex<BTreeMap<&str, Instant>> = Mutex::new(BTreeMap::new());
    let name = source.name;
    let now = Instant::now();
    let slot = claim_slot(&mut NEXT.lock().unwrap(), name, spacing, now);
    if let Some(w) = slot.checked_duration_since(now) {
        tokio::time::sleep(w).await;
    }
    // ponytail: read-then-send race — two processes can both see the window as
    // clear and fire together once; advisory file lock (flock) if it ever matters.
    let last = stamp(data_dir, name, LAST_REQUEST);
    if let Some(w) = stamp_remaining(&last, spacing, Utc::now()) {
        tokio::time::sleep(w).await;
    }
    record(&last);
}

/// Take `source`'s next free slot and reserve the one after it. Pure (state +
/// clock injected) so the queueing is testable without sleeping.
fn claim_slot(
    next: &mut BTreeMap<&'static str, Instant>,
    source: &'static str,
    spacing: Duration,
    now: Instant,
) -> Instant {
    let slot = next
        .get(source)
        .copied()
        .filter(|&t| t > now)
        .unwrap_or(now);
    next.insert(source, slot + spacing);
    slot
}

/// A request `#[derive(GET)]` declares, and what its reply reads into.
pub trait ApiCommand {
    type Reply: DeserializeOwned;
    fn method(&self) -> &'static str;
    fn url(&self) -> String;
    fn headers(&self) -> Vec<(&'static str, String)>;
    fn body(&self) -> Option<String>;
}

#[cfg(test)]
thread_local! {
    static MOCK: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// This thread's declared requests go to `base` instead of their own host.
#[cfg(test)]
pub(crate) fn mock(base: &str) {
    MOCK.with(|m| *m.borrow_mut() = Some(base.to_string()));
}

/// Send a declared request: to its own host only, by the policy that covers it if
/// any, else with the polite pool's UA if the source takes a contact address.
pub(crate) async fn send(cmd: &impl ApiCommand, cx: &Ctx) -> Result<reqwest::Response> {
    debug_assert_eq!(cmd.method(), "GET");
    let url = cmd.url();
    let parsed = parse_url(&url)?;
    #[cfg(test)]
    let (url, parsed) = match MOCK.with(|m| m.borrow().clone()) {
        Some(base) => {
            let url = url.replacen(&parsed.origin().ascii_serialization(), &base, 1);
            (url.clone(), Url::parse(&url).unwrap())
        }
        None => (url, parsed),
    };
    let policy = sources::host_policy(&url);
    let mut headers = cmd.headers();
    if let (None, Some(mailto)) = (&policy, &cx.mailto) {
        headers.push(("User-Agent", polite_user_agent(mailto)));
    }
    let headers: Vec<_> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    match policy {
        Some((_, policy)) => source_get(policy, &url, &headers, &cx.data_dir).await,
        None => {
            let own = [parsed.host_str().unwrap_or_default()];
            get_checked(&url, &headers, at(&own), None).await
        }
    }
}

/// `send`, then its reply; `what` names the call in an error.
pub(crate) async fn fetch<C: ApiCommand>(cmd: &C, cx: &Ctx, what: &str) -> Result<C::Reply> {
    reply(send(cmd, cx).await?, what).await
}

/// `fetch`; a 404 is `None`.
pub(crate) async fn find<C: ApiCommand>(cmd: &C, cx: &Ctx, what: &str) -> Result<Option<C::Reply>> {
    let resp = send(cmd, cx).await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    reply(resp, what).await.map(Some)
}

/// The reply a response holds; any status but a success is an error.
pub(crate) async fn reply<T: DeserializeOwned>(resp: reqwest::Response, what: &str) -> Result<T> {
    decode(&body(resp, what).await?).map_err(|e| CoreError::Upstream(format!("{what} failed: {e}")))
}

/// A JSON body, over a `Value` so that the last of a repeated key wins.
pub(crate) fn decode<T: DeserializeOwned>(body: &[u8]) -> serde_json::Result<T> {
    T::deserialize(serde_json::from_slice::<Value>(body)?)
}

/// The body of a response; any status but a success is an error.
pub(crate) async fn body(resp: reqwest::Response, what: &str) -> Result<Vec<u8>> {
    let resp = ok(resp, |r| {
        format!("{what} failed: HTTP {}", r.status().as_u16())
    })?;
    let body = resp.bytes().await;
    let body = body.map_err(|e| CoreError::Upstream(format!("{what} failed: {e}")))?;
    Ok(body.into())
}

/// The response; any status but a success is an error, which `failed` words.
pub(crate) fn ok(
    resp: reqwest::Response,
    failed: impl FnOnce(&reqwest::Response) -> String,
) -> Result<reqwest::Response> {
    match resp.status().is_success() {
        true => Ok(resp),
        false => Err(CoreError::Upstream(failed(&resp))),
    }
}

/// [`ok`], its error `"{what}: HTTP {status}"`.
pub(crate) fn ok_as(resp: reqwest::Response, what: &str) -> Result<reqwest::Response> {
    ok(resp, |r| format!("{what}: HTTP {}", r.status()))
}

/// Deletes the file, if it is still there.
struct Discard(PathBuf);

impl Drop for Discard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `copy_body` to a file that is at `dest` only once it is whole.
pub(crate) async fn save_body(
    resp: reqwest::Response,
    dest: &Path,
    max: u64,
    over: CoreError,
    reading: &str,
) -> Result<()> {
    let failed = |e| CoreError::Internal(format!("save to {dest:?} failed: {e}"));
    let tmp = Discard(dest.with_file_name(format!(".{}.part", uuid::Uuid::new_v4())));
    let mut file = tokio::fs::File::create(&tmp.0).await.map_err(failed)?;
    copy_body(resp, &mut file, max, over, reading).await?;
    drop(file); // an open file can't be renamed on Windows
    tokio::fs::rename(&tmp.0, dest).await.map_err(failed)
}

/// [`copy_body`] into memory.
pub(crate) async fn read_capped(
    resp: reqwest::Response,
    max: u64,
    over: CoreError,
    reading: &str,
) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    copy_body(resp, &mut body, max, over, reading).await?;
    Ok(body)
}

/// Stream a body into `out`; past `max` bytes it is the error `over`. The length it
/// declares may lie. `reading` names the reads in an error.
pub(crate) async fn copy_body(
    mut resp: reqwest::Response,
    out: &mut (impl AsyncWrite + Unpin),
    max: u64,
    over: CoreError,
    reading: &str,
) -> Result<()> {
    let write_failed = |e| CoreError::Internal(format!("write failed: {e}"));
    if resp.content_length().is_some_and(|n| n > max) {
        return Err(over);
    }
    let mut total = 0;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CoreError::Upstream(format!("{reading}: {e}")))?
    {
        total += chunk.len() as u64;
        if total > max {
            return Err(over);
        }
        out.write_all(&chunk).await.map_err(write_failed)?;
    }
    out.flush().await.map_err(write_failed)
}

/// GET at a source's own hosts, through its mirror if it has one, then the paced
/// `get_checked` (redirect hops pace too). Transport errors are retried; the
/// typed 429/403 outcomes are not.
pub async fn source_get(
    policy: &HostPolicy,
    url: &str,
    headers: &[(&str, &str)],
    data_dir: &Path,
) -> Result<reqwest::Response> {
    let target = match policy.mirror {
        Some(host) => substitute_domain(url, host)?,
        None => url.to_string(),
    };
    // Stored metadata may still carry http:// links; going https directly
    // saves a paced redirect hop per request.
    let target = match target.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => target,
    };

    let mut retries = NUM_RETRIES;
    loop {
        match get_checked(&target, headers, at(policy.hosts), Some(data_dir)).await {
            done @ (Ok(_) | Err(CoreError::SourceBlocked(_) | CoreError::SourceRateLimited(_))) => {
                return done
            }
            Err(_) if retries > 0 => retries -= 1,
            failed => return failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn polite_ua_carries_mailto_and_strips_crlf() {
        assert_eq!(polite_user_agent(""), "linXiv/1.0");
        assert_eq!(polite_user_agent("me@x.io"), "linXiv/1.0 (mailto:me@x.io)");
        // CR/LF stripped so a tainted address can't inject a header break.
        assert_eq!(
            polite_user_agent("me@x.io\r\nX-Evil: 1"),
            "linXiv/1.0 (mailto:me@x.ioX-Evil: 1)"
        );
    }

    /// Every UA this builds must survive `HeaderValue`, or the RequestBuilder is
    /// poisoned and all requests to that pool fail silently.
    #[test]
    fn polite_ua_is_always_a_valid_header_value() {
        for raw in [
            "",
            "me@x.io",
            "me@x.io\r\nX-Evil: 1",
            "me@uni.es\u{00A0}", // trailing NBSP: the copy-paste-off-a-webpage case
            "jos\u{00E9}@uni.es", // accented address
            "a\u{0007}b@x.io",   // control char
            "\u{00A0}\u{00A0}",  // nothing but non-ASCII -> must fall back to bare
            "  me@x.io  ",
        ] {
            let ua = polite_user_agent(raw);
            assert!(
                reqwest::header::HeaderValue::try_from(&ua).is_ok(),
                "UA from {raw:?} is not a valid header value: {ua:?}"
            );
        }
        // The common paste artifact keeps the address rather than losing the pool.
        assert_eq!(
            polite_user_agent("me@uni.es\u{00A0}"),
            "linXiv/1.0 (mailto:me@uni.es)"
        );
        assert_eq!(
            polite_user_agent("  me@x.io  "),
            "linXiv/1.0 (mailto:me@x.io)"
        );
        // Nothing usable left -> bare UA, not a mangled empty mailto.
        assert_eq!(polite_user_agent("\u{00A0}\u{00A0}"), "linXiv/1.0");
    }

    #[test]
    fn source_ua_prefers_the_mailto_and_yields_to_a_caller_ua() {
        assert_eq!(
            source_ua("me@x.io", "own", &[]).as_deref(),
            Some("linXiv/1.0 (mailto:me@x.io)")
        );
        // Unset (or whitespace) mailto: the policy's own UA.
        assert_eq!(source_ua("", "own", &[]).as_deref(), Some("own"));
        assert_eq!(source_ua("  ", "own", &[]).as_deref(), Some("own"));
        // A caller-supplied UA wins: never send a duplicated header.
        assert_eq!(
            source_ua("me@x.io", "own", &[("user-agent", "custom")]),
            None
        );
        assert_eq!(
            source_ua("me@x.io", "own", &[("User-Agent", "custom")]),
            None
        );
    }

    #[test]
    fn host_allow_exact_and_subdomain() {
        assert!(assert_host_allowed("https://arxiv.org/abs/1", arxiv().1.hosts).is_ok());
        assert!(assert_host_allowed("https://export.arxiv.org/x", arxiv().1.hosts).is_ok());
        // ".suffix" subdomain of an allowed host.
        assert!(assert_host_allowed("https://foo.arxiv.org/x", arxiv().1.hosts).is_ok());
    }

    #[test]
    fn host_allow_rejects_spoofs() {
        // Suffix-without-dot and lookalikes must NOT match (the classic allowlist bug).
        assert!(assert_host_allowed("https://notarxiv.org/x", arxiv().1.hosts).is_err());
        assert!(assert_host_allowed("https://evilarxiv.org/x", arxiv().1.hosts).is_err());
        // Allowed host as a left-label of an attacker domain.
        assert!(assert_host_allowed("https://arxiv.org.evil.com/x", arxiv().1.hosts).is_err());
        assert!(assert_host_allowed("not a url", arxiv().1.hosts).is_err());
    }

    fn arxiv() -> (SourceName, &'static HostPolicy) {
        let found = sources::host_policy("https://arxiv.org/");
        found.expect("arXiv declares a policy")
    }

    #[test]
    fn policies_are_found_by_host() {
        for url in [
            "https://arxiv.org/abs/1",
            "https://rss.arxiv.org/rss/cs.LG",
            "http://export.arxiv.org/api/query",
            "https://ar5iv.labs.arxiv.org/html/1",
        ] {
            let name = sources::host_policy(url).map(|(s, _)| s.name);
            assert_eq!(name, Some("arxiv"), "{url}");
        }
        for url in [
            "https://notarxiv.org/feed",
            "https://arxiv.org.evil.com/x",
            "https://example.com/rss",
            "not a url",
        ] {
            assert!(sources::host_policy(url).is_none(), "{url}");
        }
    }

    #[test]
    fn substitute_domain_keeps_scheme_path_query() {
        let out = substitute_domain("https://arxiv.org/pdf/2204.12985v4?v=2", "export.arxiv.org")
            .unwrap();
        assert_eq!(out, "https://export.arxiv.org/pdf/2204.12985v4?v=2");
    }

    #[test]
    fn concurrent_claims_queue_instead_of_converging() {
        // Three callers arriving at the same instant — the shape a background
        // worker fetching alongside a user action produces.
        let spacing = Duration::from_secs(7);
        let mut next = BTreeMap::new();
        let now = Instant::now();
        let slots: Vec<Instant> = (0..3)
            .map(|_| claim_slot(&mut next, "a", spacing, now))
            .collect();
        assert_eq!(slots[0], now);
        assert_eq!(slots[1], now + spacing);
        assert_eq!(slots[2], now + spacing * 2);

        // Another source has a queue of its own.
        assert_eq!(claim_slot(&mut next, "b", spacing, now), now);

        // A caller arriving after the queue has drained waits for nobody.
        let later = now + spacing * 5;
        assert_eq!(claim_slot(&mut next, "a", spacing, later), later);
    }

    #[test]
    fn stamp_recorded_then_elapses() {
        let dir = tempfile::tempdir().unwrap();
        let file = stamp(dir.path(), "arxiv", RATELIMIT);
        assert_eq!(file, dir.path().join(".arxiv_ratelimit"));
        let wait = Duration::from_secs(60);
        // No file yet → nothing to wait for.
        assert!(stamp_remaining(&file, wait, Utc::now()).is_none());

        record(&file);
        let now = Utc::now();
        // Just recorded → ~60s remaining (allow a little slack for test wall-time).
        let remaining = stamp_remaining(&file, wait, now).expect("fresh stamp present");
        assert!(
            remaining > Duration::from_secs(55) && remaining <= wait,
            "remaining was {remaining:?}"
        );
        // A clock 61s later → the wait has elapsed.
        assert!(stamp_remaining(&file, wait, now + chrono::Duration::seconds(61)).is_none());

        // A corrupt stamp degrades to no wait, not an error.
        std::fs::write(&file, "not a date").unwrap();
        assert!(stamp_remaining(&file, wait, Utc::now()).is_none());
    }

    /// A fresh block marker must short-circuit before any network or spacing wait.
    #[tokio::test]
    async fn source_get_fails_fast_while_blocked() {
        let dir = tempfile::tempdir().unwrap();
        record(&stamp(dir.path(), "arxiv", UA_BLOCK));
        let err = source_get(
            arxiv().1,
            "https://arxiv.org/abs/1234.5678",
            &[],
            dir.path(),
        )
        .await
        .expect_err("fresh UA block must fail fast");
        assert!(err.to_string().contains("User-Agent"), "got {err}");
        assert!(err.to_string().contains("arxiv.org/support"), "got {err}");
    }

    #[tokio::test]
    async fn guarded_follows_same_host_redirect() {
        let server = MockServer::start().await;
        let final_url = format!("{}/final", server.uri());
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", final_url.as_str()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/final"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        let resp = get_guarded(&format!("{}/start", server.uri()), &["127.0.0.1"])
            .await
            .expect("same-host redirect should be followed");
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn guarded_rejects_offsite_redirect() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", "http://evil.example.com/x"),
            )
            .mount(&server)
            .await;

        let err = get_guarded(&format!("{}/start", server.uri()), &["127.0.0.1"])
            .await
            .expect_err("redirect to a disallowed host must be rejected");
        assert_eq!(err.http_status(), 400, "got {err}");
    }

    #[tokio::test]
    async fn guarded_returns_429_unfollowed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/limited"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;

        let resp = get_guarded(&format!("{}/limited", server.uri()), &["127.0.0.1"])
            .await
            .expect("429 is returned, not an error");
        assert_eq!(resp.status(), 429);
    }

    /// The paced 429 path (get_checked with pace / source_get) records the
    /// cool-down and picks the error wording from the body.
    #[tokio::test]
    async fn paced_429_records_cooldown_and_reads_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/outage"))
            .respond_with(ResponseTemplate::new(429).set_body_string("Rate exceeded"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/throttled"))
            .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let resp = client()
            .get(format!("{}/outage", server.uri()))
            .send()
            .await
            .unwrap();
        let err = paced_ratelimit(arxiv(), dir.path(), resp).await;
        assert!(err.to_string().contains("all users"), "got {err}");
        assert!(dir.path().join(".arxiv_ratelimit").exists());

        let resp = client()
            .get(format!("{}/throttled", server.uri()))
            .send()
            .await
            .unwrap();
        let err = paced_ratelimit(arxiv(), dir.path(), resp).await;
        assert!(err.to_string().contains("retry in 60s"), "got {err}");

        // The body read is capped at 1 KiB: a marker buried past the cap is
        // not scanned for (and a huge body is never buffered).
        Mock::given(method("GET"))
            .and(path("/huge"))
            .respond_with(
                ResponseTemplate::new(429).set_body_string("x".repeat(4096) + "Rate exceeded"),
            )
            .mount(&server)
            .await;
        let resp = client()
            .get(format!("{}/huge", server.uri()))
            .send()
            .await
            .unwrap();
        let err = paced_ratelimit(arxiv(), dir.path(), resp).await;
        assert!(err.to_string().contains("retry in 60s"), "got {err}");
    }
}
