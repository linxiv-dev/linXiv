// tests/compiled.rs
//
// Without #[dynamic], Select and Insert write their SQL while compiling.
// The schema here is a directory, one file per table.
use junc_opt::{Insert, Select};
use rusqlite::{Connection, Row};

trait DbStatement {
    const SQL: &'static str;
    type Row;
    fn params(&self) -> Vec<&dyn rusqlite::ToSql>;
}

fn rows<S: DbStatement, T>(
    db: &Connection,
    statement: &S,
    map: impl FnMut(&Row) -> rusqlite::Result<T>,
) -> Vec<T> {
    db.prepare(S::SQL)
        .unwrap()
        .query_map(statement.params().as_slice(), map)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn sql<T: DbStatement>(_: &T) -> &'static str {
    T::SQL
}

#[derive(Insert)]
#[schema("tests/schema_dir")]
#[table("owners")]
struct NewOwner<'a> {
    name: &'a str,
}

// field names match columns whatever their case
#[derive(Insert)]
#[schema("tests/schema_dir")]
#[table("items")]
struct NewItem {
    label: String,
    owner_id: Option<i64>,
}

// every item but one label, ignoring case, with its owner's name if any
#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("ITEMS")]
#[columns("LABEL", "owners.name")]
#[order_by("LABEL")]
struct OtherItems<'a> {
    #[column("LABEL")]
    #[nocase]
    #[not]
    hidden: &'a str,
}

// the labels of one owner's items, found by the owner's name
#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("ITEMS")]
#[columns("label")]
#[order_by("label")]
struct ItemsOf {
    #[column("owners.name")]
    #[nocase]
    owner: String,
}

fn seeded() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("schema_dir/owners.sql"))
        .unwrap();
    db.execute_batch(include_str!("schema_dir/ITEMS.sql"))
        .unwrap();
    db.execute_batch(include_str!("schema_dir/0_count_trigger.sql"))
        .unwrap();
    let ada = NewOwner { name: "Ada" };
    db.execute(NewOwner::SQL, ada.params().as_slice()).unwrap();
    for (label, owner) in [("pen", Some(1)), ("Ink", Some(1)), ("cup", None)] {
        let item = NewItem {
            label: label.to_string(),
            owner_id: owner,
        };
        db.execute(NewItem::SQL, item.params().as_slice()).unwrap();
    }
    db
}

#[test]
fn compiled_statements_are_fixed_text() {
    assert_eq!(
        sql(&NewItem {
            label: String::new(),
            owner_id: None
        }),
        r#"INSERT INTO "ITEMS" ("LABEL", "OWNER_ID") VALUES (?1, ?2)"#
    );
    assert_eq!(
        sql(&OtherItems { hidden: "" }),
        concat!(
            r#"SELECT DISTINCT "ITEMS"."LABEL", "owners"."name" AS "owners.name" FROM "ITEMS" "#,
            r#"LEFT JOIN "owners" ON "owners"."id" = "ITEMS"."OWNER_ID" "#,
            r#"WHERE "ITEMS"."LABEL" IS NOT ?1 COLLATE NOCASE ORDER BY "ITEMS"."LABEL""#,
        )
    );
    assert_eq!(
        sql(&ItemsOf {
            owner: String::new()
        }),
        concat!(
            r#"SELECT DISTINCT "ITEMS"."LABEL" FROM "ITEMS" "#,
            r#"INNER JOIN "owners" ON "owners"."id" = "ITEMS"."OWNER_ID" "#,
            r#"WHERE "owners"."name" = ?1 COLLATE NOCASE ORDER BY "ITEMS"."LABEL""#,
        )
    );
}

#[test]
fn compiled_statements_run() {
    let db = seeded();
    // the trigger file loaded too: it counted Ada's two items
    let count: i64 = db
        .query_row("SELECT item_count FROM owners WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 2);

    // a returned-only join keeps the ownerless cup; "INK" hides "Ink"
    let others = rows(&db, &OtherItems { hidden: "INK" }, |r| {
        Ok((
            r.get::<_, String>("LABEL")?,
            r.get::<_, Option<String>>("owners.name")?,
        ))
    });
    assert_eq!(
        others,
        [
            ("cup".to_string(), None),
            ("pen".to_string(), Some("Ada".to_string()))
        ]
    );

    let labels = rows(
        &db,
        &ItemsOf {
            owner: "ada".to_string(),
        },
        |r| r.get::<_, String>(0),
    );
    assert_eq!(labels, ["Ink", "pen"]);
}
