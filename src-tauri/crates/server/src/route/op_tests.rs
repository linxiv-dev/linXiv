//! The tag and history ops (`linxiv_core::service`) through `route()`: the HTTP
//! surface of the registry.

use serde_json::{json, Value};

use linxiv_core::models::PaperMetadata;
use linxiv_core::service::paper as svc_paper;

use super::testutil::{req as send, state};
use super::ApiError;
use linxiv_core::op::Host;

async fn get(st: &Host, path: &str) -> Result<Value, ApiError> {
    send(st, "GET", path, None).await
}

/// One active paper `p1` written through the real writer, so the PAPER_META row
/// `latest_papers` inner-joins is present. Built via serde (no chrono dep here).
fn seed_paper(st: &Host) {
    let meta: PaperMetadata = serde_json::from_value(json!({
        "source_id": "p1",
        "version": 1,
        "title": "T",
        "authors": ["A"],
        "published": "2024-01-15",
        "summary": "S",
    }))
    .unwrap();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta, None))
        .unwrap();
}

#[tokio::test]
async fn list_on_empty_db_wraps_empty_array() {
    assert_eq!(
        get(&state(), "/api/tags").await.unwrap(),
        json!({ "tags": [] })
    );
}

#[tokio::test]
async fn list_returns_label_and_paper_count_keys() {
    let st = state();
    st.db.with(|conn| {
        conn.execute("INSERT INTO TAG (TAG) VALUES ('Used')", []).unwrap();
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_ID, STATUS) VALUES ('p1', 'active')",
            [],
        )
        .unwrap();
        let fk = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES ('p1', 1, 'T', ?)",
            [fk],
        )
        .unwrap();
        let pid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER_TO_TAG (PAPER_ID, TAG_FK) SELECT ?, TAG_FK FROM TAG WHERE TAG = 'Used'",
            [pid],
        )
        .unwrap();
    });

    let v = get(&st, "/api/tags").await.unwrap();
    let tag = &v["tags"][0];
    assert_eq!(tag["label"], json!("Used"));
    assert_eq!(tag["paper_count"], json!(1));
}

#[tokio::test]
async fn create_upserts_and_shows_up_in_list() {
    let st = state();
    let v = send(&st, "POST", "/api/tags", Some(json!({ "label": "Nets" })))
        .await
        .unwrap();
    let id = v["tag_id"].as_i64().unwrap();
    assert_eq!(v["label"], json!("Nets"));
    // Second create of the same label returns the same id, not a duplicate.
    let again = send(&st, "POST", "/api/tags", Some(json!({ "label": "Nets" })))
        .await
        .unwrap();
    assert_eq!(again["tag_id"].as_i64().unwrap(), id);
    assert_eq!(
        get(&st, "/api/tags").await.unwrap()["tags"][0]["label"],
        json!("Nets")
    );
}

