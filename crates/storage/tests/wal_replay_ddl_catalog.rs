//! Replay of DDL records against what `catalog.bin` already reflects (PR #297
//! recheck, R2 and R4).
//!
//! A DDL statement logs its record, changes the heap and then rewrites
//! `catalog.bin`. Recovery reads the catalog first and then replays the log,
//! so replay has to tell which logged DDL the catalog file already reflects.
//!
//! R2: a DDL statement whose catalog write failed after its record was logged
//! returned an error and left the handle usable. A drop, then a create of the
//! same name with another layout, both failing their catalog write, left a
//! catalog naming the old instance while acknowledged rows went to the new
//! one, and recovery replayed them onto the old schema. The statement's
//! outcome is uncertain, so it now poisons the handle, the handle refuses
//! further DDL, and the next open settles the statement from the log (a
//! create whose catalog write never landed is rolled back, ENG-9346). For an
//! ALTER the heap rewrite is already on disk when the catalog write fails, so
//! replay has to decode the rows with the new layout instead of rewriting
//! them again.
//!
//! R4: the replay arms decided whether an ALTER was applied by whether the
//! catalog had the column. With `add x`, `drop x`, `add x` in one log the
//! catalog has `x` at the drop, so replay rewrote a heap that was already in
//! its final layout and moved rows under the row records that followed.
//! Every ALTER but a table's last now counts as applied on recovery.

use powdb_storage::catalog::Catalog;
use powdb_storage::types::{ColumnDef, RowId, Schema, TypeId, Value};
use powdb_storage::wal::{Wal, WalRecordType};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

fn col(name: &str, type_id: TypeId, required: bool, position: u16) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        type_id,
        required,
        position,
    }
}

/// v1: (id int, name str)
fn schema_v1(table: &str) -> Schema {
    Schema {
        table_name: table.into(),
        columns: vec![
            col("id", TypeId::Int, true, 0),
            col("name", TypeId::Str, true, 1),
        ],
    }
}

/// v2: another layout under the same name: (tag str, id int, score int)
fn schema_v2(table: &str) -> Schema {
    Schema {
        table_name: table.into(),
        columns: vec![
            col("tag", TypeId::Str, true, 0),
            col("id", TypeId::Int, true, 1),
            col("score", TypeId::Int, true, 2),
        ],
    }
}

fn row_v1(id: i64) -> Vec<Value> {
    vec![Value::Int(id), Value::Str(format!("name_{id:0>20}"))]
}

fn row_v2(id: i64) -> Vec<Value> {
    vec![
        Value::Str(format!("tag_{id}")),
        Value::Int(id),
        Value::Int(id * 10),
    ]
}

