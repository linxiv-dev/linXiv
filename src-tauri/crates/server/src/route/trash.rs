//! The trash ops (`linxiv_core::service::trash`) through `route()`.

use serde_json::Value;

use linxiv_core::service::paper as svc_paper;
use linxiv_core::service::project as svc_project;
use linxiv_core::service::project_ops::ProjectDelete;
use linxiv_core::storage::{
    db::{DeletedStatus, Now},
    query::DbStatement,
};

use crate::route::ApiError;
use linxiv_core::op::Host;

use crate::route::testutil::state;
use serde_json::json;

async fn req(st: &Host, method: &str, path: &str) -> Result<Value, ApiError> {
    crate::route::testutil::req(st, method, path, None).await
}

async fn force(st: &Host, path: &str) -> Result<Value, ApiError> {
    let body = Some(json!({ "force": true }));
    crate::route::testutil::req(st, "DELETE", path, body).await
}

#[tokio::test]
async fn list_on_empty_db_wraps_empty_arrays() {
    let v = req(&state(), "GET", "/api/trash").await.unwrap();
    assert_eq!(v, json!({ "papers": [], "projects": [] }));
    assert_eq!(
        serde_json::to_string(&v).unwrap(),
        r#"{"papers":[],"projects":[]}"#
    );
}

#[tokio::test]
async fn hard_delete_unknown_source_is_404() {
    for method in ["DELETE", "POST"] {
        let path = match method {
            "POST" => "/api/trash/2204.00001/restore",
            _ => "/api/trash/2204.00001",
        };
        let err = req(&state(), method, path).await.unwrap_err();
        assert_eq!(err.status, 404);
    }
}

use linxiv_core::models::{ProjectIn, Status};

/// Create a project then soft-delete it (trash), returning its id.
fn trashed_project(st: &Host) -> i64 {
    st.db.with(|conn| {
        let id = svc_project::create(
            conn,
            &ProjectIn {
                name: "Trashed".into(),
                description: String::new(),
                color: None,
                tags: vec![],
                now: Default::default(),
            },
        )
        .unwrap();
        ProjectDelete {
            project_id: id,
            now: Now,
            status: DeletedStatus,
        }
        .row(conn)
        .unwrap();
        id
    })
}

fn get_status(st: &Host, id: i64) -> Option<Status> {
    st.db
        .with(|conn| {
            svc_project::ProjectById { project_fk: id }
                .row(conn)
                .unwrap()
        })
        .map(|d| d.status)
}

#[tokio::test]
async fn project_hard_delete_removes_it() {
    let st = state();
    let id = trashed_project(&st);
    let v = req(&st, "DELETE", &format!("/api/trash/projects/{id}"))
        .await
        .unwrap();
    assert_eq!(v, json!({ "ok": true, "hard_deleted_project_id": id }));
    // Gone from the DB entirely.
    assert_eq!(get_status(&st, id), None);
}

#[tokio::test]
async fn project_restore_reactivates_it() {
    let st = state();
    let id = trashed_project(&st);
    assert_eq!(get_status(&st, id), Some(Status::Deleted));
    let v = req(&st, "POST", &format!("/api/trash/projects/{id}/restore"))
        .await
        .unwrap();
    assert_eq!(v, json!({ "ok": true, "restored_project_id": id }));
    assert_eq!(get_status(&st, id), Some(Status::Active));
}

/// The permanent-loss guard: an active (never-trashed) project must survive
/// both trash endpoints.
#[tokio::test]
async fn active_project_is_rejected_by_both_trash_endpoints() {
    let st = state();
    let id = st.db.with(|conn| {
        svc_project::create(
            conn,
            &ProjectIn {
                name: "Active".into(),
                description: String::new(),
                color: None,
                tags: vec![],
                now: Default::default(),
            },
        )
        .unwrap()
    });

    for (method, path) in [
        ("DELETE", format!("/api/trash/projects/{id}")),
        ("POST", format!("/api/trash/projects/{id}/restore")),
    ] {
        let err = req(&st, method, &path).await.unwrap_err();
        assert_eq!(err.status, 400);
    }
    assert_eq!(get_status(&st, id), Some(Status::Active));
}

/// `force` skips the trash guard; without it an active project is 400,
/// an active paper 404 (core's `require_trashed` wording), and both untouched.
#[tokio::test]
async fn force_skips_the_trash_guard() {
    use linxiv_core::models::PaperMetadata;
    let st = state();
    let id = st.db.with(|conn| {
        svc_project::create(
            conn,
            &ProjectIn {
                name: "Active".into(),
                description: String::new(),
                color: None,
                tags: vec![],
                now: Default::default(),
            },
        )
        .unwrap()
    });
    let meta: PaperMetadata = serde_json::from_value(json!({
        "source_id": "arxiv:1",
        "version": 1,
        "title": "T",
        "authors": ["A"],
        "published": "2024-01-01",
        "summary": "S",
    }))
    .unwrap();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta, None).unwrap());

    let proj = format!("/api/trash/projects/{id}");
    assert_eq!(req(&st, "DELETE", &proj).await.unwrap_err().status, 400);
    assert_eq!(
        req(&st, "DELETE", "/api/trash/arxiv:1")
            .await
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(get_status(&st, id), Some(Status::Active));

    let v = force(&st, &proj).await.unwrap();
    assert_eq!(v, json!({ "ok": true, "hard_deleted_project_id": id }));
    assert_eq!(get_status(&st, id), None);
    let v = force(&st, "/api/trash/arxiv:1").await.unwrap();
    assert_eq!(v, json!({ "ok": true, "hard_deleted": "arxiv:1" }));
    assert!(st
        .db
        .with(|conn| svc_paper::resolve_source_fk(conn, "arxiv:1").is_err()));
    // Missing stays 404 even with force.
    let err = force(&st, "/api/trash/arxiv:1").await.unwrap_err();
    assert_eq!(err.status, 404);
}

#[tokio::test]
async fn missing_project_is_404() {
    let err = req(&state(), "DELETE", "/api/trash/projects/999")
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);
}

#[tokio::test]
async fn project_non_integer_id_is_422() {
    for (method, path) in [
        ("DELETE", "/api/trash/projects/abc"),
        ("POST", "/api/trash/projects/abc/restore"),
    ] {
        let err = req(&state(), method, path).await.unwrap_err();
        assert_eq!(err.status, 422);
    }
}

/// A trashed `doi:` paper with no PDF hard-deletes cleanly (was "not found").
#[tokio::test]
async fn hard_delete_trashed_paper_without_pdf() {
    use linxiv_core::models::PaperMetadata;
    let st = state();
    let meta: PaperMetadata = serde_json::from_value(json!({
        "source_id": "doi:10.1/x",
        "version": 1,
        "title": "T",
        "authors": ["A"],
        "published": "2024-01-01",
        "summary": "S",
    }))
    .unwrap();
    st.db
        .with(|conn| svc_paper::save_paper_metadata(conn, &meta, None).unwrap());
    req(&st, "DELETE", "/api/papers/doi:10.1%2Fx")
        .await
        .unwrap();
    let v = req(&st, "DELETE", "/api/trash/doi:10.1/x").await.unwrap();
    assert_eq!(v, json!({ "ok": true, "hard_deleted": "doi:10.1/x" }));
}
