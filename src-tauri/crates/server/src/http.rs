//! HTTP shell shared by the dev shim and headless bin. Bodies: over [`MAX_BODY`]
//! 413, not JSON 400, JSON not fitting the route's type 422 (router).

use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Serialize;

use linxiv_core::error::Detail;
use linxiv_core::op::Reply;

use crate::route::{ApiError, ApiRequest};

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
            let mut resp =
                ([(header::CONTENT_TYPE, file.content_type)], file.bytes).into_response();
            let saved = file
                .name
                .and_then(|name| format!("attachment; filename=\"{name}\"").parse().ok());
            resp.headers_mut()
                .extend(saved.map(|v| (header::CONTENT_DISPOSITION, v)));
            resp
        }
        Err(e) => detail(
            StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            e.detail,
        ),
    }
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

/// The request as an `ApiRequest`; an unreadable body is a 413 or 400 [`ApiError`].
pub async fn read_request(req: Request, limit: usize) -> Result<ApiRequest, ApiError> {
    let method = req.method().as_str().to_string();
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_default();
    let bytes = read_bytes(req.into_body(), limit).await?;
    let body = if bytes.is_empty() {
        None
    } else {
        Some(
            serde_json::from_slice(&bytes)
                .map_err(|e| ApiError::new(400, format!("request body is not valid JSON: {e}")))?,
        )
    };
    Ok(ApiRequest { method, path, body })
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

    #[tokio::test]
    async fn reads_method_path_query_and_json() {
        let r = read_request(post(r#"{"name":"P"}"#), MAX_BODY)
            .await
            .ok()
            .unwrap();
        assert_eq!(
            (r.method.as_str(), r.path.as_str()),
            ("POST", "/api/projects?x=1")
        );
        assert_eq!(r.body.unwrap()["name"], "P");
        assert!(read_request(post(""), MAX_BODY)
            .await
            .ok()
            .unwrap()
            .body
            .is_none());
    }

    #[tokio::test]
    async fn malformed_json_is_400() {
        let e = read_request(post(r#"{"name": "#), MAX_BODY)
            .await
            .err()
            .unwrap();
        assert_eq!(e.status, 400);
        assert!(
            e.detail.starts_with("request body is not valid JSON"),
            "{}",
            e.detail
        );
    }

    #[tokio::test]
    async fn over_limit_is_413() {
        let e = read_request(post("[1,2,3]"), 4).await.err().unwrap();
        assert_eq!(
            (e.status, e.detail.as_str()),
            (413, "request body exceeds 4 bytes")
        );
        assert!(read_request(post("[1]"), 4).await.is_ok());
    }
}
