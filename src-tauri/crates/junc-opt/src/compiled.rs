use quote::quote;
use syn::{DeriveInput, Type, parse::Result};

use crate::attrs::{
    bound, column_name, find_attr, has_attr, is_optional_vec, is_vec, named_fields, refuse_attr,
    sql_fields, string_list_attr, table_name,
};
use crate::op::fields_are_row;
use crate::row::from_row_impl;
use crate::schema::{Affinity, ColumnRef, JoinPlan, Schema, quote_ident};
use crate::sql::{
    Written, conditions, equals, filters_column, join_sql, limits, mark, named_sql, predicates,
    written_joins,
};

// ---- compiled statements ---------------------------------------------------
//
// Without `#[dynamic]`, the statements write their SQL once, while
// compiling: a `const SQL` with numbered `?N` placeholders, one per field in
// order, and `params()` handing over the fields. `Row` is the type `#[row(T)]`
// names; no value has it without one. SQLite itself checks the whole statement
// against the schema before the code compiles. The crate using them needs a
// `DbStatement` trait with that shape in scope. A list is bound as what the trait's
// `list(&[T])` gives, which must be a JSON list; what it is compared with must be
// one of its values.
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
// `#[with("name", "SELECT ...")]`, any number of times, is a table of that name
// for this statement and the later ones (a materialized CTE).
// `#[bind(name = expr)]`, on any compiled statement, binds `:name` to `expr` each
// time it runs: a value no field holds and no caller gives.

