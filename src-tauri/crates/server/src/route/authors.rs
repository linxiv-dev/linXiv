//! The author ops (`linxiv_core::service::author`) through `route()`.

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::testutil::{req, state};
use linxiv_core::op::Host;

fn create_author(conn: &Connection, name: &str, orcid: Option<&str>) -> i64 {
    let sql = "INSERT INTO AUTHOR (AUTHOR_FULL_NAME, AUTHOR_ORCID) VALUES (?, ?)";
    conn.execute(sql, params![name, orcid]).unwrap();
    conn.last_insert_rowid()
}

// One PAPER version (with its PAPER_META row) under root `fk`; returns its id.
fn insert_paper(conn: &Connection, source: &str, version: i64, fk: i64, published: &str) -> i64 {
    conn.execute(
        "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, SOURCE_FK) VALUES (?, ?, 'T', ?)",
        params![source, version, fk],
    )
    .unwrap();
    let pid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED) VALUES (?, ?)",
        params![pid, published],
    )
    .unwrap();
    pid
}

fn author_ids(list: &Value) -> Vec<i64> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|a| a["author_id"].as_i64().unwrap())
        .collect()
}

/// An author's merge candidates, ORCID bucket plus name buckets.
async fn candidates(st: &Host, id: i64) -> Value {
    let path = format!("/api/authors/{id}/merge-candidates");
    req(st, "GET", &path, None).await.unwrap()
}

/// An author's detail row.
async fn detail(st: &Host, id: i64) -> Value {
    let path = format!("/api/authors/{id}");
    req(st, "GET", &path, None).await.unwrap()
}

/// Merge `duplicate_ids` into `canonical`, returning the receipt.
async fn merge(st: &Host, canonical: i64, duplicate_ids: Value) -> Value {
    let path = format!("/api/authors/{canonical}/merge");
    let body = Some(json!({ "duplicate_ids": duplicate_ids }));
    req(st, "POST", &path, body).await.unwrap()
}

/// Move or drop one author-paper link.
async fn link(st: &Host, method: &str, author: i64, paper: i64) -> Value {
    let path = format!("/api/authors/{author}/papers/{paper}");
    req(st, method, &path, None).await.unwrap()
}

// Two paper roots, each with one distinct author linked. Returns
// (canonical_author, dup_author, canonical_paper_id, dup_paper_id).
fn seed_two_authors_with_papers(conn: &mut Connection) -> (i64, i64, i64, i64) {
    let [pid1, pid2] =
        [("arxiv:1", "2024-01-01"), ("arxiv:2", "2024-01-02")].map(|(src, published)| {
            conn.execute("INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES (?)", [src])
                .unwrap();
            let fk = conn.last_insert_rowid();
            insert_paper(conn, src, 1, fk, published)
        });

    let canonical = create_author(conn, "Bob Stone", None);
    let dup = create_author(conn, "Bob Stone", None);
    for (author_id, paper_id) in [(canonical, pid1), (dup, pid2)] {
        let link = linxiv_core::service::author::AuthorLinkPaper {
            author_id,
            paper_id,
            author_index: Some(0),
        };
        linxiv_core::storage::query::DbStatement::execute(&link, conn).unwrap();
    }
    (canonical, dup, pid1, pid2)
}

#[tokio::test]
async fn merge_folds_duplicate_and_returns_merged_ids() {
    let st = state();
    let (canonical, dup, pid1, pid2) = st.db.with(seed_two_authors_with_papers);

    let resp = merge(&st, canonical, json!([dup])).await;

    assert_eq!(resp["merged_ids"], json!([dup]));
    assert_eq!(resp["canonical_id"], json!(canonical));
    assert_eq!(resp["paper_count"], json!(2));
    // Wire pin: the flattened detail keys come first, merged_ids stays last.
    let keys: Vec<&str> = resp
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys.first(), Some(&"author_id"));
    assert_eq!(keys.last(), Some(&"merged_ids"));
    let paper_ids: Vec<i64> = resp["papers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["paper_id"].as_i64().unwrap())
        .collect();
    assert!(paper_ids.contains(&pid1));
    assert!(paper_ids.contains(&pid2));

    // A bogus duplicate id is absent but still OK.
    let resp = merge(&st, canonical, json!([999_999])).await;
    assert_eq!(resp["merged_ids"], json!([]));
}

#[tokio::test]
async fn list_hides_authors_with_no_active_papers() {
    let st = state();
    assert_eq!(
        req(&st, "GET", "/api/authors", None).await.unwrap(),
        json!([])
    );
    // canonical: one active paper; dup: only paper about to be trashed.
    let (active, ..) = st.db.with(seed_two_authors_with_papers);
    st.db.with(|conn| {
        conn.execute(
            "UPDATE PAPER_ROOTS SET STATUS = 'deleted' WHERE SOURCE_ID = 'arxiv:2'",
            [],
        )
        .unwrap();
        // A hard-delete orphan (ADR-0009): AUTHOR row with no links at all.
        create_author(conn, "Ghost Author", None)
    });

    let resp = req(&st, "GET", "/api/authors", None).await.unwrap();
    assert_eq!(
        author_ids(&resp),
        vec![active],
        "trash-linked and orphan authors must not list"
    );
    let all = req(&st, "GET", "/api/authors?min_papers=0", None)
        .await
        .unwrap();
    assert_eq!(
        all.as_array().unwrap().len(),
        3,
        "min_papers=0 lists them all"
    );
}

