//! The query frontends (PowQL, SQL, parameterized PowQL) and the shared
//! transaction-routing state machine they execute one wire frame through.

use crate::metrics::{Metrics, QueryOutcome};
use crate::protocol::{ErrorClass, Message, WireParam};
use powdb_query::executor::{is_read_only_statement, Engine, WalDurabilityTicket};
use powdb_query::parser;
use powdb_query::result::{QueryError, QueryResult};
use powdb_query::sql;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncRead;
use tokio::sync::OwnedSemaphorePermit;
use tracing::debug;

use super::auth::{check_statement_permitted, Principal};
use super::classify::{error_response, query_error_response};
use super::transaction::{
    acquire_autocommit_permit, acquire_begin_permit, parsed_transaction_control,
    rollback_connection_transaction, statement_admission, transaction_control,
    upgrade_to_exclusive, AdmissionMode, TransactionControl, TxGate, TxGateHold,
};
use super::wire::{
    deadline_from_now, is_query_cancellation_response, is_success_response,
    query_result_to_message, read_message_cancel_safe, ConnectionTermination, DecodedWireMessage,
    FrameReadError, FrameStream, ReusableSleep, WireResultMode,
};
use super::write_batcher::is_batchable_dml;

fn has_buffered_next_frame<R: AsyncRead>(stream: &FrameStream<'_, R>) -> bool {
    !stream.pending.is_empty()
        || crate::protocol::frame_payload_len(stream.buffered)
            .is_some_and(|n| stream.buffered.len() - 6 >= n as usize)
        || crate::protocol::frame_payload_len(stream.reader.buffer())
            .is_some_and(|n| stream.reader.buffer().len() - 6 >= n as usize)
}

/// If `stmt` is a simple single-table equality point lookup (`.col = <lit>`)
/// with no joins, ordering, grouping, aggregation, distinct, or computed
/// projections, return `(table_name, column_name)`.
fn unique_point_lookup_target(stmt: &powdb_query::ast::Statement) -> Option<(&str, &str)> {
    use powdb_query::ast::{BinOp, Expr, Statement};
    let Statement::Query(q) = stmt else {
        return None;
    };
    if !q.joins.is_empty()
        || q.order.is_some()
        || q.limit.is_some()
        || q.offset.is_some()
        || q.aggregation.is_some()
        || q.distinct
        || q.group_by.is_some()
    {
        return None;
    }
    if let Some(proj) = q.projection.as_ref() {
        if !proj.iter().all(|f| matches!(f.expr, Expr::Field(_))) {
            return None;
        }
    }
    let Some(Expr::BinaryOp(lhs, BinOp::Eq, rhs)) = q.filter.as_ref() else {
        return None;
    };
    let col = match (lhs.as_ref(), rhs.as_ref()) {
        (Expr::Field(col), Expr::Literal(_)) | (Expr::Literal(_), Expr::Field(col)) => col.as_str(),
        _ => return None,
    };
    Some((q.source.as_str(), col))
}

#[allow(clippy::large_enum_variant)]
enum InlineReadOutcome {
    Done(
        Message,
        Option<PendingDurability>,
        Option<ConnectionTermination>,
    ),
    EscalateDirtyView(Duration),
    Fallback(Box<powdb_query::ast::Statement>, Duration),
}

#[allow(dead_code)]
enum InlineReaderPermit<'a> {
    Borrowed(tokio::sync::SemaphorePermit<'a>),
    Owned(OwnedSemaphorePermit),
}

/// Acquire a reader permit for an inline point lookup without pre-allocating
/// semaphore permits to queued tasks while `WriteBatcher` holds `TxGate`.
///
/// When `WriteBatcher` releases `TxGate`, waking dozens of readers via a fair
/// semaphore hands out permits to every sleeping task at once, forcing the
/// next write wave to wait for every woken task to be scheduled and finish.
/// Waiting on `reader_wave_ready` while `WriteBatcher` holds the gate means
/// inline readers only hold a permit during their ~2 us active execution on a
/// worker thread, so the next write wave drains at most the few active cores.
#[allow(clippy::result_large_err)]
async fn acquire_inline_reader_permit<'a>(
    tx_gate: &'a TxGate,
    tx_wait_timeout: Duration,
    metrics: &Arc<Metrics>,
    wait_sleep: &mut ReusableSleep,
) -> Result<InlineReaderPermit<'a>, Message> {
    use std::sync::atomic::Ordering;

    let mut deadline: Option<tokio::time::Instant> = None;
    loop {
        if tx_gate.reader_bypass.load(Ordering::Relaxed) {
            if let Ok(permit) = tx_gate.open_tx_readers.try_acquire() {
                if tx_gate.reader_bypass.load(Ordering::Acquire) {
                    return Ok(InlineReaderPermit::Borrowed(permit));
                }
            }
        }
        if !tx_gate.write_batcher.is_gate_busy() {
            if let Ok(permit) = tx_gate.semaphore.try_acquire_many(1) {
                return Ok(InlineReaderPermit::Borrowed(permit));
            }
        }
        let notified = tx_gate.write_batcher.reader_wave_notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !tx_gate.write_batcher.is_gate_busy() {
            let remaining = match deadline {
                Some(d) => d.saturating_duration_since(tokio::time::Instant::now()),
                None => tx_wait_timeout,
            };
            return acquire_autocommit_permit(tx_gate, AdmissionMode::Reader, remaining, metrics)
                .await
                .map(InlineReaderPermit::Owned);
        }
        if tx_wait_timeout.is_zero() {
            metrics.inc_tx_gate_timeout();
            return Err(error_response(
                format!(
                    "transaction gate timeout after {}ms waiting for concurrent transaction to complete",
                    tx_wait_timeout.as_millis()
                ),
                ErrorClass::Timeout,
            ));
        }
        let dl = *deadline.get_or_insert_with(|| deadline_from_now(tx_wait_timeout));
        wait_sleep.arm_for(dl);
        loop {
            tokio::select! {
                biased;
                _ = &mut notified => break,
                _ = wait_sleep.poll_future() => {
                    if wait_sleep.check_expired_or_rearm(dl) {
                        metrics.inc_tx_gate_timeout();
                        return Err(error_response(
                            format!(
                                "transaction gate timeout after {}ms waiting for concurrent transaction to complete",
                                tx_wait_timeout.as_millis()
                            ),
                            ErrorClass::Timeout,
                        ));
                    }
                }
            }
        }
    }
}