pub(crate) fn select_compiled(
    input: &DeriveInput,
    schema: &Schema,
) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let table_lit = table_name(input)?;
    let table = schema.table(&table_lit.value(), &table_lit)?.name.clone();
    let fixed = "needs #[dynamic]: a compiled statement's text can't change per call";
    refuse_attr(&input.attrs, &["public"], fixed)?;

    let is_row = fields_are_row(input);
    let mut fields = match is_row {
        true => Vec::new(),
        false => sql_fields(input)?,
    };
    fields.retain(|f| !has_attr(&f.attrs, "skip"));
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
    let withs = named_sql(input, "with", &fields)?;
    let (mut filters, mut wheres, mut idents) = (Vec::new(), Vec::new(), Vec::new());
    for (index, field) in fields.iter().enumerate() {
        idents.push(field.ident.as_ref().unwrap());
        refuse_attr(&field.attrs, &["like", "table", "order_by"], fixed)?;
        let terms = returned.iter().chain(&order).chain(&group);
        let terms = terms.map(|term| &term.0);
        let written = withs.iter().map(|(_, sql)| sql).chain(terms);
        if !filters_column(&fields, index, predicates.iter().chain(written))? {
            continue;
        }
        if is_optional_vec(&field.ty) {
            let why = "a list to filter by can't be an Option";
            return Err(syn::Error::new_spanned(field, why));
        }
        if is_vec(&field.ty) || has_attr(&field.attrs, "first_of") {
            refuse_attr(&field.attrs, &["nocase", "not"], "doesn't go with a list")?;
        }
        let column = schema.column(&table, &column_name(field)?)?;
        let equals = equals(schema, &column, field, &mark(index))?;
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
        let collate = if nocase { " COLLATE NOCASE" } else { "" };
        let compared = match has_attr(&field.attrs, "not") {
            true => format!("{} IS NOT {}", column.sql(), mark(index)),
            false => equals,
        };
        wheres.push(compared + collate);
        filters.push(column);
    }
    wheres.extend(conditions(&predicates, mark));

    let by_hand = written_joins(input, schema, &table)?;
    let mentioned: Vec<&ColumnRef> = (returned.iter().chain(&order).chain(&group))
        .filter_map(|term| term.1.as_ref())
        .chain(&filters)
        .collect();
    let plan = match by_hand.is_empty() {
        true => schema.join_plan(&table, &mentioned)?,
        false => JoinPlan::default(),
    };
    let inner: std::collections::BTreeSet<usize> =
        filters.iter().flat_map(|c| plan.route(&c.table)).collect();

    let mut sql = String::new();
    for (name, with) in &withs {
        sql += if sql.is_empty() { "WITH " } else { ", " };
        let (name, with) = (quote_ident(name), with.sql(mark));
        sql += &format!("{name} AS MATERIALIZED ({with}) ");
    }
    sql.push_str("SELECT ");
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
            .map(|term| match &term.1 {
                Some(c) if c.table != table => {
                    format!("{} AS {}", c.sql(), quote_ident(&c.to_string()))
                }
                _ => term.0.sql(mark),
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
            let terms: Vec<String> = terms.iter().map(|term| term.0.sql(mark)).collect();
            sql.push_str(&format!(" {word} BY {}", terms.join(", ")));
        }
    }
    if let Some(attr) = find_attr(&input.attrs, "limit") {
        let most: syn::LitInt = attr.parse_args()?;
        sql.push_str(&format!(" LIMIT {}", most.base10_digits()));
    }
    for (word, index) in limits(&fields) {
        sql.push_str(&format!(" {word} {}", mark(index)));
    }
    if is_row {
        let row: Type = syn::parse_quote!(#name);
        let text = spliced(&row, &[table], &available, &sql[..head], &sql[tail..]);
        // its params are its row's binds, `?1`.. in the row's #[expr]s
        let binds = sql_fields(input)?.split_off(named_fields(input)?.len());
        let binds: Vec<_> = binds.iter().filter_map(|f| f.ident.as_ref()).collect();
        let statement = compiled(input, schema, &sql, text, Some(row), &binds)?;
        let (read, vis) = (from_row_impl(input)?, &input.vis);
        return Ok(quote! {
            #read #statement
            impl #name {
                /// Every row.
                #[allow(dead_code)]
                #vis fn every(
                    conn: &::rusqlite::Connection,
                ) -> ::rusqlite::Result<::std::vec::Vec<Self>> {
                    let mut statement = conn.prepare_cached(<Self as DbStatement>::SQL)?;
                    statement.query_map(Self::BOUND, |row| row.try_into())?.collect()
                }
            }
        });
    }
    let Some(attr) = find_attr(&input.attrs, "row") else {
        return compiled(input, schema, &sql, quote! { #sql }, None, &idents);
    };
    let row: Type = attr.parse_args()?;
    if let Type::Tuple(tuple) = &row {
        if tuple.elems.len() != returned.len() {
            let why = format!("#[columns] names {} columns", returned.len());
            return Err(syn::Error::new_spanned(tuple, why));
        }
        for (ty, term) in tuple.elems.iter().zip(&returned) {
            if let Some(column) = &term.1 {
                column.check_type(ty)?;
            }
        }
        return compiled(input, schema, &sql, quote! { #sql }, Some(row), &idents);
    }
    refuse_attr(&input.attrs, &["columns"], "repeats the columns of #[row]")?;
    let text = spliced(&row, &[table], &available, &sql[..head], &sql[tail..]);
    compiled(input, schema, &sql, unbound(&row, text), Some(row), &idents)
}

// `text`, a compile error if `row` binds values: they would take the statement's `?1`..
pub(crate) fn unbound(row: &Type, text: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    let why = "a #[row] binds no #[expr] values";
    quote! {{ const _: () = assert!(<#row>::BOUND.is_empty(), #why); #text }}
}

// One of the things #[columns] returns or #[order_by] sorts by: its SQL, and the
// column unless it is an expression.
pub(crate) type Term = (Written, Option<ColumnRef>);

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
    let params: Vec<_> = sql_fields(input)?
        .into_iter()
        .filter(|f| fields.contains(&f.ident.as_ref().unwrap()))
        .map(|f| {
            let ident = &f.ident;
            if let Some(value) = bound(f) {
                quote! { #value }
            } else if is_vec(&f.ty) {
                quote! { Self::list(&self.#ident) }
            } else if is_optional_vec(&f.ty) {
                quote! { self.#ident.as_ref().map(|list| Self::list(list)) }
            } else {
                quote! { &self.#ident }
            }
        })
        .collect();
    Ok(quote! {
        #tracked

        impl #impl_generics DbStatement for #name #ty_generics #where_clause {
            const SQL: &'static str = #text;
            type Row = #row;
            fn params(&self) -> ::std::vec::Vec<::std::boxed::Box<dyn ::rusqlite::ToSql + '_>> {
                ::std::vec![ #( ::std::boxed::Box::new(#params) ),* ]
            }
        }
    })
}
