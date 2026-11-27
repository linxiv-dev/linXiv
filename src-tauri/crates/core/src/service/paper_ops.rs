//! Paper operations: each op struct sits beside its run fn.

use std::convert::Infallible;
use std::path::PathBuf;
use std::str::FromStr;

use clap::Args;
use junc_opt::{FromRow, Select};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use ts_rs::TS;

use crate::config;
use crate::error::{CoreError, Result};
use crate::models::{PaperDetails, PaperDetailsAll, Status};
use crate::op::{register_op, Host, Op};
use crate::service::db_admin::Db;
use crate::service::paper::{
    self, DeletedPaperReceipt, DoiCandidates, DoiVersionCandidate, FullTextPending,
    FullTextReceipt, GivenId, PaperRef, PaperSort, PaperVersionMeta, PaperVersionsResponse,
    RepairFields,
};
use crate::service::paper_merge::{self};
use crate::service::pdf_ops::{check_version, version_rule};
use crate::service::project::{self, RemovedFromProjects};
use crate::storage::queries::search::{like_pattern, match_expr};
use crate::storage::query::{DbCommand, DbStatement};

/// A paper on the wire: its source id (a bare id resolves) or, all digits, its source_fk.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
#[serde(from = "RawKey")]
#[schemars(with = "String")]
pub struct PaperKey(pub String);

#[derive(Deserialize)]
#[serde(untagged)]
enum RawKey {
    Id(String),
    Fk(i64),
}

impl FromStr for PaperKey {
    type Err = Infallible;
    fn from_str(s: &str) -> std::result::Result<Self, Infallible> {
        Ok(PaperKey(s.to_string()))
    }
}

impl From<RawKey> for PaperKey {
    fn from(raw: RawKey) -> Self {
        PaperKey(match raw {
            RawKey::Id(s) => s,
            RawKey::Fk(n) => n.to_string(),
        })
    }
}

impl PaperKey {
    /// The paper root's source_fk; `PaperNotFound` when no root matches.
    pub fn source_fk(&self, conn: &Connection) -> Result<i64> {
        let raw = self.0.trim();
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return paper::resolve_source_fk(conn, raw);
        }
        let fk = raw.parse::<i64>().ok();
        match fk {
            Some(fk)
                if paper::RootByFk { source_fk: fk }
                    .scalar::<String>(conn)?
                    .is_some() =>
            {
                Ok(fk)
            }
            _ => Err(CoreError::PaperNotFound(raw.to_string())),
        }
    }
}

/// The library's papers (latest versions), sorted and paged.
// By design a bare array on every surface: weblx reads `list` that way.
// `paper_id` breaks ties so paging is stable. Oldest-first leads with an extra term
// so undated papers sink; `idx_paper_meta_published_dated` indexes that exact
// expression: change one and the other must follow.
#[derive(Op, Select, Args, Default, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/papers", remote = Read, alias(list), alias(mcp = list_papers))]
#[dynamic]
#[table("latest_papers")]
#[row(PaperDetails)]
#[filter("source_fk IN (SELECT SOURCE_FK FROM PROJECT_TO_PAPER WHERE PROJECT_FK = :project)")]
pub struct PaperList {
    /// Most papers to return; all when absent.
    #[arg(long)]
    #[limit]
    pub limit: Option<i64>,
    /// Papers to skip, for paging.
    #[arg(long, default_value_t)]
    #[serde(default)]
    #[ts(as = "Option<i64>", optional)]
    #[offset]
    pub offset: i64,
    /// Only papers with this primary category.
    #[arg(long)]
    pub category: Option<String>,
    /// Only papers in this project.
    #[arg(long)]
    pub project: Option<i64>,
    /// Sort metric.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    #[ts(as = "Option<PaperSort>", optional)]
    #[order_by(
        (PaperSort::Published, None | Some(SortDir::Desc)) => "published DESC, paper_id DESC",
        (PaperSort::Published, Some(SortDir::Asc)) =>
            "(published > '0001-01-01') DESC, published ASC, paper_id ASC",
        (PaperSort::Added, None | Some(SortDir::Desc)) => "source_fk DESC, paper_id DESC",
        (PaperSort::Added, Some(SortDir::Asc)) => "source_fk ASC, paper_id ASC",
        (PaperSort::Title, Some(SortDir::Desc)) => "title COLLATE NOCASE DESC, paper_id DESC",
        (PaperSort::Title, None | Some(SortDir::Asc)) =>
            "title COLLATE NOCASE ASC, paper_id ASC",
    )]
    pub sort: PaperSort,
    /// Sort direction; newest first for dates, A to Z for titles when absent.
    #[arg(long, value_enum)]
    #[serde(default, alias = "desc", deserialize_with = "dir_or_desc")]
    #[order_by]
    pub dir: Option<SortDir>,
}

