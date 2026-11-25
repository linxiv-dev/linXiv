//! `GET /api/openapi.json`: the OpenAPI 3.1 document, built from the op registry.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use clap::Args;
use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use ts_rs::TS;

use crate::error::Detail;
use crate::op::{register_op, FileOut, Op, OpEntry, Remote, ANY, BINARY, OPS};

/// This API as an OpenAPI 3.1 document.
#[derive(Op, Args, Deserialize, JsonSchema, TS)]
#[op(GET "/api/openapi.json", noun = openapi, verb = get, run = {
         static DOC: LazyLock<OpenApi> = LazyLock::new(|| document(OPS.iter()));
         Ok(&*DOC)
     })]
pub struct OpenApiGet {}

const DEFS: &str = "#/components/schemas/";
const JSON: &str = "application/json";

/// An OpenAPI 3.1 document.
#[derive(Serialize, JsonSchema, TS)]
#[ts(type = "Record<string, unknown>")]
pub struct OpenApi {
    openapi: &'static str,
    info: Info,
    servers: Vec<Server>,
    /// Path template, then lowercase method.
    paths: BTreeMap<String, BTreeMap<String, Operation>>,
    components: Components,
    security: Vec<BTreeMap<&'static str, Vec<String>>>,
}

#[derive(Serialize, JsonSchema)]
struct Info {
    title: &'static str,
    version: &'static str,
}

/// `/`: the node serving the document.
#[derive(Serialize, JsonSchema)]
struct Server {
    url: &'static str,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Components {
    schemas: Map<String, Value>,
    security_schemes: BTreeMap<&'static str, SecurityScheme>,
}

#[derive(Serialize, JsonSchema)]
struct SecurityScheme {
    #[serde(rename = "type")]
    kind: &'static str,
    scheme: &'static str,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Operation {
    /// None on an alias: ids are unique, and the declared path has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_id: Option<&'static str>,
    /// A back-compat alias of the op's declared path.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    deprecated: bool,
    summary: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'static str>,
    tags: Vec<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parameters: Vec<Parameter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_body: Option<RequestBody>,
    responses: BTreeMap<&'static str, Response>,
    /// Who may call it over iroh Remote Query.
    #[serde(rename = "x-remote")]
    remote: Remote,
}

#[derive(Serialize, JsonSchema)]
struct Parameter {
    name: String,
    #[serde(rename = "in")]
    location: &'static str,
    required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    schema: Value,
    /// `false` for a query list: it is read comma-separated.
    #[serde(skip_serializing_if = "Option::is_none")]
    explode: Option<bool>,
}

#[derive(Serialize, JsonSchema)]
struct RequestBody {
    required: bool,
    content: BTreeMap<&'static str, MediaType>,
}

#[derive(Serialize, JsonSchema)]
struct Response {
    description: &'static str,
    content: BTreeMap<&'static str, MediaType>,
}

#[derive(Serialize, JsonSchema)]
struct MediaType {
    schema: Value,
}

fn content(schema: Value) -> BTreeMap<&'static str, MediaType> {
    let binary = schema.get("format").is_some_and(|f| f == BINARY);
    let kind = if binary { "*/*" } else { JSON };
    BTreeMap::from([(kind, MediaType { schema })])
}

/// The document for `ops`: params in serde's deserialize contract, outputs in its serialize one.
fn document<'a>(ops: impl Iterator<Item = &'a OpEntry>) -> OpenApi {
    let settings = SchemaSettings::draft2020_12().with(|s| {
        s.definitions_path = DEFS.trim_end_matches('/').into();
        s.meta_schema = None;
    });
    let mut inputs = settings.clone().into_generator();
    let mut outputs = settings.for_serialize().into_generator();
    let error = inputs.subschema_for::<Detail>().to_value();

    // sorted: link order varies, and schema names are handed out in visit order
    let mut ops: Vec<(&str, &str, &OpEntry)> = ops
        .flat_map(|o| o.routes().map(move |(method, path)| (path, method, o)))
        .collect();
    ops.sort_by_key(|(path, method, _)| (*path, *method));
    let mut paths: BTreeMap<String, BTreeMap<String, Operation>> = BTreeMap::new();
    let mut shapes: HashMap<String, (String, Vec<String>)> = HashMap::new();
    for (path, method, op) in ops {
        let alias = (method, path) != (op.method, op.path);
        let (template, mut parameters, request_body) = split_input(op, path, &mut inputs);
        // OpenAPI allows one template per shape: a later op takes the first one's param names
        let names = parameters
            .iter()
            .filter(|p| p.location == "path")
            .map(|p| p.name.clone())
            .collect();
        let (template, names) = shapes
            .entry(shape(&template))
            .or_insert((template.clone(), names));
        for (p, name) in parameters
            .iter_mut()
            .filter(|p| p.location == "path")
            .zip(names.iter())
        {
            p.name.clone_from(name);
        }
        let (summary, description) = match op.doc.split_once(". ") {
            Some((first, _)) => (&op.doc[..=first.len()], Some(op.doc)),
            None => (op.doc, None),
        };
        let responses = BTreeMap::from([
            (
                "200",
                Response {
                    description: "OK",
                    content: content((op.output)(&mut outputs).to_value()),
                },
            ),
            (
                "default",
                Response {
                    description: "Error",
                    content: content(error.clone()),
                },
            ),
        ]);
        let operation = Operation {
            operation_id: (!alias).then_some(op.mcp),
            deprecated: alias,
            summary,
            description,
            tags: vec![op.noun],
            parameters,
            request_body,
            responses,
            remote: op.remote,
        };
        paths
            .entry(template.clone())
            .or_default()
            .insert(listed(method), operation);
    }

    let mut schemas = inputs.take_definitions(true);
    for (name, schema) in outputs.take_definitions(true) {
        // one name per type: a type read and written in different shapes would need two
        debug_assert!(
            schemas.get(&name).is_none_or(|s| *s == schema),
            "{name}: its input and output schemas differ"
        );
        schemas.entry(name).or_insert(schema);
    }
    OpenApi {
        openapi: "3.1.0",
        info: Info {
            title: "linXiv",
            version: env!("CARGO_PKG_VERSION"),
        },
        servers: vec![Server { url: "/" }],
        paths,
        components: Components {
            schemas,
            security_schemes: BTreeMap::from([(
                "bearer",
                SecurityScheme {
                    kind: "http",
                    scheme: "bearer",
                },
            )]),
        },
        security: vec![BTreeMap::from([("bearer", Vec::new())])],
    }
}

