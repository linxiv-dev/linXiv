//! download — SSRF-safe PDF downloader: scheme allowlist, host-resolves-to-public,
//! redirect re-check per hop, content-type + size cap, atomic tmp→dest rename.
//! Plan §5.4. DI: the caller passes the managed dest path — nothing reads config.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use reqwest::Url;

use crate::error::{CoreError, Result};
use crate::sources::http;

/// Fixed SSRF/memory ceiling on one download, enforced on the streamed bytes;
/// `Content-Length` only rejects early.
pub(super) const MAX_PDF_BYTES: u64 = 200 * 1024 * 1024;
/// An empty/absent Content-Type is allowed; only a present type outside this list is rejected.
const ALLOWED_CONTENT_TYPES: &[&str] = &["application/pdf", "application/octet-stream"];
/// Total budget of one download (connect + redirects + transfer).
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Download `url` into `dest` (already encodes the DI'd managed pdf_dir); returns the dest
/// path. Idempotent: an existing `dest` is returned without a network call.
/// `configured_max_bytes` is the caller-resolved remaining allowance for THIS download;
/// the effective cap is the smaller of it and the fixed `MAX_PDF_BYTES` ceiling.
pub async fn download_pdf(dest: &Path, url: &str, configured_max_bytes: u64) -> Result<PathBuf> {
    if dest.exists() {
        return Ok(dest.to_path_buf());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| CoreError::Internal(format!("could not create pdf dir: {e}")))?;
    }
    let max_bytes = configured_max_bytes.min(MAX_PDF_BYTES);
    let host_ok = |url| async move { host_is_public(&url).await.unwrap_or(false) };
    let work = fetch_to_dest(url, dest, max_bytes, host_ok);
    tokio::time::timeout(DOWNLOAD_TIMEOUT, work)
        .await
        .map_err(|_| {
            CoreError::Upstream(format!("download timed out after {DOWNLOAD_TIMEOUT:?}"))
        })?
}

/// Refuses a hop by its scheme, then by `host_ok`.
async fn check_hop<Fut: Future<Output = bool>>(
    url: String,
    host_ok: &impl Fn(Url) -> Fut,
) -> Result<()> {
    let url = Url::parse(&url).map_err(|e| CoreError::BadRequest(format!("Invalid URL: {e}")))?;
    if !http::is_web(&url) {
        return Err(CoreError::Validation(format!(
            "Unsafe URL scheme '{}'. Only http/https are allowed.",
            url.scheme()
        )));
    }
    let host = url.host_str().unwrap_or("").to_string();
    match host_ok(url).await {
        true => Ok(()),
        false => Err(CoreError::Validation(format!(
            "URL host '{host}' resolves to a disallowed network range."
        ))),
    }
}

/// Core fetch: scheme + `host_ok` on the initial URL and every redirect hop, then the
/// final body to `dest` under `max_bytes`. `host_ok`/`max_bytes` are injected so tests
/// can drive a loopback mock and a tiny cap.
async fn fetch_to_dest<Fut: Future<Output = bool>>(
    url: &str,
    dest: &Path,
    max_bytes: u64,
    host_ok: impl Fn(Url) -> Fut,
) -> Result<PathBuf> {
    let headers = [("User-Agent", http::USER_AGENT)];
    let resp = http::get_checked(url, &headers, |url| check_hop(url, &host_ok), None).await?;

    // Non-2xx is an error, not a body: a 4xx/5xx error page served with a
    // pdf/octet content-type must not be saved as a corrupt "PDF".
    let resp = http::ok_as(resp, "download failed")?;

    // Content-Type: reject a present type that isn't a PDF/octet-stream (empty → allowed).
    let ct_main = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !ct_main.is_empty() && !ALLOWED_CONTENT_TYPES.contains(&ct_main.as_str()) {
        return Err(CoreError::Validation(format!(
            "Unexpected Content-Type '{ct_main}'; expected PDF."
        )));
    }

    // Declared Content-Length over the cap → reject before streaming a byte.
    if let Some(declared) = resp.content_length().filter(|n| *n > max_bytes) {
        return Err(CoreError::Validation(format!(
            "File too large ({declared} bytes; {max_bytes} byte allowance left)."
        )));
    }

    let over = CoreError::Validation(format!(
        "Download exceeded the {max_bytes} byte allowance left under the size limits."
    ));
    http::save_body(resp, dest, max_bytes, over, "download read failed").await?;
    Ok(dest.to_path_buf())
}

