//! linXiv headless CLI: declared ops run on a deferred-init DB; hand commands
//! parse → `Ctx::open()` → dispatch to `cmd::*`, plus the DB-free `pdf-meta`.

mod cmd;
mod ctx;
mod output;

use clap::{ArgMatches, Command, CommandFactory, FromArgMatches, Parser, Subcommand};

use ctx::Ctx;
use linxiv_core::config;
use std::sync::Arc;

use linxiv_core::op::{Host, OpEntry, OPS};
use linxiv_core::service::db_admin;
use linxiv_core::service::paper_import::PDF_META_SUBCOMMAND;

#[derive(Parser)]
#[command(name = "linxiv", version, about = "linXiv headless CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// The hand-written top-level groups; `PdfMeta` is special-cased in `main`
/// before `Ctx::open()` (no valid DB needed).
#[derive(Subcommand)]
enum Commands {
    /// Manage individual papers
    Paper {
        #[command(subcommand)]
        cmd: cmd::paper::PaperCmd,
    },
    /// Manage tags
    Tag {
        #[command(subcommand)]
        cmd: cmd::tag::TagCmd,
    },
    /// Manage projects
    Project {
        #[command(subcommand)]
        cmd: cmd::project::ProjectCmd,
    },
    /// Manage notes
    Note {
        #[command(subcommand)]
        cmd: cmd::note::NoteCmd,
    },
    /// Manage PDF highlight annotations
    Annotation {
        #[command(subcommand)]
        cmd: cmd::annotation::AnnotationCmd,
    },
    /// Manage PDFs
    Pdf {
        #[command(subcommand)]
        cmd: cmd::pdf::PdfCmd,
    },
    /// Manage soft-deleted items
    Trash {
        #[command(subcommand)]
        cmd: cmd::trash::TrashCmd,
    },
    /// arXiv RSS home feed: fetch, dismiss entries, filter rules
    Feed {
        #[command(subcommand)]
        cmd: cmd::feed::FeedCmd,
    },
    /// Backfill author ORCIDs from CrossRef and OpenAlex
    Orcid {
        #[command(subcommand)]
        cmd: cmd::orcid::OrcidCmd,
    },
    /// BibTeX import
    Bibtex {
        #[command(subcommand)]
        cmd: cmd::bibtex::BibtexCmd,
    },
    /// Zotero CSL JSON import (export is `project export-zotero`)
    Zotero {
        #[command(subcommand)]
        cmd: cmd::zotero::ZoteroCmd,
    },
    /// Poll arXiv for new versions of saved papers
    Versions {
        #[command(subcommand)]
        cmd: cmd::versions::VersionsCmd,
    },
    /// View and update user settings
    Settings {
        #[command(subcommand)]
        cmd: cmd::misc::SettingsCmd,
    },
    /// Hidden pdfium worker: extraction runs in this child so a native libpdfium
    /// crash kills the child, not the app. Named by core's `PDF_META_SUBCOMMAND`.
    #[command(name = PDF_META_SUBCOMMAND, hide = true)]
    PdfMeta { path: std::path::PathBuf },
}

async fn dispatch(command: Commands, ctx: &mut Ctx) -> anyhow::Result<()> {
    match command {
        Commands::Paper { cmd } => cmd::paper::run(cmd, ctx).await,
        Commands::Tag { cmd } => cmd::tag::run(cmd, ctx).await,
        Commands::Project { cmd } => cmd::project::run(cmd, ctx).await,
        Commands::Note { cmd } => cmd::note::run(cmd, ctx).await,
        Commands::Annotation { cmd } => cmd::annotation::run(cmd, ctx).await,
        Commands::Pdf { cmd } => cmd::pdf::run(cmd, ctx).await,
        Commands::Trash { cmd } => cmd::trash::run(cmd, ctx).await,
        Commands::Feed { cmd } => cmd::feed::run(cmd, ctx).await,
        Commands::Orcid { cmd } => cmd::orcid::run(cmd, ctx).await,
        Commands::Bibtex { cmd } => cmd::bibtex::run(cmd, ctx).await,
        Commands::Zotero { cmd } => cmd::zotero::run(cmd, ctx).await,
        Commands::Versions { cmd } => cmd::versions::run(cmd, ctx).await,
        Commands::Settings { cmd } => cmd::misc::settings(cmd, ctx).await,
        // `main` intercepts it before `Ctx::open()`; this arm exists only so
        // the match is exhaustive.
        Commands::PdfMeta { .. } => unreachable!("pdf-meta is handled in main() before dispatch"),
    }
}