/// [`PaperList`] sort direction.
#[derive(Clone, Copy, Debug, clap::ValueEnum, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum SortDir {
    Asc,
    Desc,
}

/// `dir`, or the bool the old `desc` argument held.
fn dir_or_desc<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<SortDir>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Dir(SortDir),
        Desc(bool),
    }
    Ok(Option::<Raw>::deserialize(d)?.map(|raw| match raw {
        Raw::Dir(dir) => dir,
        Raw::Desc(true) => SortDir::Desc,
        Raw::Desc(false) => SortDir::Asc,
    }))
}

/// Sorted distinct primary categories across the library.
#[derive(Op, Select, Serialize, JsonSchema, TS)]
#[op(GET "/api/categories", remote = Read, alias(categories), alias(mcp = list_categories))]
#[table("latest_papers")]
#[filter("category IS NOT NULL")]
#[group_by("category")]
#[order_by("category")]
#[serde(transparent)]
#[schemars(inline, description = "")]
#[ts(type = "string", rename = "string")]
pub struct Category {
    pub category: String,
}

#[derive(FromRow, Serialize, JsonSchema, TS)]
#[table("papers")]
#[serde(transparent)]
#[schemars(inline, description = "")]
#[ts(type = "string", rename = "string")]
pub struct SavedId {
    pub source_id: String,
}

/// Which of the given stored ids the library holds active, echoed verbatim.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/saved", verb = saved, remote = Read,
     reply = SavedSourceIds { saved_source_ids })]
#[table("papers")]
#[row(SavedId)]
#[group_by("source_id")]
pub struct PaperSaved {
    /// Stored ids, e.g. "arxiv:2204.12985"; comma-separated in a query string.
    #[arg(required = true, num_args = 1..)]
    #[serde(default, deserialize_with = "crate::op::comma_list")]
    #[ts(as = "Option<Vec<String>>", optional)]
    #[column("source_id")]
    pub source_ids: Vec<String>,
}

/// Every stored version of a paper, with full details.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/{source_id}/versions", verb = versions, run =
         match (Newest { source_id: p.source_id.clone() }).row(conn)? {
             Some(newest) => Ok(PaperDetailsAll { versions: p.rows(conn)?, ..newest }),
             None => Err(CoreError::PaperNotFound(p.source_id.0.clone())),
         }, remote = Read,
     alias(mcp = get_paper_versions))]
#[table("papers")]
#[row(PaperDetails)]
#[order_by("version")]
pub struct PaperVersions {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    #[first_of("PAPER_ROOTS.SOURCE_ID")]
    pub source_id: GivenId,
}

#[derive(Select)]
#[table("papers")]
#[row(PaperDetailsAll)]
#[order_by("version DESC")]
struct Newest {
    #[first_of("PAPER_ROOTS.SOURCE_ID")]
    source_id: GivenId,
}

/// A paper's stored versions as scalars, oldest first.
#[junc_opt::internal]
#[derive(Op, Select, Args, Clone, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/sfk/{paper}/versions", verb = version_list, run = {
         let source_fk = p.paper.source_fk(conn)?;
         let versions = PaperVersionList { source_fk, ..p.clone() }.rows(conn)?;
         match versions.last() {
             Some(latest) => Ok(PaperVersionsResponse {
                 source_id: latest.source_id.clone(),
                 latest_version: latest.version,
                 versions,
             }),
             None => Err(CoreError::PaperNotFound(p.paper.0.clone())),
         }
     },
     remote = Read)]
#[table("papers")]
#[row(PaperVersionMeta)]
#[order_by("version")]
pub struct PaperVersionList {
    /// Source id or numeric source_fk.
    #[skip]
    pub paper: PaperKey,
    #[internal]
    pub source_fk: i64,
}

