//! Replay of a log that spans DROP TABLE + CREATE TABLE of the same name, and
//! what a replay refusal leaves behind (PR #297 review, F1 and F2).
//!
//! DDL does not checkpoint, so the WAL can hold row records for the old
//! instance of a table followed by `DdlDropTable`, `DdlCreateTable` and row
//! records for the new instance. `Catalog::open` loads the catalog file, which
//! already names the new instance, so replay used to apply the old instance's
//! row records to the new instance's heap before it reached the drop record. A
//! Delete or Update of a row the old instance had checkpointed names a page or
//! slot the new heap never had, and replay refused. A ROLLBACK or a failed
//! statement replays the same log, so the live handle was poisoned too.
//!
//! A refusal at open then fell through to `Drop for Catalog`, whose checkpoint
//! flushed the half-replayed heap and truncated the log: the next open
//! succeeded without every record after the refused one.
//!
//! Replaying the drop and create records also rebuilt the new instance from
//! the create record alone. Index creation writes no log record, so the new
//! instance came back without its indexes (F3).

use powdb_storage::catalog::Catalog;
use powdb_storage::pj1::parse_json_text;
use powdb_storage::stored_json_path::{StoredJsonPathSegmentV1, StoredJsonPathV1};
use powdb_storage::types::{ColumnDef, RowId, Schema, TypeId, Value};
use powdb_storage::wal::{Wal, WalRecordType};
use std::path::Path;

fn schema(table: &str) -> Schema {
    Schema {
        table_name: table.into(),
        columns: vec![
            ColumnDef {
                name: "id".into(),
                type_id: TypeId::Int,
                required: true,
                position: 0,
            },
            ColumnDef {
                name: "name".into(),
                type_id: TypeId::Str,
                required: true,
                position: 1,
            },
        ],
    }
}

fn row(id: i64) -> Vec<Value> {
    vec![Value::Int(id), Value::Str(format!("user_{id:0>40}"))]
}

fn ids_in(cat: &Catalog, table: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = cat
        .scan(table)
        .unwrap()
        .map(|item| match item.unwrap().1[0] {
            Value::Int(id) => id,
            ref other => panic!("expected an Int id, got {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

fn ids(cat: &Catalog) -> Vec<i64> {
    ids_in(cat, "users")
}

fn wal_len(dir: &Path) -> u64 {
    std::fs::metadata(dir.join("wal.log")).unwrap().len()
}

/// Old instance: `n` rows, checkpointed. Then `mutate` runs against it (a
/// logged delete or update of a checkpointed row), then DROP + CREATE + one
/// insert into the new instance, all committed and synced, nothing
/// checkpointed. Returns the catalog still open.
fn old_instance_then_recreate(
    dir: &Path,
    n: i64,
    mutate: impl FnOnce(&mut Catalog, &[RowId]),
) -> Catalog {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(schema("users")).unwrap();
    let rids: Vec<RowId> = (0..n)
        .map(|id| cat.insert("users", &row(id)).unwrap())
        .collect();
    cat.commit_autocommit().unwrap();
    cat.checkpoint().unwrap();
    mutate(&mut cat, &rids);
    cat.commit_autocommit().unwrap();
    cat.drop_table("users").unwrap();
    cat.create_table(schema("users")).unwrap();
    cat.insert("users", &row(1000)).unwrap();
    cat.commit_autocommit().unwrap();
    cat
}

/// Append committed records to the log of a closed directory, numbered past
/// every page LSN so replay cannot skip them as already applied.
fn append_records(dir: &Path, records: &[(WalRecordType, Vec<u8>)]) {
    let mut wal = Wal::open(&dir.join("wal.log"), 64).unwrap();
    wal.set_next_lsn_at_least(1_000_000);
    for (record_type, data) in records {
        wal.append(0, *record_type, data).unwrap();
    }
    wal.flush().unwrap();
}

/// A `Delete` record payload for `table`, page `page_id`, slot `slot`.
fn delete_payload(table: &str, page_id: u32, slot: u16) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(&(table.len() as u32).to_le_bytes());
    data.extend_from_slice(table.as_bytes());
    data.extend_from_slice(&page_id.to_le_bytes());
    data.extend_from_slice(&slot.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    data
}

/// A `DdlDropTable` record payload for `table`.
fn drop_table_payload(table: &str) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(&(table.len() as u32).to_le_bytes());
    data.extend_from_slice(table.as_bytes());
    data
}

/// Delete of a checkpointed row on page 1, then drop + recreate, then kill -9.
#[test]
fn crash_after_delete_then_drop_and_recreate_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let cat = old_instance_then_recreate(dir.path(), 5, |cat, rids| {
        cat.delete("users", rids[3]).unwrap();
    });
    std::mem::forget(cat); // kill -9
    let cat = Catalog::open(dir.path()).expect("the directory must reopen after a crash");
    assert_eq!(ids(&cat), vec![1000]);
}

/// Same, with the deleted row on a page the new instance's heap never
/// reaches. Before the fix, main failed here too, with UnexpectedEof.
#[test]
fn crash_after_delete_on_a_later_page_then_drop_and_recreate_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let cat = old_instance_then_recreate(dir.path(), 400, |cat, rids| {
        let far = *rids.last().unwrap();
        assert!(far.page_id > 2, "precondition: several pages, got {far:?}");
        cat.delete("users", far).unwrap();
    });
    std::mem::forget(cat); // kill -9
    let cat = Catalog::open(dir.path()).expect("the directory must reopen after a crash");
    assert_eq!(ids(&cat), vec![1000]);
}

/// In-place update of a checkpointed row, then drop + recreate, then kill -9.
#[test]
fn crash_after_update_then_drop_and_recreate_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let cat = old_instance_then_recreate(dir.path(), 5, |cat, rids| {
        let mut changed = row(2);
        changed[1] = Value::Str("short".into());
        cat.update("users", rids[2], &changed).unwrap();
    });
    std::mem::forget(cat); // kill -9
    let cat = Catalog::open(dir.path()).expect("the directory must reopen after a crash");
    assert_eq!(ids(&cat), vec![1000]);
}

