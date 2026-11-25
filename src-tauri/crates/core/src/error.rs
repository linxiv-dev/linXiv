//! Core error model. `http_status` maps each variant to an HTTP-equivalent
//! status; the shared `Display` text is what every surface emits. Plan §5 + D21.

/// Every non-2xx JSON body: `{"detail": …}`, the router's error envelope.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct Detail {
    pub detail: String,
}

#[derive(thiserror::Error, Debug)]
pub enum CoreError {
    // ── Typed failure modes (named so callers can branch + word them) ──────
    /// Project row absent. 404. Carries the id so every surface words the
    /// message identically.
    #[error("Project {0} not found")]
    ProjectNotFound(i64),
    /// Project is soft-deleted. 400.
    #[error("{0}")]
    ProjectDeleted(String),
    /// Carries the key the caller addressed the paper by (source_id, or a
    /// stringified SOURCE_FK) so every surface words the message identically. 404.
    #[error("Paper {0} not found")]
    PaperNotFound(String),
    /// PDF metadata extraction failed. 422.
    #[error("Could not extract PDF metadata: {0}")]
    PdfImport(String),
    /// Paper imported but project link failed. 400.
    #[error("{0}")]
    PaperLink(String),
    /// Over a size limit or the PDF storage quota. 413.
    #[error("{0}")]
    TooLarge(String),
    /// A source deliberately refuses this client (upstream 403). 502.
    #[error("{0}")]
    SourceBlocked(String),
    /// A source's 429, own throttling or a service-wide limit. 502.
    #[error("{0}")]
    SourceRateLimited(String),
    /// Import bundle invalid. 422.
    #[error("{0}")]
    ProjectImport(String),

    // ── Generic catch-alls (one per HTTP class) ────────────────────────────
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    BadRequest(String),
    /// The caller's role or standing doesn't allow it. 403.
    #[error("{0}")]
    Forbidden(String),
    /// Merge refusal / author-has-papers / DB in use. 409.
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Validation(String),
    /// Any upstream/source gateway failure. 502.
    #[error("{0}")]
    Upstream(String),
    /// A part of this process it needs isn't running. 503.
    #[error("{0}")]
    Unavailable(String),
    /// A peer didn't answer in time. 504.
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Internal(String),
}

impl CoreError {
    /// HTTP-equivalent status; the router turns it into `ApiError.status`.
    pub fn http_status(&self) -> u16 {
        use CoreError::*;
        match self {
            ProjectNotFound(_) | PaperNotFound(_) | NotFound(_) => 404,
            ProjectDeleted(_) | PaperLink(_) | BadRequest(_) => 400,
            Forbidden(_) => 403,
            Conflict(_) => 409,
            TooLarge(_) => 413,
            PdfImport(_) | ProjectImport(_) | Validation(_) => 422,
            SourceBlocked(_) | SourceRateLimited(_) | Upstream(_) => 502,
            Unavailable(_) => 503,
            Timeout(_) => 504,
            Internal(_) => 500,
        }
    }
}

/// rusqlite failures surface as Internal (500); `storage::backup` matches
/// busy/locked handles into `Conflict` (409) before `?` reaches here.
impl From<rusqlite::Error> for CoreError {
    fn from(e: rusqlite::Error) -> Self {
        CoreError::Internal(e.to_string())
    }
}

/// IO/JSON failures likewise surface as Internal (500).
impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        CoreError::Internal(e.to_string())
    }
}

impl From<serde_json::Error> for CoreError {
    fn from(e: serde_json::Error) -> Self {
        CoreError::Internal(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, CoreError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_matches_contract() {
        assert_eq!(CoreError::ProjectNotFound(1).http_status(), 404);
        assert_eq!(CoreError::ProjectDeleted("gone".into()).http_status(), 400);
        assert_eq!(CoreError::PdfImport("x".into()).http_status(), 422);
        assert_eq!(CoreError::PaperLink("x".into()).http_status(), 400);
        assert_eq!(CoreError::TooLarge("big".into()).http_status(), 413);
        assert_eq!(CoreError::SourceBlocked("ua".into()).http_status(), 502);
        assert_eq!(
            CoreError::SourceRateLimited("429".into()).http_status(),
            502
        );
        assert_eq!(CoreError::Conflict("dup".into()).http_status(), 409);
        assert_eq!(CoreError::Internal("boom".into()).http_status(), 500);
    }
}