/// Execute a bounded unique-index equality lookup inline on the Tokio worker
/// when `engine.try_read()` succeeds immediately without blocking, avoiding
/// `spawn_blocking` thread-pool wakeups, timer-wheel registrations, and
/// speculative socket reads for O(log N) single-row lookups.
#[allow(clippy::too_many_arguments)]
async fn try_execute_inline_unique_read(
    engine: &Arc<RwLock<Engine>>,
    engine_read_only: bool,
    tx_gate: &TxGate,
    stmt: powdb_query::ast::Statement,
    result_mode: WireResultMode,
    query_timeout: Duration,
    query_deadline: Instant,
    tx_wait_timeout: Duration,
    metrics: &Arc<Metrics>,
    start: Instant,
    wait_sleep: &mut ReusableSleep,
) -> InlineReadOutcome {
    // A retry through the generic path or a dirty-view writer is still
    // the same request. Neither gets a fresh gate or query budget.
    let remaining = || {
        tx_wait_timeout
            .min(query_timeout)
            .saturating_sub(start.elapsed())
    };
    let permit =
        match acquire_inline_reader_permit(tx_gate, tx_wait_timeout, metrics, wait_sleep).await {
            Ok(permit) => permit,
            Err(response) => return InlineReadOutcome::Done(response, None, None),
        };
    let timeout_ms = query_timeout.as_millis().min(u128::from(u64::MAX)) as u64;
    if Instant::now() >= query_deadline {
        drop(permit);
        metrics.record_query(start.elapsed(), QueryOutcome::Timeout);
        return InlineReadOutcome::Done(
            query_error_response(&QueryError::Timeout { timeout_ms }),
            None,
            None,
        );
    }

    let eng = match engine.try_read() {
        Ok(eng) => eng,
        Err(std::sync::TryLockError::WouldBlock) => {
            drop(permit);
            return InlineReadOutcome::Fallback(Box::new(stmt), remaining());
        }
        Err(std::sync::TryLockError::Poisoned(_)) => {
            drop(permit);
            metrics.record_query(start.elapsed(), QueryOutcome::Error);
            return InlineReadOutcome::Done(
                query_error_response(&QueryError::EnginePoisoned),
                None,
                None,
            );
        }
    };

    let can_run_inline = unique_point_lookup_target(&stmt).is_some_and(|(table, col)| {
        eng.catalog().is_index_unique(table, col) == Some(true)
            && !eng.catalog().table_has_overflow(table)
    });
    if !can_run_inline {
        drop(eng);
        drop(permit);
        return InlineReadOutcome::Fallback(Box::new(stmt), remaining());
    }

    let _in_flight = metrics.in_flight_guard();
    let res = eng.execute_statement_readonly(stmt);
    drop(eng);
    drop(permit);

    match res {
        Ok(qr) => match query_result_to_message(qr, result_mode) {
            Ok(msg) => {
                metrics.record_query(start.elapsed(), QueryOutcome::Ok);
                InlineReadOutcome::Done(msg, None, None)
            }
            Err(e) => {
                metrics.record_query(start.elapsed(), QueryOutcome::Error);
                InlineReadOutcome::Done(
                    error_response(e.to_string(), ErrorClass::LimitExceeded),
                    None,
                    None,
                )
            }
        },
        Err(QueryError::ReadonlyNeedsWrite) => {
            if engine_read_only {
                metrics.record_query(start.elapsed(), QueryOutcome::Error);
                InlineReadOutcome::Done(readonly_terminal_message(), None, None)
            } else {
                InlineReadOutcome::EscalateDirtyView(remaining())
            }
        }
        Err(e) => {
            let outcome = if matches!(e, QueryError::MemoryLimitExceeded { .. }) {
                QueryOutcome::MemoryLimit
            } else if matches!(e, QueryError::Timeout { .. }) {
                QueryOutcome::Timeout
            } else {
                QueryOutcome::Error
            };
            metrics.record_query(start.elapsed(), outcome);
            InlineReadOutcome::Done(query_error_response(&e), None, None)
        }
    }
}

/// Maximum query text length accepted from the wire (1 MB).
pub(super) const MAX_QUERY_LENGTH: usize = 1024 * 1024;

/// Log a received query with every literal value redacted.
///
/// Query text is user data: `filter .email = "ada@example.com"` would otherwise
/// put a real address into a log that is shipped and retained. We log the
/// literal-free shape plus the plan-cache canonical hash, which is enough to
/// identify the query, correlate repeats, and match it to a cached plan, and
/// carries no values. See [`crate::redact`].
pub(super) fn log_received_query(peer: &str, query: &str, message: &'static str) {
    debug!(
        peer = %peer,
        query_shape = %crate::redact::redact_query_literals(query),
        query_hash = ?crate::redact::query_shape_hash(query),
        query_len = query.len(),
        message
    );
}

/// [`log_received_query`] for the parameterized paths, where the bound values
/// travel outside the text and are never logged at all.
pub(super) fn log_received_query_with_params(
    peer: &str,
    query: &str,
    n_params: usize,
    message: &'static str,
) {
    debug!(
        peer = %peer,
        query_shape = %crate::redact::redact_query_literals(query),
        query_hash = ?crate::redact::query_shape_hash(query),
        query_len = query.len(),
        n_params,
        message
    );
}

/// Execute a query against the engine under the RwLock. Read-only
/// statements acquire `.read()` so concurrent SELECTs can scan in
/// parallel; mutations acquire `.write()`.
///
/// When `principal` is `Some`, the user's role is enforced first: a role
/// without the `Write` permission (i.e. `readonly`) gets a clean
/// "permission denied" error for any non-read statement, before any lock
/// is taken or any engine state is touched.
/// A statement's execution result plus its (not-yet-waited) WAL durability
/// obligation. The ticket is settled by [`finalize_durability`] AFTER the
/// TxGate permit is dropped, so overlapping committers on other connections
/// can share a single fsync (group commit).
type DispatchOutcome = (Result<QueryResult, QueryError>, Option<WalDurabilityTicket>);

/// Execute a mutating statement under the engine write lock with WAL group
/// commit: the commit's fsync obligation is registered (not performed) while
/// the lock is held, then the lock is dropped and the un-waited ticket is
/// returned. The caller must settle the ticket (via [`finalize_durability`])
/// before acknowledging the statement — and must do so with the TxGate
/// permit already released, or committers can never overlap.
fn execute_write_deferred(
    engine: &Arc<RwLock<Engine>>,
    f: impl FnOnce(&mut Engine) -> Result<QueryResult, QueryError>,
) -> DispatchOutcome {
    let mut eng = match engine.write() {
        Ok(eng) => eng,
        Err(_) => return (Err(QueryError::EnginePoisoned), None),
    };
    eng.run_with_deferred_durability(f)
}

struct ParsedPowql {
    query: String,
    can_try_read: bool,
    is_rollback: bool,
    stmt: Mutex<Option<powdb_query::ast::Statement>>,
}

struct ParsedPowqlParams {
    query: String,
    bound: Vec<powdb_query::ast::ParamValue>,
    can_try_read: bool,
    is_rollback: bool,
    stmt: Mutex<Option<powdb_query::ast::Statement>>,
}

fn dispatch_powql_owned(
    engine: &Arc<RwLock<Engine>>,
    query: &str,
    can_try_read: bool,
    is_rollback: bool,
    stmt_slot: &Mutex<Option<powdb_query::ast::Statement>>,
    allow_readonly_escalation: bool,
) -> DispatchOutcome {
    let stmt = stmt_slot.lock().ok().and_then(|mut slot| slot.take());
    if can_try_read {
        let res = {
            let eng = match engine.read() {
                Ok(eng) => eng,
                Err(_) => return (Err(QueryError::EnginePoisoned), None),
            };
            match stmt {
                Some(stmt) => eng.execute_statement_readonly(stmt),
                None => eng.execute_powql_readonly(query),
            }
        };
        match res {
            Ok(r) => return (Ok(r), None),
            Err(QueryError::ReadonlyNeedsWrite) => {
                if !allow_readonly_escalation {
                    return (Err(QueryError::ReadonlyNeedsWrite), None);
                }
            }
            Err(e) => return (Err(e), None),
        }
        return execute_write_deferred(engine, |eng| eng.execute_powql(query));
    }

    if is_rollback {
        let mut eng = match engine.write() {
            Ok(eng) => eng,
            Err(_) => return (Err(QueryError::EnginePoisoned), None),
        };
        return (execute_rollback_preserving_sync_if_needed(&mut eng), None);
    }
    match stmt {
        Some(stmt) => execute_write_deferred(engine, |eng| eng.execute_statement(stmt)),
        None => execute_write_deferred(engine, |eng| eng.execute_powql(query)),
    }
}

fn dispatch_powql_with_params_owned(
    engine: &Arc<RwLock<Engine>>,
    query: &str,
    bound: &[powdb_query::ast::ParamValue],
    can_try_read: bool,
    is_rollback: bool,
    stmt_slot: &Mutex<Option<powdb_query::ast::Statement>>,
    allow_readonly_escalation: bool,
) -> DispatchOutcome {
    let stmt = stmt_slot.lock().ok().and_then(|mut slot| slot.take());
    if can_try_read {
        let res = {
            let eng = match engine.read() {
                Ok(eng) => eng,
                Err(_) => return (Err(QueryError::EnginePoisoned), None),
            };
            match stmt {
                Some(stmt) => eng.execute_statement_readonly(stmt),
                None => eng.execute_powql_readonly_with_params(query, bound),
            }
        };
        match res {
            Ok(r) => return (Ok(r), None),
            Err(QueryError::ReadonlyNeedsWrite) => {
                if !allow_readonly_escalation {
                    return (Err(QueryError::ReadonlyNeedsWrite), None);
                }
            }
            Err(e) => return (Err(e), None),
        }
        return execute_write_deferred(engine, |eng| eng.execute_powql_with_params(query, bound));
    }

    if is_rollback {
        let mut eng = match engine.write() {
            Ok(eng) => eng,
            Err(_) => return (Err(QueryError::EnginePoisoned), None),
        };
        return (execute_rollback_preserving_sync_if_needed(&mut eng), None);
    }
    match stmt {
        Some(stmt) => execute_write_deferred(engine, |eng| eng.execute_statement(stmt)),
        None => execute_write_deferred(engine, |eng| eng.execute_powql_with_params(query, bound)),
    }
}

