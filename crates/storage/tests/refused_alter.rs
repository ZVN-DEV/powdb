//! ENG-9348: a refused `alter add required` column (the table has rows, so
//! there is nothing to backfill) was logged before it was refused. The next
//! crash or statement rollback replayed it, adding the refused column and
//! rewriting the heap under rows written in the old layout, so every later
//! read of the table panicked. Every ALTER refusal now happens before the WAL
//! is written.

use powdb_storage::catalog::Catalog;
use powdb_storage::types::{ColumnDef, Schema, TypeId, Value};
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

fn wal_len(dir: &Path) -> u64 {
    std::fs::metadata(dir.join("wal.log")).unwrap().len()
}

fn schema_v1() -> Schema {
    Schema {
        table_name: "T".into(),
        columns: vec![
            col("id", TypeId::Int, true, 0),
            col("name", TypeId::Str, true, 1),
        ],
    }
}

fn row_v1(id: i64) -> Vec<Value> {
    vec![Value::Int(id), Value::Str(format!("name_{id:0>20}"))]
}

fn ids_of(scanned: Vec<Vec<Value>>) -> Vec<i64> {
    let mut ids: Vec<i64> = scanned
        .into_iter()
        .map(|r| match r[0] {
            Value::Int(i) => i,
            ref other => panic!("id is not an int: {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// Rows 0..=3 committed (0..=2 checkpointed), a refused required column, then
/// row 4 written after the refusal in the old layout. Also returns how many
/// bytes the refused ALTER added to the WAL.
fn refused_add_required_then_more_rows(dir: &Path) -> (Catalog, u64) {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(schema_v1()).unwrap();
    for id in 0..3 {
        cat.insert("T", &row_v1(id)).unwrap();
    }
    cat.commit_autocommit().unwrap();
    cat.checkpoint().unwrap();
    cat.insert("T", &row_v1(3)).unwrap();
    cat.commit_autocommit().unwrap();

    let before = wal_len(dir);
    let refused = cat.alter_table_add_column("T", col("x", TypeId::Int, true, 2));
    let error = refused.expect_err("a required column on a non-empty table is refused");
    assert!(
        error.to_string().contains("cannot add required column 'x'"),
        "unexpected refusal: {error}"
    );
    let logged = wal_len(dir) - before;
    assert_eq!(columns(&cat, "T"), vec!["id", "name"]);

    cat.insert("T", &row_v1(4)).unwrap();
    cat.commit_autocommit().unwrap();
    (cat, logged)
}

#[test]
fn a_refused_add_required_column_does_not_write_the_wal() {
    let dir = tempfile::tempdir().unwrap();
    let (_cat, logged) = refused_add_required_then_more_rows(dir.path());
    assert_eq!(logged, 0, "a refused ALTER must not write to the WAL");
}

#[test]
fn a_refused_add_required_column_stays_refused_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let (cat, _) = refused_add_required_then_more_rows(dir.path());
    std::mem::forget(cat); // kill -9
    let cat = Catalog::open(dir.path()).expect("reopen");
    assert_eq!(
        columns(&cat, "T"),
        vec!["id", "name"],
        "the refused column must not appear after recovery"
    );
    let scanned = rows(&cat, "T").expect("every row stays readable");
    assert_eq!(ids_of(scanned), vec![0, 1, 2, 3, 4]);
}

#[test]
fn a_refused_add_required_column_stays_refused_after_a_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let (mut cat, _) = refused_add_required_then_more_rows(dir.path());
    cat.begin_transaction().unwrap();
    cat.insert("T", &row_v1(5)).unwrap();
    let rolled_back = cat.rollback_to_last_sync();
    assert!(rolled_back.is_ok(), "rollback: {rolled_back:?}");
    assert_eq!(
        columns(&cat, "T"),
        vec!["id", "name"],
        "ROLLBACK must not apply a refused ALTER"
    );
    let scanned = rows(&cat, "T").expect("every row stays readable");
    assert_eq!(ids_of(scanned), vec![0, 1, 2, 3, 4]);
    // And the rolled-back state survives a crash on top.
    std::mem::forget(cat);
    let cat = Catalog::open(dir.path()).expect("reopen after rollback and crash");
    assert_eq!(columns(&cat, "T"), vec!["id", "name"]);
    assert_eq!(ids_of(rows(&cat, "T").unwrap()), vec![0, 1, 2, 3, 4]);
}

/// Every other ALTER refusal also happens before the WAL is written.
#[test]
fn other_refused_alters_do_not_write_the_wal() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    cat.create_table(schema_v1()).unwrap();
    cat.insert("T", &row_v1(1)).unwrap();
    cat.commit_autocommit().unwrap();
    let before = wal_len(dir.path());

    let refusals: Vec<(&str, std::io::Result<()>)> = vec![
        (
            "add an existing column",
            cat.alter_table_add_column("T", col("name", TypeId::Str, false, 2)),
        ),
        (
            "add a column with an invalid name",
            cat.alter_table_add_column("T", col("../x", TypeId::Int, false, 2)),
        ),
        (
            "add a column to a missing table",
            cat.alter_table_add_column("Nope", col("x", TypeId::Int, false, 0)),
        ),
        (
            "drop a missing column",
            cat.alter_table_drop_column("T", "nope"),
        ),
        (
            "drop a column of a missing table",
            cat.alter_table_drop_column("Nope", "id"),
        ),
    ];
    for (what, outcome) in refusals {
        assert!(outcome.is_err(), "{what} must be refused");
        assert_eq!(wal_len(dir.path()), before, "{what}: refused, but logged");
    }
    assert_eq!(columns(&cat, "T"), vec!["id", "name"]);
    std::mem::forget(cat);
    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(columns(&cat, "T"), vec!["id", "name"]);
    assert_eq!(ids_of(rows(&cat, "T").unwrap()), vec![1]);
}

/// A column that would leave no room for any row used to pass every check,
/// get logged, and then fail inside the backfill rewrite with the new column
/// already in the in-memory schema. It is refused up front now.
#[test]
fn an_add_column_that_leaves_no_room_for_a_row_is_refused_before_logging() {
    // The widest all-int schema whose empty row still fits a page.
    let mut fitting = 1usize;
    loop {
        let schema = int_schema(fitting + 1);
        let empty = vec![Value::Empty; fitting + 1];
        let size = powdb_storage::row::try_encode_row(&schema, &empty)
            .unwrap()
            .len();
        if size > powdb_storage::page::MAX_ROW_DATA_SIZE {
            break;
        }
        fitting += 1;
    }

    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    cat.create_table(int_schema(fitting)).unwrap();
    let mut row = vec![Value::Empty; fitting];
    row[0] = Value::Int(7);
    cat.insert("W", &row).unwrap();
    cat.commit_autocommit().unwrap();
    let before = wal_len(dir.path());
    let width_before = columns(&cat, "W").len();

    let error = cat
        .alter_table_add_column("W", col("one_more", TypeId::Int, false, fitting as u16))
        .expect_err("no room for a row");
    assert!(
        error.to_string().starts_with("cannot store any row of 'W'"),
        "unexpected refusal: {error}"
    );
    assert_eq!(wal_len(dir.path()), before, "refused, but logged");
    assert_eq!(columns(&cat, "W").len(), width_before);
    assert_eq!(rows(&cat, "W").expect("readable").len(), 1);

    std::mem::forget(cat);
    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(columns(&cat, "W").len(), width_before);
    assert_eq!(rows(&cat, "W").expect("readable after a crash").len(), 1);
}

fn int_schema(width: usize) -> Schema {
    Schema {
        table_name: "W".into(),
        columns: (0..width)
            .map(|i| col(&format!("c{i}"), TypeId::Int, i == 0, i as u16))
            .collect(),
    }
}
