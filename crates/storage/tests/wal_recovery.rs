//! Mission 2 (infra audit): crash-and-recover integration tests.
//!
//! These tests verify that the WAL wired into [`powdb_storage::catalog::Catalog`]
//! actually recovers data after a simulated crash. The "crash" is simulated
//! by calling [`std::mem::forget`] on the Catalog, which skips every Drop
//! impl underneath it — including the [`powdb_storage::heap::HeapFile`]
//! Drop that would otherwise flush dirty pages. After `mem::forget`, the
//! in-memory hot-page cache is leaked, the heap file on disk has only the
//! zeroed pages allocated during insert (no row data), and the WAL file
//! holds every record that was `wal.flush()`ed before the crash.
//!
//! The recovery path is then [`Catalog::open`] → [`Catalog::replay_wal`],
//! which reads every WAL record and re-applies it to the freshly-reopened
//! (empty) heap, restoring every row.

use powdb_storage::catalog::Catalog;
use powdb_storage::types::{ColumnDef, RowId, Schema, TypeId, Value};

fn temp_dir(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "powdb_wal_recovery_{name}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn user_schema() -> Schema {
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
        ],
    }
}

/// Primary test: insert 100 rows, simulate a crash by `mem::forget`-ing
/// the catalog (so no heap flush, no WAL truncate), reopen, and assert
/// every row comes back via WAL replay.
#[test]
fn test_crash_recovery_100_rows() {
    let dir = temp_dir("crash_100");
    std::fs::create_dir_all(&dir).unwrap();

    // ── Session 1: create, insert 100 rows, simulate crash ─────────────
    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema()).unwrap();
        for i in 0..100i64 {
            cat.insert(
                "users",
                &vec![Value::Int(i), Value::Str(format!("user_{i}"))],
            )
            .unwrap();
        }
        // Mission B (post-review): `wal_log` no longer flushes per call
        // — the Engine flushes at statement boundary. Tests that bypass
        // the Engine must flush explicitly before simulating a crash.
        cat.sync_wal().unwrap();
        // Crash simulation: skip every Drop underneath the Catalog so
        // the in-memory hot-page cache is lost. The WAL file on disk
        // now holds all 100 records (we just synced).
        std::mem::forget(cat);
    }

    // ── Session 2: reopen and expect replay to restore all 100 rows ────
    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("users").unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(
            rows.len(),
            100,
            "expected 100 rows after WAL replay, got {}",
            rows.len()
        );
        // Spot-check the full id range — order after replay is
        // determined by the insert order in the WAL.
        let mut ids: Vec<i64> = rows
            .iter()
            .map(|(_, r)| match &r[0] {
                Value::Int(i) => *i,
                _ => panic!("expected Int id"),
            })
            .collect();
        ids.sort();
        assert_eq!(ids.first(), Some(&0));
        assert_eq!(ids.last(), Some(&99));
        // And make sure every id 0..100 is present (no gaps, no dupes).
        let expected: Vec<i64> = (0..100).collect();
        assert_eq!(ids, expected);
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// Clean-shutdown control: if the catalog drops normally (calling its
/// own checkpoint), the WAL is truncated and replay on the next open is
/// a no-op. Verifies that normal-close paths don't re-apply records on
/// top of the already-persistent heap.
#[test]
fn test_clean_shutdown_no_replay() {
    let dir = temp_dir("clean");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema()).unwrap();
        for i in 0..50i64 {
            cat.insert(
                "users",
                &vec![Value::Int(i), Value::Str(format!("clean_{i}"))],
            )
            .unwrap();
        }
        // Drop runs Catalog::checkpoint which flushes the heap and
        // truncates the WAL.
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("users").unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(
            rows.len(),
            50,
            "clean shutdown should persist exactly 50 rows, got {}",
            rows.len()
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// Rollback regression: uncommitted inserts that span multiple heap pages
/// leave one dirty hot page plus earlier parked dirty pages in the deferred
/// dirty buffer. `ROLLBACK` must discard both layers before replacing the
/// catalog; otherwise the old catalog's drop/checkpoint path can leak the
/// rolled-back rows to disk.
#[test]
fn test_rollback_discards_multi_page_dirty_inserts() {
    let dir = temp_dir("rollback_multi_page");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema()).unwrap();
        cat.checkpoint().unwrap();

        // Each row is large enough that this batch crosses many 4KiB pages,
        // forcing HeapFile to park previous dirty hot pages in dirty_buffer.
        let payload = "x".repeat(900);
        for i in 0..40i64 {
            cat.insert(
                "users",
                &vec![Value::Int(i), Value::Str(format!("{payload}_{i}"))],
            )
            .unwrap();
        }

        let visible_before_rollback = cat
            .scan("users")
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap()
            .len();
        assert_eq!(
            visible_before_rollback, 40,
            "uncommitted rows should be visible inside the transaction"
        );

        cat.rollback_to_last_sync().unwrap();

        let visible_after_rollback = cat
            .scan("users")
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap()
            .len();
        assert_eq!(
            visible_after_rollback, 0,
            "rollback must drop hot and buffered dirty pages"
        );
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("users").unwrap().map(|r| r.unwrap()).collect();
        assert!(
            rows.is_empty(),
            "rolled-back multi-page dirty inserts must not persist after reopen"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn checkpoint_refuses_active_transaction_and_drop_does_not_persist_it() {
    let dir = temp_dir("checkpoint_active_tx");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema()).unwrap();
        cat.checkpoint().unwrap();
        cat.begin_transaction().unwrap();

        let payload = "x".repeat(900);
        for i in 0..40i64 {
            cat.insert(
                "users",
                &vec![Value::Int(i), Value::Str(format!("{payload}_{i}"))],
            )
            .unwrap();
        }
        cat.sync_wal().unwrap();

        let err = cat.checkpoint().unwrap_err();
        assert!(
            err.to_string().contains("transaction is active"),
            "checkpoint must fail closed during an active transaction, got: {err}"
        );
        assert_eq!(
            cat.scan("users")
                .unwrap()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            40,
            "uncommitted rows remain visible inside the active transaction"
        );
        // Drop runs while the transaction is still active. It must discard
        // dirty heap state and leave WAL recovery to ignore the uncommitted tx,
        // not checkpoint the rows into the durable heap.
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        assert_eq!(
            cat.scan("users")
                .unwrap()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            0,
            "active transaction rows must not persist after checkpoint refusal and drop"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// Delete recovery: insert some rows cleanly, then delete a few, crash.
/// Replay should reapply the deletes on the freshly-opened heap. This is
/// an explicit check that deletes are idempotent on replay — a "double
/// delete" of an already-missing slot is a no-op at the heap layer.
#[test]
fn test_crash_recovery_deletes_idempotent() {
    let dir = temp_dir("delete_idem");
    std::fs::create_dir_all(&dir).unwrap();

    // Session 1: insert cleanly (will be checkpointed on drop).
    let rids_to_keep;
    let rids_to_delete;
    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema()).unwrap();
        let mut all = Vec::new();
        for i in 0..20i64 {
            let rid = cat
                .insert(
                    "users",
                    &vec![Value::Int(i), Value::Str(format!("row_{i}"))],
                )
                .unwrap();
            all.push(rid);
        }
        rids_to_delete = all[0..5].to_vec();
        rids_to_keep = all[5..].to_vec();
        // Clean drop: heap flushed, WAL truncated.
    }

    // Session 2: delete 5 rows, then simulate a crash. The WAL now
    // contains exactly 5 Delete records. The heap on disk still has
    // all 20 rows (the deletes weren't checkpointed).
    {
        let mut cat = Catalog::open(&dir).unwrap();
        for rid in &rids_to_delete {
            cat.delete("users", *rid).unwrap();
        }
        // Mission B (post-review): WAL flush is now statement-boundary,
        // so this test (which bypasses the Engine) must explicitly sync
        // before the crash simulation.
        cat.sync_wal().unwrap();
        std::mem::forget(cat);
    }

    // Session 3: reopen → replay the 5 Delete records → should end up
    // with 15 rows, and replay must be safely a no-op for any delete
    // whose slot is already gone.
    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("users").unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(
            rows.len(),
            15,
            "after delete replay expected 15 rows, got {}",
            rows.len()
        );
        for rid in &rids_to_keep {
            assert!(
                cat.get("users", *rid).expect("read row").is_some(),
                "kept rid {rid:?} should still exist"
            );
        }
        for rid in &rids_to_delete {
            assert!(
                cat.get("users", *rid).expect("read row").is_none(),
                "deleted rid {rid:?} must be gone after replay"
            );
        }
    }

    // Session 4 (idempotence check): reopen the now-clean catalog
    // again. The previous open truncated the WAL at the end of replay,
    // so this open should be a pure no-op and the row count stays 15.
    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("users").unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(rows.len(), 15);
    }

    std::fs::remove_dir_all(&dir).ok();
}

