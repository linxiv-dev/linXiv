use quote::quote;
use syn::{DeriveInput, Field, LitStr, Token, Type, parse::Result, punctuated::Punctuated};

use crate::attrs::{
    attrs_named, bound, column_name, find_attr, has_attr, is_type, is_vec, named_fields,
    refuse_attr, sql_fields, string_list_attr, table_name,
};
use crate::compiled::{compiled, select_compiled, spliced, unbound};
use crate::schema::{Affinity, ColumnRef, JoinPlan, Schema, Step, quote_ident, quote_table};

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
// fixed SQL (see compiled.rs); `#[dynamic]` on the struct
// builds it per call with sea-query instead. Select also understands:
//   #[columns("users.id", ...)]   on the struct: what to return
//   #[row(T)]                     instead: the columns of a FromRow struct. With
//                                 neither, an #[op]'s fields are the row, as in
//                                 FromRow, and filter nothing
//   #[column("roles.name")]       on a field: what it filters, or (Insert) sets
//   #[filter("age > :min")]       on the struct, any number of times: SQL to
//                                 filter by, with a field's value at each `:field`
//   #[limit], #[offset]           on a field: how many rows, and from where
//   #[join("table", "left.column", "right.column")]
//                                 on the struct: a join written out by hand
// A field that has one of these jobs filters a column only if #[column] names
// it.
//   #[first_of("table.column")]   on a field, a JSON list: the row to filter for
//                                 has, in the field's column, what this table has
//                                 there in the row of the first value found
// With #[dynamic] only:
//   #[like]                       on a field: partial match
//   #[public]                     on the struct: callable by anyone
//   #[table(pattern => "name", ...)], #[order_by(pattern => "SQL", ...)]
//                                 on a field: which table or order this call
//                                 uses, by matching the field ("": no order).
//                                 #[order_by] on other fields: match them all
// and there a field that is `None` filters nothing, nor does a #[filter]
// naming one, and is no limit.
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
// A Select or compiled Insert leaves a #[skip] field out of the statement.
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

const COMPILED_ONLY: &str = "is for compiled statements; drop #[dynamic]";

