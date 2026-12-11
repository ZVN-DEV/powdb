//! Multi-client write-batcher durability, coalescing, mixed-error isolation,
//! timeout cleanup, and real SIGKILL crash recovery tests.

mod common;

use std::sync::{Arc, RwLock};
use std::time::Duration;

use common::{
    encode_connect, encode_query, read_message, read_response, read_response_message, InprocServer,
};
#[cfg(unix)]
use common::{send_sigkill, spawn_server_bound_env, wait_for_bind, wait_with_timeout};
use powdb_server::protocol::{ErrorClass, Message};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const MSG_CONNECT_OK: u8 = 0x02;
const MSG_RESULT_OK: u8 = 0x09;
const MSG_RESULT_MSG: u8 = 0x0B;

fn assert_ack(resp: &[u8]) {
    assert!(
        resp[0] == MSG_RESULT_OK || resp[0] == MSG_RESULT_MSG,
        "expected ResultOk or ResultMessage, got 0x{:02X} ({:?})",
        resp[0],
        Message::decode(resp)
    );
}

async fn connect_client(addr: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(&encode_connect("testdb")).await.unwrap();
    assert_eq!(read_response(&mut stream).await[0], MSG_CONNECT_OK);
    stream
}

/// Copy a live data directory the way a process crash leaves it, and return
/// the copy's handle. Taken under the engine's write lock, so no statement is
/// half applied; read through the page cache, so WAL bytes that reached the
/// OS are there whether or not their fsync finished, and heap or index pages
/// the engine had not written back are not. Opening an engine on the copy
/// therefore runs real crash recovery (WAL replay), unlike reopening the live
/// directory or reopening after a clean drop. Lock artifacts stay behind.
fn crash_image(
    engine: &RwLock<powdb_query::executor::Engine>,
    dir: &std::path::Path,
) -> tempfile::TempDir {
    fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            // Lock artifacts describe the live process, not the data.
            if name == powdb_storage::data_dir::WRITER_LOCK_FILE
                || name == powdb_storage::data_dir::READERS_DIR
            {
                continue;
            }
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&path, &dst.join(&name));
            } else {
                std::fs::copy(&path, dst.join(&name)).unwrap();
            }
        }
    }
    let image = tempfile::tempdir().unwrap();
    let _quiesced = engine.write().unwrap();
    copy_dir(dir, image.path());
    image
}

fn scalar(engine: &mut powdb_query::executor::Engine, q: &str) -> String {
    format!("{:?}", engine.execute_powql(q).unwrap())
}

