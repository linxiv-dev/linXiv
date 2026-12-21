//! Operations: one `#[derive(Op)]` declaration per params struct, collected in
//! [`OPS`]. The router, CLI and MCP server build their surfaces from it.

use std::any::{Any, TypeId};
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::DeserializeOwned;
use serde::Serialize;
use ts_rs::TS;

use crate::config;
use crate::error::{at_path, CoreError, Result};
use crate::service::db_admin::Db;

pub use crate::{op_state, register_op};
pub use junc_opt::Op;

/// The base64 of `file_b64` and the vault's binary data.
pub use base64::engine::general_purpose::STANDARD as BASE64;

#[doc(hidden)]
pub use {clap, linkme, rusqlite::Connection, serde_json::Value};

/// Every declared operation, collected at link time.
#[linkme::distributed_slice]
pub static OPS: [OpEntry];

/// Every state type this binary's ops can ask a [`Host`] for, and whether it has one.
#[linkme::distributed_slice]
pub static STATES: [(&'static str, fn(&Host) -> bool)];

/// The method of a route that serves every method. Its op has path params only and reads the
/// rest of its [`Request`] itself: a door does not parse the body.
// For /mcp, an op by the owner's wish: rmcp answers every method (mcp_answers_every_method_itself).
pub const ANY: &str = "ANY";

/// The HTTP request an op answers, for what its fields don't hold. Never the Authorization,
/// and no body unless the route is [`ANY`].
pub type Request = http::Request<bytes::Bytes>;

op_state!(Request);

/// A type [`Host::state`] gives, declared by `op_state!`.
pub trait State: Any + Send + Sync {}

/// A declared operation: built from the request, then run by a door.
pub trait Op {
    /// The op's struct, or [`NoParams`] when its fields are the row it returns.
    type Params: Send + 'static;
    /// The declared method and path.
    const ROUTE: (&'static str, &'static str);
    /// The declared path or alias that matched, the request's segments, raw query and JSON body.
    fn from_route(
        path: &str,
        segs: &[impl Borrow<str>],
        query: &str,
        body: Option<&Value>,
    ) -> Result<Self::Params>;
    /// The work this op does.
    fn run(p: Self::Params) -> Job;
}

// No doc comment: clap and schemars would show it for every such op.
#[derive(clap::Args, serde::Deserialize, JsonSchema, TS)]
pub struct NoParams {}

/// Who may call an op over iroh Remote Query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Remote {
    /// Not served remotely.
    Closed,
    /// Any querying role.
    Read,
    /// The read-write role.
    Write,
    /// Fetches from an external provider on the node's quota.
    Provider,
}

/// What an async op gets: the shared database and the managed PDF and vault directories.
#[derive(Clone)]
pub struct Host {
    pub db: Arc<Db>,
    pub pdf_dir: PathBuf,
    pub vault_dir: PathBuf,
    /// Called from another machine (iroh Remote Query, `/mcp`): server paths are off limits.
    pub remote: bool,
    /// What the process adds, one value per type.
    states: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl Host {
    pub fn new(db: impl Into<Arc<Db>>, pdf_dir: PathBuf, vault_dir: PathBuf) -> Self {
        Self {
            db: db.into(),
            pdf_dir,
            vault_dir,
            remote: false,
            states: HashMap::new(),
        }
    }

    /// A host on the user's data directory, created first; `db` then opens its database.
    pub fn open(db: impl FnOnce() -> Result<Db>) -> Result<Self> {
        config::init_data_dir()?;
        Ok(Self::new(db()?, config::pdf_dir(), config::vault_dir()))
    }

    /// The same host called from another machine.
    pub fn remote(mut self) -> Self {
        self.remote = true;
        self
    }

    /// The same host with `state` for [`Host::state`].
    pub fn with<T: State>(mut self, state: Arc<T>) -> Self {
        self.states.insert(TypeId::of::<T>(), state);
        self
    }

    /// The `T` this process runs with; without one it has no such route.
    pub fn state<T: State>(&self) -> Result<Arc<T>> {
        self.states
            .get(&TypeId::of::<T>())
            .and_then(|state| state.clone().downcast().ok())
            .ok_or_else(|| CoreError::NotFound("route not found".into()))
    }

    /// Run `f` with the connection on a blocking thread (long file work).
    pub async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.try_with(f)?)
            .await
            .map_err(|e| CoreError::Internal(e.to_string()))?
    }
}

/// A boxed `Send` future, as async ops return.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Parsed input, ready to run.
pub enum Job {
    /// Runs under the connection lock.
    Db(Box<dyn FnOnce(&mut Connection) -> Result<Value> + Send>),
    /// Awaits outside the lock (network); takes the lock itself when needed.
    Host(Box<dyn FnOnce(Host) -> BoxFuture<Result<Value>> + Send>),
    /// As `Host`, for a reply that is bytes.
    File(Box<dyn FnOnce(Host) -> BoxFuture<Result<FileOut>> + Send>),
}

impl Job {
    /// Run on `host`; a `Db` job blocks on the lock in place.
    pub async fn exec(self, host: Host) -> Result<Reply> {
        Ok(match self {
            Job::Db(f) => Reply::Json(host.db.try_with(f)??),
            Job::Host(f) => Reply::Json(f(host).await?),
            Job::File(f) => Reply::File(f(host).await?),
        })
    }
}

