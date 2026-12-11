//! Runtime plan lowering (unindexed scan fallbacks, conjunction index
//! choice) and EXPLAIN plan-tree formatting.

use crate::planner::{
    extract_single_bound_with_alias, field_name_for_alias, range_scan_for_target,
    try_extract_eq_index_key_with_alias, RangeBound, RangeTarget,
};
use powdb_storage::btree::{BoundedRangeEstimate, IndexStats, DEFAULT_ESTIMATE_WALK_CAP};
use powdb_storage::catalog::{Catalog, LinkKind};
use std::collections::HashSet;

use crate::executor::eval::*;

use super::join::flatten_conjunctions;
use super::*;

/// Lower unindexed `RangeScan` and `IndexScan` nodes to `Filter(SeqScan)`
/// so that all downstream fast paths (count, project+limit, sort+limit,
/// agg, update, delete) continue to fire.
///
/// The planner emits `RangeScan` (for `.age > 30`) and `IndexScan` (for
/// `.email = lit`) speculatively because it has no catalog access. When
/// the column has a B-tree index, those plans are correct. When it
/// doesn't, the executor's fallbacks materialise every matching row with
/// full `decode_row` — bypassing the compiled-predicate fast paths that
/// `Filter(SeqScan)` would trigger. Lowering both speculative leaf kinds
/// also keeps EXPLAIN honest: it prints the plan that actually runs.
///
/// Flatten a top-level `and` chain into its individual conjuncts. A predicate
/// that is not an `and` yields a single-element list.
fn flatten_and<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::BinaryOp(lhs, BinOp::And, rhs) => {
            flatten_and(lhs, out);
            flatten_and(rhs, out);
        }
        other => out.push(other),
    }
}

/// Selectivity kind of an equality index-scan candidate, or `None` when the
/// index does not resolve in the catalog.
/// 0 = unique-index equality, 1 = non-unique-index equality.
fn eq_candidate_kind(catalog: &Catalog, scan: &PlanNode) -> Option<u8> {
    match scan {
        PlanNode::IndexScan { table, column, .. } => match catalog.is_index_unique(table, column) {
            Some(true) => Some(0),
            Some(false) => Some(1),
            None => None,
        },
        PlanNode::ExprIndexScan { table, path, .. } => {
            resolve_expression_index(catalog, table, path).map(|meta| u8::from(!meta.unique))
        }
        _ => None,
    }
}

/// Whether a range candidate's index exists in the catalog.
fn range_candidate_resolves(catalog: &Catalog, scan: &PlanNode) -> bool {
    match scan {
        PlanNode::RangeScan { table, column, .. } => catalog.has_index(table, column),
        PlanNode::ExprRangeScan { table, path, .. } => {
            resolve_expression_index(catalog, table, path).is_some()
        }
        _ => false,
    }
}

/// Estimate returned when an index resolved but its stats did not.
const UNKNOWN_EST: u64 = u64::MAX;

/// Fraction-of-total skew guard. A lone equality whose estimated match count
/// exceeds `total_entries / HOT_DIVISOR` runs faster as a compiled sequential
/// pass (`Filter(SeqScan)`) than chasing random heap fetches for more than half
/// the table.
const HOT_DIVISOR: u64 = 2;

/// Rows above which a lone equality probe is treated as "hot" (not selective).
fn hot_threshold(total_entries: u64) -> u64 {
    total_entries / HOT_DIVISOR
}

#[inline]
fn record_bounded_est(est: BoundedRangeEstimate) -> u64 {
    #[cfg(feature = "testing")]
    crate::executor::work_stats::record_estimate_leaves(est.visited_leaves);
    est.estimated_rows
}

/// Bounded skew-aware estimate of rows an equality probe of `key` returns
/// against plain-column index `(table, column)`. Walks at most a small constant
/// number of B-tree leaves (exact for selective keys) and falls back to O(log N)
/// positional rank for hot keys, so planning never performs a table-sized walk.
fn column_eq_est_bounded(
    catalog: &Catalog,
    table: &str,
    column: &str,
    key: &Expr,
    unique: bool,
) -> u64 {
    let Some(stats) = catalog.index_stats(table, column) else {
        return UNKNOWN_EST;
    };
    if unique {
        return 1;
    }
    match literal_to_value(key) {
        Ok(Value::Empty) => stats.empty_count,
        Ok(value) => catalog
            .index_key_estimate_bounded(table, column, &value, DEFAULT_ESTIMATE_WALK_CAP)
            .map(record_bounded_est)
            .unwrap_or_else(|| eq_est_rows(&stats, false, false)),
        Err(_) => eq_est_rows(&stats, false, false),
    }
}

/// Whether a lone plain-column equality `column = key` is "hot": its literal
/// matches more than half the indexed rows, so a compiled sequential scan beats
/// the index scan. Strictly bounded O(log N + constant leaves).
fn hot_lone_equality(catalog: &Catalog, table: &str, column: &str, key: &Expr) -> bool {
    if catalog.is_index_unique(table, column) != Some(false) {
        return false; // unique, or column not resolvable as an index
    }
    if probes_empty_sentinel(key) {
        return false; // `= null` keeps its existing empty-list semantics
    }
    let Some(stats) = catalog.index_stats(table, column) else {
        return false;
    };
    if literal_to_value(key).is_err() {
        return false; // non-literal (e.g. parameter) probe: leave unchanged
    }
    let est = column_eq_est_bounded(catalog, table, column, key, false);
    est != UNKNOWN_EST && est > hot_threshold(stats.total_entries)
}

/// Bounded skew-aware equality estimate for an expression (JSON-path) index.
fn expr_eq_est_bounded(
    catalog: &Catalog,
    table: &str,
    index_id: u64,
    unique: bool,
    key: &Expr,
) -> u64 {
    let Some(stats) = catalog.expression_index_stats(table, index_id) else {
        return UNKNOWN_EST;
    };
    if unique {
        return 1;
    }
    match literal_to_value(key) {
        Ok(Value::Empty) => stats.empty_count,
        Ok(value) => catalog
            .expression_index_key_estimate_bounded(
                table,
                index_id,
                &value,
                DEFAULT_ESTIMATE_WALK_CAP,
            )
            .map(record_bounded_est)
            .unwrap_or_else(|| eq_est_rows(&stats, false, false)),
        Err(_) => eq_est_rows(&stats, false, false),
    }
}

/// Whether an index probe literal targets the empty / missing / JSON-null
/// sentinel (`Value::Empty`), whose rows live in the tree's separate empty list.
fn probes_empty_sentinel(key: &Expr) -> bool {
    matches!(literal_to_value(key), Ok(Value::Empty))
}

/// Uniform-average fallback when a probe literal is not evaluable at lowering.
fn eq_est_rows(stats: &IndexStats, unique: bool, empty_probe: bool) -> u64 {
    if unique {
        1
    } else if empty_probe {
        stats.empty_count
    } else {
        stats.total_entries / stats.distinct_keys.max(1)
    }
}

/// Bounded row estimate for an equality index scan candidate.
fn eq_candidate_est_bounded(catalog: &Catalog, scan: &PlanNode) -> u64 {
    match scan {
        PlanNode::IndexScan { table, column, key } => {
            let unique = catalog.is_index_unique(table, column) == Some(true);
            column_eq_est_bounded(catalog, table, column, key, unique)
        }
        PlanNode::ExprIndexScan { table, path, key } => {
            match resolve_expression_index(catalog, table, path) {
                Some(meta) => expr_eq_est_bounded(catalog, table, meta.index_id, meta.unique, key),
                None => UNKNOWN_EST,
            }
        }
        _ => UNKNOWN_EST,
    }
}

/// Bounded row estimate for a range scan candidate using O(log N + constant
/// leaves) B-tree counting and positional rank.
fn range_candidate_est_bounded(catalog: &Catalog, scan: &PlanNode) -> u64 {
    match scan {
        PlanNode::RangeScan {
            table,
            column,
            start,
            end,
        } => {
            let Some(stats) = catalog.index_stats(table, column) else {
                return UNKNOWN_EST;
            };
            let start_val = match start {
                Some((expr, inc)) => match literal_to_value(expr) {
                    Ok(v) if !v.is_empty() => Some((v, *inc)),
                    _ => return stats.total_entries,
                },
                None => None,
            };
            let end_val = match end {
                Some((expr, inc)) => match literal_to_value(expr) {
                    Ok(v) if !v.is_empty() => Some((v, *inc)),
                    _ => return stats.total_entries,
                },
                None => None,
            };
            catalog
                .index_range_estimate_bounded(
                    table,
                    column,
                    start_val.as_ref().map(|(v, inc)| (v, *inc)),
                    end_val.as_ref().map(|(v, inc)| (v, *inc)),
                    DEFAULT_ESTIMATE_WALK_CAP,
                )
                .map(record_bounded_est)
                .unwrap_or(stats.total_entries)
        }
        PlanNode::ExprRangeScan {
            table,
            path,
            start,
            end,
        } => {
            let Some(meta) = resolve_expression_index(catalog, table, path) else {
                return UNKNOWN_EST;
            };
            let Some(stats) = catalog.expression_index_stats(table, meta.index_id) else {
                return UNKNOWN_EST;
            };
            let start_val = match start {
                Some((expr, inc)) => match literal_to_value(expr) {
                    Ok(v) if !v.is_empty() => Some((v, *inc)),
                    _ => return stats.total_entries,
                },
                None => None,
            };
            let end_val = match end {
                Some((expr, inc)) => match literal_to_value(expr) {
                    Ok(v) if !v.is_empty() => Some((v, *inc)),
                    _ => return stats.total_entries,
                },
                None => None,
            };
            catalog
                .expression_index_range_estimate_bounded(
                    table,
                    meta.index_id,
                    start_val.as_ref().map(|(v, inc)| (v, *inc)),
                    end_val.as_ref().map(|(v, inc)| (v, *inc)),
                    DEFAULT_ESTIMATE_WALK_CAP,
                )
                .map(record_bounded_est)
                .unwrap_or(stats.total_entries)
        }
        _ => UNKNOWN_EST,
    }
}

/// Surrounding `Sort` / `Limit` / `Offset` context threaded down during
/// lowering so access-path cost estimates account for sort and LIMIT work.
#[derive(Clone, Debug, Default)]
struct SortLimitHint {
    has_sort: bool,
    single_column_sort: bool,
    sort_qualifier: Option<String>,
    sort_column: Option<String>,
    descending: bool,
    limit_plus_offset: Option<u64>,
    offset: u64,
}

impl SortLimitHint {
    fn with_limit(existing: Option<&Self>, limit: u64) -> Self {
        let mut next = existing.cloned().unwrap_or_default();
        next.limit_plus_offset = Some(match next.limit_plus_offset {
            Some(prev) => prev.min(limit.saturating_add(next.offset)),
            None => limit.saturating_add(next.offset),
        });
        next
    }

    fn with_offset(existing: Option<&Self>, offset: u64) -> Self {
        let mut next = existing.cloned().unwrap_or_default();
        next.offset = next.offset.saturating_add(offset);
        if let Some(lim) = next.limit_plus_offset {
            next.limit_plus_offset = Some(lim.saturating_add(offset));
        }
        next
    }