pub(super) fn dispatch_query(
    engine: &Arc<RwLock<Engine>>,
    query: &str,
    principal: Option<&Principal>,
    allow_readonly_escalation: bool,
) -> DispatchOutcome {
    let stmt_result = parser::parse(query).map_err(|e| e.to_string());
    dispatch_query_parsed(
        engine,
        query,
        &stmt_result,
        principal,
        allow_readonly_escalation,
    )
}

fn dispatch_query_parsed(
    engine: &Arc<RwLock<Engine>>,
    query: &str,
    stmt_result: &Result<powdb_query::ast::Statement, String>,
    principal: Option<&Principal>,
    allow_readonly_escalation: bool,
) -> DispatchOutcome {
    // Role enforcement happens on the parsed AST. Statements that fail to
    // parse fall through — the engine returns the parse error itself and
    // can never execute anything for them.
    if let Ok(stmt) = &stmt_result {
        if let Err(e) = check_statement_permitted(principal, stmt) {
            return (Err(e), None);
        }
    }

    let can_try_read = matches!(&stmt_result, Ok(s) if is_read_only_statement(s));
    if can_try_read {
        let res = {
            let eng = match engine.read() {
                Ok(eng) => eng,
                Err(_) => return (Err(QueryError::EnginePoisoned), None),
            };
            eng.execute_powql_readonly(query)
        };
        match res {
            Ok(r) => return (Ok(r), None),
            Err(QueryError::ReadonlyNeedsWrite) => {
                if !allow_readonly_escalation {
                    return (Err(QueryError::ReadonlyNeedsWrite), None);
                }
                // The caller already owns writer admission, so it is safe to
                // fall through and retry under the engine write lock.
            }
            Err(e) => return (Err(e), None),
        }
    }

    if matches!(
        parsed_transaction_control(stmt_result),
        Some(TransactionControl::Rollback)
    ) {
        let mut eng = match engine.write() {
            Ok(eng) => eng,
            Err(_) => return (Err(QueryError::EnginePoisoned), None),
        };
        return (execute_rollback_preserving_sync_if_needed(&mut eng), None);
    }
    execute_write_deferred(engine, |eng| eng.execute_powql(query))
}

#[cfg(test)]
pub(super) fn dispatch_sql_query(
    engine: &Arc<RwLock<Engine>>,
    query: &str,
    principal: Option<&Principal>,
    allow_readonly_escalation: bool,
) -> DispatchOutcome {
    let stmt_result = sql::parse_sql(query).map_err(|e| e.to_string());
    dispatch_sql_query_parsed(
        engine,
        query,
        &stmt_result,
        principal,
        allow_readonly_escalation,
    )
}

fn dispatch_sql_query_parsed(
    engine: &Arc<RwLock<Engine>>,
    query: &str,
    stmt_result: &Result<powdb_query::ast::Statement, String>,
    principal: Option<&Principal>,
    allow_readonly_escalation: bool,
) -> DispatchOutcome {
    if let Ok(stmt) = &stmt_result {
        if let Err(e) = check_statement_permitted(principal, stmt) {
            return (Err(e), None);
        }
    }

    let can_try_read = matches!(&stmt_result, Ok(s) if is_read_only_statement(s));
    if can_try_read {
        let res = {
            let eng = match engine.read() {
                Ok(eng) => eng,
                Err(_) => return (Err(QueryError::EnginePoisoned), None),
            };
            eng.execute_sql_readonly(query)
        };
        match res {
            Ok(r) => return (Ok(r), None),
            Err(QueryError::ReadonlyNeedsWrite) => {
                if !allow_readonly_escalation {
                    return (Err(QueryError::ReadonlyNeedsWrite), None);
                }
            }
            Err(e) => return (Err(e), None),
        }
    }

    if matches!(
        parsed_transaction_control(stmt_result),
        Some(TransactionControl::Rollback)
    ) {
        let mut eng = match engine.write() {
            Ok(eng) => eng,
            Err(_) => return (Err(QueryError::EnginePoisoned), None),
        };
        return (execute_rollback_preserving_sync_if_needed(&mut eng), None);
    }
    execute_write_deferred(engine, |eng| eng.execute_sql(query))
}

/// Convert a wire parameter into the query-crate [`ParamValue`] used for
/// token-level binding.
fn wire_param_to_value(p: &WireParam) -> powdb_query::ast::ParamValue {
    use powdb_query::ast::ParamValue;
    match p {
        WireParam::Null => ParamValue::Null,
        WireParam::Int(v) => ParamValue::Int(*v),
        WireParam::Float(v) => ParamValue::Float(*v),
        WireParam::Bool(v) => ParamValue::Bool(*v),
        WireParam::Str(s) => ParamValue::Str(s.clone()),
    }
}

/// The terminal error a read-only (snapshot-serving) server returns for a
/// mutating statement, transaction-control frame, or a read that needs a writer
/// (a stale materialized view). The connection stays usable afterward.
fn readonly_terminal_message() -> Message {
    query_error_response(&QueryError::ReadonlyMode)
}

#[cfg(test)]
pub(super) fn classify_query_admission(query: &str) -> AdmissionMode {
    parser::parse(query)
        .map(|stmt| statement_admission(&stmt))
        .unwrap_or(AdmissionMode::Writer)
}

#[cfg(test)]
pub(super) fn classify_sql_admission(query: &str) -> AdmissionMode {
    sql::parse_sql(query)
        .map(|stmt| statement_admission(&stmt))
        .unwrap_or(AdmissionMode::Writer)
}

#[cfg(test)]
pub(super) fn classify_params_admission(query: &str, params: &[WireParam]) -> AdmissionMode {
    let bound: Vec<powdb_query::ast::ParamValue> = params.iter().map(wire_param_to_value).collect();
    parser::parse_with_params(query, &bound)
        .map(|stmt| statement_admission(&stmt))
        .unwrap_or(AdmissionMode::Writer)
}

fn execute_rollback_preserving_sync_if_needed(
    engine: &mut Engine,
) -> Result<QueryResult, QueryError> {
    engine.rollback_transaction_preserving_wal_archive()
}

#[cfg(test)]
pub(super) fn dispatch_query_with_params(
    engine: &Arc<RwLock<Engine>>,
    query: &str,
    params: &[WireParam],
    principal: Option<&Principal>,
    allow_readonly_escalation: bool,
) -> DispatchOutcome {
    let bound: Vec<powdb_query::ast::ParamValue> = params.iter().map(wire_param_to_value).collect();

    // Parse once (with params bound) so role enforcement and read/write
    // classification see exactly the statement that will execute.
    let stmt_result = parser::parse_with_params(query, &bound).map_err(|e| e.to_string());
    dispatch_query_with_bound_params_parsed(
        engine,
        query,
        &bound,
        &stmt_result,
        principal,
        allow_readonly_escalation,
    )
}

/// Parameterized counterpart of [`dispatch_query`]. Routes through the exact
/// same role-enforcement and read/write escalation logic, but binds the
/// `$N` placeholders at the token level via the query crate's
/// `parse_with_params` path. A string parameter can never change the query's
/// shape — it is substituted as a literal token, not interpolated text.
#[cfg(test)]
fn dispatch_query_with_bound_params_parsed(
    engine: &Arc<RwLock<Engine>>,
    query: &str,
    bound: &[powdb_query::ast::ParamValue],
    stmt_result: &Result<powdb_query::ast::Statement, String>,
    principal: Option<&Principal>,
    allow_readonly_escalation: bool,
) -> DispatchOutcome {
    if let Ok(stmt) = &stmt_result {
        if let Err(e) = check_statement_permitted(principal, stmt) {
            return (Err(e), None);
        }
    }

    let can_try_read = matches!(&stmt_result, Ok(s) if is_read_only_statement(s));
    if can_try_read {
        let res = {
            let eng = match engine.read() {
                Ok(eng) => eng,
                Err(_) => return (Err(QueryError::EnginePoisoned), None),
            };
            eng.execute_powql_readonly_with_params(query, bound)
        };
        match res {
            Ok(r) => return (Ok(r), None),
            Err(QueryError::ReadonlyNeedsWrite) => {
                if !allow_readonly_escalation {
                    return (Err(QueryError::ReadonlyNeedsWrite), None);
                }
            }
            Err(e) => return (Err(e), None),
        }
    }

    if matches!(
        parsed_transaction_control(stmt_result),
        Some(TransactionControl::Rollback)
    ) {
        let mut eng = match engine.write() {
            Ok(eng) => eng,
            Err(_) => return (Err(QueryError::EnginePoisoned), None),
        };
        return (execute_rollback_preserving_sync_if_needed(&mut eng), None);
    }
    execute_write_deferred(engine, |eng| eng.execute_powql_with_params(query, bound))
}

