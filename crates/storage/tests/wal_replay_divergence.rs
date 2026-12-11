//! Replay must rebuild exactly what the log says, or refuse.
//!
//! ENG-9339: WAL replay used to guess whenever a heap page disagreed with the
//! record being redone onto it. An Insert whose slot was taken counted as
//! "already present", an Update whose row did not fit in place (or was gone)
//! was relocated into a slot replay picked itself, and a failed Delete was
//! ignored. Each guess lost a committed row or brought a deleted one back.
//! These tests pin the cases a page can legitimately be in, and the ones
//! replay now refuses.
//!
//! ENG-9340: a crash during a checkpoint could leave `wal.log` holding only
//! part of its 8-byte header, and the directory then refused to open.

use powdb_storage::catalog::Catalog;
use powdb_storage::row::encode_row;
use powdb_storage::types::{ColumnDef, RowId, Schema, TypeId, Value};
use powdb_storage::wal::{WalRecord, WalRecordType};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "powdb_wal_replay_divergence_{name}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn schema() -> Schema {
    Schema {
        table_name: "users".into(),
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
            ColumnDef {
                name: "age".into(),
                type_id: TypeId::Int,
                required: false,
                position: 2,
            },
        ],
    }
}

fn row(id: i64) -> Vec<Value> {
    vec![
        Value::Int(id),
        Value::Str(format!("user_{id}")),
        Value::Int(20 + id),
    ]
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

/// A row record exactly as the catalog logs it (see `encode_wal_payload`):
/// table name, RowId, row bytes.
fn row_record(kind: WalRecordType, lsn: u64, rid: RowId, bytes: &[u8]) -> WalRecord {
    let name = b"users";
    let mut data = Vec::new();
    data.extend_from_slice(&(name.len() as u32).to_le_bytes());
    data.extend_from_slice(name);
    data.extend_from_slice(&rid.page_id.to_le_bytes());
    data.extend_from_slice(&rid.slot_index.to_le_bytes());
    data.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    data.extend_from_slice(bytes);
    WalRecord {
        tx_id: 0,
        record_type: kind,
        lsn,
        data,
    }
}

/// A catalog holding rows 0..n, checkpointed so the WAL is empty and every
/// page is on disk.
fn checkpointed(dir: &std::path::Path, n: i64) -> (Catalog, Vec<RowId>) {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(schema()).unwrap();
    let rids = (0..n)
        .map(|id| cat.insert("users", &row(id)).unwrap())
        .collect();
    cat.checkpoint().unwrap();
    (cat, rids)
}

/// The bulk delete and in-place patch paths used to log their records
/// without stamping the page's LSN, and pages reach disk between statements.
/// So a page on disk could already hold a later delete of a row whose
/// earlier Update record replay still had to apply. Replay used to "redo"
/// that update by inserting the row into a fresh slot: the deleted row came
/// back after a crash (and a ROLLBACK, which replays the same way).
#[test]
fn a_deleted_row_does_not_come_back_when_its_page_reached_disk_first() {
    let dir = temp_dir("page_ahead");
    {
        let (mut cat, rids) = checkpointed(&dir, 10);
        let target = rids[5];
        // An in-place patch of a fixed-width column: an unstamped Update.
        let patched = cat
            .update_row_bytes_logged("users", target, |bytes| {
                let last = bytes.len() - 1;
                bytes[last] ^= 0x01;
            })
            .unwrap();
        assert!(patched);
        // A bulk delete of the same row: an unstamped Delete.
        assert_eq!(cat.delete_many("users", &[target]).unwrap(), 1);
        cat.sync_wal().unwrap();
        // The page reaches disk without a checkpoint, as it does when the
        // dirty-page budget is relieved between statements.
        cat.get_table_mut("users").unwrap().heap.flush().unwrap();
        std::mem::forget(cat); // kill -9
    }
    let cat = Catalog::open(&dir).unwrap();
    assert_eq!(
        ids(&cat),
        vec![0, 1, 2, 3, 4, 6, 7, 8, 9],
        "the deleted row must stay deleted"
    );
    drop(cat);
    std::fs::remove_dir_all(&dir).ok();
}

/// Every logged writer leaves the pages it changed stamped with an LSN at
/// least that of its last record. The in-place patch and bulk delete paths
/// used not to, so a page could reach disk holding changes newer than its
/// LSN, and replay then redid older records onto newer rows (ENG-9339).
#[test]
fn every_logged_writer_stamps_the_pages_it_changes() {
    let dir = temp_dir("stamps");
    let (mut cat, rids) = checkpointed(&dir, 40);
    let page_lsn = |cat: &mut Catalog, rid: RowId| {
        cat.get_table_mut("users")
            .unwrap()
            .heap
            .page_lsn(rid.page_id)
    };
    let flip_last = |bytes: &mut [u8]| {
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
    };

    assert!(cat
        .update_row_bytes_logged("users", rids[0], flip_last)
        .unwrap());
    assert_eq!(
        page_lsn(&mut cat, rids[0]),
        cat.max_lsn(),
        "update_row_bytes_logged"
    );

    assert!(cat
        .patch_var_col_logged("users", rids[1], 1, Some(b"x"))
        .unwrap());
    assert_eq!(
        page_lsn(&mut cat, rids[1]),
        cat.max_lsn(),
        "patch_var_col_logged"
    );

    let (patched, _) = cat
        .scan_patch_matching_logged(
            "users",
            |_| true,
            |bytes| {
                let last = bytes.len() - 1;
                bytes[last] ^= 0x01;
                Some(bytes.len() as u16)
            },
        )
        .unwrap();
    assert!(patched > 0);
    for &rid in &rids {
        assert_eq!(
            page_lsn(&mut cat, rid),
            cat.max_lsn(),
            "scan_patch_matching_logged"
        );
    }

    assert_eq!(cat.delete_many("users", &rids[2..4]).unwrap(), 2);
    assert_eq!(page_lsn(&mut cat, rids[2]), cat.max_lsn(), "delete_many");

    let deleted = cat.scan_delete_matching_logged("users", |_| true).unwrap();
    assert!(deleted > 0);
    for &rid in &rids {
        assert_eq!(
            page_lsn(&mut cat, rid),
            cat.max_lsn(),
            "scan_delete_matching_logged"
        );
    }

    drop(cat);
    std::fs::remove_dir_all(&dir).ok();
}

/// An Update naming a row that is already deleted, with no later Delete in
/// the log to explain it, means the heap does not match the log. Replay used
/// to resurrect the row into a slot of its own choosing; it now refuses. With
/// the explaining Delete present, the Update is skipped and the row stays
/// deleted.
#[test]
fn an_update_of_a_deleted_row_needs_a_later_delete_in_the_log() {
    let dir = temp_dir("update_deleted");
    let (mut cat, rids) = checkpointed(&dir, 3);
    let target = rids[1];
    cat.delete("users", target).unwrap();
    cat.checkpoint().unwrap();
    let lsn = cat.max_lsn() + 100;
    let bytes = encode_row(&schema(), &row(1));

    let unexplained = cat
        .apply_wal_records(&[row_record(WalRecordType::Update, lsn, target, &bytes)])
        .unwrap_err()
        .to_string();
    assert!(
        unexplained.contains("no later delete"),
        "unexpected error: {unexplained}"
    );

    let dir2 = temp_dir("update_deleted_explained");
    let (mut cat2, rids2) = checkpointed(&dir2, 3);
    cat2.delete("users", rids2[1]).unwrap();
    cat2.checkpoint().unwrap();
    let lsn = cat2.max_lsn() + 100;
    cat2.apply_wal_records(&[
        row_record(WalRecordType::Update, lsn, rids2[1], &bytes),
        row_record(WalRecordType::Delete, lsn + 1, rids2[1], &[]),
    ])
    .unwrap();
    assert_eq!(ids(&cat2), vec![0, 2], "the deleted row must stay deleted");

    drop(cat);
    drop(cat2);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&dir2).ok();
}

