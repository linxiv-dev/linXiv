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

// a view: the labels holding `part`, `most` at a time, with their owner's initial
#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("owned")]
#[columns("label", "substr(owner, 1, 1)")]
#[row((String, String))]
#[filter("instr(label, :part) > 0 AND label <> ':part'")]
#[order_by("label COLLATE NOCASE DESC")]
struct Holding<'a> {
    part: &'a str,
    #[limit]
    most: i64,
}

// how many items each owner has, most first
#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("ITEMS")]
#[columns("OWNER_ID", "COUNT(*)")]
#[row((Option<i64>, i64))]
#[group_by("OWNER_ID")]
#[order_by("COUNT(*) DESC")]
struct CountsByOwner;

// saving an owner again keeps its count and takes the new name
#[derive(Insert)]
#[schema("tests/schema_dir")]
#[table("owners")]
#[on_conflict("ID")]
struct SaveOwner<'a> {
    id: i64,
    name: &'a str,
}

// and here only counts it once more
#[derive(Insert)]
#[schema("tests/schema_dir")]
#[table("owners")]
#[set("name", "upper(:called)")]
#[on_conflict("id", "item_count = item_count + 1")]
struct CountOwner<'a> {
    id: i64,
    called: &'a str,
}

// a thing for every owner but one, unless its id is taken
#[derive(Insert)]
#[schema("tests/schema_dir")]
#[table("items")]
#[or_ignore]
#[from("owners")]
#[set("ID", "id + :after")]
#[set("OWNER_ID", "id")]
#[set("LABEL", ":what || ' of ' || name")]
#[filter("name <> :but")]
struct ThingPerOwner<'a> {
    after: i64,
    what: &'a str,
    but: &'a str,
}

#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("sqlite_master")]
#[columns("name")]
struct NamesOf<'a> {
    #[column("type")]
    kind: &'a str,
}

fn seeded() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("schema_dir/owners.sql"))
        .unwrap();
    db.execute_batch(include_str!("schema_dir/ITEMS.sql"))
        .unwrap();
    db.execute_batch(include_str!("schema_dir/0_count_trigger.sql"))
        .unwrap();
    db.execute_batch(include_str!("schema_dir/views/owned.sql"))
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

    let holding = |part, most| -> Vec<<Holding as DbStatement>::Row> {
        rows(&db, &Holding { part, most }, |r| r.try_into())
    };
    let row = |label: &str| (label.to_string(), "A".to_string());
    assert_eq!(holding("n", 9), [row("pen"), row("Ink")]);
    assert_eq!(holding("n", 1), [row("pen")]);
    assert_eq!(holding("cup", 9), []);
}

#[test]
fn written_inserts_run() {
    let db = seeded();
    let run = |sql: &str, params: Vec<&dyn rusqlite::ToSql>| db.execute(sql, params.as_slice());
    let owners = || -> Vec<(i64, String, i64)> {
        let mut stmt = db.prepare("SELECT * FROM owners ORDER BY id").unwrap();
        let found = stmt.query_map([], |r| r.try_into()).unwrap();
        found.map(Result::unwrap).collect()
    };

    let save = SaveOwner { id: 1, name: "Eve" };
    run(SaveOwner::SQL, save.params()).unwrap();
    for id in [1, 2] {
        let count = CountOwner { id, called: "Bob" };
        run(CountOwner::SQL, count.params()).unwrap();
    }
    let expected = [(1, "Eve".to_string(), 3), (2, "BOB".to_string(), 0)];
    assert_eq!(owners(), expected);

    // the cup has the id Eve's would get; the second time Bob's is taken too
    let mut things = ThingPerOwner {
        after: 2,
        what: "cup",
        but: "nobody",
    };
    assert_eq!(run(ThingPerOwner::SQL, things.params()), Ok(1));
    assert_eq!(run(ThingPerOwner::SQL, things.params()), Ok(0));
    (things.after, things.but) = (10, "BOB");
    assert_eq!(run(ThingPerOwner::SQL, things.params()), Ok(1));
    let label: String = db
        .query_row("SELECT LABEL FROM items WHERE ID = 4", [], |r| r.get(0))
        .unwrap();
    assert_eq!(label, "cup of BOB");

    let counts: Vec<(Option<i64>, i64)> = rows(&db, &CountsByOwner, |r| r.try_into());
    assert_eq!(counts[0], (Some(1), 3));
    assert_eq!(counts.len(), 3);

    let views = rows(&db, &NamesOf { kind: "view" }, |r| r.get::<_, String>(0));
    assert_eq!(views, ["owned"]);
}
