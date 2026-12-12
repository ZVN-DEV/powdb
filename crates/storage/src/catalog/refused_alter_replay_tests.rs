//! ENG-9354: a log written by v0.30.0 can hold an `alter add required`
//! column that its statement refused. v0.30.0 appended the record, then
//! refused the column because the table had rows, and kept the handle usable,
//! so rows written after it stayed in the old layout. Replay applied the
//! record: the column appeared in the schema, and every read of the rows
//! written after it aborted in the row decoder. Replay now skips such a
//! record, and still applies every required column a statement really added.
//!
//! The record is written the way v0.30.0 wrote it: appended and flushed with
//! nothing else changed. A crash is a leaked handle, as in the rest of this
//! crate's recovery tests.

use super::*;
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

fn t_schema() -> Schema {
    Schema {
        table_name: "T".into(),
        columns: vec![
            col("id", TypeId::Int, true, 0),
            col("note", TypeId::Str, false, 1),
            col("n", TypeId::Int, false, 2),
        ],
    }
}

fn t_row(id: i64) -> Row {
    vec![
        Value::Int(id),
        Value::Str(format!("note {id}")),
        Value::Int(id * 10),
    ]
}

fn required_x() -> ColumnDef {
    col("x", TypeId::Int, true, 3)
}

fn create_t(dir: &Path) -> Catalog {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(t_schema()).unwrap();
    cat.create_index_unique("T", "id", true).unwrap();
    cat.create_index("T", "n").unwrap();
    cat
}

fn insert_committed(cat: &mut Catalog, id: i64) -> RowId {
    let rid = cat.insert("T", &t_row(id)).unwrap();
    cat.commit_autocommit().unwrap();
    rid
}

/// What v0.30.0's `alter_table_add_column` left behind when it refused a
/// required column for a table with rows: the record in the log, and nothing
/// else changed.
fn log_refused_add_required_like_v030(cat: &mut Catalog) {
    assert!(cat.get_table("T").unwrap().heap.has_rows().unwrap());
    let payload = encode_ddl_alter_add_column("T", &required_x());
    cat.wal
        .append(0, WalRecordType::DdlAddColumn, &payload)
        .unwrap();
    cat.wal.flush().unwrap();
}

fn column_names(cat: &Catalog) -> Vec<String> {
    cat.schema("T")
        .map(|s| s.columns.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default()
}

/// Every row of `T` sorted by id, or the error or panic text if the scan
/// fails.
fn sorted_rows(cat: &Catalog) -> Result<Vec<Row>, String> {
    let scanned = catch_unwind(AssertUnwindSafe(|| {
        cat.scan("T")
            .map_err(|e| e.to_string())?
            .map(|item| item.map(|(_, row)| row).map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, String>>()
    }));
    let mut rows = match scanned {
        Ok(result) => result?,
        Err(panic) => {
            return Err(format!(
                "scan panicked: {}",
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default()
            ))
        }
    };
    rows.sort_by_key(|row| match row[0] {
        Value::Int(id) => id,
        _ => i64::MIN,
    });
    Ok(rows)
}

/// Open `dir` twice, leaking each handle as a crash would, and check that
/// `T` has its original three columns and exactly the rows `ids`, each
/// readable through both indexes.
fn reopen_twice_expecting_old_schema(dir: &Path, ids: &[i64], ctx: &str) {
    for open in 1..=2 {
        let ctx = format!("{ctx}, open {open}");
        let cat = Catalog::open(dir).unwrap_or_else(|error| panic!("{ctx}: open failed: {error}"));
        assert_eq!(
            column_names(&cat),
            vec!["id", "note", "n"],
            "{ctx}: the refused column must not appear"
        );
        let rows = sorted_rows(&cat).unwrap_or_else(|e| panic!("{ctx}: {e}"));
        let expected: Vec<Row> = ids.iter().map(|&id| t_row(id)).collect();
        assert_eq!(rows, expected, "{ctx}: rows");
        for &id in ids {
            assert_eq!(
                cat.index_lookup("T", "id", &Value::Int(id)).unwrap(),
                Some(t_row(id)),
                "{ctx}: unique index lookup of {id}"
            );
            assert_eq!(
                cat.index_lookup("T", "n", &Value::Int(id * 10)).unwrap(),
                Some(t_row(id)),
                "{ctx}: index lookup of n = {}",
                id * 10
            );
        }
        std::mem::forget(cat);
    }
}

/// The shape the bug was reported in: two rows, the refused ALTER, a third
/// row written after it in the old layout, then a crash.
#[test]
fn a_refused_required_column_from_v030_with_rows_after_it_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    insert_committed(&mut cat, 1);
    insert_committed(&mut cat, 2);
    log_refused_add_required_like_v030(&mut cat);
    insert_committed(&mut cat, 3);
    std::mem::forget(cat);
    reopen_twice_expecting_old_schema(dir.path(), &[1, 2, 3], "rows after the refusal");
}

/// The refused ALTER is the last thing in the log. Only the rows the table
/// already had tell it apart from an accepted one.
#[test]
fn a_refused_required_column_from_v030_at_the_end_of_the_log_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    insert_committed(&mut cat, 1);
    insert_committed(&mut cat, 2);
    cat.checkpoint().unwrap();
    insert_committed(&mut cat, 3);
    log_refused_add_required_like_v030(&mut cat);
    std::mem::forget(cat);
    reopen_twice_expecting_old_schema(dir.path(), &[1, 2, 3], "nothing after the refusal");
}