#[cfg(test)]
impl Job {
    /// Run a `Db` job on `conn`.
    pub(crate) fn on(self, conn: &mut Connection) -> Result<Value> {
        let Job::Db(run) = self else {
            panic!("not a Db job")
        };
        run(conn)
    }
}

/// What an op replied.
pub enum Reply {
    Json(Value),
    File(FileOut),
}

impl Reply {
    /// For the doors that carry JSON only.
    pub fn json(self) -> Result<Value> {
        match self {
            Reply::Json(value) => Ok(value),
            Reply::File(_) => Err(CoreError::BadRequest(
                "the reply is a file, sent over HTTP only".into(),
            )),
        }
    }
}

/// One operation, type-erased. Built by `#[derive(Op)]`.
pub struct OpEntry {
    pub method: &'static str,
    /// `{name}` segments bind to the field of that name.
    pub path: &'static str,
    pub noun: &'static str,
    pub verb: &'static str,
    /// Back-compat CLI paths, one or more words each.
    pub aliases: &'static [&'static [&'static str]],
    /// Back-compat routes (method and path), with the same params.
    pub route_aliases: &'static [(&'static str, &'static str)],
    pub mcp: &'static str,
    /// Back-compat MCP tool names, each with the JSON keys it lacks.
    pub mcp_aliases: &'static [(&'static str, &'static [&'static str])],
    /// The struct's doc comment.
    pub doc: &'static str,
    pub remote: Remote,
    /// Whether a successful call wakes the sync loops: not a GET, nor opted out, nor
    /// ANY, whose op is a door to other ops that nudge for themselves.
    pub mutates: bool,
    /// Schema of the whole params struct (MCP input).
    pub input: fn(&mut SchemaGenerator) -> Schema,
    /// Schema of what `run` returns.
    pub output: fn(&mut SchemaGenerator) -> Schema,
    /// The job for a matched path, its segments, raw query and JSON body.
    pub route: fn(&str, &[&str], &str, Option<&Value>) -> Result<Job>,
    /// From the params struct as one JSON object (MCP arguments).
    pub call: fn(Value) -> Result<Job>,
    pub cli_args: fn(clap::Command) -> clap::Command,
    pub cli_call: fn(&clap::ArgMatches) -> Result<Job>,
    /// Whether the params carry a server path (a `PathBuf`, at any depth).
    pub takes_path: fn() -> bool,
    /// Adds the TypeScript declarations of the params and output types.
    pub ts: fn(&mut TsDecls),
}

impl OpEntry {
    /// Never a tool on headless `/mcp`: not opened to remote callers, or takes a server path.
    // `remote` is `Closed` when omitted, so a new op is blocked until it is declared open.
    pub fn local_only(&self) -> bool {
        self.remote == Remote::Closed || (self.takes_path)()
    }

    /// Every MCP tool of this op, the declared one first.
    pub fn tools(&'static self) -> impl Iterator<Item = OpTool> {
        std::iter::once((self.mcp, [].as_slice()))
            .chain(self.mcp_aliases.iter().copied())
            .map(move |(name, without)| OpTool {
                op: self,
                name,
                without,
            })
    }

    /// Every method and path this op is served under, the declared ones first.
    pub fn routes(&self) -> impl Iterator<Item = (&'static str, &'static str)> {
        std::iter::once((self.method, self.path)).chain(self.route_aliases.iter().copied())
    }
}

/// One MCP tool of an op: under its own name, or under an alias that may lack some fields.
#[derive(Clone, Copy)]
pub struct OpTool {
    pub op: &'static OpEntry,
    pub name: &'static str,
    /// JSON keys left out of the schema and refused in a call.
    without: &'static [&'static str],
}

impl OpTool {
    /// The op's doc; an alias says what it is an alias of and what it lacks.
    pub fn doc(&self) -> String {
        if self.name == self.op.mcp {
            return self.op.doc.to_owned();
        }
        let lacks = match self.without {
            [] => String::new(),
            keys => format!(" without `{}`", keys.join("`, `")),
        };
        format!(
            "Alias of `{}`{lacks}, kept for one release. {}",
            self.op.mcp, self.op.doc
        )
    }

    /// Schema of the arguments.
    pub fn input(&self, g: &mut SchemaGenerator) -> Schema {
        let mut schema = (self.op.input)(g);
        for key in self.without {
            if let Some(Value::Object(props)) = schema.get_mut("properties") {
                props.remove(*key);
            }
            if let Some(Value::Array(required)) = schema.get_mut("required") {
                required.retain(|name| name != key);
            }
        }
        schema
    }

    /// The job for a call with these arguments.
    pub fn call(&self, args: Value) -> Result<Job> {
        if let Some(key) = self.without.iter().find(|key| args.get(**key).is_some()) {
            return Err(CoreError::Validation(format!(
                "{} takes no `{key}`",
                self.name
            )));
        }
        (self.op.call)(args)
    }
}