    fn with_sort(existing: Option<&Self>, keys: &[SortKey]) -> Self {
        let mut next = existing.cloned().unwrap_or_default();
        next.has_sort = !keys.is_empty();
        next.single_column_sort = keys.len() == 1;
        if let Some(first) = keys.first() {
            next.descending = first.descending;
            match &first.expr {
                Expr::Field(col) => {
                    next.sort_qualifier = None;
                    next.sort_column = Some(col.clone());
                }
                Expr::QualifiedField { qualifier, field } => {
                    next.sort_qualifier = Some(qualifier.clone());
                    next.sort_column = Some(field.clone());
                }
                _ => {
                    next.sort_qualifier = None;
                    next.sort_column = None;
                }
            }
        }
        next
    }
}

const PROBE_WORK_UNIT: u64 = 4;
const FETCH_WORK_UNIT: u64 = 8;
const RESIDUAL_WORK_UNIT: u64 = 1;

/// Unified bounded work estimate for an indexed access candidate.
///
/// Accounts for B-tree probes, random heap fetches, residual predicate checks,
/// and downstream sort/top-K work. When `ordered_early_stop` holds (an
/// ascending unique-int range scan matching the Sort key with no residual and
/// an active LIMIT), only `min(est, limit)` rows are fetched and sort work is
/// zero.
fn estimate_candidate_work(
    num_probes: u64,
    est: u64,
    has_residual: bool,
    ordered_early_stop: bool,
    sort_limit: Option<&SortLimitHint>,
) -> u64 {
    if est == UNKNOWN_EST {
        return u64::MAX;
    }
    let limit_rows = sort_limit.and_then(|h| h.limit_plus_offset);
    let fetched_rows = if ordered_early_stop {
        est.min(limit_rows.unwrap_or(est)).max(1)
    } else {
        est.max(1)
    };
    let probe_work = num_probes.saturating_mul(PROBE_WORK_UNIT);
    let per_row = FETCH_WORK_UNIT + if has_residual { RESIDUAL_WORK_UNIT } else { 0 };
    let fetch_work = fetched_rows.saturating_mul(per_row);
    let sort_work = if ordered_early_stop {
        0
    } else if let Some(hint) = sort_limit.filter(|h| h.has_sort) {
        let k = hint
            .limit_plus_offset
            .unwrap_or(fetched_rows)
            .min(fetched_rows)
            .max(1);
        let log_k = (64 - k.leading_zeros()) as u64;
        fetched_rows.saturating_mul(log_k)
    } else {
        0
    };
    probe_work
        .saturating_add(fetch_work)
        .saturating_add(sort_work)
}

/// True when `scan` qualifies for `Engine::try_bounded_index_page` under the
/// enclosing `Sort` + `Limit` context (ascending unique-int RangeScan with no
/// residual predicate or offset).
fn candidate_ordered_early_stop(
    catalog: &Catalog,
    scan: &PlanNode,
    alias: Option<&str>,
    has_residual: bool,
    sort_limit: Option<&SortLimitHint>,
) -> bool {
    if alias.is_some() || has_residual {
        return false;
    }
    let Some(hint) = sort_limit else {
        return false;
    };
    if !hint.single_column_sort
        || hint.descending
        || hint.offset > 0
        || hint.limit_plus_offset.is_none()
        || hint.sort_qualifier.is_some()
    {
        return false;
    }
    let PlanNode::RangeScan { table, column, .. } = scan else {
        return false;
    };
    hint.sort_column.as_deref() == Some(column.as_str())
        && catalog.is_index_unique(table, column) == Some(true)
        && column_type(catalog, table, column) == Some(TypeId::Int)
}

/// Declared type of `column` in `table`, if both resolve.
fn column_type(catalog: &Catalog, table: &str, column: &str) -> Option<TypeId> {
    catalog
        .schema(table)?
        .find_column(column)
        .map(|col| col.type_id)
}

/// How an index probe uses its literal, because the two uses do not obey the
/// same coercion rule.
///
/// The reference `Filter(SeqScan)` decides `=` / `!=` with `Value`'s equality,
/// which is strictly typed and has no Int/Float arm, and decides the four
/// relational operators with `Value`'s ordering, which does promote Int to
/// `f64` (`storage::types`). A float bound against an int column is therefore
/// reproducible as an int bound while a float equality probe against the same
/// column is not: the scan answers "no rows" and no key can reproduce that.
///
/// The two range sides are distinguished as well, because the only float
/// literal that can address different keys under the two orders is zero, and
/// whether it does depends on which side of the range it bounds and whether
/// that bound is inclusive. See [`float_key_is_faithful`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbeKind {
    /// The key of an `IndexScan` (`.col = literal`).
    Equality,
    /// The lower side of a `RangeScan` (`.col > literal`, `.col >= literal`).
    LowerBound { inclusive: bool },
    /// The upper side of a `RangeScan` (`.col < literal`, `.col <= literal`).
    UpperBound { inclusive: bool },
}

/// The `i64` a float literal denotes exactly, or `None` when no int bound
/// reproduces it.
///
/// `Value::Ord` compares a stored `Int` against a `Float` literal by widening
/// the STORED int with `as f64`, so an Int-lane bound reproduces that
/// comparison only when no two stored ints straddle the bound after rounding.
/// That fails from `2^53` upward, where the widening stops being injective:
/// `9007199254740993 as f64` is `9007199254740992.0`, so the scan answers
/// `.n <= 9007199254740992.0` true for it while the int bound `<= 9007199254740992`
/// answers false. The limit is therefore exclusive, and it is the magnitude of
/// the STORED values that matters, which is why nothing weaker than rejecting
/// the whole boundary works.
///
/// A fractional value and a non-finite one are rejected rather than rounded,
/// because rounding would move the boundary and silently change which rows
/// match. Negative zero is rejected too: `Value::Ord` uses `total_cmp`, under
/// which `0 as f64` is strictly *greater* than `-0.0`, so `Int(0)` is not the
/// same bound.
fn exact_int_bound(value: f64) -> Option<i64> {
    /// First magnitude at which `i64 as f64` stops being injective.
    const INJECTIVE_LIMIT: f64 = 9_007_199_254_740_992.0;
    if !value.is_finite()
        || value.fract() != 0.0
        || value.abs() >= INJECTIVE_LIMIT
        || (value == 0.0 && value.is_sign_negative())
    {
        return None;
    }
    Some(value as i64)
}

/// Whether a float literal addresses the same float keys under the compiled
/// leaf's IEEE comparison and under the index's total order.
///
/// The compiled float leaf compares with `==` / `<` on `f64`, where `-0.0` and
/// `0.0` are equal; the B-tree orders keys with `total_cmp`, where `-0.0` sorts
/// strictly below `0.0`. Zero is the only finite literal the two orders
/// disagree about, so it is the only one that can lose the index -- and it does
/// not always lose it, because the disagreement is only observable when the
/// pair `{-0.0, +0.0}` is split by the bound.
///
/// Writing `Z` for that pair, IEEE says every member of `Z` equals a zero
/// literal, so the faithful answer includes all of `Z` or none of it. The total
/// order splits `Z` in exactly the four cases below:
///
/// | probe            | literal | total order keeps | IEEE keeps | verdict |
/// |------------------|---------|-------------------|------------|---------|
/// | `> lit`          | `0.0`   | none of `Z`       | none       | keep    |
/// | `>= lit`         | `0.0`   | `+0.0` only       | all        | reject  |
/// | `> lit`          | `-0.0`  | `+0.0` only       | none       | reject  |
/// | `>= lit`         | `-0.0`  | all of `Z`        | all        | keep    |
/// | `< lit`          | `0.0`   | `-0.0` only       | none       | reject  |
/// | `<= lit`         | `0.0`   | all of `Z`        | all        | keep    |
/// | `< lit`          | `-0.0`  | none of `Z`       | none       | keep    |
/// | `<= lit`         | `-0.0`  | `-0.0` only       | all        | reject  |
///
/// which collapses to "the bound is faithful when its inclusivity agrees with
/// the literal's sign bit on the lower side, and disagrees with it on the
/// upper side". An equality probe can never be faithful against a zero: it
/// addresses one of the two keys and IEEE addresses both.
///
/// The narrower rule matters: rejecting every zero outright took `.balance >
/// 0.0` off an index it had always used correctly, turning a bounded B-tree
/// walk into a full sequential scan for the most ordinary filter there is.
///
/// A column that stores neither zero is unaffected either way, so the rule is
/// decided from the literal and the operator alone rather than by walking the
/// index to find out whether a `-0.0` is actually in it: the walk would cost
/// more than the scan it is trying to avoid, and the answer would change under
/// an insert.
fn float_key_is_faithful(value: f64, probe: ProbeKind) -> bool {
    if !value.is_finite() {
        return false;
    }
    if value != 0.0 {
        return true;
    }
    match probe {
        ProbeKind::Equality => false,
        ProbeKind::LowerBound { inclusive } => inclusive == value.is_sign_negative(),
        ProbeKind::UpperBound { inclusive } => inclusive != value.is_sign_negative(),
    }
}