/// The old instance spilled a large value to overflow pages and the new
/// instance fills the same page ids with ordinary rows. Replaying the old
/// instance's overflow writes onto the new heap would overwrite those data
/// pages.
#[test]
fn crash_after_overflow_rows_then_drop_and_recreate_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    cat.create_table(schema("users")).unwrap();
    for id in 0..3 {
        cat.insert(
            "users",
            &vec![Value::Int(id), Value::Str("x".repeat(20_000))],
        )
        .unwrap();
    }
    cat.commit_autocommit().unwrap();
    cat.drop_table("users").unwrap();
    cat.create_table(schema("users")).unwrap();
    for id in 1000..1400 {
        cat.insert("users", &row(id)).unwrap();
    }
    cat.commit_autocommit().unwrap();
    std::mem::forget(cat); // kill -9
    let cat = Catalog::open(dir.path()).expect("the directory must reopen after a crash");
    assert_eq!(ids(&cat), (1000..1400).collect::<Vec<_>>());
}

/// No crash at all: a ROLLBACK replays the same log.
#[test]
fn rollback_after_delete_then_drop_and_recreate_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = old_instance_then_recreate(dir.path(), 5, |cat, rids| {
        cat.delete("users", rids[3]).unwrap();
    });
    cat.begin_transaction().unwrap();
    cat.insert("users", &row(1001)).unwrap();
    cat.rollback_to_last_sync()
        .expect("ROLLBACK must not fail on a log that spans drop + recreate");
    assert_eq!(ids(&cat), vec![1000]);
    cat.insert("users", &row(1002))
        .expect("the handle must stay usable after ROLLBACK");
}

/// Before the fix, the first open refused and truncated the log on its way
/// out, and the second open came up without the acknowledged row 1000.
#[test]
fn a_drop_and_recreate_log_reopens_twice_with_every_acknowledged_row() {
    let dir = tempfile::tempdir().unwrap();
    let cat = old_instance_then_recreate(dir.path(), 5, |cat, rids| {
        cat.delete("users", rids[3]).unwrap();
    });
    std::mem::forget(cat); // kill -9
    let first = Catalog::open(dir.path()).expect("first open");
    assert_eq!(ids(&first), vec![1000]);
    std::mem::forget(first); // kill -9 again, before any checkpoint
    let second = Catalog::open(dir.path()).expect("second open");
    assert_eq!(ids(&second), vec![1000]);
}