/// Every row is deleted after the refusal and those pages reach disk before
/// the crash, so the table has no rows when replay reaches the record. The
/// row written after the deletes, in the old layout, is what tells the
/// record apart from an accepted one.
#[test]
fn a_refused_required_column_from_v030_whose_rows_were_deleted_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    let first = insert_committed(&mut cat, 1);
    let second = insert_committed(&mut cat, 2);
    log_refused_add_required_like_v030(&mut cat);
    cat.delete("T", first).unwrap();
    cat.commit_autocommit().unwrap();
    cat.delete("T", second).unwrap();
    cat.commit_autocommit().unwrap();
    // What dirty-page pressure does between statements: the pages go to disk
    // without a checkpoint, so the log keeps every record.
    cat.wal.sync_before_heap_flush().unwrap();
    cat.flush_checkpoint_state().unwrap();
    insert_committed(&mut cat, 4);
    std::mem::forget(cat);
    reopen_twice_expecting_old_schema(dir.path(), &[4], "rows deleted after the refusal");
}

/// A required column added to a table with no rows is a real ALTER. When the
/// statement stops before its catalog write, recovery still adds the column,
/// whether the table never had a row or had rows that were deleted earlier in
/// the same log.
#[test]
fn an_accepted_required_column_still_replays() {
    for history in ["never had a row", "rows deleted earlier in the log"] {
        let ctx = format!("table that {history}");
        let dir = tempfile::tempdir().unwrap();
        let mut cat = create_t(dir.path());
        if history == "rows deleted earlier in the log" {
            let rid = insert_committed(&mut cat, 1);
            cat.delete("T", rid).unwrap();
            cat.commit_autocommit().unwrap();
        }
        CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(1));
        let stopped = cat.alter_table_add_column("T", required_x());
        CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(0));
        stopped.expect_err("the failpoint stops the catalog write");
        std::mem::forget(cat);

        let mut cat =
            Catalog::open(dir.path()).unwrap_or_else(|error| panic!("{ctx}: open failed: {error}"));
        assert_eq!(column_names(&cat), vec!["id", "note", "n", "x"], "{ctx}");
        assert_eq!(sorted_rows(&cat).unwrap(), Vec::<Row>::new(), "{ctx}");
        let mut row = t_row(7);
        row.push(Value::Int(70));
        cat.insert("T", &row).unwrap();
        cat.commit_autocommit().unwrap();
        std::mem::forget(cat);
        let cat = Catalog::open(dir.path()).unwrap();
        assert_eq!(column_names(&cat), vec!["id", "note", "n", "x"], "{ctx}");
        assert_eq!(sorted_rows(&cat).unwrap(), vec![row], "{ctx}");
    }
}

/// An accepted required column whose catalog write finished, with rows
/// written in the new layout after it, is untouched by the rule: the catalog
/// already has the column.
#[test]
fn an_accepted_required_column_with_rows_after_it_survives_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    cat.alter_table_add_column("T", required_x()).unwrap();
    let mut rows = Vec::new();
    for id in 1..=3 {
        let mut row = t_row(id);
        row.push(Value::Int(id * 100));
        cat.insert("T", &row).unwrap();
        cat.commit_autocommit().unwrap();
        rows.push(row);
    }
    std::mem::forget(cat);
    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(column_names(&cat), vec!["id", "note", "n", "x"]);
    assert_eq!(sorted_rows(&cat).unwrap(), rows);
}