// ─── Mission B2: executor fast-path bypass recovery ────────────────────────
//
// These tests cover the WAL-logged wrappers (`update_row_bytes_logged`,
// `patch_var_col_logged`, `scan_delete_matching_logged`) that the query
// executor now routes its hot-path variants through. Before Mission B2,
// all three bypassed the WAL entirely — a crash between the mutation and
// the next checkpoint would silently lose the write on replay. Each test
// simulates exactly that crash and asserts the mutation survives.

fn user_schema_with_age() -> Schema {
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

/// Fixed-width in-place patch via `update_row_bytes_logged`. Simulates the
/// executor's `update_by_pk` fast path: insert cleanly, patch `age` through
/// the byte-level closure, crash, reopen, verify the patch replayed.
#[test]
fn test_crash_recovery_update_by_pk_fast_path() {
    let dir = temp_dir("update_pk_fast");
    std::fs::create_dir_all(&dir).unwrap();

    let target_rid: RowId;
    // Session 1: insert cleanly, then the real work — one logged update
    // via the fast-path wrapper, then crash without checkpoint.
    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema_with_age()).unwrap();
        let mut all = Vec::new();
        for i in 0..10i64 {
            let rid = cat
                .insert(
                    "users",
                    &vec![
                        Value::Int(i),
                        Value::Str(format!("user_{i}")),
                        Value::Int(20 + i),
                    ],
                )
                .unwrap();
            all.push(rid);
        }
        // Clean-checkpoint the inserts so the heap has all 10 rows on
        // disk and the WAL is empty going into the fast-path update.
        cat.checkpoint().unwrap();

        // Row 5 is our target: patch age from 25 → 999 via the logged
        // byte-mutation wrapper. This is the exact API the executor's
        // `try_execute_update_pk_fast` now routes through.
        target_rid = all[5];
        let schema = cat.schema("users").unwrap().clone();
        let layout = powdb_storage::row::RowLayout::new(&schema);
        let bitmap_size = layout.bitmap_size();
        // age is column index 2 — fixed Int, 8 bytes.
        let age_off =
            powdb_storage::row::ROW_PREFIX_SIZE + 2 + bitmap_size + layout.fixed_offset(2).unwrap();
        let row_prefix = powdb_storage::row::ROW_PREFIX_SIZE;
        let age_bitmap_byte = row_prefix + 2;
        let age_bit_mask = 1u8 << 2;
        let new_age: i64 = 999;
        let ok = cat
            .update_row_bytes_logged("users", target_rid, |row| {
                row[age_bitmap_byte] &= !age_bit_mask;
                row[age_off..age_off + 8].copy_from_slice(&new_age.to_le_bytes());
            })
            .unwrap();
        assert!(ok, "update_row_bytes_logged should find the row");

        // Mission B (post-review): WAL flush is statement-boundary now.
        // Bypass-the-Engine tests must sync explicitly before crashing.
        cat.sync_wal().unwrap();
        // Crash — skip every Drop, leaving the WAL with exactly one
        // Update record and the heap on disk still showing age=25.
        std::mem::forget(cat);
    }

    // Session 2: reopen, replay, confirm the update landed.
    {
        let cat = Catalog::open(&dir).unwrap();
        let row = cat
            .get("users", target_rid)
            .expect("read row")
            .expect("row 5 should exist after replay");
        assert_eq!(row[0], Value::Int(5));
        assert_eq!(
            row[2],
            Value::Int(999),
            "update_row_bytes_logged should replay the age patch"
        );
        // And a crude sanity check: every other row kept its original age.
        let mut saw_999 = 0;
        for (_, r) in cat.scan("users").unwrap().map(|r| r.unwrap()) {
            if let Value::Int(999) = r[2] {
                saw_999 += 1;
            }
        }
        assert_eq!(saw_999, 1, "exactly one row should have age=999");
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// Var-column shrink via `patch_var_col_logged`. Writes a longer name
/// cleanly, then shrinks it through the logged wrapper, crash, reopen,
/// verify the shorter name replayed.
#[test]
fn test_crash_recovery_var_col_update() {
    let dir = temp_dir("var_col_update");
    std::fs::create_dir_all(&dir).unwrap();

    let target_rid: RowId;
    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema_with_age()).unwrap();
        let mut all = Vec::new();
        for i in 0..10i64 {
            let rid = cat
                .insert(
                    "users",
                    &vec![
                        Value::Int(i),
                        // Pad the name so we have room to shrink.
                        Value::Str(format!("original_user_name_{i}")),
                        Value::Int(20 + i),
                    ],
                )
                .unwrap();
            all.push(rid);
        }
        cat.checkpoint().unwrap();

        target_rid = all[3];
        // Shrink the name column (index 1) from 21 chars to 1 char via
        // the var-col fast path. Strictly smaller, so `patch_var_col_logged`
        // stays on the in-place shrink path.
        let ok = cat
            .patch_var_col_logged("users", target_rid, 1, Some(b"x"))
            .unwrap();
        assert!(ok, "patch_var_col_logged should succeed on shrink");

        // Mission B (post-review): statement-boundary WAL flush — sync
        // explicitly before the crash since this test bypasses the Engine.
        cat.sync_wal().unwrap();
        std::mem::forget(cat);
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let row = cat
            .get("users", target_rid)
            .expect("read row")
            .expect("row 3 should exist after replay");
        assert_eq!(row[0], Value::Int(3));
        assert_eq!(
            row[1],
            Value::Str("x".into()),
            "patch_var_col_logged should replay the var-col shrink"
        );
        // Other rows should still have their original names.
        let cnt_short = cat
            .scan("users")
            .unwrap()
            .filter(|item| matches!(&item.as_ref().unwrap().1[1], Value::Str(s) if s == "x"))
            .count();
        assert_eq!(cnt_short, 1, "exactly one row should have the shrunk name");
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// Single-pass filtered delete via `scan_delete_matching_logged`. Inserts
/// cleanly, deletes every row where age > 50 through the logged variant,
/// crash, reopen, verify only the matching rows are gone.
#[test]
fn test_crash_recovery_delete_by_filter() {
    let dir = temp_dir("delete_filter");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema_with_age()).unwrap();
        for i in 0..100i64 {
            cat.insert(
                "users",
                &vec![
                    Value::Int(i),
                    Value::Str(format!("user_{i}")),
                    Value::Int(i), // age = id for a clean age > 50 filter
                ],
            )
            .unwrap();
        }
        cat.checkpoint().unwrap();

        // Delete every row whose age > 50 via the raw-bytes predicate.
        // This is the exact shape the executor's `Delete(Filter(SeqScan))`
        // fast path now routes through.
        let schema = cat.schema("users").unwrap().clone();
        let layout = powdb_storage::row::RowLayout::new(&schema);
        let count = cat
            .scan_delete_matching_logged("users", |data| {
                match powdb_storage::row::decode_column(&schema, &layout, data, 2).unwrap() {
                    Value::Int(v) => v > 50,
                    _ => false,
                }
            })
            .unwrap();
        assert_eq!(count, 49, "ages 51..=99 inclusive is 49 rows");

        // Mission B (post-review): statement-boundary WAL flush — sync
        // explicitly before the crash since this test bypasses the Engine.
        cat.sync_wal().unwrap();
        std::mem::forget(cat);
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("users").unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(
            rows.len(),
            51,
            "expected 100 − 49 = 51 rows after replay of filtered delete"
        );
        // Every surviving row must have age <= 50.
        for (_, r) in &rows {
            if let Value::Int(v) = &r[2] {
                assert!(*v <= 50, "surviving row has age {v} > 50");
            } else {
                panic!("expected Int age");
            }
        }
        // And every id from 0..=50 must still be present.
        let mut ids: Vec<i64> = rows
            .iter()
            .map(|(_, r)| match &r[0] {
                Value::Int(i) => *i,
                _ => panic!(),
            })
            .collect();
        ids.sort();
        let expected: Vec<i64> = (0..=50).collect();
        assert_eq!(ids, expected);
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// Explicit checkpoint then additional inserts, then crash. After
/// reopen, the post-checkpoint rows must be recovered via replay, and
/// the pre-checkpoint rows (which are fully on disk) must NOT be
/// duplicated. This works because `Catalog::checkpoint` truncates the
/// WAL, so the replay only sees the post-checkpoint inserts.
#[test]
fn test_checkpoint_then_crash_no_duplicates() {
    let dir = temp_dir("checkpoint_crash");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema()).unwrap();
        for i in 0..30i64 {
            cat.insert("users", &vec![Value::Int(i), Value::Str(format!("a_{i}"))])
                .unwrap();
        }
        // Explicit checkpoint: heap flushed, WAL truncated.
        cat.checkpoint().unwrap();
        // Now log 10 more inserts. These go into the WAL but the
        // hot-page cache still holds them.
        for i in 30..40i64 {
            cat.insert("users", &vec![Value::Int(i), Value::Str(format!("b_{i}"))])
                .unwrap();
        }
        // Mission B (post-review): statement-boundary WAL flush — sync
        // explicitly before the crash since this test bypasses the Engine.
        cat.sync_wal().unwrap();
        // Crash — the post-checkpoint 10 rows are only in the WAL.
        std::mem::forget(cat);
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("users").unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(
            rows.len(),
            40,
            "expected 30 pre-checkpoint + 10 replayed = 40 rows, got {}",
            rows.len()
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// A large uncommitted explicit transaction (>64 KiB so records spill out of
/// the WAL BufWriter to the OS file) must perform zero mid-tx fsyncs and
/// must NOT replay any of its rows after a hard crash, while preserving prior
/// committed rows.
#[test]
fn large_uncommitted_transaction_exceeding_wal_buffer_does_not_replay_on_crash() {
    let dir = temp_dir("large_uncommitted_spill");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema()).unwrap();
        cat.insert(
            "users",
            &vec![Value::Int(0), Value::Str("committed".into())],
        )
        .unwrap();
        cat.commit_autocommit().unwrap();

        let base_fsyncs = cat.wal_fsync_count();
        cat.begin_transaction().unwrap();
        let pad = "p".repeat(120);
        for i in 1..=1_500i64 {
            cat.insert(
                "users",
                &vec![Value::Int(i), Value::Str(format!("{pad}_{i}"))],
            )
            .unwrap();
        }
        assert_eq!(
            cat.wal_fsync_count() - base_fsyncs,
            0,
            "BEGIN and uncommitted inserts must not issue fsyncs before COMMIT"
        );
        // Verify bytes actually spilled past the 64 KiB BufWriter to the OS file.
        let wal_size = std::fs::metadata(dir.join("wal.log")).unwrap().len();
        assert!(
            wal_size > 64 * 1024,
            "expected uncommitted tx to spill past 64 KiB buffer, got {wal_size} bytes"
        );
        std::mem::forget(cat);
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("users").unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(
            rows.len(),
            1,
            "only the pre-tx committed row may survive an uncommitted tx crash"
        );
        assert_eq!(rows[0].1[0], Value::Int(0));
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// A large explicit transaction (>64 KiB WAL bytes) must pay exactly ONE
/// fsync on COMMIT, and every acknowledged row must survive a hard crash.
#[test]
fn large_transaction_commit_uses_single_fsync_and_survives_crash() {
    let dir = temp_dir("large_tx_single_fsync");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema()).unwrap();
        cat.checkpoint().unwrap();

        let base_fsyncs = cat.wal_fsync_count();
        cat.begin_transaction().unwrap();
        let pad = "q".repeat(120);
        for i in 0..1_500i64 {
            cat.insert(
                "users",
                &vec![Value::Int(i), Value::Str(format!("{pad}_{i}"))],
            )
            .unwrap();
        }
        assert_eq!(cat.wal_fsync_count() - base_fsyncs, 0);
        cat.commit_transaction().unwrap();
        assert_eq!(
            cat.wal_fsync_count() - base_fsyncs,
            1,
            "entire transaction (BEGIN + 1500 rows + COMMIT) must cost exactly 1 fsync"
        );
        std::mem::forget(cat);
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("users").unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(
            rows.len(),
            1_500,
            "all 1500 committed rows must survive crash"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// Rolling back a large explicit transaction that spilled past the 64 KiB
/// BufWriter must cleanly truncate the WAL and leave subsequent commits intact
/// across a hard crash.
#[test]
fn large_transaction_rollback_truncates_spilled_wal_records() {
    let dir = temp_dir("large_tx_rollback_spill");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(user_schema()).unwrap();
        cat.insert("users", &vec![Value::Int(1), Value::Str("before".into())])
            .unwrap();
        cat.commit_autocommit().unwrap();

        cat.begin_transaction().unwrap();
        let pad = "r".repeat(120);
        for i in 10..1_510i64 {
            cat.insert(
                "users",
                &vec![Value::Int(i), Value::Str(format!("{pad}_{i}"))],
            )
            .unwrap();
        }
        cat.rollback_to_last_sync().unwrap();

        cat.insert("users", &vec![Value::Int(2), Value::Str("after".into())])
            .unwrap();
        cat.commit_autocommit().unwrap();
        std::mem::forget(cat);
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let mut ids: Vec<i64> = cat
            .scan("users")
            .unwrap()
            .map(|r| match r.unwrap().1[0] {
                Value::Int(v) => v,
                _ => panic!("expected Int"),
            })
            .collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2]);
    }

    std::fs::remove_dir_all(&dir).ok();
}

