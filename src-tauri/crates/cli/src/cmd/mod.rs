//! Per-group command modules, each a `Subcommand` enum + async `run(cmd, ctx)`.
//! `misc` owns stats/categories/settings.

pub mod annotation;
pub mod bibtex;
pub mod feed;
pub mod misc;
pub mod note;
pub mod orcid;
pub mod paper;
pub mod pdf;
pub mod project;
pub mod tag;
pub mod trash;
pub mod versions;
pub mod zotero;
