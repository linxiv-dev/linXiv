//! Derives that describe an API endpoint once and get both sides from it:
//!
//! - `GET` / `POST`: how the endpoint travels over HTTP.
//! - `Op`: the server side: what runs it, and the names it is served under.
//! - `Select` / `Insert`: the database statement it runs, checked against the
//!   schema (and its public/private columns) while compiling.
//! - `From`: one struct from another, field by field.
//! - `DbFile`: `ATTACH` (and `DETACH`) or `VACUUM INTO` of a database the schema has.
//! - `#[internal]`: fields the code sets, that no caller gives.

extern crate proc_macro;

// `derive Ok|Err { struct } "part" ...;`: what the derive makes of the struct has each part
#[cfg(test)]
macro_rules! cases {
    ($($derive:ident $outcome:ident { $($input:tt)* } $($part:literal)*;)*) => {$({
        let input: syn::DeriveInput = syn::parse_quote! { $($input)* };
        let out = $derive(&input).map(|t| t.to_string()).map_err(|e| e.to_string());
        let $outcome(text) = out else { panic!("{out:?}") };
        $(assert!(text.contains($part), "{text} lacks {:?}", $part);)*
    })*};
}

mod attrs;
mod compiled;
mod endpoint;
mod op;
mod row;
mod schema;
mod sql;

use proc_macro::TokenStream;
use syn::{Data, DeriveInput, parse::Result, parse_macro_input, parse_quote};

use attrs::{fields_impl, from_impl};
use endpoint::derive_api;
use op::op_impl;
use row::from_row_impl;
use sql::{change_impl, db_file_impl, insert_impl, select_impl};

// The compile errors that keep a row's bound values (its `BOUND`, `?1`..) out of another
// statement's params. Doctests only.
/// The setup every block below shares compiles, and so do its statements with a row
/// that binds nothing; each block differs from these by one thing.
///
/// ```
/// # use junc_opt::{FromRow, Insert, Select, Update};
/// # trait DbStatement {
/// #     const SQL: &'static str;
/// #     type Row;
/// #     fn params(&self) -> Vec<Box<dyn rusqlite::ToSql + '_>>;
/// # }
/// # trait DbCommand { type Row; fn statement(&self) -> (String, sea_query::Values); }
/// # trait DbSelect { fn select(&self, only: Option<&[String]>) -> (String, sea_query::Values); }
/// # #[derive(FromRow)]
/// # #[schema("tests/schema_dir")]
/// # #[table("owners")]
/// # #[bind(least = 2)]
/// # struct Busy { #[expr("item_count >= :least")] busy: bool }
/// #[derive(FromRow)]
/// #[schema("tests/schema_dir")]
/// #[table("owners")]
/// struct Plain { name: String }
/// #[derive(Update)]
/// #[schema("tests/schema_dir")]
/// #[table("owners")]
/// #[row(Plain)]
/// struct Rename { #[key] id: i64, name: String }
/// #[derive(Select)]
/// #[schema("tests/schema_dir")]
/// #[table("owners")]
/// #[row(Plain)]
/// struct Owners { name: String }
/// #[derive(Select)]
/// #[schema("tests/schema_dir")]
/// #[table("owners")]
/// #[dynamic]
/// #[row(Plain)]
/// struct Found { name: Option<String> }
/// assert_eq!(Busy::BOUND.len(), 1);
/// ```
///
/// A RETURNING `#[row]` that binds:
///
/// ```compile_fail
/// # use junc_opt::{FromRow, Insert, Select, Update};
/// # trait DbStatement {
/// #     const SQL: &'static str;
/// #     type Row;
/// #     fn params(&self) -> Vec<Box<dyn rusqlite::ToSql + '_>>;
/// # }
/// # trait DbCommand { type Row; fn statement(&self) -> (String, sea_query::Values); }
/// # trait DbSelect { fn select(&self, only: Option<&[String]>) -> (String, sea_query::Values); }
/// # #[derive(FromRow)]
/// # #[schema("tests/schema_dir")]
/// # #[table("owners")]
/// # #[bind(least = 2)]
/// # struct Busy { #[expr("item_count >= :least")] busy: bool }
/// #[derive(Update)]
/// #[schema("tests/schema_dir")]
/// #[table("owners")]
/// #[row(Busy)]
/// struct Rename { #[key] id: i64, name: String }
/// ```
///
/// A compiled `#[row]` that binds:
///
/// ```compile_fail
/// # use junc_opt::{FromRow, Insert, Select, Update};
/// # trait DbStatement {
/// #     const SQL: &'static str;
/// #     type Row;
/// #     fn params(&self) -> Vec<Box<dyn rusqlite::ToSql + '_>>;
/// # }
/// # trait DbCommand { type Row; fn statement(&self) -> (String, sea_query::Values); }
/// # trait DbSelect { fn select(&self, only: Option<&[String]>) -> (String, sea_query::Values); }
/// # #[derive(FromRow)]
/// # #[schema("tests/schema_dir")]
/// # #[table("owners")]
/// # #[bind(least = 2)]
/// # struct Busy { #[expr("item_count >= :least")] busy: bool }
/// #[derive(Select)]
/// #[schema("tests/schema_dir")]
/// #[table("owners")]
/// #[row(Busy)]
/// struct Owners { name: String }
/// ```
///
/// A dynamic `#[row]` that binds:
///
/// ```compile_fail
/// # use junc_opt::{FromRow, Insert, Select, Update};
/// # trait DbStatement {
/// #     const SQL: &'static str;
/// #     type Row;
/// #     fn params(&self) -> Vec<Box<dyn rusqlite::ToSql + '_>>;
/// # }
/// # trait DbCommand { type Row; fn statement(&self) -> (String, sea_query::Values); }
/// # trait DbSelect { fn select(&self, only: Option<&[String]>) -> (String, sea_query::Values); }
/// # #[derive(FromRow)]
/// # #[schema("tests/schema_dir")]
/// # #[table("owners")]
/// # #[bind(least = 2)]
/// # struct Busy { #[expr("item_count >= :least")] busy: bool }
/// #[derive(Select)]
/// #[schema("tests/schema_dir")]
/// #[table("owners")]
/// #[dynamic]
/// #[row(Busy)]
/// struct Owners { name: Option<String> }
/// ```
#[cfg(doctest)]
#[allow(dead_code)]
struct BindGuards;

