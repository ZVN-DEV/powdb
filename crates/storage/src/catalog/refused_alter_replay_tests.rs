//! ENG-9354: a log written by v0.30.0 can hold an `alter add required`
//! column that its statement refused. v0.30.0 appended the record, then
//! refused the column because the table had rows, and kept the handle usable,
//! so rows written after it stayed in the old layout. Replay applied the
//! record: the column appeared in the schema, and every read of the rows
//! written after it aborted in the row decoder. Replay now skips such a
//! record, but preserves an accepted ADD even if its catalog save failed.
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
    log_refused_column(cat, required_x());
}

fn log_refused_column(cat: &mut Catalog, column: ColumnDef) {
    assert!(cat.get_table("T").unwrap().heap.has_rows().unwrap());
    let payload = encode_ddl_alter_add_column("T", &column);
    cat.wal
        .append(0, WalRecordType::DdlAddColumn, &payload)
        .unwrap();
    cat.wal.flush().unwrap();
}

/// v0.30.0 also kept the handle usable when it accepted the ADD but the
/// catalog save failed. The in-memory schema and heap barrier changed; the
/// catalog file did not. Subsequent writes used the *new* layout.
fn accept_without_catalog_save_like_v030(cat: &mut Catalog, column: ColumnDef) {
    assert!(!cat.get_table("T").unwrap().heap.has_rows().unwrap());
    let payload = encode_ddl_alter_add_column("T", &column);
    cat.wal
        .append(0, WalRecordType::DdlAddColumn, &payload)
        .unwrap();
    cat.wal.flush().unwrap();
    let barrier = cat.wal.last_appended_lsn();
    let tbl = cat.get_table_mut("T").unwrap();
    tbl.schema.columns.push(column);
    tbl.refresh_layout();
    tbl.heap.stamp_all_pages_min_lsn(barrier).unwrap();
    tbl.heap.flush().unwrap();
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

#[test]
fn accepted_v030_add_with_failed_catalog_save_keeps_new_rows_and_indexes() {
    for flushed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = create_t(dir.path());
        cat.checkpoint().unwrap();
        accept_without_catalog_save_like_v030(&mut cat, required_x());
        let mut row = t_row(1);
        row.push(Value::Int(10));
        cat.insert("T", &row).unwrap();
        cat.commit_autocommit().unwrap();
        if flushed {
            cat.flush_checkpoint_state().unwrap();
        }
        std::mem::forget(cat);

        let heap = HeapFile::open_read_only(&dir.path().join("T.heap")).unwrap();
        assert_eq!(heap.has_rows().unwrap(), flushed);
        drop(heap);
        for open in 1..=2 {
            let ctx = format!("flushed={flushed}, open={open}");
            let cat = Catalog::open(dir.path()).unwrap_or_else(|e| panic!("{ctx}: {e}"));
            assert_eq!(column_names(&cat), ["id", "note", "n", "x"], "{ctx}");
            assert_eq!(sorted_rows(&cat).unwrap(), [row.clone()], "{ctx}");
            for (column, key) in [("id", 1), ("n", 10)] {
                assert_eq!(
                    cat.index_lookup("T", column, &Value::Int(key)).unwrap(),
                    Some(row.clone()),
                    "{ctx}: index on {column}"
                );
            }
            std::mem::forget(cat);
        }
    }
}

