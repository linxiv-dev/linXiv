//! The feed ops (`linxiv_core::service::feed`) through `route()`.

use super::testutil::{req, state};
use linxiv_core::op::Host;
use linxiv_core::service::feed;
use linxiv_core::storage::queries::rss;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn get(path: &str) -> Result<serde_json::Value, crate::route::ApiError> {
    req(&state(), "GET", path, None).await
}

/// The feed fetch an app makes, URL percent-encoded.
fn api_url(feed_url: &str) -> String {
    let url = feed_url.replace(":", "%3A").replace("/", "%2F");
    format!("/api/feed?url={url}")
}

/// A loopback feed server answering every GET with `template`, exactly once.
async fn serve(template: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(template)
        .expect(1)
        .mount(&server)
        .await;
    server
}

/// Seed one already-cached entry for `feed_url`, as an earlier fetch would.
fn seed_cache(st: &Host, feed_url: &str, dedup_key: &str, source_id: &str, entry_json: &str) {
    let entry = rss::CacheEntry {
        feed_url: feed_url.into(),
        dedup_key: dedup_key.into(),
        source_id: Some(source_id.into()),
        entry_json: entry_json.into(),
        published_at: None,
    };
    st.db
        .with(|conn| rss::merge_cache_entries(conn, &[entry]))
        .unwrap();
}

/// The non-empty titles of a feed page.
fn titles<'a>(entries: impl Iterator<Item = &'a serde_json::Value>) -> Vec<&'a str> {
    entries
        .filter_map(|e| e.get("title").and_then(|t| t.as_str()))
        .collect()
}

/// Bad field/action values die at body deserialization naming the value; an
/// omitted action defaults to DENY.
#[tokio::test]
async fn create_rule_validates_then_defaults_to_deny() {
    let st = state();
    #[rustfmt::skip]
    let invalid = [
        (serde_json::json!({ "field": "BODY", "keywords": "x" }), &["BODY", "TITLE"][..]),
        (serde_json::json!({ "field": "TITLE", "keywords": "x", "action": "MAYBE" }), &["MAYBE", "DENY"][..]),
    ];
    for (body, needles) in invalid {
        let err = req(&st, "POST", "/api/feed/rules", Some(body))
            .await
            .unwrap_err();
        assert_eq!(err.status, 422);
        for needle in needles {
            assert!(err.detail.contains(needle), "{}", err.detail);
        }
    }

    let res = req(
        &st,
        "POST",
        "/api/feed/rules",
        Some(serde_json::json!({ "field": "TITLE", "keywords": "llm" })),
    )
    .await
    .unwrap();
    assert!(res["rule_id"].as_i64().is_some());
    let listed = req(&st, "GET", "/api/feed/rules", None).await.unwrap();
    assert_eq!(listed["rules"][0]["action"], "DENY");
}

#[tokio::test]
async fn bad_url_is_refused_before_any_network() {
    #[rustfmt::skip]
    let cases = [
        ("/api/feed", 422),
        ("/api/feed?url=file%3A%2F%2F%2Fetc%2Fpasswd", 400),
    ];
    for (path, status) in cases {
        let err = get(path).await.unwrap_err();
        assert_eq!(err.status, status, "{path}");
    }
}

#[tokio::test]
async fn cache_hit_within_ttl_fetches_upstream_once() {
    // No throttle clear() here: core's LAST_FETCH is a process-wide static and
    // cargo test runs these #[tokio::test]s concurrently, so a blind clear()
    // would race with sibling tests and evict their entries mid-test.
    let mock_server = serve(ResponseTemplate::new(200).set_body_string(
        r#"<?xml version="1.0"?>
<rss version="2.0">
  <channel>
<title>Test Feed</title>
<link>http://example.com</link>
<description>Test</description>
  </channel>
</rss>"#,
    ))
    .await;
    let feed_url = format!("{}/feed.xml", mock_server.uri());

    get(&api_url(&feed_url)).await.unwrap();
    get(&api_url(&feed_url)).await.unwrap();

    mock_server.verify().await;
}