fn columns(cat: &Catalog, table: &str) -> Vec<String> {
    cat.schema(table)
        .map(|s| s.columns.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default()
}

/// Every row of `table`, or the panic / error text if scanning fails.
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

/// Rows sorted by the Int column at `key`.
fn rows_by(cat: &Catalog, table: &str, key: usize) -> Result<Vec<Vec<Value>>, String> {
    let mut got = rows(cat, table)?;
    got.sort_by_key(|r| match r[key] {
        Value::Int(i) => i,
        _ => i64::MIN,
    });
    Ok(got)
}

/// Open after a simulated kill -9, turning a refusal or a panic into a test
/// failure that says which.
fn reopen(dir: &Path, label: &str) -> Catalog {
    match catch_unwind(AssertUnwindSafe(|| Catalog::open(dir))) {
        Ok(Ok(cat)) => cat,
        Ok(Err(e)) => panic!("{label}: reopen refused: {e}"),
        Err(_) => panic!("{label}: reopen panicked"),
    }
}

/// Make the next catalog write fail the way a full disk does: a directory
/// where `catalog.bin.tmp` goes fails the write with EISDIR.
struct CatalogWriteBlocker(PathBuf);

impl CatalogWriteBlocker {
    fn new(dir: &Path) -> Self {
        let path = dir.join("catalog.bin.tmp");
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for CatalogWriteBlocker {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn last_wal_record_type(dir: &Path) -> Option<WalRecordType> {
    let wal = Wal::open(&dir.join("wal.log"), 64).unwrap();
    wal.read_all().unwrap().last().map(|r| r.record_type)
}

fn assert_uncertain_ddl(result: std::io::Result<()>, cat: &Catalog, verb: &str) {
    let error = result.expect_err("the catalog write was blocked");
    let message = error.to_string();
    assert!(
        message.contains(verb) && message.contains("outcome is uncertain"),
        "the error must say the statement's outcome is uncertain: {message}"
    );
    assert!(
        cat.is_sync_poisoned(),
        "a DDL statement whose catalog write failed after its record was logged must poison \
         the handle"
    );
}

// ---------------------------------------------------------------------------
// R2: a failed catalog write after a logged DDL record.
// ---------------------------------------------------------------------------

/// The review's scenario: DROP whose catalog write fails, then CREATE of the
/// same name with another layout. The handle stops at the DROP, so the CREATE
/// is refused and nothing more is logged. Recovery finishes the DROP from the
/// log, and the new table's acknowledged rows land under its own schema.
#[test]
fn failed_catalog_writes_on_drop_then_create_recover_the_new_schema() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema_v1("T")).unwrap();
        cat.create_index_unique("T", "id", true).unwrap();
        for id in 0..3 {
            cat.insert("T", &row_v1(id)).unwrap();
        }
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();

        let blocker = CatalogWriteBlocker::new(dir.path());
        assert_uncertain_ddl(cat.drop_table("T"), &cat, "drop table");
        let created = cat.create_table(schema_v2("T"));
        assert!(
            created.is_err(),
            "a poisoned handle must refuse DDL, got {created:?}"
        );
        drop(blocker);
        std::mem::forget(cat); // kill -9
    }
    assert_eq!(
        last_wal_record_type(dir.path()),
        Some(WalRecordType::DdlDropTable),
        "nothing may be logged after the DDL statement whose outcome is uncertain"
    );

    let cat = reopen(dir.path(), "after the failed drop");
    assert!(
        cat.schema("T").is_none(),
        "the drop was logged, so recovery finishes it"
    );
    assert!(!dir.path().join("T.heap").exists());
    drop(cat);

    let mut cat = Catalog::open(dir.path()).unwrap();
    cat.create_table(schema_v2("T")).unwrap();
    for id in 100..103 {
        cat.insert("T", &row_v2(id)).unwrap();
    }
    cat.commit_autocommit().unwrap();
    std::mem::forget(cat); // kill -9

    let cat = reopen(dir.path(), "after the re-create");
    assert_eq!(columns(&cat, "T"), vec!["tag", "id", "score"]);
    assert_eq!(
        rows_by(&cat, "T", 1).expect("scan"),
        (100..103).map(row_v2).collect::<Vec<_>>()
    );
}

/// The catalog write is a create's commit point (ENG-9346): the create record
/// carries no indexes, so building the table from it alone would bring back
/// `type T { unique ... }` without its unique index. The next open rolls the
/// failed create back, and the retried create succeeds.
#[test]
fn a_failed_catalog_write_on_create_rolls_the_create_back() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema_v1("U")).unwrap();
        cat.checkpoint().unwrap();
        let blocker = CatalogWriteBlocker::new(dir.path());
        assert_uncertain_ddl(cat.create_table(schema_v2("T")), &cat, "create table");
        drop(blocker);
        std::mem::forget(cat); // kill -9
    }
    let mut cat = reopen(dir.path(), "after the failed create");
    assert!(cat.schema("T").is_none(), "the failed create came back");
    assert!(!dir.path().join("T.heap").exists());
    cat.create_table(schema_v2("T")).unwrap();
    assert_eq!(columns(&cat, "T"), vec!["tag", "id", "score"]);
    assert_eq!(rows(&cat, "T").expect("scan"), Vec::<Vec<Value>>::new());
    cat.insert("T", &row_v2(7)).unwrap();
    cat.commit_autocommit().unwrap();
    std::mem::forget(cat);
    let cat = reopen(dir.path(), "after a write to the recovered table");
    assert_eq!(rows(&cat, "T").expect("scan"), vec![row_v2(7)]);
    assert_eq!(columns(&cat, "U"), vec!["id", "name"]);
}

/// (id int, note str, score int) with a unique index on `id` and plain indexes
/// on `note` and `score`. Dropping `note` moves `score` one position left.
fn indexed_schema(table: &str) -> Schema {
    Schema {
        table_name: table.into(),
        columns: vec![
            col("id", TypeId::Int, true, 0),
            col("note", TypeId::Str, false, 1),
            col("score", TypeId::Int, false, 2),
        ],
    }
}

fn indexed_row(id: i64) -> Vec<Value> {
    vec![
        Value::Int(id),
        Value::Str(format!("note {id} {}", "x".repeat((id as usize * 7) % 90))),
        Value::Int(id * 3),
    ]
}

