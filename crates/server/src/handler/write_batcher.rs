//! Concurrent autocommit write coalescing and wave-fair group commit.
//!
//! Under mixed multi-client load, letting every autocommit writer acquire
//! `TxGate::semaphore` individually causes FIFO reader/writer alternation:
//! readers fragment into single-connection slices behind interleaved writers,
//! and writers execute one lock handoff and one fsync cycle at a time.
//!
//! [`WriteBatcher`] funnels contended autocommit DML statements (`Insert`,
//! `Update`, `Delete`, `Upsert`) through at most ONE waiter on `TxGate` at a
//! time:
//!   1. All waiting readers run together as a full parallel wave.
//!   2. The single batch leader acquires `TxGate` once, acquires
//!      `engine.write()` once, drains up to [`MAX_WRITE_BATCH`] queued writes,
//!      and executes them under `Engine::run_with_deferred_durability`.
//!   3. `engine.write()` and the `TxGate` permit drop immediately so the next
//!      parallel reader wave starts at once while the batch's single shared
//!      `fdatasync` runs off-lock on the same blocking thread.
//!   4. No client in a coalesced batch is acknowledged until the covering
//!      `fdatasync` returns `Ok(())`. If the fsync fails, every `Ok` result in
//!      the batch is converted to `QueryError::CommitOutcomeUnknown`.
//!
//! Uncontended lone writers (including single-connection pipelining) bypass
//! the queue when `TxGate` is immediately free and pay zero batching delay.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use powdb_query::ast::{BinOp, Expr, Statement};
use powdb_query::cancel::{CancelReason, ExecCancel};
use powdb_query::executor::{Engine, WalDurabilityTicket};
use powdb_query::result::{QueryError, QueryResult};
use tokio::io::AsyncRead;
use tokio::sync::{oneshot, Notify, OwnedSemaphorePermit};

use crate::metrics::{Metrics, QueryOutcome};
use crate::protocol::{ErrorClass, Message};

use super::classify::{error_response, query_error_response};
use super::query::{DeferredQueryMetric, PendingDurability};
use super::transaction::TxGate;
use super::wire::{
    query_result_to_message, read_message_cancel_safe, ConnectionTermination, DecodedWireMessage,
    FrameReadError, FrameStream, WireResultMode,
};

/// Upper bound on autocommit DML statements coalesced into one write turn so a
/// flood of writes cannot starve waiting reader waves.
const MAX_WRITE_BATCH: usize = 64;

/// Maximum number of point-DML statements executed inline on the async worker
/// before falling back to the blocking pool. Matched to [`MAX_WRITE_BATCH`] so
/// bursty waves after transient disk stalls do not spill onto `spawn_blocking`
/// while holding `TxGate`.
const MAX_INLINE_WRITE_BATCH: usize = MAX_WRITE_BATCH;

const STATE_QUEUED: u8 = 0;
const STATE_CLAIMED: u8 = 1;
const STATE_ABANDONED: u8 = 2;

/// True when `stmt` is a pure DML write safe to coalesce across concurrent
/// autocommit connections.
pub(super) fn is_batchable_dml(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Insert(_)
            | Statement::UpdateQuery(_)
            | Statement::DeleteQuery(_)
            | Statement::Upsert(_)
    )
}

fn is_simple_inline_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Field(_) => true,
        Expr::UnaryOp(_, inner) => is_simple_inline_expr(inner),
        Expr::BinaryOp(lhs, _, rhs) => is_simple_inline_expr(lhs) && is_simple_inline_expr(rhs),
        _ => false,
    }
}

fn unique_eq_filter_column(filter: Option<&Expr>) -> Option<&str> {
    let Expr::BinaryOp(lhs, BinOp::Eq, rhs) = filter? else {
        return None;
    };
    match (lhs.as_ref(), rhs.as_ref()) {
        (Expr::Field(col), Expr::Literal(_)) | (Expr::Literal(_), Expr::Field(col)) => {
            Some(col.as_str())
        }
        _ => None,
    }
}

/// True when `stmt` is a bounded single-row DML operation that can safely run
/// inline on a Tokio worker under `run_with_deferred_durability`: no full scan,
/// no overflow I/O and no `fdatasync` on the success path.
///
/// A statement that FAILS after opening its statement transaction is rolled
/// back by truncating and syncing the WAL and reopening the catalog, which is
/// not bounded. Inline callers therefore run the statement under
/// [`offload_inline_blocking_section`], which moves that rollback off the
/// worker's task queue.
fn is_inline_point_dml(stmt: &Statement, eng: &Engine) -> bool {
    match stmt {
        Statement::Insert(ins) => {
            !ins.returning
                && ins.rows.len() == 1
                && !eng.catalog().table_has_overflow(&ins.target)
                && ins.rows[0]
                    .iter()
                    .all(|a| matches!(a.value, Expr::Literal(_)))
        }
        Statement::UpdateQuery(u) => {
            !u.returning
                && u.alias.is_none()
                && !eng.catalog().table_has_overflow(&u.source)
                && u.assignments
                    .iter()
                    .all(|a| is_simple_inline_expr(&a.value))
                && unique_eq_filter_column(u.filter.as_ref())
                    .is_some_and(|col| eng.catalog().is_index_unique(&u.source, col) == Some(true))
        }
        Statement::DeleteQuery(d) => {
            !d.returning
                && d.alias.is_none()
                && !eng.catalog().table_has_overflow(&d.source)
                && unique_eq_filter_column(d.filter.as_ref())
                    .is_some_and(|col| eng.catalog().is_index_unique(&d.source, col) == Some(true))
        }
        _ => false,
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only count of blocking sections this thread offloaded through
    /// [`offload_inline_blocking_section`].
    pub(super) static INLINE_OFFLOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`powdb_query::blocking`] hook for statements executed inline on a Tokio
/// worker. The executor routes long blocking sections (a failed statement's
/// rollback) through it, and on the multi-threaded runtime they run under
/// `block_in_place`, so the worker hands its queued tasks to another thread
/// instead of stalling unrelated connections behind the rollback. Anywhere
/// else (a current-thread runtime in tests, no runtime) it runs the section
/// directly.
pub(super) fn offload_inline_blocking_section(section: &mut dyn FnMut()) {
    use tokio::runtime::{Handle, RuntimeFlavor};
    #[cfg(test)]
    INLINE_OFFLOADS.with(|calls| calls.set(calls.get() + 1));
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(section);
        }
        _ => section(),
    }
}

