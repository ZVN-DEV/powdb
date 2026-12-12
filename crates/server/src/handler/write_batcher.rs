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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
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
    FrameReadError, FrameStream, ReusableSleep, WireResultMode,
};

/// Upper bound on autocommit DML statements coalesced into one write turn so a
/// flood of writes cannot starve waiting reader waves.
const MAX_WRITE_BATCH: usize = 64;

/// Maximum number of point-DML statements executed inline on the async worker
/// before falling back to the blocking pool.
const MAX_INLINE_WRITE_BATCH: usize = MAX_WRITE_BATCH;

const SYNC_PHASE_IDLE: u64 = 0;
const SYNC_PHASE_FSYNCING: u64 = 1;
const SYNC_PHASE_NEXT_WAVE_EXEC: u64 = 2;

const MIN_EST_FSYNC_NS: u64 = 40_000;
const INIT_EST_FSYNC_NS: u64 = 100_000;
const MAX_EST_FSYNC_NS: u64 = 50_000_000;
const MAX_LANDING_PAUSE_NS: u64 = 400_000;
const MAX_NEXT_WAVE_PAUSE_NS: u64 = 250_000;
const LANDING_START_PCT: u64 = 115;

/// Coordinates inline reader pacing around the `powdb-wal-sync` OS thread's
/// wakeups so a saturated multi-worker server does not starve `fdatasync`
/// wakeup/completion in the OS runqueue.
///
/// Two mechanisms work together:
/// 1. Deferred `gate_busy` release: `WriteBatcher` hands ownership of
///    `gate_busy` to `SyncSettler` so readers stay parked on `reader_wave_ready`
///    during the short wake handoff until `begin_fsync` runs on `powdb-wal-sync`.
/// 2. Adaptive tail landing window: once an in-flight `fdatasync` passes
///    `LANDING_START_PCT` of the tracked median fsync duration, newly arriving
///    inline readers pause on `handoff_done` (bounded by `MAX_LANDING_PAUSE_NS`)
///    to yield a vCPU for `powdb-wal-sync` completion. When readers paused in
///    the tail window and another write wave is already queued on `slot_free`,
///    `gate_busy` is handed directly to that next wave (`SYNC_PHASE_NEXT_WAVE_EXEC`)
///    so those readers wake once at the next wave's `begin_fsync` instead of
///    double-parking on `reader_wave_ready`.
struct SyncHandoffState {
    epoch: Instant,
    /// Packed `(wave_gen << 2) | phase`.
    phase_and_gen: AtomicU64,
    fsync_enter_ns: AtomicU64,
    next_wave_enter_ns: AtomicU64,
    est_fsync_ns: AtomicU64,
    watchdog_armed_token: AtomicU64,
    stall_bypass_token: AtomicU64,
    tail_parked: AtomicBool,
    handoff_done: Notify,
    gate_busy: AtomicBool,
    reader_wave_ready: Notify,
    batch_waiting_slot: AtomicBool,
    inherited_gate_busy: AtomicBool,
}

