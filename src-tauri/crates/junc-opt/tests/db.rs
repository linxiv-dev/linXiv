// tests/db.rs
//
// One struct per endpoint. The HTTP derives (GET/POST) say how it travels
// over the wire, the database derives (Select/Insert) say what it runs when
// it arrives. Everything runs against an in-memory SQLite database.
use junc_opt::{FromRow, GET, Insert, POST, Select};
use rusqlite::{Connection, Row, params_from_iter, types::Value as SqlValue};
use std::collections::BTreeMap;

// A user can hold any number of roles, through user_roles.
// column_visibility says which columns of a table an endpoint may show.
const SCHEMA: &str = include_str!("../schema.sql");

// The traits the derives implement (a proc-macro crate can't export them).
#[allow(dead_code)]
trait ApiCommand {
    type Reply;
    fn headers(&self) -> Vec<(&'static str, String)>;
    fn method(&self) -> &'static str;
    fn url(&self) -> String;
    fn body(&self) -> Option<String>;
}

trait DbCommand {
    type Row;
    // the SQL with `?` placeholders, and the values that fill them
    fn statement(&self) -> (String, sea_query::Values);
}

trait DbSelect {
    // a SELECT that returns only the named columns of its main table,
    // or its usual columns when `only` is None
    fn select(&self, only: Option<&[String]>) -> (String, sea_query::Values);
}

// ---- writing ---------------------------------------------------------------

#[derive(POST, Insert)]
#[endpoint("/users")]
#[table("users")]
#[dynamic]
struct CreateUser {
    name: String,
    age: u8,
    email: String,
}

#[derive(POST, Insert)]
#[endpoint("/roles")]
#[table("roles")]
#[dynamic]
struct CreateRole {
    name: String,
}

#[derive(POST, Insert)]
#[endpoint("/users/roles")]
#[table("user_roles")]
#[dynamic]
struct AssignRole {
    user_id: i64,
    role_id: i64,
}

#[derive(Insert)]
#[table("column_visibility")]
#[dynamic]
struct SetVisibility {
    table_name: String,
    column_name: String,
    visibility: String,
}

// ---- reading ---------------------------------------------------------------

// one table, exact match on the primary key
#[derive(GET, Select)]
#[endpoint("/users")]
#[table("users")]
#[dynamic]
struct GetUser {
    id: i64,
}

// two tables: the names of the roles one user holds
#[derive(GET, Select)]
#[endpoint("/users/roles")]
#[table("roles")]
#[dynamic]
#[columns("roles.name")]
struct RolesOfUser {
    #[column("user_roles.user_id")]
    user_id: i64,
}

// three tables, fuzzy: users whose name contains some text and who hold a
// role whose name contains some other text
#[derive(GET, Select)]
#[endpoint("/users/search")]
#[table("users")]
#[dynamic]
#[columns("users.id", "users.name", "users.age")]
struct SearchUsers {
    #[column("users.name")]
    #[like]
    name: String,
    #[column("roles.name")]
    #[like]
    role: String,
}

// a list: users holding any one of the named roles.
// The URL repeats the key: /users/with-roles?role=admin&role=viewer
#[derive(GET, Select)]
#[endpoint("/users/with-roles")]
#[table("users")]
#[dynamic]
#[columns("users.id", "users.name", "users.age")]
struct UsersWithRoles {
    #[column("roles.name")]
    role: Vec<String>,
}

// every user with the roles they hold, whether they hold any or not
#[derive(Select)]
#[table("users")]
#[dynamic]
#[columns("users.id", "users.name", "roles.id", "roles.name")]
struct UserDirectory {
    #[like]
    #[column("users.name")]
    name: String,
}

// the names of the columns of one table that have a given visibility
#[derive(Select)]
#[table("column_visibility")]
#[dynamic]
#[columns("column_name")]
struct ColumnsMarked {
    table_name: String,
    visibility: String,
}

// An endpoint anyone may call. With no #[columns], it returns the public
// columns of `users`; naming a private column anywhere here would not compile.
#[derive(GET, Select)]
#[endpoint("/public/users")]
#[table("users")]
#[dynamic]
#[public]
struct PublicUsers {
    #[column("users.name")]
    #[like]
    name: String,
    #[column("roles.name")]
    role: Vec<String>,
}

#[derive(FromRow, Debug, PartialEq)]
#[table("users", "roles")]
struct Named {
    id: i64,
    name: String,
}

// the table and the order are this call's; a `None` filters nothing
#[derive(Select)]
#[dynamic]
#[row(Named)]
#[filter("id >= :first")]
struct NamedThings<'a> {
    #[table(true => "users", false => "roles")]
    people: bool,
    name: Option<&'a str>,
    first: Option<i64>,
    #[order_by(true => "name DESC", false => "")]
    backwards: bool,
    #[limit]
    most: i64,
    #[offset]
    skip: i64,
}

