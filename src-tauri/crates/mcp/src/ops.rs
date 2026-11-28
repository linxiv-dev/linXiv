//! One MCP tool per declared op (`linxiv_core::op::OPS`), named `<noun>_<verb>`,
//! and one per old name it keeps.

use std::sync::Arc;

use rmcp::handler::server::router::tool::{ToolRoute, ToolRouter};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use rmcp::schemars::generate::SchemaSettings;
use rmcp::ErrorData;
use serde_json::Value;

use linxiv_core::error::CoreError;
use linxiv_core::op::{Job, OpTool, Reply, OPS};

use crate::Server;

pub(crate) fn tools_ops(include_local: bool) -> ToolRouter<Server> {
    let mut router = ToolRouter::new();
    for op in OPS.iter().filter(|op| include_local || !op.local_only()) {
        for op_tool in op.tools() {
            let tool = Tool::new(op_tool.name, op_tool.doc(), input_schema(op_tool));
            router.add_route(ToolRoute::<Server>::new_dyn(tool, move |ctx| {
                let args = Value::Object(ctx.arguments.unwrap_or_default());
                let host = ctx.service.host.clone();
                let wrote = ctx.service.wrote;
                Box::pin(async move {
                    let out = match op_tool.call(args).map_err(guard_err)? {
                        Job::Db(f) => host.blocking(f).await,
                        job => job.exec(host).await.and_then(Reply::json),
                    }
                    .map_err(guard_err)?;
                    if op.mutates {
                        wrote();
                    }
                    let text = ContentBlock::text(out.to_string());
                    Ok(CallToolResult::success(vec![text]))
                })
            }));
        }
    }
    router
}

/// Service-layer guard failures (absent row, still-linked conflict, empty patch)
/// → invalid-params; DB/FS failures stay internal.
fn guard_err(e: CoreError) -> ErrorData {
    match e {
        CoreError::Internal(m) => ErrorData::internal_error(m, None),
        other => ErrorData::invalid_params(other.to_string(), None),
    }
}

/// The params struct's schema, as rmcp's `#[tool]` builds it (2020-12, root title and
/// description dropped).
fn input_schema(tool: OpTool) -> Arc<JsonObject> {
    let mut g = SchemaSettings::draft2020_12().into_generator();
    let Ok(Value::Object(mut schema)) = serde_json::to_value(tool.input(&mut g)) else {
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

    use linxiv_core::op::{Host, OpEntry};
    use linxiv_core::service::db_admin::Db;

    use super::*;

    #[test]
    fn every_op_is_a_tool_with_an_object_schema() {
        let router = tools_ops(true);
        for op in OPS.iter() {
            for tool in op.tools() {
                assert!(router.has_route(tool.name), "{}", tool.name);
                assert_eq!(input_schema(tool)["type"], "object", "{}", tool.name);
            }
        }
        assert!(router.has_route("tag_add"));
    }

    /// The old tool never took a URL to fetch; its alias must not either.
    #[test]
    fn save_doi_takes_no_pdf_url() {
        let tool = |name| {
            OPS.iter()
                .flat_map(|op| op.tools())
                .find(|tool| tool.name == name)
                .unwrap()
        };
        let properties = |name| input_schema(tool(name))["properties"].clone();
        assert!(properties("doi_save").get("pdf_url").is_some());
        assert!(properties("save_doi").get("pdf_url").is_none());
        assert!(properties("save_doi").get("doi").is_some());

        let with_url = serde_json::json!({"doi": "10.1/x", "pdf_url": "https://example.org"});
        assert!(tool("doi_save").call(with_url.clone()).is_ok());
        let refused = tool("save_doi")
            .call(with_url)
            .err()
            .map(guard_err)
            .unwrap();
        assert_eq!(refused.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(tool("save_doi")
            .call(serde_json::json!({"doi": "10.1/x"}))
            .is_ok());
    }

    /// By the CLI's own arguments, not the type walk behind `takes_path`.
    fn has_path_arg(op: &OpEntry) -> bool {
        (op.cli_args)(clap::Command::new("op"))
            .get_arguments()
            .any(|a| a.get_value_parser().type_id() == TypeId::of::<PathBuf>())
    }

    fn touches_settings(op: &OpEntry) -> bool {
        op.routes()
            .any(|(_, p)| p.starts_with("/api/settings") || p.starts_with("/api/env"))
    }

    #[test]
    fn no_remote_tool_takes_a_path_or_touches_settings() {
        let host = Host::new(Arc::new(Db::deferred()), PathBuf::new(), PathBuf::new());
        let server = Server::remote(host, || {});
        assert!(server.host.remote);
        for blocked in [has_path_arg, touches_settings] {
            let mut ops = OPS.iter().filter(|op| blocked(op)).peekable();
            assert!(ops.peek().is_some());
            for op in ops {
                for tool in op.tools() {
                    assert!(!server.tool_router.has_route(tool.name), "{}", tool.name);
                }
            }
        }
        assert!(server.tool_router.has_route("project_list"));
    }
}