/// Rewrite a plain-column index-key literal into the value the index actually
/// stores for `col_type`, or return `None` when no rewrite makes the indexed
/// lookup equivalent to the reference `Filter(SeqScan)`.
///
/// The reference scan compiles `.col <op> literal` per the column's declared
/// type: a float column promotes an int literal to `f64` (so `.f = 1` matches a
/// stored `1.0`), while a non-float column never matches a float literal under
/// the strict `Value` equality the eval fallback uses. A plain-column B-tree
/// stores keys under the column's type behind a type tag, so a raw `Int(1)` key
/// would miss every `Float(1.0)` row. Coercing the literal here keeps the
/// index-driven path exactly in step with the scan; anything we cannot rewrite
/// without changing the result set is rejected so the caller falls back to the
/// always-correct scan.
///
/// This is the single place that rule lives. Every index probe in the executor
/// -- read, mutation, provenance, readonly -- reads its key out of the plan
/// node this pass produces, so rejecting a key here withdraws the index from
/// all of them at once. Calling it from only some of the lowering arms is what
/// made `.price < 3` answer 0 while `.price < 3 and .id > 0` answered 2.
fn coerce_column_index_key(col_type: TypeId, key: &Expr, probe: ProbeKind) -> Option<Expr> {
    // A `bytes` index cannot answer an ordered comparison at all, whatever the
    // literal says. `Btree::encode_composite_value` writes a four-byte length
    // before the bytes, so index order is length first while the scan orders
    // bytes bytewise: the one-byte key `\xff` sorts before the two-byte key
    // `\x0102` in the index and after it in the scan. A bound built from any
    // literal therefore skipped every stored value of a different length, in
    // silence. Equality is unaffected because the encoding is injective, so an
    // exact key still probes exactly the entries it names.
    if col_type == TypeId::Bytes
        && matches!(
            probe,
            ProbeKind::LowerBound { .. } | ProbeKind::UpperBound { .. }
        )
    {
        return None;
    }
    // A value literal reached this plan through the typed-literal coercion pass
    // (`plan_exec::coerce`), which resolved it against this same column, so it
    // already addresses the stored key lane. Anything else is a mismatch the
    // pass declined to rewrite, and the index is withdrawn as usual.
    if let Expr::ValueLit(value) = key {
        return (value.type_id() == col_type).then(|| key.clone());
    }
    match (key, col_type) {
        // Same-typed literal: the index key already matches the stored key.
        (Expr::Literal(Literal::Int(_)), TypeId::Int) => Some(key.clone()),
        // An int literal against a DateTime column is rejected on purpose,
        // even though the two compare correctly as micros. Index keys are
        // stored byte-encoded behind a type tag (`btree::encode_composite_value`
        // leads with `type_id`), so a probe built from `Literal::Int` lands in
        // the Int lane and cannot match a stored DateTime key: equality found
        // nothing and a range scan matched every entry. `Literal` has no
        // DateTime variant, so this function cannot rewrite the key faithfully,
        // and per the contract above anything we cannot rewrite without
        // changing the result set is rejected so the caller keeps the
        // always-correct `Filter(SeqScan)`. That scan is itself compiled now
        // (see `compiled::build_int_leaf`, which accepts DateTime columns), so
        // the fallback is a fast path rather than a full decode. Using a
        // datetime index needs a real timestamp literal, which belongs with the
        // temporal type work rather than here.
        (Expr::Literal(Literal::Int(_)), TypeId::DateTime) => None,
        // A float literal against a DateTime column is rejected for the same
        // reason, and the scan it falls back to is itself wrong today: `Ord`
        // names an Int/DateTime pair but no Float/DateTime pair, so the two
        // fall to the type-discriminant fallback and every timestamp compares
        // greater than every float. Rejecting the index at least keeps the one
        // wrong answer everywhere instead of two different ones.
        (Expr::Literal(Literal::Float(_)), TypeId::DateTime) => None,
        (Expr::Literal(Literal::Float(v)), TypeId::Float) => {
            float_key_is_faithful(*v, probe).then(|| key.clone())
        }
        (Expr::Literal(Literal::String(_)), TypeId::Str) => Some(key.clone()),
        (Expr::Literal(Literal::Bool(_)), TypeId::Bool) => Some(key.clone()),
        // Int literal into a float column: widen to `f64` ONLY when the
        // widening is exact. The scan rule (`eval::int_f64_cmp`) compares by
        // exact numeric value at every magnitude, so a literal past 2^53 that
        // rounds when widened would make the float-lane probe match keys the
        // scan correctly refuses. Rejecting the index falls back to the scan,
        // which is exact.
        (Expr::Literal(Literal::Int(v)), TypeId::Float) => {
            let widened = *v as f64;
            if crate::executor::eval::int_f64_cmp(*v, widened) != std::cmp::Ordering::Equal {
                return None;
            }
            float_key_is_faithful(widened, probe).then_some(Expr::Literal(Literal::Float(widened)))
        }
        // Float literal into an int column. As a bound this is exact whenever
        // `exact_int_bound` accepts the float. As an equality probe it is
        // conservatively rejected: the scan's exact numeric rule would let an
        // integral float probe the Int lane, but rejecting the index just
        // falls back to that same exact scan, so this stays a perf question,
        // not a correctness one.
        (Expr::Literal(Literal::Float(v)), TypeId::Int) => match probe {
            ProbeKind::LowerBound { .. } | ProbeKind::UpperBound { .. } => {
                exact_int_bound(*v).map(|v| Expr::Literal(Literal::Int(v)))
            }
            ProbeKind::Equality => None,
        },
        // Any other pairing either never matches under the reference semantics
        // or would need a lossy coercion that changes which rows match, so reject.
        _ => None,
    }
}

/// One side of a `RangeScan`: the bounding literal and whether it is inclusive,
/// or `None` for "unbounded on this side".
type RangeBoundExpr = Option<(Expr, bool)>;

/// Which side of a `RangeScan` a bound sits on. The side and the inclusivity
/// together decide whether a zero float literal can probe the index at all
/// (see [`float_key_is_faithful`]), so neither can be dropped on the way in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundSide {
    Lower,
    Upper,
}

/// Coerce one optional range bound to `col_type`. The outer `Option` is the
/// keep/reject signal for the whole candidate; the inner `Option` preserves
/// "no bound on this side".
fn coerce_column_index_bound(
    col_type: TypeId,
    bound: RangeBoundExpr,
    side: BoundSide,
) -> Option<RangeBoundExpr> {
    match bound {
        None => Some(None),
        Some((expr, inclusive)) => {
            let probe = match side {
                BoundSide::Lower => ProbeKind::LowerBound { inclusive },
                BoundSide::Upper => ProbeKind::UpperBound { inclusive },
            };
            coerce_column_index_key(col_type, &expr, probe).map(|expr| Some((expr, inclusive)))
        }
    }
}

/// Rewrite a plain-column `RangeScan`'s bounds for `col_type`, or `None` when
/// either bound cannot faithfully probe the index.
fn coerce_range_bounds(
    catalog: &Catalog,
    table: &str,
    column: &str,
    start: &RangeBoundExpr,
    end: &RangeBoundExpr,
) -> Option<(RangeBoundExpr, RangeBoundExpr)> {
    let col_type = column_type(catalog, table, column)?;
    Some((
        coerce_column_index_bound(col_type, start.clone(), BoundSide::Lower)?,
        coerce_column_index_bound(col_type, end.clone(), BoundSide::Upper)?,
    ))
}

/// Coerce the literal key(s) of a freshly-extracted candidate scan to the
/// driving column's declared type, or return `None` to drop the candidate (the
/// caller then keeps the correct `Filter(SeqScan)`).
///
/// Expression-index (json-path) candidates pass through unchanged. They look
/// scalars up by raw `Value` (`BTree::lookup_all` / `raw_range_rids`), so the
/// type-tag coercion above does not apply to them, but they are not in step
/// with the sequential scan either: the index stores the canonical PJ1 scalar,
/// which normalizes a whole-numbered `3.0` to an integer, so
/// `filter .doc->v = 3` finds a row through the index that the scan does not.
/// A JSON path has no declared type to coerce toward, so that repair belongs
/// with PJ1 canonicalization and the JSON comparison leaf rather than here; the
/// divergence is pinned cell by cell in
/// `tests/cross_type_index_parity.rs::KNOWN_JSON_PATH_DIVERGENCES`.
fn coerce_candidate_keys(catalog: &Catalog, scan: PlanNode) -> Option<PlanNode> {
    match scan {
        PlanNode::IndexScan { table, column, key } => {
            let col_type = column_type(catalog, &table, &column)?;
            let key = coerce_column_index_key(col_type, &key, ProbeKind::Equality)?;
            Some(PlanNode::IndexScan { table, column, key })
        }
        PlanNode::RangeScan {
            table,
            column,
            start,
            end,
        } => {
            let (start, end) = coerce_range_bounds(catalog, &table, &column, &start, &end)?;
            Some(PlanNode::RangeScan {
                table,
                column,
                start,
                end,
            })
        }
        other => Some(other),
    }
}

/// A candidate access path chosen to drive an indexed scan, plus the conjunct
/// indices it consumes (the rest become the residual Filter).
struct ConjunctionCandidate {
    plan: PlanNode,
    consumed: Vec<usize>,
    /// Bounded total work estimate (probes + fetches + residual + sort/LIMIT).
    total_work: u64,
    /// Kind tie-breaker when `total_work` is equal:
    /// 0 = unique eq, 1 = non-unique eq, 2 = range, 3 = IN-list.
    path_rank: u8,
}

/// Only positive membership conjuncts matching `alias` (or bare columns when
/// `alias` is `None`) can use the `IndexMultiScan` rewrite.
fn has_indexed_membership_shape_with_alias(predicate: &Expr, alias: Option<&str>) -> bool {
    match predicate {
        Expr::BinaryOp(left, BinOp::And, right) => {
            has_indexed_membership_shape_with_alias(left, alias)
                || has_indexed_membership_shape_with_alias(right, alias)
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } => {
            field_name_for_alias(expr.as_ref(), alias).is_some()
                && !list.is_empty()
                && list.len() <= 128
        }
        _ => false,
    }
}

#[cfg(test)]
fn has_indexed_membership_shape(predicate: &Expr) -> bool {
    has_indexed_membership_shape_with_alias(predicate, None)
}

/// Extract an eligible `IndexMultiScan` candidate for one `InList` conjunct,
/// returning `(plan, estimated_rows, num_probes)` when bounded, selective, and
/// within the query memory budget.
fn extract_membership_candidate(
    catalog: &Catalog,
    table: &str,
    alias: Option<&str>,
    conjunct: &Expr,
    memory_limit: usize,
) -> Option<(PlanNode, u64, u64)> {
    let Expr::InList {
        expr,
        list,
        negated: false,
    } = conjunct
    else {
        return None;
    };
    let column = field_name_for_alias(expr.as_ref(), alias)?;
    let tbl = catalog.get_table(table)?;
    if list.is_empty() || list.len() > 128 || !tbl.has_index(column) {
        return None;
    }
    let col_type = column_type(catalog, table, column)?;
    let mut keys = Vec::new();
    for key in list {
        if matches!(key, Expr::Null) {
            continue;
        }
        let coerced = coerce_column_index_key(col_type, key, ProbeKind::Equality)?;
        if !keys.contains(&coerced) {
            keys.push(coerced);
        }
    }
    if keys.is_empty() {
        return None;
    }
    let stats = catalog.index_stats(table, column)?;
    let unique = catalog.is_index_unique(table, column) == Some(true);
    let mut estimated_rows = 0u64;
    for key in &keys {
        let est = column_eq_est_bounded(catalog, table, column, key, unique);
        if est >= DEFAULT_ESTIMATE_WALK_CAP as u64 || est == UNKNOWN_EST {
            return None;
        }
        estimated_rows = estimated_rows.saturating_add(est);
    }
    if estimated_rows > (stats.total_entries / 4).max(1) {
        return None;
    }
    let row_bound = powdb_storage::page::PAGE_SIZE
        .saturating_add(
            tbl.schema()
                .columns
                .len()
                .saturating_mul(std::mem::size_of::<Value>()),
        )
        .saturating_add(std::mem::size_of::<Vec<Value>>());
    let materialization_bound = (estimated_rows as usize)
        .saturating_mul(row_bound)
        .saturating_mul(2);
    if materialization_bound > memory_limit / 4 {
        return None;
    }
    let num_probes = keys.len() as u64;
    let scan = PlanNode::IndexMultiScan {
        table: table.into(),
        column: column.to_string(),
        keys,
    };
    Some((scan, estimated_rows, num_probes))
}