/// The SSRF guard of every user-given URL, run on each hop: whether `url`'s host resolves
/// to public addresses *only*. An IP literal resolves to itself.
/// ponytail: reqwest's connect is a second lookup, so DNS-rebinding can slip through;
/// pinning needs a custom resolver.
pub(super) async fn host_is_public(url: &Url) -> std::io::Result<bool> {
    let host = url.host_str().unwrap_or_default();
    // host_str keeps brackets on IPv6 literals ("[::1]").
    let host = host.trim_matches(['[', ']']);
    let port = url.port_or_known_default().unwrap_or(80);
    let found = tokio::net::lookup_host((host, port)).await?;
    Ok(all_public(&found.map(|a| a.ip()).collect::<Vec<_>>()))
}

/// Unresolved (empty) is not public.
fn all_public(addrs: &[IpAddr]) -> bool {
    !addrs.is_empty() && addrs.iter().all(|a| is_public_addr(*a))
}

/// SECURITY CORE: rejects every private, loopback, link-local, multicast and reserved
/// address.
fn is_public_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            // An embedded IPv4 (::ffff:a.b.c.d) is reachable as that v4 — judge it as v4.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            let s = v6.segments();
            let seg0 = s[0];
            let unique_local = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
            let link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
                                                        // Additional reserved ranges.
            let documentation = seg0 == 0x2001 && s[1] == 0x0db8; // 2001:db8::/32
            let discard = seg0 == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0; // 100::/64
            let nat64 = seg0 == 0x0064
                && s[1] == 0xff9b
                && s[2] == 0
                && s[3] == 0
                && s[4] == 0
                && s[5] == 0; // 64:ff9b::/96
            !(unique_local || link_local || documentation || discard || nat64)
        }
    }
}