/// A paper's details, latest version.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/{source_id}", remote = Read, alias(mcp = get_paper))]
#[table("latest_papers")]
#[row(PaperDetails)]
pub struct PaperGet {
    /// Paper source id, e.g. "arxiv:2204.12985"; a bare id resolves.
    #[serde(alias = "paper_id")]
    #[first_of("PAPER_ROOTS.SOURCE_ID")]
    pub source_id: GivenId,
}

/// A paper by key, at `version` or its latest.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/papers/sfk/{paper}", verb = get_version, run = get_version, remote = Read)]
pub struct PaperGetVersion {
    /// Source id or numeric source_fk.
    pub paper: PaperKey,
    /// Stored version number (>= 1).
    #[arg(long = "version")]
    pub version: Option<i64>,
}

pub fn get_version(conn: &Connection, p: &PaperGetVersion) -> Result<PaperDetails> {
    check_version(p.version)?;
    let missing = || CoreError::PaperNotFound(p.paper.0.clone());
    let source_fk = p.paper.source_fk(conn)?;
    let source_id = paper::RootByFk { source_fk }
        .scalar::<String>(conn)?
        .ok_or_else(missing)?;
    let found = crate::storage::queries::paper::get_paper(conn, &source_id, p.version)?;
    found.ok_or_else(|| match p.version {
        Some(version) => CoreError::NotFound(format!("Version {version} not stored")),
        None => missing(),
    })
}

/// Full-text search over the library: metadata, indexed TeX and notes.
// By design a bare array: weblx reads `paper search` that way.
// Each paper's best bm25 score (lower is better) over its TeX, any version's, and its
// notes; then, short of `limit`, those whose note has the text anywhere, the newest note
// first. A CTE keeps bm25() out of min(), which FTS5 refuses; papers_fts holds active
// roots only. A CROSS JOIN reads its left side first: no scan of NOTE or the library.
#[junc_opt::internal]
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/search", verb = search, run = search, remote = Read,
     alias(mcp = search_full_text))]
#[with(
    "found",
    "SELECT source_id AS paper, bm25(papers_fts) AS score \
     FROM papers_fts WHERE papers_fts MATCH :fts \
     UNION ALL \
     SELECT r.SOURCE_ID, bm25(notes_fts) FROM notes_fts \
     JOIN PAPER_ROOTS r ON r.SOURCE_FK = notes_fts.source_fk \
     WHERE notes_fts MATCH :fts AND r.STATUS = :active"
)]
#[with(
    "hits",
    "SELECT paper, 0 AS tier, score, NULL AS noted FROM found \
     UNION ALL \
     SELECT r.SOURCE_ID, 1, NULL, n.UPDATED_AT \
     FROM (SELECT COUNT(DISTINCT paper) AS papers \
     FROM found CROSS JOIN latest_papers ON source_id = paper) \
     CROSS JOIN NOTE n JOIN PAPER_ROOTS r ON r.SOURCE_FK = n.SOURCE_FK \
     WHERE papers < :limit AND r.STATUS = :active \
     AND (n.TITLE LIKE :pattern ESCAPE '\\' OR n.NOTE LIKE :pattern ESCAPE '\\')"
)]
#[with(
    "best",
    "SELECT paper, min(tier) AS tier, min(score) AS score, max(noted) AS noted \
     FROM hits CROSS JOIN latest_papers ON source_id = paper \
     GROUP BY paper ORDER BY 2, 3, 4 DESC LIMIT :limit"
)]
#[table("latest_papers")]
#[row(PaperDetails)]
#[join("best", "best.paper", "latest_papers.source_id")]
#[order_by("best.tier", "best.score", "best.noted DESC")]
#[bind(active = Status::Active)]
pub struct PaperSearch {
    /// Query, at least 3 non-whitespace characters.
    #[serde(alias = "query")]
    #[skip]
    pub q: String,
    /// Most results, 1 to 500.
    #[arg(long, default_value_t = search_limit())]
    #[serde(default = "search_limit")]
    #[ts(as = "Option<i64>", optional)]
    pub limit: i64,
    /// `q` in FTS5's syntax.
    #[internal]
    pub fts: String,
    /// `q` in LIKE's.
    #[internal]
    pub pattern: String,
}

