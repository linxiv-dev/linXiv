//! linXiv headless CLI: every command is a declared op run on a deferred-init DB,
//! plus the hidden DB-free `pdf-meta` worker.

mod output;
#[cfg(test)]
mod weblx_calls_tests;

use clap::{ArgMatches, Command, CommandFactory, FromArgMatches, Parser, Subcommand};

use linxiv_core::config;
use std::sync::Arc;

use linxiv_core::op::{Host, OpEntry, Reply, OPS};
use linxiv_core::service::db_admin;
use linxiv_core::service::paper_import::PDF_META_SUBCOMMAND;

#[derive(Parser)]
#[command(name = "linxiv", version, about = "linXiv headless CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// The only hand command: `main` runs it before any DB is opened.
#[derive(Subcommand)]
enum Commands {
    /// Hidden pdfium worker: extraction runs in this child so a native libpdfium
    /// crash kills the child, not the app. Named by core's `PDF_META_SUBCOMMAND`.
    #[command(name = PDF_META_SUBCOMMAND, hide = true)]
    PdfMeta { path: std::path::PathBuf },
}

/// [`Cli`] plus every declared op as `<noun> <verb>` (and its alias paths), merged
/// into groups. A group only ops create is described as `<Path> commands: <word>, ...`.
fn command() -> Command {
    let mut ops: Vec<&OpEntry> = OPS.iter().collect();
    ops.sort_by_key(|o| (o.noun, o.verb));
    let mut cli = Cli::command();
    let mut made = Vec::new();
    for op in ops {
        let leaf = (op.cli_args)(Command::new(op.verb));
        cli = with_leaf(cli, &[op.noun], leaf, &mut Vec::new(), &mut made);
        for &alias in op.aliases {
            let (word, groups) = alias.split_last().expect("junc-opt refuses empty aliases");
            // After `cli_args`: the derive sets `about` from the doc comment.
            let doc = op.doc.trim_end_matches('.');
            let about = format!("(alias of `{} {}`) {doc}", op.noun, op.verb);
            let leaf = (op.cli_args)(Command::new(*word)).about(about);
            cli = with_leaf(cli, groups, leaf, &mut Vec::new(), &mut made);
        }
    }
    for path in made {
        let mut label = path.join(" ").replace('-', " ");
        label[..1].make_ascii_uppercase();
        cli = describe(cli, &path, &label);
    }
    cli
}