fn matches(path: &str, segs: &[impl AsRef<str>]) -> bool {
    spans(path, segs).is_some_and(|mut spans| {
        spans.all(|(w, got)| match w.starts_with('{') {
            true => got.iter().all(|g| !g.as_ref().is_empty()),
            false => got[0].as_ref() == w,
        })
    })
}

impl std::fmt::Debug for OpEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.method, self.path)
    }
}

/// TypeScript declarations by name, collected from types and all they reference.
pub struct TsDecls {
    cfg: ts_rs::Config,
    seen: HashSet<TypeId>,
    pub decls: BTreeMap<String, String>,
}

impl TsDecls {
    pub fn new(cfg: ts_rs::Config) -> Self {
        Self {
            cfg,
            seen: HashSet::new(),
            decls: BTreeMap::new(),
        }
    }

    /// Declare `T` and every type it references.
    pub fn add<T: TS + 'static + ?Sized>(&mut self) {
        if !self.seen.insert(TypeId::of::<T>()) {
            return;
        }
        // only a derived type has a path; `ident` and `decl` panic on others. One
        // renamed to the type it is (`string`) needs no declaration.
        if T::output_path().is_some() {
            let name = T::ident(&self.cfg);
            if T::inline(&self.cfg) != name {
                let decl = T::decl(&self.cfg);
                if let Some(other) = self.decls.insert(name.clone(), decl.clone()) {
                    assert_eq!(other, decl, "two types export the name {name}");
                }
            }
        }
        T::visit_dependencies(self);
        T::visit_generics(self);
    }
}

impl ts_rs::TypeVisitor for TsDecls {
    fn visit<T: TS + 'static + ?Sized>(&mut self) {
        self.add::<T>();
    }
}

/// An op and the one of its paths that matched a request.
#[derive(Clone, Copy)]
pub struct Matched {
    pub op: &'static OpEntry,
    path: &'static str,
}

impl Matched {
    /// The job for the request whose segments matched.
    pub fn job(&self, segs: &[impl AsRef<str>], query: &str, body: Option<&Value>) -> Result<Job> {
        let segs: Vec<&str> = segs.iter().map(AsRef::as_ref).collect();
        (self.op.route)(self.path, &segs, query, body)
    }
}

/// The op serving `method` on these segments: the method itself beats [`ANY`], literals beat
/// params (the leftmost first), then declared beats alias.
pub fn find(method: &str, segs: &[impl AsRef<str>]) -> Option<Matched> {
    OPS.iter()
        .flat_map(|op| op.routes().map(move |route| (op, route)))
        .filter(|(_, (m, path))| [method, ANY].contains(m) && matches(path, segs))
        .max_by_key(|(op, (m, path))| {
            // Literal segments beat params, the leftmost first.
            let literal: Vec<bool> = pattern(path).map(|s| !s.starts_with('{')).collect();
            let literals = literal.iter().filter(|l| **l).count();
            (*m == method, literals, literal, *path == op.path)
        })
        .map(|(op, (_, path))| Matched { op, path })
}

/// A route, CLI leaf or MCP tool that two ops of this binary claim, so one is hidden.
#[cfg(any(test, feature = "claimed-twice"))]
pub fn claimed_twice() -> Option<String> {
    let mut seen = HashSet::new();
    let routes = || OPS.iter().flat_map(OpEntry::routes);
    let any = routes().filter(|(method, _)| *method == ANY);
    let any: HashSet<String> = any.map(|(_, path)| shape(path)).collect();
    let mut names = OPS.iter().flat_map(|op| {
        // a path served under every method is claimed under each
        let routes = op.routes().map(|(method, path)| match shape(path) {
            shape if any.contains(&shape) => format!("{ANY} {shape}"),
            shape => format!("{method} {shape}"),
        });
        let leaves = std::iter::once(vec![op.noun, op.verb])
            .chain(op.aliases.iter().map(|a| a.to_vec()))
            .map(|words| format!("cli {}", words.join(" ")));
        let names = leaves.chain(routes);
        names.chain(op.tools().map(|t| format!("mcp {}", t.name)))
    });
    names.find(|name| !seen.insert(name.clone()))
}

/// The name in a `{name}` or `{name..}` segment.
pub(crate) fn param_name(seg: &str) -> Option<&str> {
    let name = seg.strip_prefix('{')?.strip_suffix('}')?;
    Some(name.trim_end_matches(".."))
}

/// `path` with its params unnamed: what two routes may not share.
pub(crate) fn shape(path: &str) -> String {
    let segs = pattern(path).map(|s| param_name(s).map_or(s, |_| "{}"));
    segs.collect::<Vec<_>>().join("/")
}

fn pattern(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|s| !s.is_empty())
}

/// Each pattern segment of `path` with the `segs` it covers: one each, except a
/// `{name..}` segment, which takes one or more. None when the counts can't line up.
fn spans<'a, S>(path: &'a str, segs: &'a [S]) -> Option<impl Iterator<Item = (&'a str, &'a [S])>> {
    let rest = pattern(path).position(|w| w.ends_with("..}"));
    let extra = segs.len().checked_sub(pattern(path).count())?;
    if rest.is_none() && extra > 0 {
        return None;
    }
    let mut at = 0;
    Some(pattern(path).enumerate().map(move |(i, w)| {
        let n = if Some(i) == rest { extra + 1 } else { 1 };
        at += n;
        (w, &segs[at - n..at])
    }))
}

