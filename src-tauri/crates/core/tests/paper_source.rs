//! Integration tests for the `service::source` dispatch. No live network: the
//! paths exercised here refuse input *before* any request goes out.

use linxiv_core::error::CoreError;
use linxiv_core::sources::Env;

/// Each Provider module, on a path that refuses before it opens a socket —
/// proof the input validation sits in front of the network call.
#[tokio::test]
async fn provider_modules_refuse_bad_input_without_leaving_the_process() {
    let env = Env {
        data_dir: std::env::temp_dir(),
        mailto: |_| "me@example.org".into(),
    };
    let fetch = |source: &str, id| env.fetch(source.parse().unwrap(), id);

    let err = fetch("arxiv", "arxiv:").await.unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)), "got {err}");

    let err = fetch("openalex", "openalex:not-a-work").await.unwrap_err();
    assert!(matches!(err, CoreError::BadRequest(_)), "got {err}");
}
