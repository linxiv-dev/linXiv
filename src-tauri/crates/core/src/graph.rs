//! The Knowledge Graph payload — one typed answer for `GET /api/graph`. Every
//! derivation the canvas needs is computed here; the frontend keeps only what
//! the DOM owns: filter matching (non-matches stay drawn as ghosts, so it
//! cannot be a WHERE clause), the force layout, and painting. Author nodes are
//! keyed by AUTHOR_FK — the free-text `PAPER_META.AUTHORS` cache goes stale on
//! rename/merge and would split one person across nodes.

use std::collections::{BTreeMap, HashMap, HashSet};

use clap::Args;
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::Result;
use crate::models::{color_to_hex, Status};
use crate::op::{register_op, Op};
use crate::service::paper_ops::Category;
use crate::service::project;
use crate::service::tag::TagLabel;
use crate::storage::queries::graph::{GraphPapers, PaperAuthor, PaperAuthors};
use crate::storage::queries::tag::READING_LIST_TAG;
use crate::storage::query::{self, DbCommand, DbStatement};

pub use crate::storage::queries::graph::{GraphAuthor, GraphPaper};

const DEFAULT_PROJECT_COLOR: &str = "#5b8dee";

/// The one normalization every tag comparison in the graph goes through: TRIM +
/// lowercase (idx_tag_label_unique is NOCASE; `PAPER_META.TAGS` is stored verbatim).
/// Public: the frontend must fold typed filter text the same way before comparing
/// against [`GraphPaper::tag_keys`].
pub fn norm_tag(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// The node id for a tag, from its normalized key.
fn tag_node_id(key: &str) -> String {
    format!("tag::{key}")
}

/// One tag carried by at least one paper on the canvas.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct GraphTag {
    /// `tag::<key>`.
    pub id: String,
    /// [`norm_tag`] of the label — the key a tag filter row matches on.
    pub key: String,
    /// `TAG.TAG`, the spelling the Tags page shows; a tag `TagLabel` omits
    /// (the reading-list marker) keeps the paper's own casing.
    pub label: String,
    pub paper_count: usize,
}

/// Always paper → author or paper → tag; both ends are node ids.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct GraphEdge {
    pub source: String,
    pub target: String,
}

/// An active project, as the Projects / Project Tags filters see it.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct GraphProject {
    pub id: i64,
    pub name: String,
    /// Always set: falls back to the app's default accent for a project with
    /// no colour of its own.
    pub color: String,
    /// `PROJECT_TO_TAG` labels, ordered by label, with the reserved reading-list
    /// marker removed — bookkeeping nobody typed, filtered out on every surface.
    pub tags: Vec<String>,
    /// Whether any paper on THIS canvas belongs to the project — an active project
    /// with no drawn paper can only empty the canvas, so the frontend narrows what it OFFERS.
    pub on_graph: bool,
}

/// Everything the Knowledge Graph page needs, in one answer — one request on
/// one connection cannot half-fail.
#[derive(Debug, Clone, Serialize, JsonSchema, TS)]
pub struct GraphView {
    pub papers: Vec<GraphPaper>,
    pub authors: Vec<GraphAuthor>,
    pub tags: Vec<GraphTag>,
    pub edges: Vec<GraphEdge>,
    /// Distinct `latest_papers.category`, for the Category box.
    pub categories: Vec<String>,
    pub projects: Vec<GraphProject>,
}

/// The whole Knowledge Graph payload in one answer
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/graph", verb = get, remote = Read,
     run = graph_view(conn, p.exclude_single_authors))]
pub struct GraphGet {
    /// Drop authors linked to only one paper.
    #[arg(long)]
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub exclude_single_authors: bool,
}

