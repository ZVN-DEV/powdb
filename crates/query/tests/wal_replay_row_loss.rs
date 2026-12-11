//! ENG-9339: WAL replay dropped an acknowledged, committed row.
//!
//! Live, `HeapFile::insert` compacted a candidate page without logging it
//! even when the row then went elsewhere. A later growing UPDATE fit in place
//! on the compacted page and was logged as an in-place Update record. Replay
//! started from the uncompacted page, found no room, and relocated the row
//! into the next free slot. The next Insert record named that slot, and
//! `Page::insert_at_slot` answered "already present". The committed row was
//! never written and recovery then truncated the log, so the loss was
//! permanent.
//!
//! Replay does not only run after a crash: ROLLBACK, and the rollback of a
//! failed autocommit statement, reopen the catalog and replay the log. So the
//! same row could vanish with no crash at all.
//!
//! Both statement logs are reproductions from a kill -9 torture run. The
//! crash log is the review's minimized repro (statement 4 fails with a unique
//! violation by design: its rollback is a replay too). The rollback log was
//! minimized from a 172-statement torture log to these 12 statements. Both
//! failed on v0.30.0.

use powdb_query::executor::Engine;
use powdb_query::result::QueryResult;
use powdb_storage::types::Value;

const CRASH_LOG: &str = include_str!("fixtures/wal_replay_crash_row_loss.powql");
const ROLLBACK_LOG: &str = include_str!("fixtures/wal_replay_rollback_row_loss.powql");

fn statements(log: &str) -> Vec<&str> {
    log.lines().filter(|line| !line.trim().is_empty()).collect()
}

/// Every row, sorted, rendered whole so a changed value is caught as well as a
/// missing or extra row.
fn table(engine: &mut Engine) -> Vec<String> {
    match engine
        .execute_powql("Acct { .id, .grp, .val, .note }")
        .unwrap()
    {
        QueryResult::Rows { rows, .. } => {
            let mut rendered: Vec<String> = rows.iter().map(|row| format!("{row:?}")).collect();
            rendered.sort();
            rendered
        }
        other => panic!("unexpected result {other:?}"),
    }
}

/// [`table`], or nothing before the schema statements have run.
fn table_if_exists(engine: &mut Engine) -> Option<Vec<String>> {
    engine
        .execute_powql("Acct { .id }")
        .ok()
        .map(|_| table(engine))
}

fn ids(engine: &mut Engine) -> Vec<i64> {
    match engine.execute_powql("Acct { .id }").unwrap() {
        QueryResult::Rows { rows, .. } => {
            let mut ids: Vec<i64> = rows
                .iter()
                .map(|row| match &row[0] {
                    Value::Int(id) => *id,
                    other => panic!("unexpected id {other:?}"),
                })
                .collect();
            ids.sort_unstable();
            ids
        }
        other => panic!("unexpected result {other:?}"),
    }
}

/// The id index has to agree with the heap after recovery, row for row.
fn assert_id_index_matches_heap(engine: &mut Engine, ids: &[i64]) {
    for id in ids {
        match engine
            .execute_powql(&format!("Acct filter .id = {id} {{ .id }}"))
            .unwrap()
        {
            QueryResult::Rows { rows, .. } => {
                assert_eq!(
                    rows.len(),
                    1,
                    "id {id}: index lookup disagrees with the heap"
                )
            }
            other => panic!("unexpected result {other:?}"),
        }
    }
}

#[test]
fn a_committed_row_survives_a_crash_after_an_unlogged_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let stmts = statements(CRASH_LOG);
    assert_eq!(stmts.len(), 11);
    let before = {
        let mut engine = Engine::new(dir.path()).unwrap();
        for (index, statement) in stmts.iter().enumerate() {
            let result = engine.execute_powql(statement);
            // Statement 4 repeats an id from statement 3 on purpose.
            if index == 3 {
                assert!(result.is_err(), "statement 4 must fail and roll back");
            } else {
                result.unwrap_or_else(|error| panic!("statement {} failed: {error}", index + 1));
            }
        }
        let before = table(&mut engine);
        assert!(ids(&mut engine).contains(&1124));
        std::mem::forget(engine); // kill -9: no checkpoint, no clean close
        before
    };

    let mut engine = Engine::new(dir.path()).unwrap();
    let after = table(&mut engine);
    let after_ids = ids(&mut engine);
    assert!(
        after_ids.contains(&1124),
        "acknowledged row 1124 was lost by recovery ({} rows before, {} after)",
        before.len(),
        after.len()
    );
    assert_eq!(
        before, after,
        "recovery must bring back exactly the committed rows"
    );
    assert_id_index_matches_heap(&mut engine, &after_ids);

    // A second crash and recovery must be a no-op as well.
    std::mem::forget(engine);
    let mut engine = Engine::new(dir.path()).unwrap();
    assert_eq!(table(&mut engine), before);
}

#[test]
fn rollback_does_not_drop_a_committed_row() {
    let dir = tempfile::tempdir().unwrap();
    let stmts = statements(ROLLBACK_LOG);
    let (rollback, rest) = stmts.split_last().unwrap();
    let (begin, setup) = rest.split_last().unwrap();
    assert_eq!((*begin, *rollback), ("begin", "rollback"));

    let mut engine = Engine::new(dir.path()).unwrap();
    let mut failed = Vec::new();
    for (index, statement) in setup.iter().enumerate() {
        let before = table_if_exists(&mut engine);
        if engine.execute_powql(statement).is_err() {
            // A failed autocommit statement is rolled back by replaying the
            // log, so it must leave the table exactly as it found it.
            assert_eq!(
                table_if_exists(&mut engine),
                before,
                "the rollback of failed statement {} changed committed rows",
                index + 1
            );
            failed.push(index + 1);
        }
    }
    // Statement 6 repeats an id from statement 3 on purpose.
    assert_eq!(failed, vec![6], "only statement 6 is meant to fail");
    let committed = table(&mut engine);
    engine.execute_powql(begin).unwrap();
    engine.execute_powql(rollback).unwrap();
    let after = table(&mut engine);
    assert_eq!(
        committed.len(),
        after.len(),
        "an empty transaction's rollback changed the row count"
    );
    assert_eq!(
        committed, after,
        "rollback must leave every committed row exactly as it was"
    );
    let after_ids = ids(&mut engine);
    assert_id_index_matches_heap(&mut engine, &after_ids);

    // The rolled-back state is also what a crash recovers.
    std::mem::forget(engine);
    let mut engine = Engine::new(dir.path()).unwrap();
    assert_eq!(table(&mut engine), committed);
}