fn search_limit() -> i64 {
    50
}

pub fn search(conn: &Connection, p: &PaperSearch) -> Result<Vec<PaperDetails>> {
    let q = p.q.trim();
    if q.chars().count() < 3 {
        return Err(CoreError::Validation(
            "Query must contain at least 3 non-whitespace characters".into(),
        ));
    }
    let search = PaperSearch {
        q: String::new(),
        limit: p.limit.clamp(1, 500),
        fts: match_expr(q),
        pattern: like_pattern(q),
    };
    search.rows(conn)
}

/// Soft-delete a paper into the trash.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/papers/{source_id}", run = {
         let source_id = paper::get_required(conn, &p.source_id)?.source_id;
         paper::delete(conn, &PaperRef::source(source_id.clone()))?;
         Ok(DeletedPaperReceipt { deleted: source_id })
     }, remote = Write, alias(mcp = delete_paper))]
pub struct PaperDelete {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
}

/// Overwrite a paper's metadata in place; its identity stays.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(PUT "/api/papers/sfk/{paper}", verb = repair, run = repair, remote = Write,
     alias(mcp = repair_paper))]
pub struct PaperRepair {
    /// Source id or numeric source_fk.
    #[serde(alias = "paper_id")]
    pub paper: PaperKey,
    #[serde(flatten)]
    #[command(flatten)]
    pub fields: RepairFields,
}

pub fn repair(conn: &mut Connection, p: &PaperRepair) -> Result<PaperDetails> {
    let source_fk = p.paper.source_fk(conn)?;
    let current = paper::get(conn, &PaperRef::SourceFk(source_fk))?
        .ok_or_else(|| CoreError::PaperNotFound(p.paper.0.clone()))?;
    // Date validated after the existence check, so a 404 wins over a 422.
    let meta =
        p.fields
            .clone()
            .into_metadata(current.source_id, current.version, current.source)?;
    paper::repair_paper(conn, source_fk, &meta)?;
    paper::get(conn, &PaperRef::SourceFk(source_fk))?
        .ok_or_else(|| CoreError::Internal("Repair failed".into()))
}

/// Merge a duplicate into this paper: its notes, annotations, memberships, tags,
/// missing versions and PDFs move over, then the duplicate is deleted.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/papers/sfk/{paper}/merge", verb = merge,
     run = host.db.with(|conn| paper_merge::merge_papers(conn, &host.pdf_dir, &p)),
     remote = Write, alias(mcp = merge_papers))]
pub struct PaperMerge {
    /// The paper that survives (source id or numeric source_fk).
    #[serde(alias = "winner_paper_id")]
    pub paper: PaperKey,
    /// The duplicate to merge away.
    #[serde(alias = "loser_paper_id")]
    pub loser: PaperKey,
}

/// Remove a paper from every project it is in.
// By design one key: the GUI passes a source_fk, the CLI a source id.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(DELETE "/api/papers/sfk/{paper}/projects", verb = remove_from_all_projects,
     resolve = p.paper.source_fk(conn), run = project::remove_paper_from_all_projects,
     reply = RemovedFromProjects { ok: true, removed_from_projects },
     remote = Write, alias(mcp = remove_paper_from_all_projects))]
pub struct PaperRemoveFromAllProjects {
    /// Source id or numeric source_fk.
    #[serde(alias = "paper_id")]
    pub paper: PaperKey,
}

/// Other papers sharing this paper's DOI: merge candidates.
// Empty without a DOI. Case-insensitive: sources case DOIs differently.
// ponytail: unindexed scan; fine at desktop-library scale, add a
// PAPER_META(DOI) index if this ever profiles hot.
#[junc_opt::internal]
#[derive(Op, Select, Args, Clone, Default, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/sfk/{paper}/doi-candidates", verb = doi_candidates,
     run = {
         let source_fk = p.paper.source_fk(conn)?;
         Ok(DoiCandidates {
             candidates: PaperDoiCandidates { source_fk, ..p.clone() }.rows(conn)?,
             paper_id: p.paper.0.clone(),
         })
     }, remote = Read, alias(mcp = find_doi_candidates))]
