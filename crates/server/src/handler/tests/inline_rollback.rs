//! A point DML statement that fails on the inline path must not run its
//! rollback (WAL truncate, sync and catalog reopen) on the async worker's task
//! queue: every unrelated connection on that worker stalled behind it, PING
//! p99 went from 0.7 ms to 34 ms on a 100,000-row table (PR #296 review F2).

use super::write_batcher::{offload_inline_blocking_section, INLINE_OFFLOADS};
use super::*;

fn inline_offloads() -> usize {
    INLINE_OFFLOADS.with(std::cell::Cell::get)
}

async fn run_wire_query(
    engine: &Arc<RwLock<Engine>>,
    tx_gate: &TxGate,
    metrics: &Arc<Metrics>,
    query: &str,
) -> Message {
    let mut tx_permit = None;
    let mut buffered = Vec::new();
    let mut pending = InFlightReadAhead::default();
    let mut reader = tokio::io::BufReader::new(tokio::io::empty());
    let (msg, ticket, _) = execute_wire_query(
        QueryContext {
            engine: Arc::clone(engine),
            engine_read_only: false,
            tx_gate: tx_gate.clone(),
            tx_permit: &mut tx_permit,
            principal: None,
            result_mode: WireResultMode::LegacyText,
            query_timeout: Duration::from_secs(5),
            tx_wait_timeout: Duration::from_secs(5),
            metrics,
            stream: FrameStream {
                reader: &mut reader,
                buffered: &mut buffered,
                pending: &mut pending,
            },
        },
        query.to_string(),
    )
    .await;
    if let Some((ticket, _metric)) = ticket {
        assert_eq!(settle_durability_ticket(ticket).await, None);
    }
    msg
}

/// The inline point-DML path routes a failed statement's rollback through the
/// offload hook, and only that: successful inline writes and reads never pay
/// for it. A current-thread runtime keeps the whole statement on this thread,
/// so the thread-local counter sees exactly this test's calls.
#[tokio::test]
async fn failed_inline_point_dml_offloads_its_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let engine = {
        let mut eng = Engine::new(dir.path()).unwrap();
        eng.execute_powql("type Item { required unique id: int, v: int }")
            .unwrap();
        eng.execute_powql("insert Item { id := 1, v := 1 }")
            .unwrap();
        Arc::new(RwLock::new(eng))
    };
    let tx_gate = crate::handler::new_tx_gate();
    let metrics = Arc::new(Metrics::new());

    let before = inline_offloads();
    let ok = run_wire_query(
        &engine,
        &tx_gate,
        &metrics,
        "insert Item { id := 2, v := 2 }",
    )
    .await;
    assert!(matches!(ok, Message::ResultOk { affected: 1 }), "{ok:?}");
    let ok = run_wire_query(
        &engine,
        &tx_gate,
        &metrics,
        "Item filter .id = 2 update { v := 3 }",
    )
    .await;
    assert!(matches!(ok, Message::ResultOk { affected: 1 }), "{ok:?}");
    assert_eq!(inline_offloads(), before, "success paths must not offload");

    // Unique violation: the statement transaction is open when it fails.
    let err = run_wire_query(
        &engine,
        &tx_gate,
        &metrics,
        "insert Item { id := 1, v := 9 }",
    )
    .await;
    assert!(
        matches!(err, Message::ErrorWithClass { .. } | Message::Error { .. }),
        "{err:?}"
    );
    assert_eq!(inline_offloads(), before + 1);

    // Divide by zero in a point update fails mid-statement.
    let err = run_wire_query(
        &engine,
        &tx_gate,
        &metrics,
        "Item filter .id = 2 update { v := .v / 0 }",
    )
    .await;
    assert!(
        matches!(err, Message::ErrorWithClass { .. } | Message::Error { .. }),
        "{err:?}"
    );
    assert_eq!(inline_offloads(), before + 2);

    // Both failures rolled back; both successes stand. (Checked on the engine:
    // the test's EOF reader reads as a client disconnect to a scan.)
    let count = engine
        .write()
        .unwrap()
        .execute_powql("count(Item)")
        .unwrap();
    assert_eq!(format!("{count:?}"), "Scalar(Int(2))");
    let v = engine
        .write()
        .unwrap()
        .execute_powql("Item filter .id = 2 { .v }")
        .unwrap();
    assert_eq!(format!("{v:?}").matches("Int(3)").count(), 1, "{v:?}");
}

/// The hook itself: on a multi-threaded runtime with ONE worker, a blocking
/// section that can only finish once another task on the same runtime has run
/// must complete. Run directly on the worker it would deadlock until the
/// timeout, because the task it waits for sits in that worker's own queue.
#[test]
fn offload_hook_keeps_other_tasks_running_on_a_single_worker() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let other_task_ran = rt.block_on(async {
        tokio::spawn(async {
            let handle = tokio::runtime::Handle::current();
            let mut ran = false;
            offload_inline_blocking_section(&mut || {
                let (tx, rx) = std::sync::mpsc::channel::<()>();
                // Spawned from the worker, so it lands in the worker's queue.
                handle.spawn(async move {
                    let _ = tx.send(());
                });
                ran = rx.recv_timeout(Duration::from_secs(5)).is_ok();
            });
            ran
        })
        .await
        .unwrap()
    });
    assert!(
        other_task_ran,
        "a task queued on the blocked worker never ran during the section"
    );
}

/// Before blocking a multi-threaded Tokio worker inside `fdatasync(2)`,
/// `WriteBatcher::flush_worker_lifo_slot` must evict any task sitting in that
/// worker's unstealable LIFO slot into the stealable local queue so a sibling
/// worker picks it up immediately even during a 200ms disk stall.
#[test]
fn flush_worker_lifo_slot_evicts_woken_task_for_sibling_worker() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let batcher = Arc::new(super::write_batcher::WriteBatcher::new());
        // Lazily spawn the flusher pool and let all flusher tasks park.
        batcher.flush_worker_lifo_slot();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let victim_wake = Arc::new(Notify::new());
        let victim_parked = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<Instant>();

        let vw = Arc::clone(&victim_wake);
        let vp = Arc::clone(&victim_parked);
        let victim_handle = tokio::spawn(async move {
            use std::future::Future;
            use std::task::Poll;
            let fut = vw.notified();
            tokio::pin!(fut);
            std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(()),
                Poll::Pending => {
                    vp.store(true, Ordering::Release);
                    Poll::Pending
                }
            })
            .await;
            let _ = done_tx.send(Instant::now());
        });

        while !victim_parked.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }

        let b = Arc::clone(&batcher);
        let vw2 = Arc::clone(&victim_wake);
        let blocker_start = tokio::spawn(async move {
            let t0 = Instant::now();
            // Waking `victim` from this worker places it into this worker's
            // unstealable LIFO slot.
            vw2.notify_one();
            // Evicting the LIFO slot moves `victim` into the stealable local
            // queue so the sibling worker can run it while we sleep 200ms.
            b.flush_worker_lifo_slot();
            std::thread::sleep(Duration::from_millis(200));
            t0
        })
        .await
        .unwrap();

        let victim_ran_at = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let lag = victim_ran_at.saturating_duration_since(blocker_start);
        assert!(
            lag < Duration::from_millis(100),
            "victim task waited {lag:?} behind a 200ms blocking sync (LIFO slot was not evicted)"
        );
        victim_handle.await.unwrap();
    });
}