/// Build the whole `GET /api/graph` answer.
pub fn graph_view(conn: &Connection, exclude_single_authors: bool) -> Result<GraphView> {
    let mut papers = GraphPapers.rows(conn)?;

    // Canonical tag spellings, indexed by key. `TagLabel` walks the TAG
    // table, so this answers for tags no paper carries too — the narrowing
    // below is what keeps those out of the payload.
    let canonical: HashMap<String, String> = query::fetch::<TagLabel>(conn, [])?
        .into_iter()
        .map(|t| (norm_tag(&t.label), t.label.trim().to_string()))
        .collect();

    // paper SOURCE_FK -> its active project ids.
    let active = project::Projects {
        status: Some(Status::Active),
        ..Default::default()
    }
    .rows(conn)?;
    let mut paper_to_projects: HashMap<i64, Vec<i64>> = HashMap::new();
    for proj in &active {
        for &sfk in &proj.source_fks {
            paper_to_projects.entry(sfk).or_default().push(proj.id);
        }
    }

    let (authors_by_paper, mut authors) = author_rows(conn, exclude_single_authors)?;

    let mut edges: Vec<GraphEdge> = Vec::new();
    // key -> (display label, paper count). BTreeMap so tag nodes come out in a
    // stable, sorted order rather than first-seen order.
    let mut tag_acc: BTreeMap<String, (String, usize)> = BTreeMap::new();
    // Author node id -> papers joined to it, counted from the edges actually
    // emitted (so it is a degree on THIS canvas, not a library-wide total).
    let mut author_degree: HashMap<String, usize> = HashMap::new();
    let mut on_graph_projects: HashSet<i64> = HashSet::new();

    for paper in &mut papers {
        let mut projects: Vec<i64> = paper_to_projects
            .get(&paper.source_fk)
            .cloned()
            .unwrap_or_default();
        projects.sort_unstable();
        projects.dedup();
        on_graph_projects.extend(projects.iter().copied());
        paper.project_ids = projects;

        // Tags: normalize, drop blanks, dedup on the key, and resolve the
        // display spelling — the TAG table's casing wins where it has one.
        for raw in std::mem::take(&mut paper.tags) {
            let key = norm_tag(&raw);
            if key.is_empty() || paper.tag_keys.contains(&key) {
                continue;
            }
            let label = canonical
                .get(&key)
                .cloned()
                .unwrap_or_else(|| raw.trim().to_string());
            let entry = tag_acc.entry(key.clone()).or_insert((label.clone(), 0));
            entry.1 += 1;
            edges.push(GraphEdge {
                source: paper.id.clone(),
                target: tag_node_id(&key),
            });
            paper.tags.push(label);
            paper.tag_keys.push(key);
        }

        for author in authors_by_paper.get(&paper.source_fk).into_iter().flatten() {
            paper.author_keys.push(author.label.to_lowercase());
            *author_degree.entry(author.id.clone()).or_insert(0) += 1;
            edges.push(GraphEdge {
                source: paper.id.clone(),
                target: author.id.clone(),
            });
        }
    }

    for author in &mut authors {
        author.paper_count = author_degree.get(&author.id).copied().unwrap_or(0);
    }
    // An author whose every paper left the canvas has no edge to stand on; the
    // SQL cannot produce one, but the invariant is worth holding explicitly.
    authors.retain(|a| a.paper_count > 0);

    let tags = tag_acc
        .into_iter()
        .map(|(key, (label, paper_count))| GraphTag {
            id: tag_node_id(&key),
            key,
            label,
            paper_count,
        })
        .collect();

    let mut projects: Vec<GraphProject> = active
        .into_iter()
        .map(|p| GraphProject {
            id: p.id,
            name: p.name,
            color: p
                .color
                .map(color_to_hex)
                .unwrap_or_else(|| DEFAULT_PROJECT_COLOR.to_string()),
            tags: p
                .project_tags
                .into_iter()
                .filter(|t| !t.eq_ignore_ascii_case(READING_LIST_TAG))
                .collect(),
            on_graph: on_graph_projects.contains(&p.id),
        })
        .collect();
    projects.sort_by_key(|p| p.id);

    Ok(GraphView {
        papers,
        authors,
        tags,
        edges,
        categories: query::fetch::<Category>(conn, [])?
            .into_iter()
            .map(|c| c.category)
            .collect(),
        projects,
    })
}