#[table("latest_papers")]
#[row(DoiVersionCandidate)]
#[filter("source_fk != :source_fk")]
#[filter(
    "doi = (SELECT own.doi FROM latest_papers own WHERE own.source_fk = :source_fk \
     AND own.doi != '') COLLATE NOCASE"
)]
pub struct PaperDoiCandidates {
    /// Source id or numeric source_fk.
    #[serde(alias = "paper_id")]
    #[skip]
    pub paper: PaperKey,
    #[internal]
    pub source_fk: i64,
}

/// Fetch a paper's full text from its source and index it for full-text search.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/papers/{source_id}/full-text", verb = fetch_source, run = fetch_source,
     remote = Provider, alias(mcp = fetch_full_text))]
pub struct PaperFetchSource {
    /// Paper source id; a bare id resolves.
    #[serde(alias = "paper_id")]
    pub source_id: String,
    /// Re-fetch even when the source was already indexed.
    #[arg(long)]
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub force: bool,
}

pub async fn fetch_source(host: Host, p: PaperFetchSource) -> Result<FullTextReceipt> {
    let found = host
        .db
        .with(|conn| paper::get_required(conn, &p.source_id))?;
    if found.downloaded_source && !p.force {
        return Ok(FullTextReceipt::already_indexed(&found));
    }
    ingest_full_text(&host.db, &found).await
}

/// Download, extract and store one paper's TeX: fetch outside the lock, commit under it.
pub async fn ingest_full_text(db: &Db, found: &PaperDetails) -> Result<FullTextReceipt> {
    let fetched = paper::fetch_full_text(found, &config::data_dir()).await?;
    db.with(|conn| fetched.commit(conn))
}

/// Set a paper's full text from a file and index it for full-text search.
// Closed: it reads a path on the serving machine.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(PUT "/api/papers/{source_id}/full-text", verb = set_text, run = set_text)]
pub struct PaperSetText {
    /// Paper source id; a bare id resolves.
    pub source_id: String,
    /// Text file to store (`-` reads stdin).
    pub file: PathBuf,
}

pub fn set_text(conn: &mut Connection, p: &PaperSetText) -> Result<FullTextReceipt> {
    let found = paper::get_required(conn, &p.source_id)?;
    let text = if p.file.as_os_str() == "-" {
        std::io::read_to_string(std::io::stdin())
    } else {
        std::fs::read_to_string(&p.file)
    }
    .map_err(crate::error::at_path(&p.file, CoreError::Validation))?;
    paper::set_supplied_full_text(conn, &found, text)
}

/// Backfill full-text search over stored papers whose source serves full text.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(POST "/api/papers/index-sources", verb = index_sources, run = index_sources,
     remote = Provider)]
pub struct PaperIndexSources {
    /// Stop after this many papers; each source paces its own fetches.
    #[arg(long, default_value_t = index_limit())]
    #[serde(default = "index_limit")]
    #[ts(as = "Option<usize>", optional)]
    pub limit: usize,
}

fn index_limit() -> usize {
    25
}

/// [`PaperIndexSources`] reply.
#[derive(Debug, Default, Serialize, JsonSchema, TS)]
pub struct IndexSourcesReport {
    pub pending: usize,
    pub attempted: usize,
    pub indexed: usize,
    pub skipped: usize,
    /// Work-list papers with no source URL; should stay 0.
    pub unfetchable: usize,
    pub failed: Vec<IndexFailure>,
}

/// One paper [`PaperIndexSources`] couldn't ingest.
#[derive(Debug, Serialize, JsonSchema, TS)]
pub struct IndexFailure {
    pub source_id: String,
    pub error: String,
}

