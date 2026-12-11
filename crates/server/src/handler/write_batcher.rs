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
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use powdb_query::ast::Statement;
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

/// Shared per-`TxGate` coalescer for contended autocommit DML writes.
pub(super) struct WriteBatcher {
    state: Mutex<BatcherState>,
    active: AtomicBool,
    abandon_notify: Notify,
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
        }
    }

    /// Cheap lock-free check used by the uncontended direct fast path so new
    /// writes do not jump ahead of an already-active batch queue.
    #[inline]
    pub(super) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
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

        let permit = {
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
            continue;
        }

        // Wait for the batch's execution AND its off-lock `fdatasync` to
        // finish before acquiring `TxGate` for the next wave. `engine.write()`
        // and `permit` are dropped BEFORE `fdatasync`, so readers run
        // completely uninterrupted for the entire disk-sync window while any
        // new writes coalesce quietly into the next batch instead of pausing
        // readers repeatedly during a single fsync.
        let _ = tokio::task::spawn_blocking(move || {
            execute_write_batch_blocking(batch, permit);
        })
        .await;
    }
}

fn execute_write_batch_blocking(batch: Vec<WriteJob>, permit: OwnedSemaphorePermit) {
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

    // Release TxGate immediately now that `engine.write()` is dropped so
    // waiting readers run in parallel with our covering `fdatasync`.
    drop(permit);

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
}