#[tokio::test]
async fn merge_candidates_matches_same_orcid_only() {
    let st = state();
    let (a, b, c) = st.db.with(|conn| {
        let a = create_author(conn, "Alice Cole", Some("0000-1"));
        let b = create_author(conn, "A. Cole", Some("0000-1"));
        let c = create_author(conn, "Carl No-Orcid", None);
        (a, b, c)
    });

    let resp = candidates(&st, a).await;
    assert_eq!(author_ids(&resp["candidates"]), vec![b]);

    // No ORCID -> no candidates, not an error.
    let resp = candidates(&st, c).await;
    assert_eq!(resp["candidates"], json!([]));

    // An author with an ORCID but no name has no name bucket.
    let nameless = st.db.with(|conn| {
        conn.execute("INSERT INTO AUTHOR (AUTHOR_ORCID) VALUES ('0000-9')", [])
            .unwrap();
        conn.last_insert_rowid()
    });
    let resp = candidates(&st, nameless).await;
    assert_eq!(resp["name_candidates"], json!([]));
}

#[tokio::test]
async fn merge_candidates_splits_orcid_from_name_matches() {
    let st = state();
    let (target, orcid_twin, name_twin_a, name_twin_b) = st.db.with(|conn| {
        let target = create_author(conn, "Bob Stone", Some("0000-1"));
        // Same ORCID *and* same name -> must surface as ORCID only, not twice.
        let orcid_twin = create_author(conn, "Bob Stone", Some("0000-1"));
        let name_twin_b = create_author(conn, "bob stone", None); // NOCASE match
        let name_twin_a = create_author(conn, "Bob Stone", Some("0000-2"));
        create_author(conn, "Someone Else", None);
        (target, orcid_twin, name_twin_a, name_twin_b)
    });

    let resp = candidates(&st, target).await;
    assert_eq!(author_ids(&resp["candidates"]), vec![orcid_twin]);
    // Name bucket excludes self and the ORCID match; ordered by author_id.
    assert_eq!(
        author_ids(&resp["name_candidates"]),
        vec![name_twin_b.min(name_twin_a), name_twin_b.max(name_twin_a)]
    );
}

#[tokio::test]
async fn link_moves_a_paper_and_is_idempotent_on_existing_pairs() {
    let st = state();
    let (canonical, dup, pid1, pid2) = st.db.with(seed_two_authors_with_papers);

    // Reassign pid2 from dup to canonical: link, then unlink.
    link(&st, "POST", canonical, pid2).await;
    link(&st, "DELETE", dup, pid2).await;

    let canonical_detail = detail(&st, canonical).await;
    assert_eq!(canonical_detail["paper_count"], json!(2));
    let dup_detail = detail(&st, dup).await;
    // Unlike merge, the duplicate author survives — only the link moved.
    assert_eq!(dup_detail["paper_count"], json!(0));

    // Re-linking pid1, already canonical's, changes nothing.
    link(&st, "POST", canonical, pid1).await;
    assert_eq!(detail(&st, canonical).await["paper_count"], json!(2));
}

#[tokio::test]
async fn unlink_covers_every_version_of_the_root() {
    let st = state();
    let (canonical, _dup, pid1, _pid2) = st.db.with(seed_two_authors_with_papers);
    // A second version of paper 1: the author stays linked to v1's row only,
    // while the UI addresses the paper by the latest version's id.
    let pid1_v2 = st.db.with(|conn| {
        let fk: i64 = conn
            .query_row(
                "SELECT SOURCE_FK FROM PAPER WHERE PAPER_ID = ?",
                params![pid1],
                |r| r.get(0),
            )
            .unwrap();
        insert_paper(conn, "arxiv:1", 2, fk, "2024-02-01")
    });

    link(&st, "DELETE", canonical, pid1_v2).await;
    let detail = detail(&st, canonical).await;
    assert_eq!(detail["paper_count"], json!(0));
}

#[tokio::test]
async fn bad_requests_answer_with_core_statuses() {
    let st = state();
    let (canonical, _dup, pid1, _pid2) = st.db.with(seed_two_authors_with_papers);
    let author = format!("/api/authors/{canonical}");
    let missing = "/api/authors/999";
    let no_dups = Some(json!({ "duplicate_ids": [] }));
    for (method, path, body, status) in [
        ("POST", format!("{missing}/merge"), no_dups, 404),
        ("POST", format!("{missing}/papers/{pid1}"), None, 404),
        ("POST", format!("{author}/papers/999"), None, 404),
        ("DELETE", format!("{missing}/papers/{pid1}"), None, 404),
        ("DELETE", format!("{author}/papers/999"), None, 404),
        ("GET", format!("{missing}/merge-candidates"), None, 404),
        ("GET", "/api/authors/abc".into(), None, 422),
        ("DELETE", missing.into(), None, 404),
        ("DELETE", author.clone(), None, 409),
        ("PATCH", author, Some(json!({})), 422),
    ] {
        let err = req(&st, method, &path, body).await.unwrap_err();
        assert_eq!(err.status, status, "{method} {path}");
    }
    let err = req(&st, "GET", missing, None).await.unwrap_err();
    assert_eq!(
        (err.status, err.detail.as_str()),
        (404, "Author 999 not found")
    );
}

#[tokio::test]
async fn update_and_delete_reply_with_the_author_id() {
    let st = state();
    let (canonical, dup, _pid1, pid2) = st.db.with(seed_two_authors_with_papers);
    let resp = req(
        &st,
        "PATCH",
        &format!("/api/authors/{canonical}"),
        Some(json!({ "orcid": "0000-7" })),
    )
    .await
    .unwrap();
    assert_eq!(resp["orcid"], json!("0000-7"));
    assert_eq!(resp["updated_author_id"], json!(canonical));

    link(&st, "DELETE", dup, pid2).await;
    let resp = req(&st, "DELETE", &format!("/api/authors/{dup}"), None)
        .await
        .unwrap();
    assert_eq!(resp, json!({ "deleted_author_id": dup }));
}
