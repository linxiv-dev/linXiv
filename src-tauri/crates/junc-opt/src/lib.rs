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

// `attributes(...)` tells the compiler that `#[endpoint(...)]` and the field
// attributes belong to this derive, so it doesn't reject them as unknown.
#[proc_macro_derive(GET, attributes(endpoint, header, serde))]
pub fn derive_get(input: TokenStream) -> TokenStream {
    expand(input, |input| derive_api(input, "GET"))
}

#[proc_macro_derive(POST, attributes(endpoint, header, serde))]
pub fn derive_post(input: TokenStream) -> TokenStream {
    expand(input, |input| derive_api(input, "POST"))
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

#[proc_macro_derive(Op, attributes(op))]
pub fn derive_op(input: TokenStream) -> TokenStream {
    expand(input, op_impl)
}

// `FIELDS`: the names serde gives the fields. `paths()`: the same as a request
// lists them, with `field.name` for each name in a `#[nested]` field's type.
#[proc_macro_derive(Fields, attributes(nested, serde))]
pub fn derive_fields(input: TokenStream) -> TokenStream {
    expand(input, fields_impl)
}

#[proc_macro_derive(From, attributes(from))]
pub fn derive_from(input: TokenStream) -> TokenStream {
    expand(input, from_impl)
}

#[proc_macro_derive(
    Select,
    attributes(
        schema, table, dynamic, public, join, columns, row, column, like, nocase, not, order_by,
        group_by, filter, limit, offset, expr, from_sql, skip, with, first_of, bind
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
pub fn derive_insert(input: TokenStream) -> TokenStream {
    expand(input, insert_impl)
}

#[proc_macro_derive(
    FromRow,
    attributes(schema, table, column, expr, from_sql, skip, serde, bind)
)]
pub fn derive_from_row(input: TokenStream) -> TokenStream {
    expand(input, from_row_impl)
}

#[proc_macro_derive(
    Update,
    attributes(
        schema, table, dynamic, row, column, key, set, filter, or_ignore, first_of, bind
    )
)]
pub fn derive_update(input: TokenStream) -> TokenStream {
    expand(input, |input| change_impl(input, true))
}

#[proc_macro_derive(Delete, attributes(column, row, schema, table, filter, bind))]
pub fn derive_delete(input: TokenStream) -> TokenStream {
    expand(input, |input| change_impl(input, false))
}

#[proc_macro_derive(DbFile, attributes(schema, attach, vacuum_into))]
pub fn derive_db_file(input: TokenStream) -> TokenStream {
    expand(input, db_file_impl)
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
