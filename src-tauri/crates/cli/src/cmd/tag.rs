use clap::Subcommand;
use serde_json::json;

use linxiv_core::service::project as svc_project;

use crate::ctx::Ctx;
use crate::output::{fail, output};

/// Project-tag leaves; the paper and tag leaves are declared ops (`service::tag`).
#[derive(Subcommand)]
pub enum TagCmd {
    /// Add tags to a project
    AddProject {
        project_id: i64,
        #[arg(required = true, num_args = 1..)]
        tags: Vec<String>,
    },
    /// Remove tags from a project
    RemoveProject {
        project_id: i64,
        #[arg(required = true, num_args = 1..)]
        tags: Vec<String>,
    },
    /// List tags on a project
    ListProject { project_id: i64 },
}

pub async fn run(cmd: TagCmd, ctx: &mut Ctx) -> anyhow::Result<()> {
    match cmd {
        // The service fn owns the resolve-or-fail guard.
        TagCmd::AddProject { project_id, tags } => {
            let updated = svc_project::add_project_tags(&mut ctx.conn, project_id, &tags)
                .unwrap_or_else(|e| fail(e));
            output(&json!({ "project_id": project_id, "tags": updated }));
        }
        TagCmd::RemoveProject { project_id, tags } => {
            let updated = svc_project::remove_project_tags(&mut ctx.conn, project_id, &tags)
                .unwrap_or_else(|e| fail(e));
            output(&json!({ "project_id": project_id, "tags": updated }));
        }
        // Tags come off the resolved project's details.
        TagCmd::ListProject { project_id } => {
            let details =
                svc_project::get_required(&ctx.conn, project_id).unwrap_or_else(|e| fail(e));
            output(&json!({ "project_id": project_id, "tags": details.project_tags }));
        }
    }
    Ok(())
}