fn named(id: i64, name: &str) -> Vec<Value> {
    vec![Value::Int(id), Value::Str(name.to_string()), Value::Int(id)]
}

fn names(cat: &Catalog) -> Vec<(i64, String)> {
    let mut rows: Vec<(i64, String)> = cat
        .scan("users")
        .unwrap()
        .map(|item| match &item.unwrap().1[..] {
            [Value::Int(id), Value::Str(name), ..] => (*id, name.clone()),
            other => panic!("unexpected row {other:?}"),
        })
        .collect();
    rows.sort();
    rows
}

/// Three rows on one page: `s` and `v` large, `u` small, checkpointed. This
/// is the page as it reached disk after a run of unstamped writes.
fn page_ahead(dir: &std::path::Path) -> (Catalog, [RowId; 3]) {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(schema()).unwrap();
    let s = cat.insert("users", &named(1, &"s".repeat(1500))).unwrap();
    let v = cat.insert("users", &named(2, &"v".repeat(1500))).unwrap();
    let u = cat.insert("users", &named(3, "u")).unwrap();
    assert!(
        s.page_id == v.page_id && v.page_id == u.page_id,
        "precondition: one page"
    );
    cat.checkpoint().unwrap();
    (cat, [s, v, u])
}

/// A page that reached disk holding newer versions of its rows than its LSN
/// says makes replay redo older records onto newer neighbours. An older,
/// larger version may not fit next to them, although it fit at runtime. When
/// a later write of the same row follows in the log, that write decides the
/// row's final state and the older version is skipped. Replay used to move
/// the row into a slot of its own choosing here, and then refused it.
#[test]
fn an_older_version_that_no_longer_fits_is_skipped_when_a_later_write_follows() {
    let dir = temp_dir("superseded");
    let (mut cat, [s, _, _]) = page_ahead(&dir);
    let lsn = cat.max_lsn() + 100;
    let older = encode_row(&schema(), &named(1, &"o".repeat(2500)));
    let last = encode_row(&schema(), &named(1, "final"));
    cat.apply_wal_records(&[
        row_record(WalRecordType::Update, lsn, s, &older),
        row_record(WalRecordType::Update, lsn + 1, s, &last),
    ])
    .unwrap();
    assert_eq!(
        names(&cat),
        vec![
            (1, "final".to_string()),
            (2, "v".repeat(1500)),
            (3, "u".to_string())
        ]
    );
    drop(cat);
    std::fs::remove_dir_all(&dir).ok();
}