fn post_like_schema() -> Schema {
    Schema {
        table_name: "Post".into(),
        columns: vec![
            ColumnDef {
                name: "id".into(),
                type_id: TypeId::Int,
                required: true,
                position: 0,
            },
            ColumnDef {
                name: "user_id".into(),
                type_id: TypeId::Str,
                required: true,
                position: 1,
            },
            ColumnDef {
                name: "status".into(),
                type_id: TypeId::Str,
                required: true,
                position: 2,
            },
            ColumnDef {
                name: "score".into(),
                type_id: TypeId::Int,
                required: true,
                position: 3,
            },
            ColumnDef {
                name: "created_at".into(),
                type_id: TypeId::DateTime,
                required: true,
                position: 4,
            },
        ],
    }
}

/// Growing a non-indexed var column via `patch_var_cols_growing_logged` (both
/// in-place and relocating across pages) must keep unique and non-unique
/// indexes consistent and survive a hard crash with exact replay.
#[test]
fn growing_var_col_batch_update_repoints_indexes_and_survives_crash() {
    let dir = temp_dir("grow_var_col_batch");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(post_like_schema()).unwrap();
        cat.create_index_unique("Post", "id", true).unwrap();
        cat.create_index("Post", "user_id").unwrap();
        cat.create_index("Post", "created_at").unwrap();

        let rows: Vec<Vec<Value>> = (0..600i64)
            .map(|i| {
                vec![
                    Value::Int(i),
                    Value::Str(format!("u{:02}", i % 20)),
                    Value::Str(if i % 2 == 0 {
                        "draft".into()
                    } else {
                        "active".into()
                    }),
                    Value::Int(i % 100),
                    Value::DateTime(1_700_000_000_000_000 + (i % 50) * 1_000),
                ]
            })
            .collect();
        cat.insert_many("Post", &rows).unwrap();
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();

        // Collect all rids with score < 30 and grow `status` significantly to
        // force both in-place updates and cross-page relocations.
        let target_rids: Vec<_> = cat
            .scan("Post")
            .unwrap()
            .filter_map(|r| {
                let (rid, row) = r.unwrap();
                matches!(row[3], Value::Int(s) if s < 30).then_some(rid)
            })
            .collect();
        assert_eq!(target_rids.len(), 180);

        cat.begin_statement_transaction().unwrap();
        let (updated, unhandled) = cat
            .patch_var_cols_growing_logged(
                "Post",
                &target_rids,
                2,
                Some(b"flagged_with_much_longer_status_text_to_force_relocation"),
            )
            .unwrap();
        cat.commit_transaction().unwrap();
        assert_eq!(updated, 180);
        assert!(unhandled.is_empty());

        // Verify all 3 indexes find the updated rows right away.
        let tbl = cat.get_table("Post").unwrap();
        for i in 0..600i64 {
            let (_, row) = tbl
                .index_lookup("id", &Value::Int(i))
                .unwrap()
                .expect("unique id lookup must find relocated row");
            let want = if i % 100 < 30 {
                "flagged_with_much_longer_status_text_to_force_relocation"
            } else if i % 2 == 0 {
                "draft"
            } else {
                "active"
            };
            assert_eq!(row[2], Value::Str(want.into()));
        }
        assert_eq!(
            tbl.index_lookup_all("user_id", &Value::Str("u00".into()))
                .len(),
            30
        );
        assert_eq!(
            tbl.index_lookup_all("created_at", &Value::DateTime(1_700_000_000_000_000))
                .len(),
            12
        );

        std::mem::forget(cat);
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let tbl = cat.get_table("Post").unwrap();
        let mut flagged = 0usize;
        for i in 0..600i64 {
            let (_, row) = tbl
                .index_lookup("id", &Value::Int(i))
                .unwrap()
                .expect("id lookup must succeed after crash recovery");
            if i % 100 < 30 {
                assert_eq!(
                    row[2],
                    Value::Str("flagged_with_much_longer_status_text_to_force_relocation".into())
                );
                flagged += 1;
            }
        }
        assert_eq!(flagged, 180);
        assert_eq!(
            tbl.index_lookup_all("user_id", &Value::Str("u00".into()))
                .len(),
            30
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// Filtered bulk delete on a table with mixed unique int + non-unique str +
/// non-unique datetime indexes must compact every index accurately and replay
/// cleanly across a hard crash.
#[test]
fn batch_delete_with_mixed_indexes_and_crash_recovery() {
    let dir = temp_dir("batch_delete_mixed_idx");
    std::fs::create_dir_all(&dir).unwrap();

    {
        let mut cat = Catalog::create(&dir).unwrap();
        cat.create_table(post_like_schema()).unwrap();
        cat.create_index_unique("Post", "id", true).unwrap();
        cat.create_index("Post", "user_id").unwrap();
        cat.create_index("Post", "created_at").unwrap();

        let rows: Vec<Vec<Value>> = (0..500i64)
            .map(|i| {
                vec![
                    Value::Int(i),
                    Value::Str(format!("u{:02}", i % 25)),
                    Value::Str("active".into()),
                    Value::Int(i % 10),
                    Value::DateTime(1_700_000_000_000_000 + (i % 10) * 1_000),
                ]
            })
            .collect();
        cat.insert_many("Post", &rows).unwrap();
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();

        let schema = cat.schema("Post").unwrap().clone();
        let layout = powdb_storage::row::RowLayout::new(&schema);
        cat.begin_statement_transaction().unwrap();
        let deleted = cat
            .scan_delete_matching_logged("Post", |bytes| {
                matches!(
                    powdb_storage::row::decode_column(&schema, &layout, bytes, 3).unwrap(),
                    Value::Int(s) if s >= 6
                )
            })
            .unwrap();
        cat.commit_transaction().unwrap();
        assert_eq!(deleted, 200);

        let tbl = cat.get_table("Post").unwrap();
        assert_eq!(tbl.index("id").unwrap().stats().total_entries, 300);
        assert_eq!(tbl.index("user_id").unwrap().stats().total_entries, 300);
        assert_eq!(tbl.index("created_at").unwrap().stats().total_entries, 300);
        assert_eq!(tbl.index("created_at").unwrap().stats().distinct_keys, 6);

        std::mem::forget(cat);
    }

    {
        let cat = Catalog::open(&dir).unwrap();
        let rows: Vec<_> = cat.scan("Post").unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(rows.len(), 300);
        let tbl = cat.get_table("Post").unwrap();
        assert_eq!(tbl.index("id").unwrap().stats().total_entries, 300);
        assert_eq!(tbl.index("user_id").unwrap().stats().total_entries, 300);
        assert_eq!(tbl.index("created_at").unwrap().stats().distinct_keys, 6);
    }

    std::fs::remove_dir_all(&dir).ok();
}