/// Reject a frame whose text failed to parse, before the TxGate is touched.
///
/// A statement that executes nothing must acquire nothing. Admission is
/// derived from the parsed AST and fails closed to [`AdmissionMode::Writer`],
/// so routing an unparsable frame into the state machine made it queue for
/// every gate permit (and then the engine write lock) only to have the engine
/// return the same parse error: any principal, including a readonly role,
/// could hold the whole gate by looping on garbage. The error is still
/// counted so `powdb_queries_total{result="error"}` stays truthful.
pub(super) fn parse_failure_response(
    message: &str,
    metrics: &Arc<Metrics>,
    start: Instant,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
) {
    metrics.record_query(start.elapsed(), QueryOutcome::Error);
    (
        query_error_response(&QueryError::Parse(message.to_string())),
        None,
        None,
    )
}

/// Reject a frame the principal's role may not run, before the TxGate is
/// touched.
///
/// Same rule as [`parse_failure_response`], and the same gap it closed: a
/// PARSEABLE write from a readonly role took full writer admission (the whole
/// gate) and queued for the engine write lock before the dispatcher reached
/// [`check_statement_permitted`] and refused it. That variant needs no garbage
/// at all, just `insert T { ... }` from a role without `Write`. Denying here
/// makes the permit acquisition unreachable for a statement that will never
/// execute; the dispatcher still re-checks, so the boundary stays enforced for
/// every non-wire caller.
fn permission_denied_response(
    denied: &QueryError,
    metrics: &Arc<Metrics>,
    start: Instant,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
) {
    metrics.record_query(start.elapsed(), QueryOutcome::Error);
    (query_error_response(denied), None, None)
}

fn mark_owned_transaction_aborted<R>(
    ctx: &QueryContext<'_, R>,
) -> Option<(
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
)>
where
    R: AsyncRead + Unpin,
{
    if ctx.tx_permit.is_none() {
        return None;
    }
    let eng = match ctx.engine.read() {
        Ok(eng) => eng,
        Err(_) => {
            return Some((
                query_error_response(&QueryError::EnginePoisoned),
                None,
                None,
            ));
        }
    };
    eng.mark_transaction_aborted();
    None
}

/// Everything one wire query frame is executed against: the connection's
/// engine handle, the admission gate and the permit it may already hold, the
/// identity it runs as, the budgets it runs under, and the socket it keeps
/// watching while the query runs.
///
/// The three dialect entry points and the state machine they share all need
/// exactly this set, which is why it is a type rather than eleven arguments
/// repeated four times. Passing it by value also encodes the ownership rule
/// the old argument list only implied: a frame is served by one of these at a
/// time, and the connection gets its socket and its permit back when the frame
/// is done with them.
pub(super) struct QueryContext<'a, R> {
    pub(super) engine: Arc<RwLock<Engine>>,
    pub(super) engine_read_only: bool,
    pub(super) tx_gate: TxGate,
    pub(super) tx_permit: &'a mut Option<TxGateHold>,
    pub(super) principal: Option<Principal>,
    pub(super) result_mode: WireResultMode,
    pub(super) query_timeout: Duration,
    pub(super) tx_wait_timeout: Duration,
    pub(super) metrics: &'a Arc<Metrics>,
    pub(super) stream: FrameStream<'a, R>,
}

/// One parsed wire frame plus the routing facts derived from its AST.
///
/// The dialects differ only in how they reach this: PowQL, SQL, and
/// parameterized PowQL each parse their own text and then hand the state
/// machine the same four facts. Keeping them together is what lets the state
/// machine take one frame argument instead of four positional ones whose order
/// nothing but the compiler was checking.
struct ParsedFrame<Inner> {
    /// The dialect's already-parsed frame, shared with the rare dirty-view
    /// retry rather than re-parsed for it.
    query: Arc<Inner>,
    /// Its transaction-control classification, if it is one.
    tx_control: Option<TransactionControl>,
    /// The admission mode a bare (non-transaction) statement takes.
    autocommit_admission: AdmissionMode,
    /// When this frame's execution must have self-terminated by.
    query_deadline: Instant,
}

/// One dispatch of a frame onto the blocking pool: what the closure needs, the
/// budgets that bound it, and the socket its completion races.
pub(super) struct BlockingQuery<'a, R> {
    pub(super) engine: Arc<RwLock<Engine>>,
    pub(super) principal: Option<Principal>,
    pub(super) result_mode: WireResultMode,
    pub(super) query_timeout: Duration,
    pub(super) query_deadline: Instant,
    pub(super) metrics: &'a Arc<Metrics>,
    pub(super) stream: FrameStream<'a, R>,
}