#[tokio::test]
async fn create_rejects_blank_label() {
    let err = send(
        &state(),
        "POST",
        "/api/tags",
        Some(json!({ "label": "  " })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn delete_removes_the_tag_and_404s_when_unknown() {
    let st = state();
    let id = send(&st, "POST", "/api/tags", Some(json!({ "label": "Gone" })))
        .await
        .unwrap()["tag_id"]
        .as_i64()
        .unwrap();

    let v = send(&st, "DELETE", &format!("/api/tags/{id}"), None)
        .await
        .unwrap();
    assert_eq!(v, json!({ "deleted_tag_id": id, "deleted": id }));
    assert_eq!(get(&st, "/api/tags").await.unwrap(), json!({ "tags": [] }));

    let err = send(&st, "DELETE", &format!("/api/tags/{id}"), None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
}

#[tokio::test]
async fn delete_non_numeric_id_is_422() {
    let err = send(&state(), "DELETE", "/api/tags/nope", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test]
async fn add_then_remove_paper_tags_round_trips() {
    let st = state();
    seed_paper(&st);

    let v = send(
        &st,
        "POST",
        "/api/papers/p1/tags",
        Some(json!({ "tags": ["a", "b"] })),
    )
    .await
    .unwrap();
    assert_eq!(v["source_id"], json!("p1"));
    assert_eq!(v["tags"], json!(["a", "b"]));

    let v = send(
        &st,
        "DELETE",
        "/api/papers/p1/tags",
        Some(json!({ "tags": ["a"] })),
    )
    .await
    .unwrap();
    assert_eq!(v["tags"], json!(["b"]));
}

#[tokio::test]
async fn paper_tags_on_unknown_paper_is_404() {
    let err = send(
        &state(),
        "POST",
        "/api/papers/missing/tags",
        Some(json!({ "tags": ["a"] })),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 404);
}

#[tokio::test]
async fn paper_tags_reject_an_empty_tag_list() {
    let st = state();
    seed_paper(&st);
    for method in ["POST", "DELETE"] {
        let err = send(
            &st,
            method,
            "/api/papers/p1/tags",
            Some(json!({ "tags": [] })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, 422, "method={method}");
    }
}

#[tokio::test]
async fn detail_lists_only_active_projects_with_the_label_nocase() {
    use linxiv_core::models::ProjectIn;
    use linxiv_core::service::project as svc_project;
    use linxiv_core::service::project_ops::ProjectDelete;
    use linxiv_core::storage::{
        db::{DeletedStatus, Now},
        query::DbStatement,
    };

    let st = state();
    fn mk(conn: &mut rusqlite::Connection, name: &str, tags: Vec<String>) -> i64 {
        svc_project::create(
            conn,
            &ProjectIn {
                name: name.into(),
                description: String::new(),
                color: None,
                tags,
                now: Default::default(),
            },
        )
        .unwrap()
    }
    let (tagged, trashed) = st.db.with(|conn| {
        let tagged = mk(conn, "kept", vec!["Neural".into()]);
        let trashed = mk(conn, "trashed", vec!["Neural".into()]);
        mk(conn, "untagged", vec![]);
        ProjectDelete {
            project_id: trashed,
            now: Now,
            status: DeletedStatus,
        }
        .row(conn)
        .unwrap();
        (tagged, trashed)
    });

    let v = get(&st, "/api/tags/nEuRaL").await.unwrap();
    assert_eq!(v["label"], json!("Neural"), "canonical stored casing");
    let ids: Vec<i64> = v["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_i64().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![tagged],
        "trashed ({trashed}) and untagged excluded"
    );
}

#[tokio::test]
async fn detail_unknown_label_falls_back_to_raw_label() {
    // No tag, no papers, no projects — canonical label is the raw segment.
    let v = get(&state(), "/api/tags/Neural%20Nets").await.unwrap();
    assert_eq!(
        v,
        json!({ "label": "Neural Nets", "papers": [], "projects": [] })
    );
}

#[tokio::test]
async fn paper_tag_list_and_labels_read_back_a_write() {
    let st = state();
    seed_paper(&st);
    let body = Some(json!({ "tags": [" b", "a", "A"] }));
    send(&st, "POST", "/api/papers/p1/tags", body)
        .await
        .unwrap();
    // A paper keeps insertion order; the label list is sorted.
    assert_eq!(
        get(&st, "/api/papers/p1/tags").await.unwrap(),
        json!({ "source_id": "p1", "tags": ["b", "a"], "paper_id": "p1" })
    );
    assert_eq!(
        get(&st, "/api/tag-labels").await.unwrap(),
        json!(["a", "b"])
    );
}

/// The history ops answer through `route()`: bad share ids 404, a diff needs `at`.
#[tokio::test]
async fn history_ops_answer_with_core_statuses() {
    let st = state();
    let err = send(&st, "GET", "/api/history/share/not%20an%20id", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
    let err = send(&st, "GET", "/api/history/library/diff", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
    let actor = send(&st, "GET", "/api/history/actor", None).await.unwrap();
    assert!(actor.as_object().unwrap().contains_key("actor"));
}