impl SyncHandoffState {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            phase_and_gen: AtomicU64::new(SYNC_PHASE_IDLE),
            fsync_enter_ns: AtomicU64::new(0),
            next_wave_enter_ns: AtomicU64::new(0),
            est_fsync_ns: AtomicU64::new(INIT_EST_FSYNC_NS),
            watchdog_armed_token: AtomicU64::new(0),
            stall_bypass_token: AtomicU64::new(0),
            tail_parked: AtomicBool::new(false),
            handoff_done: Notify::new(),
            gate_busy: AtomicBool::new(false),
            reader_wave_ready: Notify::new(),
            batch_waiting_slot: AtomicBool::new(false),
            inherited_gate_busy: AtomicBool::new(false),
        }
    }

    #[inline]
    fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }

    fn begin_fsync(&self, release_gate_busy: bool) -> u64 {
        let now = self.now_ns();
        self.fsync_enter_ns.store(now, Ordering::Relaxed);
        self.tail_parked.store(false, Ordering::Relaxed);
        let cur = self.phase_and_gen.load(Ordering::Acquire);
        let next_gen = (cur >> 2).wrapping_add(1);
        self.phase_and_gen
            .store((next_gen << 2) | SYNC_PHASE_FSYNCING, Ordering::Release);
        if release_gate_busy {
            self.gate_busy.store(false, Ordering::Release);
            self.reader_wave_ready.notify_waiters();
        }
        self.handoff_done.notify_waiters();
        now
    }

    /// Advance the Robbins-Monro multiplicative median estimator (+/-3.125%
    /// per wave). Because only the sign of `(wall_ns - prev)` enters the step,
    /// right-skewed runqueue stalls and multi-ms disk spikes cannot pull the
    /// threshold above the true disk median.
    fn record_fsync_sample(&self, wall_ns: u64) -> u64 {
        let prev = self.est_fsync_ns.load(Ordering::Relaxed);
        let step = (prev >> 5).max(1_000);
        let next = if wall_ns > prev {
            prev.saturating_add(step)
        } else if wall_ns < prev {
            prev.saturating_sub(step)
        } else {
            prev
        }
        .clamp(MIN_EST_FSYNC_NS, MAX_EST_FSYNC_NS);
        self.est_fsync_ns.store(next, Ordering::Relaxed);
        next
    }

    /// Record the completed `fdatasync` wall duration and either:
    /// - hand `gate_busy` directly to a waiting next write wave when readers
    ///   parked in the tail landing window (so they wake once at the next
    ///   wave's `begin_fsync` instead of double-parking), or
    /// - transition to `IDLE` and return whether any tail readers need waking.
    fn finish_fsync_and_maybe_inherit(&self, fsync_enter_ns: u64) -> bool {
        let now = self.now_ns();
        let wall_ns = now.saturating_sub(fsync_enter_ns);
        self.record_fsync_sample(wall_ns);

        let had_tail = self.tail_parked.swap(false, Ordering::SeqCst);
        if had_tail && self.batch_waiting_slot.load(Ordering::SeqCst) {
            self.gate_busy.store(true, Ordering::Release);
            self.next_wave_enter_ns.store(now, Ordering::Relaxed);
            let cur = self.phase_and_gen.load(Ordering::Acquire);
            let next_gen = (cur >> 2).wrapping_add(1);
            self.phase_and_gen.store(
                (next_gen << 2) | SYNC_PHASE_NEXT_WAVE_EXEC,
                Ordering::SeqCst,
            );
            self.inherited_gate_busy.store(true, Ordering::SeqCst);
            // Dekker re-check: if the batch loop exited `slot_free` wait
            // before observing `inherited_gate_busy`, release it here.
            if !self.batch_waiting_slot.load(Ordering::SeqCst)
                && self.inherited_gate_busy.swap(false, Ordering::SeqCst)
            {
                self.release_gate_and_clear_next_wave();
            }
            return false;
        }

        let cur = self.phase_and_gen.load(Ordering::Acquire);
        self.phase_and_gen
            .store((cur & !3) | SYNC_PHASE_IDLE, Ordering::SeqCst);
        // Dekker catch: wake any reader that observed `FSYNCING` and set
        // `tail_parked` concurrently with our `IDLE` store.
        had_tail || self.tail_parked.swap(false, Ordering::SeqCst)
    }

    fn release_gate_and_clear_next_wave(&self) {
        self.gate_busy.store(false, Ordering::Release);
        let cur = self.phase_and_gen.load(Ordering::Acquire);
        if (cur & 3) == SYNC_PHASE_NEXT_WAVE_EXEC {
            let _ = self.phase_and_gen.compare_exchange(
                cur,
                (cur & !3) | SYNC_PHASE_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        self.reader_wave_ready.notify_waiters();
        self.handoff_done.notify_waiters();
    }

    #[inline]
    fn should_pause(&self) -> Option<(u64, u64)> {
        let tok = self.phase_and_gen.load(Ordering::SeqCst);
        let phase = tok & 3;
        if phase == SYNC_PHASE_IDLE {
            return None;
        }
        if self.stall_bypass_token.load(Ordering::Acquire) >= tok {
            return None;
        }
        let now = self.now_ns();
        if phase == SYNC_PHASE_NEXT_WAVE_EXEC {
            let start = self.next_wave_enter_ns.load(Ordering::Relaxed);
            let elapsed = now.saturating_sub(start);
            if elapsed >= MAX_NEXT_WAVE_PAUSE_NS {
                return None;
            }
            Some((tok, MAX_NEXT_WAVE_PAUSE_NS - elapsed))
        } else {
            let start = self.fsync_enter_ns.load(Ordering::Relaxed);
            let est = self.est_fsync_ns.load(Ordering::Relaxed);
            let elapsed = now.saturating_sub(start);
            let landing_start = (est * LANDING_START_PCT) / 100;
            let landing_end = landing_start.saturating_add(MAX_LANDING_PAUSE_NS);
            if elapsed < landing_start || elapsed >= landing_end {
                return None;
            }
            Some((tok, landing_end - elapsed))
        }
    }
}

/// Ensures that cancelling or dropping the single watchdog reader for a token
/// releases all sibling readers parked on the same handoff window.
struct WatchdogDropGuard<'a> {
    handoff: &'a SyncHandoffState,
    token: u64,
    disarmed: bool,
}