#[test]
fn v030_another_refusal_does_not_hide_an_accepted_add() {
    for flushed in [false, true] {
        for persisted in [false, true] {
            for after_refusal in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut cat = create_t(dir.path());
                cat.checkpoint().unwrap();
                if persisted {
                    cat.alter_table_add_column("T", required_x()).unwrap();
                } else {
                    accept_without_catalog_save_like_v030(&mut cat, required_x());
                }
                let mut expected = Vec::new();
                for id in 1..=if after_refusal { 2 } else { 1 } {
                    let mut row = t_row(id);
                    row.push(Value::Int(id * 100));
                    cat.insert("T", &row).unwrap();
                    cat.commit_autocommit().unwrap();
                    expected.push(row);
                    if id == 1 {
                        log_refused_column(&mut cat, col("y", TypeId::Int, true, 4));
                    }
                }
                if flushed {
                    cat.flush_checkpoint_state().unwrap();
                }
                let original = cat.wal.read_all().unwrap();
                std::mem::forget(cat);

                let heap = HeapFile::open_read_only(&dir.path().join("T.heap")).unwrap();
                assert_eq!(heap.has_rows().unwrap(), flushed);
                drop(heap);
                let mut archives = 0;
                for open in 1..=2 {
                    let ctx = format!("flushed={flushed}, persisted={persisted}, after={after_refusal}, open={open}");
                    let cat = Catalog::open_with_wal_archive(dir.path(), |_, records| {
                        archives += 1;
                        assert_eq!(records.len(), original.len());
                        for (record, logged) in records.iter().zip(&original) {
                            assert_eq!(record.lsn, logged.lsn);
                            assert_eq!(record.record_type, logged.record_type);
                            assert_eq!(record.data, logged.data);
                        }
                        Ok(())
                    })
                    .unwrap_or_else(|e| panic!("{ctx}: {e}"));
                    assert_eq!(archives, 1, "{ctx}");
                    assert_eq!(column_names(&cat), ["id", "note", "n", "x"], "{ctx}");
                    assert_eq!(sorted_rows(&cat).unwrap(), expected, "{ctx}");
                    for row in &expected {
                        for (column, key) in [("id", &row[0]), ("n", &row[2])] {
                            assert_eq!(
                                cat.index_lookup("T", column, key).unwrap().as_ref(),
                                Some(row),
                                "{ctx}"
                            );
                        }
                    }
                    std::mem::forget(cat);
                }
            }
        }
    }
}

#[test]
fn v030_multiple_refusals_leave_the_original_layout() {
    for flushed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = create_t(dir.path());
        insert_committed(&mut cat, 1);
        cat.checkpoint().unwrap();
        log_refused_add_required_like_v030(&mut cat);
        insert_committed(&mut cat, 2);
        log_refused_column(&mut cat, col("y", TypeId::Int, true, 3));
        insert_committed(&mut cat, 3);
        if flushed {
            cat.flush_checkpoint_state().unwrap();
        }
        std::mem::forget(cat);
        reopen_twice_expecting_old_schema(dir.path(), &[1, 2, 3], "two refused ADDs");
    }
}

#[test]
fn v030_add_history_is_scoped_to_the_surviving_table() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    cat.checkpoint().unwrap();
    accept_without_catalog_save_like_v030(&mut cat, required_x());
    let mut row = t_row(1);
    row.push(Value::Int(10));
    cat.insert("T", &row).unwrap();
    cat.commit_autocommit().unwrap();
    log_refused_column(&mut cat, col("y", TypeId::Int, true, 4));
    cat.drop_table("T").unwrap();
    cat.create_table(t_schema()).unwrap();
    cat.create_index_unique("T", "id", true).unwrap();
    cat.create_index("T", "n").unwrap();
    insert_committed(&mut cat, 2);
    log_refused_add_required_like_v030(&mut cat);
    std::mem::forget(cat);
    reopen_twice_expecting_old_schema(dir.path(), &[2], "reused table and column names");
}

#[test]
fn v030_multiple_accepted_adds_survive_refusals_and_an_archive_retry() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    cat.checkpoint().unwrap();
    accept_without_catalog_save_like_v030(&mut cat, required_x());
    accept_without_catalog_save_like_v030(&mut cat, col("y", TypeId::Str, true, 4));
    let mut row = t_row(1);
    row.extend([Value::Int(10), Value::Str("kept".into())]);
    cat.insert("T", &row).unwrap();
    cat.commit_autocommit().unwrap();
    for name in ["z", "w"] {
        log_refused_column(&mut cat, col(name, TypeId::Int, true, 5));
    }
    std::mem::forget(cat);

    let wal = dir.path().join(WAL_FILE);
    let original = fs::read(&wal).unwrap();
    let error =
        Catalog::open_with_wal_archive(dir.path(), |_, _| Err(io::Error::other("archive stopped")))
            .err()
            .expect("archive failure must abort open");
    assert!(error.to_string().contains("archive stopped"), "{error}");
    assert_eq!(fs::read(&wal).unwrap(), original);
    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(column_names(&cat), ["id", "note", "n", "x", "y"]);
    assert_eq!(sorted_rows(&cat).unwrap(), [row]);
}