/// Lower a `Filter(SeqScan | AliasScan, predicate)` into an indexed scan plus
/// optional `Alias` wrapper and residual `Filter`.
///
/// Compares all eligible equality, range, expression-index, and IN-list
/// candidates by bounded work estimate (including downstream sort/LIMIT work)
/// rather than a hard equality-first tier, while preserving exact alias
/// scoping (`Alias` wrapper + original qualified residual predicates).
fn lower_filtered_scan(
    catalog: &Catalog,
    table: &str,
    alias: Option<&str>,
    predicate: &Expr,
    membership_budget: Option<usize>,
    sort_limit: Option<&SortLimitHint>,
) -> Option<PlanNode> {
    let mut conjuncts: Vec<&Expr> = Vec::new();
    flatten_and(predicate, &mut conjuncts);
    if conjuncts.is_empty() {
        return None;
    }
    // For bare `SeqScan` with a single predicate, the planner already folds
    // single equality (`IndexScan`) and single range (`RangeScan`); only
    // `InList` membership lowering applies to single-conjunct `Filter(SeqScan)`.
    // For `AliasScan`, the planner leaves single predicates inside `Filter`, so
    // all candidate kinds apply from `conjuncts.len() >= 1`.
    let allow_eq_and_range = alias.is_some() || conjuncts.len() >= 2;
    let allow_membership =
        membership_budget.is_some() && has_indexed_membership_shape_with_alias(predicate, alias);
    if !allow_eq_and_range && !allow_membership {
        return None;
    }

    let mut candidates: Vec<ConjunctionCandidate> = Vec::new();

    if allow_eq_and_range {
        // 1. Equality candidates, in conjunct order.
        for (i, conjunct) in conjuncts.iter().enumerate() {
            if let Some(scan) = try_extract_eq_index_key_with_alias(table, alias, conjunct) {
                if let Some(scan) = coerce_candidate_keys(catalog, scan) {
                    if let Some(path_rank) = eq_candidate_kind(catalog, &scan) {
                        let has_residual = conjuncts.len() > 1;
                        if path_rank == 0 {
                            // Unique equality guarantees <= 1 row and wins any
                            // tie on `path_rank`; short-circuit without walking
                            // other candidates' B-trees.
                            let total_work =
                                estimate_candidate_work(1, 1, has_residual, false, sort_limit);
                            candidates.clear();
                            candidates.push(ConjunctionCandidate {
                                plan: scan,
                                consumed: vec![i],
                                total_work,
                                path_rank: 0,
                            });
                            break;
                        }
                        // For a lone aliased non-unique equality, apply the
                        // same skew guard as unaliased `PlanNode::IndexScan`.
                        if conjuncts.len() == 1 {
                            if let PlanNode::IndexScan {
                                table: t,
                                column,
                                key,
                            } = &scan
                            {
                                if hot_lone_equality(catalog, t, column, key) {
                                    continue;
                                }
                            }
                        }
                        let est = eq_candidate_est_bounded(catalog, &scan);
                        let total_work =
                            estimate_candidate_work(1, est, has_residual, false, sort_limit);
                        candidates.push(ConjunctionCandidate {
                            plan: scan,
                            consumed: vec![i],
                            total_work,
                            path_rank,
                        });
                    }
                }
            }
        }
    }

    let has_unique_winner = candidates.first().is_some_and(|c| c.path_rank == 0);

    if allow_eq_and_range && !has_unique_winner {
        // 2. Range candidates: merge first lower and first upper bound per
        // target into one RangeScan / ExprRangeScan. Any extra bound stays in
        // the residual filter.
        let bounds: Vec<(usize, RangeBound)> = conjuncts
            .iter()
            .enumerate()
            .filter_map(|(i, conjunct)| {
                extract_single_bound_with_alias(alias, conjunct).map(|bound| (i, bound))
            })
            .collect();
        let mut seen_targets: Vec<RangeTarget> = Vec::new();
        for (_, (target, _, _)) in &bounds {
            if !seen_targets.contains(target) {
                seen_targets.push(target.clone());
            }
        }
        for target in seen_targets {
            let mut lower: Option<(Expr, bool)> = None;
            let mut lower_idx: Option<usize> = None;
            let mut upper: Option<(Expr, bool)> = None;
            let mut upper_idx: Option<usize> = None;
            for (i, (candidate_target, start, end)) in &bounds {
                if *candidate_target != target {
                    continue;
                }
                if lower.is_none() {
                    if let Some(bound) = start.clone() {
                        lower = Some(bound);
                        lower_idx = Some(*i);
                    }
                }
                if upper.is_none() {
                    if let Some(bound) = end.clone() {
                        upper = Some(bound);
                        upper_idx = Some(*i);
                    }
                }
            }
            if lower.is_none() && upper.is_none() {
                continue;
            }
            let scan = range_scan_for_target(table, target, lower, upper);
            let Some(scan) = coerce_candidate_keys(catalog, scan) else {
                continue;
            };
            if !range_candidate_resolves(catalog, &scan) {
                continue;
            }
            let mut consumed: Vec<usize> = Vec::new();
            if let Some(i) = lower_idx {
                consumed.push(i);
            }
            if let Some(i) = upper_idx {
                if !consumed.contains(&i) {
                    consumed.push(i);
                }
            }
            let has_residual = consumed.len() < conjuncts.len();
            let est = range_candidate_est_bounded(catalog, &scan);
            let ordered_early_stop =
                candidate_ordered_early_stop(catalog, &scan, alias, has_residual, sort_limit);
            let total_work =
                estimate_candidate_work(1, est, has_residual, ordered_early_stop, sort_limit);
            candidates.push(ConjunctionCandidate {
                plan: scan,
                consumed,
                total_work,
                path_rank: 2,
            });
        }
    }

    if allow_membership && !has_unique_winner {
        // 3. IN-list (`IndexMultiScan`) candidates.
        let remaining_budget = mem_budget::remaining(membership_budget.expect("checked above"));
        for (i, conjunct) in conjuncts.iter().enumerate() {
            if let Some((scan, est, num_probes)) =
                extract_membership_candidate(catalog, table, alias, conjunct, remaining_budget)
            {
                let has_residual = conjuncts.len() > 1;
                let total_work =
                    estimate_candidate_work(num_probes, est, has_residual, false, sort_limit);
                candidates.push(ConjunctionCandidate {
                    plan: scan,
                    consumed: vec![i],
                    total_work,
                    path_rank: 3,
                });
            }
        }
    }

    // Rank strictly by bounded work estimate first, then kind tie-breaker
    // (unique eq < non-unique eq < range < IN-list), then build order.
    let winner = candidates
        .into_iter()
        .enumerate()
        .min_by_key(|(build_order, c)| (c.total_work, c.path_rank, *build_order))?
        .1;

    let wrapped_scan = match alias {
        Some(alias) => PlanNode::Alias {
            input: Box::new(winner.plan),
            alias: alias.to_string(),
        },
        None => winner.plan,
    };

    let mut residual: Vec<Expr> = Vec::new();
    for (i, conjunct) in conjuncts.iter().enumerate() {
        if !winner.consumed.contains(&i) {
            residual.push((*conjunct).clone());
        }
    }
    if residual.is_empty() {
        return Some(wrapped_scan);
    }
    let residual_expr = residual
        .into_iter()
        .reduce(|acc, next| Expr::BinaryOp(Box::new(acc), BinOp::And, Box::new(next)))
        .expect("residual is non-empty");
    Some(PlanNode::Filter {
        input: Box::new(wrapped_scan),
        predicate: residual_expr,
    })
}

/// A plan that has been through [`lower_unindexed_scans`] and is therefore safe
/// to execute.
///
/// The planner is pure: it cannot see the catalog, so it emits `IndexScan` and
/// `RangeScan` speculatively and with the literal exactly as it was written.
/// Lowering is what decides whether those probes exist, and what byte lane
/// their literals address. A plan that skips it does not merely run slower, it
/// answers differently: `count(H filter .price < 3)` returned 2 lowered and 0
/// unlowered against the same rows.
///
/// The type exists so that "was this plan lowered?" is answered by the
/// signature rather than by reading the call site. [`LoweredPlan::of`] is the
/// only constructor and it always lowers, so an execution entry point that
/// takes a `&LoweredPlan` cannot be handed raw planner output. Eight subquery
/// materialization sites did exactly that: they planned a statement and passed
/// the result straight to the executor, which is why nesting a fixed predicate
/// one level deep brought the wrong answer back.
///
/// Subtrees are deliberately NOT wrapped. Lowering recurses over the whole
/// tree, so every child of a `LoweredPlan` is itself lowered, and the internal
/// dispatch recursion takes a bare `&PlanNode` for that reason. The type guards
/// the boundary where a plan enters execution, which is the boundary that was
/// actually crossed unchecked.
pub(crate) struct LoweredPlan(PlanNode);

impl LoweredPlan {
    /// Lower `plan` against `catalog`. The only way to build one.
    ///
    /// Lowering is idempotent, so re-lowering an already-lowered plan is a
    /// no-op rather than a second rewrite; `lowering_is_idempotent` in
    /// `tests/cross_type_index_parity.rs` holds that. Idempotence is what lets
    /// the boundary be enforced by construction instead of by auditing which
    /// paths have already lowered.
    pub(crate) fn of(
        catalog: &Catalog,
        plan: &PlanNode,
        query_memory_limit: usize,
    ) -> Result<Self, QueryError> {
        let coerced = super::coerce::coerce_typed_literals(catalog, plan)?;
        Ok(LoweredPlan(lower_unindexed_scans(
            catalog,
            &coerced,
            query_memory_limit,
        )))
    }

    /// Owned counterpart to [`Self::of`]. Avoids deep-cloning `PlanNode::Insert`
    /// (which contains no scan subtrees or predicate literals to rewrite).
    pub(crate) fn from_owned(
        catalog: &Catalog,
        plan: PlanNode,
        query_memory_limit: usize,
    ) -> Result<Self, QueryError> {
        if matches!(plan, PlanNode::Insert { .. }) {
            return Ok(LoweredPlan(plan));
        }
        Self::of(catalog, &plan, query_memory_limit)
    }

    /// The lowered tree, for dispatch.
    pub(crate) fn node(&self) -> &PlanNode {
        &self.0
    }
}

/// This pass runs once per query, before execution.
fn lower_unindexed_scans(
    catalog: &Catalog,
    plan: &PlanNode,
    query_memory_limit: usize,
) -> PlanNode {
    lower_unindexed_scans_impl(catalog, plan, Some(query_memory_limit), None, true)
}