/// Run the shared four-arm transaction-routing state machine for one wire
/// query frame, returning the response plus its un-waited WAL durability
/// ticket. The TxGate permit is managed here and, crucially, is already
/// released (bare statements, commit/rollback) by the time this returns, so
/// the caller's `finalize_durability` wait happens OUTSIDE the gate and
/// overlapping committers can share an fsync.
///
/// The three wire dialects (PowQL, SQL, parameterized PowQL) differ only in
/// how a frame is parsed and dispatched; they share this routing, so a
/// behavior fix (e.g. cancellation rollback parity) lands here exactly once.
/// [`ParsedFrame`] carries the dialect's already-parsed frame and the routing
/// facts derived from it; `dispatch` is the closure that executes it (its
/// `bool` argument is `allow_readonly_escalation`).
async fn run_wire_query_state_machine<Inner, D, R>(
    ctx: QueryContext<'_, R>,
    frame: ParsedFrame<Inner>,
    dispatch: D,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
)
where
    Inner: Send + Sync + 'static,
    D: Fn(Arc<RwLock<Engine>>, Arc<Inner>, Option<Principal>, bool) -> DispatchOutcome
        + Clone
        + Send
        + Sync
        + 'static,
    R: AsyncRead + Unpin,
{
    let QueryContext {
        engine,
        engine_read_only: read_only,
        tx_gate,
        tx_permit,
        principal,
        result_mode,
        query_timeout,
        tx_wait_timeout,
        metrics,
        mut stream,
    } = ctx;
    let ParsedFrame {
        query: parsed_query,
        tx_control,
        autocommit_admission,
        query_deadline,
    } = frame;

    if read_only {
        // Transaction control and any write statement require a writer that does
        // not exist in this mode: return the terminal error without touching the
        // gate or the engine write lock.
        let is_write = tx_control.is_some() || autocommit_admission == AdmissionMode::Writer;
        if is_write {
            return (readonly_terminal_message(), None, None);
        }
    }

    match tx_control {
        Some(TransactionControl::Begin) => {
            if tx_permit.is_some() {
                return (
                    error_response(
                        "cannot begin: a transaction is already active on this connection",
                        ErrorClass::Execution,
                    ),
                    None,
                    None,
                );
            }
            let permit = match acquire_begin_permit(&tx_gate, tx_wait_timeout, metrics).await {
                Ok(permit) => permit,
                Err(response) => return (response, None, None),
            };
            let dispatch_begin = dispatch.clone();
            let (response, ticket, mut termination, _) = run_blocking_query(
                BlockingQuery {
                    engine: engine.clone(),
                    principal: principal.clone(),
                    result_mode,
                    query_timeout,
                    query_deadline,
                    metrics,
                    stream: stream.reborrow(),
                },
                Arc::clone(&parsed_query),
                move |engine, parsed_query, principal| {
                    dispatch_begin(engine, parsed_query, principal, true)
                },
            )
            .await;
            if is_success_response(&response) {
                *tx_permit = Some(permit);
            } else if is_query_cancellation_response(&response) {
                // Parity with the commit/rollback and in-transaction arms: a
                // cancelled begin must not leave the engine's transaction
                // state ownerless. Install the just-acquired permit so the
                // shared rollback helper can undo any transaction the begin
                // opened, then release the permit and close the connection.
                *tx_permit = Some(permit);
                rollback_connection_transaction(engine, principal, tx_permit).await;
                termination = Some(ConnectionTermination::Closed);
            }
            (response, ticket, termination)
        }
        Some(TransactionControl::Commit | TransactionControl::Rollback) => {
            let standalone_permit = if tx_permit.is_none() {
                match acquire_autocommit_permit(
                    &tx_gate,
                    AdmissionMode::Writer,
                    tx_wait_timeout,
                    metrics,
                )
                .await
                {
                    Ok(permit) => Some(permit),
                    Err(response) => return (response, None, None),
                }
            } else {
                None
            };
            let dispatch_commit = dispatch.clone();
            let (response, ticket, mut termination, _) = run_blocking_query_releasing(
                BlockingQuery {
                    engine: engine.clone(),
                    principal: principal.clone(),
                    result_mode,
                    query_timeout,
                    query_deadline,
                    metrics,
                    stream: stream.reborrow(),
                },
                standalone_permit,
                false,
                Arc::clone(&parsed_query),
                move |engine, parsed_query, principal| {
                    dispatch_commit(engine, parsed_query, principal, true)
                },
            )
            .await;
            if is_success_response(&response) {
                // Release the gate BEFORE the caller waits on the commit's
                // ticket: the engine work is done and WAL order is fixed, so
                // another connection's commit can start (and share the fsync)
                // while this one waits.
                tx_permit.take();
            } else if is_query_cancellation_response(&response) {
                rollback_connection_transaction(engine, principal, tx_permit).await;
                termination = Some(ConnectionTermination::Closed);
            }
            (response, ticket, termination)
        }
        None if tx_permit.is_some() => {
            // The transaction takes the whole gate at its FIRST write, not at
            // `begin`: from that point its uncommitted rows are in the heap
            // and no reader may run beside it.
            let writes = autocommit_admission == AdmissionMode::Writer;
            if writes {
                if let Err(response) =
                    upgrade_to_exclusive(&tx_gate, tx_permit, tx_wait_timeout, metrics).await
                {
                    return (response, None, None);
                }
            }
            let retry_engine = Arc::clone(&engine);
            let retry_parsed_query = Arc::clone(&parsed_query);
            let retry_principal = principal.clone();
            let dispatch_in_tx = dispatch.clone();
            let mut out = run_blocking_query(
                BlockingQuery {
                    engine: engine.clone(),
                    principal: principal.clone(),
                    result_mode,
                    query_timeout,
                    query_deadline,
                    metrics,
                    stream: stream.reborrow(),
                },
                Arc::clone(&parsed_query),
                move |engine, parsed_query, principal| {
                    dispatch_in_tx(engine, parsed_query, principal, writes)
                },
            )
            .await;
            if out.3 {
                // A read inside the transaction turned out to need the writer
                // (a stale materialized view). Same rule as a plain write: the
                // gate goes exclusive before anything is written.
                if let Err(response) =
                    upgrade_to_exclusive(&tx_gate, tx_permit, tx_wait_timeout, metrics).await
                {
                    return (response, None, None);
                }
                let dispatch_retry = dispatch.clone();
                out = run_blocking_query(
                    BlockingQuery {
                        engine: retry_engine,
                        principal: retry_principal,
                        result_mode,
                        query_timeout,
                        query_deadline,
                        metrics,
                        stream: stream.reborrow(),
                    },
                    retry_parsed_query,
                    move |engine, parsed_query, principal| {
                        dispatch_retry(engine, parsed_query, principal, true)
                    },
                )
                .await;
            }
            if is_query_cancellation_response(&out.0) {
                rollback_connection_transaction(engine, principal, tx_permit).await;
                out.2 = Some(ConnectionTermination::Closed);
            }
            (out.0, out.1, out.2)
        }
        None => {
            let admission = autocommit_admission;
            // An inline fallback may already have consumed part of the
            // budget. Reader admission and a dirty-view writer retry share
            // the rest, including time spent discovering the dirty view.
            let now = Instant::now();
            let gate_budget = tx_wait_timeout.min(query_deadline.saturating_duration_since(now));
            let gate_deadline = now + gate_budget;
            let permit =
                match acquire_autocommit_permit(&tx_gate, admission, gate_budget, metrics).await {
                    Ok(permit) => permit,
                    Err(response) => return (response, None, None),
                };
            // The parsed AST can be large. Share the first parse with the
            // rare dirty-view retry instead of cloning it on every successful
            // autocommit read.
            let retry_engine = Arc::clone(&engine);
            let retry_parsed_query = Arc::clone(&parsed_query);
            let retry_principal = principal.clone();
            let allow_readonly_escalation = admission == AdmissionMode::Writer;
            let dispatch_first = dispatch.clone();
            let mut out = run_blocking_query_releasing(
                BlockingQuery {
                    engine,
                    principal,
                    result_mode,
                    query_timeout,
                    query_deadline,
                    metrics,
                    stream: stream.reborrow(),
                },
                Some(permit),
                false,
                parsed_query,
                move |engine, parsed_query, principal| {
                    dispatch_first(engine, parsed_query, principal, allow_readonly_escalation)
                },
            )
            .await;
            if read_only && out.3 {
                // A read reached ReadonlyNeedsWrite (e.g. a stale materialized
                // view). There is no writer to escalate to in read-only mode:
                // surface the terminal error telling the operator to refresh
                // before snapshotting, rather than retrying under a writer.
                out.0 = readonly_terminal_message();
                out.3 = false;
            }
            if out.3 {
                let writer_permit = match acquire_autocommit_permit(
                    &tx_gate,
                    AdmissionMode::Writer,
                    gate_deadline.saturating_duration_since(Instant::now()),
                    metrics,
                )
                .await
                {
                    Ok(permit) => permit,
                    Err(response) => return (response, None, None),
                };
                let dispatch_retry = dispatch.clone();
                out = run_blocking_query_releasing(
                    BlockingQuery {
                        engine: retry_engine,
                        principal: retry_principal,
                        result_mode,
                        query_timeout,
                        query_deadline,
                        metrics,
                        stream: stream.reborrow(),
                    },
                    Some(writer_permit),
                    false,
                    retry_parsed_query,
                    move |engine, parsed_query, principal| {
                        dispatch_retry(engine, parsed_query, principal, true)
                    },
                )
                .await;
            }
            (out.0, out.1, out.2)
        }
    }
}

/// Execute one PowQL wire query frame. Thin dialect wrapper over
/// [`execute_wire_query_fast`].
#[cfg(test)]
pub(super) async fn execute_wire_query<R>(
    ctx: QueryContext<'_, R>,
    query: String,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
)
where
    R: AsyncRead + Unpin,
{
    let mut wait_sleep = ReusableSleep::new(ctx.tx_wait_timeout.min(ctx.query_timeout));
    execute_wire_query_fast(
        &ctx.engine,
        ctx.engine_read_only,
        &ctx.tx_gate,
        ctx.tx_permit,
        &ctx.principal,
        ctx.result_mode,
        ctx.query_timeout,
        ctx.tx_wait_timeout,
        ctx.metrics,
        ctx.stream,
        &mut wait_sleep,
        query,
    )
    .await
}