impl Drop for WatchdogDropGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.handoff
                .stall_bypass_token
                .fetch_max(self.token, Ordering::Release);
            self.handoff.handoff_done.notify_waiters();
        }
    }
}

/// Marks `run_write_batch_loop` as waiting for `sync_slot_free` so
/// `SyncSettler` may hand `gate_busy` directly to the next wave. If the batch
/// loop exits or is cancelled before transferring into a [`GateBusyGuard`],
/// `Drop` pairs with `SyncHandoffState::finish_fsync_and_maybe_inherit` via
/// `SeqCst` Dekker checks to release any inherited gate immediately.
struct SlotWaitGuard<'a> {
    handoff: &'a SyncHandoffState,
    transferred: bool,
}

impl<'a> SlotWaitGuard<'a> {
    fn enter(handoff: &'a SyncHandoffState) -> Self {
        handoff.batch_waiting_slot.store(true, Ordering::SeqCst);
        Self {
            handoff,
            transferred: false,
        }
    }

    fn into_gate_guard(mut self, batcher: &'a WriteBatcher) -> GateBusyGuard<'a> {
        self.transferred = true;
        self.handoff
            .batch_waiting_slot
            .store(false, Ordering::SeqCst);
        self.handoff
            .inherited_gate_busy
            .store(false, Ordering::SeqCst);
        self.handoff.gate_busy.store(true, Ordering::Release);
        GateBusyGuard {
            batcher,
            disarmed: false,
        }
    }
}

impl Drop for SlotWaitGuard<'_> {
    fn drop(&mut self) {
        if !self.transferred {
            self.handoff
                .batch_waiting_slot
                .store(false, Ordering::SeqCst);
            if self
                .handoff
                .inherited_gate_busy
                .swap(false, Ordering::SeqCst)
            {
                self.handoff.release_gate_and_clear_next_wave();
            }
        }
    }
}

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
    release_gate_busy: bool,
}

struct SyncSettler {
    tx: Option<mpsc::Sender<SyncBatch>>,
    handle: Option<JoinHandle<()>>,
}