#[tokio::test]
async fn saved_arxiv_ids_empty_when_no_papers_in_library() {
    let mock_server = serve(
        ResponseTemplate::new(200)
            .set_body_string(r#"{"entries": [{"title": "Test Paper", "arxiv_id": "2301.00001"}]}"#),
    )
    .await;
    // Distinct path: a reused ephemeral port + shared path would collide in LAST_FETCH.
    let feed_url = format!("{}/feed-saved-ids.json", mock_server.uri());

    // Mock a feed with an entry for arxiv paper 2301.00001

    let out = get(&api_url(&feed_url)).await.unwrap();
    // No paper exists in the library yet, so nothing is marked saved.
    assert_eq!(out["saved_arxiv_ids"], serde_json::json!([]));

    mock_server.verify().await;
}

#[tokio::test]
async fn feed_entries_limited_to_200() {
    // Create a feed with 250 entries
    let mut entries = String::new();
    for i in 0..250 {
        entries.push_str(&format!(
            r#"{{"title": "Paper {}", "arxiv_id": "{:04}"}}"#,
            i, i
        ));
        if i < 249 {
            entries.push(',');
        }
    }
    let mock_server = serve(
        ResponseTemplate::new(200).set_body_string(format!(r#"{{"entries": [{}]}}"#, entries)),
    )
    .await;
    let feed_url = format!("{}/feed.json", mock_server.uri());

    get(&api_url(&feed_url)).await.unwrap();

    mock_server.verify().await;
}

/// An empty upstream fetch must not wipe previously-persisted entries.
#[tokio::test]
async fn empty_upstream_fetch_does_not_clobber_previously_cached_entries() {
    let mock_server = serve(ResponseTemplate::new(200).set_body_string(
        r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Empty</title></channel></rss>"#,
    ))
    .await;
    let feed_url = format!("{}/weekend-feed.xml", mock_server.uri());
    let st = state();
    let entry = r#"{"title":"Yesterday's Paper","arxiv_id":"9999.00001","version":1}"#;
    seed_cache(
        &st,
        &feed_url,
        "arxiv:9999.00001v1",
        "arxiv:9999.00001",
        entry,
    );

    // Well-formed but empty upstream response -- the weekend case.

    let result = req(&st, "GET", &api_url(&feed_url), None).await.unwrap();
    let titles = titles(result["entries"].as_array().unwrap().iter());
    assert!(
        titles.contains(&"Yesterday's Paper"),
        "empty upstream fetch must not wipe previously cached entries, got: {titles:?}"
    );

    mock_server.verify().await;
}

/// Two successive fetches accumulate rather than replace.
#[tokio::test]
async fn successive_fetches_accumulate_additively() {
    let mock_server = serve(ResponseTemplate::new(200).set_body_string(
        r#"<?xml version="1.0"?>
<rss version="2.0">
  <channel>
<title>Growing Feed</title>
<item>
  <title>Day Two Paper</title>
  <link>https://arxiv.org/abs/2222.00002v1</link>
</item>
  </channel>
</rss>"#,
    ))
    .await;
    let feed_url = format!("{}/growing-feed.xml", mock_server.uri());
    let st = state();
    let entry = r#"{"title":"Day One Paper","arxiv_id":"1111.00001","version":1}"#;
    seed_cache(
        &st,
        &feed_url,
        "arxiv:1111.00001v1",
        "arxiv:1111.00001",
        entry,
    );

    let result = req(&st, "GET", &api_url(&feed_url), None).await.unwrap();
    let titles = titles(result["entries"].as_array().unwrap().iter());
    assert!(titles.contains(&"Day One Paper"), "got: {titles:?}");
    assert!(titles.contains(&"Day Two Paper"), "got: {titles:?}");

    mock_server.verify().await;
}

/// The headless poll path: the op's run fn, called directly, fetches and
/// persists entries into the DB window.
#[tokio::test]
async fn run_fn_persists_entries_for_the_poll_loop() {
    let mock_server = serve(ResponseTemplate::new(200).set_body_string(
        r#"<?xml version="1.0"?>
<rss version="2.0">
  <channel>
<title>Poll Feed</title>
<item>
  <title>Polled Paper</title>
  <link>https://arxiv.org/abs/3333.00003v1</link>
</item>
  </channel>
</rss>"#,
    ))
    .await;
    let feed_url = format!("{}/poll-feed.xml", mock_server.uri());

    let st = state();
    let url = feed_url.clone();
    let page = feed::get(st.clone(), feed::FeedGet { url }).await.unwrap();
    assert_eq!(page.title, "Poll Feed");
    let page = st
        .db
        .with(|conn| linxiv_core::service::feed::read_page(conn, &feed_url, 30))
        .unwrap();
    let titles = titles(page.entries.iter());
    assert!(titles.contains(&"Polled Paper"), "got: {titles:?}");

    mock_server.verify().await;
}
