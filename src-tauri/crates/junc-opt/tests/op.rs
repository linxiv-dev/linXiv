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
    let mut stmt = db.prepare(OwnerList::SQL).unwrap();
    let rows: Vec<OwnerList> = stmt
        .query_map([], |r| r.try_into())
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows[0].owner, "b");
    assert_eq!(rows[1].tens, 10);
    assert!(rows[0].params().is_empty());
    let mut stmt = db.prepare(Owner::SQL).unwrap();
    let owners = stmt.query_map([], |r| Owner::try_from(r)).unwrap();
    let names: Vec<String> = owners.map(|o| o.unwrap().name).collect();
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