/// [`Cli`] plus every declared op as `<noun> <verb>`, merged into hand nouns.
/// A noun only ops create is described as `<Noun> commands: <verb>, <verb>`.
fn command() -> Command {
    let mut ops: Vec<&OpEntry> = OPS.iter().collect();
    ops.sort_by_key(|o| (o.noun, o.verb));
    let mut cli = Cli::command();
    let mut made = Vec::new();
    for op in ops {
        cli = with_leaf(
            cli,
            op.noun,
            (op.cli_args)(Command::new(op.verb)),
            &mut made,
        );
        for &alias in op.aliases {
            // After `cli_args`: the derive sets `about` from the doc comment.
            let doc = op.doc.trim_end_matches('.');
            let about = format!("(alias of `{} {}`) {doc}", op.noun, op.verb);
            let leaf = (op.cli_args)(Command::new(alias[alias.len() - 1])).about(about);
            cli = match alias {
                [noun, _] => with_leaf(cli, noun, leaf, &mut made),
                _ => cli.subcommand(leaf),
            };
        }
    }
    for noun in made {
        cli = cli.mut_subcommand(noun, |c| {
            let verbs: Vec<&str> = c.get_subcommands().map(Command::get_name).collect();
            let mut name = noun.replace('-', " ");
            name[..1].make_ascii_uppercase();
            let about = format!("{name} commands: {}", verbs.join(", "));
            c.about(about)
        });
    }
    cli
}

fn with_leaf(
    mut cli: Command,
    noun: &'static str,
    leaf: Command,
    made: &mut Vec<&'static str>,
) -> Command {
    if cli.find_subcommand(noun).is_none() {
        cli = cli.subcommand(Command::new(noun).subcommand_required(true));
        made.push(noun);
    }
    cli.mut_subcommand(noun, |c| c.subcommand(leaf))
}

/// The op a parsed `<noun> <verb>` (or one of its aliases) names, with the leaf's args.
fn op_leaf(m: &ArgMatches) -> Option<(&'static OpEntry, &ArgMatches)> {
    let (word, m) = m.subcommand()?;
    if let Some(op) = OPS.iter().find(|o| o.aliases.contains(&&[word][..])) {
        return Some((op, m));
    }
    let (verb, m) = m.subcommand()?;
    let named =
        |o: &&OpEntry| (o.noun, o.verb) == (word, verb) || o.aliases.contains(&&[word, verb][..]);
    OPS.iter().find(named).map(|o| (o, m))
}

/// What an op runs on. The DB opens (and migrates) on first use, so `restore`
/// can replace a library too broken to open.
fn op_host() -> linxiv_core::error::Result<Host> {
    config::init_data_dir()?;
    Ok(Host {
        db: Arc::new(db_admin::Db::deferred()),
        pdf_dir: config::pdf_dir(),
    })
}

#[tokio::main]
async fn main() {
    let matches = command().get_matches();
    if let Some((op, m)) = op_leaf(&matches) {
        let job = (op.cli_call)(m).unwrap_or_else(|e| output::fail(e));
        let host = op_host().unwrap_or_else(|e| output::fail(e));
        output::output(&job.exec(host).await.unwrap_or_else(|e| output::fail(e)));
        return;
    }
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    match cli.command {
        // Bypasses Ctx::open(): the worker must not touch the DB (no contention
        // with the parent) and must stay silent on stdout except the JSON record.
        Commands::PdfMeta { path } => {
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
        command => {
            // Open the DB/data-dir once before dispatch; no network.
            let mut ctx = Ctx::open().unwrap_or_else(|e| output::fail(e));
            if let Err(e) = dispatch(command, &mut ctx).await {
                output::fail(e);
            }
        }
    }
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
    fn ops_attach_as_noun_verb_leaves_beside_hand_ones() {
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
        assert_eq!(leaf(&["linxiv", "tag", "list-project", "1"]), None);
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
