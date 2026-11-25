//! Library stats — one receipt shared by route, CLI and MCP; core owns the
//! operation and the wire shape.

use crate::error::Result;
use crate::models::PaperDetails;
use crate::op::{register_op, Op};
use crate::service::paper_ops::{Category, PaperList};
use crate::service::tag::TagLabel;
use crate::storage::query::{self, DbCommand, DbStatement};
use clap::Args;
use junc_opt::Select;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Library counts and the 10 newest papers.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/stats", noun = library, verb = stats, run = stats, remote = Read, alias(stats),
     alias(mcp = get_stats))]
pub struct LibraryStats {}

/// `GET /api/stats` wire shape. `recent_papers` is the 10 newest latest-version
/// rows, full `PaperDetails`.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct Stats {
    pub paper_count: usize,
    pub tag_count: usize,
    pub category_count: usize,
    pub pdf_count: usize,
    pub recent_papers: Vec<PaperDetails>,
}

/// How many latest papers there are, and how many of them have a PDF.
#[derive(Select)]
#[table("latest_papers")]
#[columns("COUNT(*)", "COUNT(*) FILTER (WHERE has_pdf <> 0)")]
#[row((i64, i64))]
struct PaperCounts;

pub fn stats(conn: &Connection) -> Result<Stats> {
    let (paper_count, pdf_count) = PaperCounts.row(conn)?.unwrap_or_default();
    let tag_count = query::fetch::<TagLabel>(conn, [])?.len();
    let category_count = query::fetch::<Category>(conn, [])?.len();
    let recent = PaperList {
        limit: Some(10),
        ..Default::default()
    };
    let recent_papers = recent.rows(conn)?;
    Ok(Stats {
        paper_count: paper_count as usize,
        tag_count,
        category_count,
        pdf_count: pdf_count as usize,
        recent_papers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{db::open_in_memory, init_db};

    /// Pins the wire shape: exact keys, exact order (preserve_order surfaces
    /// rely on it), empty DB values.
    #[test]
    fn stats_wire_shape() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let v = serde_json::to_value(stats(&conn).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"{"paper_count":0,"tag_count":0,"category_count":0,"pdf_count":0,"recent_papers":[]}"#
        );
    }

    /// The SQL counts and LIMIT 10 recent list match the old
    /// whole-library-scan-then-truncate behavior.
    #[test]
    fn stats_counts_and_recent_ten() {
        let conn = open_in_memory().unwrap();
        init_db(&conn).unwrap();
        for i in 0..12i64 {
            conn.execute(
                "INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES (?1)",
                [format!("arxiv:p{i}")],
            )
            .unwrap();
            let fk = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, CATEGORY, HAS_PDF, SOURCE_FK) \
                 VALUES (?1, 1, ?2, 'cs.LG', ?3, ?4)",
                rusqlite::params![
                    format!("arxiv:p{i}"),
                    format!("P{i}"),
                    (i % 2 == 0) as i64,
                    fk
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED) VALUES (?1, ?2)",
                rusqlite::params![conn.last_insert_rowid(), format!("2024-01-{:02}", i + 1)],
            )
            .unwrap();
        }
        let s = stats(&conn).unwrap();
        assert_eq!(s.paper_count, 12);
        assert_eq!(s.pdf_count, 6);
        assert_eq!(s.category_count, 1);
        assert_eq!(s.recent_papers.len(), 10);
        // Newest published first — the same default ordering as the library list.
        assert_eq!(s.recent_papers[0].source_id, "arxiv:p11");
        assert_eq!(s.recent_papers[9].source_id, "arxiv:p2");
    }
}
