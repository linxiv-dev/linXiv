//! The trash ops (`linxiv_core::service::trash`) through `route()`.

use serde_json::Value;

use linxiv_core::service::paper as svc_paper;
use linxiv_core::service::project as svc_project;
use linxiv_core::service::project_ops::ProjectDelete;
use linxiv_core::storage::query::DbStatement;

use crate::route::ApiError;
use linxiv_core::op::Host;

use crate::route::testutil::{self, state};
use serde_json::json;

async fn req(st: &Host, method: &str, path: &str) -> Result<Value, ApiError> {
    crate::route::testutil::req(st, method, path, None).await
}

async fn force(st: &Host, path: &str) -> Result<Value, ApiError> {
    let body = Some(json!({ "force": true }));
    crate::route::testutil::req(st, "DELETE", path, body).await
}

#[tokio::test]
async fn trash_target_errors_match_the_route() {
    let st = state();
    let empty = req(&st, "GET", "/api/trash").await.unwrap();
    assert_eq!(empty, json!({ "papers": [], "projects": [] }));
    assert_eq!(
        serde_json::to_string(&empty).unwrap(),
        r#"{"papers":[],"projects":[]}"#
    );
    for (method, path, status) in [
        ("DELETE", "/api/trash/2204.00001", 404),
        ("POST", "/api/trash/2204.00001/restore", 404),
        ("DELETE", "/api/trash/projects/999", 404),
        ("DELETE", "/api/trash/projects/abc", 422),
        ("POST", "/api/trash/projects/abc/restore", 422),
    ] {
        let err = req(&st, method, path).await.unwrap_err();
        assert_eq!(err.status, status, "{method} {path}");
    }
}

use linxiv_core::models::Status;

/// An active project named `name`, created directly.
fn project(st: &Host, name: &str) -> i64 {
    st.db.with(|conn| testutil::project(conn, name, vec![]))
}

/// Create a project then soft-delete it (trash), returning its id.
fn trashed_project(st: &Host) -> i64 {
    let id = project(st, "Trashed");
    st.db
        .with(|conn| ProjectDelete { project_id: id }.row(conn).unwrap());
    id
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
async fn project_restore_and_hard_delete_move_the_status() {
    let st = state();
    let restore = trashed_project(&st);
    let delete = trashed_project(&st);
    assert_eq!(get_status(&st, restore), Some(Status::Deleted));

    let v = req(
        &st,
        "POST",
        &format!("/api/trash/projects/{restore}/restore"),
    )
    .await
    .unwrap();
    assert_eq!(v, json!({ "ok": true, "restored_project_id": restore }));
    assert_eq!(get_status(&st, restore), Some(Status::Active));

    let v = req(&st, "DELETE", &format!("/api/trash/projects/{delete}"))
        .await
        .unwrap();
    assert_eq!(v, json!({ "ok": true, "hard_deleted_project_id": delete }));
    assert_eq!(get_status(&st, delete), None);
}

/// The permanent-loss guard: an active (never-trashed) project must survive
/// both trash endpoints.
#[tokio::test]
async fn active_project_is_rejected_by_both_trash_endpoints() {
    let st = state();
    let id = project(&st, "Active");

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
    let st = state();
    let id = project(&st, "Active");
    testutil::save_paper(&st, "arxiv:1");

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

/// A trashed `doi:` paper with no PDF hard-deletes cleanly (was "not found").
#[tokio::test]
async fn hard_delete_trashed_paper_without_pdf() {
    let st = state();
    testutil::save_paper(&st, "doi:10.1/x");
    req(&st, "DELETE", "/api/papers/doi:10.1%2Fx")
        .await
        .unwrap();
    let v = req(&st, "DELETE", "/api/trash/doi:10.1/x").await.unwrap();
    assert_eq!(v, json!({ "ok": true, "hard_deleted": "doi:10.1/x" }));
}
