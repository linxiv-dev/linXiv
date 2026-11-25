//! Derives that describe an API endpoint once and get both sides from it:
//!
//! - `GET` / `POST`: how the endpoint travels over HTTP.
//! - `Op`: the server side: what runs it, and the names it is served under.
//! - `Select` / `Insert`: the database statement it runs, checked against the
//!   schema (and its public/private columns) while compiling.

extern crate proc_macro;

use proc_macro::TokenStream;
use quote::quote;
use syn::{
    Data, DeriveInput, Field, Fields, LitStr, Token, Type, parse::Result, parse_macro_input,
    punctuated::Punctuated,
};

// ---------------------------------------------------------------------------
// HTTP side: derive the method, URL, headers and body of a request.
//
// The struct needs `#[endpoint("/path")]`, and the crate using the derive
// must have an `ApiCommand` trait in scope.
//
// Keys: `host = "https://..."` goes before the path, `reply = Type` is the
// associated type `Reply` (default `()`). The path may end in a fixed `?key=value`.
// Fields: `{name}` / `{name..}` fill the path, `#[header("Name")]` is a header,
// the rest are pairs, named as serde names them. A `Vec` repeats its pair (or
// header), an `Option` that is `None` has none.
// ---------------------------------------------------------------------------

// Which HTTP method a derive stands for. GET puts the fields in the URL,
// POST puts them in the body.
enum Method {
    Get,
    Post,
}

// `attributes(...)` tells the compiler that `#[endpoint(...)]` and the field
// attributes belong to this derive, so it doesn't reject them as unknown.
#[proc_macro_derive(GET, attributes(endpoint, header, serde))]
pub fn derive_get(input: TokenStream) -> TokenStream {
    expand(input, |input| derive_api(input, Method::Get))
}

#[proc_macro_derive(POST, attributes(endpoint, header, serde))]
pub fn derive_post(input: TokenStream) -> TokenStream {
    expand(input, |input| derive_api(input, Method::Post))
}