/// Borrowed-context entry point for PowQL wire frames, avoiding per-frame
/// `Arc` clones of `Engine` and `TxGate` and reusing the connection's
/// [`ReusableSleep`] across inline reads and batched writes.
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_wire_query_fast<R>(
    engine: &Arc<RwLock<Engine>>,
    engine_read_only: bool,
    tx_gate: &TxGate,
    tx_permit: &mut Option<TxGateHold>,
    principal: &Option<Principal>,
    result_mode: WireResultMode,
    query_timeout: Duration,
    mut tx_wait_timeout: Duration,
    metrics: &Arc<Metrics>,
    mut stream: FrameStream<'_, R>,
    wait_sleep: &mut ReusableSleep,
    query: String,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
)
where
    R: AsyncRead + Unpin,
{
    let start = Instant::now();
    let query_deadline = start + query_timeout;
    // Parse each frame once for transaction routing, admission, and role
    // enforcement. The engine still canonicalizes/parses as needed for plan
    // cache execution, but the server no longer repeats the same parse in
    // three separate routing helpers before reaching it.
    let mut stmt = match parser::parse(&query) {
        Err(err) => {
            let message = err.to_string();
            if tx_permit.is_some() {
                match engine.read() {
                    Ok(eng) => eng.mark_transaction_aborted(),
                    Err(_) => {
                        return (
                            query_error_response(&QueryError::EnginePoisoned),
                            None,
                            None,
                        );
                    }
                }
            }
            return parse_failure_response(&message, metrics, start);
        }
        Ok(stmt) => {
            if let Err(denied) = check_statement_permitted(principal.as_ref(), &stmt) {
                return permission_denied_response(&denied, metrics, start);
            }
            stmt
        }
    };
    let tx_control = transaction_control(&stmt);
    let autocommit_admission = statement_admission(&stmt);
    if tx_permit.is_none()
        && tx_control.is_none()
        && autocommit_admission == AdmissionMode::Reader
        && unique_point_lookup_target(&stmt).is_some()
    {
        match try_execute_inline_unique_read(
            engine,
            engine_read_only,
            tx_gate,
            stmt,
            result_mode,
            query_timeout,
            query_deadline,
            tx_wait_timeout,
            metrics,
            start,
            wait_sleep,
        )
        .await
        {
            InlineReadOutcome::Done(msg, ticket, term) => return (msg, ticket, term),
            InlineReadOutcome::EscalateDirtyView(remaining) => {
                let writer_permit = match acquire_autocommit_permit(
                    tx_gate,
                    AdmissionMode::Writer,
                    remaining,
                    metrics,
                )
                .await
                {
                    Ok(permit) => permit,
                    Err(response) => return (response, None, None),
                };
                let out = run_blocking_query_releasing(
                    BlockingQuery {
                        engine: Arc::clone(engine),
                        principal: principal.clone(),
                        result_mode,
                        query_timeout,
                        query_deadline,
                        metrics,
                        stream,
                    },
                    Some(writer_permit),
                    false,
                    query,
                    |engine, query, _principal| {
                        execute_write_deferred(&engine, |eng| eng.execute_powql(&query))
                    },
                )
                .await;
                return (out.0, out.1, out.2);
            }
            InlineReadOutcome::Fallback(fallback_stmt, remaining) => {
                tx_wait_timeout = remaining;
                stmt = *fallback_stmt;
            }
        }
    }
    if tx_permit.is_none() && !engine_read_only && tx_control.is_none() && is_batchable_dml(&stmt) {
        let defer_single_ticket = has_buffered_next_frame(&stream);
        if !tx_gate.write_batcher.is_active() {
            if let Ok(permit) = tx_gate.try_acquire_many_owned(tx_gate.permit_count()) {
                let (stmt, permit) = if !defer_single_ticket {
                    match tx_gate
                        .write_batcher
                        .try_execute_direct_inline(
                            engine,
                            stmt,
                            permit,
                            result_mode,
                            query_timeout,
                            query_deadline,
                            metrics,
                            start,
                            stream.reborrow(),
                            wait_sleep,
                        )
                        .await
                    {
                        Ok(done) => return done,
                        Err(fallback) => fallback,
                    }
                } else {
                    (stmt, permit)
                };
                let (resp, ticket, termination, _) = run_blocking_query_releasing(
                    BlockingQuery {
                        engine: Arc::clone(engine),
                        principal: principal.clone(),
                        result_mode,
                        query_timeout,
                        query_deadline,
                        metrics,
                        stream,
                    },
                    Some(permit),
                    !defer_single_ticket,
                    stmt,
                    |engine, stmt, _principal| {
                        execute_write_deferred(&engine, |eng| eng.execute_statement(stmt))
                    },
                )
                .await;
                return (resp, ticket, termination);
            }
        }
        return tx_gate
            .write_batcher
            .execute_batched(
                Arc::clone(engine),
                tx_gate,
                stmt,
                defer_single_ticket,
                result_mode,
                query_timeout,
                query_deadline,
                tx_wait_timeout,
                metrics,
                stream,
                wait_sleep,
            )
            .await;
    }
    let can_try_read = autocommit_admission == AdmissionMode::Reader;
    let is_rollback = tx_control == Some(TransactionControl::Rollback);
    let parsed_query = Arc::new(ParsedPowql {
        query,
        can_try_read,
        is_rollback,
        stmt: Mutex::new(Some(stmt)),
    });
    run_wire_query_state_machine(
        QueryContext {
            engine: Arc::clone(engine),
            engine_read_only,
            tx_gate: tx_gate.clone(),
            tx_permit,
            principal: principal.clone(),
            result_mode,
            query_timeout,
            tx_wait_timeout,
            metrics,
            stream,
        },
        ParsedFrame {
            query: parsed_query,
            tx_control,
            autocommit_admission,
            query_deadline,
        },
        |engine, parsed_query: Arc<ParsedPowql>, _principal: Option<Principal>, allow| {
            dispatch_powql_owned(
                &engine,
                &parsed_query.query,
                parsed_query.can_try_read,
                parsed_query.is_rollback,
                &parsed_query.stmt,
                allow,
            )
        },
    )
    .await
}

pub(super) async fn execute_wire_query_sql<R>(
    ctx: QueryContext<'_, R>,
    query: String,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
)
where
    R: AsyncRead + Unpin,
{
    let start = Instant::now();
    let query_deadline = start + ctx.query_timeout;
    let stmt_result = sql::parse_sql(&query).map_err(|e| e.to_string());
    match &stmt_result {
        Err(message) => {
            if let Some(response) = mark_owned_transaction_aborted(&ctx) {
                return response;
            }
            return parse_failure_response(message, ctx.metrics, start);
        }
        Ok(stmt) => {
            if let Err(denied) = check_statement_permitted(ctx.principal.as_ref(), stmt) {
                return permission_denied_response(&denied, ctx.metrics, start);
            }
        }
    }
    let parsed_query = Arc::new((query, stmt_result));
    let tx_control = parsed_transaction_control(&parsed_query.1);
    let autocommit_admission = parsed_query
        .1
        .as_ref()
        .map(statement_admission)
        .unwrap_or(AdmissionMode::Writer);
    run_wire_query_state_machine(
        ctx,
        ParsedFrame {
            query: parsed_query,
            tx_control,
            autocommit_admission,
            query_deadline,
        },
        |engine,
         parsed_query: Arc<(String, Result<powdb_query::ast::Statement, String>)>,
         principal: Option<Principal>,
         allow| {
            dispatch_sql_query_parsed(
                &engine,
                &parsed_query.0,
                &parsed_query.1,
                principal.as_ref(),
                allow,
            )
        },
    )
    .await
}

