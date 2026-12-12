//! ALTER ADD/DROP COLUMN replay next to the strict row arms of the WAL replay
//! fix (PR #297 review): checkpointed rows, a logged delete, an update and a
//! bulk delete, an ALTER, more writes, then a crash or a ROLLBACK. Recovery
//! must come back with exactly the committed row set.

use powdb_storage::catalog::Catalog;
use powdb_storage::types::{ColumnDef, RowId, Schema, TypeId, Value};
use std::path::Path;

fn col(name: &str, type_id: TypeId, position: u16) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        type_id,
        required: false,
        position,
    }
}

fn schema() -> Schema {
    Schema {
        table_name: "users".into(),
        columns: vec![col("id", TypeId::Int, 0), col("name", TypeId::Str, 1)],
    }
}

fn ids(cat: &Catalog) -> Vec<i64> {
    let mut ids: Vec<i64> = cat
        .scan("users")
        .unwrap()
        .map(|item| match item.unwrap().1[0] {
            Value::Int(id) => id,
            ref other => panic!("expected an Int id, got {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

fn run(dir: &Path, add: bool, rollback: bool) -> Vec<i64> {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(schema()).unwrap();
    let rids: Vec<RowId> = (0..300)
        .map(|id| {
            cat.insert(
                "users",
                &vec![Value::Int(id), Value::Str("x".repeat((id % 50) as usize))],
            )
            .unwrap()
        })
        .collect();
    cat.commit_autocommit().unwrap();
    cat.checkpoint().unwrap();
    cat.delete("users", rids[7]).unwrap();
    cat.update(
        "users",
        rids[9],
        &vec![Value::Int(9), Value::Str("y".repeat(200))],
    )
    .unwrap();
    cat.delete_many("users", &rids[100..120]).unwrap();
    cat.commit_autocommit().unwrap();
    let width = if add {
        cat.alter_table_add_column("users", col("extra", TypeId::Int, 2))
            .unwrap();
        3
    } else {
        cat.alter_table_drop_column("users", "name").unwrap();
        1
    };
    let row = |id: i64| {
        let mut row = vec![Value::Int(id)];
        row.resize(width, Value::Empty);
        row
    };
    cat.insert("users", &row(1000)).unwrap();
    cat.commit_autocommit().unwrap();
    if rollback {
        cat.begin_transaction().unwrap();
        cat.insert("users", &row(1001)).unwrap();
        cat.rollback_to_last_sync().expect("rollback after ALTER");
        return ids(&cat);
    }
    std::mem::forget(cat); // kill -9
    ids(&Catalog::open(dir).expect("reopen after ALTER + crash"))
}

fn expected() -> Vec<i64> {
    let mut ids: Vec<i64> = (0..300)
        .filter(|id| *id != 7 && !(100..120).contains(id))
        .collect();
    ids.push(1000);
    ids
}

#[test]
fn crash_after_add_column() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(run(dir.path(), true, false), expected());
}

#[test]
fn crash_after_drop_column() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(run(dir.path(), false, false), expected());
}

#[test]
fn rollback_after_add_column() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(run(dir.path(), true, true), expected());
}

#[test]
fn rollback_after_drop_column() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(run(dir.path(), false, true), expected());
}