fn settle_sync_batch_list(
    pending: &mut Vec<SyncBatch>,
    sync_in_flight: &AtomicBool,
    slot_free: &Notify,
    handoff: &SyncHandoffState,
) {
    // Settle tickets in reverse order: WAL generations on the same engine are
    // cumulative, so the newest ticket performs ONE covering `fdatasync` and
    // earlier tickets on the same WAL return immediately via the lock-free
    // `synced_gen >= gen` fast path. Distinct engines (if any) each settle
    // their own newest ticket safely.
    let release_gate_busy = pending.iter().any(|b| b.release_gate_busy);
    let fsync_enter_ns = handoff.begin_fsync(release_gate_busy);
    let mut failed = vec![false; pending.len()];
    for idx in (0..pending.len()).rev() {
        if let Some(ticket) = pending[idx].ticket.take() {
            if ticket.wait().is_err() {
                failed[idx] = true;
            }
        }
    }
    let wake_tail_readers = handoff.finish_fsync_and_maybe_inherit(fsync_enter_ns);

    // Clear `sync_in_flight` AFTER `fdatasync` completes so the next write
    // wave's WAL `write(2)` never contends on the kernel inode lock
    // (`i_rwsem`/`vnode_lock`) while holding `TxGate` and `engine.write()`.
    // Send settled writer replies ahead of waking `slot_free` so this wave's
    // client acks land at the front of Tokio's global queue before Wave N+1
    // acquires `engine.write()`.
    sync_in_flight.store(false, Ordering::Release);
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
    slot_free.notify_one();
    if wake_tail_readers {
        handoff.handoff_done.notify_waiters();
    }
}

fn spawn_sync_settler(
    sync_in_flight: Arc<AtomicBool>,
    slot_free: Arc<Notify>,
    handoff: Arc<SyncHandoffState>,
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
                settle_sync_batch_list(&mut pending, &sync_in_flight, &slot_free, &handoff);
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
    disarmed: bool,
}

impl GateBusyGuard<'_> {
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for GateBusyGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.batcher.handoff.release_gate_and_clear_next_wave();
        }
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

/// Shared per-`TxGate` coalescer for contended autocommit DML writes.
pub(super) struct WriteBatcher {
    state: Mutex<BatcherState>,
    active: AtomicBool,
    abandon_notify: Notify,
    sync_settler: Mutex<Option<SyncSettler>>,
    sync_in_flight: Arc<AtomicBool>,
    sync_slot_free: Arc<Notify>,
    handoff: Arc<SyncHandoffState>,
}