fn lower_unindexed_scans_impl(
    catalog: &Catalog,
    plan: &PlanNode,
    membership_budget: Option<usize>,
    sort_limit: Option<&SortLimitHint>,
    allow_hot_lone_fallback: bool,
) -> PlanNode {
    match plan {
        PlanNode::ExprIndexScan { table, path, .. }
        | PlanNode::ExprRangeScan { table, path, .. }
        | PlanNode::OrderedExprIndexScan { table, path, .. } => {
            if resolve_expression_index(catalog, table, path).is_some() {
                plan.clone()
            } else {
                expression_index_fallback(plan)
                    .expect("expression-index branch always has a fallback")
            }
        }
        PlanNode::RangeScan {
            table,
            column,
            start,
            end,
        } => {
            if let Some(tbl) = catalog.get_table(table) {
                if tbl.has_index(column) {
                    if let Some((start, end)) =
                        coerce_range_bounds(catalog, table, column, start, end)
                    {
                        return PlanNode::RangeScan {
                            table: table.clone(),
                            column: column.clone(),
                            start,
                            end,
                        };
                    }
                }
            }
            let pred = synthesize_range_predicate(column, start, end);
            PlanNode::Filter {
                input: Box::new(PlanNode::SeqScan {
                    table: table.clone(),
                }),
                predicate: pred,
            }
        }
        PlanNode::Filter { input, predicate } => {
            match input.as_ref() {
                PlanNode::SeqScan { table } => {
                    if let Some(lowered) = lower_filtered_scan(
                        catalog,
                        table,
                        None,
                        predicate,
                        membership_budget,
                        sort_limit,
                    ) {
                        return lowered;
                    }
                }
                PlanNode::AliasScan { table, alias } => {
                    if let Some(lowered) = lower_filtered_scan(
                        catalog,
                        table,
                        Some(alias),
                        predicate,
                        membership_budget,
                        sort_limit,
                    ) {
                        return lowered;
                    }
                }
                _ => {}
            }
            PlanNode::Filter {
                input: Box::new(lower_unindexed_scans_impl(
                    catalog,
                    input,
                    membership_budget,
                    None,
                    false,
                )),
                predicate: predicate.clone(),
            }
        }
        PlanNode::Alias { input, alias } => PlanNode::Alias {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
                None,
                allow_hot_lone_fallback,
            )),
            alias: alias.clone(),
        },
        PlanNode::Project { input, fields } => PlanNode::Project {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
                sort_limit.filter(|h| !h.has_sort),
                true,
            )),
            fields: fields.clone(),
        },
        PlanNode::NestedProject { input, fields } => PlanNode::NestedProject {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
                None,
                true,
            )),
            fields: fields.clone(),
        },
        PlanNode::Sort { input, keys } => {
            let next_hint = SortLimitHint::with_sort(sort_limit, keys);
            PlanNode::Sort {
                input: Box::new(lower_unindexed_scans_impl(
                    catalog,
                    input,
                    membership_budget,
                    Some(&next_hint),
                    true,
                )),
                keys: keys.clone(),
            }
        }
        PlanNode::Limit { input, count } => {
            let next_hint =
                literal_limit(count).map(|lim| SortLimitHint::with_limit(sort_limit, lim as u64));
            PlanNode::Limit {
                input: Box::new(lower_unindexed_scans_impl(
                    catalog,
                    input,
                    membership_budget,
                    next_hint.as_ref().or(sort_limit),
                    true,
                )),
                count: count.clone(),
            }
        }
        PlanNode::Offset { input, count } => {
            let next_hint =
                literal_limit(count).map(|off| SortLimitHint::with_offset(sort_limit, off as u64));
            PlanNode::Offset {
                input: Box::new(lower_unindexed_scans_impl(
                    catalog,
                    input,
                    membership_budget,
                    next_hint.as_ref().or(sort_limit),
                    true,
                )),
                count: count.clone(),
            }
        }
        PlanNode::Aggregate {
            input,
            function,
            argument,
            mode,
            provenance_alias,
        } => PlanNode::Aggregate {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
                None,
                true,
            )),
            function: *function,
            argument: argument.clone(),
            mode: *mode,
            provenance_alias: provenance_alias.clone(),
        },
        PlanNode::Distinct { input } => PlanNode::Distinct {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
                None,
                true,
            )),
        },
        PlanNode::GroupBy {
            input,
            keys,
            aggregates,
            having,
        } => PlanNode::GroupBy {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
                None,
                true,
            )),
            keys: keys.clone(),
            aggregates: aggregates.clone(),
            having: having.clone(),
        },
        PlanNode::Update {
            input,
            table,
            assignments,
            returning,
        } => PlanNode::Update {
            input: Box::new(lower_unindexed_scans_impl(catalog, input, None, None, true)),
            table: table.clone(),
            assignments: assignments.clone(),
            returning: *returning,
        },
        PlanNode::Delete {
            input,
            table,
            returning,
        } => PlanNode::Delete {
            input: Box::new(lower_unindexed_scans_impl(catalog, input, None, None, true)),
            table: table.clone(),
            returning: *returning,
        },
        PlanNode::Window { input, windows } => PlanNode::Window {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
                None,
                true,
            )),
            windows: windows.clone(),
        },
        PlanNode::Union { left, right, all } => PlanNode::Union {
            // Independently retained branches must not each spend the same
            // membership-materialization allowance.
            left: Box::new(lower_unindexed_scans_impl(catalog, left, None, None, true)),
            right: Box::new(lower_unindexed_scans_impl(catalog, right, None, None, true)),
            all: *all,
        },
        PlanNode::Explain { input } => PlanNode::Explain {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
                None,
                true,
            )),
        },
        PlanNode::NestedLoopJoin {
            left,
            right,
            on,
            kind,
        } => PlanNode::NestedLoopJoin {
            left: Box::new(lower_unindexed_scans_impl(catalog, left, None, None, true)),
            right: Box::new(lower_unindexed_scans_impl(catalog, right, None, None, true)),
            on: on.clone(),
            kind: *kind,
        },
        PlanNode::IndexScan { table, column, key } => {
            if let Some(tbl) = catalog.get_table(table) {
                let coerced = if tbl.has_index(column) {
                    column_type(catalog, table, column).and_then(|col_type| {
                        coerce_column_index_key(col_type, key, ProbeKind::Equality)
                    })
                } else {
                    None
                };
                if let Some(coerced) = coerced {
                    if !allow_hot_lone_fallback
                        || !hot_lone_equality(catalog, table, column, &coerced)
                    {
                        return PlanNode::IndexScan {
                            table: table.clone(),
                            column: column.clone(),
                            key: coerced,
                        };
                    }
                    return PlanNode::Filter {
                        input: Box::new(PlanNode::SeqScan {
                            table: table.clone(),
                        }),
                        predicate: Expr::BinaryOp(
                            Box::new(Expr::Field(column.clone())),
                            BinOp::Eq,
                            Box::new(key.clone()),
                        ),
                    };
                }
            }
            PlanNode::Filter {
                input: Box::new(PlanNode::SeqScan {
                    table: table.clone(),
                }),
                predicate: Expr::BinaryOp(
                    Box::new(Expr::Field(column.clone())),
                    BinOp::Eq,
                    Box::new(key.clone()),
                ),
            }
        }
        PlanNode::IndexMultiScan {
            table,
            column,
            keys,
        } => {
            if let Some(tbl) = catalog.get_table(table) {
                if tbl.has_index(column) {
                    if let Some(col_type) = column_type(catalog, table, column) {
                        let mut coerced_keys = Vec::with_capacity(keys.len());
                        let mut faithful = true;
                        for key in keys {
                            if let Some(coerced) =
                                coerce_column_index_key(col_type, key, ProbeKind::Equality)
                            {
                                if !coerced_keys.contains(&coerced) {
                                    coerced_keys.push(coerced);
                                }
                            } else {
                                faithful = false;
                                break;
                            }
                        }
                        if faithful && !coerced_keys.is_empty() {
                            return PlanNode::IndexMultiScan {
                                table: table.clone(),
                                column: column.clone(),
                                keys: coerced_keys,
                            };
                        }
                    }
                }
            }
            PlanNode::Filter {
                input: Box::new(PlanNode::SeqScan {
                    table: table.clone(),
                }),
                predicate: Expr::InList {
                    expr: Box::new(Expr::Field(column.clone())),
                    list: keys.clone(),
                    negated: false,
                },
            }
        }
        // Leaf nodes: no children to recurse into.
        _ => plan.clone(),
    }
}

pub(super) fn stored_json_path_expr(
    path: &powdb_storage::stored_json_path::StoredJsonPathV1,
) -> Expr {
    use powdb_storage::stored_json_path::StoredJsonPathSegmentV1;

    Expr::JsonPath {
        base: Box::new(Expr::Field(path.column.clone())),
        segments: path
            .segments
            .iter()
            .map(|segment| match segment {
                StoredJsonPathSegmentV1::Key(key) => PathSeg::Key(key.clone()),
                StoredJsonPathSegmentV1::Index(index) => PathSeg::Index(*index),
            })
            .collect(),
    }
}

pub(super) fn synthesize_expr_range_predicate(
    path: &powdb_storage::stored_json_path::StoredJsonPathV1,
    start: &Option<(Expr, bool)>,
    end: &Option<(Expr, bool)>,
) -> Expr {
    let lower = start.as_ref().map(|(expr, inclusive)| {
        Expr::BinaryOp(
            Box::new(stored_json_path_expr(path)),
            if *inclusive { BinOp::Gte } else { BinOp::Gt },
            Box::new(expr.clone()),
        )
    });
    let upper = end.as_ref().map(|(expr, inclusive)| {
        Expr::BinaryOp(
            Box::new(stored_json_path_expr(path)),
            if *inclusive { BinOp::Lte } else { BinOp::Lt },
            Box::new(expr.clone()),
        )
    });
    match (lower, upper) {
        (Some(lower), Some(upper)) => Expr::BinaryOp(Box::new(lower), BinOp::And, Box::new(upper)),
        (Some(lower), None) => lower,
        (None, Some(upper)) => upper,
        (None, None) => Expr::Literal(Literal::Bool(true)),
    }
}

/// Synthesize a range predicate from RangeScan bounds for the fallback path.
pub(crate) fn synthesize_range_predicate(
    column: &str,
    start: &Option<(Expr, bool)>,
    end: &Option<(Expr, bool)>,
) -> Expr {
    let lower = start.as_ref().map(|(expr, inclusive)| {
        let op = if *inclusive { BinOp::Gte } else { BinOp::Gt };
        Expr::BinaryOp(
            Box::new(Expr::Field(column.to_string())),
            op,
            Box::new(expr.clone()),
        )
    });
    let upper = end.as_ref().map(|(expr, inclusive)| {
        let op = if *inclusive { BinOp::Lte } else { BinOp::Lt };
        Expr::BinaryOp(
            Box::new(Expr::Field(column.to_string())),
            op,
            Box::new(expr.clone()),
        )
    });
    match (lower, upper) {
        (Some(l), Some(u)) => Expr::BinaryOp(Box::new(l), BinOp::And, Box::new(u)),
        (Some(l), None) => l,
        (None, Some(u)) => u,
        (None, None) => Expr::Literal(Literal::Bool(true)),
    }
}

/// Check if a value falls within a range (used in last-resort decoded-row eval).
/// The table a single index-scan node reads, if it is one of the index-scan
/// shapes. Used to confirm a lowered discovery scan targets the mutation's own
/// table before its rids are reused.
pub(super) fn scan_table(scan: &PlanNode) -> Option<&str> {
    match scan {
        PlanNode::IndexScan { table, .. }
        | PlanNode::IndexMultiScan { table, .. }
        | PlanNode::RangeScan { table, .. }
        | PlanNode::ExprIndexScan { table, .. }
        | PlanNode::ExprRangeScan { table, .. } => Some(table),
        _ => None,
    }
}

pub(crate) fn range_matches(
    val: &Value,
    start: &Option<Value>,
    start_inc: bool,
    end: &Option<Value>,
    end_inc: bool,
) -> bool {
    // `null` is excluded from every comparison form (docs/POWQL.md). `Value`
    // orders `Empty` below every other value, so without this guard a range
    // with no lower bound accepts the null rows.
    if val.is_empty() {
        return false;
    }
    // Each bound is tested with the operator it stands for, through the same
    // evaluator a `Filter(SeqScan)` uses. Comparing with `Value`'s own `Ord`
    // instead took its type-discriminant tail arm for an unrelated pair, so an
    // index-driven range accepted rows a scan of the same predicate rejects:
    // a JSON path holding the string "deep" satisfied `> 99.5`.
    if let Some(ref s) = start {
        let op = if start_inc { BinOp::Gte } else { BinOp::Gt };
        if !bound_holds(val, op, s) {
            return false;
        }
    }
    if let Some(ref e) = end {
        let op = if end_inc { BinOp::Lte } else { BinOp::Lt };
        if !bound_holds(val, op, e) {
            return false;
        }
    }
    true
}

