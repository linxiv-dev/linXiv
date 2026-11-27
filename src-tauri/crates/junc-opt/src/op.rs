use quote::quote;
use syn::{DeriveInput, Field, LitStr, Token, parse::Result, punctuated::Punctuated};

use crate::attrs::{
    attrs_named, flattened, has_attr, meta_text, named_fields, serde_metas, wire_name,
};
use crate::endpoint::Endpoint;

// ---------------------------------------------------------------------------
// Operation side: `#[derive(Op)]` with `#[op(METHOD "/path", key = value, ...)]`.
//
// The derive reads the declaration and hands it, checked and with its names
// derived, to a `register_op!` macro the using crate has in scope. That macro
// decides what an operation becomes, so this crate names none of it.
//
// Keys: `run`, `remote = Ident` (default `Closed`), `mutates = expr` (an opt-out
// from what the macro derives from the method), `noun = ident`, `verb = ident`,
// `reply = Name { key }`, the flag `named` (noun and verb from the struct's name, see
// below), and three repeatable back-compat aliases:
// `alias(word, ...)`, a CLI path of one or more words, `alias("/path")` or
// `alias(METHOD "/path")`, a route with the op's own path params, and
// `alias(mcp = name)`, an MCP tool name. `alias(mcp = name, without(field, ...))` is one that lacks
// those fields; their JSON keys are handed on with it.
// Fields: `{name}` / `{name..}` (one or more segments) bind path params;
// the rest come from the query string on GET, the body otherwise; ANY (any method)
// has no rest. The types of `#[serde(flatten)]` or `#[ts(flatten)]` fields are handed on too, as `flattened`.
//
// `run` is a path to a function, or any other expression over the params `p` and
// `conn`, or `host` (if it names that, or no `conn`). It is handed on as a closure,
// `conn |conn, p| expr` or `host |host, p| expr`, for the macro to type.
//
// Without `run`, the struct is a statement too (it has a #[table]) and that is
// what runs. `run` is then handed on as `every` (a Select whose fields are the
// row: no #[row] or #[columns], and no params), `rows` (a GET), `row(noun, param)`
// (a GET ending in `{param}`, or a change by its last one) or `row` (a change
// without params). A change has a #[row], its reply, or runs as `done { reply }`.
// `reply` names the object that `every` or `rows` come in. `check`, an expression over `conn` and `p`, comes
// first: `check |conn, p| { expr } row(noun, param)`. `missing`, an expression over `p`, is the error
// when there is no row or nothing changed: `row |p| { expr }`, `done { reply } |p| { expr }`.
// `resolve`, an expression over `conn` and `p` that is a `Result`, comes before a `run = path`,
// which takes `conn` and its value instead of `p`; `reply = Name { .., key }` then wraps what
// `run` returns as `key`: `resolve |conn, p| { expr } fn path => |key| Name { .., key }`.
// ---------------------------------------------------------------------------

pub(crate) enum OpArg {
    Key(syn::Ident, syn::Expr),
    Flag(syn::Ident),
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
        if input.is_empty() || input.peek(Token![,]) {
            return Ok(OpArg::Flag(key));
        }
        input.parse::<Token![=]>()?;
        Ok(OpArg::Key(key, input.parse()?))
    }
}