fn is_public_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    let shared = o[0] == 100 && (o[1] & 0xc0) == 0x40; // 100.64.0.0/10 CGNAT
                                                       // Reserved ranges the std is_* checks miss.
    let reserved = o[0] >= 240 // 240.0.0.0/4 (reserved/future)
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15 (benchmarking)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0); // 192.0.0.0/24 (IETF protocol assignments)
    !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || v4.is_multicast()
        || shared
        || reserved
        || o[0] == 0) // 0.0.0.0/8
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;
    use std::net::Ipv6Addr;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn public(url: Url) -> bool {
        host_is_public(&url).await.unwrap_or(false)
    }

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse().unwrap())
    }

    #[test]
    fn is_public_addr_classifies_ssrf_vectors() {
        // Public → allowed.
        assert!(is_public_addr(v4("8.8.8.8")));
        assert!(is_public_addr(v4("1.1.1.1")));
        assert!(is_public_addr(IpAddr::V6(
            "2606:4700:4700::1111".parse().unwrap()
        )));

        // Non-public → rejected (the SSRF blocklist).
        for bad in [
            "10.0.0.1",        // private
            "192.168.1.1",     // private
            "172.16.0.1",      // private
            "169.254.169.254", // link-local (cloud metadata)
            "127.0.0.1",       // loopback
            "0.0.0.0",         // unspecified / 0/8
            "100.64.0.1",      // CGNAT shared
            "240.0.0.1",       // 240.0.0.0/4 reserved
            "255.0.0.1",       // 240/4 upper end
            "198.18.0.1",      // 198.18.0.0/15 benchmarking
            "198.19.255.1",    // 198.18.0.0/15 upper half
            "192.0.0.1",       // 192.0.0.0/24 IETF protocol assignments
        ] {
            assert!(!is_public_addr(v4(bad)), "{bad} must be rejected");
        }
        // Reserved ranges adjacent to the blocked ones stay public (no over-blocking).
        assert!(is_public_addr(v4("198.17.0.1"))); // just below 198.18.0.0/15
        assert!(is_public_addr(v4("198.20.0.1"))); // just above 198.18.0.0/15
        assert!(is_public_addr(v4("192.0.1.1"))); // just above 192.0.0.0/24
        assert!(!is_public_addr(IpAddr::V6("2001:db8::1".parse().unwrap()))); // documentation
        assert!(!is_public_addr(IpAddr::V6("64:ff9b::1".parse().unwrap()))); // NAT64
        assert!(!is_public_addr(IpAddr::V6(Ipv6Addr::LOCALHOST))); // ::1
        assert!(!is_public_addr(IpAddr::V6("fe80::1".parse().unwrap()))); // link-local
        assert!(!is_public_addr(IpAddr::V6("fc00::1".parse().unwrap()))); // unique-local
        assert!(!is_public_addr(IpAddr::V6("ff02::1".parse().unwrap()))); // multicast
                                                                          // IPv4-mapped loopback must be judged as the embedded v4.
        assert!(!is_public_addr(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
    }

    #[test]
    fn non_public_addrs_rejected() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(all_public(&[ip("93.184.216.34"), ip("2606:2800::1")]));
        // One private address among publics is enough to reject.
        assert!(!all_public(&[ip("93.184.216.34"), ip("127.0.0.1")]));
        assert!(!all_public(&[ip("100.64.0.5")]));
        // Unresolved == unsafe.
        assert!(!all_public(&[]));
    }

    #[tokio::test]
    async fn rejects_non_http_scheme_offline() {
        let dest = tempfile::tempdir().unwrap();
        let dest = dest.path().join("out.pdf");
        let err = fetch_to_dest("file:///etc/passwd", &dest, MAX_PDF_BYTES, |_| ready(true))
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Validation(m) if m.contains("scheme")));
    }

    #[tokio::test]
    async fn rejects_private_host_offline() {
        // Real guard, IP literals → no DNS, no network. Each must be vetoed before any send().
        let dest = tempfile::tempdir().unwrap();
        for url in [
            "http://127.0.0.1/x.pdf",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/x.pdf",
            "http://[fc00::1]/x.pdf",
        ] {
            let out = dest.path().join("out.pdf");
            let err = fetch_to_dest(url, &out, MAX_PDF_BYTES, public)
                .await
                .unwrap_err();
            assert!(
                matches!(err, CoreError::Validation(m) if m.contains("disallowed")),
                "{url} should be rejected as disallowed"
            );
        }
    }

    #[tokio::test]
    async fn downloads_pdf_and_atomically_writes() {
        let server = MockServer::start().await;
        let body = b"%PDF-1.7 hello".to_vec();
        Mock::given(method("GET"))
            .and(path("/paper.pdf"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/pdf")
                    .set_body_bytes(body.clone()),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("2204.00001v1.pdf");
        let url = format!("{}/paper.pdf", server.uri());
        // Mock binds 127.0.0.1, which the real guard rejects → permissive host_ok for the body path.
        let out = fetch_to_dest(&url, &dest, MAX_PDF_BYTES, |_| ready(true))
            .await
            .unwrap();
        assert_eq!(out, dest);
        assert_eq!(std::fs::read(&dest).unwrap(), body);
    }

    #[tokio::test]
    async fn rejects_wrong_content_type() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/x"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/html")
                    .set_body_string("<html>nope</html>"),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("o.pdf");
        let err = fetch_to_dest(&format!("{}/x", server.uri()), &dest, MAX_PDF_BYTES, |_| {
            ready(true)
        })
        .await
        .unwrap_err();
        assert!(matches!(err, CoreError::Validation(m) if m.contains("Content-Type")));
        assert!(
            !dest.exists(),
            "no temp file should survive a rejected download"
        );
    }

    #[tokio::test]
    async fn enforces_size_cap() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/big"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/pdf")
                    .set_body_bytes(vec![0u8; 64]),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("o.pdf");
        // max_bytes injected at 4 → the 64-byte body is over the cap.
        let err = fetch_to_dest(&format!("{}/big", server.uri()), &dest, 4, |_| ready(true))
            .await
            .unwrap_err();
        assert!(
            matches!(err, CoreError::Validation(m) if m.contains("too large") || m.contains("exceeded"))
        );
        assert!(!dest.exists());
    }

    /// Pins that the effective cap is the REMAINING total-storage allowance (quota minus
    /// seeded PDFs), driven through `fetch_to_dest` since the SSRF guard rejects wiremock.
    async fn remaining_allowance_case(quota: u64, body_len: usize, expect_ok: bool) {
        let server = MockServer::start().await;
        let body = vec![0u8; body_len];
        Mock::given(method("GET"))
            .and(path("/cap"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/pdf")
                    .set_body_bytes(body.clone()),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("o.pdf");
        std::fs::write(dir.path().join("seedv1.pdf"), vec![0u8; 95]).unwrap();
        let remaining = quota
            .saturating_sub(crate::service::files::pdf_storage_bytes(dir.path()))
            .min(MAX_PDF_BYTES);
        let result = fetch_to_dest(&format!("{}/cap", server.uri()), &dest, remaining, |_| {
            ready(true)
        })
        .await;
        if expect_ok {
            let out = result.unwrap();
            assert_eq!(out, dest);
            assert_eq!(std::fs::read(&dest).unwrap(), body);
        } else {
            assert!(matches!(
                result.unwrap_err(),
                CoreError::Validation(m) if m.contains("too large") || m.contains("exceeded")
            ));
            assert!(!dest.exists());
        }
    }

    #[tokio::test]
    async fn remaining_storage_allowance_under_body_size_is_rejected() {
        // 95-byte seed leaves 5 of a 100-byte quota — under the 10-byte body.
        remaining_allowance_case(100, 10, false).await;
    }

    #[tokio::test]
    async fn remaining_storage_allowance_over_body_size_passes() {
        // 95-byte seed leaves 29 of a 124-byte quota — comfortably over the 10-byte body.
        remaining_allowance_case(124, 10, true).await;
    }

    #[tokio::test]
    async fn rejects_non_2xx_even_with_pdf_content_type() {
        // A 404 error page served as application/pdf must error, not be saved as a corrupt PDF.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/missing.pdf"))
            .respond_with(
                ResponseTemplate::new(404)
                    .insert_header("content-type", "application/pdf")
                    .set_body_string("not here"),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("o.pdf");
        let err = fetch_to_dest(
            &format!("{}/missing.pdf", server.uri()),
            &dest,
            MAX_PDF_BYTES,
            |_| ready(true),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, CoreError::Upstream(ref m) if m.contains("HTTP 404")),
            "{err}"
        );
        assert!(
            !dest.exists(),
            "a non-2xx response must leave no file at dest"
        );
    }

    #[tokio::test]
    async fn redirect_to_private_host_is_rechecked() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/redir"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", "http://169.254.169.254/latest/meta-data"),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("o.pdf");
        // host_ok allows only the mock's loopback host; the redirect target must hit the real
        // public-IP guard and be vetoed → proves the check re-runs per hop, not just initially.
        let host_ok = |u: Url| async move { u.host_str() == Some("127.0.0.1") || public(u).await };
        let err = fetch_to_dest(
            &format!("{}/redir", server.uri()),
            &dest,
            MAX_PDF_BYTES,
            host_ok,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CoreError::Validation(m) if m.contains("disallowed")));
    }
}