/// The same page, but the record that does not fit is the row's last write:
/// `s` shrinks, `u` grows into the room, `s` grows back while `v` still
/// holds its newer, larger version, then `u` shrinks. At runtime `v` was
/// small when `s` grew back. Replay applies the update once the rest of the
/// log has run, keeps the page's LSN below it until then (a recovery that
/// dies in between must redo it), and every row ends at its last logged
/// version.
#[test]
fn a_last_update_that_does_not_fit_yet_is_applied_after_the_rest_of_the_log() {
    let dir = temp_dir("deferred");
    let (mut cat, [s, _, u]) = page_ahead(&dir);
    let lsn = cat.max_lsn() + 100;
    let schema = schema();
    let records = [
        row_record(
            WalRecordType::Update,
            lsn,
            s,
            &encode_row(&schema, &named(1, "small")),
        ),
        row_record(
            WalRecordType::Update,
            lsn + 1,
            u,
            &encode_row(&schema, &named(3, &"h".repeat(1400))),
        ),
        row_record(
            WalRecordType::Update,
            lsn + 2,
            s,
            &encode_row(&schema, &named(1, &"S".repeat(1500))),
        ),
        row_record(
            WalRecordType::Update,
            lsn + 3,
            u,
            &encode_row(&schema, &named(3, "u2")),
        ),
    ];
    cat.apply_wal_records(&records).unwrap();
    assert_eq!(
        names(&cat),
        vec![
            (1, "S".repeat(1500)),
            (2, "v".repeat(1500)),
            (3, "u2".to_string())
        ]
    );
    assert_eq!(
        cat.get_table_mut("users").unwrap().heap.page_lsn(s.page_id),
        lsn + 3,
        "the page is stamped once the held update is applied"
    );
    drop(cat);
    std::fs::remove_dir_all(&dir).ok();
}

/// An Insert record whose slot already holds a later version of the row,
/// with that later write still to come in the log, is the row already
/// placed: a recovery that held the page's LSN back and died leaves exactly
/// this. The later write sets the final state.
#[test]
fn an_insert_whose_slot_holds_a_later_version_is_skipped_when_that_write_follows() {
    let dir = temp_dir("insert_superseded");
    let (mut cat, rids) = checkpointed(&dir, 3);
    let lsn = cat.max_lsn() + 100;
    let schema = schema();
    let first = encode_row(&schema, &named(1, "first"));
    let last = encode_row(&schema, &row(1));
    cat.apply_wal_records(&[
        row_record(WalRecordType::Insert, lsn, rids[1], &first),
        row_record(WalRecordType::Update, lsn + 1, rids[1], &last),
    ])
    .unwrap();
    assert_eq!(ids(&cat), vec![0, 1, 2]);
    assert_eq!(names(&cat)[1], (1, "user_1".to_string()));
    drop(cat);
    std::fs::remove_dir_all(&dir).ok();
}

