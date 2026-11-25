use quote::quote;
use syn::{DeriveInput, Field, LitStr, Type, parse::Result};

use crate::attrs::{has_attr, inner, named_fields, string_list_attr};
use crate::compiled::Term;
use crate::sql::{Written, named_sql};

// ---- the schema, as the macros see it --------------------------------------

pub(crate) struct Schema {
    /// every file the schema was read from
    files: Vec<String>,
    /// keyed by lowercased name: SQLite identifiers ignore case
    pub(crate) tables: std::collections::BTreeMap<String, TableInfo>,
    /// lowercased (table, column) pairs the column_visibility rows mark public
    public: std::collections::BTreeSet<(String, String)>,
    /// the loaded schema, kept so whole statements can be checked against it
    db: rusqlite::Connection,
}

/// The joins an endpoint might need, and which of them each table requires.
#[derive(Default)]
pub(crate) struct JoinPlan {
    pub(crate) steps: Vec<Step>,
    routes: std::collections::BTreeMap<String, Vec<usize>>,
}

impl JoinPlan {
    // the positions in `steps` that have to be joined to reach `table`
    pub(crate) fn route(&self, table: &str) -> Vec<usize> {
        self.routes.get(table).cloned().unwrap_or_default()
    }
}

pub(crate) struct TableInfo {
    /// the name as the schema spells it
    pub(crate) name: String,
    pub(crate) columns: Vec<ColumnInfo>,
    foreign_keys: Vec<ForeignKey>,
}

pub(crate) struct ColumnInfo {
    pub(crate) name: String,
    declared: String,
    /// an INSERT must supply it: NOT NULL, no default, not assigned by SQLite
    pub(crate) required: bool,
}

/// `from` in this table refers to `to` in `table`.
struct ForeignKey {
    from: String,
    table: String,
    to: String,
}

/// One join: bring in `table` where its `column` equals `parent.parent_column`.
#[derive(Clone)]
pub(crate) struct Step {
    pub(crate) table: String,
    pub(crate) column: String,
    pub(crate) parent: String,
    pub(crate) parent_column: String,
}

/// How SQLite stores a column, decided from words in its declared type
/// (https://www.sqlite.org/datatype3.html, "Determination Of Column Affinity").
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Affinity {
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
pub(crate) struct ColumnRef {
    pub(crate) table: String,
    pub(crate) column: String,
    /// written as "table.column" (true) or just "column" (false)
    qualified: bool,
    pub(crate) declared: String,
    pub(crate) affinity: Affinity,
    /// where the struct mentions it, for error messages
    pub(crate) at: LitStr,
}

impl std::fmt::Display for ColumnRef {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}.{}", self.table, self.column)
    }
}

impl ColumnRef {
    // `"table"."column"`, for compiled SQL
    pub(crate) fn sql(&self) -> String {
        format!("{}.{}", quote_table(&self.table), quote_ident(&self.column))
    }

