//! Replay of `alter drop column` on a table with no rows.
//!
//! A drop shifts every column after the dropped one, and the heap rewrite is
//! where each surviving index re-reads its column position by name. Replay
//! used to run that rewrite only when the table had rows, so after a crash
//! (or a failed catalog write) between the drop's log append and its catalog
//! save, the reopened table kept an index on the dropped column and the other
//! indexes on their old positions. The next insert then panicked.

use powdb_storage::catalog::{Catalog, IndexKeySource};
use powdb_storage::types::{ColumnDef, Schema, TypeId, Value};
use std::panic::{catch_unwind, AssertUnwindSafe};

fn col(name: &str, type_id: TypeId, required: bool, position: u16) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        type_id,
        required,
        position,
    }
}

fn column_indexes(cat: &Catalog, table: &str) -> Vec<String> {
    let mut names: Vec<String> = cat
        .index_metadata(table)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|index| match index.source {
            IndexKeySource::Column { column } => Some(column),
            _ => None,
        })
        .collect();
    names.sort();
    names
}

#[test]
fn replayed_drop_column_on_an_empty_table_moves_the_other_indexes() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(Schema {
            table_name: "T".into(),
            columns: vec![
                col("id", TypeId::Int, true, 0),
                col("gone", TypeId::Int, false, 1),
                col("c", TypeId::Int, false, 2),
            ],
        })
        .unwrap();
        cat.create_index("T", "gone").unwrap();
        cat.create_index_unique("T", "c", true).unwrap();
        // Make the drop's catalog save fail after its WAL record is logged,
        // so only replay can finish the statement.
        let blocker = dir.path().join("catalog.bin.tmp");
        std::fs::create_dir(&blocker).unwrap();
        assert!(cat.alter_table_drop_column("T", "gone").is_err());
        std::fs::remove_dir(&blocker).unwrap();
        // Simulate a crash: no Drop, so no checkpoint.
        std::mem::forget(cat);
    }

    let mut cat = Catalog::open(dir.path()).expect("reopen after the failed drop");
    let columns: Vec<String> = cat
        .schema("T")
        .unwrap()
        .columns
        .iter()
        .map(|c| c.name.clone())
        .collect();
    assert_eq!(columns, vec!["id".to_string(), "c".to_string()]);
    assert_eq!(column_indexes(&cat, "T"), vec!["c".to_string()]);

    let inserted = catch_unwind(AssertUnwindSafe(|| {
        cat.insert("T", &vec![Value::Int(1), Value::Int(30)])
    }));
    assert!(
        matches!(inserted, Ok(Ok(_))),
        "insert after the replayed drop must succeed"
    );
    cat.commit_autocommit().unwrap();
    assert!(cat
        .index_lookup("T", "c", &Value::Int(30))
        .unwrap()
        .is_some());
    assert!(cat
        .index_lookup("T", "c", &Value::Int(1))
        .unwrap()
        .is_none());
}
