//! One MCP tool per declared op (`linxiv_core::op::OPS`), named `<noun>_<verb>`.

use std::sync::Arc;

use rmcp::handler::server::router::tool::{ToolRoute, ToolRouter};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use rmcp::schemars::generate::SchemaSettings;
use serde_json::Value;

use linxiv_core::op::{Job, OpEntry, OPS};

use crate::util::{blocking, guard_err, json_ok};
use crate::Server;

pub(crate) fn tools_ops() -> ToolRouter<Server> {
    let mut router = ToolRouter::new();
    for op in OPS.iter() {
        let tool = Tool::new(op.mcp, op.doc, input_schema(op));
        router.add_route(ToolRoute::<Server>::new_dyn(tool, move |ctx| {
            let args = Value::Object(ctx.arguments.unwrap_or_default());
            let host = ctx.service.host.clone();
            let wrote = ctx.service.wrote;
            Box::pin(async move {
                let out = match (op.call)(args).map_err(guard_err)? {
                    Job::Db(f) => blocking(move || host.db.try_with(f).and_then(|r| r)).await?,
                    job => job.exec(host).await,
                }
                .map_err(guard_err)?;
                if op.mutates() {
                    wrote();
                }
                Ok(CallToolResult::success(vec![ContentBlock::text(json_ok(
                    &out,
                )?)]))
            })
        }));
    }
    router
}

/// The params struct's schema, as rmcp's `#[tool]` builds it (2020-12, root title and
/// description dropped).
fn input_schema(op: &OpEntry) -> Arc<JsonObject> {
    let mut g = SchemaSettings::draft2020_12().into_generator();
    let Ok(Value::Object(mut schema)) = serde_json::to_value((op.input)(&mut g)) else {
        unreachable!("an op's params struct is a JSON object");
    };
    schema.remove("title");
    schema.remove("description");
    Arc::new(schema)
}

#[cfg(test)]
mod tests {
    use std::any::TypeId;
    use std::path::PathBuf;

    use linxiv_core::op::Host;
    use linxiv_core::service::db_admin::Db;

    use super::*;

    #[test]
    fn every_op_is_a_tool_with_an_object_schema() {
        let router = tools_ops();
        for op in OPS.iter() {
            assert!(router.has_route(op.mcp), "{}", op.mcp);
            assert_eq!(input_schema(op)["type"], "object", "{}", op.mcp);
        }
        assert!(router.has_route("tag_add"));
    }

    /// By the CLI's own arguments, not the type walk behind `takes_path`.
    fn has_path_arg(op: &OpEntry) -> bool {
        (op.cli_args)(clap::Command::new("op"))
            .get_arguments()
            .any(|a| a.get_value_parser().type_id() == TypeId::of::<PathBuf>())
    }

    fn touches_settings(op: &OpEntry) -> bool {
        op.paths()
            .any(|p| p.starts_with("/api/settings") || p.starts_with("/api/env"))
    }

    #[test]
    fn no_remote_tool_takes_a_path_or_touches_settings() {
        let host = Host {
            db: Arc::new(Db::deferred()),
            pdf_dir: PathBuf::new(),
            vault_dir: PathBuf::new(),
            remote: false,
        };
        let server = Server::remote(host, || {});
        assert!(server.host.remote);
        for blocked in [has_path_arg, touches_settings] {
            let mut ops = OPS.iter().filter(|op| blocked(op)).peekable();
            assert!(ops.peek().is_some());
            for op in ops {
                assert!(!server.tool_router.has_route(op.mcp), "{}", op.mcp);
            }
        }
        assert!(server.tool_router.has_route("project_list"));
    }
}