// What every derive comes to: its output, or the compile error instead of it.
fn expand(
    input: TokenStream,
    derive: fn(&DeriveInput) -> Result<proc_macro2::TokenStream>,
) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive(&input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

// Shared by both derives. Unlike an attribute macro, a derive can't change the
// struct it's attached to: whatever it returns is added *next to* the struct.
fn derive_api(input: &DeriveInput, method: Method) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;

    // `#[endpoint("/users/{id}")]`, optionally with the method spelled out
    let endpoint = Endpoint::find(input, "endpoint")?;
    let (mut host, mut reply) = (quote! { "" }, quote! { () });
    for arg in &endpoint.args {
        match arg {
            OpArg::Key(key, value) if key == "host" => host = quote! { #value },
            OpArg::Key(key, value) if key == "reply" => reply = quote! { #value },
            _ => {
                return Err(syn::Error::new_spanned(
                    &endpoint.path,
                    "#[endpoint] takes only METHOD \"/path\", host = \"..\", reply = Type",
                ));
            }
        }
    }
    let derived = match method {
        Method::Get => "GET",
        Method::Post => "POST",
    };
    if let Some(m) = &endpoint.method
        && m != derived
    {
        return Err(syn::Error::new_spanned(
            m,
            format!("this is a {derived} derive"),
        ));
    }
    let fields = named_fields(input)?;
    let path_fields = endpoint.bind(&fields)?;

    // `{name}` segments are filled from the field of the same name; only a
    // `{name..}` keeps its slashes
    let path = endpoint.path.value();
    let url_args = path_fields
        .iter()
        .zip(&endpoint.params)
        .map(|(f, (_, seg))| {
            let ident = &f.ident;
            let keep = if seg.ends_with("..}") { "/" } else { "" };
            quote! { encode(&self.#ident, concat!("-._~!$&'()*+,;=:@", #keep)) }
        });
    let url_fmt = endpoint
        .params
        .iter()
        .fold(path.clone(), |p, (_, seg)| p.replace(seg, "{}"));
    let url = quote! { format!(concat!("{}", #url_fmt), #host, #(#url_args),*) };

    // One `key=value` pair or header per remaining field.
    let (mut pairs, mut headers) = (Vec::new(), Vec::new());
    for field in &fields {
        let in_path = path_fields.iter().any(|p| p.ident == field.ident);
        let header = field.attrs.iter().find(|a| a.path().is_ident("header"));
        for meta in serde_metas(&field.attrs)? {
            if !meta.path().is_ident("rename") || in_path || header.is_some() {
                return Err(syn::Error::new_spanned(
                    &meta,
                    "a request reads only `rename`, of a pair",
                ));
            }
        }
        if in_path {
            refuse_attr(&field.attrs, "header", "the path takes this field")?;
            continue;
        }
        let ident = field.ident.as_ref().unwrap();
        let key = wire_name(input, field)?;
        let push = match header {
            Some(attr) => {
                let key: LitStr = attr.parse_args()?;
                quote! { headers.push((#key, value.to_string())); }
            }
            None => quote! { params.push(format!("{}={}", form(#key), form(value))); },
        };
        let each = if is_vec(&field.ty) || is_type(&field.ty, "Option") {
            quote! { for value in &self.#ident { #push } }
        } else {
            quote! { { let value = &self.#ident; #push } }
        };
        match header {
            Some(_) => headers.push(each),
            None => pairs.push(each),
        }
    }

    // `#( ... )*` repeats its contents once per field
    let params = quote! {
        {
            #[allow(unused_mut)]
            let mut params: Vec<String> = Vec::new();
            #(#pairs)*
            params.join("&")
        }
    };

    let joint = if path.contains('?') { "&" } else { "?" };
    let body = match method {
        Method::Get => quote! {
            fn method(&self) -> &'static str { "GET" }
            fn url(&self) -> String {
                let params = #params;
                let joint = if params.is_empty() { "" } else { #joint };
                format!("{}{}{}", #url, joint, params)
            }
            fn body(&self) -> Option<String> { None }
        },
        Method::Post => quote! {
            fn method(&self) -> &'static str { "POST" }
            fn url(&self) -> String { #url }
            fn body(&self) -> Option<String> { Some(#params) }
        },
    };

    // The trait itself can't live in this crate (a proc-macro crate may only
    // export macros), so whoever uses the derive must have `ApiCommand` in scope.
    let (generics, ty_generics, bounds) = input.generics.split_for_impl();
    Ok(quote! {
        const _: () = {
            #[allow(unused)]
            fn encode(value: impl ToString, keep: &str) -> String {
                let encode = |b: u8| match b as char {
                    c if c.is_ascii_alphanumeric() || keep.contains(c) => c.to_string(),
                    _ => format!("%{b:02X}"),
                };
                value.to_string().bytes().map(encode).collect()
            }
            #[allow(unused)]
            fn form(value: impl ToString) -> String {
                encode(value, "*-._ ").replace(' ', "+")
            }
            impl #generics ApiCommand for #name #ty_generics #bounds {
                type Reply = #reply;
                #body
                fn headers(&self) -> Vec<(&'static str, String)> {
                    #[allow(unused_mut)]
                    let mut headers = Vec::new();
                    #(#headers)*
                    headers
                }
            }
        };
    })
}

// `METHOD "/path/{param}", key = value, ...`: the one path syntax, read by
// `#[endpoint]` and `#[op]` alike.
struct Endpoint {
    method: Option<syn::Ident>,
    path: LitStr,
    // `{name}` / `{name..}` params as (name, segment), in path order
    params: Vec<(String, String)>,
    args: Vec<OpArg>,
}

impl syn::parse::Parse for Endpoint {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let method = if input.peek(syn::Ident) {
            Some(input.parse()?)
        } else {
            None
        };
        let path: LitStr = input.parse()?;
        let mut params = Vec::new();
        let mut rest = false;
        let text = path.value();
        // The query is one more segment, which its `?` keeps from being a param.
        let query = text.find('?').unwrap_or(text.len());
        for seg in text[..query].split('/').chain([&text[query..]]) {
            if let Some(inner) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                // `{name..}` takes one or more segments; at most one per path
                let param = inner.strip_suffix("..").unwrap_or(inner);
                let bad = param.is_empty()
                    || !param.chars().all(|c| c.is_alphanumeric() || c == '_')
                    || (param != inner && std::mem::replace(&mut rest, true));
                if bad {
                    return Err(syn::Error::new_spanned(
                        &path,
                        format!("bad path param {seg:?}"),
                    ));
                }
                params.push((param.to_string(), seg.to_string()));
            } else if seg.contains(['{', '}']) {
                return Err(syn::Error::new_spanned(
                    &path,
                    format!("bad path segment {seg:?}"),
                ));
            }
        }
        let mut args = Vec::new();
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            args.push(input.parse()?);
        }
        Ok(Endpoint {
            method,
            path,
            params,
            args,
        })
    }
}

impl Endpoint {
    fn find(input: &DeriveInput, attr: &str) -> Result<Endpoint> {
        input
            .attrs
            .iter()
            .find(|a| a.path().is_ident(attr))
            .ok_or_else(|| {
                syn::Error::new_spanned(&input.ident, format!("missing #[{attr}(\"/path\")]"))
            })?
            .parse_args()
    }

    fn param_names(&self) -> std::collections::BTreeSet<&str> {
        self.params.iter().map(|(name, _)| name.as_str()).collect()
    }

    // The field behind each path param, in path order.
    fn bind<'a>(&self, fields: &[&'a Field]) -> Result<Vec<&'a Field>> {
        self.params
            .iter()
            .map(|(param, _)| {
                fields
                    .iter()
                    .find(|f| f.ident.as_ref().is_some_and(|i| i == param))
                    .copied()
                    .ok_or_else(|| {
                        syn::Error::new_spanned(
                            &self.path,
                            format!("path param `{param}` has no field"),
                        )
                    })
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Operation side: `#[derive(Op)]` with `#[op(METHOD "/path", key = value, ...)]`.
//
// The derive reads the declaration and hands it, checked and with its names
// derived, to a `register_op!` macro the using crate has in scope. That macro
// decides what an operation becomes, so this crate names none of it.
//
// Keys: `run`, `remote = Ident` (default `Closed`), `mutates = Ident` (by default
// the macro's choice for the method), `noun = ident`, `verb = ident`,
// `reply = Name { key }`, and three repeatable back-compat aliases:
// `alias(word, ...)`, a CLI path of one or more words, `alias("/path")` or
// `alias(METHOD "/path")`, a route with the op's own path params, and
// `alias(mcp = name)`, an MCP tool name. `alias(mcp = name, without(field, ...))` is one that lacks
// those fields; their JSON keys are handed on with it.
// Fields: `{name}` / `{name..}` (one or more segments) bind path params;
// the rest come from the query string on GET, the body otherwise. The types
// of `#[serde(flatten)]` fields are handed on too, as `flattened`.
//
// `run` is a path to a function, or any other expression over the params `p` and
// `conn`, or `host` (if it names that, or no `conn`). It is handed on as a closure,
// `conn |conn, p| expr` or `host |host, p| expr`, for the macro to type.
//
// Without `run`, the struct is a statement too (it has a #[table]) and that is
// what runs. `run` is then handed on as `every` (a Select whose fields are the
// row: no #[row] or #[columns], and no params), `rows` (a GET), `row(noun, param)`
// (a GET ending in `{param}`, or a change by its last one) or `row` (a change
// without params). A change has a #[row]: its reply. `reply` names the object
// that `every` or `rows` come in.
// ---------------------------------------------------------------------------

enum OpArg {
    Key(syn::Ident, syn::Expr),
    Alias(Vec<syn::Ident>),
    RouteAlias(Endpoint),
    McpAlias {
        name: syn::Ident,
        without: Vec<syn::Ident>,
    },
}

impl syn::parse::Parse for OpArg {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let key: syn::Ident = input.parse()?;
        if key == "alias" {
            let inner;
            syn::parenthesized!(inner in input);
            if inner.peek(LitStr) || inner.peek2(LitStr) {
                return Ok(OpArg::RouteAlias(inner.parse()?));
            }
            let usage = "an alias is `alias(word, ...)`, `alias(\"/path\")`, `alias(mcp = name)` \
                         or `alias(mcp = name, without(field, ...))`";
            if inner.peek2(Token![=]) {
                let surface: syn::Ident = inner.parse()?;
                inner.parse::<Token![=]>()?;
                let name = inner.parse()?;
                let mut without = Vec::new();
                if inner.parse::<Option<Token![,]>>()?.is_some() {
                    let list: syn::MetaList = inner.parse()?;
                    if list.path.is_ident("without") {
                        without = list
                            .parse_args_with(Punctuated::<syn::Ident, Token![,]>::parse_terminated)?
                            .into_iter()
                            .collect();
                    }
                    if without.is_empty() {
                        return Err(syn::Error::new_spanned(list, usage));
                    }
                }
                if surface != "mcp" || !inner.is_empty() {
                    return Err(syn::Error::new_spanned(surface, usage));
                }
                return Ok(OpArg::McpAlias { name, without });
            }
            let words = inner.parse_terminated(syn::Ident::parse, Token![,])?;
            if words.is_empty() {
                return Err(syn::Error::new_spanned(key, usage));
            }
            return Ok(OpArg::Alias(words.into_iter().collect()));
        }
        input.parse::<Token![=]>()?;
        Ok(OpArg::Key(key, input.parse()?))
    }
}

#[proc_macro_derive(Op, attributes(op))]
pub fn derive_op(input: TokenStream) -> TokenStream {
    expand(input, op_impl)
}

fn op_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "an op can't be generic",
        ));
    }
    let endpoint = Endpoint::find(input, "op")?;
    let method = endpoint
        .method
        .clone()
        .ok_or_else(|| syn::Error::new_spanned(&endpoint.path, "missing METHOD before the path"))?;
    let path = endpoint.path.value();
    if path.contains('?') {
        return Err(syn::Error::new_spanned(
            &endpoint.path,
            "an op's query is its fields",
        ));
    }
    let doc = doc_text(input);
    if doc.is_empty() {
        return Err(syn::Error::new_spanned(
            name,
            "an op needs a doc comment: it is its description",
        ));
    }

    let (mut noun, mut verb, mut run, mut remote, mut reply) = (None, None, None, None, None);
    let mut mutates = None;
    let mut aliases = Vec::new();
    let mut route_aliases = Vec::new();
    let mut mcp_aliases = Vec::new();
    for arg in &endpoint.args {
        match arg {
            OpArg::Alias(words) => aliases.push(words.iter().map(cli_word).collect::<Vec<_>>()),
            OpArg::RouteAlias(alias) => {
                if !alias.args.is_empty()
                    || alias.path.value().contains('?')
                    || alias.param_names() != endpoint.param_names()
                {
                    return Err(syn::Error::new_spanned(
                        &alias.path,
                        "a route alias is one path with the op's own path params",
                    ));
                }
                let alias_method = alias.method.as_ref().unwrap_or(&method);
                if (alias_method == "GET") != (method == "GET") {
                    let why = "its fields come from the query string or the body, not from both";
                    return Err(syn::Error::new_spanned(alias_method, why));
                }
                let path = &alias.path;
                route_aliases.push(quote! { #alias_method #path });
            }
            OpArg::McpAlias { name, without } => {
                let name = name.to_string();
                let mut keys = Vec::new();
                for field in without {
                    keys.extend(json_keys(input, field)?);
                }
                mcp_aliases.push(quote! { #name without [#(#keys),*] });
            }
            OpArg::Key(key, value) => {
                let slot = match key.to_string().as_str() {
                    "noun" => &mut noun,
                    "verb" => &mut verb,
                    "run" => &mut run,
                    "remote" => &mut remote,
                    "mutates" => &mut mutates,
                    "reply" => &mut reply,
                    _ => return Err(syn::Error::new_spanned(key, "unknown #[op] key")),
                };
                if slot.replace(value).is_some() {
                    return Err(syn::Error::new_spanned(key, "given twice"));
                }
            }
        }
    }
    let ident_of = |e: &syn::Expr| -> Result<syn::Ident> {
        match e {
            syn::Expr::Path(p) if p.path.get_ident().is_some() => {
                Ok(p.path.get_ident().unwrap().clone())
            }
            _ => Err(syn::Error::new_spanned(e, "expected a bare identifier")),
        }
    };
    let noun = match noun {
        Some(n) => cli_word(&ident_of(n)?),
        None => derived_noun(&path).ok_or_else(|| {
            syn::Error::new_spanned(&endpoint.path, "can't derive a noun; add `noun =`")
        })?,
    };
    let verb = match verb {
        Some(v) => cli_word(&ident_of(v)?),
        None => derived_verb(&method.to_string(), &path).ok_or_else(|| {
            syn::Error::new_spanned(&method, "no verb derives from this method; add `verb =`")
        })?,
    };
    let remote = match remote {
        Some(r) => ident_of(r)?,
        None => syn::Ident::new("Closed", proc_macro2::Span::call_site()),
    };
    let mutates = mutates.map(ident_of).transpose()?;
    let mcp = mcp_name(&noun, &verb);
    let is_row = fields_are_row(input);
    let run = match run {
        Some(syn::Expr::Path(path)) => quote! { fn #path },
        Some(expr) => run_expr(expr),
        None if !has_attr(&input.attrs, "table") => {
            return Err(syn::Error::new_spanned(
                &endpoint.path,
                "missing `run =`, or a statement (a #[table]) to run",
            ));
        }
        None => {
            let last = endpoint.params.last();
            let ends = last.is_some_and(|(_, seg)| path.ends_with(seg.as_str()));
            let param = last.map(|(param, _)| syn::Ident::new(param, endpoint.path.span()));
            match (method == "GET", param) {
                (true, _) if is_row => quote! { every },
                (true, Some(param)) if ends => quote! { row(#noun, #param) },
                (true, _) => quote! { rows },
                _ if !has_attr(&input.attrs, "row") => {
                    let why = "a change needs `run =`, or a #[row] to reply with";
                    return Err(syn::Error::new_spanned(&endpoint.path, why));
                }
                (_, Some(param)) => quote! { row(#noun, #param) },
                (_, None) => quote! { row },
            }
        }
    };
    let listed = ["every", "rows"].contains(&run.to_string().as_str());
    let reply = match reply {
        None => quote! {},
        Some(reply) if !listed => {
            let why = "`reply` is for a list: a GET without `run` that doesn't end in a param";
            return Err(syn::Error::new_spanned(reply, why));
        }
        Some(syn::Expr::Struct(s)) if s.fields.len() == 1 && s.rest.is_none() => quote! { #s },
        Some(other) => {
            return Err(syn::Error::new_spanned(other, "expected `Name { key }`"));
        }
    };
    let aliases = aliases.iter().map(|words| quote! { [#(#words),*] });

    // path params bind to fields by name; every other field comes from the
    // query string on GET, the JSON body otherwise
    let fields = match is_row {
        true => Vec::new(),
        false => named_fields(input)?,
    };
    let path_fields = endpoint.bind(&fields)?;
    let path_idents = path_fields.iter().map(|f| f.ident.as_ref().unwrap());
    let body: Vec<&Field> = fields
        .iter()
        .filter(|f| !path_fields.iter().any(|p| p.ident == f.ident))
        .copied()
        .collect();
    let from = if method == "GET" { "query" } else { "body" };
    let from = syn::Ident::new(from, proc_macro2::Span::call_site());

    // The non-path fields are read into their own struct, keeping each
    // field's serde attrs, so a path param never has to come from it.
    let body_idents: Vec<_> = body.iter().map(|f| f.ident.as_ref().unwrap()).collect();
    let body_defs = body.iter().map(|f| {
        let serde = f.attrs.iter().filter(|a| a.path().is_ident("serde"));
        let (ident, ty) = (&f.ident, &f.ty);
        quote! { #(#serde)* #ident: #ty }
    });

    let flattened = fields.iter().filter(|f| serde_flatten(f)).map(|f| &f.ty);

    let params = match is_row {
        true => quote! { none },
        false => quote! { own },
    };
    // a row's are about what it returns
    let container_serde = input
        .attrs
        .iter()
        .filter(|a| !is_row && a.path().is_ident("serde"));
    Ok(quote! {
        const _: () = {
            #[allow(dead_code)]
            #[derive(::serde::Deserialize)]
            #(#container_serde)*
            struct Fields { #(#body_defs),* }
            register_op! {
                ty: #name,
                params: #params,
                method: #method,
                path: #path,
                noun: #noun,
                verb: #verb,
                mcp: #mcp,
                doc: #doc,
                remote: #remote,
                mutates: [#mutates],
                aliases: [#(#aliases),*],
                route_aliases: [#(#route_aliases),*],
                mcp_aliases: [#(#mcp_aliases),*],
                run: { #run },
                reply: { #reply },
                path_fields: [#(#path_idents),*],
                fields: #from Fields { #(#body_idents),* },
                flattened: [#(#flattened),*],
            }
        };
    })
}

// A `run` expression as a closure over what it names.
fn run_expr(expr: &syn::Expr) -> proc_macro2::TokenStream {
    fn names(tokens: proc_macro2::TokenStream, name: &str) -> bool {
        tokens.into_iter().any(|t| match t {
            proc_macro2::TokenTree::Ident(i) => i == name,
            proc_macro2::TokenTree::Group(g) => names(g.stream(), name),
            _ => false,
        })
    }
    let tokens = || quote! { #expr };
    let held = match names(tokens(), "conn") && !names(tokens(), "host") {
        true => quote! { conn },
        false => quote! { host },
    };
    quote! { #held |#held, p| #expr }
}

// An op that is a Select with nothing else to run or return: its fields are the row.
fn fields_are_row(input: &DeriveInput) -> bool {
    let runs_itself = |e: Endpoint| {
        let run = |arg: &OpArg| matches!(arg, OpArg::Key(key, _) if key == "run");
        e.method.is_some_and(|m| m == "GET") && !e.args.iter().any(run)
    };
    has_attr(&input.attrs, "table")
        && !["row", "columns"].iter().any(|a| has_attr(&input.attrs, a))
        && Endpoint::find(input, "op").is_ok_and(runs_itself)
}

// What every `#[serde(...)]` among `attrs` lists.
fn serde_metas(attrs: &[syn::Attribute]) -> Result<Vec<syn::Meta>> {
    let mut metas = Vec::new();
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        metas.extend(attr.parse_args_with(Punctuated::<syn::Meta, Token![,]>::parse_terminated)?);
    }
    Ok(metas)
}

// the text in `key = "text"`
fn meta_text(meta: &syn::Meta) -> Option<String> {
    match &meta.require_name_value().ok()?.value {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(s),
            ..
        }) => Some(s.value()),
        _ => None,
    }
}

fn serde_flatten(field: &Field) -> bool {
    serde_metas(&field.attrs).is_ok_and(|all| all.iter().any(|m| m.path().is_ident("flatten")))
}

// Every JSON key serde reads `field` from. What could hide one is an error.
fn json_keys(input: &DeriveInput, field: &syn::Ident) -> Result<Vec<String>> {
    let hidden = |meta: &syn::Meta| {
        syn::Error::new_spanned(meta, "`without` can't follow the JSON keys through this")
    };
    for meta in serde_metas(&input.attrs)? {
        if !["default", "deny_unknown_fields"]
            .iter()
            .any(|ok| meta.path().is_ident(ok))
        {
            return Err(hidden(&meta));
        }
    }
    let found = named_fields(input)?
        .into_iter()
        .find(|f| f.ident.as_ref() == Some(field))
        .ok_or_else(|| syn::Error::new_spanned(field, format!("no field `{field}`")))?;

    let mut keys = vec![wire_name(input, found)?];
    for meta in serde_metas(&found.attrs)? {
        if meta.path().is_ident("alias") {
            keys.push(meta_text(&meta).ok_or_else(|| hidden(&meta))?);
        } else if meta.path().is_ident("flatten") {
            return Err(hidden(&meta));
        }
    }
    Ok(keys)
}

// The name serde gives a field, by `rename` or `rename_all = "camelCase"`.
fn wire_name(input: &DeriveInput, field: &Field) -> Result<String> {
    let ident = field.ident.as_ref().expect("a named field");
    let mut name = syn::ext::IdentExt::unraw(ident).to_string();
    for meta in serde_metas(&input.attrs)? {
        if meta.path().is_ident("rename_all") {
            if meta_text(&meta).as_deref() != Some("camelCase") {
                return Err(syn::Error::new_spanned(meta, "only \"camelCase\" is read"));
            }
            let capital = |w: &str| w[..1].to_uppercase() + &w[1..];
            let mut words = name.split('_').filter(|w| !w.is_empty());
            let first = words.next().unwrap_or_default().to_string();
            name = words.map(capital).fold(first, |name, word| name + &word);
        }
    }
    for meta in serde_metas(&field.attrs)? {
        if meta.path().is_ident("rename") {
            let literal = || syn::Error::new_spanned(&meta, "only `rename = \"name\"` is read");
            name = meta_text(&meta).ok_or_else(literal)?;
        }
    }
    Ok(name)
}

// `FIELDS`: the names serde gives the fields, as a request for them lists them.
#[proc_macro_derive(Fields)]
pub fn derive_fields(input: TokenStream) -> TokenStream {
    expand(input, fields_impl)
}

fn fields_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let fields = named_fields(input)?;
    let names = fields.iter().map(|f| wire_name(input, f));
    let names = names.collect::<Result<Vec<_>>>()?;
    Ok(quote! {
        impl #name {
            const FIELDS: &'static [&'static str] = &[#(#names),*];
        }
    })
}

// The struct's doc comment, lines joined by spaces.
fn doc_text(input: &DeriveInput) -> String {
    let lines: Vec<String> = input
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .filter_map(|a| match &a.meta {
            syn::Meta::NameValue(syn::MetaNameValue {
                value:
                    syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(s),
                        ..
                    }),
                ..
            }) => Some(s.value().trim().to_string()),
            _ => None,
        })
        .filter(|l| !l.is_empty())
        .collect();
    lines.join(" ")
}

// The naming rule, written once:
//   noun = the first literal path segment (after a leading `api`), singular;
//   verb = GET on `{param}` -> get, other GET -> list, POST -> create,
//          PATCH -> update, DELETE -> delete; other methods declare it;
//   CLI = `<noun> <verb>`, MCP = `<noun>_<verb>`, `-` and `_` swapped to fit.
fn derived_noun(path: &str) -> Option<String> {
    let mut segs = path.split('/').filter(|s| !s.is_empty()).peekable();
    if segs.peek() == Some(&"api") {
        segs.next();
    }
    let first = segs.next().filter(|s| !s.starts_with('{'))?;
    Some(singular(first))
}

fn derived_verb(method: &str, path: &str) -> Option<String> {
    let verb = match method {
        "GET" if path.ends_with('}') => "get",
        "GET" => "list",
        "POST" => "create",
        "PATCH" => "update",
        "DELETE" => "delete",
        _ => return None,
    };
    Some(verb.to_string())
}

fn singular(word: &str) -> String {
    if let Some(stem) = word.strip_suffix("ies") {
        return format!("{stem}y");
    }
    if word.ends_with("ss") {
        return word.to_string();
    }
    word.strip_suffix('s').unwrap_or(word).to_string()
}

// A raw ident (`r#ref`) names the keyword itself.
fn cli_word(ident: &syn::Ident) -> String {
    syn::ext::IdentExt::unraw(ident)
        .to_string()
        .replace('_', "-")
}

fn mcp_name(noun: &str, verb: &str) -> String {
    format!("{noun}_{verb}").replace('-', "_")
}

// ---------------------------------------------------------------------------
// Database side: derive the statement an endpoint runs.
//
//   #[derive(Select)]  each field becomes `WHERE column = value`
//   #[derive(Insert)]  each field becomes a column in `INSERT INTO ... VALUES`
//   #[derive(Update)]  each field becomes a column in `SET`, or with #[key]
//                      `WHERE column = value`
//   #[derive(Delete)]  each field becomes `WHERE column = value`
//   #[derive(FromRow)] each field is read from one column of a result row
//
// The first four need `#[table("name")]` on the struct. By default they compile to
// fixed SQL (see "compiled statements" below); `#[dynamic]` on the struct
// builds it per call with sea-query instead. Select also understands:
//   #[columns("users.id", ...)]   on the struct: what to return
//   #[row(T)]                     instead: the columns of a FromRow struct. With
//                                 neither, an #[op]'s fields are the row, as in
//                                 FromRow, and filter nothing
//   #[column("roles.name")]       on a field: what it filters
//   #[filter("age > :min")]       on the struct, any number of times: SQL to
//                                 filter by, with a field's value at each `:field`
//   #[limit], #[offset]           on a field: how many rows, and from where
//   #[join("table", "left.column", "right.column")]
//                                 on the struct: a join written out by hand
// A field that has one of these jobs filters a column only if #[column] names
// it. With #[dynamic] only:
//   #[like]                       on a field: partial match
//   #[public]                     on the struct: callable by anyone
//   #[table(pattern => "name", ...)], #[order_by(pattern => "SQL", ...)]
//                                 on a field: which table or order this call
//                                 uses, by matching the field ("": no order)
// and there a field that is `None` filters nothing, nor does a #[filter]
// naming one.
//
// A compiled Insert also takes, on the struct:
//   #[set("column", "SQL")]       a column whose value is SQL, with a field's
//                                 value at each `:field`
//   #[from("table", "column, ...")]
//                                 insert a row for each of that table's the
//                                 #[filter]s keep, copying those columns, if
//                                 any; #[set] can use the rest, and #[join]s
//   #[or_ignore]                  skip a row the schema refuses (`OR IGNORE`)
//   #[on_conflict("column, ...")] overwrite the row with those values, or only
//                                 the assignments written after them
//   #[row(T)]                     the inserted row comes back as a T
// A field that a #[set] or #[filter] uses is not a column itself.
//
// A compiled Select leaves a #[skip] field out of the statement.
//
// A compiled Update takes #[set], #[filter], #[or_ignore] and #[row] too, and a
// Delete #[filter] and #[row]. An Update's field that they use sets a column only if
// #[column] names it. Both need a key (a Delete's fields are its keys) or a
// filter, and no key is an `Option`. A #[dynamic] Update leaves a field's column
// alone when the field is `None`; with nothing to set, the statement is empty.
//
// This is where the endpoint meets the schema. While compiling, the macros
// load the database schema (next to Cargo.toml: schema.sql, or every `*.sql`
// file under schema/; or the files and directories `#[schema("...", ...)]`
// names) into a throwaway SQLite database and ask it about every table, view
// and column the struct mentions. A schema file can make TEMP tables and ATTACH
// a database too; the latter's tables are `name.table`, in #[from] and #[join].
// Names match whatever their case, as in SQLite. So:
//
//   - a table or column that doesn't exist is a compile error
//   - a field whose type can't hold the column's values is a compile error
//   - an Insert that leaves out a required column, or gives a column a value
//     twice, is a compile error
//   - a placeholder in written SQL other than `:field` is a compile error
//   - joins are worked out from the foreign keys, not written by hand
//   - a #[public] endpoint that filters on or returns a private column is a
//     compile error (public columns are the schema's column_visibility rows)
//
// With #[dynamic], each call fetches only what it asks for: the columns
// requested, and only the joins that a filter in use or a returned column
// needs. A filter's joins are INNER; a returned column's are LEFT, so a row
// with nothing to join still comes back.
//
// With #[dynamic], the generated code names columns with `sea_query::Alias`,
// so sea-query's own derive feature isn't needed. The crate using it must
// depend on `sea-query` and have the `DbCommand` trait (and for Select,
// `DbSelect`) in scope.
// ---------------------------------------------------------------------------
// TODO: Increase speed by implementing compiled lookup table

#[proc_macro_derive(
    Select,
    attributes(
        schema, table, dynamic, public, join, columns, row, column, like, nocase, not, order_by,
        group_by, filter, limit, offset, expr, from_sql, skip
    )
)]
pub fn derive_select(input: TokenStream) -> TokenStream {
    expand(input, select_impl)
}

#[proc_macro_derive(
    Insert,
    attributes(
        schema,
        table,
        dynamic,
        row,
        set,
        from,
        join,
        filter,
        or_ignore,
        on_conflict
    )
)]
pub fn derive_insert(input: TokenStream) -> TokenStream {
    expand(input, insert_impl)
}

#[proc_macro_derive(
    FromRow,
    attributes(schema, table, column, expr, from_sql, skip, serde)
)]
pub fn derive_from_row(input: TokenStream) -> TokenStream {
    expand(input, from_row_impl)
}

#[proc_macro_derive(
    Update,
    attributes(schema, table, dynamic, row, column, key, set, filter, or_ignore)
)]
pub fn derive_update(input: TokenStream) -> TokenStream {
    expand(input, |input| change_impl(input, true))
}

#[proc_macro_derive(Delete, attributes(column, row, schema, table, filter))]
pub fn derive_delete(input: TokenStream) -> TokenStream {
    expand(input, |input| change_impl(input, false))
}

fn select_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let schema = Schema::load(input)?;
    if !has_attr(&input.attrs, "dynamic") {
        return select_compiled(input, &schema);
    }
    let compiled_only = "is for compiled statements; drop #[dynamic]";
    for word in ["order_by", "group_by", "limit"] {
        refuse_attr(&input.attrs, word, compiled_only)?;
    }
    let fields = named_fields(input)?;
    for field in &fields {
        for word in ["nocase", "not", "skip"] {
            refuse_attr(&field.attrs, word, compiled_only)?;
        }
    }
    let varying = per_call(&fields, "table")?;
    let mut tables = Vec::new();
    for lit in match &varying {
        Some((_, arms)) => arms.iter().map(|arm| arm.text.clone()).collect(),
        None => vec![table_name(input)?],
    } {
        tables.push(schema.table(&lit.value(), &lit)?.name.clone());
    }
    let from = match &varying {
        Some((field, arms)) => chosen(field, arms, &tables),
        None => {
            let table = &tables[0];
            quote! { #table }
        }
    };
    let table = tables[0].clone();
    let info = schema
        .tables
        .get(&table.to_lowercase())
        .expect("found above");
    let at_table = LitStr::new(&table, name.span());

    // `#[public]`: an endpoint anyone may call. It can't touch a private column.
    let public_endpoint = input.attrs.iter().any(|a| a.path().is_ident("public"));
    let must_be_public = |column: &ColumnRef, doing: &str| -> Result<()> {
        if public_endpoint && !schema.is_public(column) {
            return Err(syn::Error::new_spanned(
                &column.at,
                format!("{column} is private, so a #[public] endpoint can't {doing} it"),
            ));
        }
        Ok(())
    };

    // What the endpoint returns when the caller doesn't ask for particular
    // columns: `#[columns(...)]` if given; otherwise the main table's public
    // columns for a #[public] endpoint, and `*` for any other.
    let returned: Option<Vec<ColumnRef>> = match string_list_attr(input, "columns")? {
        Some(columns) => {
            let mut list = Vec::new();
            for column in &columns {
                let column = schema.column(&table, column)?;
                must_be_public(&column, "return")?;
                list.push(column);
            }
            Some(list)
        }
        None if public_endpoint => {
            let mut list = Vec::new();
            for column in &info.columns {
                let name = LitStr::new(&format!("{table}.{}", column.name), name.span());
                let column = schema.column(&table, &name)?;
                if schema.is_public(&column) {
                    list.push(column);
                }
            }
            if list.is_empty() {
                return Err(syn::Error::new_spanned(
                    &at_table,
                    format!(
                        "`{table}` has no public columns, so a #[public] endpoint has nothing to return"
                    ),
                ));
            }
            Some(list)
        }
        None => None,
    };

    // The filters, one per field.
    struct Filter {
        column: ColumnRef,
        /// whether this call uses the filter at all; `None` means always
        active: Option<proc_macro2::TokenStream>,
        condition: proc_macro2::TokenStream,
    }
    let predicates = predicates(input, &fields)?;
    let mut filters = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        if !filters_column(&fields, index, predicates.iter()) {
            continue;
        }
        let ident = field.ident.as_ref().unwrap();

        for table in &tables[1..] {
            schema.column(table, &column_name(field)?)?;
        }
        let column = schema.column(&table, &column_name(field)?)?;
        column.check_type(&field.ty)?;
        must_be_public(&column, "filter on")?;
        let expr = column.tokens();

        let fuzzy = field.attrs.iter().any(|a| a.path().is_ident("like"));
        let list = is_vec(&field.ty);
        if fuzzy && list {
            return Err(syn::Error::new_spanned(
                field,
                "#[like] on a Vec field is not supported",
            ));
        }
        if fuzzy && column.affinity != Affinity::Text {
            return Err(syn::Error::new_spanned(
                field,
                format!(
                    "#[like] needs a text column, but {column} is declared `{}`",
                    column.declared
                ),
            ));
        }

        let (active, condition) = if list {
            // a `Vec<...>` field: the column must equal one of the values.
            // An empty list means the caller isn't filtering on it.
            (
                Some(quote! { !self.#ident.is_empty() }),
                quote! {
                    query.and_where(::sea_query::ExprTrait::is_in(
                        ::sea_query::Expr::col(#expr),
                        self.#ident.clone(),
                    ));
                },
            )
        } else if fuzzy {
            // `#[like]`: match the text anywhere inside the column. `%` and
            // `_` typed by the caller are escaped so they match literally.
            // Empty text means the caller isn't filtering on it.
            (
                Some(quote! { !self.#ident.is_empty() }),
                quote! {
                    let pattern = format!(
                        "%{}%",
                        self.#ident
                            .replace('\\', "\\\\")
                            .replace('%', "\\%")
                            .replace('_', "\\_"),
                    );
                    query.and_where(::sea_query::ExprTrait::like(
                        ::sea_query::Expr::col(#expr),
                        ::sea_query::LikeExpr::new(pattern).escape('\\'),
                    ));
                },
            )
        } else {
            // `None` means the caller isn't filtering on it
            let given = is_type(&field.ty, "Option");
            (given.then(|| quote! { let Some(value) = &self.#ident }), {
                let value = match given {
                    true => quote! { value },
                    false => quote! { self.#ident },
                };
                quote! {
                    query.and_where(::sea_query::ExprTrait::eq(
                        ::sea_query::Expr::col(#expr),
                        #value.clone(),
                    ));
                }
            })
        };
        filters.push(Filter {
            column,
            active,
            condition,
        });
    }

    // Joins written by hand with `#[join(...)]` are always applied, as given.
    let by_hand = written_joins(input, &schema, &table)?;
    let written: Vec<_> = by_hand
        .iter()
        .map(|(joined, left, right)| {
            let (left, right) = (left.tokens(), right.tokens());
            quote! {
                query.inner_join(
                    ::sea_query::Alias::new(#joined),
                    ::sea_query::ExprTrait::equals(::sea_query::Expr::col(#left), #right),
                );
            }
        })
        .collect();

    // Otherwise the joins come from the schema's foreign keys, and each call
    // only gets the ones it needs: a join is added when a filter the caller
    // is using, or a column being returned, lives in that table.
    let plan = if written.is_empty() {
        let mentioned: Vec<&ColumnRef> = returned
            .iter()
            .flatten()
            .chain(filters.iter().map(|f| &f.column))
            .collect();
        schema.join_plan(&table, &mentioned)?
    } else {
        JoinPlan::default()
    };
    // A filter in use needs its joins to match (INNER); a returned column
    // only needs them to look (LEFT), so rows without a match still come back.
    let mark = |column: &ColumnRef, filtering: bool| {
        let steps = plan.route(&column.table);
        if filtering {
            quote! { #( needed[#steps] = true; inner[#steps] = true; )* }
        } else {
            quote! { #( needed[#steps] = true; )* }
        }
    };

    let filter_code = filters.iter().map(|filter| {
        let (marks, condition) = (mark(&filter.column, true), &filter.condition);
        match &filter.active {
            Some(active) => quote! { if #active { #marks #condition } },
            None => quote! { #marks #condition },
        }
    });

    let mut available = tables.clone();
    available.extend(by_hand.iter().map(|(joined, ..)| joined.clone()));
    let row = match input.attrs.iter().find(|a| a.path().is_ident("row")) {
        Some(attr) => {
            for word in ["columns", "public"] {
                refuse_attr(&input.attrs, word, "doesn't go with #[row]")?;
            }
            Some(attr.parse_args::<Type>()?)
        }
        None => None,
    };
    let default_columns = match &returned {
        Some(columns) => {
            // another table's column comes back as "table.column", so it
            // can't shadow a main-table column of the same name
            let code = columns.iter().map(|c| {
                let (expr, marks) = (c.tokens(), mark(c, false));
                if c.table == table {
                    quote! { query.column(#expr); #marks }
                } else {
                    let alias = c.to_string();
                    quote! {
                        query.expr_as(
                            ::sea_query::Expr::col(#expr),
                            ::sea_query::Alias::new(#alias),
                        );
                        #marks
                    }
                }
            });
            quote! { #( #code )* }
        }
        None => quote! { query.column(::sea_query::Asterisk); },
    };

    // A #[public] endpoint drops any requested column that isn't public, so
    // it never fetches one, whatever the caller asks for.
    let allowed = if public_endpoint {
        let public: Vec<&str> = info
            .columns
            .iter()
            .filter(|c| {
                let key = (table.to_lowercase(), c.name.to_lowercase());
                schema.public.contains(&key)
            })
            .map(|c| c.name.as_str())
            .collect();
        quote! { [#(#public),*].contains(&column.as_str()) }
    } else {
        quote! { true }
    };

    let steps = plan.steps.len();
    let join_code = plan.steps.iter().enumerate().map(|(index, step)| {
        let Step {
            table: joined,
            column,
            parent,
            parent_column,
        } = step;
        quote! {
            if needed[#index] {
                let on = ::sea_query::ExprTrait::equals(
                    ::sea_query::Expr::col((
                        ::sea_query::Alias::new(#joined),
                        ::sea_query::Alias::new(#column),
                    )),
                    (::sea_query::Alias::new(#parent), ::sea_query::Alias::new(#parent_column)),
                );
                if inner[#index] {
                    query.inner_join(::sea_query::Alias::new(#joined), on);
                } else {
                    query.left_join(::sea_query::Alias::new(#joined), on);
                }
            }
        }
    });
    // a row can match once per joined row, so ask for each result only once
    let distinct = if written.is_empty() {
        quote! { if needed.iter().any(|needed| *needed) { query.distinct(); } }
    } else {
        quote! { query.distinct(); }
    };
    // `#[filter]`s, with what SQLite has to accept of the text written by hand:
    // in every table and every order a call may use
    let order = per_call(&fields, "order_by")?;
    let mut checks = vec![String::new()];
    if let Some((_, arms)) = &order {
        let texts = arms.iter().map(|arm| Written::parse(&arm.text, &[]));
        checks = texts
            .map(|t| Ok(t?.parts.concat()))
            .collect::<Result<_>>()?;
        checks.retain(|order| !order.is_empty());
    }
    for table in &tables {
        for order in &checks {
            let mut sql = format!("SELECT * FROM {}", quote_ident(table));
            by_hand.iter().for_each(|join| sql += &join_sql(join));
            let conditions = conditions(&predicates, |_| "?".to_string());
            if !conditions.is_empty() {
                sql += &format!(" WHERE {}", conditions.join(" AND "));
            }
            if !order.is_empty() {
                sql += &format!(" ORDER BY {order}");
            }
            schema.accepts(&sql, name)?;
        }
    }
    let filter_texts = predicates.iter().map(|predicate| {
        let text = format!("({})", predicate.sql(|_| "?".to_string()));
        let idents = predicate
            .fields
            .iter()
            .map(|i| fields[*i].ident.as_ref().unwrap());
        let values = idents.clone();
        let given = predicate
            .fields
            .iter()
            .zip(idents.clone())
            .map(|(i, ident)| match is_type(&fields[*i].ty, "Option") {
                true => quote! { Some(#ident) },
                false => quote! { #ident },
            });
        quote! {
            if let ( #( #given, )* ) = ( #( &self.#idents, )* ) {
                query.and_where(::sea_query::Expr::cust_with_values(
                    #text,
                    ::std::vec::Vec::<::sea_query::Value>::from([ #( #values.clone().into() ),* ]),
                ));
            }
        }
    });
    // ORDER BY and LIMIT end the text, so they are added to what sea-query built
    let order_code = order.iter().map(|(field, arms)| {
        let texts: Vec<String> = arms.iter().map(|arm| arm.text.value()).collect();
        let text = chosen(field, arms, &texts);
        quote! {
            let order: &str = #text;
            if !order.is_empty() {
                sql.push_str(" ORDER BY ");
                sql.push_str(order);
            }
        }
    });
    let limit_code = limits(&fields).into_iter().map(|(word, index)| {
        let (text, ident) = (format!(" {word} ?"), &fields[index].ident);
        quote! {
            sql.push_str(#text);
            values.0.push(self.#ident.clone().into());
        }
    });
    let tracked = schema.tracked();

    // what to fetch: for a #[row], always its columns
    let fetched = match &row {
        Some(row) => {
            let columns = spliced(row, &tables, &available, "", "");
            quote! { query.expr(::sea_query::Expr::cust(#columns)); }
        }
        None => quote! {
            match only {
                Some(columns) => {
                    let mut any = false;
                    for column in columns {
                        if #allowed {
                            query.column((
                                ::sea_query::Alias::new(#table),
                                ::sea_query::Alias::new(column.as_str()),
                            ));
                            any = true;
                        }
                    }
                    // nothing the caller may have: fetch no column at all
                    if !any {
                        query.expr(::sea_query::Expr::value(1));
                    }
                }
                None => { #default_columns }
            }
        },
    };
    let build = quote! {
        let mut query = ::sea_query::Query::select();
        // which of the possible joins this particular call needs
        let mut needed = [false; #steps];
        // and which of those must match for a row to come back
        let mut inner = [false; #steps];
        #fetched
        query.from(::sea_query::Alias::new(#from));
        #(#filter_code)*
        #(#filter_texts)*
        #(#join_code)*
        #(#written)*
        #distinct
        let (mut sql, mut values) = query.build(::sea_query::SqliteQueryBuilder);
        #(#order_code)*
        #(#limit_code)*
        (sql, values)
    };
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let unused = quote! { #[allow(unused_mut, unused_variables, irrefutable_let_patterns)] };
    if let Some(row) = row {
        return Ok(quote! {
            #tracked

            impl #impl_generics DbCommand for #name #ty_generics #where_clause {
                type Row = #row;
                #unused
                fn statement(&self) -> (String, ::sea_query::Values) { #build }
            }
        });
    }
    Ok(quote! {
        #tracked

        impl #impl_generics DbSelect for #name #ty_generics #where_clause {
            // `only` is what the caller asked for: columns of the main table.
            // Just those are fetched. With `None` the endpoint's usual
            // columns are.
            #unused
            fn select(&self, only: Option<&[String]>) -> (String, ::sea_query::Values) { #build }
        }

        impl #impl_generics DbCommand for #name #ty_generics #where_clause {
            type Row = ::core::convert::Infallible;
            fn statement(&self) -> (String, ::sea_query::Values) {
                DbSelect::select(self, None)
            }
        }
    })
}

// One arm of `#[table(pattern => "name", ...)]` or `#[order_by(...)]` on a field.
struct Arm {
    pattern: syn::Pat,
    text: LitStr,
}

impl syn::parse::Parse for Arm {
    fn parse(input: syn::parse::ParseStream) -> Result<Arm> {
        let pattern = syn::Pat::parse_multi(input)?;
        input.parse::<Token![=>]>()?;
        let text = input.parse()?;
        Ok(Arm { pattern, text })
    }
}

// the field carrying `#[name(pattern => "text", ...)]`, with its arms
fn per_call<'a>(fields: &[&'a Field], name: &str) -> Result<Option<(&'a Field, Vec<Arm>)>> {
    for field in fields {
        if let Some(attr) = field.attrs.iter().find(|a| a.path().is_ident(name)) {
            let arms = attr.parse_args_with(Punctuated::<Arm, Token![,]>::parse_terminated)?;
            return Ok(Some((field, arms.into_iter().collect())));
        }
    }
    Ok(None)
}

// the one of `texts` whose arm matches the field's value
fn chosen(field: &Field, arms: &[Arm], texts: &[String]) -> proc_macro2::TokenStream {
    let (ident, patterns) = (&field.ident, arms.iter().map(|arm| &arm.pattern));
    quote! { match &self.#ident { #( #patterns => #texts, )* } }
}

// SQL from an attribute, with a `:field` wherever that field's value goes.
struct Written {
    /// the text between the placeholders
    parts: Vec<String>,
    /// the position of the field at each placeholder
    fields: Vec<usize>,
}

impl Written {
    fn parse(text: &LitStr, fields: &[&Field]) -> Result<Written> {
        let mut found = Written {
            parts: vec![String::new()],
            fields: Vec::new(),
        };
        let mut quote = None;
        let text_value = text.value();
        let mut chars = text_value.chars().peekable();
        while let Some(c) = chars.next() {
            match quote {
                Some(open) if c == open => quote = None,
                None if c == '\'' || c == '"' => quote = Some(c),
                None if c == ':' => {
                    let mut name = String::new();
                    while let Some(c) = chars.next_if(|c| c.is_alphanumeric() || *c == '_') {
                        name.push(c);
                    }
                    let position = fields
                        .iter()
                        .position(|f| f.ident.as_ref().is_some_and(|ident| *ident == name))
                        .ok_or_else(|| {
                            syn::Error::new_spanned(text, format!("there is no field `{name}`"))
                        })?;
                    found.fields.push(position);
                    found.parts.push(String::new());
                    continue;
                }
                // `$` inside a word is part of the name
                None if matches!(c, '?' | '@' | '$')
                    && !found.parts.last().is_some_and(|part| {
                        part.ends_with(|c: char| c.is_alphanumeric() || c == '_')
                    }) =>
                {
                    let why = format!("write a value as `:field`, not with `{c}`");
                    return Err(syn::Error::new_spanned(text, why));
                }
                _ => {}
            }
            found.parts.last_mut().expect("starts with one").push(c);
        }
        Ok(found)
    }

    // the text, with the placeholder `mark` gives each field
    fn sql(&self, mark: impl Fn(usize) -> String) -> String {
        let mut sql = self.parts[0].clone();
        for (field, part) in self.fields.iter().zip(&self.parts[1..]) {
            sql += &mark(*field);
            sql += part;
        }
        sql
    }
}

// the `#[filter]`s
fn predicates(input: &DeriveInput, fields: &[&Field]) -> Result<Vec<Written>> {
    let attrs = input.attrs.iter().filter(|a| a.path().is_ident("filter"));
    attrs
        .map(|attr| Written::parse(&attr.parse_args()?, fields))
        .collect()
}

// the `#[set("column", "SQL")]`s
fn sets(input: &DeriveInput, fields: &[&Field]) -> Result<Vec<(String, Written)>> {
    let mut sets = Vec::new();
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("set")) {
        let args = attr.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
        let args: Vec<&LitStr> = args.iter().collect();
        let [column, sql] = args[..] else {
            let why = "expected #[set(\"column\", \"SQL\")]";
            return Err(syn::Error::new_spanned(attr, why));
        };
        sets.push((column.value(), Written::parse(sql, fields)?));
    }
    Ok(sets)
}

// a compile error, if a column is there more than once
fn given_once(input: &DeriveInput, table: &str, columns: &[String]) -> Result<()> {
    let same = |a: &String, b: &String| a.eq_ignore_ascii_case(b);
    let mut earlier = columns.iter().enumerate();
    match earlier.find(|(i, c)| columns[..*i].iter().any(|b| same(c, b))) {
        Some((_, column)) => {
            let why = format!("`{table}.{column}` is given a value twice");
            Err(syn::Error::new_spanned(&input.ident, why))
        }
        None => Ok(()),
    }
}

// `(sql)` for each, with the placeholder `mark` gives each field
fn conditions(predicates: &[Written], mark: impl Fn(usize) -> String) -> Vec<String> {
    let sql = predicates.iter().map(|p| p.sql(&mark));
    sql.map(|sql| format!("({sql})")).collect()
}

// Whether the value of field `index` is compared with a column: what it is for
// when no written SQL or other attribute uses it, and always when it names one.
fn filters_column<'a>(
    fields: &[&Field],
    index: usize,
    mut written: impl Iterator<Item = &'a Written>,
) -> bool {
    let attrs = &fields[index].attrs;
    let used = ["limit", "offset", "order_by", "table"]
        .iter()
        .any(|word| has_attr(attrs, word))
        || written.any(|sql| sql.fields.contains(&index));
    !used || has_attr(attrs, "column")
}

// LIMIT and OFFSET, where a field carries them: the word, the field's position
fn limits(fields: &[&Field]) -> Vec<(&'static str, usize)> {
    [("limit", "LIMIT"), ("offset", "OFFSET")]
        .into_iter()
        .filter_map(|(name, word)| {
            let index = fields.iter().position(|f| has_attr(&f.attrs, name))?;
            Some((word, index))
        })
        .collect()
}

// `#[join("table", "left.column", "right.column")]`, as many as there are
type WrittenJoin = (String, ColumnRef, ColumnRef);

fn written_joins(input: &DeriveInput, schema: &Schema, main: &str) -> Result<Vec<WrittenJoin>> {
    let mut joins = Vec::new();
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("join")) {
        let args = attr.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
        let args: Vec<&LitStr> = args.iter().collect();
        let [joined, left, right] = args[..] else {
            return Err(syn::Error::new_spanned(
                attr,
                "expected #[join(\"table\", \"left.column\", \"right.column\")]",
            ));
        };
        let table = schema.table(&joined.value(), joined)?.name.clone();
        joins.push((
            table,
            schema.column(main, left)?,
            schema.column(main, right)?,
        ));
    }
    Ok(joins)
}

fn join_sql((joined, left, right): &WrittenJoin) -> String {
    format!(
        " INNER JOIN {} ON {} = {}",
        quote_table(joined),
        left.sql(),
        right.sql()
    )
}

fn insert_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let schema = Schema::load(input)?;
    let table_lit = table_name(input)?;
    let info = schema.table(&table_lit.value(), &table_lit)?;
    let table = info.name.clone();
    let fields = named_fields(input)?;
    let dynamic = has_attr(&input.attrs, "dynamic");
    if dynamic {
        for word in ["row", "set", "from", "filter", "or_ignore", "on_conflict"] {
            let why = "is for compiled statements; drop #[dynamic]";
            refuse_attr(&input.attrs, word, why)?;
        }
    }

    let mark = |index: usize| format!("?{}", index + 1);
    let predicates = predicates(input, &fields)?;
    let sets = sets(input, &fields)?;
    let mut idents = Vec::new();
    let mut columns = Vec::new();
    let mut values = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        let ident = field.ident.as_ref().unwrap();
        idents.push(ident);
        let written = sets.iter().map(|(_, sql)| sql).chain(&predicates);
        if !filters_column(&fields, index, written) {
            continue;
        }
        let column = schema.column(&table, &LitStr::new(&ident.to_string(), ident.span()))?;
        column.check_type(&field.ty)?;
        columns.push(column.column);
        values.push(mark(index));
    }
    for (column, sql) in sets {
        columns.push(column);
        values.push(sql.sql(mark));
    }
    let mut source = None;
    match string_list_attr(input, "from")?
        .unwrap_or_default()
        .split_first()
    {
        Some((from, copied)) => {
            let from = schema.table(&from.value(), from)?.name.clone();
            for list in copied {
                for column in list.value().split(',') {
                    let column = LitStr::new(column.trim(), list.span());
                    let column = schema.column(&from, &column)?;
                    values.push(column.sql());
                    columns.push(column.column);
                }
            }
            let joins = written_joins(input, &schema, &from)?;
            let joins: String = joins.iter().map(join_sql).collect();
            source = Some(quote_table(&from) + &joins);
        }
        None => refuse_attr(&input.attrs, "join", "needs #[from]")?,
    }

    given_once(input, &table, &columns)?;

    // the database would refuse the row at run time; refuse it now instead
    let missing: Vec<&str> = info
        .columns
        .iter()
        .filter(|c| {
            c.required
                && !columns
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&c.name))
        })
        .map(|c| c.name.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(syn::Error::new_spanned(
            name,
            format!(
                "`{table}` needs a value for {}, but `{name}` has no such field",
                missing.join(", ")
            ),
        ));
    }

    if dynamic {
        let tracked = schema.tracked();
        return Ok(quote! {
            #tracked

            impl DbCommand for #name {
                type Row = ::core::convert::Infallible;
                fn statement(&self) -> (String, ::sea_query::Values) {
                    let mut query = ::sea_query::Query::insert();
                    query
                        .into_table(::sea_query::Alias::new(#table))
                        .columns([ #( ::sea_query::Alias::new(#columns) ),* ])
                        .values_panic([ #( self.#idents.clone().into() ),* ]);
                    query.build(::sea_query::SqliteQueryBuilder)
                }
            }
        });
    }

    let or_ignore = or_ignore(input);
    let mut sql = format!("INSERT{or_ignore} INTO {}", quote_ident(&table));
    if columns.is_empty() {
        sql += " DEFAULT VALUES";
    } else {
        let quoted: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
        let values = values.join(", ");
        sql += &format!(" ({}) ", quoted.join(", "));
        sql += &match source {
            Some(source) => format!("SELECT {values} FROM {source}"),
            None => format!("VALUES ({values})"),
        };
        if !predicates.is_empty() {
            sql += &format!(" WHERE {}", conditions(&predicates, mark).join(" AND "));
        }
    }
    if let Some(list) = string_list_attr(input, "on_conflict")? {
        let mut list = list.iter();
        let target = list.next().map(LitStr::value).unwrap_or_default();
        let mut changes = list
            .map(|sql| Ok(Written::parse(sql, &fields)?.sql(mark)))
            .collect::<Result<Vec<String>>>()?;
        if changes.is_empty() {
            let kept: Vec<&str> = target.split(',').map(str::trim).collect();
            let others = columns
                .iter()
                .filter(|c| !kept.iter().any(|name| name.eq_ignore_ascii_case(c)));
            changes = others
                .map(|c| format!("{0} = excluded.{0}", quote_ident(c)))
                .collect();
        }
        let changes = changes.join(", ");
        sql += &format!(" ON CONFLICT ({target}) DO UPDATE SET {changes}");
    }

    compiled_change(input, &schema, table, &sql, &idents)
}

fn or_ignore(input: &DeriveInput) -> &'static str {
    match has_attr(&input.attrs, "or_ignore") {
        true => " OR IGNORE",
        false => "",
    }
}

// `sql`, with the columns of a #[row] as RETURNING
fn compiled_change(
    input: &DeriveInput,
    schema: &Schema,
    table: String,
    sql: &str,
    fields: &[&syn::Ident],
) -> Result<proc_macro2::TokenStream> {
    let Some(attr) = input.attrs.iter().find(|a| a.path().is_ident("row")) else {
        return compiled(input, schema, sql, quote! { #sql }, None, fields);
    };
    let row: Type = attr.parse_args()?;
    let tables = [table];
    let text = spliced(&row, &tables, &tables, &format!("{sql} RETURNING "), "");
    compiled(input, schema, sql, text, Some(row), fields)
}

// an Update, or a Delete
fn change_impl(input: &DeriveInput, update: bool) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let schema = Schema::load(input)?;
    let table_lit = table_name(input)?;
    let table = schema.table(&table_lit.value(), &table_lit)?.name.clone();
    let fields = named_fields(input)?;
    let dynamic = update && has_attr(&input.attrs, "dynamic");
    if dynamic {
        for word in ["row", "set", "filter", "or_ignore"] {
            let why = "is for compiled statements; drop #[dynamic]";
            refuse_attr(&input.attrs, word, why)?;
        }
    }

    let mark = |index: usize| format!("?{}", index + 1);
    let predicates = predicates(input, &fields)?;
    let sets = match update {
        true => sets(input, &fields)?,
        false => Vec::new(),
    };
    let mut idents = Vec::new();
    let mut columns = Vec::new();
    let mut values = Vec::new();
    let mut wheres = Vec::new();
    let mut steps = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        let ident = field.ident.as_ref().unwrap();
        idents.push(ident);
        let key = update && has_attr(&field.attrs, "key");
        let written = sets.iter().map(|(_, sql)| sql).chain(&predicates);
        if !key && !filters_column(&fields, index, written) {
            continue;
        }
        let column = schema.column(&table, &column_name(field)?)?;
        if column.table != table {
            let why = format!("{column} is not a column of `{table}`");
            return Err(syn::Error::new_spanned(&column.at, why));
        }
        column.check_type(&field.ty)?;
        let alias = &column.column;
        let alias = quote! { ::sea_query::Alias::new(#alias) };
        if key || !update {
            if is_type(&field.ty, "Option") {
                let why = "can't be an Option: `= NULL` matches no row";
                return Err(syn::Error::new_spanned(&field.ty, why));
            }
            wheres.push(format!("{} = {}", column.sql(), mark(index)));
            steps.push(quote! {
                let column = ::sea_query::Expr::col(#alias);
                query.and_where(::sea_query::ExprTrait::eq(column, self.#ident.clone()));
            });
            continue;
        }
        steps.push(match is_type(&field.ty, "Option") {
            true => quote! {
                if let Some(value) = self.#ident.clone() {
                    query.value(#alias, value);
                }
            },
            false => quote! { query.value(#alias, self.#ident.clone()); },
        });
        columns.push(column.column);
        values.push(mark(index));
    }
    for (column, sql) in sets {
        columns.push(column);
        values.push(sql.sql(mark));
    }
    given_once(input, &table, &columns)?;
    wheres.extend(conditions(&predicates, mark));
    if wheres.is_empty() {
        let why = match update {
            true => "without a #[key] or #[filter] this changes every row",
            false => "without a field or #[filter] this deletes every row",
        };
        return Err(syn::Error::new_spanned(name, why));
    }

    let or_ignore = or_ignore(input);
    let quoted = quote_ident(&table);
    let mut sql = match update {
        true => {
            let pairs = columns.iter().zip(&values);
            let set = pairs.map(|(c, value)| format!("{} = {value}", quote_ident(c)));
            let set: Vec<String> = set.collect();
            format!("UPDATE{or_ignore} {quoted} SET {}", set.join(", "))
        }
        false => format!("DELETE FROM {quoted}"),
    };
    sql += &format!(" WHERE {}", wheres.join(" AND "));
    if dynamic {
        schema.accepts(&sql, name)?;
        let tracked = schema.tracked();
        let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
        return Ok(quote! {
            #tracked

            impl #impl_generics DbCommand for #name #ty_generics #where_clause {
                type Row = ::core::convert::Infallible;
                fn statement(&self) -> (String, ::sea_query::Values) {
                    let mut query = ::sea_query::Query::update();
                    query.table(::sea_query::Alias::new(#table));
                    #( #steps )*
                    if query.get_values().is_empty() {
                        return (String::new(), ::sea_query::Values(::std::vec::Vec::new()));
                    }
                    query.build(::sea_query::SqliteQueryBuilder)
                }
            }
        });
    }

    compiled_change(input, &schema, table, &sql, &idents)
}

// ---- compiled statements ---------------------------------------------------
//
// Without `#[dynamic]`, the statements write their SQL once, while
// compiling: a `const SQL` with numbered `?N` placeholders, one per field in
// order, and `params()` handing over the fields. `Row` is the type `#[row(T)]`
// names; no value has it without one. SQLite itself checks the whole statement
// against the schema before the code compiles. The crate using them needs a
// `DbStatement` trait with that shape in scope.
//
// Select's filters are all applied, every call; a `None` is bound as NULL. On a field:
//   #[nocase]   compare text ignoring case (`COLLATE NOCASE`)
//   #[not]      keep rows that DON'T equal the value (`IS NOT`, NULL-safe)
// and on the struct, `#[order_by("column", "column DESC", ...)]` and
// `#[group_by("column", ...)]`. They and #[columns] take any SQL expression
// too. `#[limit(100)]` returns that many rows at most. `#[row((i64, String))]`
// reads the #[columns] as a tuple. Joins come from the foreign keys: INNER for
// a filter's table, LEFT for one only returned. #[join] replaces them, INNER as
// written, and unlike them doesn't make the rows DISTINCT.

fn select_compiled(input: &DeriveInput, schema: &Schema) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let table_lit = table_name(input)?;
    let table = schema.table(&table_lit.value(), &table_lit)?.name.clone();
    let fixed = "needs #[dynamic]: a compiled statement's text can't change per call";
    refuse_attr(&input.attrs, "public", fixed)?;

    let is_row = fields_are_row(input);
    let fields = match is_row {
        true => Vec::new(),
        false => {
            let fields = named_fields(input)?.into_iter();
            fields.filter(|f| !has_attr(&f.attrs, "skip")).collect()
        }
    };
    let mark = |index: usize| format!("?{}", index + 1);
    let terms = |name: &str| -> Result<Vec<Term>> {
        let list = string_list_attr(input, name)?.unwrap_or_default();
        list.iter()
            .map(|t| schema.term(&table, t, &fields))
            .collect()
    };
    let returned = terms("columns")?;
    let order = terms("order_by")?;
    let group = terms("group_by")?;
    let predicates = predicates(input, &fields)?;
    let mut filters = Vec::new();
    let mut wheres = Vec::new();
    let mut idents = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        idents.push(field.ident.as_ref().unwrap());
        for word in ["like", "table", "order_by"] {
            refuse_attr(&field.attrs, word, fixed)?;
        }
        let terms = returned.iter().chain(&order).chain(&group);
        let terms = terms.map(|term| &term.sql);
        if !filters_column(&fields, index, predicates.iter().chain(terms)) {
            continue;
        }
        if is_vec(&field.ty) {
            return Err(syn::Error::new_spanned(
                field,
                format!("a Vec field {fixed}"),
            ));
        }
        let column = schema.column(&table, &column_name(field)?)?;
        column.check_type(&field.ty)?;
        let nocase = has_attr(&field.attrs, "nocase");
        if nocase && column.affinity != Affinity::Text {
            return Err(syn::Error::new_spanned(
                field,
                format!(
                    "#[nocase] needs a text column, but {column} is declared `{}`",
                    column.declared
                ),
            ));
        }
        let op = if has_attr(&field.attrs, "not") {
            "IS NOT"
        } else {
            "="
        };
        let collate = if nocase { " COLLATE NOCASE" } else { "" };
        wheres.push(format!("{} {op} {}{collate}", column.sql(), mark(index)));
        filters.push(column);
    }
    wheres.extend(conditions(&predicates, mark));

    let by_hand = written_joins(input, schema, &table)?;
    let mentioned: Vec<&ColumnRef> = (returned.iter().chain(&order).chain(&group))
        .filter_map(|term| term.column.as_ref())
        .chain(&filters)
        .collect();
    let plan = match by_hand.is_empty() {
        true => schema.join_plan(&table, &mentioned)?,
        false => JoinPlan::default(),
    };
    let inner: std::collections::BTreeSet<usize> =
        filters.iter().flat_map(|c| plan.route(&c.table)).collect();

    let mut sql = String::from("SELECT ");
    if !plan.steps.is_empty() {
        // a row can match once per joined row, so ask for each result only once
        sql.push_str("DISTINCT ");
    }
    let head = sql.len();
    let list: Vec<String> = if returned.is_empty() {
        vec![format!("{}.*", quote_ident(&table))]
    } else {
        returned
            .iter()
            .map(|term| match &term.column {
                Some(c) if c.table != table => {
                    format!("{} AS {}", c.sql(), quote_ident(&c.to_string()))
                }
                _ => term.sql.sql(mark),
            })
            .collect()
    };
    sql.push_str(&list.join(", "));
    let tail = sql.len();
    sql.push_str(&format!(" FROM {}", quote_ident(&table)));
    let mut available = vec![table.clone()];
    for (index, step) in plan.steps.iter().enumerate() {
        let kind = if inner.contains(&index) {
            "INNER"
        } else {
            "LEFT"
        };
        let joined = quote_ident(&step.table);
        sql.push_str(&format!(
            " {kind} JOIN {joined} ON {joined}.{} = {}.{}",
            quote_ident(&step.column),
            quote_ident(&step.parent),
            quote_ident(&step.parent_column),
        ));
        available.push(step.table.clone());
    }
    for join in &by_hand {
        sql.push_str(&join_sql(join));
        available.push(join.0.clone());
    }
    if !wheres.is_empty() {
        sql.push_str(&format!(" WHERE {}", wheres.join(" AND ")));
    }
    for (word, terms) in [("GROUP", group), ("ORDER", order)] {
        if !terms.is_empty() {
            let terms: Vec<String> = terms.iter().map(|term| term.sql.sql(mark)).collect();
            sql.push_str(&format!(" {word} BY {}", terms.join(", ")));
        }
    }
    if let Some(attr) = input.attrs.iter().find(|a| a.path().is_ident("limit")) {
        let most: syn::LitInt = attr.parse_args()?;
        sql.push_str(&format!(" LIMIT {}", most.base10_digits()));
    }
    for (word, index) in limits(&fields) {
        sql.push_str(&format!(" {word} {}", mark(index)));
    }
    if is_row {
        let row: Type = syn::parse_quote!(#name);
        let text = spliced(&row, &[table], &available, &sql[..head], &sql[tail..]);
        let statement = compiled(input, schema, &sql, text, Some(row), &idents)?;
        let read = from_row_impl(input)?;
        return Ok(quote! { #read #statement });
    }
    let Some(attr) = input.attrs.iter().find(|a| a.path().is_ident("row")) else {
        return compiled(input, schema, &sql, quote! { #sql }, None, &idents);
    };
    let row: Type = attr.parse_args()?;
    if let Type::Tuple(tuple) = &row {
        if tuple.elems.len() != returned.len() {
            let why = format!("#[columns] names {} columns", returned.len());
            return Err(syn::Error::new_spanned(tuple, why));
        }
        for (ty, term) in tuple.elems.iter().zip(&returned) {
            if let Some(column) = &term.column {
                column.check_type(ty)?;
            }
        }
        return compiled(input, schema, &sql, quote! { #sql }, Some(row), &idents);
    }
    refuse_attr(&input.attrs, "columns", "repeats the columns of #[row]")?;
    let text = spliced(&row, &[table], &available, &sql[..head], &sql[tail..]);
    compiled(input, schema, &sql, text, Some(row), &idents)
}

// One of the things #[columns] returns or #[order_by] sorts by.
struct Term {
    sql: Written,
    /// the column, unless it is an expression
    column: Option<ColumnRef>,
}

// The constant strings `parts`, joined while compiling.
fn joined(parts: &[proc_macro2::TokenStream]) -> proc_macro2::TokenStream {
    quote! {{
        const PARTS: &[&str] = &[ #( #parts ),* ];
        const BYTES: [u8; 0 #( + #parts.len() )*] = {
            let mut out = [0; 0 #( + #parts.len() )*];
            let (mut part, mut to) = (0, 0);
            while part < PARTS.len() {
                let (from, mut at) = (PARTS[part].as_bytes(), 0);
                while at < from.len() {
                    out[to] = from[at];
                    at += 1;
                    to += 1;
                }
                part += 1;
            }
            out
        };
        match ::core::str::from_utf8(&BYTES) {
            Ok(text) => text,
            Err(_) => panic!("strings joined whole are UTF-8"),
        }
    }}
}

// `head`, the columns `row` derives, `tail`. `row` checked its own columns; here
// it must be of every one of `tables`, and need no table but the `available`.
fn spliced(
    row: &Type,
    tables: &[String],
    available: &[String],
    head: &str,
    tail: &str,
) -> proc_macro2::TokenStream {
    let wrong = format!("#[row] needs a row of `{}`", tables.join("` and `"));
    let missing = "#[row] has a column of a table that isn't joined";
    let (tables, available) = (name_list(tables), name_list(available));
    let text = joined(&[
        quote! { #head },
        quote! { <#row>::COLUMNS },
        quote! { #tail },
    ]);
    quote! {{
        // whether `all` has each of the names in `some`
        const fn within(some: &[u8], all: &[u8]) -> bool {
            let mut start = 0;
            while start < some.len() {
                let (mut entry, mut found) = (0, false);
                while entry < all.len() {
                    let mut n = 0;
                    while some[start + n] == all[entry + n] && some[start + n] != b'\n' {
                        n += 1;
                    }
                    found = found || some[start + n] == all[entry + n];
                    while all[entry] != b'\n' {
                        entry += 1;
                    }
                    entry += 1;
                }
                if !found {
                    return false;
                }
                while some[start] != b'\n' {
                    start += 1;
                }
                start += 1;
            }
            true
        }
        const _: () = assert!(within(#tables.as_bytes(), <#row>::TABLES.as_bytes()), #wrong);
        const _: () = assert!(within(<#row>::JOINED.as_bytes(), #available.as_bytes()), #missing);
        #text
    }}
}

// the names, each ended by a newline
fn name_list(names: &[String]) -> String {
    names.iter().map(|name| format!("{name}\n")).collect()
}

// `impl DbStatement` with the SQL `text`, once SQLite has accepted `sql`
// against the schema.
fn compiled(
    input: &DeriveInput,
    schema: &Schema,
    sql: &str,
    text: proc_macro2::TokenStream,
    row: Option<Type>,
    fields: &[&syn::Ident],
) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    schema.accepts(sql, name)?;
    let tracked = schema.tracked();
    let row = match row {
        Some(row) => quote! { #row },
        None => quote! { ::core::convert::Infallible },
    };
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        #tracked

        impl #impl_generics DbStatement for #name #ty_generics #where_clause {
            const SQL: &'static str = #text;
            type Row = #row;
            fn params(&self) -> ::std::vec::Vec<&dyn ::rusqlite::ToSql> {
                ::std::vec![ #( &self.#fields as &dyn ::rusqlite::ToSql ),* ]
            }
        }
    })
}

// ---- rows ------------------------------------------------------------------
//
// FromRow reads a struct out of a result row: `|r| r.try_into()`, as rusqlite
// does for tuples. A field's column has the field's name, or `#[column("X")]`.
// On a field:
//   #[from_sql(path)]   read it with `fn(ValueRef) -> FromSqlResult<Field>`
//   #[expr("SQL")]      not a column: the value of the expression
//   #[skip]             not in the row: `Default::default()`
//   #[serde(flatten)]   another FromRow struct, read from the same row
// `COLUMNS` is the select list. With `#[table]` each column is checked against
// the schema as Select's are; without it nothing is, the row may be of any query.
// A row that several tables or views have names them all: `#[table("a", "b")]`.
// Another table's column, `#[column("b.name")]`, is there for Selects joining it.

fn from_row_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let (name, vis) = (&input.ident, &input.vis);
    let own = match string_list_attr(input, "table")? {
        Some(names) => {
            let schema = Schema::load(input)?;
            let mut tables = Vec::new();
            for name in &names {
                tables.push(schema.table(&name.value(), name)?.name.clone());
            }
            Some((schema, tables))
        }
        None => None,
    };

    let mut list = Vec::new();
    let mut parts = Vec::new();
    let mut reads = Vec::new();
    // other tables the columns are from, and what says so for flattened rows
    let mut others: Vec<String> = Vec::new();
    let mut nested = Vec::new();
    for field in named_fields(input)? {
        let (ident, ty) = (&field.ident, &field.ty);
        if has_attr(&field.attrs, "skip") {
            reads.push(quote! { #ident: ::core::default::Default::default() });
            continue;
        }
        if serde_flatten(field) {
            parts.push(quote! { <#ty>::COLUMNS });
            nested.extend([quote! { <#ty>::TABLES }, quote! { <#ty>::JOINED }]);
            reads.push(quote! { #ident: row.try_into()? });
            continue;
        }
        let hook = field.attrs.iter().find(|a| a.path().is_ident("from_sql"));
        let mut column = column_name(field)?.value();
        let mut item = column.clone();
        if let Some(attr) = field.attrs.iter().find(|a| a.path().is_ident("expr")) {
            let expr = Written::parse(&attr.parse_args()?, &[])?.parts.concat();
            item = format!("{expr} AS {}", quote_ident(&column));
        } else if let Some((schema, tables)) = &own {
            for table in tables {
                let found = schema.column(table, &column_name(field)?)?;
                if hook.is_none() {
                    found.check_type(ty)?;
                }
                item = match tables.len() {
                    1 => found.sql(),
                    _ => quote_ident(&found.column),
                };
                if found.table != *table && !others.contains(&found.table) {
                    others.push(found.table);
                }
                column = found.column;
            }
        }
        parts.push(quote! { #item });
        list.push(item);
        reads.push(match hook {
            // a FromSql of its own, so `get` words the hook's errors
            Some(hook) => {
                let hook: syn::Path = hook.parse_args()?;
                quote! {
                    #ident: {
                        struct Hooked(#ty);
                        impl ::rusqlite::types::FromSql for Hooked {
                            fn column_result(
                                value: ::rusqlite::types::ValueRef<'_>,
                            ) -> ::rusqlite::types::FromSqlResult<Self> {
                                #hook(value).map(Hooked)
                            }
                        }
                        row.get::<_, Hooked>(#column)?.0
                    }
                }
            }
            None => quote! { #ident: row.get(#column)? },
        });
    }
    let checked = match &own {
        Some((schema, tables)) => {
            for table in tables {
                let from: Vec<String> = std::iter::once(table)
                    .chain(&others)
                    .map(|table| quote_ident(table))
                    .collect();
                let sql = format!("SELECT {} FROM {}", list.join(", "), from.join(", "));
                schema.accepts(&sql, name)?;
            }
            let tracked = schema.tracked();
            let (tables, others) = (name_list(tables), name_list(&others));
            nested.push(quote! { #others });
            let others = joined(&nested);
            quote! {
                #tracked
                #[allow(dead_code)]
                impl #name {
                    #vis const TABLES: &'static str = #tables;
                    #vis const JOINED: &'static str = #others;
                }
            }
        }
        None => quote! {},
    };
    let columns = parts.iter().flat_map(|p| [quote! { ", " }, quote! { #p }]);
    let columns = joined(&columns.skip(1).collect::<Vec<_>>());

    Ok(quote! {
        #checked

        #[allow(dead_code)]
        impl #name { #vis const COLUMNS: &'static str = #columns; }

        impl ::core::convert::TryFrom<&::rusqlite::Row<'_>> for #name {
            type Error = ::rusqlite::Error;
            fn try_from(row: &::rusqlite::Row<'_>) -> ::rusqlite::Result<Self> {
                Ok(Self { #( #reads ),* })
            }
        }
    })
}

// the column a field is about: `#[column("roles.name")]`, or its own name
fn column_name(field: &Field) -> Result<LitStr> {
    let ident = field.ident.as_ref().unwrap();
    match field.attrs.iter().find(|a| a.path().is_ident("column")) {
        Some(attr) => attr.parse_args(),
        None => Ok(LitStr::new(&ident.to_string(), ident.span())),
    }
}

// `"name"`, with any `"` inside doubled, as SQL quotes an identifier
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

// a table's name, `attached.table` too
fn quote_table(name: &str) -> String {
    quote_ident(name).replace('.', "\".\"")
}

fn has_attr(attrs: &[syn::Attribute], name: &str) -> bool {
    attrs.iter().any(|a| a.path().is_ident(name))
}

// a compile error at `#[name]`, if it is there
fn refuse_attr(attrs: &[syn::Attribute], name: &str, why: &str) -> Result<()> {
    match attrs.iter().find(|a| a.path().is_ident(name)) {
        Some(attr) => Err(syn::Error::new_spanned(attr, format!("#[{name}] {why}"))),
        None => Ok(()),
    }
}

// ---- the schema, as the macros see it --------------------------------------

struct Schema {
    /// every file the schema was read from
    files: Vec<String>,
    /// keyed by lowercased name: SQLite identifiers ignore case
    tables: std::collections::BTreeMap<String, TableInfo>,
    /// lowercased (table, column) pairs the column_visibility rows mark public
    public: std::collections::BTreeSet<(String, String)>,
    /// the loaded schema, kept so whole statements can be checked against it
    db: rusqlite::Connection,
}

/// The joins an endpoint might need, and which of them each table requires.
#[derive(Default)]
struct JoinPlan {
    steps: Vec<Step>,
    routes: std::collections::BTreeMap<String, Vec<usize>>,
}

impl JoinPlan {
    // the positions in `steps` that have to be joined to reach `table`
    fn route(&self, table: &str) -> Vec<usize> {
        self.routes.get(table).cloned().unwrap_or_default()
    }
}

struct TableInfo {
    /// the name as the schema spells it
    name: String,
    columns: Vec<ColumnInfo>,
    foreign_keys: Vec<ForeignKey>,
}

struct ColumnInfo {
    name: String,
    declared: String,
    /// an INSERT must supply it: NOT NULL, no default, not assigned by SQLite
    required: bool,
}

/// `from` in this table refers to `to` in `table`.
struct ForeignKey {
    from: String,
    table: String,
    to: String,
}

/// One join: bring in `table` where its `column` equals `parent.parent_column`.
struct Step {
    table: String,
    column: String,
    parent: String,
    parent_column: String,
}

/// How SQLite stores a column, decided from words in its declared type
/// (https://www.sqlite.org/datatype3.html, "Determination Of Column Affinity").
#[derive(Clone, Copy, PartialEq, Debug)]
enum Affinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

fn affinity(declared: &str) -> Affinity {
    let declared = declared.to_ascii_uppercase();
    if declared.contains("INT") {
        Affinity::Integer
    } else if ["CHAR", "CLOB", "TEXT"]
        .iter()
        .any(|word| declared.contains(word))
    {
        Affinity::Text
    } else if declared.is_empty() || declared.contains("BLOB") {
        Affinity::Blob
    } else if ["REAL", "FLOA", "DOUB"]
        .iter()
        .any(|word| declared.contains(word))
    {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

/// A column the struct mentioned, checked against the schema.
struct ColumnRef {
    table: String,
    column: String,
    /// written as "table.column" (true) or just "column" (false)
    qualified: bool,
    declared: String,
    affinity: Affinity,
    /// where the struct mentions it, for error messages
    at: LitStr,
}

impl std::fmt::Display for ColumnRef {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}.{}", self.table, self.column)
    }
}

impl ColumnRef {
    // `"table"."column"`, for compiled SQL
    fn sql(&self) -> String {
        format!("{}.{}", quote_table(&self.table), quote_ident(&self.column))
    }

    // the sea-query expression naming this column
    fn tokens(&self) -> proc_macro2::TokenStream {
        let (table, column) = (&self.table, &self.column);
        if self.qualified {
            quote! { (::sea_query::Alias::new(#table), ::sea_query::Alias::new(#column)) }
        } else {
            quote! { ::sea_query::Alias::new(#column) }
        }
    }

    // A macro never sees real types, only how they are spelled, so this only
    // judges spellings it knows (`i64`, `String`, `f64`, ...). `Vec<T>` and
    // `Option<T>` are judged by their `T`. Anything else is let through.
    fn check_type(&self, ty: &Type) -> Result<()> {
        let Some((spelled, kind)) = spelled_kind(ty) else {
            return Ok(());
        };
        let fits = match self.affinity {
            Affinity::Integer => kind == Affinity::Integer,
            Affinity::Text => kind == Affinity::Text,
            Affinity::Real => kind == Affinity::Real || kind == Affinity::Integer,
            // SQLite has no DATE or TIMESTAMP of its own; they hold text too
            Affinity::Numeric => {
                let declared = self.declared.to_ascii_uppercase();
                let number = ["NUM", "DEC", "BOOL"].iter().any(|w| declared.contains(w));
                kind != Affinity::Text || !number
            }
            Affinity::Blob => true,
        };
        if fits {
            return Ok(());
        }
        Err(syn::Error::new_spanned(
            ty,
            format!(
                "`{spelled}` can't hold {self}, which is declared `{}`",
                self.declared
            ),
        ))
    }
}

fn spelled_kind(ty: &Type) -> Option<(String, Affinity)> {
    let path = match ty {
        Type::Reference(reference) => return spelled_kind(&reference.elem),
        Type::Path(path) => path,
        _ => return None,
    };
    let last = path.path.segments.last()?;
    let name = last.ident.to_string();
    if name == "Vec" || name == "Option" {
        // judge the type inside the angle brackets
        let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
            return None;
        };
        let syn::GenericArgument::Type(inner) = args.args.first()? else {
            return None;
        };
        return spelled_kind(inner);
    }
    let kind = match name.as_str() {
        "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" | "isize" | "usize"
        | "bool" => Affinity::Integer,
        "f32" | "f64" => Affinity::Real,
        "String" | "str" => Affinity::Text,
        _ => return None,
    };
    Some((name, kind))
}

impl Schema {
    // Runs the schema file in an in-memory SQLite database and reads back
    // what SQLite made of it, so SQLite is the one interpreting the SQL.
    fn load(input: &DeriveInput) -> Result<Schema> {
        let at = &input.ident;
        let fail = |message: String| syn::Error::new_spanned(at, message);

        let root = std::env::var("CARGO_MANIFEST_DIR")
            .map_err(|_| fail("CARGO_MANIFEST_DIR is not set".to_string()))?;
        let root = std::path::Path::new(&root);
        let paths: Vec<_> = match string_list_attr(input, "schema")? {
            Some(given) => given.iter().map(|path| root.join(path.value())).collect(),
            None => Vec::from([Some(root.join("schema.sql"))
                .filter(|file| file.exists())
                .unwrap_or_else(|| root.join("schema"))]),
        };
        let shown: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        let shown = shown.join(", ");

        // A directory holds any number of `*.sql` files, at any depth.
        let mut files = Vec::new();
        for path in &paths {
            let mut found = vec![path.clone()];
            let start = files.len();
            while let Some(next) = found.pop() {
                if next.is_dir() {
                    let entries = std::fs::read_dir(&next)
                        .map_err(|e| fail(format!("can't read the schema at {shown}: {e}")))?;
                    found.extend(entries.filter_map(|entry| entry.ok().map(|entry| entry.path())));
                } else if next == *path || next.extension().is_some_and(|ext| ext == "sql") {
                    files.push(next);
                }
            }
            files[start..].sort();
        }
        let mut pending = Vec::new();
        for file in &files {
            let sql = std::fs::read_to_string(file)
                .map_err(|e| fail(format!("can't read the schema at {}: {e}", file.display())))?;
            pending.push((file.display().to_string(), sql));
        }
        let bad = |e: rusqlite::Error| fail(format!("the schema at {shown} didn't load: {e}"));
        let db = rusqlite::Connection::open_in_memory().map_err(bad)?;
        // the unique index a foreign key needs may come from elsewhere
        db.execute_batch("PRAGMA foreign_keys = OFF").map_err(bad)?;
        let files: Vec<String> = pending.iter().map(|(file, _)| file.clone()).collect();

        // A file may need one that sorts after it (a trigger on a later
        // table), so failed files are retried while any file still loads.
        // Each runs in a savepoint, so a failed one leaves nothing behind.
        while !pending.is_empty() {
            let before = pending.len();
            let mut first_error = None;
            pending.retain(|(file, sql)| {
                let run = db
                    .execute_batch("SAVEPOINT schema_file")
                    .and_then(|()| db.execute_batch(sql))
                    .and_then(|()| db.execute_batch("RELEASE schema_file"));
                match run {
                    Ok(()) => false,
                    Err(e) => {
                        let _ = db.execute_batch("ROLLBACK TO schema_file; RELEASE schema_file");
                        first_error.get_or_insert_with(|| format!("{file}: {e}"));
                        true
                    }
                }
            });
            if pending.len() == before {
                let error = first_error.unwrap_or_default();
                return Err(fail(format!("the schema at {shown} didn't load: {error}")));
            }
        }

        let names: Vec<(String, String)> = db
            .prepare(
                "SELECT schema, name FROM pragma_table_list WHERE name NOT LIKE 'sqlite_%' \
                 UNION ALL SELECT 'main', 'sqlite_master'",
            )
            .and_then(|mut s| s.query_map([], |r| r.try_into())?.collect())
            .map_err(bad)?;

        let mut tables = std::collections::BTreeMap::new();
        for (home, name) in names {
            // (name, declared type, not null, has a default, position in the primary key)
            let rows: Vec<(String, String, bool, bool, i64)> = db
                .prepare("SELECT name, type, \"notnull\", dflt_value IS NOT NULL, pk FROM pragma_table_info(?1, ?2)")
                .and_then(|mut s| s.query_map([&name, &home], |r| r.try_into())?.collect())
                .map_err(bad)?;
            let key_columns = rows.iter().filter(|row| row.4 > 0).count();

            let columns = rows
                .iter()
                .map(|(name, declared, not_null, has_default, pk)| {
                    // SQLite fills in a lone INTEGER PRIMARY KEY by itself
                    let assigned =
                        *pk > 0 && key_columns == 1 && affinity(declared) == Affinity::Integer;
                    ColumnInfo {
                        name: name.clone(),
                        declared: declared.clone(),
                        required: (*not_null || *pk > 0) && !has_default && !assigned,
                    }
                })
                .collect();

            // (column here, table referred to, column there or NULL for its
            // primary key). A key over several columns can't be one join, so
            // only single-column keys are kept.
            let keys: Vec<(String, String, Option<String>)> = db
                .prepare(
                    "SELECT \"from\", \"table\", \"to\" FROM pragma_foreign_key_list(?1, ?2) \
                     WHERE id IN (SELECT id FROM pragma_foreign_key_list(?1, ?2) \
                                  GROUP BY id HAVING COUNT(*) = 1)",
                )
                .and_then(|mut s| s.query_map([&name, &home], |r| r.try_into())?.collect())
                .map_err(bad)?;
            let mut foreign_keys = Vec::new();
            for (from, table, to) in keys {
                let to = match to {
                    Some(to) => to,
                    None => db
                        .query_row(
                            "SELECT name FROM pragma_table_info(?1) WHERE pk = 1",
                            [&table],
                            |row| row.get(0),
                        )
                        .map_err(bad)?,
                };
                foreign_keys.push(ForeignKey { from, table, to });
            }

            let name = match home.as_str() {
                "main" | "temp" => name,
                _ => format!("{home}.{name}"),
            };
            tables.insert(
                name.to_lowercase(),
                TableInfo {
                    name,
                    columns,
                    foreign_keys,
                },
            );
        }
        // Foreign keys name tables and columns as their REFERENCES clause
        // spells them; use the spelling the tables themselves have.
        let spelled: std::collections::BTreeMap<(String, String), (String, String)> = tables
            .values()
            .flat_map(|t| {
                t.columns.iter().map(|c| {
                    let key = (t.name.to_lowercase(), c.name.to_lowercase());
                    (key, (t.name.clone(), c.name.clone()))
                })
            })
            .collect();
        for info in tables.values_mut() {
            let here = info.name.to_lowercase();
            info.foreign_keys.retain_mut(|key| {
                let from = spelled.get(&(here.clone(), key.from.to_lowercase()));
                let to = spelled.get(&(key.table.to_lowercase(), key.to.to_lowercase()));
                match (from, to) {
                    (Some((_, from)), Some((table, to))) => {
                        (key.from, key.table, key.to) = (from.clone(), table.clone(), to.clone());
                        true
                    }
                    _ => false,
                }
            });
        }
        // Visibility is part of the schema: the rows the schema file puts in
        // column_visibility. A column with no `public` row is private.
        let public = if tables.contains_key("column_visibility") {
            db.prepare(
                "SELECT lower(table_name), lower(column_name) FROM column_visibility \
                 WHERE visibility = 'public'",
            )
            .and_then(|mut s| s.query_map([], |r| r.try_into())?.collect())
            .map_err(bad)?
        } else {
            Default::default()
        };

        Ok(Schema {
            files,
            tables,
            public,
            db,
        })
    }

    fn is_public(&self, column: &ColumnRef) -> bool {
        self.public
            .contains(&(column.table.to_lowercase(), column.column.to_lowercase()))
    }

    // Makes cargo recompile the endpoint when a schema file changes.
    fn tracked(&self) -> proc_macro2::TokenStream {
        let files = &self.files;
        quote! { #( const _: &[u8] = include_bytes!(#files); )* }
    }

    // a compile error at `at`, unless SQLite can prepare `sql`
    fn accepts(&self, sql: &str, at: &syn::Ident) -> Result<()> {
        let refused = |e| syn::Error::new_spanned(at, format!("SQLite refuses `{sql}`: {e}"));
        self.db.prepare(sql).map(drop).map_err(refused)
    }

    fn get(&self, name: &str) -> Option<&TableInfo> {
        self.tables.get(&name.to_lowercase())
    }

    fn table(&self, name: &str, at: &LitStr) -> Result<&TableInfo> {
        self.get(name).ok_or_else(|| {
            let known: Vec<&str> = self.tables.values().map(|t| t.name.as_str()).collect();
            syn::Error::new_spanned(
                at,
                format!(
                    "the schema has no table `{name}` (it has: {})",
                    known.join(", ")
                ),
            )
        })
    }

    // Reads one term of #[columns] or #[order_by]: a column, or any other SQL,
    // either with a direction after it.
    fn term(&self, main: &str, at: &LitStr, fields: &[&Field]) -> Result<Term> {
        let text = at.value();
        let (name, direction) = match text.rsplit_once(' ') {
            Some((name, way)) if ["ASC", "DESC"].contains(&way) => (name, &text[name.len()..]),
            _ => (text.as_str(), ""),
        };
        let word =
            |part: &str| !part.is_empty() && part.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !name.split('.').all(word) {
            let (sql, column) = (Written::parse(at, fields)?, None);
            return Ok(Term { sql, column });
        }
        let column = self.column(main, &LitStr::new(name, at.span()))?;
        let sql = LitStr::new(&format!("{}{direction}", column.sql()), at.span());
        Ok(Term {
            sql: Written::parse(&sql, fields)?,
            column: Some(column),
        })
    }

    // Looks up "table.column", or "column" in the struct's own table.
    fn column(&self, main: &str, at: &LitStr) -> Result<ColumnRef> {
        let text = at.value();
        let (table, column, qualified) = match text.split_once('.') {
            Some((table, column)) => (table, column, true),
            None => (main, text.as_str(), false),
        };
        let info = self.table(table, at)?;
        let found = info
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(column))
            .ok_or_else(|| {
                let known: Vec<&str> = info.columns.iter().map(|c| c.name.as_str()).collect();
                syn::Error::new_spanned(
                    at,
                    format!(
                        "`{table}` has no column `{column}` (it has: {})",
                        known.join(", ")
                    ),
                )
            })?;
        Ok(ColumnRef {
            table: info.name.clone(),
            column: found.name.clone(),
            qualified,
            declared: found.declared.clone(),
            affinity: affinity(&found.declared),
            at: at.clone(),
        })
    }

    // The joins that connect `main` to the table of every mentioned column,
    // found by following foreign keys in either direction, shortest route
    // first.
    fn join_plan(&self, main: &str, mentioned: &[&ColumnRef]) -> Result<JoinPlan> {
        use std::collections::{BTreeMap, VecDeque};

        // how each table is first reached from `main`
        let mut reached: BTreeMap<&str, Option<Step>> = BTreeMap::from([(main, None)]);
        let mut queue = VecDeque::from([main]);
        while let Some(current) = queue.pop_front() {
            for info in self.tables.values() {
                let name = &info.name;
                for key in &info.foreign_keys {
                    // `name.from` refers to `key.table.to`; walk it both ways
                    let (next, column, parent_column) = if name == current {
                        (key.table.as_str(), &key.to, &key.from)
                    } else if key.table == current {
                        (name.as_str(), &key.from, &key.to)
                    } else {
                        continue;
                    };
                    if !reached.contains_key(next) {
                        reached.insert(
                            next,
                            Some(Step {
                                table: next.to_string(),
                                column: column.clone(),
                                parent: current.to_string(),
                                parent_column: parent_column.clone(),
                            }),
                        );
                        queue.push_back(next);
                    }
                }
            }
        }

        let mut plan = JoinPlan::default();
        for column in mentioned {
            if plan.routes.contains_key(&column.table) {
                continue;
            }
            // walk back from the table to `main`, then number the joins outward
            let mut back = Vec::new();
            let mut current = column.table.as_str();
            while current != main {
                let Some(Some(step)) = reached.get(current) else {
                    return Err(syn::Error::new_spanned(
                        &column.at,
                        format!(
                            "no foreign keys connect `{main}` to `{}`; \
                             add a REFERENCES to the schema or write the #[join(...)] by hand",
                            column.table
                        ),
                    ));
                };
                back.push(step);
                current = step.parent.as_str();
            }
            let mut route = Vec::new();
            for step in back.into_iter().rev() {
                let position = match plan.steps.iter().position(|s| s.table == step.table) {
                    Some(position) => position,
                    None => {
                        plan.steps.push(Step {
                            table: step.table.clone(),
                            column: step.column.clone(),
                            parent: step.parent.clone(),
                            parent_column: step.parent_column.clone(),
                        });
                        plan.steps.len() - 1
                    }
                };
                route.push(position);
            }
            plan.routes.insert(column.table.clone(), route);
        }
        Ok(plan)
    }
}

// A macro never sees real types, only how they are spelled. So "is this a
// list?" is literally "is the type written `Vec<...>`?".
fn is_vec(ty: &Type) -> bool {
    is_type(ty, "Vec")
}

fn is_type(ty: &Type, name: &str) -> bool {
    match ty {
        Type::Path(p) => p.path.segments.last().is_some_and(|s| s.ident == name),
        _ => false,
    }
}

// reads `#[name("a", "b", ...)]` from the struct, if it is there
fn string_list_attr(input: &DeriveInput, name: &str) -> Result<Option<Vec<LitStr>>> {
    let Some(attr) = input.attrs.iter().find(|a| a.path().is_ident(name)) else {
        return Ok(None);
    };
    let list = attr.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
    Ok(Some(list.into_iter().collect()))
}

// reads the name out of `#[table("name")]` on the struct
fn table_name(input: &DeriveInput) -> Result<LitStr> {
    input
        .attrs
        .iter()
        .find(|a| a.path().is_ident("table"))
        .ok_or_else(|| syn::Error::new_spanned(&input.ident, "missing #[table(\"name\")]"))?
        .parse_args()
}

// a struct's named fields, or a compile error for anything else
fn named_fields(input: &DeriveInput) -> Result<Vec<&Field>> {
    match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(f) => Ok(f.named.iter().collect()),
            Fields::Unit => Ok(Vec::new()),
            Fields::Unnamed(_) => Err(syn::Error::new_spanned(
                &input.ident,
                "fields must be named",
            )),
        },
        _ => Err(syn::Error::new_spanned(
            &input.ident,
            "only structs are supported",
        )),
    }
}

#[cfg(test)]
mod op_tests {
    use super::*;
    use syn::parse_quote;

    fn op(input: DeriveInput) -> std::result::Result<String, String> {
        op_impl(&input)
            .map(|t| t.to_string())
            .map_err(|e| e.to_string())
    }

    #[test]
    fn names_derive_from_method_and_path() {
        assert_eq!(derived_noun("/api/tags/{label}").as_deref(), Some("tag"));
        assert_eq!(
            derived_noun("/api/tag-labels").as_deref(),
            Some("tag-label")
        );
        assert_eq!(derived_noun("/api/{id}"), None);
        assert_eq!(
            derived_verb("GET", "/api/tags/{label}").as_deref(),
            Some("get")
        );
        assert_eq!(derived_verb("GET", "/api/tags").as_deref(), Some("list"));
        assert_eq!(derived_verb("POST", "/api/tags").as_deref(), Some("create"));
        assert_eq!(derived_verb("PUT", "/api/tags"), None);
        assert_eq!(mcp_name("tag-label", "list-all"), "tag_label_list_all");

        let out = op(parse_quote! {
            /// Add tags.
            #[op(POST "/api/papers/{source_id}/tags", noun = tag, verb = add,
                 run = f, alias(paper_tag, list_all), alias(tags), alias(a, b_c, d),
                 alias("/api/{source_id}/tags"), alias(PUT "/tags/{source_id..}"), mutates = Not,
                 alias(mcp = add_tags_to_paper), alias(mcp = no_tags, without(tags, r#in)))]
            struct AddTags {
                source_id: String,
                #[serde(default, rename = "labels", alias = "tag", alias = "words")]
                tags: Vec<String>,
                r#in: Option<String>,
            }
        })
        .unwrap();
        let get = op(parse_quote! {
            /// Restore one.
            #[op(GET "/api/trash/{source_id..}/x", run = f)]
            struct X { source_id: String, limit: i64 }
        })
        .unwrap();
        assert!(get.contains("fields : query Fields { limit }"), "{get}");
        for part in [
            r#"noun : "tag""#,
            r#"mcp : "tag_add""#,
            r#"aliases : [["paper-tag" , "list-all"] , ["tags"] , ["a" , "b-c" , "d"]]"#,
            r#"route_aliases : [POST "/api/{source_id}/tags" , PUT "/tags/{source_id..}"]"#,
            "mutates : [Not]",
            r#""add_tags_to_paper" without []"#,
            r#""no_tags" without ["labels" , "tag" , "words" , "in"]"#,
            "remote : Closed",
            "path_fields : [source_id]",
            "fields : body Fields { tags , r#in }",
        ] {
            assert!(out.contains(part), "{part} missing from {out}");
        }
    }

    #[test]
    fn runs_are_handed_on() {
        for (input, part) in [
            (
                parse_quote! { /// x
                #[op(GET "/a", run = g::f)] struct X {} },
                "run : { fn g :: f } , reply : { }",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = Ok(R { b: f(conn, p.c)? }))] struct X { c: i64 } },
                "params : own , method",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f(conn, p.c))] struct X { c: i64 } },
                "run : { conn | conn , p | f (conn , p . c) }",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = host.with(|conn| f(conn)))] struct X {} },
                "run : { host | host , p |",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f(p.c).await)] struct X { c: i64 } },
                "run : { host | host , p |",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a/{id}")] #[table("t")] #[row(R)] struct X { id: i64 } },
                r#"run : { row ("a" , id) }"#,
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", reply = R { b })] #[table("t")] #[row(S)] struct X { c: i64 } },
                "run : { rows } , reply : { R { b } }",
            ),
            (
                parse_quote! { /// x
                #[op(DELETE "/a/{id}")] #[table("t")] #[row(R)] struct X { id: i64 } },
                r#"run : { row ("a" , id) }"#,
            ),
            (
                parse_quote! { /// x
                #[op(POST "/a/{id}/b")] #[table("t")] #[row(R)] struct X { id: i64 } },
                r#"run : { row ("a" , id) }"#,
            ),
        ] {
            let out = op(input).unwrap();
            assert!(out.contains(part), "{part} missing from {out}");
        }
    }

    #[test]
    fn mistaken_ops_are_refused() {
        let refused = [
            (
                parse_quote! { #[op(GET "/a", run = f)] struct X {} },
                "doc comment",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a/{id}", run = f)] struct X {} },
                "`id` has no field",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a/{x..}/{y..}", run = f)] struct X { x: String, y: String } },
                "bad path param",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a?b=c", run = f)] struct X {} },
                "its fields",
            ),
            (
                parse_quote! { /// x
                #[op(PUT "/a", run = f)] struct X {} },
                "verb =",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a")] struct X {} },
                "run =",
            ),
            (
                parse_quote! { /// x
                #[op(DELETE "/a/{id}")] #[table("t")] struct X { id: i64 } },
                "a #[row] to reply with",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f, alias())] struct X {} },
                "alias(word, ...)",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f, alias(cli = b))] struct X {} },
                "alias(mcp = name)",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f, alias(mcp = b, without()))] struct X { x: String } },
                "without(field, ...)",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f, alias(mcp = b, with(x)))] struct X { x: String } },
                "without(field, ...)",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f, alias(mcp = b, without(y)))] struct X { x: String } },
                "no field `y`",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f, alias(mcp = b, without(x)))]
                struct X { #[serde(flatten)] x: Y } },
                "can't follow",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f, alias(mcp = b, without(x)))]
                #[serde(rename_all = "camelCase")] struct X { x: String } },
                "can't follow",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a/{x}", run = f, alias("/b"))] struct X { x: String } },
                "own path params",
            ),
            (
                parse_quote! { /// x
                #[op(GET "/a", run = f, alias("/b", noun = c))] struct X {} },
                "one path",
            ),
        ];
        for (input, expected) in refused {
            let err = op(input).unwrap_err();
            assert!(err.contains(expected), "{err:?} lacks {expected:?}");
        }
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;
    use syn::parse_quote;

    #[test]
    fn mistaken_requests_are_refused() {
        let refused: [(DeriveInput, &str); 6] = [
            (
                parse_quote! { #[endpoint("/a?b={x}")] struct X { x: u8 } },
                "bad path segment",
            ),
            (
                parse_quote! { #[endpoint("/a")] #[serde(rename_all = "UPPERCASE")]
                struct X { x: u8 } },
                "camelCase",
            ),
            (
                parse_quote! { #[endpoint("/{x}")] struct X { #[serde(rename = "y")] x: u8 } },
                "of a pair",
            ),
            (
                parse_quote! { #[endpoint("/{x}")] struct X { #[header("Y")] x: u8 } },
                "the path takes",
            ),
            (
                parse_quote! { #[endpoint("/a")]
                struct X { #[header("Y")] #[serde(rename = "y")] x: u8 } },
                "of a pair",
            ),
            (
                parse_quote! { #[endpoint("/a")] struct X { #[serde(default)] x: u8 } },
                "of a pair",
            ),
        ];
        for (input, expected) in refused {
            let err = derive_api(&input, Method::Get).unwrap_err().to_string();
            assert!(err.contains(expected), "{err:?} lacks {expected:?}");
        }
    }
}

// These call the macros' insides directly, as ordinary functions, to check
// the compile errors a mistaken endpoint gets.
#[cfg(test)]
mod schema_tests {
    use super::*;
    use syn::parse_quote;

    fn select_error(input: DeriveInput) -> String {
        select_impl(&input)
            .err()
            .expect("this endpoint should be refused")
            .to_string()
    }

    fn insert_error(input: DeriveInput) -> String {
        insert_impl(&input)
            .err()
            .expect("this endpoint should be refused")
            .to_string()
    }

    fn change_error(input: DeriveInput, update: bool) -> String {
        change_impl(&input, update)
            .err()
            .expect("this endpoint should be refused")
            .to_string()
    }

    #[test]
    fn a_change_needs_keys_that_match_and_something_to_set() {
        let every = change_error(
            parse_quote! { #[table("users")] struct A { age: u8 } },
            true,
        );
        assert!(every.contains("changes every row"), "{every}");
        let every = change_error(parse_quote! { #[table("users")] struct A; }, false);
        assert!(every.contains("without a field or #[filter]"), "{every}");

        let key: DeriveInput = parse_quote! {
            #[table("users")]
            struct A { #[key] id: Option<i64>, age: u8 }
        };
        let field: DeriveInput = parse_quote! { #[table("users")] struct A { id: Option<i64> } };
        for (input, update) in [(key, true), (field, false)] {
            let message = change_error(input, update);
            assert!(message.contains("can't be an Option"), "{message}");
        }

        let only_keys: DeriveInput = parse_quote! {
            #[table("users")]
            #[dynamic]
            struct A { #[key] id: i64 }
        };
        let message = change_error(only_keys, true);
        assert!(message.contains("SQLite refuses"), "{message}");
    }

    #[test]
    fn compiled_statements_refuse_what_varies_per_call() {
        let message = select_error(parse_quote! {
            #[table("users")]
            struct Search { #[like] name: String }
        });
        assert!(message.contains("#[like] needs #[dynamic]"), "{message}");

        let message = select_error(parse_quote! {
            #[table("users")]
            struct ByIds { id: Vec<i64> }
        });
        assert!(message.contains("Vec field needs #[dynamic]"), "{message}");

        let message = select_error(parse_quote! {
            #[table("users")]
            struct ByAge { #[nocase] age: i64 }
        });
        assert!(
            message.contains("#[nocase] needs a text column"),
            "{message}"
        );

        let message = select_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            #[order_by("name")]
            struct Sorted { id: i64 }
        });
        assert!(message.contains("#[order_by] is for compiled"), "{message}");
    }

    #[test]
    fn a_correct_endpoint_is_accepted() {
        let ok: DeriveInput = parse_quote! {
            #[table("users")]
            #[dynamic]
            struct GetUser { id: i64 }
        };
        assert!(select_impl(&ok).is_ok());
    }

    #[test]
    fn unknown_tables_and_columns_are_refused() {
        let message = select_error(parse_quote! {
            #[table("user")]
            #[dynamic]
            struct GetUser { id: i64 }
        });
        assert!(message.contains("no table `user`"), "{message}");
        assert!(message.contains("users"), "{message}");

        let message = select_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            struct GetUser { nickname: String }
        });
        assert!(
            message.contains("`users` has no column `nickname`"),
            "{message}"
        );
        assert!(message.contains("id, name, age, email"), "{message}");

        let message = select_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            #[columns("users.id", "roles.title")]
            struct GetUser { id: i64 }
        });
        assert!(
            message.contains("`roles` has no column `title`"),
            "{message}"
        );
    }

    #[test]
    fn a_field_must_be_able_to_hold_its_column() {
        let message = select_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            struct GetUser { id: String }
        });
        assert!(
            message.contains("`String` can't hold users.id"),
            "{message}"
        );

        let message = select_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            struct ByName { name: Vec<i64> }
        });
        assert!(message.contains("`i64` can't hold users.name"), "{message}");

        let message = select_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            struct ByAge { #[like] age: String }
        });
        assert!(message.contains("can't hold users.age"), "{message}");
    }

    #[test]
    fn a_reference_is_checked_like_what_it_refers_to() {
        let message = select_error(parse_quote! {
            #[table("users")]
            struct ByIdText<'a> { id: Option<&'a str> }
        });
        assert!(message.contains("`str` can't hold users.id"), "{message}");
    }

    #[test]
    fn written_sql_takes_values_only_from_fields() {
        let refused: [DeriveInput; 4] = [
            parse_quote! { #[table("users")] #[filter("id = ?")] struct A; },
            parse_quote! { #[table("users")] #[filter("id = @id")] struct A; },
            parse_quote! { #[table("users")] #[order_by("age + $id")] struct A; },
            parse_quote! { #[table("users")] #[columns("id + ?1")] struct A; },
        ];
        for input in refused {
            let message = select_error(input);
            assert!(message.contains("write a value as `:field`"), "{message}");
        }
        let message = insert_error(parse_quote! {
            #[table("users")]
            #[on_conflict("id", "name = ?1")]
            struct Save { id: i64, name: String, age: u8, email: String }
        });
        assert!(message.contains("write a value as `:field`"), "{message}");
    }

    #[test]
    fn an_insert_names_each_column_once() {
        let message = insert_error(parse_quote! {
            #[table("users")]
            #[set("AGE", "1")]
            struct CreateUser { name: String, age: u8, email: String }
        });
        assert!(
            message.contains("`users.AGE` is given a value twice"),
            "{message}"
        );
    }

    #[test]
    fn an_insert_must_supply_every_required_column() {
        let message = insert_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            struct CreateUser { name: String }
        });
        // id is assigned by SQLite, so it isn't asked for
        assert!(
            message.contains("needs a value for age, email"),
            "{message}"
        );

        let ok: DeriveInput = parse_quote! {
            #[table("users")]
            #[dynamic]
            struct CreateUser { name: String, age: u8, email: String }
        };
        assert!(insert_impl(&ok).is_ok());
    }

    #[test]
    fn a_public_endpoint_cant_touch_private_columns() {
        let message = select_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            #[public]
            struct ByEmail { email: String }
        });
        assert!(message.contains("users.email is private"), "{message}");
        assert!(message.contains("filter on"), "{message}");

        // age has no visibility row at all, which also means private
        let message = select_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            #[public]
            #[columns("users.name", "users.age")]
            struct Names { id: i64 }
        });
        assert!(message.contains("users.age is private"), "{message}");
        assert!(message.contains("return"), "{message}");

        let message = select_error(parse_quote! {
            #[table("user_roles")]
            #[dynamic]
            #[public]
            struct Links { user_id: i64 }
        });
        assert!(
            message.contains("`user_roles` has no public columns"),
            "{message}"
        );

        // the same struct without #[public] is fine
        let trusted: DeriveInput = parse_quote! {
            #[table("users")]
            #[dynamic]
            struct ByEmail { email: String }
        };
        assert!(select_impl(&trusted).is_ok());
    }

    #[test]
    fn joins_come_from_the_foreign_keys() {
        let input: DeriveInput = parse_quote! {
            #[table("users")]
            #[dynamic]
            struct ByRole { #[column("roles.name")] role: String }
        };
        let code = select_impl(&input).unwrap().to_string();
        // users -> user_roles -> roles, though the struct names neither join
        assert_eq!(code.matches("inner_join").count(), 2, "{code}");

        let message = select_error(parse_quote! {
            #[table("users")]
            #[dynamic]
            struct Odd { #[column("column_visibility.visibility")] visibility: String }
        });
        assert!(
            message.contains("no foreign keys connect `users` to `column_visibility`"),
            "{message}"
        );
    }
}
