// tests/compiled.rs
//
// Without #[dynamic], the derives write their SQL while compiling.
// The schema here is a directory, one file per table.
use junc_opt::{Delete, FromRow, Insert, Select, Update};
use rusqlite::{Connection, Row};

trait DbStatement {
    const SQL: &'static str;
    type Row;
    fn params(&self) -> Vec<Box<dyn rusqlite::ToSql + '_>>;
    fn list<T: std::fmt::Debug>(list: &[T]) -> String {
        format!("{list:?}")
    }
}

trait DbCommand {
    type Row;
    fn statement(&self) -> (String, sea_query::Values);
}

fn rows<S: DbStatement, T>(
    db: &Connection,
    statement: &S,
    map: impl FnMut(&Row) -> rusqlite::Result<T>,
) -> Vec<T> {
    db.prepare(S::SQL)
        .unwrap()
        .query_map(rusqlite::params_from_iter(statement.params()), map)
        .unwrap()
        .map(Result::unwrap)
        .collect()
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
    #[skip]
    _unused: bool,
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

// and here adds a bound step, a value no field holds
#[derive(Insert)]
#[schema("tests/schema_dir")]
#[table("owners")]
#[on_conflict("id", "item_count = item_count + :step")]
#[bind(step = 5)]
struct BumpOwner<'a> {
    id: i64,
    name: &'a str,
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

// the items of an ATTACHed database whose owner is here, under their id here
#[derive(Insert)]
#[schema("tests/schema_dir", "tests/attached.sql")]
#[table("ITEMS")]
#[from("other.ITEMS", "LABEL")]
#[join("owner_map", "owner_map.theirs", "OWNER_ID")]
#[set("OWNER_ID", "ours")]
#[filter("LABEL NOT IN (SELECT LABEL FROM main.ITEMS)")]
struct TheirItems;

#[derive(Debug, PartialEq, FromRow)]
#[schema("tests/schema_dir")]
#[table("ITEMS")]
struct Item {
    label: String,
    owner_id: Option<i64>,
}

// one owner's items go to another, or to nobody, if there are any
#[derive(Update)]
#[schema("tests/schema_dir")]
#[table("ITEMS")]
#[row(Item)]
#[set("LABEL", "LABEL || :suffix")]
#[filter("LABEL <> :but")]
struct Handed<'a> {
    #[column("OWNER_ID")]
    to: Option<i64>,
    #[key]
    #[column("OWNER_ID")]
    from: i64,
    suffix: &'a str,
    but: &'a str,
}

// only what is given changes
#[derive(Update)]
#[dynamic]
#[schema("tests/schema_dir")]
#[table("owners")]
struct Edited<'a> {
    #[key]
    id: i64,
    name: Option<&'a str>,
    item_count: Option<i64>,
}

#[derive(Delete)]
#[schema("tests/schema_dir")]
#[table("ITEMS")]
#[filter("LABEL <> :but")]
struct Dropped<'a> {
    owner_id: i64,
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

// owners with more items than `least`, through tables of this statement
#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("owners")]
#[columns("name")]
#[with(
    "held",
    "SELECT OWNER_ID AS who, COUNT(*) AS n FROM ITEMS GROUP BY OWNER_ID"
)]
#[with("many", "SELECT who FROM held WHERE n > :least")]
#[filter("id IN (SELECT who FROM many)")]
struct Holders {
    least: i64,
}

// fields named other than their columns, and one that is nobody's
#[derive(Insert)]
#[schema("tests/schema_dir")]
#[table("ITEMS")]
struct Filed<'a> {
    #[column("LABEL")]
    title: &'a str,
    #[skip]
    _shelf: &'a str,
    #[column("OWNER_ID")]
    by: i64,
}

#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("owners")]
#[columns("name")]
#[filter("CAST(name AS BLOB) = :bytes")]
struct Spelled<'a> {
    bytes: &'a [u8],
}

// items with one of the labels, and the owner of the first of `beside` there is
#[derive(Select)]
#[schema("tests/schema_dir")]
#[table("ITEMS")]
#[columns("LABEL")]
struct Labelled<'a> {
    #[column("LABEL")]
    labels: &'a [&'a str],
    #[column("OWNER_ID")]
    #[first_of("ITEMS.LABEL")]
    beside: Vec<String>,
}