    // the sea-query expression naming this column
    pub(crate) fn tokens(&self) -> proc_macro2::TokenStream {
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
    pub(crate) fn check_type(&self, ty: &Type) -> Result<()> {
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
        Type::Slice(list) => return spelled_kind(&list.elem),
        Type::Path(path) => path,
        _ => return None,
    };
    let last = path.path.segments.last()?;
    let name = last.ident.to_string();
    if name == "Vec" || name == "Option" {
        return spelled_kind(inner(ty)?);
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
    pub(crate) fn load(input: &DeriveInput) -> Result<Schema> {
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

        // a view has no parameters, and what #[with] returns doesn't depend on them
        if has_attr(&input.attrs, "with") {
            for (name, with) in named_sql(input, "with", &named_fields(input)?)? {
                let (name, with) = (quote_ident(&name), with.sql(|_| "NULL".to_string()));
                db.execute_batch(&format!("CREATE VIEW {name} AS {with}"))
                    .map_err(bad)?;
            }
        }

        let names: Vec<(String, String)> = db
            .prepare(
                "SELECT schema, name FROM pragma_table_list WHERE name NOT LIKE 'sqlite_%' \
                 UNION ALL SELECT 'main', 'sqlite_master' \
                 UNION ALL SELECT 'main', 'pragma_' || name FROM pragma_pragma_list",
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
            // a pragma that returns no rows isn't a table
            if rows.is_empty() {
                continue;
            }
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

    pub(crate) fn is_public(&self, table: &str, column: &str) -> bool {
        let key = (table.to_lowercase(), column.to_lowercase());
        self.public.contains(&key)
    }

    // Makes cargo recompile the endpoint when a schema file changes.
    pub(crate) fn tracked(&self) -> proc_macro2::TokenStream {
        let files = &self.files;
        quote! { #( const _: &[u8] = include_bytes!(#files); )* }
    }

    // a compile error at `at`, unless SQLite can prepare `sql`
    pub(crate) fn accepts(&self, sql: &str, at: &syn::Ident) -> Result<()> {
        let refused = |e| syn::Error::new_spanned(at, format!("SQLite refuses `{sql}`: {e}"));
        self.db.prepare(sql).map(drop).map_err(refused)
    }

    // a compile error at `at`, unless the schema has a database of that name,
    // attached by it if `attached`
    pub(crate) fn has_database(&self, at: &LitStr, attached: bool) -> Result<()> {
        let sql = "SELECT count(*) FROM pragma_database_list WHERE seq > ?2 AND name = ?1";
        let after = if attached { 1 } else { -1 };
        match self
            .db
            .query_row(sql, (at.value(), after), |row| row.get::<_, i64>(0))
        {
            Ok(1) => Ok(()),
            _ => Err(syn::Error::new_spanned(
                at,
                "the schema has no such database",
            )),
        }
    }

    fn get(&self, name: &str) -> Option<&TableInfo> {
        self.tables.get(&name.to_lowercase())
    }

    pub(crate) fn table(&self, name: &str, at: &LitStr) -> Result<&TableInfo> {
        self.get(name).ok_or_else(|| {
            let names = self.tables.values().map(|t| t.name.as_str());
            let known: Vec<&str> = names.filter(|t| !t.starts_with("pragma_")).collect();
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
    pub(crate) fn term(&self, main: &str, at: &LitStr, fields: &[&Field]) -> Result<Term> {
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
    pub(crate) fn column(&self, main: &str, at: &LitStr) -> Result<ColumnRef> {
        let text = at.value();
        let (table, column, qualified) = match text.rsplit_once('.') {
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
    pub(crate) fn join_plan(&self, main: &str, mentioned: &[&ColumnRef]) -> Result<JoinPlan> {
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
                        plan.steps.push(step.clone());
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

// `"name"`, with any `"` inside doubled, as SQL quotes an identifier
pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

// a table's name, `attached.table` too
pub(crate) fn quote_table(name: &str) -> String {
    quote_ident(name).replace('.', "\".\"")
}

// These call the macros' insides directly, as ordinary functions, to check
// the compile errors a mistaken endpoint gets.
#[cfg(test)]
mod schema_tests {
    use super::*;
    use crate::sql::{change_impl, insert_impl, select_impl};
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
            struct ByIds { id: Option<Vec<i64>> }
        });
        assert!(message.contains("can't be an Option"), "{message}");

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

        // by #[first_of]: in the statement's table, and in the one looked in
        let message = select_error(parse_quote! {
            #[table("roles")]
            struct Of { #[first_of("users.name")] email: Vec<String> }
        });
        assert!(
            message.contains("`roles` has no column `email`"),
            "{message}"
        );
        let message = select_error(parse_quote! {
            #[table("users")]
            struct Of { #[first_of("roles.name")] email: Vec<String> }
        });
        assert!(
            message.contains("`roles` has no column `email`"),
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