#[test]
fn v030_a_completed_heap_rewrite_can_mask_another_missing_column() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    cat.checkpoint().unwrap();
    let catalog = dir.path().join(CATALOG_FILE);
    let original = fs::read(&catalog).unwrap();
    accept_without_catalog_save_like_v030(&mut cat, required_x());
    accept_without_catalog_save_like_v030(&mut cat, col("y", TypeId::Int, true, 4));
    let mut row = t_row(1);
    row.extend([Value::Int(10), Value::Int(20)]);
    cat.insert("T", &row).unwrap();
    cat.commit_autocommit().unwrap();
    cat.alter_table_drop_column("T", "x").unwrap();
    // The heap has y, but the stale catalog already lacks x. Even the
    // DROP's own barrier cannot prove its catalog save succeeded.
    fs::write(&catalog, original).unwrap();
    std::mem::forget(cat);
    let wal = dir.path().join(WAL_FILE);
    let before = fs::read(&wal).unwrap();
    let error = Catalog::open(dir.path()).err().expect("must refuse replay");
    assert!(
        error.to_string().contains("cannot recover ALTER sequence"),
        "{error}"
    );
    assert_eq!(fs::read(&wal).unwrap(), before);
}

#[test]
fn v030_refused_readd_is_not_proof_that_the_drop_was_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    cat.alter_table_add_column("T", required_x()).unwrap();
    let mut row = t_row(1);
    row.push(Value::Int(10));
    cat.insert("T", &row).unwrap();
    cat.commit_autocommit().unwrap();
    cat.checkpoint().unwrap();
    let catalog = dir.path().join(CATALOG_FILE);
    let before_drop = fs::read(&catalog).unwrap();
    cat.alter_table_drop_column("T", "x").unwrap();
    // v0.30 kept running with the narrower heap but the old catalog.
    fs::write(&catalog, before_drop).unwrap();
    log_refused_add_required_like_v030(&mut cat);
    std::mem::forget(cat);
    let wal = dir.path().join(WAL_FILE);
    let original = fs::read(&wal).unwrap();
    let error = Catalog::open(dir.path()).err().expect("must refuse replay");
    assert!(
        error.to_string().contains("cannot recover ALTER sequence"),
        "{error}"
    );
    assert_eq!(fs::read(&wal).unwrap(), original);
}

#[test]
fn v030_a_reused_name_does_not_prove_the_catalog_has_the_right_layout() {
    for flushed in [false, true] {
        for changed in ["type", "position", "required"] {
            let dir = tempfile::tempdir().unwrap();
            let mut cat = Catalog::create(dir.path()).unwrap();
            let mut schema = t_schema();
            schema.columns.push(required_x());
            if changed == "position" {
                schema.columns.swap(2, 3);
                schema.columns[2].position = 2;
                schema.columns[3].position = 3;
            }
            cat.create_table(schema).unwrap();
            cat.checkpoint().unwrap();
            let catalog = dir.path().join(CATALOG_FILE);
            let stale = fs::read(&catalog).unwrap();
            cat.alter_table_drop_column("T", "x").unwrap();
            fs::write(&catalog, stale).unwrap();
            let mut x = required_x();
            if changed == "type" {
                x.type_id = TypeId::Float;
            }
            if changed == "required" {
                x.required = false;
            }
            accept_without_catalog_save_like_v030(&mut cat, x);
            let mut row = t_row(1);
            row.push(if changed == "type" {
                Value::Float(3.5)
            } else {
                Value::Int(99)
            });
            cat.insert("T", &row).unwrap();
            cat.commit_autocommit().unwrap();
            if flushed {
                cat.flush_checkpoint_state().unwrap();
            }
            log_refused_column(&mut cat, col("y", TypeId::Int, true, 4));
            std::mem::forget(cat);
            let wal = dir.path().join(WAL_FILE);
            let original = fs::read(&wal).unwrap();
            let result =
                Catalog::open_with_wal_archive(dir.path(), |_, _| panic!("must not archive"));
            assert!(result.is_err(), "{changed}, flushed={flushed}");
            assert_eq!(fs::read(&wal).unwrap(), original);
        }
    }
}