/// A table with checkpointed rows plus logged rows the checkpoint missed.
fn indexed_table(dir: &Path) -> Catalog {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(indexed_schema("T")).unwrap();
    cat.create_index_unique("T", "id", true).unwrap();
    cat.create_index("T", "note").unwrap();
    cat.create_index("T", "score").unwrap();
    for id in 0..150 {
        cat.insert("T", &indexed_row(id)).unwrap();
    }
    cat.commit_autocommit().unwrap();
    cat.checkpoint().unwrap();
    for id in 150..200 {
        cat.insert("T", &indexed_row(id)).unwrap();
    }
    cat.commit_autocommit().unwrap();
    cat
}

#[test]
fn a_failed_catalog_write_on_add_column_recovers_the_column_and_the_rows() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = indexed_table(dir.path());
        let blocker = CatalogWriteBlocker::new(dir.path());
        assert_uncertain_ddl(
            cat.alter_table_add_column("T", col("extra", TypeId::Int, false, 3)),
            &cat,
            "alter table add column",
        );
        drop(blocker);
        std::mem::forget(cat); // kill -9
    }
    let mut cat = reopen(dir.path(), "after the failed add column");
    assert_eq!(columns(&cat, "T"), vec!["id", "note", "score", "extra"]);
    let expected: Vec<Vec<Value>> = (0..200)
        .map(|id| {
            let mut row = indexed_row(id);
            row.push(Value::Empty);
            row
        })
        .collect();
    assert_eq!(rows_by(&cat, "T", 0).expect("scan"), expected);
    let hit = cat
        .index_lookup("T", "score", &Value::Int(3 * 123))
        .unwrap();
    assert_eq!(hit.map(|r| r[0].clone()), Some(Value::Int(123)));
    let mut dup = indexed_row(5);
    dup.push(Value::Int(1));
    assert!(
        cat.insert("T", &dup).is_err(),
        "the unique index on id must survive"
    );
}

#[test]
fn a_failed_catalog_write_on_drop_column_recovers_the_drop_and_the_rows() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = indexed_table(dir.path());
        let blocker = CatalogWriteBlocker::new(dir.path());
        assert_uncertain_ddl(
            cat.alter_table_drop_column("T", "note"),
            &cat,
            "alter table drop column",
        );
        drop(blocker);
        std::mem::forget(cat); // kill -9
    }
    let mut cat = reopen(dir.path(), "after the failed drop column");
    assert_eq!(columns(&cat, "T"), vec!["id", "score"]);
    let expected: Vec<Vec<Value>> = (0..200)
        .map(|id| vec![Value::Int(id), Value::Int(id * 3)])
        .collect();
    assert_eq!(rows_by(&cat, "T", 0).expect("scan"), expected);
    assert!(!cat.has_index("T", "note"));
    // `score` moved from position 2 to 1: its index must follow it.
    let hit = cat.index_lookup("T", "score", &Value::Int(3 * 77)).unwrap();
    assert_eq!(hit.map(|r| r[0].clone()), Some(Value::Int(77)));
    assert!(
        cat.insert("T", &vec![Value::Int(9), Value::Int(1)])
            .is_err(),
        "the unique index on id must survive"
    );
    drop(cat);
    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(columns(&cat, "T"), vec!["id", "score"]);
    assert_eq!(
        rows(&cat, "T").expect("scan after a clean reopen").len(),
        200
    );
}

// ---------------------------------------------------------------------------
// R4: ADD, DROP, ADD of one column name in one checkpoint window.
// ---------------------------------------------------------------------------

fn churn_schema() -> Schema {
    Schema {
        table_name: "C".into(),
        columns: vec![
            col("note", TypeId::Str, false, 0),
            col("val", TypeId::Int, false, 1),
            col("id", TypeId::Int, true, 2),
            col("grp", TypeId::Int, true, 3),
        ],
    }
}

fn note_for(id: i64) -> String {
    let len = [1usize, 3, 8, 20, 60, 120, 250, 400][(id as usize) % 8];
    (0..len)
        .map(|i| (b'a' + ((id as usize + i) % 26) as u8) as char)
        .collect()
}

fn churn_row(id: i64, extra: bool) -> Vec<Value> {
    let mut r = vec![
        Value::Str(note_for(id)),
        Value::Int(id % 997),
        Value::Int(id),
        Value::Int(id % 7),
    ];
    if extra {
        r.push(Value::Empty);
    }
    r
}

#[derive(Clone, Copy)]
struct AlterCycle {
    /// Rows inserted after the last ADD. Enough of them allocate fresh heap
    /// pages, which sit on disk as zero pages until they are flushed.
    inserts_after: i64,
    /// Also write rows between the ADD and the DROP and between the DROP
    /// and the last ADD.
    writes_between: bool,
}