/// Ingests the work list until `limit` papers were attempted; one failure never aborts.
pub async fn index_sources(host: Host, p: PaperIndexSources) -> Result<IndexSourcesReport> {
    let work_list = host
        .db
        .with(|conn| paper::full_text_backfill_candidates(conn))?;
    let mut report = IndexSourcesReport {
        pending: work_list.len(),
        ..Default::default()
    };
    for source_id in &work_list {
        if report.attempted >= p.limit {
            break;
        }
        let key = PaperRef::source(source_id.clone());
        let Ok(Some(found)) = host.db.with(|conn| paper::get(conn, &key)) else {
            continue; // deleted since the list was built
        };
        if paper::source_fetch_url(&found).is_err() {
            report.unfetchable += 1;
            continue;
        }
        report.attempted += 1;
        match ingest_full_text(&host.db, &found).await {
            Ok(r) if r.indexed => {
                report.indexed += 1;
                tracing::info!(
                    "[full-text] {}: {} chars",
                    found.source_id,
                    r.chars.unwrap_or(0)
                );
            }
            Ok(_) => report.skipped += 1,
            Err(e) => report.failed.push(IndexFailure {
                source_id: found.source_id.clone(),
                error: e.to_string(),
            }),
        }
    }
    Ok(report)
}

/// The stored papers whose source serves full text that is not indexed yet.
// Latest-version active papers with no full text whose id prefix and URL marker match
// one `served` pair, oldest first. GLOB, not LIKE: LIKE is ASCII-case-insensitive.
#[derive(Op, Select, Args, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
#[op(GET "/api/papers/full-text-pending", verb = full_text_pending, run = {
         let mut candidates: Vec<String> = p.scalars(conn)?;
         let pending = candidates.len() as i64;
         candidates.truncate(p.limit.map_or(usize::MAX, |n| n.max(0) as usize));
         Ok(FullTextPending { pending, candidates })
     }, remote = Read, alias(mcp = full_text_pending))]
#[table("latest_papers")]
#[columns("source_id")]
#[order_by("+published", "source_id")]
#[filter("COALESCE(downloaded_source, 0) = 0")]
#[filter(
    "EXISTS (WITH pair AS MATERIALIZED (SELECT (value ->> 0) || '*' AS ids, \
     '*' || (value ->> 1) || '*' AS urls FROM json_each(:served)) \
     SELECT 1 FROM pair WHERE source_id GLOB ids AND url GLOB urls)"
)]
#[bind(served = Self::list(&paper::full_text_served()))]
pub struct PaperFullTextPending {
    /// Most candidate ids to return; all when absent. `pending` counts the whole backlog.
    #[skip]
    #[arg(long)]
    pub limit: Option<i64>,
}

/// Splice hunks turning one stored version's TeX into another's.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/papers/{source_id}/full-text-diff", verb = full_text_diff,
     run = full_text_diff, remote = Read)]
pub struct PaperFullTextDiff {
    /// Paper source id.
    pub source_id: String,
    /// Version to diff from (>= 1).
    #[arg(long)]
    pub from: i64,
    /// Version to diff to (>= 1).
    #[arg(long)]
    pub to: i64,
}

/// [`PaperFullTextDiff`] reply.
#[derive(Serialize, JsonSchema, TS)]
pub struct FullTextDiffResponse {
    pub from_version: i64,
    pub to_version: i64,
    pub hunks: Vec<DiffHunk>,
}

/// Chars `pos..pos+delete_len` of the `from` text become `insert`; hunks ascend.
#[derive(Serialize, JsonSchema, TS)]
pub struct DiffHunk {
    pub pos: usize,
    pub delete_len: usize,
    pub insert: String,
}

pub fn full_text_diff(conn: &Connection, p: &PaperFullTextDiff) -> Result<FullTextDiffResponse> {
    for (key, v) in [("from", p.from), ("to", p.to)] {
        if v < 1 {
            return Err(CoreError::Validation(version_rule(key)));
        }
    }
    if p.from == p.to {
        return Err(CoreError::Validation(
            "from and to must be different versions".into(),
        ));
    }
    let body = |version: i64| -> Result<String> {
        let stored = paper::StoredText {
            source_id: &p.source_id,
            version,
        };
        (stored.scalar(conn)?.flatten())
            .filter(|t: &String| !t.is_empty())
            .ok_or_else(|| {
                CoreError::NotFound(format!(
                    "No stored full text for {} v{version}",
                    p.source_id
                ))
            })
    };
    let (from, to) = (body(p.from)?, body(p.to)?);
    Ok(FullTextDiffResponse {
        from_version: p.from,
        to_version: p.to,
        hunks: diff_hunks(&from, &to)?,
    })
}