// ---- what the `register_op!` expansion calls ----------------------------

#[doc(hidden)]
pub struct ByRef;
#[doc(hidden)]
pub struct ByMut;
#[doc(hidden)]
pub struct NoArgs;
#[doc(hidden)]
pub struct Async;
#[doc(hidden)]
pub struct AsyncFile;

/// A run fn: `(&Connection [, &Params]) | (&mut Connection, &Params) -> Result<Output>`,
/// or `async (Host, Params) -> Result<Output>`. `M` only tells the shapes apart.
pub trait Run<P, O, M> {
    fn job(self, p: P) -> Job;
}

fn to_value<O: Serialize>(out: Result<O>) -> Result<Value> {
    Ok(serde_json::to_value(out?)?)
}

impl<P, O, F> Run<P, O, ByRef> for F
where
    P: Send + 'static,
    O: Serialize,
    F: Fn(&Connection, &P) -> Result<O> + Send + 'static,
{
    fn job(self, p: P) -> Job {
        Job::Db(Box::new(move |conn| to_value(self(conn, &p))))
    }
}

impl<P, O, F> Run<P, O, ByMut> for F
where
    P: Send + 'static,
    O: Serialize,
    F: Fn(&mut Connection, &P) -> Result<O> + Send + 'static,
{
    fn job(self, p: P) -> Job {
        Job::Db(Box::new(move |conn| to_value(self(conn, &p))))
    }
}

impl<P, O, F> Run<P, O, NoArgs> for F
where
    O: Serialize,
    F: Fn(&Connection) -> Result<O> + Send + 'static,
{
    fn job(self, _: P) -> Job {
        Job::Db(Box::new(move |conn| to_value(self(conn))))
    }
}

impl<P, O, F, Fut> Run<P, O, Async> for F
where
    P: Send + 'static,
    O: Serialize,
    F: Fn(Host, P) -> Fut + Send + 'static,
    Fut: Future<Output = Result<O>> + Send + 'static,
{
    fn job(self, p: P) -> Job {
        Job::Host(Box::new(move |host| {
            Box::pin(async move { to_value(self(host, p).await) })
        }))
    }
}

// A `FileOut` is not `Serialize`, so this and the impl above never both apply.
impl<P, F, Fut> Run<P, FileOut, AsyncFile> for F
where
    P: Send + 'static,
    F: Fn(Host, P) -> Fut + Send + 'static,
    Fut: Future<Output = Result<FileOut>> + Send + 'static,
{
    fn job(self, p: P) -> Job {
        Job::File(Box::new(move |host| Box::pin(self(host, p))))
    }
}

#[doc(hidden)]
pub fn output_schema<P, O: JsonSchema, M>(_: impl Run<P, O, M>, g: &mut SchemaGenerator) -> Schema {
    g.subschema_for::<O>()
}

/// Add `P` and `O` with everything they reference; a missing `TS` derive is a compile error.
#[doc(hidden)]
pub fn op_types<P: TS + 'static, O: TS + 'static, M>(_: impl Run<P, O, M>, out: &mut TsDecls) {
    out.add::<P>();
    out.add::<O>();
}

/// Whether `P` carries a `PathBuf`, read off the type graph its `TS` derive visits.
#[doc(hidden)]
pub fn takes_path<P: TS + 'static>() -> bool {
    let mut types = TsDecls::new(ts_rs::Config::default());
    types.add::<P>();
    types.seen.contains(&TypeId::of::<PathBuf>())
}

#[doc(hidden)]
pub fn route_job<T: Op>(
    path: &str,
    segs: &[&str],
    query: &str,
    body: Option<&Value>,
) -> Result<Job> {
    T::from_route(path, segs, query, body).map(T::run)
}

#[doc(hidden)]
pub fn args_job<T: Op<Params: DeserializeOwned>>(args: Value) -> Result<Job> {
    <T::Params as serde::Deserialize>::deserialize(args)
        .map(T::run)
        .map_err(|e| CoreError::Validation(e.to_string()))
}

#[doc(hidden)]
pub fn cli_job<T: Op<Params: clap::FromArgMatches>>(m: &clap::ArgMatches) -> Result<Job> {
    <T::Params as clap::FromArgMatches>::from_arg_matches(m)
        .map(T::run)
        .map_err(|e| CoreError::Validation(e.to_string()))
}

/// Where an op's non-path fields come from: the query string or the JSON body.
#[doc(hidden)]
pub mod input {
    use super::*;

    /// The raw query string as `T`.
    pub fn query<T: DeserializeOwned>(query: &str, _: Option<&Value>) -> Result<T> {
        serde_urlencoded::from_str(query).map_err(|e| CoreError::Validation(e.to_string()))
    }

    /// No fields: an [`ANY`] route's op has none.
    pub fn none<T: DeserializeOwned>(_: &str, _: Option<&Value>) -> Result<T> {
        body("", None)
    }