#[derive(Update)]
#[schema("tests/schema_dir")]
#[table("owners")]
struct Nicknamed<'a> {
    #[key]
    id: Vec<i64>,
    name: Option<&'a [&'a str]>,
}

// one owner's item count, as the trigger keeps it
fn count(db: &Connection, id: i64) -> i64 {
    db.query_row("SELECT item_count FROM owners WHERE id = ?", [id], |r| {
        r.get(0)
    })
    .unwrap()
}

fn seeded() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(concat!(
        include_str!("schema_dir/owners.sql"),
        include_str!("schema_dir/ITEMS.sql"),
        include_str!("schema_dir/0_count_trigger.sql"),
        include_str!("schema_dir/views/owned.sql"),
    ))
    .unwrap();
    let ada = NewOwner { name: "Ada" };
    db.execute(NewOwner::SQL, rusqlite::params_from_iter(ada.params()))
        .unwrap();
    for (label, owner) in [("pen", Some(1)), ("Ink", Some(1)), ("cup", None)] {
        let item = NewItem {
            label: label.to_string(),
            owner_id: owner,
        };
        db.execute(NewItem::SQL, rusqlite::params_from_iter(item.params()))
            .unwrap();
    }
    db
}

#[test]
fn compiled_statements_are_fixed_text() {
    assert_eq!(
        NewItem::SQL,
        r#"INSERT INTO "ITEMS" ("LABEL", "OWNER_ID") VALUES (?1, ?2)"#
    );
    assert_eq!(
        OtherItems::SQL,
        concat!(
            r#"SELECT DISTINCT "ITEMS"."LABEL", "owners"."name" AS "owners.name" FROM "ITEMS" "#,
            r#"LEFT JOIN "owners" ON "owners"."id" = "ITEMS"."OWNER_ID" "#,
            r#"WHERE "ITEMS"."LABEL" IS NOT ?1 COLLATE NOCASE ORDER BY "ITEMS"."LABEL""#,
        )
    );
    assert_eq!(
        ItemsOf::SQL,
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
    assert_eq!(count(&db, 1), 2);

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

    // a byte field binds as a BLOB
    let found = rows(&db, &Spelled { bytes: b"Ada" }, |r| r.get::<_, String>(0));
    assert_eq!(found, ["Ada"]);

    // a statement sees its own #[with] tables
    let holders = |least| rows(&db, &Holders { least }, |r| r.get::<_, String>(0));
    assert_eq!(holders(1), ["Ada"]);
    assert_eq!(holders(2), [""; 0]);

    let holding = |part, most| -> Vec<<Holding as DbStatement>::Row> {
        rows(
            &db,
            &Holding {
                _unused: true,
                part,
                most,
            },
            |r| r.try_into(),
        )
    };
    let row = |label: &str| (label.to_string(), "A".to_string());
    assert_eq!(holding("n", 9), [row("pen"), row("Ink")]);
    assert_eq!(holding("n", 1), [row("pen")]);
    assert_eq!(holding("cup", 9), []);
}

#[test]
fn an_insert_fills_the_columns_its_fields_name() {
    let db = seeded();
    let filed = Filed {
        title: "map",
        _shelf: "top",
        by: 1,
    };
    let params = rusqlite::params_from_iter(filed.params());
    assert_eq!(db.execute(Filed::SQL, params), Ok(1));
    let item = db.query_row("SELECT * FROM ITEMS ORDER BY ID DESC", [], |r| {
        Item::try_from(r)
    });
    let expected = Item {
        label: "map".to_string(),
        owner_id: Some(1),
    };
    assert_eq!(item, Ok(expected));
}

#[test]
fn lists_bind_whole_and_filter_by_each_value() {
    let db = seeded();
    let labelled = |beside: &[&str]| {
        let beside = beside.iter().map(|label| label.to_string()).collect();
        let labels = &["cup", "pen"];
        rows(&db, &Labelled { labels, beside }, |r| r.get::<_, String>(0))
    };
    assert_eq!(labelled(&["none", "Ink"]), ["pen"]);
    // the first is the cup, which nobody owns
    assert_eq!(labelled(&["cup", "Ink"]), [""; 0]);
    assert_eq!(labelled(&[]), [""; 0]);

    let nicknamed = Nicknamed {
        id: vec![1, 9],
        name: Some(&["Ada", "A"]),
    };
    let params = rusqlite::params_from_iter(nicknamed.params());
    assert_eq!(db.execute(Nicknamed::SQL, params), Ok(1));
    let stored: String = db
        .query_row("SELECT name FROM owners", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stored, r#"["Ada", "A"]"#);
}

#[test]
fn an_upsert_binds_what_its_conflict_uses() {
    let db = seeded();
    let bump = BumpOwner { id: 9, name: "Zed" };
    // the bind is no inserted column: id and name, then its own `?3`
    assert!(
        BumpOwner::SQL.contains("VALUES (?1, ?2) ON CONFLICT"),
        "{}",
        BumpOwner::SQL
    );
    assert_eq!(bump.params().len(), 3);
    for _ in 0..2 {
        db.execute(BumpOwner::SQL, rusqlite::params_from_iter(bump.params()))
            .unwrap();
    }
    assert_eq!(count(&db, 9), 5);
}

#[test]
fn written_inserts_run() {
    let db = seeded();
    let run = |sql: &str, params: Vec<Box<dyn rusqlite::ToSql + '_>>| {
        db.execute(sql, rusqlite::params_from_iter(params))
    };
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

#[test]
fn rows_come_from_an_attached_database() {
    let db = seeded();
    db.execute_batch(include_str!("attached.sql")).unwrap();
    db.execute_batch(
        "INSERT INTO other.ITEMS (LABEL, OWNER_ID) VALUES ('lamp', 7), ('rug', 8);
         INSERT INTO owner_map VALUES (7, 1);",
    )
    .unwrap();
    assert_eq!(db.execute(TheirItems::SQL, []), Ok(1));
    assert_eq!(db.execute(TheirItems::SQL, []), Ok(0));
    let owner: i64 = db
        .query_row(
            "SELECT OWNER_ID FROM main.ITEMS WHERE LABEL = 'lamp'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(owner, 1);
}

#[test]
fn updates_change_the_rows_their_keys_and_filters_keep() {
    let db = seeded();
    let handed = Handed {
        to: None,
        from: 1,
        suffix: "!",
        but: "Ink",
    };
    let item = |label: &str, owner_id| Item {
        label: label.to_string(),
        owner_id,
    };
    let changed = rows(&db, &handed, |r| Item::try_from(r));
    assert_eq!(changed, [item("pen!", None)]);
    assert_eq!(rows(&db, &handed, |r| Item::try_from(r)), []);

    let edit = |name, item_count| {
        let id = 1;
        Edited {
            id,
            name,
            item_count,
        }
        .statement()
    };
    assert_eq!(edit(None, None).0, "");
    let (sql, values) = edit(None, Some(7));
    assert_eq!(values.0, [7i64.into(), 1i64.into()]);
    assert_eq!(db.execute(&sql, [7, 1]), Ok(1));
    let (sql, values) = edit(Some("Eve"), None);
    assert_eq!(values.0, ["Eve".into(), 1i64.into()]);
    assert_eq!(db.execute(&sql, ("Eve", 1)), Ok(1));
    let owner: (String, i64) = db
        .query_row("SELECT name, item_count FROM owners", [], |r| r.try_into())
        .unwrap();
    assert_eq!(owner, ("Eve".to_string(), 7));
}

#[test]
fn deletes_drop_the_rows_their_fields_and_filters_keep() {
    let db = seeded();
    let dropped = Dropped {
        owner_id: 1,
        but: "pen",
    };
    let run = || db.execute(Dropped::SQL, rusqlite::params_from_iter(dropped.params()));
    assert_eq!(run(), Ok(1));
    assert_eq!(run(), Ok(0));
    let left: i64 = db
        .query_row("SELECT COUNT(*) FROM ITEMS", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 2);
}