pub(crate) fn op_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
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
    let (mut mutates, mut check, mut missing, mut resolve) = (None, None, None, None);
    let (mut aliases, mut route_aliases, mut mcp_aliases) = (Vec::new(), Vec::new(), Vec::new());
    let mut named = false;
    for arg in &endpoint.args {
        match arg {
            OpArg::Flag(flag) if flag == "named" && !named => named = true,
            OpArg::Flag(flag) => return Err(syn::Error::new_spanned(flag, "unknown #[op] flag")),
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
                if fields_from(alias_method) != fields_from(&method) {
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
                    "check" => &mut check,
                    "missing" => &mut missing,
                    "reply" => &mut reply,
                    "resolve" => &mut resolve,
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
    let (name_noun, name_verb) = name_words(name);
    let noun = match noun {
        Some(n) => cli_word(&ident_of(n)?),
        None if named => name_noun,
        None => derived_noun(&path).ok_or_else(|| {
            syn::Error::new_spanned(&endpoint.path, "can't derive a noun; add `noun =`")
        })?,
    };
    let verb = match verb {
        Some(v) => cli_word(&ident_of(v)?),
        None if named && !name_verb.is_empty() => name_verb,
        None => derived_verb(&method.to_string(), &path).ok_or_else(|| {
            syn::Error::new_spanned(&method, "no verb derives from this method; add `verb =`")
        })?,
    };
    let remote = match remote {
        Some(r) => ident_of(r)?,
        None => syn::Ident::new("Closed", proc_macro2::Span::call_site()),
    };
    let mcp = mcp_name(&noun, &verb);
    let is_row = fields_are_row(input);
    if let (Some(given), Some(_)) = (check.or(missing), run) {
        let why = "`check` and `missing` are for an op without `run`";
        return Err(syn::Error::new_spanned(given, why));
    }
    let missing = missing.map(|m| quote! { |p| { #m } });
    let run = match (resolve, run) {
        (Some(given), Some(syn::Expr::Path(path))) => {
            let wrap = match reply.take() {
                None => quote! {},
                Some(syn::Expr::Struct(s))
                    if s.fields.last().is_some_and(|f| f.colon_token.is_none()) =>
                {
                    let key = &s.fields.last().unwrap().member;
                    quote! { => |#key| #s }
                }
                Some(other) => {
                    let why = "expected `Name { field: value, .., key }`, `key` taking what `run` returns";
                    return Err(syn::Error::new_spanned(other, why));
                }
            };
            quote! { resolve |conn, p| { #given } fn #path #wrap }
        }
        (Some(given), _) => {
            let why = "`resolve` is for `run = path`, which then takes its value instead of `p`";
            return Err(syn::Error::new_spanned(given, why));
        }
        (None, run) => match run {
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
                    (true, Some(param)) if ends && missing.is_none() => {
                        quote! { row(#noun, #param) }
                    }
                    (true, _) if missing.is_none() => quote! { rows },
                    (false, _) if !has_attr(&input.attrs, "row") => match reply.take() {
                        Some(reply) => quote! { done { #reply } #missing },
                        None => {
                            let why =
                                "a change needs `run =`, `reply =`, or a #[row] to reply with";
                            return Err(syn::Error::new_spanned(&endpoint.path, why));
                        }
                    },
                    (_, Some(param)) if missing.is_none() => quote! { row(#noun, #param) },
                    _ => quote! { row #missing },
                }
            }
        },
    };
    let check = check.map(|c| quote! { check |conn, p| { #c } });
    let listed = ["every", "rows"].contains(&run.to_string().as_str());
    let reply = match reply {
        None => quote! {},
        Some(reply) if !listed => {
            let why = "`reply` is for a list (a GET without `run` that doesn't end in a param) \
                       or a change without #[row]";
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
    let from = fields_from(&method);
    if let ("none", Some(field)) = (from, body.first()) {
        let why = "an ANY op reads its request itself: its fields are its path params";
        return Err(syn::Error::new_spanned(field, why));
    }
    let from = syn::Ident::new(from, proc_macro2::Span::call_site());

    // The non-path fields are read into their own struct, keeping each
    // field's serde attrs, so a path param never has to come from it.
    let body_idents: Vec<_> = body.iter().map(|f| f.ident.as_ref().unwrap()).collect();
    let body_defs = body.iter().map(|f| {
        let serde = attrs_named(&f.attrs, "serde");
        let (ident, ty) = (&f.ident, &f.ty);
        quote! { #(#serde)* #ident: #ty }
    });

    let flat = |f: &&&Field| flattened(f, "serde") || flattened(f, "ts");
    let flattened = fields.iter().filter(flat).map(|f| &f.ty);

    let params = match is_row {
        true => quote! { none },
        false => quote! { own },
    };
    // a row's are about what it returns
    let container_serde = attrs_named(&input.attrs, "serde").filter(|_| !is_row);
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
                run: { #check #run },
                reply: { #reply },
                path_fields: [#(#path_idents),*],
                fields: #from Fields { #(#body_idents),* },
                flattened: [#(#flattened),*],
            }
        };
    })
}

// Where an op's fields that aren't path params come from.
fn fields_from(method: &syn::Ident) -> &'static str {
    match method.to_string().as_str() {
        "GET" => "query",
        "ANY" => "none",
        _ => "body",
    }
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
pub(crate) fn fields_are_row(input: &DeriveInput) -> bool {
    let runs_itself = |e: Endpoint| {
        let run = |arg: &OpArg| matches!(arg, OpArg::Key(key, _) if key == "run");
        e.method.is_some_and(|m| m == "GET") && !e.args.iter().any(run)
    };
    has_attr(&input.attrs, "table")
        && !["row", "columns"].iter().any(|a| has_attr(&input.attrs, a))
        && Endpoint::find(input, "op").is_ok_and(runs_itself)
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

// The struct's doc comment, lines joined by spaces.
fn doc_text(input: &DeriveInput) -> String {
    let lines = attrs_named(&input.attrs, "doc")
        .filter_map(|a| meta_text(&a.meta))
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty());
    lines.collect::<Vec<_>>().join(" ")
}

// The naming rule, written once:
//   noun = the first literal path segment (after a leading `api`), singular;
//   verb = GET on `{param}` -> get, other GET -> list, POST -> create,
//          PATCH -> update, DELETE -> delete, ANY -> call; other methods declare it;
//   `named` takes them from the struct's name instead: its first word, the rest;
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
        "ANY" => "call",
        _ => return None,
    };
    Some(verb.to_string())
}

// `MemberUpsertBody` -> ("member", "upsert-body"), `MCPCall` -> ("mcp", "call"); the
// name is a `cli_word` first. A word starts at a capital after a small letter, or at
// the last capital of a run before a small one.
fn name_words(ident: &syn::Ident) -> (String, String) {
    let chars: Vec<char> = cli_word(ident).chars().collect();
    let mut words = vec![String::new()];
    for (i, &c) in chars.iter().enumerate() {
        let after = |p: fn(&char) -> bool| i > 0 && p(&chars[i - 1]);
        let before_small = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
        let capital = c.is_uppercase()
            && (after(|p| p.is_lowercase() || p.is_ascii_digit())
                || after(|p| p.is_uppercase()) && before_small);
        if c == '-' || capital {
            words.push(String::new());
        }
        if c != '-' {
            words.last_mut().expect("one word").extend(c.to_lowercase());
        }
    }
    words.retain(|word| !word.is_empty());
    let first = words.remove(0);
    (first, words.join("-"))
}

fn singular(word: &str) -> String {
    if let Some(stem) = word.strip_suffix("ies") {
        return format!("{stem}y");
    }
    if word.ends_with("ss") || word.ends_with("us") {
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
        assert_eq!(
            derived_noun("/api/reading-status").as_deref(),
            Some("reading-status")
        );
        assert_eq!(derived_noun("/api/{id}"), None);
        assert_eq!(
            derived_verb("GET", "/api/tags/{label}").as_deref(),
            Some("get")
        );
        assert_eq!(derived_verb("GET", "/api/tags").as_deref(), Some("list"));
        assert_eq!(derived_verb("POST", "/api/tags").as_deref(), Some("create"));
        assert_eq!(derived_verb("ANY", "/mcp").as_deref(), Some("call"));
        assert_eq!(derived_verb("PUT", "/api/tags"), None);
        assert_eq!(mcp_name("tag-label", "list-all"), "tag_label_list_all");
        let words = |name: &str| {
            let span = proc_macro2::Span::call_site();
            let ident = match name.strip_prefix("r#") {
                Some(raw) => syn::Ident::new_raw(raw, span),
                None => syn::Ident::new(name, span),
            };
            name_words(&ident)
        };
        assert_eq!(
            words("MemberUpsertBody"),
            ("member".into(), "upsert-body".into())
        );
        // an uppercase run is one word; a raw ident names the word itself
        assert_eq!(words("MCPCall"), ("mcp".into(), "call".into()));
        assert_eq!(words("HTTPServerLog"), ("http".into(), "server-log".into()));
        assert_eq!(words("r#Match"), ("match".into(), String::new()));

        let out = op(parse_quote! {
            /// Add tags.
            #[op(POST "/api/papers/{source_id}/tags", noun = tag, verb = add,
                 run = f, alias(paper_tag, list_all), alias(tags), alias(a, b_c, d),
                 alias("/api/{source_id}/tags"), alias(PUT "/tags/{source_id..}"), mutates = false,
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
            "mutates : [false]",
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
        cases! {
            op_impl Ok { /// x
                #[op(GET "/a", run = g::f)] struct X {} } "run : { fn g :: f } , reply : { }";
            op_impl Ok { /// x
                #[op(GET "/a", run = Ok(R { b: f(conn, p.c)? }))] struct X { c: i64 } }
                "params : own , method";
            op_impl Ok { /// x
                #[op(GET "/a", run = f(conn, p.c))] struct X { c: i64 } }
                "run : { conn | conn , p | f (conn , p . c) }";
            op_impl Ok { /// x
                #[op(GET "/a", run = host.with(|conn| f(conn)))] struct X {} }
                "run : { host | host , p |";
            op_impl Ok { /// x
                #[op(GET "/a", run = f(p.c).await)] struct X { c: i64 } } "run : { host | host , p |";
            op_impl Ok { /// x
                #[op(GET "/a/{id}")] #[table("t")] #[row(R)] struct X { id: i64 } }
                r#"run : { row ("a" , id) }"#;
            op_impl Ok { /// x
                #[op(GET "/a", reply = R { b })] #[table("t")] #[row(S)] struct X { c: i64 } }
                "run : { rows } , reply : { R { b } }";
            op_impl Ok { /// x
                #[op(DELETE "/a/{id}")] #[table("t")] #[row(R)] struct X { id: i64 } }
                r#"run : { row ("a" , id) }"#;
            op_impl Ok { /// x
                #[op(POST "/a/{id}/b")] #[table("t")] #[row(R)] struct X { id: i64 } }
                r#"run : { row ("a" , id) }"#;
            op_impl Ok { /// x
                #[op(POST "/a", check = f(p))] #[table("t")] #[row(R)] struct X { id: i64 } }
                "run : { check | conn , p | { f (p) } row }";
            op_impl Ok { /// x
                #[op(POST "/a", reply = R { b: 1 })] #[table("t")] struct X { id: i64 } }
                "run : { done { R { b : 1 } } } , reply : { }";
            op_impl Ok { /// x
                #[op(POST "/a", reply = R { b: 1 }, missing = f(p))] #[table("t")]
                struct X { id: i64 } } "run : { done { R { b : 1 } } | p | { f (p) } }";
            op_impl Ok { /// x
                #[op(GET "/a/{id}/b", missing = f(p))] #[table("t")] #[row(R)]
                struct X { id: i64 } } "run : { row | p | { f (p) } }";
        }
    }

    #[test]
    fn mistaken_ops_are_refused() {
        cases! {
            op_impl Err { #[op(GET "/a", run = f)] struct X {} } "doc comment";
            op_impl Err { /// x
                #[op(GET "/a/{id}", run = f)] struct X {} } "`id` has no field";
            op_impl Err { /// x
                #[op(GET "/a/{x..}/{y..}", run = f)] struct X { x: String, y: String } }
                "bad path param";
            op_impl Err { /// x
                #[op(GET "/a?b=c", run = f)] struct X {} } "its fields";
            op_impl Err { /// x
                #[op(PUT "/a", run = f)] struct X {} } "verb =";
            op_impl Err { /// x
                #[op(GET "/a")] struct X {} } "run =";
            op_impl Err { /// x
                #[op(ANY "/a/{x}", verb = b, run = f)] struct X { x: String, y: i64 } }
                "its path params";
            op_impl Err { /// x
                #[op(GET "/a", run = f, check = g(p))] struct X {} } "without `run`";
            op_impl Err { /// x
                #[op(DELETE "/a/{id}")] #[table("t")] struct X { id: i64 } } "a #[row] to reply with";
            op_impl Err { /// x
                #[op(GET "/a", run = f, alias())] struct X {} } "alias(word, ...)";
            op_impl Err { /// x
                #[op(GET "/a", run = f, alias(cli = b))] struct X {} } "alias(mcp = name)";
            op_impl Err { /// x
                #[op(GET "/a", run = f, alias(mcp = b, without()))] struct X { x: String } }
                "without(field, ...)";
            op_impl Err { /// x
                #[op(GET "/a", run = f, alias(mcp = b, with(x)))] struct X { x: String } }
                "without(field, ...)";
            op_impl Err { /// x
                #[op(GET "/a", run = f, alias(mcp = b, without(y)))] struct X { x: String } }
                "no field `y`";
            op_impl Err { /// x
                #[op(GET "/a", run = f, alias(mcp = b, without(x)))]
                struct X { #[serde(flatten)] x: Y } } "can't follow";
            op_impl Err { /// x
                #[op(GET "/a", run = f, alias(mcp = b, without(x)))]
                #[serde(rename_all = "camelCase")] struct X { x: String } } "can't follow";
            op_impl Err { /// x
                #[op(GET "/a/{x}", run = f, alias("/b"))] struct X { x: String } } "own path params";
            op_impl Err { /// x
                #[op(GET "/a", run = f, alias("/b", noun = c))] struct X {} } "one path";
        }
    }
}
