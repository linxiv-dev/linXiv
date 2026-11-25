//! Integration tests for the `service::source` dispatch. No live network: the
//! paths exercised here refuse input *before* any request goes out.

use linxiv_core::error::CoreError;
use linxiv_core::sources::{arxiv, crossref, openalex, Ctx};

fn cx() -> Ctx {
    Ctx {
        data_dir: std::env::temp_dir(),
        mailto: Some("me@example.org".into()),
    }
}

/// Each Provider module, on a path that refuses before it opens a socket —
/// proof the input validation sits in front of the network call.
#[tokio::test]
async fn provider_modules_refuse_bad_input_without_leaving_the_process() {
    let err = arxiv::fetch_by_id(cx(), "arxiv:".into()).await.unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)), "got {err}");

    let err = openalex::fetch_by_id(cx(), "openalex:not-a-work".into())
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::BadRequest(_)), "got {err}");

    // CrossRef does not ignore `sort`: a key it cannot honour is refused
    // rather than silently dropped.
    let err = crossref::search_by_title_checked(cx(), "attention".into(), 5, "lastUpdated".into())
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)), "got {err}");
    assert!(err.to_string().contains("unknown sort"));
}
