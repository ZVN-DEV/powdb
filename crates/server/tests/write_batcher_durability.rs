//! Multi-client write-batcher durability, coalescing, mixed-error isolation,
//! timeout cleanup, and real SIGKILL crash recovery tests.

mod common;

use std::collections::HashSet;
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
/// valid sibling writes, and every valid sibling survives reopen.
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
    }

    // Reopen from disk and confirm all 7 committed rows (seed + 6 valid) exist.
    let mut reopened = powdb_query::executor::Engine::new(tmp.path()).unwrap();
    let res = reopened.execute_powql("count(U)").unwrap();
    assert!(matches!(
        res,
        powdb_query::result::QueryResult::Scalar(powdb_storage::types::Value::Int(7))
    ));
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

/// Real process-level SIGKILL crash test under multi-client write coalescing:
/// 12 concurrent TCP clients issue autocommit inserts against a real
/// `powdb-server` in Full durability mode; SIGKILL lands mid-burst; on restart
/// EVERY acknowledged insert must survive and zero corrupt rows may appear.
#[cfg(unix)]
#[tokio::test]
async fn sigkill_under_concurrent_write_batching_preserves_every_ack() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, port) = spawn_server_bound_env(tmp.path(), &[], &[("POWDB_SYNC_MODE", "full")]);
    let mut setup = wait_for_bind(port, Duration::from_secs(20)).await;
    setup.write_all(&encode_connect("testdb")).await.unwrap();
    assert_eq!(read_response(&mut setup).await[0], MSG_CONNECT_OK);
    setup
        .write_all(&encode_query("type Log { required unique id: int }"))
        .await
        .unwrap();
    assert_ack(&read_response(&mut setup).await);
    drop(setup);

    const CLIENTS: usize = 12;
    const PER_CLIENT: i64 = 40;
    let ack_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut handles = Vec::new();
    for c in 0..CLIENTS {
        let ack_counter_c = Arc::clone(&ack_counter);
        handles.push(tokio::spawn(async move {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream.write_all(&encode_connect("testdb")).await.unwrap();
            assert_eq!(read_response(&mut stream).await[0], MSG_CONNECT_OK);
            let mut acked = Vec::new();
            for i in 0..PER_CLIENT {
                let id = (c as i64) * 1_000 + i;
                if stream
                    .write_all(&encode_query(&format!("insert Log {{ id := {id} }}")))
                    .await
                    .is_err()
                {
                    break;
                }
                match tokio::time::timeout(Duration::from_secs(10), read_message(&mut stream)).await
                {
                    Ok(Some(Message::ResultOk { affected: 1 })) => {
                        acked.push(id);
                        ack_counter_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(Some(other)) => panic!("unexpected reply before SIGKILL: {other:?}"),
                    Ok(None) | Err(_) => break,
                }
            }
            acked
        }));
    }

    // Wait until concurrent clients have built up acknowledged writes, then
    // SIGKILL the server right in the middle of the multi-client burst.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while ack_counter.load(std::sync::atomic::Ordering::Relaxed) < 60
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    send_sigkill(&child);
    let status = wait_with_timeout(&mut child, Duration::from_secs(10));
    assert!(!status.success(), "kill -9 must terminate server");

    let mut all_acked = HashSet::new();
    for h in handles {
        for id in h.await.unwrap() {
            assert!(all_acked.insert(id), "duplicate acked id {id}");
        }
    }
    assert!(
        all_acked.len() >= 60,
        "expected >= 60 acked inserts before SIGKILL, got {}",
        all_acked.len()
    );

    // Restart server on the same data dir and verify EVERY acknowledged write
    // survived WAL replay.
    let (mut child2, port2) =
        spawn_server_bound_env(tmp.path(), &[], &[("POWDB_SYNC_MODE", "full")]);
    let mut verify = wait_for_bind(port2, Duration::from_secs(20)).await;
    verify.write_all(&encode_connect("testdb")).await.unwrap();
    assert_eq!(read_response(&mut verify).await[0], MSG_CONNECT_OK);
    verify.write_all(&encode_query("Log")).await.unwrap();
    let recovered: HashSet<i64> = match read_response_message(&mut verify).await {
        Message::ResultRows { rows, .. } => rows
            .into_iter()
            .map(|r| r[0].parse::<i64>().unwrap())
            .collect(),
        other => panic!("expected ResultRows after restart, got {other:?}"),
    };
    drop(verify);
    send_sigkill(&child2);
    let _ = wait_with_timeout(&mut child2, Duration::from_secs(10));

    let missing: Vec<i64> = all_acked
        .iter()
        .copied()
        .filter(|id| !recovered.contains(id))
        .collect();
    assert!(
        missing.is_empty(),
        "acknowledged writes lost across SIGKILL: {missing:?} (acked={}, recovered={})",
        all_acked.len(),
        recovered.len()
    );
}

/// Inline point-DML execution (direct and batched via `SyncSettler`) and its
/// blocking-pool fallbacks (materialized views, near-checkpoint WAL threshold)
/// must preserve exact row state and crash-recovery durability across reopen.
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

    // Reopen from disk without a clean Engine drop to confirm WAL durability.
    let mut reopened = powdb_query::executor::Engine::new(tmp.path()).unwrap();
    let count = reopened.execute_powql("count(Item)").unwrap();
    assert!(matches!(
        count,
        powdb_query::result::QueryResult::Scalar(powdb_storage::types::Value::Int(81))
    ));
}