/// Minimal splices turning `from` into `to`, via an ephemeral Automerge doc. Patch
/// indices address the doc mid-replay; `delta` maps them back into `from` chars.
fn diff_hunks(from: &str, to: &str) -> Result<Vec<DiffHunk>> {
    use automerge::{transaction::Transactable, AutoCommit, ObjType, PatchAction, TextEncoding};
    let am = |e: automerge::AutomergeError| CoreError::Internal(e.to_string());
    let mut doc = AutoCommit::new_with_encoding(TextEncoding::UnicodeCodePoint);
    let text = doc
        .put_object(automerge::ROOT, "text", ObjType::Text)
        .map_err(am)?;
    doc.update_text(&text, from).map_err(am)?;
    let heads_from = doc.get_heads();
    doc.update_text(&text, to).map_err(am)?;
    let heads_to = doc.get_heads();

    let mut hunks = Vec::new();
    let mut delta: i64 = 0;
    for patch in doc.diff(&heads_from, &heads_to) {
        match patch.action {
            PatchAction::SpliceText { index, value, .. } => {
                let insert = value.make_string();
                let inserted = insert.chars().count() as i64;
                hunks.push(DiffHunk {
                    pos: (index as i64 - delta) as usize,
                    delete_len: 0,
                    insert,
                });
                delta += inserted;
            }
            PatchAction::DeleteSeq { index, length } => {
                hunks.push(DiffHunk {
                    pos: (index as i64 - delta) as usize,
                    delete_len: length,
                    insert: String::new(),
                });
                delta -= length as i64;
            }
            _ => {}
        }
    }
    Ok(hunks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::PaperMetadata;
    use crate::op::Job;
    use crate::storage;

    #[test]
    fn remove_from_all_projects_replies_with_the_envelope() {
        let mut conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO PAPER_ROOTS (SOURCE_FK, SOURCE_ID, STATUS) VALUES (10, 'arxiv:1', 'active');
             INSERT INTO PROJECT (PROJECT_FK, NAME, STATUS, CREATED_AT, UPDATED_AT) VALUES
                 (1, 'A', 'active', '2024-01-01T00:00:00', '2024-01-01T00:00:00'),
                 (2, 'B', 'active', '2024-01-01T00:00:00', '2024-01-01T00:00:00');
             INSERT INTO PROJECT_TO_PAPER (PROJECT_FK, SOURCE_FK) VALUES (2, 10), (1, 10);",
        )
        .unwrap();
        let mut remove = |paper: &str| {
            let paper = PaperKey(paper.into());
            match PaperRemoveFromAllProjects::run(PaperRemoveFromAllProjects { paper }) {
                Job::Db(run) => run(&mut conn).map(|v| v.to_string()),
                _ => unreachable!(),
            }
        };
        let removed = r#"{"ok":true,"removed_from_projects":[2,1]}"#;
        assert_eq!(remove("arxiv:1").unwrap(), removed);
        let none = r#"{"ok":true,"removed_from_projects":[]}"#;
        assert_eq!(remove("10").unwrap(), none);
        assert!(matches!(remove("999"), Err(CoreError::PaperNotFound(_))));
    }

    #[tokio::test]
    async fn index_sources_never_touches_the_network() {
        let conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        let dir = std::env::temp_dir();
        let host = Host::new(Db::held(conn), dir.clone(), dir);
        // An arXiv paper with no /pdf/ URL has no tarball to fetch, so it is off the work list.
        let meta: PaperMetadata = serde_json::from_value(serde_json::json!({
            "source_id": "arxiv:nopdf", "version": 1, "title": "T", "authors": ["Alice"],
            "published": "2024-01-01", "summary": "s", "category": "cs.LG",
            "url": "http://arxiv.org/abs/2v1", "source": "arxiv",
        }))
        .unwrap();
        host.db
            .with(|conn| paper::save_paper_metadata(conn, &meta, None))
            .unwrap();
        let report = index_sources(host, PaperIndexSources { limit: 10 })
            .await
            .unwrap();
        let v = serde_json::to_value(report).unwrap();
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"{"pending":0,"attempted":0,"indexed":0,"skipped":0,"unfetchable":0,"failed":[]}"#
        );
    }

    #[test]
    fn deleting_a_trashed_paper_names_the_id_as_given() {
        let mut conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        let meta: PaperMetadata = serde_json::from_value(serde_json::json!({
            "source_id": "arxiv:2204.12985", "version": 1, "title": "T", "authors": ["A"],
            "published": "2024-01-01", "summary": "s", "category": "cs.LG",
            "url": "http://arxiv.org/abs/2204.12985v1", "source": "arxiv",
        }))
        .unwrap();
        paper::save_paper_metadata(&mut conn, &meta, None).unwrap();
        let mut delete = |id: &str| match PaperDelete::run(PaperDelete {
            source_id: id.into(),
        }) {
            crate::op::Job::Db(run) => run(&mut conn),
            _ => unreachable!(),
        };
        assert_eq!(delete("2204.12985").unwrap()["deleted"], "arxiv:2204.12985");
        let err = delete("2204.12985").unwrap_err();
        assert_eq!(
            err.to_string(),
            CoreError::PaperNotFound("2204.12985".into()).to_string()
        );
        // Trashed, then unknown: versions names the id as given too.
        for id in ["2204.12985", "9999.99999"] {
            let crate::op::Job::Db(run) = PaperVersions::run(PaperVersions {
                source_id: GivenId(id.into()),
            }) else {
                unreachable!()
            };
            let err = run(&mut conn).unwrap_err();
            assert_eq!(
                err.to_string(),
                CoreError::PaperNotFound(id.into()).to_string()
            );
        }
    }
}