fn bound_holds(val: &Value, op: BinOp, bound: &Value) -> bool {
    eval_binop_mode(val, op, bound, CmpMode::Filter) == Value::Bool(true)
}

fn collect_plan_qualifiers(plan: &PlanNode, qualifiers: &mut HashSet<String>) {
    match plan {
        PlanNode::SeqScan { table }
        | PlanNode::IndexScan { table, .. }
        | PlanNode::IndexMultiScan { table, .. }
        | PlanNode::RangeScan { table, .. }
        | PlanNode::ExprIndexScan { table, .. }
        | PlanNode::ExprRangeScan { table, .. }
        | PlanNode::OrderedExprIndexScan { table, .. } => {
            qualifiers.insert(table.clone());
        }
        PlanNode::AliasScan { alias, .. } | PlanNode::Alias { alias, .. } => {
            qualifiers.insert(alias.clone());
        }
        PlanNode::Filter { input, .. }
        | PlanNode::Project { input, .. }
        | PlanNode::Sort { input, .. }
        | PlanNode::Limit { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Aggregate { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::GroupBy { input, .. }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Window { input, .. }
        | PlanNode::Explain { input } => collect_plan_qualifiers(input, qualifiers),
        PlanNode::NestedLoopJoin { left, right, .. } | PlanNode::Union { left, right, .. } => {
            collect_plan_qualifiers(left, qualifiers);
            collect_plan_qualifiers(right, qualifiers);
        }
        _ => {}
    }
}

fn qualified_ref(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::QualifiedField { qualifier, .. } => Some(qualifier),
        _ => None,
    }
}

fn explain_join_strategy(
    left: &PlanNode,
    right: &PlanNode,
    on: Option<&Expr>,
    kind: JoinKind,
) -> &'static str {
    if matches!(kind, JoinKind::Cross) {
        return "nested-loop-bounded";
    }
    let Some(predicate) = on else {
        return "nested-loop-bounded";
    };
    let mut conjunctions = Vec::new();
    flatten_conjunctions(predicate, &mut conjunctions);
    let mut left_qualifiers = HashSet::new();
    let mut right_qualifiers = HashSet::new();
    collect_plan_qualifiers(left, &mut left_qualifiers);
    collect_plan_qualifiers(right, &mut right_qualifiers);

    let has_cross_side_equi = conjunctions.iter().any(|expr| {
        let Expr::BinaryOp(lhs, BinOp::Eq, rhs) = expr else {
            return false;
        };
        let (Some(lhs_q), Some(rhs_q)) = (qualified_ref(lhs), qualified_ref(rhs)) else {
            return false;
        };
        (left_qualifiers.contains(lhs_q) && right_qualifiers.contains(rhs_q))
            || (left_qualifiers.contains(rhs_q) && right_qualifiers.contains(lhs_q))
    });
    if has_cross_side_equi {
        if conjunctions.len() > 1 {
            "hash+residual"
        } else {
            "hash"
        }
    } else {
        "nested-loop-bounded"
    }
}

/// EXPLAIN's word for a link's cardinality, derived from the catalog as it
/// stands right now.
///
/// The cardinality of a link is not a property of the query text: it is
/// `Catalog::derive_link_kind`'s answer about whether the target key carries a
/// unique index, and `alter <Target> add unique .<key>` changes it between one
/// statement and the next. EXPLAIN used to print "to-many link" and "scalar
/// to-one path" as fixed strings taken from the SYNTAX, so it asserted a
/// cardinality it had never checked and could state the opposite of what
/// execution would then do with the same plan.
///
/// `None` for `owner` or an undeclared link name yields "unresolved", which is
/// the honest answer: execution will fail to resolve it too.
fn explain_link_cardinality(catalog: &Catalog, owner: Option<&str>, name: &str) -> &'static str {
    match owner.and_then(|owner| catalog.link_kind(owner, name)) {
        Some(LinkKind::ToOne) => "to-one",
        Some(LinkKind::ToMany) => "to-many",
        None => "unresolved",
    }
}

/// The target type a link resolves to, for walking a multi-hop path.
fn explain_link_target<'a>(
    catalog: &'a Catalog,
    owner: Option<&str>,
    name: &str,
) -> Option<&'a str> {
    Some(catalog.link(owner?, name)?.target_type.as_str())
}

/// EXPLAIN's word for a whole scalar hop chain, walked hop by hop against the
/// catalog exactly as `resolve_scalar_link_field` walks it at execution.
///
/// A scalar path is only legal when every hop is to-one, so one to-many hop
/// anywhere makes the whole path to-many and execution refuses it; an
/// undeclared hop name makes it unresolved and execution refuses it for that
/// reason instead. Both used to print as "scalar to-one path".
fn explain_scalar_link_cardinality(
    catalog: &Catalog,
    owner: Option<&str>,
    links: &[String],
) -> &'static str {
    let mut current = owner;
    let mut saw_to_many = false;
    for name in links {
        match current.and_then(|owner| catalog.link_kind(owner, name)) {
            None => return "unresolved",
            Some(LinkKind::ToMany) => saw_to_many = true,
            Some(LinkKind::ToOne) => {}
        }
        current = explain_link_target(catalog, current, name);
    }
    if saw_to_many {
        "to-many"
    } else {
        "to-one"
    }
}

/// Parent cardinality classification used by `EXPLAIN` to describe which
/// access path `assemble_nested_arrays` selects for a nested child block.
#[derive(Clone, Copy)]
enum NestedParentRows {
    /// Bounded upper-bound estimate of parent keys (from an index scan or LIMIT).
    Bounded(u64),
    /// Unfiltered full scan of the parent table.
    FullScan,
    /// Filtered or compound parent whose runtime key count determines whether
    /// child index probes beat a full child scan.
    FilteredUnknown,
}

