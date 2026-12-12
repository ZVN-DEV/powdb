//! ENG-9347: an ALTER stamped every heap page through the hot-page path, which
//! left the heap's last page as the hot page, and the next insert wrote its row
//! into the hot page whatever it was.
//!
//! - On a table that never held a row, that page is the superblock. Every
//!   later open failed with "bad heap superblock magic", a clean shutdown
//!   included.
//! - On a table whose last page held part of a large value (an overflow
//!   chain page), the row overwrote the chain and the value read back as
//!   "overflow chain corrupt".
//!
//! Create, alter, insert, then restart, for ADD and DROP COLUMN and for both a
//! clean close and a crash.

use powdb_storage::catalog::{Catalog, IndexKeySource};
use powdb_storage::types::{ColumnDef, RowId, Schema, TypeId, Value};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

fn col(name: &str, type_id: TypeId, required: bool, position: u16) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        type_id,
        required,
        position,
    }
}

fn columns(cat: &Catalog, table: &str) -> Vec<String> {
    cat.schema(table)
        .map(|s| s.columns.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default()
}

/// Every row of `table`, or the error or panic text if scanning fails.
fn rows(cat: &Catalog, table: &str) -> Result<Vec<Vec<Value>>, String> {
    match catch_unwind(AssertUnwindSafe(|| {
        cat.scan(table)
            .map_err(|e| e.to_string())?
            .map(|item| item.map(|(_, r)| r).map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, String>>()
    })) {
        Ok(result) => result,
        Err(panic) => Err(format!(
            "scan panicked: {}",
            panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default()
        )),
    }
}

#[derive(Clone, Copy, Debug)]
enum Alter {
    AddColumn,
    DropColumn,
}

#[derive(Clone, Copy, Debug)]
enum Close {
    Clean,
    Crash,
}

/// Create `T`, ALTER it before it ever holds a row, insert rows, close, and
/// reopen. Returns the reopened catalog and the RowIds the inserts got.
fn create_alter_insert_reopen(dir: &Path, alter: Alter, close: Close) -> (Catalog, Vec<RowId>) {
    let mut rids = Vec::new();
    {
        let mut cat = Catalog::create(dir).unwrap();
        let mut cols = vec![col("id", TypeId::Int, true, 0)];
        if matches!(alter, Alter::DropColumn) {
            cols.push(col("gone", TypeId::Str, false, 1));
        }
        cat.create_table(Schema {
            table_name: "T".into(),
            columns: cols,
        })
        .unwrap();
        match alter {
            Alter::AddColumn => cat
                .alter_table_add_column("T", col("extra", TypeId::Int, false, 1))
                .unwrap(),
            Alter::DropColumn => cat.alter_table_drop_column("T", "gone").unwrap(),
        }
        for id in 0..3 {
            let row = match alter {
                Alter::AddColumn => vec![Value::Int(id), Value::Int(id * 10)],
                Alter::DropColumn => vec![Value::Int(id)],
            };
            rids.push(cat.insert("T", &row).unwrap());
            cat.commit_autocommit().unwrap();
        }
        match close {
            Close::Clean => drop(cat),
            Close::Crash => std::mem::forget(cat),
        }
    }
    let cat = Catalog::open(dir).unwrap_or_else(|error| {
        panic!("{alter:?} then insert then {close:?} close: reopen failed: {error}")
    });
    (cat, rids)
}

fn assert_alter_on_empty_table_survives(alter: Alter, close: Close) {
    let dir = tempfile::tempdir().unwrap();
    let (cat, rids) = create_alter_insert_reopen(dir.path(), alter, close);
    for rid in &rids {
        assert!(
            rid.page_id >= 1,
            "{alter:?}/{close:?}: a row landed on the heap superblock at {rid:?}"
        );
    }
    let mut ids: Vec<Value> = rows(&cat, "T")
        .unwrap_or_else(|e| panic!("{alter:?}/{close:?}: scan failed: {e}"))
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
    ids.sort_by_key(|v| match v {
        Value::Int(i) => *i,
        _ => i64::MAX,
    });
    assert_eq!(ids, vec![Value::Int(0), Value::Int(1), Value::Int(2)]);
    match alter {
        Alter::AddColumn => assert_eq!(columns(&cat, "T"), vec!["id", "extra"]),
        Alter::DropColumn => assert_eq!(columns(&cat, "T"), vec!["id"]),
    }
    drop(cat);
    // And a second open, after the recovery or clean open above wrote back.
    Catalog::open(dir.path()).expect("second reopen");
}

#[test]
fn add_column_on_an_empty_table_then_insert_survives_a_clean_restart() {
    assert_alter_on_empty_table_survives(Alter::AddColumn, Close::Clean);
}

#[test]
fn add_column_on_an_empty_table_then_insert_survives_a_crash() {
    assert_alter_on_empty_table_survives(Alter::AddColumn, Close::Crash);
}

#[test]
fn drop_column_on_an_empty_table_then_insert_survives_a_clean_restart() {
    assert_alter_on_empty_table_survives(Alter::DropColumn, Close::Clean);
}

#[test]
fn drop_column_on_an_empty_table_then_insert_survives_a_crash() {
    assert_alter_on_empty_table_survives(Alter::DropColumn, Close::Crash);
}

/// The original report's shape: one insert after the ALTER and an explicit
/// checkpoint before the close.
#[test]
fn one_insert_after_add_column_on_an_empty_table_then_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(Schema {
            table_name: "T".into(),
            columns: vec![col("id", TypeId::Int, true, 0)],
        })
        .unwrap();
        cat.alter_table_add_column("T", col("extra", TypeId::Int, false, 1))
            .unwrap();
        let rid = cat.insert("T", &vec![Value::Int(1), Value::Empty]).unwrap();
        assert!(rid.page_id >= 1, "row landed on the superblock: {rid:?}");
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();
    }
    let cat = Catalog::open(dir.path()).expect("reopen after a clean close");
    assert_eq!(rows(&cat, "T").unwrap().len(), 1);
}