#[cfg(test)]
mod wire_tests {
    use crate::models::PaperMetadata;
    use crate::service::paper;
    use crate::service::paper_ops::PaperList;
    use crate::storage::{self, query::DbCommand};
    use serde_json::json;

    /// `paper list` emits `PaperDetails` — pin the exact wire keys so a raw-row
    /// regression (JSON-string lists, 0/1 ints, created_at/updated_at extras,
    /// leaked full_text) can't come back.
    #[test]
    fn list_emits_paper_details_wire_shape() {
        let mut conn = storage::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        let meta: PaperMetadata = serde_json::from_value(json!({
            "source_id": "arxiv:1234.5678",
            "version": 1,
            "title": "T",
            "authors": ["Ada Lovelace", "Alan Turing"],
            "published": "2024-01-01",
            "summary": "s",
            "category": "cs.LG",
            "categories": ["cs.LG", "stat.ML"],
            "source": "arxiv",
        }))
        .unwrap();
        paper::save_paper_metadata(&mut conn, &meta, None).unwrap();
        paper::set_full_text(&mut conn, "arxiv:1234.5678", 1, "tex body").unwrap();

        let papers = PaperList::default().rows(&conn).unwrap();
        let row = serde_json::to_value(&papers[0]).unwrap();
        let keys: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "paper_id",
                "source_id",
                "version",
                "title",
                "summary",
                "published",
                "updated",
                "url",
                "doi",
                "category",
                "categories",
                "journal_ref",
                "comment",
                "authors",
                "tags",
                "has_pdf",
                "pdf_path",
                "source",
                "downloaded_source",
                "source_fk",
            ]
        );
        assert_eq!(row["authors"], json!(["Ada Lovelace", "Alan Turing"]));
        assert_eq!(row["has_pdf"], json!(false)); // bool, not 0/1
        assert_eq!(row["downloaded_source"], json!(true));
    }

    /// Seed a temp-dir library with a
    /// full-text paper and assert the hit comes back.
    #[test]
    fn local_search_finds_a_full_text_hit() {
        let dir =
            std::env::temp_dir().join(format!("linxiv-core-local-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut conn = storage::open(&dir.join("papers.db")).unwrap();
        storage::init_db(&conn).unwrap();

        let meta: PaperMetadata = serde_json::from_value(json!({
            "source_id": "arxiv:1234.5678",
            "version": 1,
            "title": "T",
            "authors": ["Ada Lovelace"],
            "published": "2024-01-01",
            "summary": "s",
            "category": "cs.LG",
            "source": "arxiv",
        }))
        .unwrap();
        paper::save_paper_metadata(&mut conn, &meta, None).unwrap();
        paper::set_full_text(&mut conn, "arxiv:1234.5678", 1, "the rare word zymurgy").unwrap();

        let hits = crate::test_support::search(&conn, "zymurgy").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source_id, "arxiv:1234.5678");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