type WriteOutcomes = Vec<(
    oneshot::Sender<BatchWriteOutcome>,
    Result<QueryResult, QueryError>,
)>;

struct SyncBatch {
    outcomes: WriteOutcomes,
    ticket: Option<WalDurabilityTicket>,
}

struct SyncSettler {
    tx: Option<mpsc::Sender<SyncBatch>>,
    handle: Option<JoinHandle<()>>,
}

fn settle_sync_batch_list(pending: &mut Vec<SyncBatch>) {
    // Settle tickets in reverse order: WAL generations on the same engine are
    // cumulative, so the newest ticket performs ONE covering `fdatasync` and
    // earlier tickets on the same WAL return immediately via the lock-free
    // `synced_gen >= gen` fast path. Distinct engines (if any) each settle
    // their own newest ticket safely.
    let mut failed = vec![false; pending.len()];
    for idx in (0..pending.len()).rev() {
        if let Some(ticket) = pending[idx].ticket.take() {
            if ticket.wait().is_err() {
                failed[idx] = true;
            }
        }
    }
    for (idx, batch) in pending.drain(..).enumerate() {
        let sync_failed = failed[idx];
        for (reply_tx, res) in batch.outcomes {
            let final_res = if sync_failed && res.is_ok() {
                Err(QueryError::CommitOutcomeUnknown)
            } else {
                res
            };
            let _ = reply_tx.send(BatchWriteOutcome::Settled(final_res));
        }
    }
}

fn spawn_sync_settler(
    sync_in_flight: Arc<AtomicBool>,
    slot_free: Arc<Notify>,
) -> std::io::Result<SyncSettler> {
    let (tx, rx) = mpsc::channel::<SyncBatch>();
    let handle = std::thread::Builder::new()
        .name("powdb-wal-sync".into())
        .spawn(move || {
            let mut pending: Vec<SyncBatch> = Vec::with_capacity(4);
            while let Ok(first) = rx.recv() {
                pending.clear();
                pending.push(first);
                while let Ok(more) = rx.try_recv() {
                    pending.push(more);
                }
                settle_sync_batch_list(&mut pending);

                // Clear `sync_in_flight` AFTER `fdatasync` completes so the
                // next write wave's WAL `write(2)` never contends on the
                // kernel inode lock (`i_rwsem`/`vnode_lock`) while holding
                // `TxGate` and `engine.write()`.
                sync_in_flight.store(false, Ordering::Release);
                slot_free.notify_one();
            }
        })?;
    Ok(SyncSettler {
        tx: Some(tx),
        handle: Some(handle),
    })
}

/// RAII guard marking `WriteBatcher` as actively acquiring or holding `TxGate`.
/// While set, inline unique-index readers wait on `reader_wave_ready` instead
/// of pre-allocating semaphore permits while queued on Tokio workers, so the
/// next write wave drains at most the readers actively executing on CPU cores.
struct GateBusyGuard<'a> {
    batcher: &'a WriteBatcher,
}

impl<'a> GateBusyGuard<'a> {
    fn enter(batcher: &'a WriteBatcher) -> Self {
        batcher.gate_busy.store(true, Ordering::Release);
        Self { batcher }
    }
}

impl Drop for GateBusyGuard<'_> {
    fn drop(&mut self) {
        self.batcher.gate_busy.store(false, Ordering::Release);
        self.batcher.reader_wave_ready.notify_waiters();
    }
}

struct WriteJob {
    engine: Arc<RwLock<Engine>>,
    stmt: Statement,
    cancel: Arc<ExecCancel>,
    state: Arc<AtomicU8>,
    defer_single_ticket: bool,
    reply_tx: oneshot::Sender<BatchWriteOutcome>,
}

enum BatchWriteOutcome {
    /// Executed alone (`batch.len() == 1`); the caller owns the durability
    /// ticket and settles it at pipeline batch end.
    Deferred(Result<QueryResult, QueryError>, Option<WalDurabilityTicket>),
    /// Executed in a multi-client batch (`batch.len() > 1`); the covering
    /// shared `fdatasync` has already settled before this reply was sent.
    Settled(Result<QueryResult, QueryError>),
}

struct BatcherState {
    queue: VecDeque<WriteJob>,
    worker_running: bool,
}