pub(crate) fn select_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let schema = Schema::load(input)?;
    if !has_attr(&input.attrs, "dynamic") {
        return select_compiled(input, &schema);
    }
    let words = ["order_by", "group_by", "limit", "with", "bind"];
    refuse_attr(&input.attrs, &words, COMPILED_ONLY)?;
    let fields = named_fields(input)?.into_iter();
    let fields: Vec<_> = fields.filter(|f| !has_attr(&f.attrs, "skip")).collect();
    for field in &fields {
        refuse_attr(&field.attrs, &["nocase", "not"], COMPILED_ONLY)?;
    }
    let varying = per_call(&fields, "table")?;
    let mut tables = Vec::new();
    for lit in match &varying {
        Some((_, arms)) => arms.iter().map(|arm| arm.text.clone()).collect(),
        None => vec![table_name(input)?],
    } {
        tables.push(schema.table(&lit.value(), &lit)?.name.clone());
    }
    let table = tables[0].clone();
    let at_table = LitStr::new(&table, name.span());
    let info = schema.table(&table, &at_table)?;
    let from = match &varying {
        Some((field, arms)) => chosen(field, arms, &tables),
        None => quote! { #table },
    };

    // `#[public]`: an endpoint anyone may call. It can't touch a private column.
    let public_endpoint = has_attr(&input.attrs, "public");
    let must_be_public = |column: &ColumnRef, doing: &str| -> Result<()> {
        if public_endpoint && !schema.is_public(&column.table, &column.column) {
            return Err(syn::Error::new_spanned(
                &column.at,
                format!("{column} is private, so a #[public] endpoint can't {doing} it"),
            ));
        }
        Ok(())
    };

    let names = info.columns.iter().map(|c| c.name.as_str());
    let public_columns: Vec<&str> = names.filter(|c| schema.is_public(&table, c)).collect();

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
            for column in &public_columns {
                let name = LitStr::new(&format!("{table}.{column}"), name.span());
                list.push(schema.column(&table, &name)?);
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

    // The filters, one per field: the column, whether this call uses it (`None`
    // means always), and the condition.
    type Filter = (
        ColumnRef,
        Option<proc_macro2::TokenStream>,
        proc_macro2::TokenStream,
    );
    let predicates = predicates(input, &fields)?;
    let mut filters: Vec<Filter> = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        if !filters_column(&fields, index, predicates.iter())? {
            continue;
        }
        let ident = field.ident.as_ref().unwrap();

        for table in &tables[1..] {
            schema.column(table, &column_name(field)?)?;
        }
        if varying.is_some() {
            refuse_attr(&field.attrs, &["first_of"], "needs one #[table]")?;
        }
        let column = schema.column(&table, &column_name(field)?)?;
        let equals = equals(&schema, &column, field, "?")?;
        let first_of = has_attr(&field.attrs, "first_of");
        must_be_public(&column, "filter on")?;
        let expr = column.tokens();

        let fuzzy = has_attr(&field.attrs, "like");
        let list = is_vec(&field.ty) && !first_of;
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
                let condition = match first_of {
                    true => quote! {
                        ::sea_query::Expr::cust_with_values(#equals, [#value.clone()])
                    },
                    false => quote! {
                        ::sea_query::ExprTrait::eq(::sea_query::Expr::col(#expr), #value.clone())
                    },
                };
                quote! { query.and_where(#condition); }
            })
        };
        filters.push((column, active, condition));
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
            .chain(filters.iter().map(|f| &f.0))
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
        let (marks, condition) = (mark(&filter.0, true), &filter.2);
        match &filter.1 {
            Some(active) => quote! { if #active { #marks #condition } },
            None => quote! { #marks #condition },
        }
    });

    let mut available = tables.clone();
    available.extend(by_hand.iter().map(|(joined, ..)| joined.clone()));
    let row = match find_attr(&input.attrs, "row") {
        Some(attr) => {
            refuse_attr(
                &input.attrs,
                &["columns", "public"],
                "doesn't go with #[row]",
            )?;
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
        quote! { [#(#public_columns),*].contains(&column.as_str()) }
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
        let value = match is_type(&fields[index].ty, "Option") {
            true => quote! { self.#ident.unwrap_or(-1) },
            false => quote! { self.#ident.clone() },
        };
        quote! {
            sql.push_str(#text);
            values.0.push(#value.into());
        }
    });
    let tracked = schema.tracked();

    // what to fetch: for a #[row], always its columns
    let fetched = match &row {
        Some(row) => {
            let columns = unbound(row, spliced(row, &tables, &available, "", ""));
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
        // which of the possible joins this particular call needs,
        // and which of those must match for a row to come back
        let (mut needed, mut inner) = ([false; #steps], [false; #steps]);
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

type PerCall<'a> = (Vec<&'a Field>, Vec<Arm>);

// the fields carrying `#[name]` or `#[name(pattern => "text", ...)]`, with the arms
fn per_call<'a>(fields: &[&'a Field], name: &str) -> Result<Option<PerCall<'a>>> {
    let mut found: PerCall = Default::default();
    for field in fields {
        if let Some(attr) = find_attr(&field.attrs, name) {
            found.0.push(field);
            if !matches!(attr.meta, syn::Meta::Path(_)) {
                let arms = attr.parse_args_with(Punctuated::<Arm, Token![,]>::parse_terminated)?;
                found.1.extend(arms);
            }
        }
    }
    Ok(Some(found).filter(|(fields, _)| !fields.is_empty()))
}

// the one of `texts` whose arm matches the field's value, or the fields' values
fn chosen(fields: &[&Field], arms: &[Arm], texts: &[String]) -> proc_macro2::TokenStream {
    let idents = fields.iter().map(|f| &f.ident);
    let patterns = arms.iter().map(|arm| &arm.pattern);
    quote! { match ( #( &self.#idents ),* ) { #( #patterns => #texts, )* } }
}

// a compiled statement's placeholder for field `index`
pub(crate) fn mark(index: usize) -> String {
    format!("?{}", index + 1)
}

// SQL from an attribute, with a `:field` wherever that field's value goes.
pub(crate) struct Written {
    /// the text between the placeholders
    pub(crate) parts: Vec<String>,
    /// the position of the field at each placeholder
    pub(crate) fields: Vec<usize>,
}

impl Written {
    pub(crate) fn parse(text: &LitStr, fields: &[&Field]) -> Result<Written> {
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
    pub(crate) fn sql(&self, mark: impl Fn(usize) -> String) -> String {
        let mut sql = self.parts[0].clone();
        for (field, part) in self.fields.iter().zip(&self.parts[1..]) {
            sql += &mark(*field);
            sql += part;
        }
        sql
    }
}

// the `#[filter]`s
pub(crate) fn predicates(input: &DeriveInput, fields: &[&Field]) -> Result<Vec<Written>> {
    let attrs = attrs_named(&input.attrs, "filter");
    attrs
        .map(|attr| Written::parse(&attr.parse_args()?, fields))
        .collect()
}

// `column = ?1`; for a list that it is one of its values, by #[first_of] what the
// first value's row has
pub(crate) fn equals(
    schema: &Schema,
    column: &ColumnRef,
    field: &Field,
    mark: &str,
) -> Result<String> {
    let sql = column.sql();
    let Some(attr) = find_attr(&field.attrs, "first_of") else {
        column.check_type(&field.ty)?;
        return Ok(match is_vec(&field.ty) {
            true => format!("{sql} IN (SELECT value FROM json_each({mark}))"),
            false => format!("{sql} = {mark}"),
        });
    };
    let at: LitStr = attr.parse_args()?;
    let key = schema.column(&column.table, &at)?;
    key.check_type(&field.ty)?;
    let found = LitStr::new(&column.column, at.span());
    let (found, table) = (
        schema.column(&key.table, &found)?.sql(),
        quote_table(&key.table),
    );
    let rows = format!(
        "json_each({mark}) c JOIN {table} ON {} = c.value",
        key.sql()
    );
    Ok(format!(
        "{sql} = (SELECT {found} FROM {rows} ORDER BY c.key LIMIT 1)"
    ))
}

// the `#[set("column", "SQL")]`s or `#[with("name", "SQL")]`s
pub(crate) fn named_sql(
    input: &DeriveInput,
    word: &str,
    fields: &[&Field],
) -> Result<Vec<(String, Written)>> {
    let mut found = Vec::new();
    for attr in attrs_named(&input.attrs, word) {
        let args = attr.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
        let args: Vec<&LitStr> = args.iter().collect();
        let [name, sql] = args[..] else {
            let why = format!("expected #[{word}(\"name\", \"SQL\")]");
            return Err(syn::Error::new_spanned(attr, why));
        };
        found.push((name.value(), Written::parse(sql, fields)?));
    }
    Ok(found)
}

// a compile error, if a column is there more than once
fn given_once(input: &DeriveInput, table: &str, columns: &[String]) -> Result<()> {
    for (i, column) in columns.iter().enumerate() {
        if columns[..i].iter().any(|b| b.eq_ignore_ascii_case(column)) {
            let why = format!("`{table}.{column}` is given a value twice");
            return Err(syn::Error::new_spanned(&input.ident, why));
        }
    }
    Ok(())
}

// `(sql)` for each, with the placeholder `mark` gives each field
pub(crate) fn conditions(predicates: &[Written], mark: impl Fn(usize) -> String) -> Vec<String> {
    let sql = predicates.iter().map(|p| p.sql(&mark));
    sql.map(|sql| format!("({sql})")).collect()
}

// Whether the value of field `index` is compared with a column: what it is for
// when no written SQL or other attribute uses it, and always when it names one.
// A #[bind] no written SQL uses is an error: it has no column.
pub(crate) fn filters_column<'a>(
    fields: &[&Field],
    index: usize,
    mut written: impl Iterator<Item = &'a Written>,
) -> Result<bool> {
    let attrs = &fields[index].attrs;
    if has_attr(attrs, "first_of") {
        return Ok(true);
    }
    let used = ["limit", "offset", "order_by", "table"]
        .iter()
        .any(|word| has_attr(attrs, word))
        || written.any(|sql| sql.fields.contains(&index));
    if !used && has_attr(attrs, "bound") {
        let why = "no written SQL uses this #[bind]";
        return Err(syn::Error::new_spanned(&fields[index].ident, why));
    }
    Ok(!used || has_attr(attrs, "column"))
}

// LIMIT and OFFSET, where a field carries them: the word, the field's position
pub(crate) fn limits(fields: &[&Field]) -> Vec<(&'static str, usize)> {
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

pub(crate) fn written_joins(
    input: &DeriveInput,
    schema: &Schema,
    main: &str,
) -> Result<Vec<WrittenJoin>> {
    let mut joins = Vec::new();
    for attr in attrs_named(&input.attrs, "join") {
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

pub(crate) fn join_sql((joined, left, right): &WrittenJoin) -> String {
    format!(
        " INNER JOIN {} ON {} = {}",
        quote_table(joined),
        left.sql(),
        right.sql()
    )
}

pub(crate) fn insert_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let schema = Schema::load(input)?;
    let table_lit = table_name(input)?;
    let info = schema.table(&table_lit.value(), &table_lit)?;
    let table = info.name.clone();
    let fields = sql_fields(input)?.into_iter();
    let fields: Vec<_> = fields.filter(|f| !has_attr(&f.attrs, "skip")).collect();
    let dynamic = has_attr(&input.attrs, "dynamic");
    if dynamic {
        let words = ["row", "set", "from", "filter", "or_ignore", "on_conflict"];
        refuse_attr(&input.attrs, &words, COMPILED_ONLY)?;
    }

    let predicates = predicates(input, &fields)?;
    let sets = named_sql(input, "set", &fields)?;
    // #[on_conflict]'s target, then its assignments
    let on_conflict = string_list_attr(input, "on_conflict")?;
    let mut conflict = on_conflict.iter().flatten();
    let target = conflict.next().map(LitStr::value);
    let assigned: Vec<Written> = conflict
        .map(|sql| Written::parse(sql, &fields))
        .collect::<Result<_>>()?;
    let idents: Vec<_> = fields.iter().map(|f| f.ident.as_ref().unwrap()).collect();
    let (mut columns, mut values) = (Vec::new(), Vec::new());
    for (index, field) in fields.iter().enumerate() {
        // a field the assignments use is still inserted; a #[bind] they use is used
        let bind_uses = bound(field)
            .is_some()
            .then_some(&assigned)
            .into_iter()
            .flatten();
        let written = sets.iter().map(|(_, sql)| sql).chain(&predicates);
        if !filters_column(&fields, index, written.chain(bind_uses))? {
            continue;
        }
        let column = schema.column(&table, &column_name(field)?)?;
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
        None => refuse_attr(&input.attrs, &["join"], "needs #[from]")?,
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
    let mut sql = format!("INSERT{or_ignore} INTO {}", quote_table(&table));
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
    if has_attr(&input.attrs, "on_conflict") {
        let target = target.unwrap_or_default();
        let mut changes: Vec<String> = assigned.iter().map(|sql| sql.sql(mark)).collect();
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

pub(crate) fn or_ignore(input: &DeriveInput) -> &'static str {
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
    let Some(attr) = find_attr(&input.attrs, "row") else {
        return compiled(input, schema, sql, quote! { #sql }, None, fields);
    };
    let row: Type = attr.parse_args()?;
    let tables = [table];
    let text = spliced(&row, &tables, &tables, &format!("{sql} RETURNING "), "");
    compiled(input, schema, sql, unbound(&row, text), Some(row), fields)
}

// an Update, or a Delete
pub(crate) fn change_impl(input: &DeriveInput, update: bool) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let schema = Schema::load(input)?;
    let table_lit = table_name(input)?;
    let table = schema.table(&table_lit.value(), &table_lit)?.name.clone();
    let fields = sql_fields(input)?;
    let dynamic = update && has_attr(&input.attrs, "dynamic");
    if dynamic {
        refuse_attr(
            &input.attrs,
            &["row", "set", "filter", "or_ignore"],
            COMPILED_ONLY,
        )?;
        for field in &fields {
            refuse_attr(&field.attrs, &["first_of"], "needs a compiled statement")?;
        }
    }

    let predicates = predicates(input, &fields)?;
    let sets = match update {
        true => named_sql(input, "set", &fields)?,
        false => Vec::new(),
    };
    let idents: Vec<_> = fields.iter().map(|f| f.ident.as_ref().unwrap()).collect();
    let (mut columns, mut values) = (Vec::new(), Vec::new());
    let (mut wheres, mut steps) = (Vec::new(), Vec::new());
    for (index, field) in fields.iter().enumerate() {
        let ident = field.ident.as_ref().unwrap();
        let first_of = has_attr(&field.attrs, "first_of");
        let key = update && (has_attr(&field.attrs, "key") || first_of);
        let written = sets.iter().map(|(_, sql)| sql).chain(&predicates);
        if !key && !filters_column(&fields, index, written)? {
            continue;
        }
        let column = schema.column(&table, &column_name(field)?)?;
        if column.table != table {
            let why = format!("{column} is not a column of `{table}`");
            return Err(syn::Error::new_spanned(&column.at, why));
        }
        let equals = equals(&schema, &column, field, &mark(index))?;
        let alias = &column.column;
        let alias = quote! { ::sea_query::Alias::new(#alias) };
        if key || !update {
            if is_type(&field.ty, "Option") {
                let why = "can't be an Option: `= NULL` matches no row";
                return Err(syn::Error::new_spanned(&field.ty, why));
            }
            wheres.push(equals);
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
    let quoted = quote_table(&table);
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

// `#[derive(DbFile)]`, a statement on a database file, the struct's one field:
//   #[attach("name")]       `ATTACH DATABASE ?1 AS name`; with no field, a new
//                           in-memory database. `Self::detach(conn)` undoes it.
//   #[vacuum_into("name")]  `VACUUM name INTO ?1`, a compacted copy of it
// The schema must have `name`, attached by it for #[attach], so the statements
// on its tables are checked.
pub(crate) fn db_file_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let schema = Schema::load(input)?;
    let attach = string_list_attr(input, "attach")?;
    let vacuum = string_list_attr(input, "vacuum_into")?;
    let (names, attaching) = match (attach, vacuum) {
        (Some(names), None) => (names, true),
        (None, Some(names)) => (names, false),
        _ => {
            return Err(syn::Error::new_spanned(
                name,
                "expected #[attach(\"name\")] or #[vacuum_into(\"name\")]",
            ));
        }
    };
    let [at] = names.as_slice() else {
        return Err(syn::Error::new_spanned(name, "expected one database name"));
    };
    schema.has_database(at, attaching)?;
    let db = quote_ident(&at.value());
    let fields = named_fields(input)?;
    let (sql, idents) = match (fields.as_slice(), attaching) {
        ([], true) => (format!("ATTACH ':memory:' AS {db}"), Vec::new()),
        ([file], true) => (
            format!("ATTACH DATABASE ?1 AS {db}"),
            Vec::from([file.ident.as_ref().unwrap()]),
        ),
        ([file], false) => (
            format!("VACUUM {db} INTO ?1"),
            Vec::from([file.ident.as_ref().unwrap()]),
        ),
        _ => {
            return Err(syn::Error::new_spanned(
                name,
                "one field: the file (none: in memory, for #[attach])",
            ));
        }
    };
    let statement = compiled(input, &schema, &sql, quote! { #sql }, None, &idents)?;
    if !attaching {
        return Ok(statement);
    }
    let detach = format!("DETACH {db}");
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        #statement

        impl #impl_generics #name #ty_generics #where_clause {
            fn detach(conn: &::rusqlite::Connection) -> ::rusqlite::Result<()> {
                conn.execute_batch(#detach)
            }
        }
    })
}