#[cfg(test)]
pub(super) async fn execute_wire_query_with_params<R>(
    ctx: QueryContext<'_, R>,
    query: String,
    params: Vec<WireParam>,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
)
where
    R: AsyncRead + Unpin,
{
    let mut wait_sleep = ReusableSleep::new(ctx.tx_wait_timeout.min(ctx.query_timeout));
    execute_wire_query_with_params_fast(
        &ctx.engine,
        ctx.engine_read_only,
        &ctx.tx_gate,
        ctx.tx_permit,
        &ctx.principal,
        ctx.result_mode,
        ctx.query_timeout,
        ctx.tx_wait_timeout,
        ctx.metrics,
        ctx.stream,
        &mut wait_sleep,
        query,
        params,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_wire_query_with_params_fast<R>(
    engine: &Arc<RwLock<Engine>>,
    engine_read_only: bool,
    tx_gate: &TxGate,
    tx_permit: &mut Option<TxGateHold>,
    principal: &Option<Principal>,
    result_mode: WireResultMode,
    query_timeout: Duration,
    mut tx_wait_timeout: Duration,
    metrics: &Arc<Metrics>,
    mut stream: FrameStream<'_, R>,
    wait_sleep: &mut ReusableSleep,
    query: String,
    params: Vec<WireParam>,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
)
where
    R: AsyncRead + Unpin,
{
    let start = Instant::now();
    let query_deadline = start + query_timeout;
    let bound: Vec<powdb_query::ast::ParamValue> = params.iter().map(wire_param_to_value).collect();
    let mut stmt = match parser::parse_with_params(&query, &bound) {
        Err(err) => {
            let message = err.to_string();
            if tx_permit.is_some() {
                match engine.read() {
                    Ok(eng) => eng.mark_transaction_aborted(),
                    Err(_) => {
                        return (
                            query_error_response(&QueryError::EnginePoisoned),
                            None,
                            None,
                        );
                    }
                }
            }
            return parse_failure_response(&message, metrics, start);
        }
        Ok(stmt) => {
            if let Err(denied) = check_statement_permitted(principal.as_ref(), &stmt) {
                return permission_denied_response(&denied, metrics, start);
            }
            stmt
        }
    };
    let tx_control = transaction_control(&stmt);
    let autocommit_admission = statement_admission(&stmt);
    if tx_permit.is_none()
        && tx_control.is_none()
        && autocommit_admission == AdmissionMode::Reader
        && unique_point_lookup_target(&stmt).is_some()
    {
        match try_execute_inline_unique_read(
            engine,
            engine_read_only,
            tx_gate,
            stmt,
            result_mode,
            query_timeout,
            query_deadline,
            tx_wait_timeout,
            metrics,
            start,
            wait_sleep,
        )
        .await
        {
            InlineReadOutcome::Done(msg, ticket, term) => return (msg, ticket, term),
            InlineReadOutcome::EscalateDirtyView(remaining) => {
                let writer_permit = match acquire_autocommit_permit(
                    tx_gate,
                    AdmissionMode::Writer,
                    remaining,
                    metrics,
                )
                .await
                {
                    Ok(permit) => permit,
                    Err(response) => return (response, None, None),
                };
                let out = run_blocking_query_releasing(
                    BlockingQuery {
                        engine: Arc::clone(engine),
                        principal: principal.clone(),
                        result_mode,
                        query_timeout,
                        query_deadline,
                        metrics,
                        stream,
                    },
                    Some(writer_permit),
                    false,
                    (query, bound),
                    |engine, (query, bound), _principal| {
                        execute_write_deferred(&engine, |eng| {
                            eng.execute_powql_with_params(&query, &bound)
                        })
                    },
                )
                .await;
                return (out.0, out.1, out.2);
            }
            InlineReadOutcome::Fallback(fallback_stmt, remaining) => {
                tx_wait_timeout = remaining;
                stmt = *fallback_stmt;
            }
        }
    }
    if tx_permit.is_none() && !engine_read_only && tx_control.is_none() && is_batchable_dml(&stmt) {
        let defer_single_ticket = has_buffered_next_frame(&stream);
        if !tx_gate.write_batcher.is_active() {
            if let Ok(permit) = tx_gate.try_acquire_many_owned(tx_gate.permit_count()) {
                let (stmt, permit) = if !defer_single_ticket {
                    match tx_gate
                        .write_batcher
                        .try_execute_direct_inline(
                            engine,
                            stmt,
                            permit,
                            result_mode,
                            query_timeout,
                            query_deadline,
                            metrics,
                            start,
                            stream.reborrow(),
                            wait_sleep,
                        )
                        .await
                    {
                        Ok(done) => return done,
                        Err(fallback) => fallback,
                    }
                } else {
                    (stmt, permit)
                };
                let (resp, ticket, termination, _) = run_blocking_query_releasing(
                    BlockingQuery {
                        engine: Arc::clone(engine),
                        principal: principal.clone(),
                        result_mode,
                        query_timeout,
                        query_deadline,
                        metrics,
                        stream,
                    },
                    Some(permit),
                    !defer_single_ticket,
                    stmt,
                    |engine, stmt, _principal| {
                        execute_write_deferred(&engine, |eng| eng.execute_statement(stmt))
                    },
                )
                .await;
                return (resp, ticket, termination);
            }
        }
        return tx_gate
            .write_batcher
            .execute_batched(
                Arc::clone(engine),
                tx_gate,
                stmt,
                defer_single_ticket,
                result_mode,
                query_timeout,
                query_deadline,
                tx_wait_timeout,
                metrics,
                stream,
                wait_sleep,
            )
            .await;
    }
    let can_try_read = autocommit_admission == AdmissionMode::Reader;
    let is_rollback = tx_control == Some(TransactionControl::Rollback);
    let parsed_query = Arc::new(ParsedPowqlParams {
        query,
        bound,
        can_try_read,
        is_rollback,
        stmt: Mutex::new(Some(stmt)),
    });
    run_wire_query_state_machine(
        QueryContext {
            engine: Arc::clone(engine),
            engine_read_only,
            tx_gate: tx_gate.clone(),
            tx_permit,
            principal: principal.clone(),
            result_mode,
            query_timeout,
            tx_wait_timeout,
            metrics,
            stream,
        },
        ParsedFrame {
            query: parsed_query,
            tx_control,
            autocommit_admission,
            query_deadline,
        },
        |engine, parsed_query: Arc<ParsedPowqlParams>, _principal: Option<Principal>, allow| {
            dispatch_powql_with_params_owned(
                &engine,
                &parsed_query.query,
                &parsed_query.bound,
                parsed_query.can_try_read,
                parsed_query.is_rollback,
                &parsed_query.stmt,
                allow,
            )
        },
    )
    .await
}

/// A statement's metric sample whose recording is deferred until its WAL
/// durability obligation settles: a Full-mode fsync failure downgrades the
/// client's success reply to an error, and the metrics must tell the same
/// story (and the latency must include the wait the client observed).
pub(super) struct DeferredQueryMetric {
    pub(super) start: Instant,
    pub(super) outcome: QueryOutcome,
    pub(super) exceeded_timeout: bool,
}

/// Durability ticket + the deferred metric of the statement that produced it.
pub(super) type PendingDurability = (WalDurabilityTicket, DeferredQueryMetric);

pub(super) async fn run_blocking_query<T, F, R>(
    ctx: BlockingQuery<'_, R>,
    input: T,
    f: F,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
    bool,
)
where
    T: Send + 'static,
    F: FnOnce(Arc<RwLock<Engine>>, T, Option<Principal>) -> DispatchOutcome + Send + 'static,
    R: AsyncRead + Unpin,
{
    run_blocking_query_releasing(ctx, None, false, input, f).await
}

async fn run_blocking_query_releasing<T, F, R>(
    ctx: BlockingQuery<'_, R>,
    release_permit: Option<OwnedSemaphorePermit>,
    settle_ticket_inline: bool,
    input: T,
    f: F,
) -> (
    Message,
    Option<PendingDurability>,
    Option<ConnectionTermination>,
    bool,
)
where
    T: Send + 'static,
    F: FnOnce(Arc<RwLock<Engine>>, T, Option<Principal>) -> DispatchOutcome + Send + 'static,
    R: AsyncRead + Unpin,
{
    let BlockingQuery {
        engine,
        principal,
        result_mode,
        query_timeout,
        query_deadline,
        metrics,
        stream,
    } = ctx;
    let _in_flight = metrics.in_flight_guard();
    let start = Instant::now();

    // Cooperative cancellation. The blocking closure installs this token for the
    // executor thread; every unbounded executor loop polls it. We give it a
    // deadline of `now + query_timeout` so the query self-terminates even if the
    // async timeout arm below is slow to be scheduled — that is what actually
    // makes the timeout enforceable (a `spawn_blocking` thread cannot be
    // aborted, so before this the timeout arm just awaited the runaway query to
    // completion while it held the engine lock / tx-gate permit).
    let timeout_ms = query_timeout.as_millis().min(u128::from(u64::MAX)) as u64;
    let cancel = Arc::new(powdb_query::cancel::ExecCancel::with_deadline(
        query_deadline,
        timeout_ms,
    ));
    let cancel_task = Arc::clone(&cancel);
    let mut handle = tokio::task::spawn_blocking(move || {
        let _cancel_guard = powdb_query::cancel::install(cancel_task);
        let (mut result, mut ticket) = f(engine, input, principal);
        drop(release_permit);
        if settle_ticket_inline {
            if let Some(t) = ticket.take() {
                if t.wait().is_err() && result.is_ok() {
                    result = Err(QueryError::CommitOutcomeUnknown);
                }
            }
        }
        (result, ticket)
    });
    let mut exceeded_timeout = false;
    let mut termination = None;
    // Set once a frame arrives that is too large for the read-ahead budget.
    // The frame is not refused and not lost: its header stays buffered and
    // the main loop reads the whole thing at the full wire limit as soon as
    // this statement finishes. Read-ahead simply stops for the rest of the
    // statement, exactly as it does when the queue is full.
    let mut read_ahead_over_budget = false;
    let timeout = tokio::time::sleep(query_deadline.saturating_duration_since(Instant::now()));
    tokio::pin!(timeout);
    let join_result = loop {
        tokio::select! {
            biased;
            result = &mut handle => break result,
            _ = &mut timeout => {
                exceeded_timeout = true;
                // Signal the executor to stop at its next cancellation checkpoint,
                // then await the (now promptly returning) handle. The closure
                // returns a typed timeout error and releases the engine lock /
                // tx-gate permit as it unwinds.
                cancel.cancel(powdb_query::cancel::CancelReason::Timeout);
                break handle.await;
            }
            // Read-ahead pauses once the queue is full instead of closing the
            // connection: the frames already queued are served by the
            // batching/main loop as soon as this statement finishes, so a
            // burst of any size completes in order. A client with frames
            // queued here is still connected, so pausing costs no liveness.
            read = read_message_cancel_safe(
                stream.reader,
                stream.buffered,
                stream.pending.remaining_bytes(),
            ), if stream.pending.has_room() && !read_ahead_over_budget => {
                match read {
                    Ok(Some(DecodedWireMessage { message: Message::Disconnect, .. })) => {
                        cancel.cancel(powdb_query::cancel::CancelReason::Disconnect);
                        termination = Some(ConnectionTermination::Closed);
                        break handle.await;
                    }
                    Ok(Some(frame)) => {
                        // Preserve frames that arrive while the blocking query
                        // runs. The normal batching/main-loop path consumes them
                        // in order once execution completes.
                        stream.pending.push_back(frame);
                    }
                    Ok(None) => {
                        cancel.cancel(powdb_query::cancel::CancelReason::Disconnect);
                        termination = Some(ConnectionTermination::Closed);
                        break handle.await;
                    }
                    Err(FrameReadError::OverBudget { .. }) => {
                        read_ahead_over_budget = true;
                    }
                    Err(_) => {
                        cancel.cancel(powdb_query::cancel::CancelReason::Disconnect);
                        termination = Some(ConnectionTermination::ReadError);
                        break handle.await;
                    }
                }
            }
        }
    };

    let (message, ticket, outcome, readonly_needs_write) = match join_result {
        Ok((Ok(result), ticket)) => match query_result_to_message(result, result_mode) {
            Ok(message) => (message, ticket, QueryOutcome::Ok, false),
            Err(e) => (
                error_response(e.to_string(), ErrorClass::LimitExceeded),
                ticket,
                QueryOutcome::Error,
                false,
            ),
        },
        Ok((Err(QueryError::ReadonlyNeedsWrite), ticket)) => {
            if exceeded_timeout {
                (
                    query_error_response(&QueryError::Timeout { timeout_ms }),
                    ticket,
                    QueryOutcome::Timeout,
                    true,
                )
            } else {
                (
                    error_response("query execution error", ErrorClass::Internal),
                    ticket,
                    QueryOutcome::Error,
                    true,
                )
            }
        }
        Ok((Err(e), ticket)) => {
            // A deadline-driven cancellation returns Timeout even when the async
            // timeout arm has not fired yet (the executor self-cancels): treat it
            // as a timeout for metrics either way.
            if matches!(e, QueryError::Timeout { .. }) {
                exceeded_timeout = true;
            }
            let outcome = if matches!(e, QueryError::MemoryLimitExceeded { .. }) {
                QueryOutcome::MemoryLimit
            } else if matches!(e, QueryError::Timeout { .. }) {
                QueryOutcome::Timeout
            } else {
                QueryOutcome::Error
            };
            (query_error_response(&e), ticket, outcome, false)
        }
        Err(e) => (
            error_response(format!("internal error: {e}"), ErrorClass::Internal),
            None,
            QueryOutcome::Error,
            false,
        ),
    };
    let readonly_retry = readonly_needs_write && !exceeded_timeout && termination.is_none();
    match ticket {
        // The statement's durability (and thus its true outcome and the
        // latency the client observes) settles at batch end — defer the
        // metric to the settlement site instead of recording a success that
        // a failed fsync would falsify.
        Some(ticket) => (
            message,
            Some((
                ticket,
                DeferredQueryMetric {
                    start,
                    outcome,
                    exceeded_timeout,
                },
            )),
            termination,
            readonly_retry,
        ),
        None => {
            if !readonly_retry {
                if exceeded_timeout {
                    metrics.record_query(start.elapsed(), QueryOutcome::Timeout);
                } else {
                    metrics.record_query(start.elapsed(), outcome);
                }
            }
            (message, None, termination, readonly_retry)
        }
    }
}

/// Settle a WAL durability ticket off the async path, AFTER the TxGate
/// permit has been dropped — that ordering is what lets committers on other
/// connections append (and share the fsync) while this one waits.
///
/// Returns `None` when the covering fsync succeeded, or `Some(client-facing
/// error message)` when it failed — in which case no statement the ticket
/// covers may be acknowledged as durable. The failure happens after the engine
/// has already returned and may have made in-memory/catalog changes visible, so
/// report the same uncertain-commit guidance the engine uses for synchronous
/// commit failures instead of leaking a retryable-looking fsync detail.
pub(super) async fn settle_durability_ticket(ticket: WalDurabilityTicket) -> Option<String> {
    match tokio::task::spawn_blocking(move || ticket.wait()).await {
        Ok(Ok(())) => None,
        Ok(Err(_)) => Some(QueryError::CommitOutcomeUnknown.to_string()),
        Err(e) => Some(format!("internal error: {e}")),
    }
}

#[tokio::test]
async fn dirty_view_writer_inherits_the_readers_expired_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let gate = super::transaction::new_tx_gate_with_permits(2);
    // Another reader allows the initial read but prevents a writer.
    let _reader = gate.try_acquire_many_owned(1).unwrap();
    let (client, _peer) = tokio::io::duplex(64);
    let budget = Duration::from_millis(5);
    let timeout = Duration::from_secs(60);
    let (response, _, _) = run_wire_query_state_machine(
        QueryContext {
            engine: Arc::new(RwLock::new(Engine::new(dir.path()).unwrap())),
            engine_read_only: false,
            tx_gate: gate,
            tx_permit: &mut None,
            principal: None,
            result_mode: WireResultMode::Native,
            query_timeout: timeout,
            tx_wait_timeout: budget,
            metrics: &Arc::new(Metrics::new()),
            stream: FrameStream {
                reader: &mut tokio::io::BufReader::new(client),
                buffered: &mut Vec::new(),
                pending: &mut Default::default(),
            },
        },
        ParsedFrame {
            query: Arc::new(()),
            tx_control: None,
            autocommit_admission: AdmissionMode::Reader,
            query_deadline: Instant::now() + timeout,
        },
        move |_, _, _, _| {
            std::thread::sleep(budget);
            (Err(QueryError::ReadonlyNeedsWrite), None)
        },
    )
    .await;
    assert!(
        matches!(response, Message::ErrorWithClass { class: ErrorClass::Timeout, message }
        if message.contains("after 0ms"))
    );
}

#[tokio::test]
async fn inline_fallback_cannot_spend_the_gate_budget_twice() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine.execute_powql("type Item { id: int }").unwrap();
    let gate = super::new_tx_gate();
    let metrics = Arc::new(Metrics::new());
    let start = Instant::now() - Duration::from_millis(20);
    let budget = Duration::from_millis(10);
    let query_timeout = Duration::from_secs(60);
    // The inline permit is immediately available but the index is absent.
    // Model an exhausted budget without racing a wall-clock sleep.
    let outcome = try_execute_inline_unique_read(
        &Arc::new(RwLock::new(engine)),
        false,
        &gate,
        parser::parse("Item filter .id = 1").unwrap(),
        WireResultMode::Native,
        query_timeout,
        start + query_timeout,
        budget,
        &metrics,
        start,
        &mut ReusableSleep::new(budget),
    )
    .await;
    let InlineReadOutcome::Fallback(_, remaining) = outcome else {
        panic!("non-indexed read must fall back");
    };
    assert!(remaining.is_zero());
    let _writer = gate.try_acquire_many_owned(gate.permit_count()).unwrap();
    assert!(matches!(
        acquire_autocommit_permit(&gate, AdmissionMode::Reader, remaining, &metrics).await,
        Err(Message::ErrorWithClass {
            class: ErrorClass::Timeout,
            ..
        })
    ));
}