/// True when the current Tokio runtime has at least two worker threads so the
/// write-batch worker can execute `fdatasync` directly on its own thread
/// without starving other connections (which continue running on the remaining
/// workers via work stealing) and without paying OS scheduler wakeup delays on
/// a separate `powdb-wal-sync` thread.
#[inline]
fn can_block_worker_for_sync() -> bool {
    use tokio::runtime::{Handle, RuntimeFlavor};
    Handle::try_current().is_ok_and(|handle| {
        handle.runtime_flavor() == RuntimeFlavor::MultiThread && handle.metrics().num_workers() >= 2
    })
}

/// RAII guard marking a WAL `fdatasync` as in flight on this worker so no
/// concurrent write wave can issue `write(2)` against `wal.log` while the
/// kernel inode lock is held by `fdatasync(2)`. Clearing on drop guarantees
/// `sync_in_flight` cannot stay wedged even if an unwind occurs.
struct SyncInFlightGuard<'a> {
    sync_in_flight: &'a AtomicBool,
    sync_slot_free: &'a Notify,
}

impl<'a> SyncInFlightGuard<'a> {
    #[inline]
    fn enter(batcher: &'a WriteBatcher) -> Self {
        batcher.sync_in_flight.store(true, Ordering::Release);
        Self {
            sync_in_flight: &batcher.sync_in_flight,
            sync_slot_free: &batcher.sync_slot_free,
        }
    }
}

impl Drop for SyncInFlightGuard<'_> {
    fn drop(&mut self) {
        self.sync_in_flight.store(false, Ordering::Release);
        self.sync_slot_free.notify_one();
    }
}

struct LifoFlusherSlot {
    notify: Arc<Notify>,
    parked: Arc<AtomicBool>,
}

const LIFO_FLUSHER_COUNT: usize = 4;

/// Shared per-`TxGate` coalescer for contended autocommit DML writes.
pub(super) struct WriteBatcher {
    state: Mutex<BatcherState>,
    active: AtomicBool,
    abandon_notify: Notify,
    sync_settler: Mutex<Option<SyncSettler>>,
    sync_in_flight: Arc<AtomicBool>,
    sync_slot_free: Arc<Notify>,
    gate_busy: AtomicBool,
    reader_wave_ready: Notify,
    /// Small pool of inert parked tasks used to evict any real connection task
    /// out of the current Tokio worker's unstealable LIFO slot into its
    /// stealable local queue immediately before blocking in `fdatasync(2)`.
    lifo_flushers: OnceLock<[LifoFlusherSlot; LIFO_FLUSHER_COUNT]>,
    lifo_handles: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    lifo_cursor: AtomicUsize,
}

impl Drop for WriteBatcher {
    fn drop(&mut self) {
        if let Ok(mut handles) = self.lifo_handles.lock() {
            for handle in handles.drain(..) {
                handle.abort();
            }
        }
        if let Ok(mut slot) = self.sync_settler.lock() {
            if let Some(mut settler) = slot.take() {
                drop(settler.tx.take());
                if let Some(handle) = settler.handle.take() {
                    let _ = handle.join();
                }
            }
        }
    }
}