#[test]
fn a_later_matching_alter_cannot_hide_a_stale_readded_column() {
    for tail_pair in [false, true] {
        for flushed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut cat = create_t(dir.path());
            cat.alter_table_add_column("T", required_x()).unwrap();
            let y = col("y", TypeId::Int, true, 4);
            if !tail_pair {
                cat.alter_table_add_column("T", y.clone()).unwrap();
            }
            cat.checkpoint().unwrap();
            let catalog = dir.path().join(CATALOG_FILE);
            let stale = fs::read(&catalog).unwrap();
            if !tail_pair {
                cat.alter_table_drop_column("T", "y").unwrap();
            }
            cat.alter_table_drop_column("T", "x").unwrap();
            accept_without_catalog_save_like_v030(&mut cat, col("x", TypeId::Float, true, 3));
            let mut row = t_row(1);
            row.push(Value::Float(3.5));
            if !tail_pair {
                accept_without_catalog_save_like_v030(&mut cat, y);
                row.push(Value::Int(42));
            }
            cat.insert("T", &row).unwrap();
            cat.commit_autocommit().unwrap();
            let position = row.len() as u16;
            log_refused_column(&mut cat, col("other", TypeId::Int, true, position));
            if tail_pair {
                cat.alter_table_add_column("T", col("z", TypeId::Int, false, position))
                    .unwrap();
                cat.alter_table_drop_column("T", "z").unwrap();
            }
            if flushed {
                cat.flush_checkpoint_state().unwrap();
            }
            fs::write(&catalog, stale).unwrap();
            std::mem::forget(cat);
            let wal = dir.path().join(WAL_FILE);
            let original = fs::read(&wal).unwrap();
            let result =
                Catalog::open_with_wal_archive(dir.path(), |_, _| panic!("must not archive"));
            assert!(result.is_err());
            assert_eq!(fs::read(&wal).unwrap(), original);
        }
    }
}

#[test]
fn later_drop_can_shift_surviving_adds_without_changing_their_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    cat.checkpoint().unwrap();
    cat.alter_table_add_column("T", required_x()).unwrap();
    cat.alter_table_add_column("T", col("y", TypeId::Int, true, 4))
        .unwrap();
    let mut row = t_row(1);
    row.extend([Value::Int(42), Value::Int(81)]);
    cat.insert("T", &row).unwrap();
    cat.commit_autocommit().unwrap();
    cat.alter_table_drop_column("T", "n").unwrap();
    row.remove(2);
    std::mem::forget(cat);
    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(column_names(&cat), ["id", "note", "x", "y"]);
    assert_eq!(sorted_rows(&cat).unwrap(), [row]);
}

#[test]
fn v030_prior_refusal_does_not_invalidate_a_completed_add_drop_pair() {
    for readd in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = create_t(dir.path());
        insert_committed(&mut cat, 1);
        cat.checkpoint().unwrap();
        log_refused_column(&mut cat, col("y", TypeId::Int, true, 3));
        let x = col("x", TypeId::Int, false, 3);
        cat.alter_table_add_column("T", x.clone()).unwrap();
        cat.alter_table_drop_column("T", "x").unwrap();
        if readd {
            cat.alter_table_add_column("T", x).unwrap();
        }
        std::mem::forget(cat);
        let cat = Catalog::open(dir.path()).unwrap();
        let mut row = t_row(1);
        if readd {
            row.push(Value::Empty);
        }
        assert_eq!(sorted_rows(&cat).unwrap(), [row]);
    }
}