/// Attaches `leaf` under the group path `groups`, creating missing groups and
/// recording each created group's full path in `made`.
fn with_leaf(
    mut c: Command,
    groups: &[&'static str],
    leaf: Command,
    at: &mut Vec<&'static str>,
    made: &mut Vec<Vec<&'static str>>,
) -> Command {
    let Some((&group, rest)) = groups.split_first() else {
        return c.subcommand(leaf);
    };
    at.push(group);
    if c.find_subcommand(group).is_none() {
        c = c.subcommand(Command::new(group).subcommand_required(true));
        made.push(at.clone());
    }
    c.mut_subcommand(group, |g| with_leaf(g, rest, leaf, at, made))
}

fn describe(c: Command, path: &[&str], label: &str) -> Command {
    match path.split_first() {
        Some((group, rest)) => c.mut_subcommand(group, |g| describe(g, rest, label)),
        None => {
            let words: Vec<&str> = c.get_subcommands().map(Command::get_name).collect();
            let about = format!("{label} commands: {}", words.join(", "));
            c.about(about)
        }
    }
}

/// The op a parsed command path names (`<noun> <verb>` or one of its aliases),
/// with the leaf's args.
fn op_leaf(m: &ArgMatches) -> Option<(&'static OpEntry, &ArgMatches)> {
    let (mut words, mut m) = (Vec::new(), m);
    while let Some((word, sub)) = m.subcommand() {
        words.push(word);
        m = sub;
    }
    let named = |o: &&OpEntry| {
        [o.noun, o.verb][..] == words[..] || o.aliases.iter().any(|a| a[..] == words[..])
    };
    OPS.iter().find(named).map(|o| (o, m))
}

/// What an op runs on. The DB opens (and migrates) on first use, so `restore`
/// can replace a library too broken to open.
fn op_host() -> linxiv_core::error::Result<Host> {
    config::init_data_dir()?;
    Ok(Host::new(
        Arc::new(db_admin::Db::deferred()),
        config::pdf_dir(),
        config::vault_dir(),
    ))
}

#[tokio::main]
async fn main() {
    let matches = command().get_matches();
    if let Some((op, m)) = op_leaf(&matches) {
        let job = (op.cli_call)(m).unwrap_or_else(|e| output::fail(e));
        let host = op_host().unwrap_or_else(|e| output::fail(e));
        let reply = job.exec(host).await.and_then(Reply::json);
        output::output(&reply.unwrap_or_else(|e| output::fail(e)));
        return;
    }
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let Commands::PdfMeta { path } = cli.command;
    // No DB: the worker must not contend with the parent and must stay silent
    // on stdout except the JSON record.
    let bytes = std::fs::read(&path).unwrap_or_else(|e| output::fail(e));
    println!(
        "{}",
        tokio::task::spawn_blocking(move || {
            linxiv_core::service::paper_import::extract_pdf_metadata_json(&bytes)
        })
        .await
        .unwrap_or_else(|e| output::fail(e))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // The clap command for the worker must parse the exact subcommand string
    // core spawns (`PDF_META_SUBCOMMAND`) — catches the attr drifting even
    // though the const itself is shared.
    #[test]
    fn pdf_meta_subcommand_parses_from_core_const() {
        let cli = Cli::try_parse_from(["linxiv", PDF_META_SUBCOMMAND, "/tmp/x.pdf"]).unwrap();
        assert!(
            matches!(cli.command, Commands::PdfMeta { ref path } if path == std::path::Path::new("/tmp/x.pdf"))
        );
    }

    #[test]
    fn ops_attach_as_noun_verb_leaves() {
        command().debug_assert();
        let leaf = |args: &[&str]| {
            let m = command().try_get_matches_from(args).unwrap();
            op_leaf(&m).map(|(op, _)| op.path)
        };
        assert_eq!(
            leaf(&["linxiv", "tag", "list-all"]),
            Some("/api/tag-labels")
        );
        assert_eq!(
            leaf(&["linxiv", "tag-label", "list"]),
            Some("/api/tag-labels")
        );
        assert_eq!(
            leaf(&["linxiv", "tag", "add", "x", "a"]),
            Some("/api/papers/{source_id}/tags")
        );
        assert_eq!(
            leaf(&["linxiv", "list", "--limit", "2"]),
            Some("/api/papers")
        );
        assert_eq!(leaf(&["linxiv", "stats"]), Some("/api/stats"));
        assert_eq!(
            leaf(&["linxiv", "tag", "list-project", "1"]),
            Some("/api/projects/{project_id}/tags")
        );
        assert_eq!(
            leaf(&["linxiv", "project", "import", "x.lxproj"]),
            Some("/api/projects/import")
        );
        assert_eq!(
            leaf(&["linxiv", "pdf", "import", "x.pdf"]),
            Some("/api/papers/import/pdf")
        );
        assert_eq!(leaf(&["linxiv", "pdf-meta", "x.pdf"]), None);
        assert_eq!(
            leaf(&["linxiv", "feed-rule", "list"]),
            Some("/api/feed/rules")
        );
        assert_eq!(
            leaf(&["linxiv", "feed", "rules", "list"]),
            Some("/api/feed/rules")
        );
        let add = |a: &[&str]| {
            let base = ["linxiv", "feed", "rules", "add", "--keywords=x"];
            command().try_get_matches_from(base.iter().chain(a))
        };
        assert!(add(&["--field=AUTHOR", "--action=ALLOW"]).is_ok());
        assert!(add(&["--field=BODY"]).is_err());
    }

    /// The op host never opens the DB before `restore`, so a corrupted library restores.
    #[tokio::test]
    async fn restore_replaces_a_library_too_broken_to_open() {
        let dir = std::env::temp_dir().join(format!("linxiv-cli-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("LINXIV_DATA_DIR", &dir);
        let run = |args: &[&str]| {
            let m = command().try_get_matches_from(args).unwrap();
            let (op, m) = op_leaf(&m).unwrap();
            (op.cli_call)(m).unwrap().exec(op_host().unwrap())
        };
        let dest = dir.join("snapshot.db");
        run(&["linxiv", "backup", dest.to_str().unwrap()])
            .await
            .unwrap();
        std::fs::write(config::db_path(), b"not a database").unwrap();
        let out = run(&["linxiv", "restore", dest.to_str().unwrap()])
            .await
            .and_then(Reply::json)
            .unwrap();
        assert_eq!(out["ok"], serde_json::json!(true));
        let conn = rusqlite::Connection::open(config::db_path()).unwrap();
        let n: i64 = conn
            .query_row("SELECT count(*) FROM PAPER", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        let _ = std::fs::remove_dir_all(&dir);
        std::env::remove_var("LINXIV_DATA_DIR");
    }
}