impl WriteBatcher {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(BatcherState {
                queue: VecDeque::new(),
                worker_running: false,
            }),
            active: AtomicBool::new(false),
            abandon_notify: Notify::new(),
            sync_settler: Mutex::new(None),
            sync_in_flight: Arc::new(AtomicBool::new(false)),
            sync_slot_free: Arc::new(Notify::new()),
            gate_busy: AtomicBool::new(false),
            reader_wave_ready: Notify::new(),
            lifo_flushers: OnceLock::new(),
            lifo_handles: Mutex::new(Vec::new()),
            lifo_cursor: AtomicUsize::new(0),
        }
    }

    /// Evict whichever task currently occupies this Tokio worker's unstealable
    /// LIFO slot into the worker's stealable local FIFO queue by waking a
    /// guaranteed-parked inert flusher task on the current worker.
    pub(super) fn flush_worker_lifo_slot(&self) {
        let slots = self.lifo_flushers.get_or_init(|| {
            let mut handles = self.lifo_handles.lock().unwrap_or_else(|e| e.into_inner());
            std::array::from_fn(|_| {
                let notify = Arc::new(Notify::new());
                let parked = Arc::new(AtomicBool::new(false));
                let n = Arc::clone(&notify);
                let p = Arc::clone(&parked);
                let h = tokio::spawn(async move {
                    use std::future::Future;
                    use std::task::Poll;
                    loop {
                        let fut = n.notified();
                        tokio::pin!(fut);
                        std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
                            Poll::Ready(()) => {
                                p.store(false, Ordering::Relaxed);
                                Poll::Ready(())
                            }
                            Poll::Pending => {
                                p.store(true, Ordering::Release);
                                Poll::Pending
                            }
                        })
                        .await;
                    }
                });
                handles.push(h);
                LifoFlusherSlot { notify, parked }
            })
        });
        let start = self.lifo_cursor.fetch_add(1, Ordering::Relaxed);
        for offset in 0..LIFO_FLUSHER_COUNT {
            let slot = &slots[(start + offset) % LIFO_FLUSHER_COUNT];
            if slot.parked.swap(false, Ordering::AcqRel) {
                slot.notify.notify_one();
                return;
            }
        }
        slots[start % LIFO_FLUSHER_COUNT].notify.notify_one();
    }

    #[inline]
    pub(super) fn is_gate_busy(&self) -> bool {
        self.gate_busy.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn reader_wave_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.reader_wave_ready.notified()
    }

    fn submit_sync_batch(&self, outcomes: WriteOutcomes, ticket: Option<WalDurabilityTicket>) {
        if ticket.is_none() {
            for (reply_tx, res) in outcomes {
                let _ = reply_tx.send(BatchWriteOutcome::Settled(res));
            }
            return;
        }
        let batch = SyncBatch { outcomes, ticket };
        let tx = {
            let mut slot = self.sync_settler.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                match spawn_sync_settler(
                    Arc::clone(&self.sync_in_flight),
                    Arc::clone(&self.sync_slot_free),
                ) {
                    Ok(settler) => *slot = Some(settler),
                    Err(_) => {
                        drop(slot);
                        let in_flight = Arc::clone(&self.sync_in_flight);
                        let slot_free = Arc::clone(&self.sync_slot_free);
                        in_flight.store(true, Ordering::Release);
                        tokio::task::spawn_blocking(move || {
                            let mut one = vec![batch];
                            settle_sync_batch_list(&mut one);
                            in_flight.store(false, Ordering::Release);
                            slot_free.notify_one();
                        });
                        return;
                    }
                }
            }
            slot.as_ref().and_then(|s| s.tx.clone())
        };
        self.sync_in_flight.store(true, Ordering::Release);
        if let Some(tx) = tx {
            if let Err(mpsc::SendError(returned)) = tx.send(batch) {
                let in_flight = Arc::clone(&self.sync_in_flight);
                let slot_free = Arc::clone(&self.sync_slot_free);
                tokio::task::spawn_blocking(move || {
                    let mut one = vec![returned];
                    settle_sync_batch_list(&mut one);
                    in_flight.store(false, Ordering::Release);
                    slot_free.notify_one();
                });
            }
        } else {
            let in_flight = Arc::clone(&self.sync_in_flight);
            let slot_free = Arc::clone(&self.sync_slot_free);
            tokio::task::spawn_blocking(move || {
                let mut one = vec![batch];
                settle_sync_batch_list(&mut one);
                in_flight.store(false, Ordering::Release);
                slot_free.notify_one();
            });
        }
    }

    /// Cheap lock-free check used by the uncontended direct fast path so new
    /// writes do not jump ahead of an active batch queue or an in-flight WAL
    /// `fdatasync`.
    #[inline]
    pub(super) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire) || self.sync_in_flight.load(Ordering::Acquire)
    }

    /// Execute an uncontended non-pipelined point DML inline on the Tokio
    /// worker when `engine.try_write()` succeeds and offload its covering
    /// `fdatasync` to the shared [`SyncSettler`] thread.
    ///
    /// Returns `Err((stmt, permit))` if the statement or engine state requires
    /// the blocking pool fallback.
    #[allow(clippy::too_many_arguments, clippy::result_large_err)]
    pub(super) async fn try_execute_direct_inline<R>(
        &self,
        engine: &Arc<RwLock<Engine>>,
        stmt: Statement,
        permit: OwnedSemaphorePermit,
        result_mode: WireResultMode,
        query_timeout: Duration,
        query_deadline: Instant,
        metrics: &Arc<Metrics>,
        start: Instant,
        stream: FrameStream<'_, R>,
    ) -> Result<
        (
            Message,
            Option<PendingDurability>,
            Option<ConnectionTermination>,
        ),
        (Statement, OwnedSemaphorePermit),
    >
    where
        R: AsyncRead + Unpin,
    {
        let timeout_ms = query_timeout.as_millis().min(u128::from(u64::MAX)) as u64;
        if Instant::now() >= query_deadline {
            drop(permit);
            metrics.record_query(start.elapsed(), QueryOutcome::Timeout);
            return Ok((
                query_error_response(&QueryError::Timeout { timeout_ms }),
                None,
                None,
            ));
        }

        let _in_flight = metrics.in_flight_guard();
        let cancel = Arc::new(ExecCancel::with_deadline(query_deadline, timeout_ms));
        let (res, ticket) = {
            let mut eng = match engine.try_write() {
                Ok(eng) => eng,
                Err(std::sync::TryLockError::WouldBlock) => return Err((stmt, permit)),
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    drop(permit);
                    metrics.record_query(start.elapsed(), QueryOutcome::Error);
                    return Ok((
                        query_error_response(&QueryError::EnginePoisoned),
                        None,
                        None,
                    ));
                }
            };

            if !eng.can_inline_point_dml() || !is_inline_point_dml(&stmt, &eng) {
                drop(eng);
                return Err((stmt, permit));
            }

            eng.run_with_deferred_durability(|eng| {
                let _cancel_guard = powdb_query::cancel::install(Arc::clone(&cancel));
                let _blocking_guard =
                    powdb_query::blocking::install(offload_inline_blocking_section);
                eng.execute_statement(stmt)
            })
        };

        let (res, exceeded_timeout, termination) = match ticket {
            None => {
                drop(permit);
                (res, false, None)
            }
            Some(ticket) if can_block_worker_for_sync() => {
                // Mark `sync_in_flight` BEFORE dropping `permit` so any
                // arriving writer waits for `fdatasync` instead of colliding on
                // the WAL inode lock. Evict any task woken by `drop(permit)`
                // out of this worker's LIFO slot so sibling workers can steal
                // it immediately while we run `fdatasync(2)` directly here.
                let _sync_guard = SyncInFlightGuard::enter(self);
                drop(permit);
                self.flush_worker_lifo_slot();
                let sync_failed = ticket.wait().is_err();
                drop(_sync_guard);
                let settled = if sync_failed && res.is_ok() {
                    Err(QueryError::CommitOutcomeUnknown)
                } else {
                    res
                };
                let exceeded_timeout = Instant::now() >= query_deadline;
                (settled, exceeded_timeout, None)
            }
            Some(ticket) => {
                let (reply_tx, mut reply_rx) = oneshot::channel();
                // Mark `sync_in_flight` BEFORE dropping `permit` so the next
                // writer waits for `fdatasync` instead of colliding on the
                // WAL inode lock.
                self.submit_sync_batch(vec![(reply_tx, res)], Some(ticket));
                drop(permit);

                let deadline_sleep =
                    tokio::time::sleep_until(tokio::time::Instant::from_std(query_deadline));
                tokio::pin!(deadline_sleep);
                let mut exceeded_timeout = false;
                let mut termination = None;
                let mut read_ahead_over_budget = false;

                let outcome = loop {
                    tokio::select! {
                        biased;
                        r = &mut reply_rx => break r,
                        _ = &mut deadline_sleep => {
                            exceeded_timeout = true;
                            cancel.cancel(CancelReason::Timeout);
                            break reply_rx.await;
                        }
                        read = read_message_cancel_safe(
                            stream.reader,
                            stream.buffered,
                            stream.pending.remaining_bytes(),
                        ), if stream.pending.has_room() && !read_ahead_over_budget => {
                            match read {
                                Ok(Some(DecodedWireMessage { message: Message::Disconnect, .. }))
                                | Ok(None) => {
                                    termination = Some(ConnectionTermination::Closed);
                                    cancel.cancel(CancelReason::Disconnect);
                                    break reply_rx.await;
                                }
                                Ok(Some(frame)) => {
                                    stream.pending.push_back(frame);
                                }
                                Err(FrameReadError::OverBudget { .. }) => {
                                    read_ahead_over_budget = true;
                                }
                                Err(_) => {
                                    termination = Some(ConnectionTermination::ReadError);
                                    cancel.cancel(CancelReason::Disconnect);
                                    break reply_rx.await;
                                }
                            }
                        }
                    }
                };
                let settled = match outcome {
                    Ok(BatchWriteOutcome::Settled(r)) => r,
                    Ok(BatchWriteOutcome::Deferred(r, _)) => r,
                    Err(_) => Err(QueryError::Execution("query execution error".to_string())),
                };
                (settled, exceeded_timeout, termination)
            }
        };

        let (message, query_outcome) = match res {
            Ok(qr) => match query_result_to_message(qr, result_mode) {
                Ok(msg) => (msg, QueryOutcome::Ok),
                Err(e) => (
                    error_response(e.to_string(), ErrorClass::LimitExceeded),
                    QueryOutcome::Error,
                ),
            },
            Err(e) => {
                let o = if matches!(e, QueryError::MemoryLimitExceeded { .. }) {
                    QueryOutcome::MemoryLimit
                } else if matches!(e, QueryError::Timeout { .. }) {
                    QueryOutcome::Timeout
                } else {
                    QueryOutcome::Error
                };
                (query_error_response(&e), o)
            }
        };
        if exceeded_timeout {
            metrics.record_query(start.elapsed(), QueryOutcome::Timeout);
        } else {
            metrics.record_query(start.elapsed(), query_outcome);
        }
        Ok((message, None, termination))
    }

    fn enqueue(self: &Arc<Self>, tx_gate: &TxGate, job: WriteJob) {
        let should_spawn = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.queue.push_back(job);
            self.active.store(true, Ordering::Release);
            if guard.worker_running {
                false
            } else {
                guard.worker_running = true;
                true
            }
        };
        if should_spawn {
            let batcher = Arc::clone(self);
            let gate = tx_gate.clone();
            tokio::spawn(async move {
                run_write_batch_loop(gate, batcher).await;
            });
        }
    }

    fn fail_all_queued(&self) {
        let drained: Vec<WriteJob> = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.worker_running = false;
            self.active.store(false, Ordering::Release);
            guard.queue.drain(..).collect()
        };
        for job in drained {
            if job
                .state
                .compare_exchange(
                    STATE_QUEUED,
                    STATE_CLAIMED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                let _ = job
                    .reply_tx
                    .send(BatchWriteOutcome::Settled(Err(QueryError::Execution(
                        "query execution error".to_string(),
                    ))));
            }
        }
    }

    /// Submit one contended autocommit DML statement to the shared batcher,
    /// honoring `tx_wait_timeout`, `query_deadline`, disconnect cancellation,
    /// and in-flight read-ahead identically to `run_blocking_query`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_batched<R>(
        self: &Arc<Self>,
        engine: Arc<RwLock<Engine>>,
        tx_gate: &TxGate,
        stmt: Statement,
        defer_single_ticket: bool,
        result_mode: WireResultMode,
        query_timeout: Duration,
        query_deadline: Instant,
        tx_wait_timeout: Duration,
        metrics: &Arc<Metrics>,
        stream: FrameStream<'_, R>,
    ) -> (
        Message,
        Option<PendingDurability>,
        Option<ConnectionTermination>,
    )
    where
        R: AsyncRead + Unpin,
    {
        let start = Instant::now();
        let timeout_ms = query_timeout.as_millis().min(u128::from(u64::MAX)) as u64;
        let cancel = Arc::new(ExecCancel::with_deadline(query_deadline, timeout_ms));
        let job_state = Arc::new(AtomicU8::new(STATE_QUEUED));
        let (reply_tx, mut reply_rx) = oneshot::channel();

        self.enqueue(
            tx_gate,
            WriteJob {
                engine,
                stmt,
                cancel: Arc::clone(&cancel),
                state: Arc::clone(&job_state),
                defer_single_ticket,
                reply_tx,
            },
        );

        let _in_flight = metrics.in_flight_guard();
        // Share a single timer wheel registration between `tx_wait_timeout` and
        // `query_deadline` (halving Tokio timer lock churn under high concurrency).
        // If `tx_wait_deadline < query_deadline`, the timer starts at
        // `tx_wait_deadline`; if the job was already claimed when it fires, we
        // reset the same timer to `query_deadline`.
        let tx_wait_deadline = start + tx_wait_timeout;
        let mut tx_wait_armed = tx_wait_deadline < query_deadline;
        let first_deadline = if tx_wait_armed {
            tx_wait_deadline
        } else {
            query_deadline
        };
        let deadline_sleep =
            tokio::time::sleep_until(tokio::time::Instant::from_std(first_deadline));
        tokio::pin!(deadline_sleep);

        let mut exceeded_timeout = false;
        let mut termination = None;
        let mut read_ahead_over_budget = false;

        let outcome = loop {
            tokio::select! {
                biased;
                res = &mut reply_rx => break res,
                _ = &mut deadline_sleep => {
                    if tx_wait_armed {
                        tx_wait_armed = false;
                        if job_state
                            .compare_exchange(
                                STATE_QUEUED,
                                STATE_ABANDONED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            self.abandon_notify.notify_waiters();
                            metrics.inc_tx_gate_timeout();
                            return (
                                error_response(
                                    format!(
                                        "transaction gate timeout after {}ms waiting for concurrent transaction to complete",
                                        tx_wait_timeout.as_millis()
                                    ),
                                    ErrorClass::Timeout,
                                ),
                                None,
                                None,
                            );
                        }
                        // Already claimed and executing; re-arm for query_deadline.
                        deadline_sleep
                            .as_mut()
                            .reset(tokio::time::Instant::from_std(query_deadline));
                        continue;
                    }
                    exceeded_timeout = true;
                    if job_state
                        .compare_exchange(
                            STATE_QUEUED,
                            STATE_ABANDONED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        self.abandon_notify.notify_waiters();
                        metrics.record_query(start.elapsed(), QueryOutcome::Timeout);
                        return (
                            query_error_response(&QueryError::Timeout { timeout_ms }),
                            None,
                            None,
                        );
                    }
                    cancel.cancel(CancelReason::Timeout);
                    break reply_rx.await;
                }
                read = read_message_cancel_safe(
                    stream.reader,
                    stream.buffered,
                    stream.pending.remaining_bytes(),
                ), if stream.pending.has_room() && !read_ahead_over_budget => {
                    match read {
                        Ok(Some(DecodedWireMessage { message: Message::Disconnect, .. }))
                        | Ok(None) => {
                            termination = Some(ConnectionTermination::Closed);
                            if job_state
                                .compare_exchange(
                                    STATE_QUEUED,
                                    STATE_ABANDONED,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                )
                                .is_ok()
                            {
                                self.abandon_notify.notify_waiters();
                                metrics.record_query(start.elapsed(), QueryOutcome::Error);
                                return (
                                    query_error_response(&QueryError::Cancelled),
                                    None,
                                    termination,
                                );
                            }
                            cancel.cancel(CancelReason::Disconnect);
                            break reply_rx.await;
                        }
                        Ok(Some(frame)) => {
                            stream.pending.push_back(frame);
                        }
                        Err(FrameReadError::OverBudget { .. }) => {
                            read_ahead_over_budget = true;
                        }
                        Err(_) => {
                            termination = Some(ConnectionTermination::ReadError);
                            if job_state
                                .compare_exchange(
                                    STATE_QUEUED,
                                    STATE_ABANDONED,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                )
                                .is_ok()
                            {
                                self.abandon_notify.notify_waiters();
                                metrics.record_query(start.elapsed(), QueryOutcome::Error);
                                return (
                                    query_error_response(&QueryError::Cancelled),
                                    None,
                                    termination,
                                );
                            }
                            cancel.cancel(CancelReason::Disconnect);
                            break reply_rx.await;
                        }
                    }
                }
            }
        };

        let (result, ticket) = match outcome {
            Ok(BatchWriteOutcome::Deferred(res, ticket)) => (res, ticket),
            Ok(BatchWriteOutcome::Settled(res)) => (res, None),
            Err(_) => (
                Err(QueryError::Execution("query execution error".to_string())),
                None,
            ),
        };

        let (message, query_outcome) = match result {
            Ok(qr) => match query_result_to_message(qr, result_mode) {
                Ok(msg) => (msg, QueryOutcome::Ok),
                Err(e) => (
                    error_response(e.to_string(), ErrorClass::LimitExceeded),
                    QueryOutcome::Error,
                ),
            },
            Err(e) => {
                if matches!(e, QueryError::Timeout { .. }) {
                    exceeded_timeout = true;
                }
                let o = if matches!(e, QueryError::MemoryLimitExceeded { .. }) {
                    QueryOutcome::MemoryLimit
                } else if matches!(e, QueryError::Timeout { .. }) {
                    QueryOutcome::Timeout
                } else {
                    QueryOutcome::Error
                };
                (query_error_response(&e), o)
            }
        };

        match ticket {
            Some(ticket) => (
                message,
                Some((
                    ticket,
                    DeferredQueryMetric {
                        start,
                        outcome: query_outcome,
                        exceeded_timeout,
                    },
                )),
                termination,
            ),
            None => {
                if exceeded_timeout {
                    metrics.record_query(start.elapsed(), QueryOutcome::Timeout);
                } else {
                    metrics.record_query(start.elapsed(), query_outcome);
                }
                (message, None, termination)
            }
        }
    }
}

