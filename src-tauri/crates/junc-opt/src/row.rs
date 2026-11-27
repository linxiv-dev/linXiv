use quote::quote;
use syn::{DeriveInput, parse::Result};

use crate::attrs::{
    bound, column_name, find_attr, flattened, has_attr, named_fields, sql_fields, string_list_attr,
};
use crate::compiled::{joined, name_list};
use crate::schema::{Schema, quote_ident};
use crate::sql::{Written, mark};

// ---- rows ------------------------------------------------------------------
//
// FromRow reads a struct out of a result row: `|r| r.try_into()`, as rusqlite
// does for tuples. A field's column has the field's name, or `#[column("X")]`.
// On a field:
//   #[from_sql(path)]   read it with `fn(ValueRef) -> FromSqlResult<Field>`
//   #[expr("SQL")]      not a column: the value of the expression; its `:name` is
//                       the struct's `#[bind(name = value)]`, a const `value`
//   #[skip]             not in the row: `Default::default()`
//   #[serde(flatten)]   another FromRow struct, read from the same row
// `COLUMNS` is the select list and `BOUND` those values, its `?1`.. (so a row with
// them is read by its own statement, with no other params). With `#[table]` each column is checked against
// the schema as Select's are; without it nothing is, the row may be of any query.
// A row that several tables or views have names them all: `#[table("a", "b")]`.
// Another table's column, `#[column("b.name")]`, is there for Selects joining it.

pub(crate) fn from_row_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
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
    let fields = named_fields(input)?;
    let binds = sql_fields(input)?.split_off(fields.len());
    let (mut used, mut alone) = (Vec::new(), Vec::new());
    for field in fields {
        let (ident, ty) = (&field.ident, &field.ty);
        if has_attr(&field.attrs, "skip") {
            reads.push(quote! { #ident: ::core::default::Default::default() });
            continue;
        }
        if flattened(field, "serde") {
            parts.push(quote! { <#ty>::COLUMNS });
            let why = "a flattened row binds no #[expr] values";
            alone.push(quote! { const _: () = assert!(<#ty>::BOUND.is_empty(), #why); });
            nested.extend([quote! { <#ty>::TABLES }, quote! { <#ty>::JOINED }]);
            reads.push(quote! { #ident: row.try_into()? });
            continue;
        }
        let hook = find_attr(&field.attrs, "from_sql");
        let mut column = column_name(field)?.value();
        let mut item = column.clone();
        if let Some(attr) = find_attr(&field.attrs, "expr") {
            let written = Written::parse(&attr.parse_args()?, &binds)?;
            used.extend(written.fields.iter().copied());
            let expr = written.sql(mark);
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
    // the binds are the row's if its #[expr]s use any, and then each must be
    let bound = match used.is_empty() {
        true => Vec::new(),
        false => binds.iter().filter_map(|f| bound(f)).collect(),
    };
    if let Some(unused) = (0..bound.len()).find(|i| !used.contains(i)) {
        let why = "no #[expr] of this row uses this #[bind]";
        return Err(syn::Error::new_spanned(&binds[unused].ident, why));
    }
    let columns = parts.iter().flat_map(|p| [quote! { ", " }, quote! { #p }]);
    let columns = joined(&columns.skip(1).collect::<Vec<_>>());

    Ok(quote! {
        #checked

        #[allow(dead_code)]
        impl #name {
            #vis const COLUMNS: &'static str = #columns;
            #vis const BOUND: &'static [&'static dyn ::rusqlite::ToSql] = &[ #( &#bound ),* ];
        }
        #( #alone )*

        impl ::core::convert::TryFrom<&::rusqlite::Row<'_>> for #name {
            type Error = ::rusqlite::Error;
            fn try_from(row: &::rusqlite::Row<'_>) -> ::rusqlite::Result<Self> {
                Ok(Self { #( #reads ),* })
            }
        }
    })
}