fn estimate_parent_rows_for_explain(catalog: &Catalog, plan: &PlanNode) -> NestedParentRows {
    match plan {
        PlanNode::IndexScan { table, column, key } => {
            if catalog.has_index(table, column) {
                let unique = catalog.is_index_unique(table, column) == Some(true);
                let est = column_eq_est_bounded(catalog, table, column, key, unique);
                if est != UNKNOWN_EST {
                    return NestedParentRows::Bounded(est);
                }
            }
            NestedParentRows::FilteredUnknown
        }
        PlanNode::IndexMultiScan {
            table,
            column,
            keys,
        } => {
            if catalog.has_index(table, column) {
                let unique = catalog.is_index_unique(table, column) == Some(true);
                let mut total = 0u64;
                for key in keys {
                    let est = column_eq_est_bounded(catalog, table, column, key, unique);
                    if est == UNKNOWN_EST {
                        return NestedParentRows::FilteredUnknown;
                    }
                    total = total.saturating_add(est);
                }
                return NestedParentRows::Bounded(total);
            }
            NestedParentRows::FilteredUnknown
        }
        PlanNode::RangeScan { table, column, .. } => {
            if catalog.has_index(table, column) {
                let est = range_candidate_est_bounded(catalog, plan);
                if est != UNKNOWN_EST {
                    return NestedParentRows::Bounded(est);
                }
            }
            NestedParentRows::FilteredUnknown
        }
        PlanNode::ExprIndexScan { table, path, key } => {
            if let Some(meta) = resolve_expression_index(catalog, table, path) {
                let est = expr_eq_est_bounded(catalog, table, meta.index_id, meta.unique, key);
                if est != UNKNOWN_EST {
                    return NestedParentRows::Bounded(est);
                }
            }
            NestedParentRows::FilteredUnknown
        }
        PlanNode::Limit { input, count } => {
            let lim = match count {
                Expr::Literal(crate::ast::Literal::Int(v)) if *v >= 0 => Some(*v as u64),
                _ => None,
            };
            match (estimate_parent_rows_for_explain(catalog, input), lim) {
                (NestedParentRows::Bounded(est), Some(n)) => NestedParentRows::Bounded(est.min(n)),
                (_, Some(n)) => NestedParentRows::Bounded(n),
                (other, None) => other,
            }
        }
        PlanNode::Filter { input, .. } => match estimate_parent_rows_for_explain(catalog, input) {
            NestedParentRows::Bounded(est) => NestedParentRows::Bounded(est),
            NestedParentRows::FullScan | NestedParentRows::FilteredUnknown => {
                NestedParentRows::FilteredUnknown
            }
        },
        PlanNode::Alias { input, .. }
        | PlanNode::Sort { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::Project { input, .. } => estimate_parent_rows_for_explain(catalog, input),
        PlanNode::SeqScan { .. } | PlanNode::AliasScan { .. } => NestedParentRows::FullScan,
        _ => NestedParentRows::FilteredUnknown,
    }
}

/// Format the child access path (`IndexProbe` vs `SeqScan`) using the same
/// index-presence and 4x selectivity rule as `Engine::child_index_probe_pays_off`.
fn format_nested_child_access(
    catalog: &Catalog,
    table: &str,
    column: &str,
    parent_rows: NestedParentRows,
) -> (String, NestedParentRows) {
    if !catalog.has_index(table, column) {
        return (
            format!("SeqScan({table})"),
            NestedParentRows::FilteredUnknown,
        );
    }
    let Some(stats) = catalog.index_stats(table, column) else {
        return (
            format!("SeqScan({table})"),
            NestedParentRows::FilteredUnknown,
        );
    };
    if stats.distinct_keys == 0 {
        return (
            format!("IndexProbe({table}.{column})"),
            NestedParentRows::Bounded(0),
        );
    }
    let avg_bucket = stats.total_entries.div_ceil(stats.distinct_keys);
    match parent_rows {
        NestedParentRows::Bounded(n_keys) => {
            let est_fetch = n_keys.saturating_mul(avg_bucket);
            if est_fetch.saturating_mul(4) <= stats.total_entries {
                (
                    format!("IndexProbe({table}.{column})"),
                    NestedParentRows::Bounded(est_fetch),
                )
            } else {
                (
                    format!("SeqScan({table}, index={table}.{column} too broad)"),
                    NestedParentRows::Bounded(est_fetch),
                )
            }
        }
        NestedParentRows::FullScan => (
            format!("SeqScan({table}, index={table}.{column} skipped for full parent scan)"),
            NestedParentRows::FullScan,
        ),
        NestedParentRows::FilteredUnknown => (
            format!("IndexProbe({table}.{column}) if selective else SeqScan({table})"),
            NestedParentRows::FilteredUnknown,
        ),
    }
}

/// Format a `PlanNode` tree as a human-readable, indented text
/// representation. Used by the `EXPLAIN` command.
/// Append one nested projection's EXPLAIN line (and, recursively, its
/// deeper levels) to `out`, indented under the `NestedProject` node.
///
/// `owner` is the type the enclosing scope reads, which is what a link name is
/// resolved against; it is `None` when the parent plan shape is not a plain
/// table scan, in which case execution cannot resolve the link either.
fn format_nested_projection(
    catalog: &Catalog,
    owner: Option<&str>,
    nested: &NestedProjection,
    parent_rows: NestedParentRows,
    depth: usize,
    out: &mut String,
) {
    use std::fmt::Write;
    let indent = "  ".repeat(depth);
    // A block link traversal has placeholder correlation columns until the
    // executor resolves the link from the catalog (the planner never touches
    // the catalog), so show what IS known at plan time: the declared path, and
    // the cardinality the catalog gives that path right now. A block traversal
    // of a to-one link is refused at execution, so printing "to-many link" for
    // one was EXPLAIN contradicting the run it was explaining.
    if let Some(via) = &nested.via_link {
        let cardinality = explain_link_cardinality(catalog, owner, &via.link_name);
        let (access_suffix, child_parent_rows) = if cardinality == "to-many" {
            if let Some(link) = owner.and_then(|o| catalog.link(o, &via.link_name)) {
                let (access, next_rows) = format_nested_child_access(
                    catalog,
                    &link.target_type,
                    &link.target_key,
                    parent_rows,
                );
                (format!(" access={access}"), next_rows)
            } else {
                (String::new(), NestedParentRows::FilteredUnknown)
            }
        } else {
            (String::new(), NestedParentRows::FilteredUnknown)
        };
        let _ = writeln!(
            out,
            "{indent}nested {}: {} link {}.{} (child table + correlation \
             resolved from catalog at execution){}",
            nested.name, cardinality, via.outer_alias, via.link_name, access_suffix
        );
        let child_owner = explain_link_target(catalog, owner, &via.link_name);
        for field in &nested.fields {
            if let NestedField::Nested(inner) = field {
                format_nested_projection(
                    catalog,
                    child_owner,
                    inner,
                    child_parent_rows,
                    depth + 1,
                    out,
                );
            }
        }
        return;
    }
    let parent = if nested.parent_key.contains('.') {
        nested.parent_key.clone()
    } else {
        format!("{}.{}", nested.parent_alias, nested.parent_key)
    };
    let (access, child_parent_rows) =
        format_nested_child_access(catalog, &nested.table, &nested.child_key, parent_rows);
    let _ = write!(
        out,
        "{indent}nested {}: {} as {} on {}.{} = {}",
        nested.name, nested.table, nested.alias, nested.alias, nested.child_key, parent
    );
    if let Some(residual) = &nested.residual {
        let _ = write!(out, " residual={residual:?}");
    }
    if !nested.order.is_empty() {
        let keys: Vec<String> = nested
            .order
            .iter()
            .map(|(column, descending)| {
                format!("{column} {}", if *descending { "desc" } else { "asc" })
            })
            .collect();
        let _ = write!(out, " order [{}]", keys.join(", "));
    }
    let bound = |expr: &Expr| match expr {
        Expr::Literal(crate::ast::Literal::Int(v)) => v.to_string(),
        other => format!("{other:?}"),
    };
    if let Some(limit) = &nested.limit {
        let _ = write!(out, " limit {}", bound(limit));
    }
    if let Some(offset) = &nested.offset {
        let _ = write!(out, " offset {}", bound(offset));
    }
    let _ = writeln!(out, " access={access}");
    // A resolved level names its own child table, and that is what its deeper
    // levels resolve their link names against.
    for field in &nested.fields {
        if let NestedField::Nested(inner) = field {
            format_nested_projection(
                catalog,
                Some(&nested.table),
                inner,
                child_parent_rows,
                depth + 1,
                out,
            );
        }
    }
}

pub(crate) fn format_plan_tree(catalog: &Catalog, plan: &PlanNode, depth: usize) -> String {
    let indent = "  ".repeat(depth);
    match plan {
        PlanNode::SeqScan { table } => format!("{indent}SeqScan table={table}"),
        PlanNode::AliasScan { table, alias } => {
            format!("{indent}AliasScan table={table} alias={alias}")
        }
        PlanNode::Alias { input, alias } => {
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Alias alias={alias}\n{child}")
        }
        PlanNode::IndexScan { table, column, key } => {
            let base = format!("{indent}IndexScan table={table} column={column} key={key:?}");
            match catalog.index_stats(table, column) {
                Some(stats) => {
                    let unique = catalog.is_index_unique(table, column) == Some(true);
                    let est = column_eq_est_bounded(catalog, table, column, key, unique);
                    format!(
                        "{base} est_rows={est} entries={} distinct={}",
                        stats.total_entries, stats.distinct_keys
                    )
                }
                None => base,
            }
        }
        PlanNode::IndexMultiScan {
            table,
            column,
            keys,
        } => {
            let base = format!("{indent}IndexScan table={table} column={column} in_keys={keys:?}");
            match catalog.index_stats(table, column) {
                Some(stats) => {
                    let unique = catalog.is_index_unique(table, column) == Some(true);
                    let est: u64 = keys
                        .iter()
                        .map(|key| column_eq_est_bounded(catalog, table, column, key, unique))
                        .fold(0u64, u64::saturating_add);
                    format!(
                        "{base} est_rows={est} entries={} distinct={}",
                        stats.total_entries, stats.distinct_keys
                    )
                }
                None => base,
            }
        }
        PlanNode::RangeScan {
            table,
            column,
            start,
            end,
        } => {
            let s = match start {
                Some((expr, inc)) => {
                    let op = if *inc { ">=" } else { ">" };
                    format!("{op}{expr:?}")
                }
                None => "unbounded".to_string(),
            };
            let e = match end {
                Some((expr, inc)) => {
                    let op = if *inc { "<=" } else { "<" };
                    format!("{op}{expr:?}")
                }
                None => "unbounded".to_string(),
            };
            format!("{indent}RangeScan table={table} column={column} [{s}, {e}]")
        }
        PlanNode::ExprIndexScan { table, path, key } => {
            let meta = resolve_expression_index(catalog, table, path);
            let index_id = meta
                .as_ref()
                .map(|metadata| metadata.index_id.to_string())
                .unwrap_or_else(|| "unresolved".to_string());
            let base = format!(
                "{indent}ExprIndexScan table={table} path={} index_id={index_id} key={key:?}",
                path.canonical_text()
            );
            match meta.and_then(|m| {
                catalog
                    .expression_index_stats(table, m.index_id)
                    .map(|stats| (m.index_id, m.unique, stats))
            }) {
                Some((index_id, unique, stats)) => {
                    let est = expr_eq_est_bounded(catalog, table, index_id, unique, key);
                    format!(
                        "{base} est_rows={est} entries={} distinct={}",
                        stats.total_entries, stats.distinct_keys
                    )
                }
                None => base,
            }
        }
        PlanNode::ExprRangeScan {
            table,
            path,
            start,
            end,
        } => {
            let index_id = resolve_expression_index(catalog, table, path)
                .map(|metadata| metadata.index_id.to_string())
                .unwrap_or_else(|| "unresolved".to_string());
            format!(
                "{indent}ExprRangeScan table={table} path={} index_id={index_id} start={start:?} end={end:?}",
                path.canonical_text()
            )
        }
        PlanNode::OrderedExprIndexScan {
            table,
            path,
            descending,
            limit,
            offset,
        } => {
            let index_id = resolve_expression_index(catalog, table, path)
                .map(|metadata| metadata.index_id.to_string())
                .unwrap_or_else(|| "unresolved".to_string());
            format!(
                "{indent}OrderedExprIndexScan table={table} path={} index_id={index_id} descending={descending} limit={limit:?} offset={offset:?}",
                path.canonical_text()
            )
        }
        PlanNode::Filter { input, predicate } => {
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Filter predicate={predicate:?}\n{child}")
        }
        PlanNode::Project { input, fields } => {
            let names: Vec<String> = fields
                .iter()
                .map(|f| match &f.alias {
                    Some(a) => format!("{a}: {:?}", f.expr),
                    None => format!("{:?}", f.expr),
                })
                .collect();
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Project fields=[{}]\n{child}", names.join(", "))
        }
        PlanNode::NestedProject { input, fields } => {
            let names: Vec<String> = fields
                .iter()
                .map(|f| match f {
                    NestedProjectField::Plain(field) => match &field.alias {
                        Some(a) => format!("{a}: {:?}", field.expr),
                        None => format!("{:?}", field.expr),
                    },
                    NestedProjectField::Nested(nested) => nested.name.clone(),
                    NestedProjectField::Link(link) => link.name.clone(),
                })
                .collect();
            let mut out = format!("{indent}NestedProject fields=[{}]\n", names.join(", "));
            // The type the link names hang off. Execution resolves them against
            // the parent scan's table, so EXPLAIN has to use the same one or it
            // is describing a different query.
            let owner = scan_source_table(input);
            let parent_rows = estimate_parent_rows_for_explain(catalog, input);
            for f in fields {
                match f {
                    NestedProjectField::Nested(nested) => {
                        format_nested_projection(
                            catalog,
                            owner,
                            nested,
                            parent_rows,
                            depth + 1,
                            &mut out,
                        );
                    }
                    NestedProjectField::Link(link) => {
                        // The hop TARGETS are still resolved at execution (the
                        // planner never touches the catalog), so the path is
                        // printed as declared. The cardinality is not left to
                        // the syntax though: it is derived per hop from index
                        // uniqueness right here, because a path spelled as a
                        // scalar is only a to-one path if the catalog says so,
                        // and printing "scalar to-one path" for a chain
                        // execution is about to reject as to-many made EXPLAIN
                        // disagree with the run it described.
                        let pad = "  ".repeat(depth + 1);
                        out.push_str(&format!(
                            "{pad}link {}: scalar {} path {}.{}.{} \
                             (hops [{}] -> column {}; targets resolved from \
                             catalog at execution)\n",
                            link.name,
                            explain_scalar_link_cardinality(catalog, owner, &link.links),
                            link.outer_alias,
                            link.links.join("."),
                            link.column,
                            link.links.join(", "),
                            link.column
                        ));
                    }
                    NestedProjectField::Plain(_) => {}
                }
            }
            out.push_str(&format_plan_tree(catalog, input, depth + 1));
            out
        }
        PlanNode::Sort { input, keys } => {
            let ks: Vec<String> = keys
                .iter()
                .map(|k| {
                    let expr = expression_output_name(&k.expr);
                    if k.descending {
                        format!("{expr} desc")
                    } else {
                        expr
                    }
                })
                .collect();
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Sort keys=[{}]\n{child}", ks.join(", "))
        }
        PlanNode::Limit { input, count } => {
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Limit count={count:?}\n{child}")
        }
        PlanNode::Offset { input, count } => {
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Offset count={count:?}\n{child}")
        }
        PlanNode::Aggregate {
            input,
            function,
            argument,
            mode,
            provenance_alias: _,
        } => {
            let argument = argument
                .as_ref()
                .map(expression_output_name)
                .unwrap_or_else(|| "*".to_string());
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Aggregate fn={function:?} mode={mode:?} argument={argument}\n{child}")
        }
        PlanNode::NestedLoopJoin {
            left,
            right,
            on,
            kind,
        } => {
            let left_child = format_plan_tree(catalog, left, depth + 1);
            let right_child = format_plan_tree(catalog, right, depth + 1);
            let on_str = match on {
                Some(pred) => format!("{pred:?}"),
                None => "none".to_string(),
            };
            let strategy = explain_join_strategy(left, right, on.as_ref(), *kind);
            format!(
                "{indent}NestedLoopJoin kind={kind:?} strategy={strategy} on={on_str}\n{left_child}\n{right_child}"
            )
        }
        PlanNode::Distinct { input } => {
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Distinct\n{child}")
        }
        PlanNode::GroupBy {
            input,
            keys,
            aggregates,
            having,
        } => {
            let agg_strs: Vec<String> = aggregates
                .iter()
                .map(|a| {
                    format!(
                        "{:?}({}) mode={:?} as {}",
                        a.function,
                        expression_output_name(&a.argument),
                        a.mode,
                        a.output_name
                    )
                })
                .collect();
            let having_str = match having {
                Some(h) => format!(" having={h:?}"),
                None => String::new(),
            };
            let key_strs: Vec<String> = keys.iter().map(|k| k.output_name()).collect();
            let child = format_plan_tree(catalog, input, depth + 1);
            format!(
                "{indent}GroupBy keys=[{}] aggs=[{}]{having_str}\n{child}",
                key_strs.join(", "),
                agg_strs.join(", "),
            )
        }
        PlanNode::Insert { table, rows, .. } => {
            let cols: Vec<&str> = rows
                .first()
                .map(|r| r.iter().map(|a| a.field.as_str()).collect())
                .unwrap_or_default();
            format!(
                "{indent}Insert table={table} rows={} cols=[{}]",
                rows.len(),
                cols.join(", ")
            )
        }
        PlanNode::Upsert {
            table,
            key_column,
            assignments,
            on_conflict,
        } => {
            let cols: Vec<&str> = assignments.iter().map(|a| a.field.as_str()).collect();
            let conflict_cols: Vec<&str> = on_conflict.iter().map(|a| a.field.as_str()).collect();
            if conflict_cols.is_empty() {
                format!(
                    "{indent}Upsert table={table} key={key_column} cols=[{}]",
                    cols.join(", ")
                )
            } else {
                format!(
                    "{indent}Upsert table={table} key={key_column} cols=[{}] on_conflict=[{}]",
                    cols.join(", "),
                    conflict_cols.join(", ")
                )
            }
        }
        PlanNode::Update {
            input,
            table,
            assignments,
            returning,
        } => {
            let cols: Vec<&str> = assignments.iter().map(|a| a.field.as_str()).collect();
            let child = format_plan_tree(catalog, input, depth + 1);
            let ret = if *returning { " returning" } else { "" };
            format!(
                "{indent}Update table={table} set=[{}]{ret}\n{child}",
                cols.join(", ")
            )
        }
        PlanNode::Delete {
            input,
            table,
            returning,
        } => {
            let child = format_plan_tree(catalog, input, depth + 1);
            let ret = if *returning { " returning" } else { "" };
            format!("{indent}Delete table={table}{ret}\n{child}")
        }
        PlanNode::CreateTable { name, fields, .. } => {
            let fs: Vec<String> = fields
                .iter()
                .map(|f| {
                    let mut mods = String::new();
                    if f.required {
                        mods.push_str(" required");
                    }
                    if f.unique {
                        mods.push_str(" unique");
                    }
                    format!("{}: {}{mods}", f.name, f.type_name)
                })
                .collect();
            format!("{indent}CreateTable name={name} fields=[{}]", fs.join(", "))
        }
        PlanNode::CreateLink {
            owner,
            name,
            target,
            local_key,
            target_key,
        } => {
            format!("{indent}CreateLink {owner}.{name} -> {target} on {local_key} = {target_key}")
        }
        PlanNode::DropLink { owner, name, .. } => {
            format!("{indent}DropLink {owner}.{name}")
        }
        PlanNode::AlterTable { table, action } => {
            format!("{indent}AlterTable table={table} action={action:?}")
        }
        PlanNode::DropTable { name, .. } => format!("{indent}DropTable name={name}"),
        PlanNode::CreateView { name, .. } => format!("{indent}CreateView name={name}"),
        PlanNode::RefreshView { name } => format!("{indent}RefreshView name={name}"),
        PlanNode::DropView { name, .. } => format!("{indent}DropView name={name}"),
        PlanNode::ListTypes => format!("{indent}ListTypes"),
        PlanNode::Describe { table } => format!("{indent}Describe table={table}"),
        PlanNode::ListLinks => format!("{indent}ListLinks"),
        PlanNode::Window { input, windows } => {
            let ws: Vec<String> = windows
                .iter()
                .map(|w| format!("{:?} as {}", w.function, w.output_name))
                .collect();
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Window fns=[{}]\n{child}", ws.join(", "))
        }
        PlanNode::Union { left, right, all } => {
            let kind = if *all { "UNION ALL" } else { "UNION" };
            let left_child = format_plan_tree(catalog, left, depth + 1);
            let right_child = format_plan_tree(catalog, right, depth + 1);
            format!("{indent}{kind}\n{left_child}\n{right_child}")
        }
        PlanNode::Explain { input } => {
            let child = format_plan_tree(catalog, input, depth + 1);
            format!("{indent}Explain\n{child}")
        }
        PlanNode::Begin => format!("{indent}Begin"),
        PlanNode::Commit => format!("{indent}Commit"),
        PlanNode::Rollback => format!("{indent}Rollback"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn membership_shape_gate_only_accepts_eligible_and_conjuncts() {
        let equality = Expr::BinaryOp(
            Box::new(Expr::Field("id".into())),
            BinOp::Eq,
            Box::new(Expr::Literal(Literal::Int(1))),
        );
        let membership = Expr::InList {
            expr: Box::new(Expr::Field("key".into())),
            list: vec![Expr::Literal(Literal::Int(1))],
            negated: false,
        };
        assert!(!has_indexed_membership_shape(&equality));
        assert!(!has_indexed_membership_shape(&Expr::BinaryOp(
            Box::new(equality.clone()),
            BinOp::And,
            Box::new(equality.clone()),
        )));
        assert!(has_indexed_membership_shape(&membership));
        for (left, right) in [
            (membership.clone(), equality.clone()),
            (equality.clone(), membership.clone()),
        ] {
            assert!(has_indexed_membership_shape(&Expr::BinaryOp(
                Box::new(equality.clone()),
                BinOp::And,
                Box::new(Expr::BinaryOp(Box::new(left), BinOp::And, Box::new(right))),
            )));
        }
        assert!(!has_indexed_membership_shape(&Expr::BinaryOp(
            Box::new(equality),
            BinOp::Or,
            Box::new(membership.clone()),
        )));
        assert!(!has_indexed_membership_shape(&Expr::UnaryOp(
            UnaryOp::Not,
            Box::new(membership),
        )));
        for (expr, length, negated) in [
            (Expr::Field("key".into()), 0, false),
            (Expr::Field("key".into()), 129, false),
            (Expr::Field("key".into()), 1, true),
            (
                Expr::QualifiedField {
                    qualifier: "t".into(),
                    field: "key".into(),
                },
                1,
                false,
            ),
        ] {
            assert!(!has_indexed_membership_shape(&Expr::InList {
                expr: Box::new(expr),
                list: vec![Expr::Literal(Literal::Int(1)); length],
                negated,
            }));
        }
    }

    #[test]
    fn membership_mutations_do_not_use_generic_rid_matching() {
        for body_len in [128, 12_000] {
            let dir = tempfile::tempdir().unwrap();
            let mut engine = crate::executor::Engine::new(dir.path()).unwrap();
            engine
                .execute_powql(
                    "type MembershipMutation { required unique id: int, key: str, body: str }",
                )
                .unwrap();
            for id in 0..100 {
                engine
                    .catalog_mut()
                    .get_table_mut("MembershipMutation")
                    .unwrap()
                    .insert(&vec![
                        Value::Int(id),
                        Value::Str(format!("k{}", id % 20)),
                        Value::Str("x".repeat(body_len)),
                    ])
                    .unwrap();
            }
            engine
                .execute_powql("alter MembershipMutation add index .key")
                .unwrap();
            if body_len == 128 {
                let read_plan = engine
                    .execute_powql(
                        r#"explain MembershipMutation filter .key in ("k1", "k3", "k1") { .id }"#,
                    )
                    .unwrap();
                let text = format!("{read_plan:?}");
                assert!(text.contains("IndexScan"));
                assert!(!text.contains("SeqScan"));
            }
            super::super::reset_generic_rid_match_calls();
            engine.execute_powql(r#"MembershipMutation filter .key in ("k1", "k3", "k1") update { body := "changed" }"#).unwrap();
            assert_eq!(super::super::generic_rid_match_calls(), 0);
            assert!(matches!(
                engine
                    .execute_powql(r#"count(MembershipMutation filter .body = "changed")"#)
                    .unwrap(),
                crate::result::QueryResult::Scalar(Value::Int(10))
            ));
            super::super::reset_generic_rid_match_calls();
            engine
                .execute_powql(r#"MembershipMutation filter .key in ("k2", "k4", "k2") delete"#)
                .unwrap();
            assert_eq!(super::super::generic_rid_match_calls(), 0);
            assert!(matches!(
                engine.execute_powql("count(MembershipMutation)").unwrap(),
                crate::result::QueryResult::Scalar(Value::Int(90))
            ));
        }
    }

    use super::*;

    #[test]
    fn selective_range_work_beats_hot_non_unique_equality() {
        let hot_eq = estimate_candidate_work(1, 50_000, true, false, None);
        let selective_range = estimate_candidate_work(1, 20, true, false, None);
        assert!(
            selective_range < hot_eq,
            "selective range ({selective_range}) must beat hot eq ({hot_eq})"
        );
    }

    #[test]
    fn ordered_early_stop_with_limit_bounds_work_below_unsorted_scan() {
        let hint = SortLimitHint {
            has_sort: true,
            single_column_sort: true,
            sort_qualifier: None,
            sort_column: Some("id".into()),
            descending: false,
            limit_plus_offset: Some(10),
            offset: 0,
        };
        let early_stop = estimate_candidate_work(1, 50_000, false, true, Some(&hint));
        let unsorted = estimate_candidate_work(1, 50_000, false, false, Some(&hint));
        let moderate_eq = estimate_candidate_work(1, 500, true, false, Some(&hint));
        assert!(early_stop < unsorted);
        assert!(early_stop < moderate_eq);
    }

    #[test]
    fn membership_shape_gate_accepts_matching_alias_and_rejects_mismatched_alias() {
        let qualified = Expr::InList {
            expr: Box::new(Expr::QualifiedField {
                qualifier: "t0".into(),
                field: "k".into(),
            }),
            list: vec![Expr::Literal(Literal::Int(1))],
            negated: false,
        };
        assert!(!has_indexed_membership_shape_with_alias(&qualified, None));
        assert!(has_indexed_membership_shape_with_alias(
            &qualified,
            Some("t0")
        ));
        assert!(!has_indexed_membership_shape_with_alias(
            &qualified,
            Some("other")
        ));
    }
}