fn alter_cycles(dir: &Path, shape: AlterCycle) -> (Catalog, Vec<Vec<Value>>) {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(churn_schema()).unwrap();
    cat.create_index_unique("C", "id", true).unwrap();
    for id in 0..120 {
        cat.insert("C", &churn_row(id, false)).unwrap();
    }
    cat.commit_autocommit().unwrap();
    cat.checkpoint().unwrap();
    let extra = || col("extra", TypeId::Int, false, 4);
    cat.alter_table_add_column("C", extra()).unwrap();
    if shape.writes_between {
        for id in 500..530 {
            cat.insert("C", &churn_row(id, true)).unwrap();
        }
        cat.commit_autocommit().unwrap();
    }
    cat.alter_table_drop_column("C", "extra").unwrap();
    if shape.writes_between {
        for id in 600..630 {
            cat.insert("C", &churn_row(id, false)).unwrap();
        }
        cat.commit_autocommit().unwrap();
    }
    cat.alter_table_add_column("C", extra()).unwrap();
    // Writes after the last ADD, in the final layout.
    for id in 1000..1000 + shape.inserts_after {
        cat.insert("C", &churn_row(id, true)).unwrap();
    }
    cat.commit_autocommit().unwrap();
    // Update and delete through the live RowIds.
    let live: Vec<(RowId, Vec<Value>)> = cat.scan("C").unwrap().map(|r| r.unwrap()).collect();
    for (rid, row) in live.iter().take(40) {
        let mut row = row.clone();
        row[1] = Value::Int(
            5000 + match row[2] {
                Value::Int(i) => i,
                _ => 0,
            },
        );
        cat.update("C", *rid, &row).unwrap();
    }
    for (rid, _) in live.iter().skip(40).take(10) {
        cat.delete("C", *rid).unwrap();
    }
    cat.commit_autocommit().unwrap();
    let expected = rows_by(&cat, "C", 2).unwrap();
    (cat, expected)
}

fn assert_rows(label: &str, got: Result<Vec<Vec<Value>>, String>, expected: &[Vec<Value>]) {
    let got = got.unwrap_or_else(|e| panic!("{label}: {e}"));
    if got != expected {
        let missing: Vec<_> = expected
            .iter()
            .filter(|r| !got.contains(r))
            .take(3)
            .collect();
        panic!(
            "{label}: {} rows expected, {} recovered; first expected rows not recovered: \
             {missing:?}",
            expected.len(),
            got.len()
        );
    }
}

fn crash_and_check(shape: AlterCycle, label: &str) {
    let dir = tempfile::tempdir().unwrap();
    let (cat, expected) = alter_cycles(dir.path(), shape);
    std::mem::forget(cat); // kill -9
    let cat = reopen(dir.path(), label);
    assert_eq!(
        columns(&cat, "C"),
        vec!["note", "val", "id", "grp", "extra"]
    );
    assert_rows(label, rows_by(&cat, "C", 2), &expected);
    std::mem::forget(cat); // and again, after recovery
    let cat = reopen(dir.path(), label);
    assert_rows(label, rows_by(&cat, "C", 2), &expected);
}

#[test]
fn add_drop_add_of_one_column_survives_a_crash() {
    crash_and_check(
        AlterCycle {
            inserts_after: 10,
            writes_between: false,
        },
        "add, drop, add, crash",
    );
}

#[test]
fn add_drop_add_of_one_column_survives_a_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let (mut cat, expected) = alter_cycles(
        dir.path(),
        AlterCycle {
            inserts_after: 10,
            writes_between: false,
        },
    );
    cat.begin_transaction().unwrap();
    cat.insert("C", &churn_row(7777, true)).unwrap();
    if let Err(e) = cat.rollback_to_last_sync() {
        panic!("rollback refused: {e}");
    }
    assert_rows("after the rollback", rows_by(&cat, "C", 2), &expected);
    std::mem::forget(cat);
    let cat = reopen(dir.path(), "rollback, then crash");
    assert_rows("rollback, then crash", rows_by(&cat, "C", 2), &expected);
}

/// Rows after the last ADD allocate fresh pages, which are zero pages on disk
/// at the crash. A check that every page carries the earlier ALTERs' barrier
/// LSN reads them as unstamped.
#[test]
fn add_drop_add_with_fresh_pages_after_the_last_add_survives_a_crash() {
    crash_and_check(
        AlterCycle {
            inserts_after: 300,
            writes_between: false,
        },
        "add, drop, add, fresh pages, crash",
    );
}

#[test]
fn add_drop_add_with_writes_between_the_alters_survives_a_crash() {
    crash_and_check(
        AlterCycle {
            inserts_after: 300,
            writes_between: true,
        },
        "add, write, drop, write, add, write, crash",
    );
}