/// SOURCE_FK -> its authors, in author order.
type AuthorsByPaper = HashMap<i64, Vec<GraphAuthor>>;

/// Each paper's authors, and every distinct author. A person listed twice on one
/// paper appears once, so one edge per pair.
fn author_rows(
    conn: &Connection,
    exclude_single_authors: bool,
) -> Result<(AuthorsByPaper, Vec<GraphAuthor>)> {
    let rows = PaperAuthors {
        exclude_single_authors,
    }
    .rows(conn)?;
    let mut by_paper: AuthorsByPaper = HashMap::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut all = Vec::new();
    for PaperAuthor { source_fk, author } in rows {
        if seen.insert(author.author_id) {
            all.push(author.clone());
        }
        let list = by_paper.entry(source_fk).or_default();
        if !list.iter().any(|a| a.author_id == author.author_id) {
            list.push(author);
        }
    }
    Ok((by_paper, all))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{PaperMetadata, NO_PUBLISHED_DATE};
    use crate::service::author as svc_author;
    use crate::service::author::AuthorUpdate;
    use crate::service::paper::{self, PaperRef};
    use crate::service::paper_merge::merge_papers;
    use crate::service::paper_ops::{PaperKey, PaperMerge};
    use crate::storage;
    use crate::storage::db::{self, list_from_sql};

    /// Papers + authors + tags. Zero means no active paper — never "filtered down to nothing".
    fn node_count(v: &GraphView) -> usize {
        v.papers.len() + v.authors.len() + v.tags.len()
    }

    /// AUTHOR_FK for `name`, matched COLLATE NOCASE like `author_fk_for_name`.
    fn find_author_fk(conn: &Connection, name: &str) -> Option<i64> {
        let sql = "SELECT AUTHOR_FK FROM AUTHOR WHERE AUTHOR_FULL_NAME = ? COLLATE NOCASE";
        conn.query_row(sql, [name], |r| r.get(0)).ok()
    }

    /// `find_author_fk`, inserting the AUTHOR row when there is no match.
    fn author_fk(conn: &Connection, name: &str) -> i64 {
        if let Some(fk) = find_author_fk(conn, name) {
            return fk;
        }
        let ins = "INSERT INTO AUTHOR (AUTHOR_FULL_NAME) VALUES (?)";
        conn.execute(ins, [name]).unwrap();
        conn.last_insert_rowid()
    }

    /// The node id the graph emits for the author currently named `name`.
    fn author_id(conn: &Connection, name: &str) -> String {
        format!("author::{}", find_author_fk(conn, name).unwrap())
    }

    /// Seed one active paper, writing authors both ways the paper writer does: the
    /// `PAPER_META.AUTHORS` cache AND the PAPER_TO_AUTHOR links (COLLATE NOCASE reuse).
    fn seed_paper(conn: &Connection, source_id: &str, authors_json: &str, tags_json: &str) -> i64 {
        seed_paper_dated(conn, source_id, authors_json, tags_json, "2024-01-01")
    }

    fn seed_paper_dated(
        conn: &Connection,
        source_id: &str,
        authors_json: &str,
        tags_json: &str,
        published: &str,
    ) -> i64 {
        conn.execute(
            "INSERT INTO PAPER_ROOTS (SOURCE_ID) VALUES (?1)",
            [source_id],
        )
        .unwrap();
        let sfk: i64 = conn
            .query_row(
                "SELECT SOURCE_FK FROM PAPER_ROOTS WHERE SOURCE_ID = ?1",
                [source_id],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO PAPER (SOURCE_ID, VERSION, TITLE, CATEGORY, HAS_PDF, SOURCE_FK) \
             VALUES (?1, 1, 'T', 'cs.LG', 1, ?2)",
            rusqlite::params![source_id, sfk],
        )
        .unwrap();
        let pid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO PAPER_META (PAPER_ID, PUBLISHED, AUTHORS, TAGS, SUMMARY) \
             VALUES (?1, ?4, ?2, ?3, 'S')",
            rusqlite::params![pid, authors_json, tags_json, published],
        )
        .unwrap();
        let names: Vec<String> = list_from_sql(authors_json.into()).unwrap();
        for (i, name) in names.iter().enumerate() {
            let fk = author_fk(conn, name);
            // OR IGNORE mirrors write.rs: the unique link index drops a
            // same-author repeat (e.g. case-variant names) at insert time.
            let link = "INSERT OR IGNORE INTO PAPER_TO_AUTHOR (PAPER_ID, AUTHOR_FK, AUTHOR_INDEX) \
                        VALUES (?1, ?2, ?3)";
            conn.execute(link, [pid, fk, i as i64]).unwrap();
        }
        sfk
    }

    fn conn() -> Connection {
        let conn = db::open_in_memory().unwrap();
        storage::init_db(&conn).unwrap();
        conn
    }

    /// How many `source -> target` edges the payload carries.
    fn edge_count(v: &GraphView, source: &str, target: &str) -> usize {
        v.edges
            .iter()
            .filter(|e| e.source == source && e.target == target)
            .count()
    }

    #[test]
    fn view_has_paper_author_tag_nodes_and_edges() {
        let conn = conn();
        let sfk = seed_paper(
            &conn,
            "arxiv:2204.1",
            r#"["Ada Lovelace","Alan Turing"]"#,
            r#"["ML","nlp"]"#,
        );

        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.papers.len(), 1);
        assert_eq!(v.authors.len(), 2);
        assert_eq!(v.tags.len(), 2);
        assert_eq!(node_count(&v), 5);

        let paper = &v.papers[0];
        assert_eq!(paper.id, sfk.to_string());
        assert_eq!(paper.source_fk, sfk);
        assert_eq!(paper.project_ids, Vec::<i64>::new());
        assert!(paper.has_pdf);
        // Author names ride on the paper, lowercased, in the paper's own order —
        // the Author filter matches this without walking a single edge.
        assert_eq!(paper.author_keys, ["ada lovelace", "alan turing"]);

        let ada_fk = find_author_fk(&conn, "Ada Lovelace").unwrap();
        let ada = v.authors.iter().find(|a| a.author_id == ada_fk).unwrap();
        assert_eq!(ada.label, "Ada Lovelace");
        assert_eq!(ada.id, format!("author::{ada_fk}"));
        assert_eq!(ada.paper_count, 1);
        assert_eq!(edge_count(&v, &paper.id, &ada.id), 1);

        // Tag nodes are keyed on the normalized label; both keys and display
        // spellings ride on the paper in the same order.
        assert_eq!(paper.tag_keys, ["ml", "nlp"]);
        let ml = v.tags.iter().find(|t| t.key == "ml").unwrap();
        assert_eq!(ml.id, "tag::ml");
        assert_eq!(ml.paper_count, 1);
        assert_eq!(edge_count(&v, &paper.id, "tag::ml"), 1);
    }

    #[test]
    fn tag_label_follows_the_tag_table_not_the_papers_casing() {
        let conn = conn();
        // The TAG table holds "ML"; this paper's own metadata spells it "ml ".
        conn.execute("INSERT INTO TAG (TAG) VALUES ('ML')", [])
            .unwrap();
        seed_paper(&conn, "arxiv:1", "[]", r#"["ml "]"#);

        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.tags.len(), 1);
        assert_eq!(v.tags[0].key, "ml");
        // Canvas chip and filter dropdown now agree — both read TAG.TAG.
        assert_eq!(v.tags[0].label, "ML");
        assert_eq!(v.papers[0].tags, ["ML"]);
        assert_eq!(v.papers[0].tag_keys, ["ml"]);
    }

    #[test]
    fn tag_the_tag_table_cannot_answer_for_keeps_the_papers_spelling() {
        let conn = conn();
        // `TagLabel` filters the reading-list marker out, so no
        // canonical spelling comes back for it.
        seed_paper(&conn, "arxiv:1", "[]", r#"["Reading-List"]"#);
        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.tags[0].label, "Reading-List");
        assert_eq!(v.tags[0].key, "reading-list");
    }

    #[test]
    fn a_papers_duplicate_tags_collapse_to_one_chip_and_one_edge() {
        let conn = conn();
        // Untrimmed and case-variant spellings of one tag, plus a blank.
        let sfk = seed_paper(&conn, "arxiv:1", "[]", r#"["ML"," ml ","",  "nlp"]"#);
        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.papers[0].tag_keys, ["ml", "nlp"]);
        assert_eq!(edge_count(&v, &sfk.to_string(), "tag::ml"), 1);
        assert_eq!(
            v.tags.iter().find(|t| t.key == "ml").unwrap().paper_count,
            1
        );
    }

    #[test]
    fn undated_papers_report_no_date_rather_than_year_one() {
        let conn = conn();
        seed_paper_dated(&conn, "arxiv:1", "[]", "[]", NO_PUBLISHED_DATE);
        seed_paper_dated(&conn, "arxiv:2", "[]", "[]", "2024-05-06");
        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.papers[0].published, None);
        assert_eq!(v.papers[1].published.as_deref(), Some("2024-05-06"));
    }

    #[test]
    fn author_spelled_differently_across_papers_is_one_node() {
        let conn = conn();
        // Same person, two spellings — PAPER_META.AUTHORS is a free-text cache, and
        // the AUTHOR row it reconciles against is matched COLLATE NOCASE.
        let a = seed_paper(&conn, "arxiv:1", r#"["Ada Lovelace"]"#, "[]");
        let b = seed_paper(&conn, "arxiv:2", r#"["ada lovelace"]"#, "[]");

        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.authors.len(), 1, "one person, one node: {:?}", v.authors);
        let id = author_id(&conn, "Ada Lovelace");
        assert_eq!(v.authors[0].id, id);
        assert_eq!(v.authors[0].paper_count, 2);
        assert_eq!(edge_count(&v, &a.to_string(), &id), 1);
        assert_eq!(edge_count(&v, &b.to_string(), &id), 1);
    }

    #[test]
    fn author_listed_twice_on_one_paper_yields_one_edge() {
        let conn = conn();
        let authors = r#"["Ada Lovelace","ada lovelace"]"#;
        let sfk = seed_paper(&conn, "arxiv:1", authors, "[]");

        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.authors.len(), 1);
        let id = author_id(&conn, "Ada Lovelace");
        assert_eq!(edge_count(&v, &sfk.to_string(), &id), 1);
        assert_eq!(v.authors[0].paper_count, 1);
        // …and one entry in the index the Author filter reads.
        assert_eq!(v.papers[0].author_keys, ["ada lovelace"]);
    }

    #[test]
    fn author_node_label_follows_the_author_table_spelling() {
        let conn = conn();
        let sql = "INSERT INTO AUTHOR (AUTHOR_FULL_NAME) VALUES ('Ada Lovelace')";
        conn.execute(sql, []).unwrap();
        let fk = conn.last_insert_rowid();
        // The paper caches a lowercased spelling; the node must still show the
        // canonical one, since clicking it opens that AUTHOR's page.
        seed_paper(&conn, "arxiv:1", r#"["ada lovelace"]"#, "[]");

        let v = graph_view(&conn, false).unwrap();
        let ada = v.authors.iter().find(|a| a.author_id == fk).unwrap();
        assert_eq!(ada.label, "Ada Lovelace");
        // The filter index follows the canonical spelling too, so typing the
        // name as the Authors page shows it matches.
        assert_eq!(v.papers[0].author_keys, ["ada lovelace"]);
    }

    #[test]
    fn renaming_an_author_relabels_its_graph_node() {
        let conn = conn();
        let sfk = seed_paper(&conn, "arxiv:1", r#"["A Lovelace"]"#, "[]");
        let fk = find_author_fk(&conn, "A Lovelace").unwrap();
        // PATCH /api/authors/{id} rewrites the AUTHOR row only — PAPER_META.AUTHORS
        // keeps caching the old spelling, which a name-keyed graph rendered instead.
        let rename = AuthorUpdate {
            author_id: fk,
            full_name: Some("Ada Lovelace".into()),
            first_name: None,
            last_name: None,
            orcid: None,
        };
        rename.execute(&conn).unwrap();

        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.authors.len(), 1, "still one person: {:?}", v.authors);
        assert_eq!(v.authors[0].label, "Ada Lovelace");
        assert_eq!(
            edge_count(&v, &sfk.to_string(), &format!("author::{fk}")),
            1
        );
    }

    #[test]
    fn merged_authors_collapse_into_one_graph_node() {
        let mut conn = conn();
        let a = seed_paper(&conn, "arxiv:1", r#"["Ada Lovelace"]"#, "[]");
        let b = seed_paper(&conn, "arxiv:2", r#"["A. Lovelace"]"#, "[]");
        let keep = find_author_fk(&conn, "Ada Lovelace").unwrap();
        let dup = find_author_fk(&conn, "A. Lovelace").unwrap();
        svc_author::merge(&mut conn, keep, &[dup]).unwrap();

        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.authors.len(), 1, "merged into one: {:?}", v.authors);
        let id = format!("author::{keep}");
        assert_eq!(v.authors[0].id, id);
        assert_eq!(v.authors[0].paper_count, 2);
        assert_eq!(edge_count(&v, &a.to_string(), &id), 1);
        assert_eq!(edge_count(&v, &b.to_string(), &id), 1);
    }

    /// Repair and merge rewrite SOURCE_ID, which `latest_papers` finds the newest by.
    #[test]
    fn repaired_and_merged_roots_stay_one_newest_node_with_its_authors() {
        let mut conn = conn();
        let meta = |sid: &str, v: i64, author: &str| PaperMetadata {
            version: v,
            ..PaperMetadata::new(
                sid,
                format!("{sid} v{v}"),
                vec![author.into()],
                Default::default(),
                "s",
            )
        };
        for m in [
            meta("arxiv:1", 1, "Old One"),
            meta("arxiv:1", 2, "Ada"),
            meta("arxiv:2", 1, "Bob"),
            meta("local:3", 1, "Cy"),
            meta("local:3", 3, "Dee"),
            meta("arxiv:4", 1, "Eve"),
        ] {
            paper::save_paper_metadata(&mut conn, &m, None).unwrap();
        }
        paper::delete(&mut conn, &PaperRef::source("arxiv:4".into())).unwrap();
        // "id | title | authors" per node, then every author node.
        let canvas = |conn: &Connection| {
            let v = graph_view(conn, false).unwrap();
            let node = |p: &GraphPaper| {
                format!(
                    "{} | {} | {}",
                    p.source_id,
                    p.label,
                    p.author_keys.join(", ")
                )
            };
            let mut rows: Vec<String> = v.papers.iter().map(node).collect();
            let mut authors: Vec<&str> = v.authors.iter().map(|a| a.label.as_str()).collect();
            authors.sort_unstable();
            rows.push(authors.join(", "));
            rows
        };
        assert_eq!(
            canvas(&conn),
            [
                "arxiv:1 | arxiv:1 v2 | ada",
                "arxiv:2 | arxiv:2 v1 | bob",
                "local:3 | local:3 v3 | dee",
                "Ada, Bob, Dee",
            ]
        );

        // Root 1 under a new id; root 3's v3 becomes root 2's newest.
        let fk = paper::ensure_paper_root(&mut conn, "arxiv:1").unwrap();
        paper::repair_paper(&mut conn, fk, &meta("arxiv:9", 2, "Ada")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let winner = paper::ensure_paper_root(&mut conn, "arxiv:2").unwrap();
        let loser = paper::ensure_paper_root(&mut conn, "local:3").unwrap();
        let keys = PaperMerge {
            paper: PaperKey(winner.to_string()),
            loser: PaperKey(loser.to_string()),
        };
        merge_papers(&mut conn, dir.path(), &keys).unwrap();
        assert_eq!(
            canvas(&conn),
            [
                "arxiv:9 | arxiv:9 v2 | ada",
                "arxiv:2 | local:3 v3 | dee",
                "Ada, Dee",
            ]
        );
    }

    #[test]
    fn exclude_single_authors_keeps_only_multi_paper_people() {
        let conn = conn();
        seed_paper(&conn, "arxiv:1", r#"["Ada Lovelace","Solo Dev"]"#, "[]");
        seed_paper(&conn, "arxiv:2", r#"["ada lovelace"]"#, "[]");

        // Ada is one person on two papers despite the spelling; Solo Dev is on one.
        let v = graph_view(&conn, true).unwrap();
        assert_eq!(v.authors.len(), 1, "only Ada survives: {:?}", v.authors);
        assert_eq!(v.authors[0].label, "Ada Lovelace");
        // The dropped author leaves the paper's filter index too — the Author
        // box genuinely cannot match them, which is what the page's notice says.
        assert_eq!(v.papers[0].author_keys, ["ada lovelace"]);
    }

    #[test]
    fn projects_carry_their_swatch_and_whether_they_touch_this_canvas() {
        let mut conn = conn();
        let sfk = seed_paper(&conn, "arxiv:1", "[]", "[]");
        let held = project::create(
            &mut conn,
            &crate::models::ProjectIn {
                name: "Held".into(),
                description: String::new(),
                color: None,
                tags: vec!["ml".into(), READING_LIST_TAG.into()],
                now: Default::default(),
            },
        )
        .unwrap();
        crate::storage::queries::project::add_papers(&conn, held, &[sfk]).unwrap();
        let empty = project::create(
            &mut conn,
            &crate::models::ProjectIn {
                name: "Empty".into(),
                description: String::new(),
                color: None,
                tags: vec![],
                now: Default::default(),
            },
        )
        .unwrap();

        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.papers[0].project_ids, vec![held]);

        let held_opt = v.projects.iter().find(|p| p.id == held).unwrap();
        assert!(held_opt.on_graph);
        assert_eq!(held_opt.color, DEFAULT_PROJECT_COLOR);
        // The reserved reading-list marker is bookkeeping nobody typed; it must
        // not be offered as a Project Tags filter value.
        assert_eq!(held_opt.tags, ["ml"]);

        // Active, resolvable, and yet it can only empty the canvas.
        let empty_opt = v.projects.iter().find(|p| p.id == empty).unwrap();
        assert!(!empty_opt.on_graph);
    }

    #[test]
    fn categories_ride_along_with_the_graph() {
        let conn = conn();
        seed_paper(&conn, "arxiv:1", "[]", "[]");
        let v = graph_view(&conn, false).unwrap();
        assert_eq!(v.categories, ["cs.LG"]);
    }

    #[test]
    fn empty_db_is_an_empty_view() {
        let conn = conn();
        let v = graph_view(&conn, false).unwrap();
        assert_eq!(node_count(&v), 0);
        assert!(v.papers.is_empty());
        assert!(v.authors.is_empty());
        assert!(v.tags.is_empty());
        assert!(v.edges.is_empty());
        assert!(v.categories.is_empty());
        assert!(v.projects.is_empty());
    }
}