/// An Insert whose slot already holds a different row used to count as
/// "already present". That is how a committed row was silently dropped.
#[test]
fn an_insert_into_a_slot_another_row_holds_is_refused() {
    let dir = temp_dir("insert_taken");
    let (mut cat, rids) = checkpointed(&dir, 3);
    let lsn = cat.max_lsn() + 100;
    let other = encode_row(&schema(), &row(42));
    let error = cat
        .apply_wal_records(&[row_record(WalRecordType::Insert, lsn, rids[1], &other)])
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("table 'users'") && error.contains("already holds a different row"),
        "unexpected error: {error}"
    );
    drop(cat);
    std::fs::remove_dir_all(&dir).ok();
}

/// A Delete whose slot was never written used to be ignored, like every other
/// failure of the delete replay was redoing.
#[test]
fn a_delete_of_a_slot_that_was_never_written_is_refused() {
    let dir = temp_dir("delete_never_written");
    let (mut cat, rids) = checkpointed(&dir, 3);
    let lsn = cat.max_lsn() + 100;
    let never = RowId {
        page_id: rids[0].page_id,
        slot_index: 200,
    };
    let error = cat
        .apply_wal_records(&[row_record(WalRecordType::Delete, lsn, never, &[])])
        .unwrap_err()
        .to_string();
    assert!(error.contains("never written"), "unexpected error: {error}");
    drop(cat);
    std::fs::remove_dir_all(&dir).ok();
}

/// ENG-9340. `Wal::truncate` wrote the 8-byte header as three writes, so a
/// kill -9 during a checkpoint could leave `wal.log` holding 4 bytes
/// ("PWAL") or 6 ("PWAL" plus the version). Both are an empty log: the
/// checkpoint had already flushed every page. The directory must open, keep
/// every row, and keep working: records appended after the repaired header
/// must replay after another crash.
#[test]
fn a_torn_wal_header_opens_as_an_empty_log() {
    for torn in [4u64, 6] {
        let dir = temp_dir(&format!("torn_header_{torn}"));
        {
            let (cat, _) = checkpointed(&dir, 5);
            drop(cat);
        }
        let wal = dir.join("wal.log");
        let file = std::fs::OpenOptions::new().write(true).open(&wal).unwrap();
        file.set_len(torn).unwrap();
        drop(file);
        assert_eq!(
            std::fs::read(&wal).unwrap(),
            &b"PWAL\x01\x00"[..torn as usize]
        );

        {
            let mut cat = Catalog::open(&dir)
                .unwrap_or_else(|error| panic!("{torn}-byte header refused: {error}"));
            assert_eq!(ids(&cat), vec![0, 1, 2, 3, 4]);
            assert_eq!(
                std::fs::read(&wal).unwrap(),
                b"PWAL\x01\x00\x00\x00",
                "the header is rewritten whole"
            );
            cat.insert("users", &row(5)).unwrap();
            cat.sync_wal().unwrap();
            std::mem::forget(cat); // kill -9
        }
        let cat = Catalog::open(&dir).unwrap();
        assert_eq!(ids(&cat), vec![0, 1, 2, 3, 4, 5]);
        drop(cat);
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Only a prefix of the real header counts as torn. Four other bytes on a
/// directory written since v0.5.0 are still refused rather than read as a
/// pre-v0.5.0 headerless log.
#[test]
fn a_short_wal_that_is_not_a_header_prefix_is_still_refused() {
    let dir = temp_dir("short_not_header");
    {
        let (cat, _) = checkpointed(&dir, 2);
        drop(cat);
    }
    std::fs::write(dir.join("wal.log"), b"XWAL").unwrap();
    let error = match Catalog::open(&dir) {
        Ok(_) => panic!("a 4-byte non-header WAL must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("header"), "unexpected error: {error}");
    std::fs::remove_dir_all(&dir).ok();
}