// two fields pick the order; without a limit, all of them
#[derive(Select)]
#[dynamic]
#[table("users")]
#[row(Named)]
struct SortedUsers {
    #[order_by((true, true) => "name DESC", (true, false) => "name", (false, _) => "id")]
    by_name: bool,
    #[order_by]
    backwards: bool,
    #[limit]
    most: Option<i64>,
}

#[derive(Debug, PartialEq)]
struct User {
    id: i64,
    name: String,
    age: u8,
}

fn user(row: &Row) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get("id")?,
        name: row.get("name")?,
        age: row.get("age")?,
    })
}

fn name(row: &Row) -> rusqlite::Result<String> {
    row.get("name")
}

// sea-query hands back its own value type; turn each one into SQLite's.
// (The optional sea-query-rusqlite crate does this; these are the few cases
// the demo needs.)
fn to_sqlite(values: sea_query::Values) -> Vec<SqlValue> {
    use sea_query::Value as V;
    values
        .0
        .into_iter()
        .map(|value| match value {
            V::Int(Some(n)) => SqlValue::Integer(n.into()),
            V::BigInt(Some(n)) => SqlValue::Integer(n),
            V::TinyUnsigned(Some(n)) => SqlValue::Integer(n.into()),
            V::String(Some(s)) => SqlValue::Text(s),
            other => panic!("value type not handled in this demo: {other:?}"),
        })
        .collect()
}