async fn run_write_batch_loop(tx_gate: TxGate, batcher: Arc<WriteBatcher>) {
    loop {
        {
            let mut guard = batcher.state.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(front) = guard.queue.front() {
                if front.state.load(Ordering::Acquire) == STATE_ABANDONED {
                    guard.queue.pop_front();
                } else {
                    break;
                }
            }
            if guard.queue.is_empty() {
                guard.worker_running = false;
                batcher.active.store(false, Ordering::Release);
                return;
            }
        }

        // Wait for any in-flight `fdatasync` on `SyncSettler` to finish BEFORE
        // acquiring `TxGate`. This keeps readers completely unblocked during
        // disk sync, lets arriving writes coalesce into one wave, and ensures
        // the next wave's WAL `write(2)` never blocks on the kernel inode lock
        // (`i_rwsem`/`vnode_lock`) while holding `TxGate` and `engine.write()`.
        while batcher.sync_in_flight.load(Ordering::Acquire) {
            let slot_notified = batcher.sync_slot_free.notified();
            tokio::pin!(slot_notified);
            slot_notified.as_mut().enable();
            if !batcher.sync_in_flight.load(Ordering::Acquire) {
                break;
            }
            let abandon_notified = batcher.abandon_notify.notified();
            tokio::pin!(abandon_notified);
            abandon_notified.as_mut().enable();

            {
                let mut guard = batcher.state.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .queue
                    .retain(|j| j.state.load(Ordering::Acquire) != STATE_ABANDONED);
                if guard.queue.is_empty() {
                    guard.worker_running = false;
                    batcher.active.store(false, Ordering::Release);
                    return;
                }
            }

            tokio::select! {
                biased;
                _ = &mut slot_notified => {}
                _ = &mut abandon_notified => continue,
            }
        }

        let gate_guard = GateBusyGuard::enter(&batcher);
        let permit = match tx_gate.try_acquire_many_owned(tx_gate.permit_count()) {
            Ok(p) => p,
            Err(_) => {
                let acquire_fut = tx_gate.clone().acquire_many_owned(tx_gate.permit_count());
                tokio::pin!(acquire_fut);
                loop {
                    let notified = batcher.abandon_notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();

                    {
                        let mut guard = batcher.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard
                            .queue
                            .retain(|j| j.state.load(Ordering::Acquire) != STATE_ABANDONED);
                        if guard.queue.is_empty() {
                            guard.worker_running = false;
                            batcher.active.store(false, Ordering::Release);
                            return;
                        }
                    }

                    tokio::select! {
                        biased;
                        res = &mut acquire_fut => match res {
                            Ok(p) => break p,
                            Err(_) => {
                                batcher.fail_all_queued();
                                return;
                            }
                        },
                        _ = &mut notified => continue,
                    }
                }
            }
        };

        // Drain up to MAX_WRITE_BATCH live jobs targeting the same engine.
        let mut batch: Vec<WriteJob> = Vec::with_capacity(8);
        {
            let mut guard = batcher.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut first_engine: Option<Arc<RwLock<Engine>>> = None;
            while batch.len() < MAX_WRITE_BATCH {
                let Some(front) = guard.queue.front() else {
                    break;
                };
                if let Some(ref eng) = first_engine {
                    if !Arc::ptr_eq(&front.engine, eng) {
                        break;
                    }
                }
                let job = guard.queue.pop_front().expect("checked front");
                if job
                    .state
                    .compare_exchange(
                        STATE_QUEUED,
                        STATE_CLAIMED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    continue;
                }
                if first_engine.is_none() {
                    first_engine = Some(Arc::clone(&job.engine));
                }
                batch.push(job);
            }
        }

        if batch.is_empty() {
            drop(permit);
            drop(gate_guard);
            continue;
        }

        // Fast path: when every statement in the batch is a bounded single-row
        // point DML and `engine.try_write()` succeeds without blocking, execute
        // inline on the Tokio worker under `run_with_deferred_durability`, hand
        // the durability ticket to `SyncSettler` (marking `sync_in_flight`
        // before waking readers), and immediately release `TxGate` so readers
        // proceed in parallel with `fdatasync`.
        let defer_single_ticket = batch.len() == 1 && batch[0].defer_single_ticket;
        if !defer_single_ticket && batch.len() <= MAX_INLINE_WRITE_BATCH {
            let engine = Arc::clone(&batch[0].engine);
            match engine.try_write() {
                Ok(mut eng)
                    if eng.can_inline_point_dml()
                        && batch.iter().all(|j| is_inline_point_dml(&j.stmt, &eng)) =>
                {
                    let batch_len = batch.len();
                    let (outcomes, ticket) = eng.run_with_deferred_durability(|eng| {
                        let _blocking_guard =
                            powdb_query::blocking::install(offload_inline_blocking_section);
                        let mut out = Vec::with_capacity(batch_len);
                        for job in batch {
                            let _cancel_guard = powdb_query::cancel::install(job.cancel);
                            let res = eng.execute_statement(job.stmt);
                            out.push((job.reply_tx, res));
                        }
                        out
                    });
                    drop(eng);
                    match ticket {
                        None => {
                            drop(permit);
                            drop(gate_guard);
                            for (reply_tx, res) in outcomes {
                                let _ = reply_tx.send(BatchWriteOutcome::Settled(res));
                            }
                        }
                        Some(ticket) if can_block_worker_for_sync() => {
                            // Release `TxGate` and wake waiting readers BEFORE
                            // `fdatasync(2)` so readers run in parallel on the
                            // remaining Tokio workers. Evict the last woken
                            // reader out of this worker's LIFO slot before
                            // blocking so no reader stalls behind the sync.
                            let _sync_guard = SyncInFlightGuard::enter(&batcher);
                            drop(permit);
                            drop(gate_guard);
                            batcher.flush_worker_lifo_slot();

                            let sync_failed = ticket.wait().is_err();
                            for (reply_tx, res) in outcomes {
                                let final_res = if sync_failed && res.is_ok() {
                                    Err(QueryError::CommitOutcomeUnknown)
                                } else {
                                    res
                                };
                                let _ = reply_tx.send(BatchWriteOutcome::Settled(final_res));
                            }
                            // Evict the last woken writer out of this worker's
                            // LIFO slot so sibling workers can flush its TCP
                            // ack immediately if this loop enters another wave.
                            batcher.flush_worker_lifo_slot();
                            drop(_sync_guard);
                        }
                        Some(ticket) => {
                            batcher.submit_sync_batch(outcomes, Some(ticket));
                            drop(permit);
                            drop(gate_guard);
                        }
                    }
                    continue;
                }
                Ok(eng) => drop(eng),
                Err(std::sync::TryLockError::WouldBlock) => {}
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    drop(permit);
                    drop(gate_guard);
                    for job in batch {
                        let _ = job
                            .reply_tx
                            .send(BatchWriteOutcome::Settled(Err(QueryError::EnginePoisoned)));
                    }
                    continue;
                }
            };
        }

        // Fallback path for bulk DML, overflow tables, views, near-checkpoint
        // batches, pipelined single-ticket deferral, or write-lock contention.
        let (exec_done_tx, exec_done_rx) = oneshot::channel::<()>();
        let sync_in_flight = Arc::clone(&batcher.sync_in_flight);
        let sync_slot_free = Arc::clone(&batcher.sync_slot_free);
        tokio::task::spawn_blocking(move || {
            execute_write_batch_blocking(
                batch,
                permit,
                exec_done_tx,
                sync_in_flight,
                sync_slot_free,
            );
        });
        let _ = exec_done_rx.await;
        drop(gate_guard);
    }
}

