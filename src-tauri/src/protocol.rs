//! `linxiv://` custom URI scheme — serves PDF bytes to the webview in-process
//! (`invoke()` can't stream binary into react-pdf / an `<iframe src>`).
//!
//! Webview URL form: `linxiv://localhost/<path>` on Linux/macOS,
//! `http://linxiv.localhost/<path>` on Windows — both reach `req.uri().path()`.
//! Two routes (ids/urls travel as query params, never path segments, so an
//! old-style `math-ph/0309136` id can't be mangled by URI slash normalization):
//!   `/pdf?id=<source_id>&version=N` → the locally-saved PDF bytes (404 if not on
//!                                     disk); only used for saved papers.
//!   `/pdf-proxy?url=<remote>`       → SSRF-guarded arXiv proxy (host allowlist +
//!                                     per-redirect re-check, via core).

use std::borrow::Cow;
use std::time::Duration;

use tauri::http::{header, Request, Response, StatusCode};
use tauri::{AppHandle, Manager, Runtime, UriSchemeContext, UriSchemeResponder};

use linxiv_core::error::CoreError;
use linxiv_core::service::paper as svc_paper;
use linxiv_core::service::source;
use linxiv_core::sources::http;

use serde::Deserialize;

use crate::route::split_segments;
use linxiv_core::op::{input, Host};

/// The scheme name registered on the Tauri builder.
pub const SCHEME: &str = "linxiv";

/// Total ceiling on a proxied fetch (connect + transfer); the shared core
/// client only has connect/per-read timeouts.
const PROXY_TIMEOUT: Duration = Duration::from_secs(30);
/// Cap the buffered proxy body (the URI-scheme responder takes a complete
/// `Response`, so we can't stream — bound the memory instead). Matches the upload limit.
const MAX_PDF_BYTES: u64 = 100 * 1024 * 1024;

/// Async protocol handler: hand the work to the runtime so the proxy route can
/// `.await` the network without blocking the webview thread.
pub fn handler<R: Runtime>(
    ctx: UriSchemeContext<'_, R>,
    req: Request<Vec<u8>>,
    responder: UriSchemeResponder,
) {
    let app = ctx.app_handle().clone();
    tauri::async_runtime::spawn(async move {
        responder.respond(serve(&app, req).await);
    });
}

async fn serve<R: Runtime>(
    app: &AppHandle<R>,
    req: Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    let segs = split_segments(req.uri().path());
    let query = req.uri().query().unwrap_or("");
    match segs
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["pdf"] => serve_local_pdf(app, query),
        ["pdf-proxy"] => serve_proxy(query).await,
        _ => empty(StatusCode::NOT_FOUND),
    }
}

/// `/pdf?id=<source_id>&version=N` — the saved PDF on disk. No remote fallback,
/// so a paper saved without a downloaded PDF 404s here.
fn serve_local_pdf<R: Runtime>(app: &AppHandle<R>, query: &str) -> Response<Cow<'static, [u8]>> {
    // A present-but-invalid version (non-numeric or < 1) is a client error,
    // not a silent fall-through to the latest version.
    let pdf = match input::query::<LocalPdf>(query, None) {
        Ok(pdf) if pdf.version.is_none_or(|v| v >= 1) => pdf,
        _ => return empty(StatusCode::BAD_REQUEST),
    };
    let state = app.state::<Host>();
    let pdf_dir = state.pdf_dir.clone();
    // Pull just the fields out under the DB lock; do the fs stats + read OUTSIDE it
    // so a slow stat can't widen the connection's critical section.
    let found = state.db.with(|conn| {
        svc_paper::pdf_ref(conn, &pdf.id, pdf.version)
            .ok()
            .flatten()
    });
    let Some((sid, ver, pdf_path)) = found else {
        return empty(StatusCode::NOT_FOUND);
    };
    match linxiv_core::service::files::pdf_path(&pdf_dir, &sid, ver, pdf_path.as_deref())
        .and_then(|p| std::fs::read(p).ok())
    {
        Some(bytes) => pdf_response(bytes),
        None => empty(StatusCode::NOT_FOUND),
    }
}

/// `/pdf-proxy?url=<remote>` — guarded fetch through core under a total timeout;
/// 400 missing/rejected url, 413 oversized, 504 timeout, 502 anything else.
async fn serve_proxy(query: &str) -> Response<Cow<'static, [u8]>> {
    let Ok(RemotePdf { url }) = input::query(query, None) else {
        return empty(StatusCode::BAD_REQUEST);
    };
    match tokio::time::timeout(PROXY_TIMEOUT, fetch_proxy(&url)).await {
        Ok(Ok(bytes)) => pdf_response(bytes),
        Ok(Err(CoreError::BadRequest(_))) => empty(StatusCode::BAD_REQUEST),
        Ok(Err(CoreError::TooLarge(_))) => empty(StatusCode::PAYLOAD_TOO_LARGE),
        Ok(Err(_)) => empty(StatusCode::BAD_GATEWAY),
        Err(_) => empty(StatusCode::GATEWAY_TIMEOUT),
    }
}

async fn fetch_proxy(url: &str) -> Result<Vec<u8>, CoreError> {
    let resp = http::ok(source::pdf(url).await?, |_| String::new())?;
    let mut bytes = Vec::new();
    let over = CoreError::TooLarge(String::new());
    http::copy_body(resp, &mut bytes, MAX_PDF_BYTES, over, "").await?;
    Ok(bytes)
}

fn pdf_response(bytes: Vec<u8>) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(StatusCode::OK)
        // linxiv:// is fetched cross-origin by the tauri:// webview.
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CONTENT_TYPE, "application/pdf")
        .header(header::CONTENT_DISPOSITION, "inline")
        .body(Cow::Owned(bytes))
        .expect("static response builder")
}

fn empty(status: StatusCode) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(status)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Cow::Borrowed(&b""[..]))
        .expect("static response builder")
}

/// `/pdf`'s query.
#[derive(Deserialize)]
struct LocalPdf {
    id: String,
    version: Option<i64>,
}

/// `/pdf-proxy`'s query.
#[derive(Deserialize)]
struct RemotePdf {
    url: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_decode_and_pick_the_named_keys() {
        // an encoded arXiv url decodes back intact
        let q = "a=1&url=https%3A%2F%2Farxiv.org%2Fpdf%2F2204.12985";
        let proxy: RemotePdf = input::query(q, None).unwrap();
        assert_eq!(proxy.url, "https://arxiv.org/pdf/2204.12985");
        assert!(input::query::<RemotePdf>("a=1", None).is_err());
        let pdf = |q| input::query::<LocalPdf>(q, None).map(|p| (p.id, p.version));
        let id = "math-ph/0309136".to_string();
        assert_eq!(
            pdf("id=math-ph%2F0309136&version=3").unwrap(),
            (id.clone(), Some(3))
        );
        assert_eq!(pdf("id=math-ph%2F0309136").unwrap(), (id, None));
        assert!(pdf("id=a&version=x").is_err());
    }
}