/// The far-page variant of the test above.
#[test]
fn a_far_page_drop_and_recreate_log_reopens_twice_with_every_acknowledged_row() {
    let dir = tempfile::tempdir().unwrap();
    let cat = old_instance_then_recreate(dir.path(), 400, |cat, rids| {
        cat.delete("users", *rids.last().unwrap()).unwrap();
    });
    std::mem::forget(cat); // kill -9
    let first = Catalog::open(dir.path()).expect("first open");
    assert_eq!(ids(&first), vec![1000]);
    drop(first);
    let second = Catalog::open(dir.path()).expect("second open");
    assert_eq!(ids(&second), vec![1000]);
}

/// A refusal must be sticky. Committed rows 0..5 are checkpointed, row 100 is
/// inserted and committed (in the WAL only), then one committed record that
/// replay refuses is appended after it (a Delete of a slot page 1 never had,
/// standing in for any refusal). Every open must refuse the same way, and the
/// WAL must still hold row 100's record afterwards.
#[test]
fn a_replay_refusal_is_sticky_and_keeps_the_log() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema("users")).unwrap();
        for id in 0..5 {
            cat.insert("users", &row(id)).unwrap();
        }
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();
        cat.insert("users", &row(100)).unwrap();
        cat.commit_autocommit().unwrap();
        std::mem::forget(cat); // kill -9
    }
    append_records(
        dir.path(),
        &[(WalRecordType::Delete, delete_payload("users", 1, 200))],
    );
    let before = wal_len(dir.path());
    let first = Catalog::open(dir.path())
        .map(|_| ())
        .expect_err("the first open must refuse")
        .to_string();
    assert_eq!(
        wal_len(dir.path()),
        before,
        "a refused open must not truncate the WAL"
    );
    let second = Catalog::open(dir.path())
        .map(|_| ())
        .expect_err("the refusal must be sticky")
        .to_string();
    assert_eq!(second, first, "every open must refuse the same way");
    assert_eq!(wal_len(dir.path()), before);
}

/// A drop record whose catalog rewrite never landed (a crash between the two
/// in `drop_table`), then a record replay refuses. Replay used to unlink the
/// dropped table's heap at the drop record, before the catalog without it was
/// on disk, so the next open failed opening a heap the catalog still named
/// instead of refusing the way the first open did.
#[test]
fn a_refusal_after_an_unpersisted_drop_refuses_the_same_way_on_every_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema("users")).unwrap();
        cat.create_table(schema("other")).unwrap();
        for id in 0..5 {
            cat.insert("users", &row(id)).unwrap();
            cat.insert("other", &row(id)).unwrap();
        }
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();
        std::mem::forget(cat); // kill -9
    }
    append_records(
        dir.path(),
        &[
            (WalRecordType::DdlDropTable, drop_table_payload("users")),
            (WalRecordType::Delete, delete_payload("other", 1, 200)),
        ],
    );
    let first = Catalog::open(dir.path())
        .map(|_| ())
        .expect_err("the first open must refuse")
        .to_string();
    assert!(
        first.contains("table 'other'"),
        "unexpected refusal: {first}"
    );
    assert!(
        dir.path().join("users.heap").exists(),
        "a refused replay must not unlink a heap the catalog still names"
    );
    let second = Catalog::open(dir.path())
        .map(|_| ())
        .expect_err("the refusal must be sticky")
        .to_string();
    assert_eq!(second, first, "every open must refuse the same way");
}

/// The rollback path reopens through the same code. A refusal there must
/// leave the log alone too: before the fix, the reopened catalog was dropped
/// with a checkpoint that truncated the log, and the next open came up
/// without it. The refusal is forced by cutting the checkpointed data page
/// out of the heap file while a committed delete of one of its rows is still
/// only in the log.
#[test]
fn a_refused_rollback_keeps_the_log_and_every_later_open_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    cat.create_table(schema("users")).unwrap();
    let rids: Vec<RowId> = (0..5)
        .map(|id| cat.insert("users", &row(id)).unwrap())
        .collect();
    cat.commit_autocommit().unwrap();
    cat.checkpoint().unwrap();
    assert!(rids.iter().all(|rid| rid.page_id == 1));
    cat.delete("users", rids[3]).unwrap();
    cat.commit_autocommit().unwrap();
    let logged = wal_len(dir.path());

    // Keep only the heap superblock on disk.
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("users.heap"))
        .unwrap()
        .set_len(4096)
        .unwrap();

    cat.begin_transaction().unwrap();
    cat.insert("users", &row(1001)).unwrap();
    let refused = cat
        .rollback_to_last_sync()
        .expect_err("the rollback replay must refuse a delete on a page that is gone")
        .to_string();
    assert!(
        cat.is_sync_poisoned(),
        "a failed rollback poisons the handle"
    );
    drop(cat);
    assert_eq!(
        wal_len(dir.path()),
        logged,
        "a refused rollback must leave the committed log in place"
    );
    for attempt in 0..2 {
        let reopened = Catalog::open(dir.path())
            .map(|_| ())
            .expect_err("every later open must refuse")
            .to_string();
        assert_eq!(reopened, refused, "open {attempt} must refuse the same way");
    }
    assert_eq!(wal_len(dir.path()), logged);
}