/// The template of `path` (one of `op`'s), and its params struct split into path and query
/// parameters (GET) or path parameters and a JSON body.
fn split_input(
    op: &OpEntry,
    path: &str,
    g: &mut SchemaGenerator,
) -> (String, Vec<Parameter>, Option<RequestBody>) {
    let Value::Object(mut body) = (op.input)(g).to_value() else {
        unreachable!("an op's params struct is a JSON object");
    };
    // the root copy of the definitions, and what the operation already says
    for key in ["components", "title", "description"] {
        body.remove(key);
    }
    let mut props = match body.remove("properties") {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let mut required = match body.remove("required") {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };

    let mut template = String::new();
    let mut params = Vec::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        let name = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}'));
        // a `{name..}` param is one percent-encoded value here
        let seg = match name.map(|n| n.trim_end_matches("..")) {
            Some(name) => {
                params.push(param(name, "path", true, props.remove(name)));
                format!("{{{name}}}")
            }
            None => seg.to_string(),
        };
        template = format!("{template}/{seg}");
    }
    required.retain(|r| r.as_str().is_some_and(|r| props.contains_key(r)));

    if op.method == ANY {
        let request_body = RequestBody {
            required: false,
            content: content(g.subschema_for::<FileOut>().to_value()),
        };
        return (template, params, Some(request_body));
    }
    if op.method == "GET" {
        for (name, schema) in props {
            let needed = required.iter().any(|r| *r == *name);
            params.push(param(&name, "query", needed, Some(schema)));
        }
        return (template, params, None);
    }
    let composed = ["oneOf", "anyOf", "allOf"]
        .iter()
        .any(|k| body.contains_key(*k));
    if props.is_empty() && !composed {
        return (template, params, None);
    }
    // no body reads as `{}`, so the body is required only when `{}` would fail
    let needed = composed || !required.is_empty();
    body.insert("properties".into(), Value::Object(props));
    if !required.is_empty() {
        body.insert("required".into(), Value::Array(required));
    }
    let request_body = RequestBody {
        required: needed,
        content: content(Value::Object(body)),
    };
    (template, params, Some(request_body))
}

/// The document's key for a method; it has none for [`ANY`], so that is the one with a body.
fn listed(method: &str) -> String {
    match method {
        ANY => "post".into(),
        _ => method.to_lowercase(),
    }
}

/// A path with its params blanked: `/api/tags/{}`.
fn shape(path: &str) -> String {
    let segs: Vec<&str> = path
        .split('/')
        .map(|s| if s.starts_with('{') { "{}" } else { s })
        .collect();
    segs.join("/")
}

fn param(name: &str, location: &'static str, required: bool, schema: Option<Value>) -> Parameter {
    let mut schema = schema.unwrap_or(Value::Bool(true));
    let description = schema
        .as_object_mut()
        .and_then(|s| s.remove("description"))
        .and_then(|d| d.as_str().map(String::from));
    let list = schema.get("type").is_some_and(|t| {
        *t == "array"
            || t.as_array()
                .is_some_and(|ts| ts.iter().any(|t| *t == "array"))
    });
    Parameter {
        name: name.to_string(),
        location,
        required,
        description,
        schema,
        explode: (location == "query" && list).then_some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
        match v {
            Value::Object(m) => {
                out.extend(m.get("$ref").and_then(Value::as_str));
                m.values().for_each(|v| refs(v, out));
            }
            Value::Array(a) => a.iter().for_each(|v| refs(v, out)),
            _ => {}
        }
    }

    #[test]
    fn every_op_is_described_and_every_ref_resolves() {
        let doc = serde_json::to_value(document(OPS.iter())).unwrap();
        let paths = doc["paths"].as_object().unwrap();
        for op in OPS.iter() {
            let (_, item) = paths
                .iter()
                .find(|(p, _)| shape(p) == shape(op.path))
                .expect(op.path);
            assert_eq!(
                item[op.method.to_lowercase()]["operationId"],
                op.mcp,
                "{op:?}"
            );
        }
        let mut found = Vec::new();
        refs(&doc, &mut found);
        assert!(!found.is_empty());
        for r in found {
            let name = r.strip_prefix(DEFS).unwrap_or_else(|| panic!("{r}"));
            assert!(doc["components"]["schemas"].get(name).is_some(), "{r}");
        }

        // path params leave the body; GET fields become query params
        let add = &doc["paths"]["/api/papers/{source_id}/tags"]["post"];
        assert_eq!(add["parameters"][0]["in"], "path");
        let body = &add["requestBody"]["content"][JSON]["schema"];
        assert!(
            body["properties"].get("tags").is_some()
                && body["properties"].get("source_id").is_none()
        );
        let list = &doc["paths"]["/api/history/library/diff"]["get"]["parameters"][0];
        assert_eq!(
            (&list["name"], &list["in"], &list["required"]),
            (&"at".into(), &"query".into(), &true.into())
        );
    }
}