#[test]
fn unresolved_v030_alter_sequences_keep_the_wal_and_skip_archiving() {
    for flushed in [false, true] {
        for conflict in ["row", "position", "rewrite", "drop added column", "heap"] {
            if conflict == "heap" && !flushed {
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let mut cat = create_t(dir.path());
            cat.checkpoint().unwrap();
            accept_without_catalog_save_like_v030(&mut cat, required_x());
            let mut row = t_row(1);
            row.push(Value::Int(10));
            let rid = cat.insert("T", &row).unwrap();
            cat.commit_autocommit().unwrap();
            if conflict == "heap" {
                // Same slot and LSN as the new-layout WAL insert, but the
                // flushed bytes contradict it. Physical redo would skip it.
                let old = crate::row::encode_row(&t_schema(), &t_row(1));
                cat.get_table_mut("T")
                    .unwrap()
                    .heap
                    .update(rid, &old)
                    .unwrap();
            }
            if flushed {
                cat.flush_checkpoint_state().unwrap();
            }
            if conflict == "row" {
                let old = crate::row::encode_row(&t_schema(), &t_row(1));
                cat.wal
                    .append(
                        0,
                        WalRecordType::Update,
                        &encode_wal_payload("T", rid, &old),
                    )
                    .unwrap();
            }
            if matches!(conflict, "rewrite" | "drop added column") {
                // DROP could already have rewritten the heap, or not. The
                // recorded schema alone is not a safe input to either path.
                let name = if conflict == "rewrite" { "n" } else { "x" };
                cat.wal
                    .append(
                        0,
                        WalRecordType::DdlDropColumn,
                        &encode_ddl_alter_drop_column("T", name),
                    )
                    .unwrap();
                cat.wal.flush().unwrap();
            } else {
                let position = if conflict == "position" { 3 } else { 4 };
                log_refused_column(&mut cat, col("y", TypeId::Int, true, position));
            }
            std::mem::forget(cat);

            let wal = dir.path().join(WAL_FILE);
            let before = fs::read(&wal).unwrap();
            for _ in 1..=2 {
                let error =
                    Catalog::open_with_wal_archive(dir.path(), |_, _| panic!("must not archive"))
                        .err()
                        .expect("must refuse replay");
                assert!(
                    error.to_string().contains("cannot recover ALTER sequence"),
                    "{error}"
                );
                assert_eq!(fs::read(&wal).unwrap(), before);
            }
        }
    }
}

#[test]
fn accepted_v030_add_replays_spilled_rows_and_ignores_rolled_back_writes() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    cat.checkpoint().unwrap();
    accept_without_catalog_save_like_v030(&mut cat, col("x", TypeId::Str, true, 3));
    let mut row = t_row(1);
    row.push(Value::Str("x".repeat(8192)));
    let rid = cat.insert("T", &row).unwrap();
    cat.commit_autocommit().unwrap();
    cat.flush_checkpoint_state().unwrap();
    row[2] = Value::Int(123);
    cat.update("T", rid, &row).unwrap();
    cat.commit_autocommit().unwrap();
    // A conflicting update in an aborted span is not layout evidence.
    let old = crate::row::encode_row(&t_schema(), &t_row(1));
    cat.wal.append(99, WalRecordType::Begin, &[]).unwrap();
    cat.wal
        .append(
            99,
            WalRecordType::Update,
            &encode_wal_payload("T", rid, &old),
        )
        .unwrap();
    cat.wal.append(99, WalRecordType::Rollback, &[]).unwrap();
    cat.wal.flush().unwrap();
    std::mem::forget(cat);

    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(column_names(&cat), ["id", "note", "n", "x"]);
    assert_eq!(
        cat.index_lookup("T", "n", &Value::Int(123)).unwrap(),
        Some(row)
    );
}