impl Drop for WriteBatcher {
    fn drop(&mut self) {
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
            handoff: Arc::new(SyncHandoffState::new()),
        }
    }

    #[inline]
    pub(super) fn is_gate_busy(&self) -> bool {
        self.handoff.gate_busy.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn reader_wave_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.handoff.reader_wave_ready.notified()
    }

    /// Brief adaptive tail pause before a slow `fdatasync` wakes on
    /// `powdb-wal-sync`. Skipped immediately on short transaction wait
    /// budgets (< 5ms) or outside the tail window.
    pub(super) async fn wait_if_in_sync_handoff(&self, tx_wait_timeout: Duration) {
        if tx_wait_timeout < Duration::from_millis(5) {
            return;
        }
        if self.handoff.should_pause().is_none() {
            return;
        }
        loop {
            let notified = self.handoff.handoff_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            self.handoff.tail_parked.store(true, Ordering::SeqCst);
            let Some((cur_tok, cur_rem_ns)) = self.handoff.should_pause() else {
                break;
            };
            let am_watchdog = self
                .handoff
                .watchdog_armed_token
                .compare_exchange(
                    self.handoff
                        .watchdog_armed_token
                        .load(Ordering::Relaxed)
                        .min(cur_tok.saturating_sub(1)),
                    cur_tok,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok();
            if am_watchdog {
                let mut guard = WatchdogDropGuard {
                    handoff: &self.handoff,
                    token: cur_tok,
                    disarmed: false,
                };
                tokio::select! {
                    biased;
                    _ = &mut notified => {
                        guard.disarmed = true;
                    }
                    _ = tokio::time::sleep(Duration::from_nanos(cur_rem_ns)) => {
                        self.handoff
                            .stall_bypass_token
                            .fetch_max(cur_tok, Ordering::Release);
                        self.handoff.handoff_done.notify_waiters();
                        guard.disarmed = true;
                        break;
                    }
                }
            } else {
                notified.await;
            }
            if self.handoff.should_pause().is_none() {
                break;
            }
        }
    }

    fn submit_sync_batch(
        &self,
        outcomes: WriteOutcomes,
        ticket: Option<WalDurabilityTicket>,
        release_gate_busy: bool,
    ) {
        if ticket.is_none() {
            if release_gate_busy {
                self.handoff.release_gate_and_clear_next_wave();
            }
            for (reply_tx, res) in outcomes {
                let _ = reply_tx.send(BatchWriteOutcome::Settled(res));
            }
            return;
        }
        let batch = SyncBatch {
            outcomes,
            ticket,
            release_gate_busy,
        };
        let tx = {
            let mut slot = self.sync_settler.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                match spawn_sync_settler(
                    Arc::clone(&self.sync_in_flight),
                    Arc::clone(&self.sync_slot_free),
                    Arc::clone(&self.handoff),
                ) {
                    Ok(settler) => *slot = Some(settler),
                    Err(_) => {
                        drop(slot);
                        let in_flight = Arc::clone(&self.sync_in_flight);
                        let slot_free = Arc::clone(&self.sync_slot_free);
                        let handoff = Arc::clone(&self.handoff);
                        in_flight.store(true, Ordering::Release);
                        tokio::task::spawn_blocking(move || {
                            let mut one = vec![batch];
                            settle_sync_batch_list(&mut one, &in_flight, &slot_free, &handoff);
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
                let handoff = Arc::clone(&self.handoff);
                tokio::task::spawn_blocking(move || {
                    let mut one = vec![returned];
                    settle_sync_batch_list(&mut one, &in_flight, &slot_free, &handoff);
                });
            }
        } else {
            let in_flight = Arc::clone(&self.sync_in_flight);
            let slot_free = Arc::clone(&self.sync_slot_free);
            let handoff = Arc::clone(&self.handoff);
            tokio::task::spawn_blocking(move || {
                let mut one = vec![batch];
                settle_sync_batch_list(&mut one, &in_flight, &slot_free, &handoff);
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
        wait_sleep: &mut ReusableSleep,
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
            Some(ticket) => {
                let (reply_tx, mut reply_rx) = oneshot::channel();
                // Mark `sync_in_flight` BEFORE dropping `permit` so the next
                // writer waits for `fdatasync` instead of colliding on the
                // WAL inode lock.
                self.submit_sync_batch(vec![(reply_tx, res)], Some(ticket), false);
                drop(permit);

                let query_tok_deadline = tokio::time::Instant::from_std(query_deadline);
                wait_sleep.arm_for(query_tok_deadline);
                let mut exceeded_timeout = false;
                let mut termination = None;
                let mut read_ahead_over_budget = false;

                let outcome = loop {
                    tokio::select! {
                        biased;
                        r = &mut reply_rx => break r,
                        _ = wait_sleep.poll_future() => {
                            if !wait_sleep.check_expired_or_rearm(query_tok_deadline) {
                                continue;
                            }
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
        wait_sleep: &mut ReusableSleep,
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
        let mut active_deadline = tokio::time::Instant::from_std(if tx_wait_armed {
            tx_wait_deadline
        } else {
            query_deadline
        });
        wait_sleep.arm_for(active_deadline);

        let mut exceeded_timeout = false;
        let mut termination = None;
        let mut read_ahead_over_budget = false;

        let outcome = loop {
            tokio::select! {
                biased;
                res = &mut reply_rx => break res,
                _ = wait_sleep.poll_future() => {
                    if !wait_sleep.check_expired_or_rearm(active_deadline) {
                        continue;
                    }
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
                        active_deadline = tokio::time::Instant::from_std(query_deadline);
                        wait_sleep.arm_for(active_deadline);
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
        let slot_wait_guard = SlotWaitGuard::enter(&batcher.handoff);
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

        let mut gate_guard = slot_wait_guard.into_gate_guard(&batcher);
        let permit = if let Ok(p) = tx_gate.try_acquire_many_owned(tx_gate.permit_count()) {
            p
        } else {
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
                    let handed_to_settler = ticket.is_some();
                    if handed_to_settler {
                        gate_guard.disarm();
                    }
                    batcher.submit_sync_batch(outcomes, ticket, handed_to_settler);
                    drop(permit);
                    if !handed_to_settler {
                        drop(gate_guard);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_handoff_median_tracker_is_outlier_immune_and_converges() {
        let handoff = SyncHandoffState::new();
        assert_eq!(
            handoff.est_fsync_ns.load(Ordering::Relaxed),
            INIT_EST_FSYNC_NS
        );

        // A single 100 ms stall moves the quantile estimate by one step (+3.125%),
        // never dragging the threshold into the milliseconds.
        let after_spike = handoff.record_fsync_sample(100_000_000);
        assert_eq!(after_spike, INIT_EST_FSYNC_NS + (INIT_EST_FSYNC_NS >> 5));

        // Repeated 400 us samples converge to ~400 us without overshoot.
        for _ in 0..80 {
            handoff.record_fsync_sample(400_000);
        }
        let est = handoff.est_fsync_ns.load(Ordering::Relaxed);
        assert!(
            (370_000..=430_000).contains(&est),
            "expected convergence near 400 us, got {est} ns"
        );

        // Repeated sub-floor samples clamp at MIN_EST_FSYNC_NS.
        for _ in 0..200 {
            handoff.record_fsync_sample(1_000);
        }
        assert_eq!(
            handoff.est_fsync_ns.load(Ordering::Relaxed),
            MIN_EST_FSYNC_NS
        );
    }

    #[test]
    fn sync_handoff_fast_wave_does_not_inherit_next_wave() {
        let handoff = SyncHandoffState::new();
        let _slot = SlotWaitGuard::enter(&handoff);
        let enter_ns = handoff.begin_fsync(true);
        assert!(!handoff.gate_busy.load(Ordering::Acquire));

        // No reader parked in the tail landing window: finishing fsync returns
        // to IDLE and does not pre-set gate_busy for the waiting batch loop.
        let wake_tail = handoff.finish_fsync_and_maybe_inherit(enter_ns);
        assert!(!wake_tail);
        assert_eq!(
            handoff.phase_and_gen.load(Ordering::Acquire) & 3,
            SYNC_PHASE_IDLE
        );
        assert!(!handoff.gate_busy.load(Ordering::Acquire));
        assert!(!handoff.inherited_gate_busy.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn sync_handoff_conditional_single_wake_and_slot_guard_drop_safety() {
        let handoff = SyncHandoffState::new();
        let slot = SlotWaitGuard::enter(&handoff);
        let enter_ns = handoff.begin_fsync(false);
        handoff.tail_parked.store(true, Ordering::SeqCst);

        // With a tail-parked reader and active SlotWaitGuard, fsync hands
        // gate_busy directly to Wave N+1 instead of waking readers into a
        // double-park.
        let wake_now = handoff.finish_fsync_and_maybe_inherit(enter_ns);
        assert!(!wake_now);
        assert!(handoff.gate_busy.load(Ordering::Acquire));
        assert!(handoff.inherited_gate_busy.load(Ordering::Acquire));
        assert_eq!(
            handoff.phase_and_gen.load(Ordering::Acquire) & 3,
            SYNC_PHASE_NEXT_WAVE_EXEC
        );

        // Register a waiter on handoff_done and drop SlotWaitGuard without
        // transferring to GateBusyGuard (simulating abandoned queue / cancel).
        let notified = handoff.handoff_done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        drop(slot);

        tokio::time::timeout(Duration::from_millis(50), notified)
            .await
            .expect("dropping SlotWaitGuard must wake parked handoff readers");
        assert!(!handoff.gate_busy.load(Ordering::Acquire));
        assert!(!handoff.inherited_gate_busy.load(Ordering::Acquire));
        assert_eq!(
            handoff.phase_and_gen.load(Ordering::Acquire) & 3,
            SYNC_PHASE_IDLE
        );
    }

    #[tokio::test]
    async fn sync_handoff_deferred_gate_busy_wakes_once_at_begin_fsync() {
        let batcher = WriteBatcher::new();
        let slot = SlotWaitGuard::enter(&batcher.handoff);
        let mut gate_guard = slot.into_gate_guard(&batcher);
        assert!(batcher.is_gate_busy());

        let reader_wait = batcher.reader_wave_notified();
        tokio::pin!(reader_wait);
        reader_wait.as_mut().enable();

        // Disarming hands gate_busy ownership to SyncSettler: dropping
        // gate_guard must leave gate_busy set until begin_fsync(true) runs.
        gate_guard.disarm();
        drop(gate_guard);
        assert!(batcher.is_gate_busy());

        batcher.handoff.begin_fsync(true);
        assert!(!batcher.is_gate_busy());
        tokio::time::timeout(Duration::from_millis(50), reader_wait)
            .await
            .expect("begin_fsync(true) must release gate_busy and wake waiting readers");
    }

    #[tokio::test]
    async fn sync_handoff_watchdog_drop_guard_unblocks_sibling_readers() {
        let batcher = Arc::new(WriteBatcher::new());
        // Advance past 1ms so `now_ns()` has plenty of headroom to backdate
        // `fsync_enter_ns` right into the start of the tail landing window.
        tokio::time::sleep(Duration::from_millis(1)).await;
        batcher
            .handoff
            .est_fsync_ns
            .store(INIT_EST_FSYNC_NS, Ordering::Relaxed);
        let enter_ns = batcher.handoff.begin_fsync(false);
        let landing_start = (INIT_EST_FSYNC_NS * LANDING_START_PCT) / 100;
        let now = batcher.handoff.now_ns().max(enter_ns);
        batcher
            .handoff
            .fsync_enter_ns
            .store(now.saturating_sub(landing_start + 5_000), Ordering::Relaxed);

        let (tok, rem_ns) = batcher
            .handoff
            .should_pause()
            .expect("test setup must enter tail landing window");
        assert!(rem_ns > 0 && rem_ns <= MAX_LANDING_PAUSE_NS);

        // Short tx_wait_timeout (< 5ms) must bypass immediately without parking
        // or setting `tail_parked`.
        batcher.handoff.tail_parked.store(false, Ordering::SeqCst);
        batcher
            .wait_if_in_sync_handoff(Duration::from_millis(2))
            .await;
        assert!(
            !batcher.handoff.tail_parked.load(Ordering::SeqCst),
            "short tx_wait_timeout must bypass sync handoff before parking"
        );

        // Dropping an armed WatchdogDropGuard (simulating task abort/cancel)
        // must immediately set stall_bypass_token and wake sibling waiters.
        let sibling_wait = batcher.handoff.handoff_done.notified();
        tokio::pin!(sibling_wait);
        sibling_wait.as_mut().enable();
        {
            let _guard = WatchdogDropGuard {
                handoff: &batcher.handoff,
                token: tok,
                disarmed: false,
            };
        }
        assert!(batcher.handoff.stall_bypass_token.load(Ordering::Acquire) >= tok);
        assert!(
            batcher.handoff.should_pause().is_none(),
            "bypassed token must stop pausing readers"
        );
        tokio::time::timeout(Duration::from_millis(50), sibling_wait)
            .await
            .expect("dropping WatchdogDropGuard must wake sibling readers");

        // End-to-end abort test: spawning watchdog + sibling and aborting the
        // watchdog must never leave the sibling hung.
        let enter2 = batcher.handoff.begin_fsync(false);
        let now2 = batcher.handoff.now_ns().max(enter2);
        batcher.handoff.fsync_enter_ns.store(
            now2.saturating_sub(landing_start + 5_000),
            Ordering::Relaxed,
        );
        let b1 = Arc::clone(&batcher);
        let watchdog_task = tokio::spawn(async move {
            b1.wait_if_in_sync_handoff(Duration::from_secs(5)).await;
        });
        let b2 = Arc::clone(&batcher);
        let sibling_task = tokio::spawn(async move {
            b2.wait_if_in_sync_handoff(Duration::from_secs(5)).await;
        });
        tokio::task::yield_now().await;
        watchdog_task.abort();
        let _ = watchdog_task.await;

        tokio::time::timeout(Duration::from_millis(100), sibling_task)
            .await
            .expect("aborting watchdog must release sibling reader")
            .expect("sibling task must not panic");
    }
}
