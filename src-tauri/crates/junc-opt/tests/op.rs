// tests/op.rs
//
// An op that is a Select with nothing else to run: its fields are the row.
use junc_opt::{FromRow, Op, Select, Update};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

trait DbStatement {
    const SQL: &'static str;
    type Row;
    fn params(&self) -> Vec<Box<dyn rusqlite::ToSql + '_>>;
}

macro_rules! register_op {
    (ty: $ty:ident, $($rest:tt)*) => {
        impl $ty {
            // without the spaces and line breaks `stringify!` adds
            fn op() -> String {
                stringify!($($rest)*).split_whitespace().collect()
            }
        }
    };
}

/// Every owner with its item count.
#[derive(Op, Select, Serialize, JsonSchema, TS)]
#[op(GET "/api/owners", remote = Read, reply = Owners { owners })]
#[schema("tests/schema_dir")]
#[table("owners")]
#[order_by("name DESC")]
#[serde(rename_all = "UPPERCASE")]
struct OwnerList {
    #[column("name")]
    owner: String,
    #[expr("item_count * 10")]
    tens: i64,
}

#[derive(FromRow)]
#[table("owners")]
#[schema("tests/schema_dir")]
struct Renamed {
    name: String,
}

/// Rename an owner.
#[derive(Op, Update)]
#[op(POST "/api/owners/{id}/name", verb = rename)]
#[schema("tests/schema_dir")]
#[table("owners")]
#[row(Renamed)]
struct OwnerRename {
    #[key]
    id: i64,
    name: String,
}

/// Every owner, by the derives alone.
#[derive(Op, Select, Serialize, JsonSchema, TS)]
#[op(GET "/api/owners", remote = Read)]
#[schema("tests/schema_dir")]
#[table("owners")]
#[limit(1)]
struct Owner {
    name: String,
}

#[test]
fn an_op_without_run_runs_its_select_and_returns_its_fields() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("schema_dir/owners.sql"))
        .unwrap();
    db.execute_batch("INSERT INTO owners (name, item_count) VALUES ('a', 1), ('b', 2)")
        .unwrap();
    let rows = OwnerList::every(&db).unwrap();
    assert_eq!(rows[0].owner, "b");
    assert_eq!(rows[1].tens, 10);
    assert!(rows[0].params().is_empty());
    let names: Vec<String> = Owner::every(&db)
        .unwrap()
        .into_iter()
        .map(|o| o.name)
        .collect();
    assert_eq!(names, ["a"]);
    assert!(Owner::op().contains("verb:\"list\"") && Owner::op().contains("every"));
    let rename = OwnerRename {
        id: 2,
        name: "c".into(),
    };
    let renamed = db.query_row(
        OwnerRename::SQL,
        rusqlite::params_from_iter(rename.params()),
        |r| Renamed::try_from(r),
    );
    assert_eq!(renamed.unwrap().name, "c");
    assert!(OwnerRename::op().contains("row(\"owner\",id)"));
    for part in ["noun:\"owner\"", "params:none", "every", "Owners"] {
        assert!(
            OwnerList::op().contains(part),
            "{part} missing: {}",
            OwnerList::op()
        );
    }
}

/// Each owner, and whether it has two items or more.
#[derive(Op, Select, Serialize, JsonSchema, TS)]
#[op(GET "/api/owners/busy", remote = Read)]
#[schema("tests/schema_dir")]
#[table("owners")]
#[order_by("name")]
#[bind(least = 2)]
struct OwnerBusy {
    name: String,
    #[expr("item_count >= :least")]
    busy: bool,
}

#[test]
fn a_row_that_binds_binds_itself() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("schema_dir/owners.sql"))
        .unwrap();
    db.execute_batch("INSERT INTO owners (name, item_count) VALUES ('a', 1), ('b', 2)")
        .unwrap();
    let rows = OwnerBusy::every(&db).unwrap();
    let busy: Vec<(&str, bool)> = rows.iter().map(|r| (r.name.as_str(), r.busy)).collect();
    assert_eq!(busy, [("a", false), ("b", true)]);
    let params = rusqlite::params_from_iter(rows[0].params());
    let mut stmt = db.prepare(OwnerBusy::SQL).unwrap();
    assert_eq!(
        stmt.query_map(params, |r| OwnerBusy::try_from(r))
            .unwrap()
            .count(),
        2
    );
    assert!(OwnerBusy::op().contains("every"));
}