#[test]
fn incompatible_v030_add_evidence_fails_without_consuming_the_log() {
    for bytes in [crate::row::encode_row(&t_schema(), &t_row(1)), vec![0; 2]] {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = create_t(dir.path());
        cat.checkpoint().unwrap();
        accept_without_catalog_save_like_v030(&mut cat, required_x());
        let mut row = t_row(1);
        row.push(Value::Int(10));
        let rid = cat.insert("T", &row).unwrap();
        cat.commit_autocommit().unwrap();
        cat.flush_checkpoint_state().unwrap();
        // A committed old-layout or truncated update contradicts the
        // insert. Recovery must not pick either schema or truncate the WAL.
        cat.wal
            .append(
                0,
                WalRecordType::Update,
                &encode_wal_payload("T", rid, &bytes),
            )
            .unwrap();
        cat.wal.flush().unwrap();
        std::mem::forget(cat);

        let wal = dir.path().join(WAL_FILE);
        let before = fs::read(&wal).unwrap();
        for _ in 1..=2 {
            let error = Catalog::open(dir.path()).err().expect("must refuse replay");
            assert!(
                error
                    .to_string()
                    .contains("cannot recover add required 'x'"),
                "{error}"
            );
            assert_eq!(fs::read(&wal).unwrap(), before);
        }
    }
}

#[test]
fn overlapping_row_layouts_need_independent_evidence_of_the_add() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = create_t(dir.path());
    cat.checkpoint().unwrap();
    accept_without_catalog_save_like_v030(&mut cat, required_x());
    let barrier = cat.wal.last_appended_lsn();
    // The first four bytes of x happen to be a valid pair of offsets
    // (0, 14) for the old schema: 8 extra bytes plus "note 1".
    let mut row = t_row(1);
    row.push(Value::Int(14 << 16));
    cat.insert("T", &row).unwrap();
    cat.commit_autocommit().unwrap();
    let records = cat.wal.read_all().unwrap();
    let insert = records
        .iter()
        .find(|r| r.record_type == WalRecordType::Insert)
        .unwrap();
    let (_, _, bytes) = decode_wal_payload_ref(&insert.data).unwrap();
    assert!(crate::row::RowLayout::new(&t_schema()).fits_encoded_row(bytes));
    assert!(cat
        .get_table("T")
        .unwrap()
        .row_layout()
        .fits_encoded_row(bytes));

    // On a heap without this ADD's stamp the same evidence is ambiguous.
    let other = tempfile::tempdir().unwrap();
    let unstamped = create_t(other.path());
    let error = refused_add_required_column(
        unstamped.get_table("T").unwrap(),
        &required_x(),
        barrier,
        false,
        &[insert],
    )
    .unwrap_err();
    assert!(error.to_string().contains("fit both layouts"), "{error}");
    std::mem::forget(cat);

    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(column_names(&cat), ["id", "note", "n", "x"]);
    assert_eq!(sorted_rows(&cat).unwrap(), [row]);
}

#[test]
fn applied_stream_uses_the_heap_at_each_add_not_later_local_evidence() {
    let source = tempfile::tempdir().unwrap();
    let mut cat = create_t(source.path());
    cat.checkpoint().unwrap();
    cat.alter_table_add_column("T", required_x()).unwrap();
    let mut row = t_row(1);
    row.push(Value::Int(10));
    cat.insert("T", &row).unwrap();
    cat.commit_autocommit().unwrap();
    // The stream continues into a different layout for the same table.
    cat.alter_table_drop_column("T", "x").unwrap();
    insert_committed(&mut cat, 2);
    let records = cat.wal.read_all().unwrap();

    let dest = tempfile::tempdir().unwrap();
    let mut replica = create_t(dest.path());
    replica.checkpoint().unwrap();
    replica.apply_wal_records(&records).unwrap();
    assert_eq!(column_names(&replica), ["id", "note", "n"]);
    assert_eq!(sorted_rows(&replica).unwrap(), [t_row(1), t_row(2)]);
}