    /// The JSON body as `T`; no body reads as `{}`.
    pub fn body<T: DeserializeOwned>(_: &str, body: Option<&Value>) -> Result<T> {
        let empty = Value::Object(Default::default());
        T::deserialize(body.unwrap_or(&empty)).map_err(|e| CoreError::Validation(e.to_string()))
    }
}

/// serde's default for a field that defaults to 1.
pub fn one() -> i64 {
    1
}

/// The default for a field that defaults to 20.
pub fn twenty() -> i64 {
    20
}

/// serde's default for a field that defaults to true.
pub fn yes() -> bool {
    true
}

/// A list field read from a JSON array or one comma-separated string (a query value).
pub fn comma_list<'de, D, T>(de: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr + serde::Deserialize<'de>,
    T::Err: std::fmt::Display,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Raw<T> {
        List(Vec<T>),
        Joined(String),
    }
    match <Raw<T> as serde::Deserialize>::deserialize(de)? {
        Raw::List(v) => Ok(v),
        Raw::Joined(s) => s
            .split(',')
            .filter(|w| !w.is_empty())
            .map(|w| w.parse().map_err(serde::de::Error::custom))
            .collect(),
    }
}

/// A file argument: a local path (CLI, MCP) or the bytes as base64 (the GUI, uploads).
// One op per upload takes either, so the doors share it; remote callers may only send bytes.
#[derive(clap::Args, serde::Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct FileIn {
    /// Path to the file on this machine.
    #[arg(required_unless_present = "file_b64")]
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// The file's bytes, base64-encoded.
    #[arg(long, conflicts_with = "path")]
    #[serde(default)]
    pub file_b64: Option<String>,
}

const NEITHER: &str = "give path or file_b64";

impl FileIn {
    /// The bytes, or 413 `too_large` when the size is past `max`, checked first
    /// (base64 gives an upper bound). A remote caller's `path` is refused
    /// before the stat, so the server's filesystem gives up nothing: a
    /// missing path and one over the limit answer the same.
    pub fn read_within(&self, host: &Host, max: u64, too_large: &str) -> Result<Vec<u8>> {
        let size = match (&self.path, &self.file_b64) {
            (_, Some(b)) => (b.len() / 4 * 3) as u64,
            (Some(_), None) if host.remote => {
                return Err(CoreError::BadRequest(
                    "a remote caller must send file_b64, not a path".into(),
                ))
            }
            (Some(p), None) => std::fs::metadata(p)
                .map_err(at_path(p, CoreError::BadRequest))?
                .len(),
            (None, None) => return Err(CoreError::Validation(NEITHER.into())),
        };
        if size > max {
            return Err(CoreError::TooLarge(too_large.into()));
        }
        self.read(host)
    }

    /// The file's bytes; `path` is refused for a remote caller.
    pub fn read(&self, host: &Host) -> Result<Vec<u8>> {
        use base64::Engine;
        match (&self.path, &self.file_b64) {
            (Some(_), Some(_)) => Err(CoreError::Validation(
                "give path or file_b64, not both".into(),
            )),
            (None, Some(b)) => BASE64
                .decode(b)
                .map_err(|e| CoreError::BadRequest(format!("Invalid base64: {e}"))),
            (Some(_), None) if host.remote => Err(CoreError::BadRequest(
                "a remote caller must send file_b64, not a path".into(),
            )),
            (Some(p), None) => std::fs::read(p).map_err(at_path(p, CoreError::BadRequest)),
            (None, None) => Err(CoreError::Validation(NEITHER.into())),
        }
    }
}

/// Bytes, not JSON.
// As a reply, with a status and headers of its own.
#[derive(JsonSchema, TS)]
#[schemars(inline, with = "String", extend("format" = BINARY))]
#[ts(type = "never")]
pub struct FileOut(pub http::Response<Vec<u8>>);

impl FileOut {
    /// A 200 of this content type.
    pub fn new(content_type: &'static str, bytes: impl Into<Vec<u8>>) -> Self {
        let mut file = http::Response::new(bytes.into());
        let kind = http::HeaderValue::from_static(content_type);
        file.headers_mut().insert(http::header::CONTENT_TYPE, kind);
        Self(file)
    }
}

/// The schema format of a [`FileOut`].
pub(crate) const BINARY: &str = "binary";

/// CLI value parser for a JSON-typed field (`--field '{"k": 1}'`).
pub fn json_arg<T: DeserializeOwned>(s: &str) -> std::result::Result<T, String> {
    serde_json::from_str(s).map_err(|e| e.to_string())
}

/// `value` when it is 1 to `most`; `what` starts the refusal ("limit must be").
pub fn up_to(most: i64, what: &str, value: i64) -> Result<i64> {
    if (1..=most).contains(&value) {
        return Ok(value);
    }
    let why = format!("{what} between 1 and {most}");
    Err(CoreError::Validation(why))
}

/// One pass at a time: the slot's guard, or 409 `busy` while another holds it.
pub fn single_flight(
    slot: &'static tokio::sync::Mutex<()>,
    busy: &str,
) -> Result<tokio::sync::MutexGuard<'static, ()>> {
    slot.try_lock()
        .map_err(|_| CoreError::Conflict(busy.into()))
}

