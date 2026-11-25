use quote::quote;
use syn::{DeriveInput, Type, parse::Result};

use crate::attrs::{
    column_name, has_attr, is_vec, named_fields, refuse_attr, string_list_attr, table_name,
};
use crate::op::fields_are_row;
use crate::row::from_row_impl;
use crate::schema::{Affinity, ColumnRef, JoinPlan, Schema, quote_ident};
use crate::sql::{
    Written, conditions, filters_column, join_sql, limits, predicates, written_joins,
};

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

pub(crate) fn select_compiled(
    input: &DeriveInput,
    schema: &Schema,
) -> Result<proc_macro2::TokenStream> {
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
pub(crate) struct Term {
    pub(crate) sql: Written,
    /// the column, unless it is an expression
    pub(crate) column: Option<ColumnRef>,
}

// The constant strings `parts`, joined while compiling.
pub(crate) fn joined(parts: &[proc_macro2::TokenStream]) -> proc_macro2::TokenStream {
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
pub(crate) fn spliced(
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
pub(crate) fn name_list(names: &[String]) -> String {
    names.iter().map(|name| format!("{name}\n")).collect()
}

// `impl DbStatement` with the SQL `text`, once SQLite has accepted `sql`
// against the schema.
pub(crate) fn compiled(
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
