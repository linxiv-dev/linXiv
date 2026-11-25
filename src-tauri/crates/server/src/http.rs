//! HTTP shell shared by the dev shim and headless bin. Bodies: over [`MAX_BODY`]
//! 413, not JSON 400, JSON not fitting the route's type 422 (router).

use std::sync::Arc;

use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Serialize;

use linxiv_core::error::Detail;
use linxiv_core::op::{self, Headers, Reply};

use crate::route::{split_segments, ApiError, ApiRequest};
use crate::state::AppState;

/// Base64 file uploads ride the JSON body, so allow a large request body.
pub const MAX_BODY: usize = 200 * 1024 * 1024;

/// `value` as an `application/json` response.
pub fn json(status: StatusCode, value: &impl Serialize) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(value).unwrap_or_default(),
    )
        .into_response()
}

/// A `{"detail": msg}` error response.
pub fn detail(status: StatusCode, msg: impl Into<String>) -> Response {
    json(status, &Detail { detail: msg.into() })
}

/// A router result as HTTP: 200 with the reply, or the error's status and detail.
pub fn api_response(result: Result<Reply, ApiError>) -> Response {
    match result {
        Ok(Reply::Json(value)) => json(StatusCode::OK, &value),
        Ok(Reply::File(file)) => {
            let mut resp = Response::new(Body::from(file.bytes));
            *resp.headers_mut() = header_map(&file.headers);
            *resp.status_mut() = status(file.status);
            resp
        }
        Err(e) => detail(status(e.status), e.detail),
    }
}

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

/// `headers` as an op holds them.
pub fn op_headers(headers: &HeaderMap) -> Headers {
    let plain = |(k, v): (&HeaderName, &HeaderValue)| (k.to_string(), v.as_bytes().to_vec());
    headers.iter().map(plain).collect()
}

/// An op's headers, less any that HTTP can't carry.
pub fn header_map(headers: &Headers) -> HeaderMap {
    let typed = |(k, v): &(String, Vec<u8>)| {
        Some((
            k.parse::<HeaderName>().ok()?,
            HeaderValue::from_bytes(v).ok()?,
        ))
    };
    headers.iter().filter_map(typed).collect()
}

/// The whole body; over `limit` is a 413 [`ApiError`], unreadable a 400.
pub async fn read_bytes(body: Body, limit: usize) -> Result<Bytes, ApiError> {
    axum::body::to_bytes(body, limit).await.map_err(|e| {
        let too_large = e
            .into_inner()
            .downcast::<http_body_util::LengthLimitError>()
            .is_ok();
        if too_large {
            ApiError::new(413, format!("request body exceeds {limit} bytes"))
        } else {
            ApiError::new(400, "request body could not be read")
        }
    })
}

/// The request as an `ApiRequest`, and `state` with the [`op::Request`] its op may read; an
/// unreadable body is a 413 or 400 [`ApiError`].
pub async fn read_request(
    state: &AppState,
    req: Request,
) -> Result<(AppState, ApiRequest), ApiError> {
    let (mut parts, body) = req.into_parts();
    parts.headers.remove(header::AUTHORIZATION);
    let method = parts.method.to_string();
    let path = parts.uri.path_and_query();
    let path = path.map(|pq| pq.as_str().to_string()).unwrap_or_default();
    let segs = split_segments(parts.uri.path());
    let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
    let raw = op::find(&method, &segs).is_some_and(|found| found.op.method == op::ANY);
    let bytes = read_bytes(body, MAX_BODY).await?;
    let mut request = op::Request {
        method: method.clone(),
        uri: parts.uri.to_string(),
        headers: op_headers(&parts.headers),
        body: Vec::new(),
    };
    let mut body = None;
    if raw {
        request.body = bytes.into();
    } else if !bytes.is_empty() {
        let json = serde_json::from_slice(&bytes);
        body = Some(
            json.map_err(|e| ApiError::new(400, format!("request body is not valid JSON: {e}")))?,
        );
    }
    let state = state.clone().with(Arc::new(request));
    Ok((state, ApiRequest { method, path, body }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(body: &'static str) -> Request {
        Request::builder()
            .method("POST")
            .uri("/api/projects?x=1")
            .body(Body::from(body))
            .unwrap()
    }

    async fn read(body: &'static str) -> Result<(AppState, ApiRequest), ApiError> {
        read_request(&crate::route::testutil::state(), post(body)).await
    }

    #[tokio::test]
    async fn reads_method_path_query_and_json() {
        let (_, r) = read(r#"{"name":"P"}"#).await.ok().unwrap();
        assert_eq!(
            (r.method.as_str(), r.path.as_str()),
            ("POST", "/api/projects?x=1")
        );
        assert_eq!(r.body.unwrap()["name"], "P");
        assert!(read("").await.ok().unwrap().1.body.is_none());
    }

    #[tokio::test]
    async fn malformed_json_is_400() {
        let e = read(r#"{"name": "#).await.err().unwrap();
        assert_eq!(e.status, 400);
        assert!(
            e.detail.starts_with("request body is not valid JSON"),
            "{}",
            e.detail
        );
    }

    #[tokio::test]
    async fn over_limit_is_413() {
        let body = |text: &'static str| read_bytes(Body::from(text), 4);
        let e = body("[1,2,3]").await.unwrap_err();
        assert_eq!(
            (e.status, e.detail.as_str()),
            (413, "request body exceeds 4 bytes")
        );
        assert!(body("[1]").await.is_ok());
    }
}