fn docs_schema() -> Schema {
    Schema {
        table_name: "docs".into(),
        columns: vec![
            ColumnDef {
                name: "id".into(),
                type_id: TypeId::Int,
                required: true,
                position: 0,
            },
            ColumnDef {
                name: "data".into(),
                type_id: TypeId::Json,
                required: false,
                position: 1,
            },
        ],
    }
}

fn doc(id: i64, author: &str) -> Vec<Value> {
    let json = format!(r#"{{"author":"{author}"}}"#);
    vec![
        Value::Int(id),
        Value::Json(parse_json_text(&json).unwrap().into_boxed_slice()),
    ]
}

/// Both tables checkpointed with rows, then dropped and re-created with a
/// unique and a plain column index on `users` and an expression index on
/// `docs`, then one committed row each. Nothing after the drops is
/// checkpointed. Returns the catalog still open and the expression index id.
fn recreate_with_indexes(dir: &Path) -> (Catalog, u64) {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(schema("users")).unwrap();
    cat.create_table(docs_schema()).unwrap();
    for id in 0..5 {
        cat.insert("users", &row(id)).unwrap();
        cat.insert("docs", &doc(id, "Old")).unwrap();
    }
    cat.commit_autocommit().unwrap();
    cat.checkpoint().unwrap();
    cat.drop_table("users").unwrap();
    cat.drop_table("docs").unwrap();
    cat.create_table(schema("users")).unwrap();
    cat.create_table(docs_schema()).unwrap();
    cat.create_index_unique("users", "id", true).unwrap();
    cat.create_index("users", "name").unwrap();
    let path = StoredJsonPathV1::new("data", vec![StoredJsonPathSegmentV1::Key("author".into())]);
    let expression = cat
        .create_expression_index_metadata("docs", 1, path.canonical_text(), path, false)
        .unwrap();
    cat.insert("users", &row(1000)).unwrap();
    cat.insert("docs", &doc(1000, "Ada")).unwrap();
    cat.commit_autocommit().unwrap();
    (cat, expression)
}

/// Every index of the re-created tables is there, and answers from the
/// recovered heap.
fn assert_recreated_indexes(cat: &mut Catalog, expression: u64) {
    assert_eq!(ids(cat), vec![1000]);
    assert_eq!(ids_in(cat, "docs"), vec![1000]);
    assert!(
        cat.has_index("users", "id"),
        "unique index on users.id is gone"
    );
    assert!(
        cat.has_index("users", "name"),
        "index on users.name is gone"
    );
    assert_eq!(
        cat.expression_index_metadata("docs")
            .unwrap()
            .iter()
            .map(|meta| meta.index_id)
            .collect::<Vec<_>>(),
        vec![expression],
        "expression index on docs is gone"
    );
    assert!(cat
        .index_lookup("users", "id", &Value::Int(1000))
        .unwrap()
        .is_some());
    assert_eq!(
        cat.expression_index_lookup_all("docs", expression, &Value::Str("Ada".into()))
            .unwrap()
            .len(),
        1
    );
    assert!(
        cat.insert("users", &row(1000)).is_err(),
        "the unique index on users.id must still refuse a duplicate"
    );
}

/// The review's repro: kill -9 after drop + re-create + create index.
#[test]
fn crash_after_drop_and_recreate_keeps_the_new_tables_unique_index() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema("users")).unwrap();
        cat.insert("users", &row(1)).unwrap();
        cat.commit_autocommit().unwrap();
        cat.drop_table("users").unwrap();
        cat.create_table(schema("users")).unwrap();
        cat.create_index_unique("users", "id", true).unwrap();
        cat.insert("users", &row(1000)).unwrap();
        cat.commit_autocommit().unwrap();
        assert!(cat.has_index("users", "id"));
        std::mem::forget(cat); // kill -9
    }
    let mut cat = Catalog::open(dir.path()).expect("reopen");
    assert_eq!(ids(&cat), vec![1000]);
    let indexed = cat.has_index("users", "id");
    let duplicate = cat.insert("users", &row(1000));
    assert!(
        indexed && duplicate.is_err(),
        "the unique index on users.id must survive recovery (indexed={indexed}, duplicate insert ok={})",
        duplicate.is_ok()
    );
}