/// Concurrent autocommit writers + concurrent readers coalesce fsyncs through
/// `WriteBatcher` while every write is durable and every read sees valid data.
#[tokio::test]
async fn concurrent_writers_and_readers_coalesce_fsyncs() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(RwLock::new(
        powdb_query::executor::Engine::new(tmp.path()).unwrap(),
    ));
    let (addr, _handle) = InprocServer::default().start(Arc::clone(&engine)).await;
    let addr_str = addr.to_string();

    let mut setup = connect_client(&addr_str).await;
    setup
        .write_all(&encode_query(
            "type Item { required unique id: int, required v: int }",
        ))
        .await
        .unwrap();
    assert_ack(&read_response(&mut setup).await);
    setup
        .write_all(&encode_query("insert Item { id := 0, v := 0 }"))
        .await
        .unwrap();
    assert_eq!(read_response(&mut setup).await[0], MSG_RESULT_OK);
    drop(setup);

    const WRITERS: usize = 16;
    const PER_WRITER: usize = 20;
    const READERS: usize = 8;
    const TOTAL_WRITES: usize = WRITERS * PER_WRITER;

    let base_fsyncs = engine.read().unwrap().wal_fsync_count();
    let barrier = Arc::new(tokio::sync::Barrier::new(WRITERS + READERS));
    let mut handles = Vec::new();

    for w in 0..WRITERS {
        let addr_c = addr_str.clone();
        let barrier_c = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            let mut stream = connect_client(&addr_c).await;
            barrier_c.wait().await;
            for i in 0..PER_WRITER {
                let id = 1 + w * PER_WRITER + i;
                stream
                    .write_all(&encode_query(&format!(
                        "insert Item {{ id := {id}, v := {} }}",
                        id * 3
                    )))
                    .await
                    .unwrap();
                match read_response_message(&mut stream).await {
                    Message::ResultOk { affected } => assert_eq!(affected, 1),
                    other => panic!("writer {w} iter {i} got unexpected reply: {other:?}"),
                }
            }
        }));
    }

    for r in 0..READERS {
        let addr_c = addr_str.clone();
        let barrier_c = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            let mut stream = connect_client(&addr_c).await;
            barrier_c.wait().await;
            for _ in 0..40 {
                stream
                    .write_all(&encode_query("Item filter .id = 0 { .id, .v }"))
                    .await
                    .unwrap();
                match read_response_message(&mut stream).await {
                    Message::ResultRows { rows, .. } => assert_eq!(rows.len(), 1),
                    other => panic!("reader {r} got unexpected reply: {other:?}"),
                }
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    let fsyncs = engine.read().unwrap().wal_fsync_count() - base_fsyncs;
    assert!(
        fsyncs < TOTAL_WRITES as u64,
        "expected concurrent writes to coalesce fsyncs: {fsyncs} fsyncs for {TOTAL_WRITES} writes"
    );

    let mut verify = connect_client(&addr_str).await;
    verify
        .write_all(&encode_query("count(Item)"))
        .await
        .unwrap();
    match read_response_message(&mut verify).await {
        Message::ResultScalar { value } => assert_eq!(value, (TOTAL_WRITES + 1).to_string()),
        other => panic!("unexpected count reply: {other:?}"),
    }
}

/// Within a single coalesced write batch, a failing statement (unique
/// constraint violation) rolls back cleanly without corrupting or dropping its
/// valid sibling writes, and every valid sibling survives a crash: the check
/// recovers a crash image of the data directory, not a cleanly closed one.
#[tokio::test]
async fn failing_write_in_coalesced_batch_preserves_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    {
        let engine = Arc::new(RwLock::new(
            powdb_query::executor::Engine::new(tmp.path()).unwrap(),
        ));
        let (addr, _handle) = InprocServer::default().start(Arc::clone(&engine)).await;
        let addr_str = addr.to_string();

        let mut blocker = connect_client(&addr_str).await;
        blocker
            .write_all(&encode_query(
                "type U { required unique id: int, label: str }",
            ))
            .await
            .unwrap();
        assert_ack(&read_response(&mut blocker).await);
        blocker
            .write_all(&encode_query(r#"insert U { id := 1, label := "seed" }"#))
            .await
            .unwrap();
        assert_eq!(read_response(&mut blocker).await[0], MSG_RESULT_OK);

        // Hold the TxGate via an explicit transaction so all 8 writers below
        // queue into the same WriteBatcher turn before the gate opens.
        blocker.write_all(&encode_query("begin")).await.unwrap();
        assert_ack(&read_response(&mut blocker).await);

        // Submit 8 concurrent writes: ids 1 and 100 (twice) collide; 6 distinct
        // valid ids must all succeed.
        let ids: [i64; 8] = [10, 1, 11, 12, 1, 13, 14, 15];
        let mut tasks = Vec::new();
        for (idx, id) in ids.into_iter().enumerate() {
            let addr_c = addr_str.clone();
            tasks.push(tokio::spawn(async move {
                let mut s = connect_client(&addr_c).await;
                s.write_all(&encode_query(&format!(
                    r#"insert U {{ id := {id}, label := "w{idx}" }}"#
                )))
                .await
                .unwrap();
                (id, read_response_message(&mut s).await)
            }));
        }

        // Give all 8 connections time to enqueue into WriteBatcher behind the
        // held explicit transaction.
        tokio::time::sleep(Duration::from_millis(80)).await;

        blocker.write_all(&encode_query("commit")).await.unwrap();
        assert_ack(&read_response(&mut blocker).await);

        let mut ok_ids = Vec::new();
        let mut err_count = 0usize;
        for t in tasks {
            let (id, msg) = t.await.unwrap();
            match msg {
                Message::ResultOk { affected: 1 } => ok_ids.push(id),
                Message::ErrorWithClass {
                    class: ErrorClass::ConstraintViolation,
                    ..
                } => {
                    assert_eq!(id, 1);
                    err_count += 1;
                }
                Message::Error { message } if message.contains("unique constraint") => {
                    assert_eq!(id, 1);
                    err_count += 1;
                }
                other => panic!("unexpected reply for id={id}: {other:?}"),
            }
        }
        ok_ids.sort_unstable();
        assert_eq!(ok_ids, vec![10, 11, 12, 13, 14, 15]);
        assert_eq!(err_count, 2);

        // Crash-recover a copy of the directory as it stands now, with the
        // server still running: all 7 committed rows (seed + 6 valid) exist,
        // and the failed duplicates left nothing behind.
        let image = crash_image(&engine, tmp.path());
        let mut recovered = powdb_query::executor::Engine::new(image.path()).unwrap();
        assert_eq!(scalar(&mut recovered, "count(U)"), "Scalar(Int(7))");
        assert_eq!(
            scalar(&mut recovered, "count(U filter .id = 1)"),
            "Scalar(Int(1))"
        );
        for id in [10, 11, 12, 13, 14, 15] {
            assert_eq!(
                scalar(&mut recovered, &format!("count(U filter .id = {id})")),
                "Scalar(Int(1))",
                "id {id}"
            );
        }
    }
}

/// Queued writes that hit `tx_wait_timeout` abandon cleanly and leave zero
/// phantom waiters on `TxGate`, so subsequent writes succeed immediately once
/// the blocking transaction completes.
#[tokio::test]
async fn timed_out_batched_writes_do_not_leak_gate_waiters() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(RwLock::new(
        powdb_query::executor::Engine::new(tmp.path()).unwrap(),
    ));
    let (addr, _handle) = InprocServer {
        tx_wait_timeout: Duration::from_millis(100),
        ..Default::default()
    }
    .start(Arc::clone(&engine))
    .await;
    let addr_str = addr.to_string();

    let mut blocker = connect_client(&addr_str).await;
    blocker
        .write_all(&encode_query("type T { required id: int }"))
        .await
        .unwrap();
    assert_ack(&read_response(&mut blocker).await);
    blocker.write_all(&encode_query("begin")).await.unwrap();
    assert_ack(&read_response(&mut blocker).await);

    let mut tasks = Vec::new();
    for i in 0..4i64 {
        let addr_c = addr_str.clone();
        tasks.push(tokio::spawn(async move {
            let mut s = connect_client(&addr_c).await;
            s.write_all(&encode_query(&format!("insert T {{ id := {i} }}")))
                .await
                .unwrap();
            read_response_message(&mut s).await
        }));
    }
    for t in tasks {
        match t.await.unwrap() {
            Message::ErrorWithClass {
                class: ErrorClass::Timeout,
                ..
            } => {}
            Message::Error { message } if message.contains("transaction gate timeout") => {}
            other => panic!("expected tx_wait_timeout error, got {other:?}"),
        }
    }

    blocker.write_all(&encode_query("rollback")).await.unwrap();
    assert_ack(&read_response(&mut blocker).await);

    // None of the abandoned inserts may have run, and a fresh insert must work.
    blocker
        .write_all(&encode_query("insert T { id := 99 }"))
        .await
        .unwrap();
    assert_eq!(read_response(&mut blocker).await[0], MSG_RESULT_OK);
    blocker.write_all(&encode_query("count(T)")).await.unwrap();
    match read_response_message(&mut blocker).await {
        Message::ResultScalar { value } => assert_eq!(value, "1"),
        other => panic!("expected count 1, got {other:?}"),
    }
}

/// Run one query and return its rows as text (a scalar as one 1x1 row).
#[cfg(unix)]
async fn query_rows(stream: &mut TcpStream, q: &str) -> Vec<Vec<String>> {
    stream.write_all(&encode_query(q)).await.unwrap();
    match read_response_message(stream).await {
        Message::ResultRows { rows, .. } => rows,
        Message::ResultScalar { value } => vec![vec![value]],
        other => panic!("unexpected reply to {q}: {other:?}"),
    }
}

/// One client's view of its own rows: id -> (g, v, note). Clients own
/// disjoint id ranges, so each model is exact for the rows it owns.
#[cfg(unix)]
type ClientRows = std::collections::BTreeMap<i64, (i64, i64, String)>;

/// A write a crash client sends, and what it does to that client's rows if it
/// commits. A statement is atomic, so after a crash its rows are either all in
/// the "before" state or all in the "after" state.
#[cfg(unix)]
struct CrashOp {
    /// Which of the eight op shapes this is (`step % 8`).
    kind: u64,
    query: String,
    after: ClientRows,
    /// The statement must fail (a duplicate key); `after` equals before.
    expect_error: bool,
}

/// Deterministic per-client op mix over the client's own id range: single and
/// multi-row inserts (70-row batches take the batched non-unique index path),
/// point updates and deletes by unique key, filter updates that grow a string
/// column, filter deletes, and duplicate-key inserts that must roll back.
#[cfg(unix)]
fn next_crash_op(client: i64, step: u64, rng: &mut u64, rows: &ClientRows) -> CrashOp {
    let base = client * 1_000_000;
    let mut roll = || {
        *rng = rng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *rng >> 33
    };
    let next_id = base + 1 + step as i64 * 100;
    let live: Vec<i64> = rows.keys().copied().collect();
    let pick = |r: u64| live[(r % live.len() as u64) as usize];
    let mut after = rows.clone();
    let kind = if live.is_empty() { 0 } else { step % 8 };
    let query = match kind {
        0 => {
            after.insert(next_id, (next_id % 7, 0, "n".into()));
            format!(
                r#"insert Log {{ id := {next_id}, g := {}, v := 0, note := "n" }}"#,
                next_id % 7
            )
        }
        1 | 5 => {
            let n = if kind == 5 { 70 } else { 3 };
            let body: Vec<String> = (0..n)
                .map(|k| {
                    let id = next_id + k;
                    after.insert(id, (id % 7, k, "m".into()));
                    format!(
                        r#"{{ id := {id}, g := {}, v := {k}, note := "m" }}"#,
                        id % 7
                    )
                })
                .collect();
            format!("insert Log {}", body.join(", "))
        }
        2 => {
            let id = pick(roll());
            let v = step as i64;
            after.get_mut(&id).unwrap().1 = v;
            format!("Log filter .id = {id} update {{ v := {v} }}")
        }
        3 => {
            let id = pick(roll());
            after.remove(&id);
            format!("Log filter .id = {id} delete")
        }
        4 => {
            // Grow a string column on a window of the client's rows.
            let lo = pick(roll());
            let hi = lo + 40;
            let note = format!("grown-{step}-{}", "x".repeat((step % 5) as usize * 30));
            for (_, row) in after.range_mut(lo..hi) {
                row.2 = note.clone();
            }
            format!(r#"Log filter .id >= {lo} and .id < {hi} update {{ note := "{note}" }}"#)
        }
        6 => {
            let lo = pick(roll());
            let hi = lo + 3;
            let doomed: Vec<i64> = after.range(lo..hi).map(|(id, _)| *id).collect();
            for id in doomed {
                after.remove(&id);
            }
            format!("Log filter .id >= {lo} and .id < {hi} delete")
        }
        _ => {
            let id = pick(roll());
            return CrashOp {
                kind,
                query: format!(r#"insert Log {{ id := {id}, g := 0, v := 0, note := "dup" }}"#),
                after,
                expect_error: true,
            };
        }
    };
    CrashOp {
        kind,
        query,
        after,
        expect_error: false,
    }
}

/// Real process-level SIGKILL crash test under multi-client write coalescing.
///
/// 12 concurrent TCP clients run a mixed autocommit workload against a real
/// `powdb-server` in Full durability mode: single and multi-row inserts,
/// point and filter updates (including growing string updates), point and
/// filter deletes, and duplicate-key inserts that roll back inside a batch.
/// SIGKILL lands mid-burst. After restart, for every client:
///
/// - its rows equal its acknowledged state exactly, or that state plus the
///   one statement in flight when the server died (all of it, never part);
/// - no acknowledged write is missing and no row appears that the client
///   never wrote (no phantom from a failed or unacknowledged statement);
///
/// and the unique and non-unique indexes agree with a full scan.
#[cfg(unix)]
#[tokio::test]
async fn sigkill_under_concurrent_write_batching_preserves_every_ack() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, port) = spawn_server_bound_env(tmp.path(), &[], &[("POWDB_SYNC_MODE", "full")]);
    let mut setup = wait_for_bind(port, Duration::from_secs(20)).await;
    setup.write_all(&encode_connect("testdb")).await.unwrap();
    assert_eq!(read_response(&mut setup).await[0], MSG_CONNECT_OK);
    for q in [
        "type Log { required unique id: int, g: int, v: int, note: str }",
        "alter Log add index .g",
    ] {
        setup.write_all(&encode_query(q)).await.unwrap();
        assert_ack(&read_response(&mut setup).await);
    }
    drop(setup);

    const CLIENTS: i64 = 12;
    const MIN_ACKED_OPS: usize = 200;
    let ack_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut handles = Vec::new();
    for c in 0..CLIENTS {
        let ack_counter_c = Arc::clone(&ack_counter);
        handles.push(tokio::spawn(async move {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream.write_all(&encode_connect("testdb")).await.unwrap();
            assert_eq!(read_response(&mut stream).await[0], MSG_CONNECT_OK);
            let mut rows = ClientRows::new();
            let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ (c as u64);
            // Statements answered as expected, per op kind.
            let mut acked_ops = [0usize; 8];
            for step in 0u64.. {
                let op = next_crash_op(c, step, &mut rng, &rows);
                if stream.write_all(&encode_query(&op.query)).await.is_err() {
                    return (c, rows, Some(op), acked_ops);
                }
                let reply =
                    tokio::time::timeout(Duration::from_secs(10), read_message(&mut stream)).await;
                match reply {
                    Ok(Some(Message::ResultOk { .. })) if !op.expect_error => {
                        rows = op.after;
                        acked_ops[op.kind as usize] += 1;
                        ack_counter_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(Some(Message::ErrorWithClass {
                        class: ErrorClass::ConstraintViolation,
                        ..
                    })) if op.expect_error => acked_ops[op.kind as usize] += 1,
                    Ok(Some(Message::Error { message }))
                        if op.expect_error && message.contains("unique constraint") =>
                    {
                        acked_ops[op.kind as usize] += 1
                    }
                    Ok(Some(other)) => {
                        panic!(
                            "client {c} step {step}: unexpected reply {other:?} to {}",
                            op.query
                        )
                    }
                    Ok(None) | Err(_) => return (c, rows, Some(op), acked_ops),
                }
            }
            unreachable!()
        }));
    }

    // Let the clients build up acknowledged writes of every kind, then
    // SIGKILL the server in the middle of the burst.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while ack_counter.load(std::sync::atomic::Ordering::Relaxed) < MIN_ACKED_OPS
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    send_sigkill(&child);
    let status = wait_with_timeout(&mut child, Duration::from_secs(10));
    assert!(!status.success(), "kill -9 must terminate server");

    let mut clients = Vec::new();
    for h in handles {
        clients.push(h.await.unwrap());
    }
    let mut per_kind = [0usize; 8];
    for c in &clients {
        for (k, n) in c.3.iter().enumerate() {
            per_kind[k] += n;
        }
    }
    let total_acked: usize = per_kind.iter().sum();
    assert!(
        total_acked >= MIN_ACKED_OPS,
        "expected >= {MIN_ACKED_OPS} acked statements before SIGKILL, got {total_acked}"
    );
    // Every statement shape was acknowledged at least once, so the recovery
    // checks below cover multi-row inserts, updates and deletes, not only
    // single-row inserts.
    assert!(
        per_kind.iter().all(|&n| n > 0),
        "every op kind must be answered before SIGKILL: {per_kind:?}"
    );

    // Restart on the same data dir and read everything back.
    let (mut child2, port2) =
        spawn_server_bound_env(tmp.path(), &[], &[("POWDB_SYNC_MODE", "full")]);
    let mut verify = wait_for_bind(port2, Duration::from_secs(20)).await;
    verify.write_all(&encode_connect("testdb")).await.unwrap();
    assert_eq!(read_response(&mut verify).await[0], MSG_CONNECT_OK);
    let scanned = query_rows(&mut verify, "Log { .id, .g, .v, .note }").await;
    let mut recovered = ClientRows::new();
    for r in &scanned {
        let id: i64 = r[0].parse().unwrap();
        let row = (r[1].parse().unwrap(), r[2].parse().unwrap(), r[3].clone());
        assert!(
            recovered.insert(id, row).is_none(),
            "duplicate id {id} in a scan"
        );
    }

    // Exact per-client state: acknowledged, or acknowledged plus the whole
    // in-flight statement.
    for (c, acked, in_flight, _) in &clients {
        let lo = c * 1_000_000;
        let mine: ClientRows = recovered
            .range(lo..lo + 1_000_000)
            .map(|(id, row)| (*id, row.clone()))
            .collect();
        let with_in_flight = in_flight.as_ref().map(|op| &op.after);
        assert!(
            &mine == acked || Some(&mine) == with_in_flight,
            "client {c}: recovered rows match neither the acknowledged state nor the \
             acknowledged state plus the in-flight statement ({:?}); recovered {} rows, \
             acked {} rows; missing acked ids {:?}; unexpected ids {:?}",
            in_flight.as_ref().map(|op| &op.query),
            mine.len(),
            acked.len(),
            acked
                .keys()
                .filter(|id| !mine.contains_key(id))
                .take(10)
                .collect::<Vec<_>>(),
            mine.keys()
                .filter(|id| !acked.contains_key(id))
                .take(10)
                .collect::<Vec<_>>(),
        );
    }
    let owned = clients
        .iter()
        .map(|c| c.0 * 1_000_000..(c.0 + 1) * 1_000_000);
    let owned: Vec<_> = owned.collect();
    assert!(
        recovered
            .keys()
            .all(|id| owned.iter().any(|r| r.contains(id))),
        "a recovered row belongs to no client"
    );

    // Indexes agree with the heap: the non-unique `g` index per key, and the
    // unique `id` index for a sample of rows.
    let plan = query_rows(&mut verify, "explain count(Log filter .g = 3)").await;
    assert!(
        plan.iter().flatten().any(|line| line.contains("IndexScan")),
        "the g counts below must read the g index: {plan:?}"
    );
    for g in 0..7i64 {
        let want = recovered.values().filter(|row| row.0 == g).count();
        let got = query_rows(&mut verify, &format!("count(Log filter .g = {g})")).await;
        assert_eq!(
            got,
            vec![vec![want.to_string()]],
            "g index count for g = {g}"
        );
    }
    for id in recovered.keys().step_by(37) {
        let got = query_rows(&mut verify, &format!("Log filter .id = {id} {{ .v }}")).await;
        assert_eq!(
            got,
            vec![vec![recovered[id].1.to_string()]],
            "id index lookup {id}"
        );
    }
    drop(verify);
    send_sigkill(&child2);
    let _ = wait_with_timeout(&mut child2, Duration::from_secs(10));
}

/// Inline point-DML execution (direct and batched via `SyncSettler`) and its
/// blocking-pool fallbacks (materialized views, near-checkpoint WAL threshold)
/// must preserve exact row state, and crash recovery must rebuild it: once
/// from the WAL alone (inline writes, before any checkpoint), and once after
/// the forced checkpoint.
#[tokio::test]
async fn inline_point_dml_and_fallback_preserve_state_and_durability() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(RwLock::new(
        powdb_query::executor::Engine::new(tmp.path()).unwrap(),
    ));
    let (addr, _handle) = InprocServer::default().start(Arc::clone(&engine)).await;
    let addr_str = addr.to_string();

    let mut setup = connect_client(&addr_str).await;
    setup
        .write_all(&encode_query(
            "type Item { required unique id: int, score: int }",
        ))
        .await
        .unwrap();
    assert_ack(&read_response(&mut setup).await);

    // Direct inline insert, point update, and point delete (lone connection).
    setup
        .write_all(&encode_query("insert Item { id := 1, score := 10 }"))
        .await
        .unwrap();
    assert_eq!(read_response(&mut setup).await[0], MSG_RESULT_OK);
    setup
        .write_all(&encode_query("Item filter .id = 1 update { score := 25 }"))
        .await
        .unwrap();
    assert_eq!(read_response(&mut setup).await[0], MSG_RESULT_OK);
    setup
        .write_all(&encode_query("Item filter .id = 1 delete"))
        .await
        .unwrap();
    assert_eq!(read_response(&mut setup).await[0], MSG_RESULT_OK);

    // Concurrent mixed point inserts and unique-key updates across 8 clients
    // (exercises both direct inline and batched inline + `SyncSettler` paths).
    let mut tasks = Vec::new();
    for c in 0..8i64 {
        let addr_c = addr_str.clone();
        tasks.push(tokio::spawn(async move {
            let mut s = connect_client(&addr_c).await;
            for i in 0..10i64 {
                let id = 100 + c * 100 + i;
                s.write_all(&encode_query(&format!(
                    "insert Item {{ id := {id}, score := {i} }}"
                )))
                .await
                .unwrap();
                assert_eq!(read_response(&mut s).await[0], MSG_RESULT_OK);
                s.write_all(&encode_query(&format!(
                    "Item filter .id = {id} update {{ score := {} }}",
                    i + 1000
                )))
                .await
                .unwrap();
                assert_eq!(read_response(&mut s).await[0], MSG_RESULT_OK);
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }

    // Crash-recover a copy taken now. Nothing has checkpointed yet (the
    // threshold is the 64 MiB default), so recovery rebuilds every inline
    // write from its WAL records.
    {
        let image = crash_image(&engine, tmp.path());
        // 160 inline statements' records are still in the log.
        let wal_len = std::fs::metadata(image.path().join("wal.log"))
            .unwrap()
            .len();
        assert!(wal_len > 8 * 1024, "WAL holds only {wal_len} bytes");
        let mut recovered = powdb_query::executor::Engine::new(image.path()).unwrap();
        assert_eq!(scalar(&mut recovered, "count(Item)"), "Scalar(Int(80))");
        assert_eq!(
            scalar(&mut recovered, "count(Item filter .id = 1)"),
            "Scalar(Int(0))"
        );
        for c in 0..8i64 {
            for i in 0..10i64 {
                let id = 100 + c * 100 + i;
                let row = recovered
                    .execute_powql(&format!("Item filter .id = {id} {{ .score }}"))
                    .unwrap();
                assert!(
                    format!("{row:?}").contains(&format!("Int({})", i + 1000)),
                    "id {id}: {row:?}"
                );
            }
        }
    }

    // Add a materialized view so `can_inline_point_dml` returns false and
    // forces the blocking-pool fallback; verify writes and view refresh work.
    setup
        .write_all(&encode_query(
            "materialize HighItems as Item filter .score >= 1005",
        ))
        .await
        .unwrap();
    assert_ack(&read_response(&mut setup).await);
    setup
        .write_all(&encode_query("insert Item { id := 9999, score := 2000 }"))
        .await
        .unwrap();
    assert_eq!(read_response(&mut setup).await[0], MSG_RESULT_OK);

    // Force the near-checkpoint fallback as well.
    engine
        .write()
        .unwrap()
        .catalog_mut()
        .set_wal_checkpoint_bytes(1);
    setup
        .write_all(&encode_query(
            "Item filter .id = 9999 update { score := 2001 }",
        ))
        .await
        .unwrap();
    assert_eq!(read_response(&mut setup).await[0], MSG_RESULT_OK);

    setup.write_all(&encode_query("count(Item)")).await.unwrap();
    match read_response_message(&mut setup).await {
        Message::ResultScalar { value } => assert_eq!(value, "81"),
        other => panic!("expected 81 rows, got {other:?}"),
    }
    setup
        .write_all(&encode_query("Item filter .id = 9999 { .score }"))
        .await
        .unwrap();
    match read_response_message(&mut setup).await {
        Message::ResultRows { rows, .. } => assert_eq!(rows, vec![vec!["2001".to_string()]]),
        other => panic!("expected updated row 9999, got {other:?}"),
    }
    drop(setup);

    // Crash-recover a second copy, taken after the forced checkpoint and the
    // fallback-path writes.
    let image = crash_image(&engine, tmp.path());
    let mut recovered = powdb_query::executor::Engine::new(image.path()).unwrap();
    assert_eq!(scalar(&mut recovered, "count(Item)"), "Scalar(Int(81))");
    let row = recovered
        .execute_powql("Item filter .id = 9999 { .score }")
        .unwrap();
    assert!(format!("{row:?}").contains("Int(2001)"), "{row:?}");
}