fn execute_write_batch_blocking(
    batch: Vec<WriteJob>,
    permit: OwnedSemaphorePermit,
    exec_done_tx: oneshot::Sender<()>,
    sync_in_flight: Arc<AtomicBool>,
    sync_slot_free: Arc<Notify>,
) {
    let batch_len = batch.len();
    let defer_single_ticket = batch_len == 1 && batch[0].defer_single_ticket;
    let engine = Arc::clone(&batch[0].engine);

    let (outcomes, ticket) = match engine.write() {
        Ok(mut eng) => eng.run_with_deferred_durability(|eng| {
            let mut out = Vec::with_capacity(batch_len);
            for job in batch {
                let _cancel_guard = powdb_query::cancel::install(job.cancel);
                let res = eng.execute_statement(job.stmt);
                out.push((job.reply_tx, res));
            }
            out
        }),
        Err(_) => (
            batch
                .into_iter()
                .map(|j| (j.reply_tx, Err(QueryError::EnginePoisoned)))
                .collect(),
            None,
        ),
    };

    let will_sync = !defer_single_ticket && ticket.is_some();
    if will_sync {
        sync_in_flight.store(true, Ordering::Release);
    }
    // Release TxGate immediately now that `engine.write()` is dropped so
    // waiting readers run in parallel with our covering `fdatasync`.
    drop(permit);
    let _ = exec_done_tx.send(());

    if defer_single_ticket {
        if let Some((reply_tx, res)) = outcomes.into_iter().next() {
            let _ = reply_tx.send(BatchWriteOutcome::Deferred(res, ticket));
        }
        return;
    }

    // Settle the single shared durability claim BEFORE acknowledging ANY
    // client in the batch.
    let sync_failed = match ticket {
        Some(t) => t.wait().is_err(),
        None => false,
    };
    for (reply_tx, res) in outcomes {
        let final_res = if sync_failed && res.is_ok() {
            Err(QueryError::CommitOutcomeUnknown)
        } else {
            res
        };
        let _ = reply_tx.send(BatchWriteOutcome::Settled(final_res));
    }
    if will_sync {
        sync_in_flight.store(false, Ordering::Release);
        sync_slot_free.notify_one();
    }
}