/// Column and expression indexes, after a crash and after a second crash
/// during the first recovery's aftermath.
#[test]
fn crash_after_drop_and_recreate_keeps_every_index() {
    let dir = tempfile::tempdir().unwrap();
    let (cat, expression) = recreate_with_indexes(dir.path());
    std::mem::forget(cat); // kill -9
    let mut cat = Catalog::open(dir.path()).expect("reopen");
    assert_recreated_indexes(&mut cat, expression);
    std::mem::forget(cat); // kill -9 again
    let mut cat = Catalog::open(dir.path()).expect("second reopen");
    assert_recreated_indexes(&mut cat, expression);
}

/// No crash: a ROLLBACK replays the same log and used to drop the indexes
/// from the live handle.
#[test]
fn rollback_after_drop_and_recreate_keeps_every_index() {
    let dir = tempfile::tempdir().unwrap();
    let (mut cat, expression) = recreate_with_indexes(dir.path());
    cat.begin_transaction().unwrap();
    cat.insert("users", &row(1001)).unwrap();
    cat.rollback_to_last_sync().expect("rollback");
    assert_recreated_indexes(&mut cat, expression);
}

/// An ALTER after the re-create: the catalog holds the altered schema and
/// the indexes, and the rows written on either side of the ALTER survive.
#[test]
fn crash_after_drop_recreate_and_add_column_keeps_rows_and_indexes() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema("users")).unwrap();
        for id in 0..5 {
            cat.insert("users", &row(id)).unwrap();
        }
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();
        cat.drop_table("users").unwrap();
        cat.create_table(schema("users")).unwrap();
        cat.create_index_unique("users", "id", true).unwrap();
        cat.insert("users", &row(1000)).unwrap();
        cat.commit_autocommit().unwrap();
        cat.alter_table_add_column(
            "users",
            ColumnDef {
                name: "extra".into(),
                type_id: TypeId::Int,
                required: false,
                position: 2,
            },
        )
        .unwrap();
        let mut late = row(1001);
        late.push(Value::Int(7));
        cat.insert("users", &late).unwrap();
        cat.commit_autocommit().unwrap();
        std::mem::forget(cat); // kill -9
    }
    let mut cat = Catalog::open(dir.path()).expect("reopen");
    assert_eq!(ids(&cat), vec![1000, 1001]);
    assert!(cat.has_index("users", "id"));
    let mut duplicate = row(1001);
    duplicate.push(Value::Empty);
    assert!(cat.insert("users", &duplicate).is_err());
}

/// A table dropped, re-created and dropped again within one log is gone
/// after recovery, files included.
#[test]
fn crash_after_drop_recreate_and_drop_again_leaves_no_table() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema("users")).unwrap();
        cat.create_table(schema("other")).unwrap();
        cat.insert("users", &row(1)).unwrap();
        cat.insert("other", &row(1)).unwrap();
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();
        cat.drop_table("users").unwrap();
        cat.create_table(schema("users")).unwrap();
        cat.create_index_unique("users", "id", true).unwrap();
        cat.insert("users", &row(1000)).unwrap();
        cat.commit_autocommit().unwrap();
        cat.drop_table("users").unwrap();
        cat.insert("other", &row(2)).unwrap();
        cat.commit_autocommit().unwrap();
        std::mem::forget(cat); // kill -9
    }
    let cat = Catalog::open(dir.path()).expect("reopen");
    assert!(cat.scan("users").is_err(), "users must stay dropped");
    assert_eq!(ids_in(&cat, "other"), vec![1, 2]);
    assert!(!dir.path().join("users.heap").exists());
    assert!(!dir.path().join("users_id.idx").exists());
}