/// The same stamp also left the heap's *last* page hot, whatever it was. When
/// that page is an overflow-chain page (a large value spilled after the last
/// data page was allocated), the next insert wrote its row into the chain,
/// corrupting the large value and putting the row on a page no scan reads.
#[test]
fn an_alter_whose_last_page_is_an_overflow_page_keeps_inserts_off_it() {
    let dir = tempfile::tempdir().unwrap();
    let big = "v".repeat(6_000);
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(Schema {
            table_name: "T".into(),
            columns: vec![
                col("id", TypeId::Int, true, 0),
                col("body", TypeId::Str, false, 1),
            ],
        })
        .unwrap();
        cat.insert("T", &vec![Value::Int(1), Value::Str(big.clone())])
            .unwrap();
        cat.commit_autocommit().unwrap();
        cat.alter_table_add_column("T", col("extra", TypeId::Int, false, 2))
            .unwrap();
        for id in 2..5 {
            cat.insert("T", &vec![Value::Int(id), Value::Empty, Value::Int(id)])
                .unwrap();
            cat.commit_autocommit().unwrap();
        }
    }
    let cat = Catalog::open(dir.path()).expect("reopen");
    let mut found = rows(&cat, "T").expect("every row readable");
    found.sort_by_key(|r| match r[0] {
        Value::Int(i) => i,
        _ => i64::MAX,
    });
    let ids: Vec<Value> = found.iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        ids,
        vec![Value::Int(1), Value::Int(2), Value::Int(3), Value::Int(4)]
    );
    assert_eq!(found[0][1], Value::Str(big), "the spilled value survives");
}

/// Column-index names of `table`, in catalog order.
fn column_indexes(cat: &Catalog, table: &str) -> Vec<String> {
    cat.index_metadata(table)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|index| match index.source {
            IndexKeySource::Column { column } => Some(column),
            _ => None,
        })
        .collect()
}

/// A column drop skips the heap rewrite when the table has no rows, and the
/// rewrite is where every surviving index re-reads its column position by
/// name. Dropping `gone` moves `c` from position 2 to position 1, so `c`'s
/// index has to follow it even though nothing was rewritten.
#[test]
fn drop_column_on_an_empty_table_keeps_the_other_indexes_on_their_columns() {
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
        cat.alter_table_drop_column("T", "gone").unwrap();
        assert_eq!(
            column_indexes(&cat, "T"),
            vec!["c"],
            "the dropped column's index is gone before any reopen"
        );

        let inserted = catch_unwind(AssertUnwindSafe(|| {
            cat.insert("T", &vec![Value::Int(1), Value::Int(30)])
        }));
        match inserted {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("insert after the drop failed: {error}"),
            Err(_) => panic!("insert after the drop panicked: `c`'s index kept its old position"),
        }
        cat.commit_autocommit().unwrap();
        assert_eq!(
            cat.index_lookup("T", "c", &Value::Int(30)).unwrap(),
            Some(vec![Value::Int(1), Value::Int(30)]),
            "`c`'s index finds the row by its own value"
        );
        assert_eq!(
            cat.index_lookup("T", "c", &Value::Int(1)).unwrap(),
            None,
            "`c`'s index does not hold `id`'s value"
        );
    }
    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(column_indexes(&cat, "T"), vec!["c"]);
    assert_eq!(
        cat.index_lookup("T", "c", &Value::Int(30)).unwrap(),
        Some(vec![Value::Int(1), Value::Int(30)])
    );
}