// What a public endpoint does: ask column_visibility which columns of `table`
// are public, then run `command` returning those columns and nothing else.
// It is never told the names of the other columns, let alone their values.
// A column the table doesn't mention is not public, so it stays hidden.
fn fetch_public(
    db: &Connection,
    table: &str,
    command: &impl DbSelect,
) -> Vec<BTreeMap<String, SqlValue>> {
    let asking = ColumnsMarked {
        table_name: table.to_string(),
        visibility: "public".to_string(),
    };
    let mut public: Vec<String> = fetch(db, &asking, |row| row.get("column_name"));
    public.sort();

    let (sql, values) = command.select(Some(&public));
    println!("{sql}\n    {values:?}");
    let mut statement = db.prepare(&sql).unwrap();
    statement
        .query_map(params_from_iter(to_sqlite(values)), |row| {
            public
                .iter()
                .map(|column| Ok((column.clone(), row.get(column.as_str())?)))
                .collect()
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

// runs an INSERT and returns the new row's id
fn insert(db: &Connection, command: &impl DbCommand) -> i64 {
    let (sql, values) = command.statement();
    println!("{sql}\n    {values:?}");
    db.execute(&sql, params_from_iter(to_sqlite(values)))
        .unwrap();
    db.last_insert_rowid()
}

// runs a SELECT and reads every row with `read`
fn fetch<T>(
    db: &Connection,
    command: &impl DbCommand,
    read: fn(&Row) -> rusqlite::Result<T>,
) -> Vec<T> {
    let (sql, values) = command.statement();
    println!("{sql}\n    {values:?}");
    let mut statement = db.prepare(&sql).unwrap();
    statement
        .query_map(params_from_iter(to_sqlite(values)), read)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

// Users and the roles they hold:
//   1 ada       admin, editor
//   2 grace     editor
//   3 adaline   viewer
//   4 linus     (none)
fn seeded() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(SCHEMA).unwrap();

    let [admin, editor, viewer] = ["admin", "editor", "viewer"].map(|name| {
        insert(
            &db,
            &CreateRole {
                name: name.to_string(),
            },
        )
    });

    for (name, age, roles) in [
        ("ada", 36, vec![admin, editor]),
        ("grace", 45, vec![editor]),
        ("adaline", 29, vec![viewer]),
        ("linus", 28, vec![]),
    ] {
        let email = format!("{name}@example.com");
        let user_id = insert(
            &db,
            &CreateUser {
                name: name.to_string(),
                age,
                email,
            },
        );
        for role_id in roles {
            insert(&db, &AssignRole { user_id, role_id });
        }
    }

    // which columns are public comes with the schema: users.id and
    // users.name are, users.email is private, users.age isn't listed
    db
}

fn search(db: &Connection, name: &str, role: &str) -> Vec<String> {
    let cmd = SearchUsers {
        name: name.to_string(),
        role: role.to_string(),
    };
    let mut names: Vec<String> = fetch(db, &cmd, user).into_iter().map(|u| u.name).collect();
    names.sort();
    names
}

#[test]
fn get_fetches_a_user_by_id() {
    let db = seeded();
    let cmd = GetUser { id: 2 };

    assert_eq!(cmd.url(), "/users?id=2");
    assert_eq!(cmd.statement().0, r#"SELECT * FROM "users" WHERE "id" = ?"#);
    assert_eq!(
        fetch(&db, &cmd, user),
        [User {
            id: 2,
            name: "grace".to_string(),
            age: 45
        }]
    );
    assert_eq!(fetch(&db, &GetUser { id: 99 }, user), []);
}

#[test]
fn a_user_can_hold_several_roles() {
    let db = seeded();
    let cmd = RolesOfUser { user_id: 1 };

    assert_eq!(cmd.url(), "/users/roles?user_id=1");
    assert_eq!(
        cmd.statement().0,
        concat!(
            r#"SELECT DISTINCT "roles"."name" FROM "roles" "#,
            r#"INNER JOIN "user_roles" ON "user_roles"."role_id" = "roles"."id" "#,
            r#"WHERE "user_roles"."user_id" = ?"#,
        )
    );

    let mut roles = fetch(&db, &cmd, name);
    roles.sort();
    assert_eq!(roles, ["admin", "editor"]);

    // linus has no roles
    assert_eq!(
        fetch(&db, &RolesOfUser { user_id: 4 }, name),
        Vec::<String>::new()
    );
}

#[test]
fn search_is_fuzzy_across_three_tables() {
    let db = seeded();
    let cmd = SearchUsers {
        name: "ada".to_string(),
        role: "edit".to_string(),
    };

    assert_eq!(cmd.method(), "GET");
    assert_eq!(cmd.url(), "/users/search?name=ada&role=edit");
    assert_eq!(
        cmd.statement().0,
        concat!(
            r#"SELECT DISTINCT "users"."id", "users"."name", "users"."age" FROM "users" "#,
            r#"INNER JOIN "user_roles" ON "user_roles"."user_id" = "users"."id" "#,
            r#"INNER JOIN "roles" ON "roles"."id" = "user_roles"."role_id" "#,
            r#"WHERE "users"."name" LIKE ? ESCAPE '\' AND "roles"."name" LIKE ? ESCAPE '\'"#,
        )
    );

    // "ada" is inside both ada and adaline; only ada is an editor
    assert_eq!(search(&db, "ada", "edit"), ["ada"]);
    // any role at all: adaline is a viewer, linus has none so never appears
    assert_eq!(search(&db, "ada", ""), ["ada", "adaline"]);
    // partial role name, any user name: ada and grace are editors
    assert_eq!(search(&db, "", "dit"), ["ada", "grace"]);
    // SQLite's LIKE ignores ASCII case
    assert_eq!(search(&db, "GRA", "EDITOR"), ["grace"]);
    // ada matches two roles containing "d" (admin, editor) but is listed once
    assert_eq!(search(&db, "ada", "d"), ["ada"]);
}

#[test]
fn wildcards_typed_by_the_caller_match_literally() {
    let db = seeded();
    // a bare `%` would match everyone if it weren't escaped
    assert_eq!(search(&db, "%", ""), Vec::<String>::new());
    assert_eq!(search(&db, "_", ""), Vec::<String>::new());
}

#[test]
fn a_list_field_repeats_in_the_url_and_becomes_in() {
    let db = seeded();
    let with = |roles: &[&str]| UsersWithRoles {
        role: roles.iter().map(|r| r.to_string()).collect(),
    };
    let names = |cmd: &UsersWithRoles| {
        let mut names: Vec<String> = fetch(&db, cmd, user).into_iter().map(|u| u.name).collect();
        names.sort();
        names
    };

    let cmd = with(&["admin", "viewer"]);
    assert_eq!(cmd.url(), "/users/with-roles?role=admin&role=viewer");
    assert_eq!(
        cmd.statement().0,
        concat!(
            r#"SELECT DISTINCT "users"."id", "users"."name", "users"."age" FROM "users" "#,
            r#"INNER JOIN "user_roles" ON "user_roles"."user_id" = "users"."id" "#,
            r#"INNER JOIN "roles" ON "roles"."id" = "user_roles"."role_id" "#,
            r#"WHERE "roles"."name" IN (?, ?)"#,
        )
    );
    assert_eq!(names(&cmd), ["ada", "adaline"]);

    // ada is both admin and editor but is listed once
    assert_eq!(names(&with(&["admin", "editor"])), ["ada", "grace"]);

    // an empty list is no filter at all, so the role tables aren't even
    // joined, and linus, who holds no role, is listed too
    let all = with(&[]);
    assert_eq!(all.url(), "/users/with-roles");
    assert_eq!(
        all.statement().0,
        r#"SELECT "users"."id", "users"."name", "users"."age" FROM "users""#
    );
    assert_eq!(names(&all), ["ada", "adaline", "grace", "linus"]);
}

#[test]
fn a_public_endpoint_only_sees_public_columns() {
    let db = seeded();

    // the full statement still returns everything...
    assert_eq!(
        GetUser { id: 1 }.statement().0,
        r#"SELECT * FROM "users" WHERE "id" = ?"#
    );

    // ...but narrowed by the visibility table it asks for two columns only
    let public = ["id".to_string(), "name".to_string()];
    assert_eq!(
        GetUser { id: 1 }.select(Some(&public)).0,
        r#"SELECT "users"."id", "users"."name" FROM "users" WHERE "id" = ?"#
    );

    // email is marked private and age isn't listed, so neither comes back
    let rows = fetch_public(&db, "users", &GetUser { id: 1 });
    assert_eq!(
        rows,
        [BTreeMap::from([
            ("id".to_string(), SqlValue::Integer(1)),
            ("name".to_string(), SqlValue::Text("ada".to_string())),
        ])]
    );

    // the same rule applies to a joined, fuzzy search
    let search = SearchUsers {
        name: "ada".to_string(),
        role: "view".to_string(),
    };
    let rows = fetch_public(&db, "users", &search);
    assert_eq!(
        rows,
        [BTreeMap::from([
            ("id".to_string(), SqlValue::Integer(3)),
            ("name".to_string(), SqlValue::Text("adaline".to_string())),
        ])]
    );
}

#[test]
fn changing_the_table_changes_what_the_endpoint_sees() {
    let db = seeded();
    db.execute(
        "UPDATE column_visibility SET visibility = 'public' WHERE column_name = 'email'",
        [],
    )
    .unwrap();

    let rows = fetch_public(&db, "users", &GetUser { id: 2 });
    assert_eq!(
        rows[0].get("email"),
        Some(&SqlValue::Text("grace@example.com".to_string()))
    );
    assert_eq!(rows[0].get("age"), None);

    // a column with no row yet can be made public the same way
    insert(
        &db,
        &SetVisibility {
            table_name: "users".to_string(),
            column_name: "age".to_string(),
            visibility: "public".to_string(),
        },
    );
    let rows = fetch_public(&db, "users", &GetUser { id: 2 });
    assert_eq!(rows[0].get("age"), Some(&SqlValue::Integer(45)));
}

#[test]
fn a_call_fetches_only_what_it_asks_for() {
    let by_name = PublicUsers {
        name: "ada".to_string(),
        role: vec![],
    };
    let by_role = PublicUsers {
        name: String::new(),
        role: vec!["editor".to_string()],
    };
    let asked = |columns: &[&str]| columns.iter().map(|c| c.to_string()).collect::<Vec<_>>();

    // Filtering by name alone touches one table: no joins, no DISTINCT, and
    // only the public columns are in the statement.
    assert_eq!(
        by_name.statement().0,
        r#"SELECT "users"."id", "users"."name" FROM "users" WHERE "users"."name" LIKE ? ESCAPE '\'"#
    );

    // Filtering by role brings in the two tables that connect users to roles.
    assert_eq!(
        by_role.statement().0,
        concat!(
            r#"SELECT DISTINCT "users"."id", "users"."name" FROM "users" "#,
            r#"INNER JOIN "user_roles" ON "user_roles"."user_id" = "users"."id" "#,
            r#"INNER JOIN "roles" ON "roles"."id" = "user_roles"."role_id" "#,
            r#"WHERE "roles"."name" IN (?)"#,
        )
    );

    // The caller asks for one column: one column is fetched.
    assert_eq!(
        by_name.select(Some(&asked(&["name"]))).0,
        r#"SELECT "users"."name" FROM "users" WHERE "users"."name" LIKE ? ESCAPE '\'"#
    );

    // Asking a public endpoint for private columns doesn't fetch them...
    assert_eq!(
        by_name.select(Some(&asked(&["name", "email", "age"]))).0,
        r#"SELECT "users"."name" FROM "users" WHERE "users"."name" LIKE ? ESCAPE '\'"#
    );
    // ...and asking for nothing but private columns fetches no column at all.
    assert_eq!(
        by_name.select(Some(&asked(&["email"]))).0,
        r#"SELECT ? FROM "users" WHERE "users"."name" LIKE ? ESCAPE '\'"#
    );
}

#[test]
fn the_public_endpoint_returns_the_right_rows() {
    let db = seeded();
    let ids = |cmd: &PublicUsers| -> Vec<i64> {
        let (sql, values) = cmd.statement();
        let mut statement = db.prepare(&sql).unwrap();
        let mut ids: Vec<i64> = statement
            .query_map(params_from_iter(to_sqlite(values)), |row| row.get("id"))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        ids.sort();
        ids
    };

    // no filters: every user, including linus who holds no role
    assert_eq!(
        ids(&PublicUsers {
            name: String::new(),
            role: vec![]
        }),
        [1, 2, 3, 4]
    );
    // name only
    assert_eq!(
        ids(&PublicUsers {
            name: "ada".to_string(),
            role: vec![]
        }),
        [1, 3]
    );
    // role only: ada holds two matching roles but is listed once
    let editors = vec!["admin".to_string(), "editor".to_string()];
    assert_eq!(
        ids(&PublicUsers {
            name: String::new(),
            role: editors.clone()
        }),
        [1, 2]
    );
    // both
    assert_eq!(
        ids(&PublicUsers {
            name: "gra".to_string(),
            role: editors
        }),
        [2]
    );
}

// (user id, user name, role id, role name) for every row of the wide join
fn directory(db: &Connection, name: &str) -> Vec<(i64, String, Option<i64>, Option<String>)> {
    let mut rows = fetch(
        db,
        &UserDirectory {
            name: name.to_string(),
        },
        |row| {
            Ok((
                row.get("id")?,
                row.get("name")?,
                row.get("roles.id")?,
                row.get("roles.name")?,
            ))
        },
    );
    rows.sort();
    rows
}

#[test]
fn returned_columns_of_another_table_dont_drop_or_shadow_anything() {
    let db = seeded();
    assert_eq!(
        UserDirectory {
            name: String::new()
        }
        .statement()
        .0,
        concat!(
            r#"SELECT DISTINCT "users"."id", "users"."name", "#,
            r#""roles"."id" AS "roles.id", "roles"."name" AS "roles.name" FROM "users" "#,
            r#"LEFT JOIN "user_roles" ON "user_roles"."user_id" = "users"."id" "#,
            r#"LEFT JOIN "roles" ON "roles"."id" = "user_roles"."role_id""#,
        )
    );

    let rows = directory(&db, "");
    // linus holds no role and is still there, with nothing in the role columns
    assert!(rows.contains(&(4, "linus".to_string(), None, None)));
    // both ids come back, under different names
    assert!(rows.contains(&(2, "grace".to_string(), Some(2), Some("editor".to_string()))));
    assert_eq!(rows.len(), 5);
}

#[test]
fn a_kept_statement_is_reused_with_each_call_s_own_values() {
    let db = seeded();
    let ask = |name: &str| UserDirectory {
        name: name.to_string(),
    };

    // same filters in use: the same text, different values
    let (first, first_values) = ask("ada").statement();
    let (second, second_values) = ask("grace").statement();
    assert_eq!(first, second);
    assert_ne!(first_values, second_values);
    assert_eq!(directory(&db, "grace").len(), 1);
    assert_eq!(directory(&db, "ada").len(), 3);

    // a different set of filters in use has its own text
    assert_ne!(ask("").statement().0, first);
    assert_eq!(directory(&db, "").len(), 5);
    assert_eq!(directory(&db, "ada").len(), 3);

    // a list filter in use is built each time, one `?` per element
    let roles = |names: &[&str]| {
        UsersWithRoles {
            role: names.iter().map(|n| n.to_string()).collect(),
        }
        .statement()
        .0
    };
    assert_ne!(roles(&["admin"]), roles(&["admin", "editor"]));
    assert_eq!(roles(&["admin"]), roles(&["viewer"]));
}

#[test]
fn each_call_picks_its_table_filters_and_order() {
    let db = seeded();
    let names = |cmd: NamedThings| -> Vec<String> {
        let named: Vec<Named> = fetch(&db, &cmd, |r| r.try_into());
        named.into_iter().map(|n| n.name).collect()
    };
    let all = NamedThings {
        people: false,
        name: None,
        first: None,
        backwards: false,
        most: -1,
        skip: 0,
    };
    assert_eq!(
        all.statement().0,
        r#"SELECT "id", "name" FROM "roles" LIMIT ? OFFSET ?"#
    );
    assert_eq!(names(all), ["admin", "editor", "viewer"]);

    let some = NamedThings {
        people: true,
        name: None,
        first: Some(2),
        backwards: true,
        most: 2,
        skip: 1,
    };
    assert_eq!(
        some.statement().0,
        concat!(
            r#"SELECT "id", "name" FROM "users" WHERE (id >= ?) "#,
            "ORDER BY name DESC LIMIT ? OFFSET ?",
        )
    );
    assert_eq!(names(some), ["grace", "adaline"]);

    let one = NamedThings {
        people: true,
        name: Some("ada"),
        first: None,
        backwards: false,
        most: -1,
        skip: 0,
    };
    assert_eq!(names(one), ["ada"]);
}

#[test]
fn several_fields_pick_the_order_and_no_limit_is_none() {
    let db = seeded();
    let sorted = |by_name, backwards, most| {
        let users = SortedUsers {
            by_name,
            backwards,
            most,
        };
        fetch(&db, &users, |row| Named::try_from(row))
            .into_iter()
            .map(|named| named.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(sorted(false, true, None), [1, 2, 3, 4]);
    assert_eq!(sorted(true, false, None), [1, 3, 2, 4]);
    assert_eq!(sorted(true, true, None), [4, 2, 3, 1]);
    assert_eq!(sorted(true, true, Some(1)), [4]);
}