/// One paced pass, `slot` held: the candidates, `fetch` with no DB lock held, then `apply`.
/// With the candidate count and what `fetch` hands back beside its results.
pub async fn pass<C, F, K, A>(
    host: &Host,
    (slot, busy): (&'static tokio::sync::Mutex<()>, &str),
    candidates: impl FnOnce(&mut Connection) -> Result<Vec<C>> + Send + 'static,
    fetch: impl AsyncFnOnce(&[C]) -> Result<(F, K)>,
    apply: impl FnOnce(&mut Connection, &[C], &F) -> Result<A> + Send + 'static,
) -> Result<(usize, A, K)>
where
    C: Send + 'static,
    F: Send + 'static,
    A: Send + 'static,
{
    let _guard = single_flight(slot, busy)?;
    let candidates = host.blocking(candidates).await?;
    let (fetched, kept) = fetch(&candidates).await?;
    let checked = candidates.len();
    let applied = host
        .blocking(move |conn| apply(conn, &candidates, &fetched))
        .await?;
    Ok((checked, applied, kept))
}

/// "Note 5 not found": no row for this param.
#[doc(hidden)]
pub fn not_found(noun: &str, param: &dyn std::fmt::Display) -> CoreError {
    let mut noun = noun.replace('-', " ");
    noun[..1].make_ascii_uppercase();
    CoreError::NotFound(format!("{noun} {param} not found"))
}

/// Path param `name` of `path`, read from `segs` (a `{name..}` param joins its segments).
#[doc(hidden)]
pub fn path_param<T: std::str::FromStr>(
    path: &str,
    segs: &[impl Borrow<str>],
    name: &str,
) -> Result<T> {
    let raw = spans(path, segs)
        .and_then(|mut spans| spans.find(|(w, _)| param_name(w) == Some(name)))
        .map_or_else(String::new, |(_, got)| got.join("/"));
    raw.parse()
        .map_err(|_| CoreError::Validation(format!("Invalid path parameter: {raw:?}")))
}

/// [`Run`] as a value of what `#[derive(Op)]` hands on: a function, an expression
/// that is a `Result`, or the op's own statement.
#[doc(hidden)]
#[macro_export]
macro_rules! op_run {
    ($ty:ident, $p:path, [], fn $run:path) => { $run };
    ($ty:ident, $p:path, [], conn |$conn:ident, $a:ident| $e:expr) => {
        |$conn: &mut $crate::op::Connection, $a: &$p| -> $crate::error::Result<_> {
            let _ = (&$conn, $a);
            $e
        }
    };
    ($ty:ident, $p:path, [], host |$host:ident, $a:ident| $e:expr) => {
        |$host: $crate::op::Host, $a: $p| async move {
            let _ = (&$host, &$a);
            let out: $crate::error::Result<_> = $e;
            out
        }
    };
    ($ty:ident, $p:path, [], resolve |$conn:ident, $a:ident| { $e:expr } fn $run:path
        $(=> |$key:ident| $wrap:expr)?) => {
        |$conn: &mut $crate::op::Connection, $a: &$p| -> $crate::error::Result<_> {
            let resolved = $e?;
            $run($conn, resolved)$(.map(|$key| $wrap))?
        }
    };
    ($ty:ident, $p:path, [$($w:tt)*], check |$conn:ident, $a:ident| { $e:expr } $($run:tt)+) => {
        |$conn: &$crate::op::Connection, $a: &$p| {
            let checked: $crate::error::Result<()> = $e;
            checked?;
            ($crate::op_run!($ty, $p, [$($w)*], $($run)+))($conn, $a)
        }
    };
    ($ty:ident, $p:path, [$($w:ident { $key:ident })?], every) => {
        |conn: &$crate::op::Connection| {
            <$ty>::every(conn).map_err($crate::error::CoreError::from)$(.map(|$key| $w { $key }))?
        }
    };
    ($ty:ident, $p:path, [$($w:ident { $key:ident })?], rows) => {
        |conn: &$crate::op::Connection, p: &$p| {
            #[allow(unused_imports)]
            use $crate::storage::query::{DbCommand as _, DbStatement as _};
            p.rows(conn)$(.map(|$key| $w { $key }))?
        }
    };
    ($ty:ident, $p:path, [], done { $reply:expr }) => {
        |conn: &$crate::op::Connection, p: &$p| {
            $crate::storage::query::DbStatement::execute(p, conn).map(|_| $reply)
        }
    };
    ($ty:ident, $p:path, [], done { $reply:expr } |$a:ident| { $missing:expr }) => {
        |conn: &$crate::op::Connection, $a: &$p| {
            match $crate::storage::query::DbStatement::execute($a, conn)? {
                0 => Err($missing),
                _ => Ok($reply),
            }
        }
    };
    ($ty:ident, $p:path, [], row |$a:ident| { $missing:expr }) => {
        |conn: &$crate::op::Connection, $a: &$p| {
            $crate::storage::query::DbStatement::row($a, conn)?.ok_or_else(|| $missing)
        }
    };
    ($ty:ident, $p:path, [], row($noun:literal, $param:ident)) => {
        $crate::op_run!($ty, $p, [], row |p| { $crate::op::not_found($noun, &p.$param) })
    };
    ($ty:ident, $p:path, [], row) => {
        $crate::op_run!($ty, $p, [], row |p| {
            $crate::error::CoreError::Internal("no row came back".into())
        })
    };
}

/// Declare a type ops reach with [`Host::state`](crate::op::Host::state).
#[macro_export]
macro_rules! op_state {
    // A foreign type: the orphan rule wants a local one, so `$name` wraps and derefs to it.
    ($(#[$m:meta])* $name:ident = $ty:ty) => {
        $(#[$m])*
        struct $name($ty);
        impl ::std::ops::Deref for $name {
            type Target = $ty;
            fn deref(&self) -> &$ty {
                &self.0
            }
        }
        $crate::op_state!($name);
    };
    ($ty:ty) => {
        impl $crate::op::State for $ty {}
        const _: () = {
            #[$crate::op::linkme::distributed_slice($crate::op::STATES)]
            #[linkme(crate = $crate::op::linkme)]
            static HAS: (&str, fn(&$crate::op::Host) -> bool) =
                (stringify!($ty), |host| host.state::<$ty>().is_ok());
        };
    };
}

/// What `#[derive(Op)]` expands to: the `Op` impl and the registry entry.
#[doc(hidden)]
#[macro_export]
macro_rules! register_op {
    (ty: $ty:ident, params: own, $($rest:tt)*) => {
        $crate::register_op! { @ $ty, $ty, $($rest)* }
    };
    (ty: $ty:ident, params: none, $($rest:tt)*) => {
        $crate::register_op! { @ $ty, $crate::op::NoParams, $($rest)* }
    };
    (
        @ $ty:ident, $params:path, method: $method:ident, path: $path:literal,
        noun: $noun:literal, verb: $verb:literal, mcp: $mcp:literal, doc: $doc:literal,
        remote: $remote:ident, mutates: [$($mutates:expr)?], aliases: [$([$($aw:literal),+]),*],
        route_aliases: [$($am:ident $ap:literal),*], mcp_aliases: [$($ma:literal without [$($mw:literal),*]),*],
        run: { $($run:tt)* }, reply: { $($reply:ident { $key:ident })? },
        path_fields: [$($pf:ident),*], fields: $from:ident $fields:ident { $($ff:ident),* },
        flattened: [$($flat:ty),*],
    ) => {
        $(
            #[derive(::serde::Serialize, ::schemars::JsonSchema, ::ts_rs::TS)]
            struct $reply {
                $key: Vec<<$ty as $crate::storage::query::DbStatement>::Row>,
            }
        )?

        type Params = $params;
        impl $crate::op::Op for $ty {
            type Params = Params;
            const ROUTE: (&'static str, &'static str) = (stringify!($method), $path);
            fn from_route(
                _path: &str,
                _segs: &[impl ::std::borrow::Borrow<str>],
                query: &str,
                body: Option<&$crate::op::Value>,
            ) -> $crate::error::Result<Params> {
                let _fields: $fields = $crate::op::input::$from(query, body)?;
                Ok(Params {
                    $($pf: $crate::op::path_param(_path, _segs, stringify!($pf))?,)*
                    $($ff: _fields.$ff,)*
                })
            }
            fn run(p: Params) -> $crate::op::Job {
                $crate::op::Run::<Params, _, _>::job(
                    $crate::op_run!($ty, Params, [$($reply { $key })?], $($run)*),
                    p,
                )
            }
        }

        #[$crate::op::linkme::distributed_slice($crate::op::OPS)]
        #[linkme(crate = $crate::op::linkme)]
        static ENTRY: $crate::op::OpEntry = $crate::op::OpEntry {
            method: stringify!($method),
            path: $path,
            noun: $noun,
            verb: $verb,
            aliases: &[$(&[$($aw),+]),*],
            route_aliases: &[$((stringify!($am), $ap)),*],
            mcp: $mcp,
            mcp_aliases: &[$(($ma, &[$($mw),*])),*],
            doc: $doc,
            remote: $crate::op::Remote::$remote,
            mutates: !matches!(stringify!($method).as_bytes(), b"GET" | b"ANY") $(&& $mutates)?,
            input: |g| g.root_schema_for::<Params>(),
            output: |g| {
                let run = $crate::op_run!($ty, Params, [$($reply { $key })?], $($run)*);
                $crate::op::output_schema::<Params, _, _>(run, g)
            },
            route: $crate::op::route_job::<$ty>,
            call: $crate::op::args_job::<$ty>,
            cli_args: |c| <Params as $crate::op::clap::Args>::augment_args(
                c.about($doc.trim_end_matches('.')),
            ),
            cli_call: $crate::op::cli_job::<$ty>,
            takes_path: $crate::op::takes_path::<Params>,
            ts: |out| {
                let run = $crate::op_run!($ty, Params, [$($reply { $key })?], $($run)*);
                $crate::op::op_types::<Params, _, _>(run, out);
                // ts-rs inlines these instead of referencing them
                $(out.add::<$flat>();)*
            },
        };
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comma_lists_read_arrays_and_joined_strings() {
        #[derive(serde::Deserialize)]
        struct Q {
            #[serde(default, deserialize_with = "comma_list")]
            ids: Vec<String>,
        }
        let q: Q = input::query("ids=a,,b%2Fc", None).unwrap();
        assert_eq!(q.ids, ["a", "b/c"]);
        let q: Q = input::body("", Some(&serde_json::json!({"ids": ["a,b"]}))).unwrap();
        assert_eq!(q.ids, ["a,b"]);
        let q: Q = input::query("", None).unwrap();
        assert!(q.ids.is_empty());
    }

    #[test]
    fn rest_params_take_the_middle_segments() {
        let path = "/api/trash/{source_id..}/restore";
        let segs = ["api", "trash", "math-ph", "0309136", "restore"];
        let id: String = path_param(path, &segs, "source_id").unwrap();
        assert_eq!(id, "math-ph/0309136");
        assert!(spans(path, &segs[..3]).is_none());
        assert_eq!(
            spans(path, &segs[..4]).unwrap().nth(2).unwrap().1,
            ["math-ph"]
        );
    }

    /// An op whose fields are its row takes no params, through either door.
    #[test]
    fn a_row_op_runs_from_the_registry() {
        let mut conn = crate::test_support::db();
        conn.execute("INSERT INTO TAG (TAG) VALUES ('b'), ('a')", [])
            .unwrap();
        let op = find("GET", &["api", "tag-labels"]).unwrap();
        let empty = Value::Object(Default::default());
        for job in [op.job(&[""; 0], "", None), (op.op.call)(empty)] {
            assert_eq!(
                job.unwrap().on(&mut conn).unwrap(),
                serde_json::json!(["a", "b"])
            );
        }
    }

    /// A change with a #[row] replies with it, by the last param wherever the path has it.
    #[test]
    fn a_change_replies_with_its_row() {
        let mut conn = crate::test_support::db();
        conn.execute("INSERT INTO PROJECT (PROJECT_FK, NAME) VALUES (1, 'p')", [])
            .unwrap();
        let mut post = |id: &str, verb: &str| {
            let segs = ["api", "projects", id, verb];
            let job = find("POST", &segs).unwrap().job(&segs, "", None);
            job.unwrap().on(&mut conn).map_err(|e| e.to_string())
        };
        let archived = serde_json::json!({"archived_project_id": 1});
        assert_eq!(post("1", "archive"), Ok(archived));
        let restored = serde_json::json!({"ok": true, "restored_project_id": 1});
        assert_eq!(post("1", "restore"), Ok(restored));
        assert_eq!(post("9", "archive"), Err("Project 9 not found".into()));
    }

    /// A type that stands for a string is one in the schemas and in TypeScript.
    #[test]
    fn string_types_are_inline_strings() {
        let op = |segs: &[&str]| find("GET", segs).unwrap().op;
        let mut g = SchemaGenerator::default();
        let labels = (op(&["api", "tag-labels"]).output)(&mut g).to_value();
        let strings = serde_json::json!({"type": "array", "items": {"type": "string"}});
        assert_eq!(labels, strings);
        let paper = op(&["api", "papers", "arxiv:1"]);
        let input = (paper.input)(&mut g).to_value();
        let id = &input["properties"]["source_id"];
        assert_eq!(id["type"], "string");
        assert!(id["description"]
            .as_str()
            .unwrap()
            .starts_with("Paper source id"));
        let mut ts = TsDecls::new(ts_rs::Config::default());
        (paper.ts)(&mut ts);
        assert!(ts.decls["PaperGet"].contains("source_id: string"));
        assert!(!ts.decls.contains_key("string"));
    }

    /// Two ops claiming one route, CLI leaf or MCP tool would silently hide one.
    #[test]
    fn ops_never_share_a_route_cli_leaf_or_tool() {
        assert_eq!(claimed_twice(), None);
    }

    /// A remote caller's `path` is refused before the filesystem is touched, so
    /// a missing path and one over the limit answer identically: the server's
    /// file layout is not an oracle (W1-2). `read()` alone would still refuse
    /// it, but only after `read_within` had already stat'ed the path.
    #[test]
    fn remote_paths_are_refused_before_the_stat() {
        let host = Host::new(Arc::new(Db::deferred()), PathBuf::new(), PathBuf::new()).remote();
        let refused = "a remote caller must send file_b64, not a path";
        let present = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        // A path that does not exist, and one that does (big enough to pass any
        // size cap): both must answer the same refusal, not an io error or 413.
        for path in [PathBuf::from("/no/such/file/anywhere"), present.clone()] {
            let file = FileIn {
                path: Some(path),
                file_b64: None,
            };
            // max is huge: the present file passes the size cap, so before the
            // fix it would reach read()'s refusal only after the stat.
            let err = file.read_within(&host, u64::MAX, "too big").unwrap_err();
            assert_eq!(err.to_string(), refused);
        }
        // A local caller is untouched by the guard.
        let local = Host::new(Arc::new(Db::deferred()), PathBuf::new(), PathBuf::new());
        let file = FileIn {
            path: Some(present),
            file_b64: None,
        };
        assert!(file.read_within(&local, u64::MAX, "too big").is_ok());
    }
}