// `attributes(...)` tells the compiler that `#[endpoint(...)]` and the field
// attributes belong to this derive, so it doesn't reject them as unknown.
//
// Each derive is `expand` with the fn above that expands it: its output, or the
// compile error instead of it.
fn expand(
    input: TokenStream,
    derive: fn(&DeriveInput) -> Result<proc_macro2::TokenStream>,
) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive(&input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

macro_rules! derives {
    ($($(#[$meta:meta])* $name:ident => $imp:expr;)*) => {$(
        $(#[$meta])*
        pub fn $name(input: TokenStream) -> TokenStream {
            expand(input, $imp)
        }
    )*};
}

derives! {
    #[proc_macro_derive(GET, attributes(endpoint, header, serde))]
    derive_get => |input| derive_api(input, "GET");
    #[proc_macro_derive(POST, attributes(endpoint, header, serde))]
    derive_post => |input| derive_api(input, "POST");
    #[proc_macro_derive(Op, attributes(op))]
    derive_op => op_impl;
    // `FIELDS`: the names serde gives the fields. `paths()`: the same as a request
    // lists them, with `field.name` for each name in a `#[nested]` field's type.
    #[proc_macro_derive(Fields, attributes(nested, serde))]
    derive_fields => fields_impl;
    #[proc_macro_derive(From, attributes(from))]
    derive_from => from_impl;
    #[proc_macro_derive(
        Select,
        attributes(
            schema, table, dynamic, public, join, columns, row, column, like, nocase, not, order_by,
            group_by, filter, limit, offset, expr, from_sql, skip, with, first_of, bind
        )
    )]
    derive_select => select_impl;
    #[proc_macro_derive(
        Insert,
        attributes(
            schema,
            table,
            dynamic,
            row,
            column,
            skip,
            set,
            from,
            join,
            filter,
            or_ignore,
            on_conflict,
            bind
        )
    )]
    derive_insert => insert_impl;
    #[proc_macro_derive(
        FromRow,
        attributes(schema, table, column, expr, from_sql, skip, serde, bind)
    )]
    derive_from_row => from_row_impl;
    #[proc_macro_derive(
        Update,
        attributes(
            schema, table, dynamic, row, column, key, set, filter, or_ignore, first_of, bind
        )
    )]
    derive_update => |input| change_impl(input, true);
    #[proc_macro_derive(Delete, attributes(column, row, schema, table, filter, bind))]
    derive_delete => |input| change_impl(input, false);
    #[proc_macro_derive(DbFile, attributes(schema, attach, vacuum_into))]
    derive_db_file => db_file_impl;
}

// Above the derives: each field marked `#[internal]` is set by the code, not by a
// caller, so clap and serde skip it (`#[arg(skip)] #[serde(skip)]`).
#[proc_macro_attribute]
pub fn internal(_: TokenStream, item: TokenStream) -> TokenStream {
    let mut input = parse_macro_input!(item as DeriveInput);
    if let Data::Struct(s) = &mut input.data {
        for field in s.fields.iter_mut() {
            let marked = field
                .attrs
                .iter()
                .position(|a| a.path().is_ident("internal"));
            if let Some(at) = marked {
                field.attrs.remove(at);
                field.attrs.push(parse_quote!(#[arg(skip)]));
                field.attrs.push(parse_quote!(#[serde(skip)]));
            }
        }
    }
    quote::quote!(#input).into()
}
