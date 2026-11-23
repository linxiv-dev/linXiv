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
// HTTP side: derive the method, URL and body of a request.
//
// The struct needs `#[endpoint("/path")]`, and the crate using the derive
// must have an `ApiCommand` trait in scope.
// ---------------------------------------------------------------------------

// Which HTTP method a derive stands for. GET puts the fields in the URL,
// POST puts them in the body.
enum Method {
    Get,
    Post,
}

// `attributes(endpoint)` tells the compiler that `#[endpoint(...)]` belongs to
// this derive, so it doesn't reject it as an unknown attribute.
#[proc_macro_derive(GET, attributes(endpoint))]
pub fn derive_get(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive_api(input, Method::Get)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

#[proc_macro_derive(POST, attributes(endpoint))]
pub fn derive_post(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive_api(input, Method::Post)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

// Shared by both derives. Unlike an attribute macro, a derive can't change the
// struct it's attached to: whatever it returns is added *next to* the struct.
fn derive_api(input: DeriveInput, method: Method) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;

    // `#[endpoint("/users/{id}")]`, optionally with the method spelled out
    let endpoint = Endpoint::find(&input, "endpoint")?;
    if !endpoint.args.is_empty() {
        return Err(syn::Error::new_spanned(
            &endpoint.path,
            "#[endpoint] takes only METHOD \"/path\"",
        ));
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
    let fields = named_fields(&input)?;
    let path_fields = endpoint.bind(&fields)?;

    // `{name}` segments are filled from the field of the same name
    let path = endpoint.path.value();
    let url_args = path_fields.iter().map(|f| f.ident.as_ref().unwrap());
    let url_fmt = endpoint
        .params
        .iter()
        .fold(path.clone(), |p, (_, seg)| p.replace(seg, "{}"));
    let url = quote! { format!(#url_fmt, #(self.#url_args),*) };

    // One `key=value` pair per remaining field. A field written as `Vec<...>`
    // repeats its key once per element: `role=admin&role=editor`.
    let pairs = fields
        .iter()
        .filter(|f| !path_fields.iter().any(|p| p.ident == f.ident))
        .map(|field| {
            let ident = field.ident.as_ref().unwrap();
            if is_vec(&field.ty) {
                quote! {
                    for value in &self.#ident {
                        params.push(format!("{}={}", stringify!(#ident), value));
                    }
                }
            } else {
                quote! {
                    params.push(format!("{}={}", stringify!(#ident), self.#ident));
                }
            }
        });

    // `#( ... )*` repeats its contents once per field
    let params = quote! {
        {
            let mut params: Vec<String> = Vec::new();
            #(#pairs)*
            params.join("&")
        }
    };

    let body = match method {
        Method::Get => quote! {
            fn method(&self) -> &'static str { "GET" }
            fn url(&self) -> String {
                let params = #params;
                if params.is_empty() {
                    #url
                } else {
                    format!("{}?{}", #url, params)
                }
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
    Ok(quote! {
        impl ApiCommand for #name {
            #body
        }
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
        for seg in path.value().split('/') {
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
// Keys: `run = path` (required), `remote = Ident` (default `Closed`),
// `noun = ident`, `verb = ident`, `alias(word, ...)`: a back-compat CLI path,
// one or more words (repeatable).
// Fields: `{name}` / `{name..}` (one or more segments) bind path params;
// the rest come from the query string on GET, the body otherwise.
// ---------------------------------------------------------------------------

enum OpArg {
    Key(syn::Ident, syn::Expr),
    Alias(Vec<syn::Ident>),
}

impl syn::parse::Parse for OpArg {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let key: syn::Ident = input.parse()?;
        if key == "alias" {
            let inner;
            syn::parenthesized!(inner in input);
            let words = inner.parse_terminated(syn::Ident::parse, Token![,])?;
            if words.is_empty() {
                return Err(syn::Error::new_spanned(
                    key,
                    "an alias is a CLI path: `alias(word, ...)`",
                ));
            }
            return Ok(OpArg::Alias(words.into_iter().collect()));
        }
        input.parse::<Token![=]>()?;
        Ok(OpArg::Key(key, input.parse()?))
    }
}

#[proc_macro_derive(Op, attributes(op))]
pub fn derive_op(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    op_impl(&input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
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
    let doc = doc_text(input);
    if doc.is_empty() {
        return Err(syn::Error::new_spanned(
            name,
            "an op needs a doc comment: it is its description",
        ));
    }

    let (mut noun, mut verb, mut run, mut remote) = (None, None, None, None);
    let mut aliases = Vec::new();
    for arg in &endpoint.args {
        match arg {
            OpArg::Alias(words) => aliases.push(words.iter().map(cli_word).collect::<Vec<_>>()),
            OpArg::Key(key, value) => {
                let slot = match key.to_string().as_str() {
                    "noun" => &mut noun,
                    "verb" => &mut verb,
                    "run" => &mut run,
                    "remote" => &mut remote,
                    _ => return Err(syn::Error::new_spanned(key, "unknown #[op] key")),
                };
                if slot.replace(value).is_some() {
                    return Err(syn::Error::new_spanned(key, "given twice"));
                }
            }
        }
    }
    let run = run.ok_or_else(|| syn::Error::new_spanned(&endpoint.path, "missing `run = path`"))?;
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
    let mcp = mcp_name(&noun, &verb);
    let aliases = aliases.iter().map(|words| quote! { [#(#words),*] });

    // path params bind to fields by name; every other field comes from the
    // query string on GET, the JSON body otherwise
    let fields = named_fields(input)?;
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

    let container_serde = input.attrs.iter().filter(|a| a.path().is_ident("serde"));
    Ok(quote! {
        const _: () = {
            #[allow(dead_code)]
            #[derive(::serde::Deserialize)]
            #(#container_serde)*
            struct Fields { #(#body_defs),* }
            register_op! {
                ty: #name,
                method: #method,
                path: #path,
                noun: #noun,
                verb: #verb,
                mcp: #mcp,
                doc: #doc,
                remote: #remote,
                aliases: [#(#aliases),*],
                run: #run,
                path_fields: [#(#path_idents),*],
                fields: #from Fields { #(#body_idents),* },
            }
        };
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
// Database side: derive the sea-query statement an endpoint runs.
//
//   #[derive(Select)]  each field becomes `WHERE column = value`
//   #[derive(Insert)]  each field becomes a column in `INSERT INTO ... VALUES`
//
// Both need `#[table("name")]` on the struct. Select also understands:
//   #[columns("users.id", ...)]   on the struct: what to return
//   #[column("roles.name")]       on a field: what it filters
//   #[like]                       on a field: partial match
//   #[public]                     on the struct: callable by anyone
//   #[join("table", "left.column", "right.column")]
//                                 on the struct: a join written out by hand
//
// This is where the endpoint meets the schema. While compiling, the macros
// load the database schema (schema.sql next to Cargo.toml, or the file named
// by `#[schema("...")]`) into a throwaway SQLite database and ask it about
// every table and column the struct mentions. So:
//
//   - a table or column that doesn't exist is a compile error
//   - a field whose type can't hold the column's values is a compile error
//   - an Insert that leaves out a required column is a compile error
//   - joins are worked out from the foreign keys, not written by hand
//   - a #[public] endpoint that filters on or returns a private column is a
//     compile error (public columns are the schema's column_visibility rows)
//
// And each call fetches only what it asks for: the columns requested, and
// only the joins that a filter in use or a returned column needs.
//
// The generated code names columns with `sea_query::Alias`, so sea-query's
// own derive feature isn't needed. The crate using these derives must depend
// on `sea-query` and have the `DbCommand` trait (and for Select, `DbSelect`)
// in scope.
// ---------------------------------------------------------------------------
// TODO: Increase speed by implementing compiled lookup table

#[proc_macro_derive(Select, attributes(schema, table, public, join, columns, column, like))]
pub fn derive_select(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    select_impl(&input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

#[proc_macro_derive(Insert, attributes(schema, table))]
pub fn derive_insert(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    insert_impl(&input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

fn select_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let schema = Schema::load(input)?;
    let table_lit = table_name(input)?;
    let table = table_lit.value();
    let info = schema.table(&table, &table_lit)?;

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
                let name = LitStr::new(&format!("{table}.{}", column.name), table_lit.span());
                let column = schema.column(&table, &name)?;
                if schema.is_public(&column) {
                    list.push(column);
                }
            }
            if list.is_empty() {
                return Err(syn::Error::new_spanned(
                    &table_lit,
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
    let mut filters = Vec::new();
    for field in named_fields(input)? {
        let ident = field.ident.as_ref().unwrap();

        // `#[column("roles.name")]` says which column the field is compared
        // with. Without it, the column has the field's own name.
        let column_lit = match field.attrs.iter().find(|a| a.path().is_ident("column")) {
            Some(attr) => attr.parse_args()?,
            None => LitStr::new(&ident.to_string(), ident.span()),
        };
        let column = schema.column(&table, &column_lit)?;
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
            (
                None,
                quote! {
                    query.and_where(::sea_query::ExprTrait::eq(
                        ::sea_query::Expr::col(#expr),
                        self.#ident.clone(),
                    ));
                },
            )
        };
        filters.push(Filter {
            column,
            active,
            condition,
        });
    }

    // Joins written by hand with `#[join(...)]` are always applied, as given.
    let mut written = Vec::new();
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("join")) {
        let args = attr.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
        let args: Vec<&LitStr> = args.iter().collect();
        let [joined, left, right] = args[..] else {
            return Err(syn::Error::new_spanned(
                attr,
                "expected #[join(\"table\", \"left.column\", \"right.column\")]",
            ));
        };
        schema.table(&joined.value(), joined)?;
        let left = schema.column(&table, left)?.tokens();
        let right = schema.column(&table, right)?.tokens();
        written.push(quote! {
            query.inner_join(
                ::sea_query::Alias::new(#joined),
                ::sea_query::ExprTrait::equals(::sea_query::Expr::col(#left), #right),
            );
        });
    }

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
    let mark = |column: &ColumnRef| {
        let steps = plan.route(&column.table);
        quote! { #( needed[#steps] = true; )* }
    };

    let filter_code = filters.iter().map(|filter| {
        let (marks, condition) = (mark(&filter.column), &filter.condition);
        match &filter.active {
            Some(active) => quote! { if #active { #marks #condition } },
            None => quote! { #marks #condition },
        }
    });

    let default_columns = match &returned {
        Some(columns) => {
            let (exprs, marks): (Vec<_>, Vec<_>) =
                columns.iter().map(|c| (c.tokens(), mark(c))).unzip();
            quote! { #( query.column(#exprs); #marks )* }
        }
        None => quote! { query.column(::sea_query::Asterisk); },
    };

    // A #[public] endpoint drops any requested column that isn't public, so
    // it never fetches one, whatever the caller asks for.
    let allowed = if public_endpoint {
        let public: Vec<&str> = info
            .columns
            .iter()
            .filter(|c| schema.public.contains(&(table.clone(), c.name.clone())))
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
                query.inner_join(
                    ::sea_query::Alias::new(#joined),
                    ::sea_query::ExprTrait::equals(
                        ::sea_query::Expr::col((
                            ::sea_query::Alias::new(#joined),
                            ::sea_query::Alias::new(#column),
                        )),
                        (::sea_query::Alias::new(#parent), ::sea_query::Alias::new(#parent_column)),
                    ),
                );
            }
        }
    });
    // a row can match once per joined row, so ask for each result only once
    let distinct = if written.is_empty() {
        quote! { if needed.iter().any(|needed| *needed) { query.distinct(); } }
    } else {
        quote! { query.distinct(); }
    };
    let tracked = schema.tracked();

    Ok(quote! {
        #tracked

        impl DbSelect for #name {
            // `only` is what the caller asked for: columns of the main table.
            // Just those are fetched. With `None` the endpoint's usual
            // columns are.
            #[allow(unused_mut)]
            fn select(&self, only: Option<&[String]>) -> (String, ::sea_query::Values) {
                let mut query = ::sea_query::Query::select();
                // which of the possible joins this particular call needs
                let mut needed = [false; #steps];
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
                query.from(::sea_query::Alias::new(#table));
                #(#filter_code)*
                #(#join_code)*
                #(#written)*
                #distinct
                query.build(::sea_query::SqliteQueryBuilder)
            }
        }

        impl DbCommand for #name {
            fn statement(&self) -> (String, ::sea_query::Values) {
                DbSelect::select(self, None)
            }
        }
    })
}

fn insert_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let schema = Schema::load(input)?;
    let table_lit = table_name(input)?;
    let table = table_lit.value();
    let info = schema.table(&table, &table_lit)?;

    let mut idents = Vec::new();
    let mut columns = Vec::new();
    for field in named_fields(input)? {
        let ident = field.ident.as_ref().unwrap();
        let column = schema.column(&table, &LitStr::new(&ident.to_string(), ident.span()))?;
        column.check_type(&field.ty)?;
        columns.push(column.column);
        idents.push(ident);
    }

    // the database would refuse the row at run time; refuse it now instead
    let missing: Vec<&str> = info
        .columns
        .iter()
        .filter(|c| c.required && !columns.contains(&c.name))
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
    let tracked = schema.tracked();

    Ok(quote! {
        #tracked

        impl DbCommand for #name {
            fn statement(&self) -> (String, ::sea_query::Values) {
                let mut query = ::sea_query::Query::insert();
                query
                    .into_table(::sea_query::Alias::new(#table))
                    .columns([ #( ::sea_query::Alias::new(#columns) ),* ])
                    .values_panic([ #( self.#idents.clone().into() ),* ]);
                query.build(::sea_query::SqliteQueryBuilder)
            }
        }
    })
}

// ---- the schema, as the macros see it --------------------------------------

struct Schema {
    path: String,
    tables: std::collections::BTreeMap<String, TableInfo>,
    /// (table, column) pairs the schema's column_visibility rows mark public
    public: std::collections::BTreeSet<(String, String)>,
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
            Affinity::Numeric => kind != Affinity::Text,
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
    let Type::Path(path) = ty else { return None };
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

        let file = match input.attrs.iter().find(|a| a.path().is_ident("schema")) {
            Some(attr) => attr.parse_args::<LitStr>()?.value(),
            None => "schema.sql".to_string(),
        };
        let root = std::env::var("CARGO_MANIFEST_DIR")
            .map_err(|_| fail("CARGO_MANIFEST_DIR is not set".to_string()))?;
        let path = std::path::Path::new(&root).join(file);
        let shown = path.display().to_string();

        let sql = std::fs::read_to_string(&path)
            .map_err(|e| fail(format!("can't read the schema at {shown}: {e}")))?;
        let bad = |e: rusqlite::Error| fail(format!("the schema at {shown} didn't load: {e}"));
        let db = rusqlite::Connection::open_in_memory().map_err(bad)?;
        db.execute_batch(&sql).map_err(bad)?;

        let names: Vec<String> = db
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .and_then(|mut s| s.query_map([], |row| row.get(0))?.collect())
            .map_err(bad)?;

        let mut tables = std::collections::BTreeMap::new();
        for name in names {
            // (name, declared type, not null, has a default, position in the primary key)
            let rows: Vec<(String, String, bool, bool, i64)> = db
                .prepare("SELECT name, type, \"notnull\", dflt_value IS NOT NULL, pk FROM pragma_table_info(?1)")
                .and_then(|mut s| {
                    s.query_map([&name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                        .collect()
                })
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

            // (column here, table referred to, column there or NULL for its primary key)
            let keys: Vec<(String, String, Option<String>)> = db
                .prepare("SELECT \"from\", \"table\", \"to\" FROM pragma_foreign_key_list(?1)")
                .and_then(|mut s| {
                    s.query_map([&name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect()
                })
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

            tables.insert(
                name,
                TableInfo {
                    columns,
                    foreign_keys,
                },
            );
        }
        // Visibility is part of the schema: the rows the schema file puts in
        // column_visibility. A column with no `public` row is private.
        let public = if tables.contains_key("column_visibility") {
            db.prepare(
                "SELECT table_name, column_name FROM column_visibility WHERE visibility = 'public'",
            )
            .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .map_err(bad)?
        } else {
            Default::default()
        };

        Ok(Schema {
            path: shown,
            tables,
            public,
        })
    }

    fn is_public(&self, column: &ColumnRef) -> bool {
        self.public
            .contains(&(column.table.clone(), column.column.clone()))
    }

    // Makes cargo recompile the endpoint when the schema file changes.
    fn tracked(&self) -> proc_macro2::TokenStream {
        let path = &self.path;
        quote! { const _: &[u8] = include_bytes!(#path); }
    }

    fn table(&self, name: &str, at: &LitStr) -> Result<&TableInfo> {
        self.tables.get(name).ok_or_else(|| {
            let known: Vec<&str> = self.tables.keys().map(String::as_str).collect();
            syn::Error::new_spanned(
                at,
                format!(
                    "the schema has no table `{name}` (it has: {})",
                    known.join(", ")
                ),
            )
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
            .find(|c| c.name == column)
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
            table: table.to_string(),
            column: column.to_string(),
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
            for (name, info) in &self.tables {
                for key in &info.foreign_keys {
                    // `name.from` refers to `key.table.to`; walk it both ways
                    let (next, column, parent_column) = if name == current {
                        (key.table.as_str(), &key.to, &key.from)
                    } else if key.table == current {
                        (name.as_str(), &key.from, &key.to)
                    } else {
                        continue;
                    };
                    if self.tables.contains_key(next) && !reached.contains_key(next) {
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
    match ty {
        Type::Path(p) => p.path.segments.last().is_some_and(|s| s.ident == "Vec"),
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
                 run = f, alias(paper_tag, list_all), alias(tags), alias(a, b_c, d))]
            struct AddTags { source_id: String, tags: Vec<String> }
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
            "remote : Closed",
            "path_fields : [source_id]",
            "fields : body Fields { tags }",
        ] {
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
                #[op(GET "/a", run = f, alias())] struct X {} },
                "alias(word, ...)",
            ),
        ];
        for (input, expected) in refused {
            let err = op(input).unwrap_err();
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

    #[test]
    fn a_correct_endpoint_is_accepted() {
        let ok: DeriveInput = parse_quote! {
            #[table("users")]
            struct GetUser { id: i64 }
        };
        assert!(select_impl(&ok).is_ok());
    }

    #[test]
    fn unknown_tables_and_columns_are_refused() {
        let message = select_error(parse_quote! {
            #[table("user")]
            struct GetUser { id: i64 }
        });
        assert!(message.contains("no table `user`"), "{message}");
        assert!(message.contains("users"), "{message}");

        let message = select_error(parse_quote! {
            #[table("users")]
            struct GetUser { nickname: String }
        });
        assert!(
            message.contains("`users` has no column `nickname`"),
            "{message}"
        );
        assert!(message.contains("id, name, age, email"), "{message}");

        let message = select_error(parse_quote! {
            #[table("users")]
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
            struct GetUser { id: String }
        });
        assert!(
            message.contains("`String` can't hold users.id"),
            "{message}"
        );

        let message = select_error(parse_quote! {
            #[table("users")]
            struct ByName { name: Vec<i64> }
        });
        assert!(message.contains("`i64` can't hold users.name"), "{message}");

        let message = select_error(parse_quote! {
            #[table("users")]
            struct ByAge { #[like] age: String }
        });
        assert!(message.contains("can't hold users.age"), "{message}");
    }

    #[test]
    fn an_insert_must_supply_every_required_column() {
        let message = insert_error(parse_quote! {
            #[table("users")]
            struct CreateUser { name: String }
        });
        // id is assigned by SQLite, so it isn't asked for
        assert!(
            message.contains("needs a value for age, email"),
            "{message}"
        );

        let ok: DeriveInput = parse_quote! {
            #[table("users")]
            struct CreateUser { name: String, age: u8, email: String }
        };
        assert!(insert_impl(&ok).is_ok());
    }

    #[test]
    fn a_public_endpoint_cant_touch_private_columns() {
        let message = select_error(parse_quote! {
            #[table("users")]
            #[public]
            struct ByEmail { email: String }
        });
        assert!(message.contains("users.email is private"), "{message}");
        assert!(message.contains("filter on"), "{message}");

        // age has no visibility row at all, which also means private
        let message = select_error(parse_quote! {
            #[table("users")]
            #[public]
            #[columns("users.name", "users.age")]
            struct Names { id: i64 }
        });
        assert!(message.contains("users.age is private"), "{message}");
        assert!(message.contains("return"), "{message}");

        let message = select_error(parse_quote! {
            #[table("user_roles")]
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
            struct ByEmail { email: String }
        };
        assert!(select_impl(&trusted).is_ok());
    }

    #[test]
    fn joins_come_from_the_foreign_keys() {
        let input: DeriveInput = parse_quote! {
            #[table("users")]
            struct ByRole { #[column("roles.name")] role: String }
        };
        let code = select_impl(&input).unwrap().to_string();
        // users -> user_roles -> roles, though the struct names neither join
        assert_eq!(code.matches("inner_join").count(), 2, "{code}");

        let message = select_error(parse_quote! {
            #[table("users")]
            struct Odd { #[column("column_visibility.visibility")] visibility: String }
        });
        assert!(
            message.contains("no foreign keys connect `users` to `column_visibility`"),
            "{message}"
        );
    }
}
