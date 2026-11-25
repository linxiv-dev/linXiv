// tests/from_row.rs
//
// FromRow reads a struct from a row; #[row] gives Select that struct's columns.
use junc_opt::{FromRow, Insert, Select};
use rusqlite::Connection;
use rusqlite::types::{FromSql, FromSqlResult, ValueRef};

trait DbStatement {
    const SQL: &'static str;
    type Row;
    fn params(&self) -> Vec<Box<dyn rusqlite::ToSql + '_>>;
}

fn or_zero(value: ValueRef<'_>) -> FromSqlResult<i64> {
    Ok(Option::column_result(value)?.unwrap_or(0))
}

#[derive(FromRow, Debug, PartialEq)]
#[schema("tests/schema_dir")]
#[table("items")]
struct Item {
    #[column("label")]
    name: String,
    #[from_sql(or_zero)]
    owner_id: i64,
    #[skip]
    tags: Vec<String>,
}

#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("ITEMS")]
#[row(Item)]
#[order_by("LABEL")]
struct ItemsOf<'a> {
    #[column("owners.name")]
    owner: &'a str,
}

// any query's row: the columns are found by name, whatever their order
#[derive(FromRow, Debug, PartialEq)]
struct Owned {
    count: i64,
    owner: Option<String>,
}

// the flattened struct's columns come along
#[derive(FromRow, Debug, PartialEq)]
struct Counted {
    #[serde(flatten)]
    item: Item,
    count: i64,
}

// another table's column and a computed one, for a Select that joins the table
#[derive(FromRow, Debug, PartialEq)]
#[schema("tests/schema_dir")]
#[table("items")]
struct Labelled {
    #[serde(flatten)]
    item: Item,
    #[column("owners.name")]
    owner: String,
    #[expr("length(LABEL)")]
    size: i64,
}

#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("items")]
#[row(Labelled)]
#[join("owners", "owners.id", "items.owner_id")]
#[order_by("label DESC")]
struct AllOwned;

#[derive(Insert)]
#[schema("tests/schema_dir")]
#[table("items")]
#[row(Item)]
struct NewItem<'a> {
    label: &'a str,
}

#[test]
fn rows_become_structs() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE owners (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE ITEMS (LABEL, OWNER_ID);
         INSERT INTO owners VALUES (1, 'Ada');
         INSERT INTO ITEMS VALUES ('pen', 1), ('Ink', 1), ('cup', NULL);",
    )
    .unwrap();

    assert_eq!(
        ItemsOf::SQL,
        concat!(
            r#"SELECT DISTINCT "ITEMS"."LABEL", "ITEMS"."OWNER_ID" FROM "ITEMS" "#,
            r#"INNER JOIN "owners" ON "owners"."id" = "ITEMS"."OWNER_ID" "#,
            r#"WHERE "owners"."name" = ?1 ORDER BY "ITEMS"."LABEL""#,
        )
    );
    let first: <ItemsOf as DbStatement>::Row = db
        .query_row(
            ItemsOf::SQL,
            rusqlite::params_from_iter(ItemsOf { owner: "Ada" }.params()),
            |r| r.try_into(),
        )
        .unwrap();
    let item = |name: &str, owner_id| Item {
        name: name.to_string(),
        owner_id,
        tags: Vec::new(),
    };
    assert_eq!(first, item("Ink", 1));

    let all = format!("SELECT {} FROM ITEMS WHERE LABEL = ?", Item::COLUMNS);
    let cup: Item = db.query_row(&all, ["cup"], |r| r.try_into()).unwrap();
    assert_eq!(cup, item("cup", 0));
    let counted: Counted = db
        .query_row(
            &format!(
                "SELECT {} FROM ITEMS, (SELECT COUNT(*) AS count FROM ITEMS) WHERE LABEL = 'cup'",
                Counted::COLUMNS
            ),
            [],
            |r| r.try_into(),
        )
        .unwrap();
    assert_eq!(
        counted,
        Counted {
            item: item("cup", 0),
            count: 3
        }
    );
    let owned: Vec<Labelled> = db
        .prepare(AllOwned::SQL)
        .unwrap()
        .query_map([], |r| r.try_into())
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let labelled = |name: &str| Labelled {
        item: item(name, 1),
        owner: "Ada".to_string(),
        size: 3,
    };
    assert_eq!(owned, [labelled("pen"), labelled("Ink")]);
    let new = NewItem { label: "mug" };
    let mug: <NewItem as DbStatement>::Row = db
        .query_row(
            NewItem::SQL,
            rusqlite::params_from_iter(new.params()),
            |r| r.try_into(),
        )
        .unwrap();
    assert_eq!(mug, item("mug", 0));
    db.execute("UPDATE ITEMS SET OWNER_ID = 'x'", []).unwrap();
    let bad: rusqlite::Result<Item> = db.query_row(&all, ["cup"], |r| r.try_into());
    assert!(matches!(
        bad,
        Err(rusqlite::Error::InvalidColumnType(1, ..))
    ));

    let owned: Owned = db
        .query_row(
            "SELECT NULL AS OWNER, COUNT(*) AS count FROM ITEMS",
            [],
            |r| r.try_into(),
        )
        .unwrap();
    assert_eq!(
        owned,
        Owned {
            count: 4,
            owner: None
        }
    );
}
