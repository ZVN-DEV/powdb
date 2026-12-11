//! Runtime plan lowering (unindexed scan fallbacks, conjunction index
//! choice) and EXPLAIN plan-tree formatting.

use crate::planner::{
    extract_single_bound, range_scan_for_target, try_extract_eq_index_key, RangeBound, RangeTarget,
};
use powdb_storage::btree::IndexStats;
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

/// Selectivity tier of an equality index-scan candidate, or `None` when the
/// index does not resolve in the catalog. Lower is better:
/// 0 = unique-index equality, 1 = non-unique-index equality.
fn eq_candidate_tier(catalog: &Catalog, scan: &PlanNode) -> Option<u8> {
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

/// Estimate returned when an index resolved for tiering but its stats did not
/// (should not happen once a candidate's tier resolved; kept defensive). It is
/// the maximum, so tier and build order decide, matching v0.14 behavior.
const UNKNOWN_EST: u64 = u64::MAX;

/// Fraction-of-total skew guard. An equality driver whose probe returns more
/// than `total_entries / HOT_DIVISOR` rows is not selective: one sequential pass
/// (a compiled `Filter(SeqScan)`) beats reading that many rows by random rid and
/// re-checking the residual per row. `2` (half the table) is deliberately
/// conservative -- it only rejects a driver that is provably worse than a full
/// scan, so a rare / selective equality is never pushed off its index. This
/// replaces the old skew-BLIND uniform average (`total_entries / distinct_keys`),
/// which estimated a hot Zipfian literal at the rare-key average and drove the
/// wrong conjunct; the guard counts the actual literal instead.
const HOT_DIVISOR: u64 = 2;

/// Rows above which an equality probe is treated as "hot" (not selective).
fn hot_threshold(total_entries: u64) -> u64 {
    total_entries / HOT_DIVISOR
}

/// Counting cap for a skew probe: one past the hot threshold, so a hot literal
/// saturates exactly when we can already conclude it is hot. Bounds each leaf
/// walk to `O(total_entries / HOT_DIVISOR)`.
fn probe_cap(total_entries: u64) -> usize {
    hot_threshold(total_entries).saturating_add(1) as usize
}

/// Cap meaning "count as far as the index's own [`probe_cap`] allows": the
/// full skew probe, used by `explain` and by the lone-equality hot guard.
const FULL_PROBE_CAP: usize = usize::MAX;

/// Counting cap the conjunction chooser starts from. Grown by
/// [`next_rank_cap`] until the ranking is settled (see [`settle_estimates`]);
/// the first round already separates a point-shaped conjunct from a hot one.
const INITIAL_RANK_CAP: usize = 16;

/// Rows an equality probe is estimated to return, and whether a larger
/// counting cap could still change the number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EqEstimate {
    /// Estimated rows (lower is more selective).
    rows: u64,
    /// `true` when `rows` is exact, was never counted (unique, sentinel,
    /// average, unknown), or was counted at the index's full [`probe_cap`],
    /// which is the estimate's ceiling by design. `false` when the count
    /// saturated at a smaller cap, so `rows` is only a lower bound.
    settled: bool,
    /// The index's full [`probe_cap`]: the cap at which a count is settled no
    /// matter what it finds. Zero for an estimate that was never counted.
    full_cap: usize,
}

impl EqEstimate {
    fn settled(rows: u64) -> Self {
        Self {
            rows,
            settled: true,
            full_cap: 0,
        }
    }

    /// A leaf-walk count taken with `cap` entries allowed, against an index
    /// whose full skew probe is `full_cap`.
    fn counted(count: usize, cap: usize, full_cap: usize) -> Self {
        Self {
            rows: count as u64,
            settled: count < cap || cap >= full_cap,
            full_cap,
        }
    }
}

/// Skew-aware rows an equality probe of `key` returns against the plain-column
/// index `(table, column)`, walking at most `cap` index entries (clamped to
/// the index's [`probe_cap`]). Unique -> 1; the empty/missing sentinel -> its
/// exact side-list length; a concrete non-empty literal -> the EXACT index
/// count below the cap (a hot literal saturates at it). Falls back to the
/// uniform average only when `key` is not a countable literal (e.g. an
/// unsubstituted parameter), preserving prior behavior there. Single skew-aware
/// source shared by the conjunction chooser and the `explain` annotation so the
/// ranking and the printed value never disagree.
fn column_eq_est(
    catalog: &Catalog,
    table: &str,
    column: &str,
    key: &Expr,
    unique: bool,
    cap: usize,
) -> EqEstimate {
    let Some(stats) = catalog.index_stats(table, column) else {
        return EqEstimate::settled(UNKNOWN_EST);
    };
    if unique {
        return EqEstimate::settled(1);
    }
    match literal_to_value(key) {
        Ok(Value::Empty) => EqEstimate::settled(stats.empty_count),
        Ok(value) => {
            let full_cap = probe_cap(stats.total_entries);
            let cap = cap.min(full_cap);
            match catalog.index_key_count_capped(table, column, &value, cap) {
                Some(count) => EqEstimate::counted(count, cap, full_cap),
                None => EqEstimate::settled(eq_est_rows(&stats, false, false)),
            }
        }
        Err(_) => EqEstimate::settled(eq_est_rows(&stats, false, false)),
    }
}

/// Whether a lone plain-column equality `column = key` is "hot": its literal
/// matches more than half the indexed rows, so a compiled sequential scan beats
/// the index scan. False for unique indexes, the empty/missing sentinel, a
/// non-literal key, or an unindexed / statless column -- all of which keep the
/// index unchanged. Bounded `O(threshold)` index walk.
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
    let Ok(value) = literal_to_value(key) else {
        return false; // non-literal (e.g. parameter) probe: leave unchanged
    };
    match catalog.index_key_count_capped(table, column, &value, probe_cap(stats.total_entries)) {
        Some(count) => count as u64 > hot_threshold(stats.total_entries),
        None => false,
    }
}

/// Skew-aware equality estimate for an expression (JSON-path) index, mirroring
/// `column_eq_est`.
fn expr_eq_est(
    catalog: &Catalog,
    table: &str,
    index_id: u64,
    unique: bool,
    key: &Expr,
    cap: usize,
) -> EqEstimate {
    let Some(stats) = catalog.expression_index_stats(table, index_id) else {
        return EqEstimate::settled(UNKNOWN_EST);
    };
    if unique {
        return EqEstimate::settled(1);
    }
    match literal_to_value(key) {
        Ok(Value::Empty) => EqEstimate::settled(stats.empty_count),
        Ok(value) => {
            let full_cap = probe_cap(stats.total_entries);
            let cap = cap.min(full_cap);
            match catalog.expression_index_key_count_capped(table, index_id, &value, cap) {
                Some(count) => EqEstimate::counted(count, cap, full_cap),
                None => EqEstimate::settled(eq_est_rows(&stats, false, false)),
            }
        }
        Err(_) => EqEstimate::settled(eq_est_rows(&stats, false, false)),
    }
}

/// Whether an index probe literal targets the empty / missing / JSON-null
/// sentinel (`Value::Empty`), whose rows live in the tree's separate empty list.
fn probes_empty_sentinel(key: &Expr) -> bool {
    matches!(literal_to_value(key), Ok(Value::Empty))
}

/// Estimated rows an equality probe against `stats` returns. A unique index
/// returns at most one row; a non-unique probe of the empty/missing sentinel
/// returns the empty-list length; any other non-unique probe returns the average
/// rows per key. O(1) over the already-loaded counters. Single source of the
/// `est_rows` formula, shared by the conjunction chooser and both `explain`
/// index-scan annotations so the ranking and the printed value never disagree.
fn eq_est_rows(stats: &IndexStats, unique: bool, empty_probe: bool) -> u64 {
    if unique {
        1
    } else if empty_probe {
        stats.empty_count
    } else {
        stats.total_entries / stats.distinct_keys.max(1)
    }
}

/// Estimated rows an equality candidate's index probe returns when at most
/// `cap` index entries may be walked, used to rank conjunction drivers by
/// selectivity. Skew-aware: a non-unique probe counts the actual literal
/// (capped) instead of the old uniform average; uniqueness comes from the same
/// catalog source `explain` prints.
fn eq_candidate_est(catalog: &Catalog, scan: &PlanNode, cap: usize) -> EqEstimate {
    match scan {
        PlanNode::IndexScan { table, column, key } => {
            let unique = catalog.is_index_unique(table, column) == Some(true);
            column_eq_est(catalog, table, column, key, unique, cap)
        }
        PlanNode::ExprIndexScan { table, path, key } => {
            match resolve_expression_index(catalog, table, path) {
                Some(meta) => expr_eq_est(catalog, table, meta.index_id, meta.unique, key, cap),
                None => EqEstimate::settled(UNKNOWN_EST),
            }
        }
        _ => EqEstimate::settled(UNKNOWN_EST),
    }
}

/// Settle the estimates of a set of non-unique equality candidates, spending
/// the smallest counting cap that decides their ranking.
///
/// `count_at(candidate, cap)` is the candidate's estimate counted with at most
/// `cap` entries walked; it must report `settled` once `cap` reaches the
/// candidate's own full [`probe_cap`]. Returns the estimates in candidate
/// order. A loser's number may be a lower bound (the cap it saturated at); the
/// ranking never needs more, and nothing else reads it.
///
/// The estimate's exact count is bounded at half the index, and that bound was
/// paid in full on every execution for a hot literal: a 50/50 boolean next to a
/// per-row-unique JSON path walked ~10K index entries per query to learn what
/// the path's count of 1 already decided, which took the point-shaped
/// `conjunction_s4_selective_path` workload from 2.7 us to 60 us. Lowering runs
/// per execution (plan-cache hits included), so the walk was per execution too.
///
/// Rounds grow the cap from [`INITIAL_RANK_CAP`] (see [`next_rank_cap`]) and
/// stop once the smallest `(rows, build order)` estimate is settled. That pick
/// is the one the full-cap ranking makes: a settled exact count is strictly
/// below every competitor still saturated at a cap at least that large, a
/// count settled at its own full cap is that index's ceiling exactly as the
/// full probe reports it, and a saturated tie is never settled, so it goes
/// another round until only build order can separate the candidates. The unit
/// tests below hold this agreement over a grid of counts and caps.
///
/// Each round restarts its leaf walks from the root, so a candidate pays every
/// cap it saturated at before the one that settles it. A candidate settling
/// exactly at count `c` therefore walks under `3c` entries in total (its
/// saturated caps sum to less than the settling cap, which is under `2c`), and
/// a hot candidate that never settles below its full probe walks under 1.5x
/// that probe, because [`next_rank_cap`] stops doubling and jumps to the full
/// probe before the small rounds can add up to more than half of it.
fn settle_estimates(n: usize, mut count_at: impl FnMut(usize, usize) -> EqEstimate) -> Vec<u64> {
    let mut estimates = vec![
        EqEstimate {
            rows: 0,
            settled: false,
            full_cap: 0,
        };
        n
    ];
    let mut cap = INITIAL_RANK_CAP;
    loop {
        for (i, estimate) in estimates.iter_mut().enumerate() {
            if !estimate.settled {
                *estimate = count_at(i, cap);
            }
        }
        let Some(best) = (0..n).min_by_key(|&i| (estimates[i].rows, i)) else {
            return Vec::new();
        };
        if estimates[best].settled {
            return estimates
                .into_iter()
                .map(|estimate| estimate.rows)
                .collect();
        }
        // The smallest estimate is unsettled, so every unsettled candidate
        // saturated at `cap` (a settled one would have to be at least as
        // large to lose to it, and a smaller settled one would have won).
        let largest_full_cap = estimates
            .iter()
            .filter(|estimate| !estimate.settled)
            .map(|estimate| estimate.full_cap)
            .max()
            .unwrap_or(0);
        cap = next_rank_cap(cap, largest_full_cap);
    }
}

/// The cap for the round after one in which every unsettled candidate
/// saturated at `cap`, given the largest full [`probe_cap`] still unsettled.
///
/// Doubling keeps a moderately selective conjunct cheap next to a hot one (a
/// literal matching 500 rows beside one matching 33K settles after walking
/// about 2K entries instead of 33K), but each doubled round restarts the walk,
/// so when every candidate is hot the rounds would add up to about twice the
/// full probe. Once the doubled cap would reach a quarter of the largest full
/// probe still in play, the rounds so far have cost under half of it, so the
/// next round goes straight to the full probe: the all-hot case then walks
/// under 1.5x what the full probe alone walked, and settles for certain.
fn next_rank_cap(cap: usize, largest_full_cap: usize) -> usize {
    let doubled = cap.saturating_mul(2);
    if doubled.saturating_mul(4) >= largest_full_cap {
        FULL_PROBE_CAP
    } else {
        doubled
    }
}

/// Fill in the estimates of the non-unique equality candidates, but only when
/// the ranking turns on them: a unique equality (tier 0) outranks every
/// non-unique one whatever its count, and a lone non-unique equality outranks
/// every range candidate (tier 2). Both skip the index walk entirely.
fn settle_non_unique_equalities(catalog: &Catalog, candidates: &mut [ConjunctionCandidate]) {
    if candidates.iter().any(|candidate| candidate.tier == 0) {
        return;
    }
    let probed: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.tier == 1)
        .map(|(i, _)| i)
        .collect();
    if probed.len() < 2 {
        return;
    }
    let rows = {
        let candidates = &*candidates;
        settle_estimates(probed.len(), |k, cap| {
            eq_candidate_est(catalog, &candidates[probed[k]].plan, cap)
        })
    };
    for (k, &i) in probed.iter().enumerate() {
        candidates[i].est = rows[k];
    }
}

/// Estimated rows a range candidate scans: its index's total entries (range
/// selectivity estimation is out of scope). Any equality candidate,
/// whose estimate is reduced by distinct keys, therefore ranks ahead, which
/// preserves the v0.14 tier ordering.
fn range_candidate_est(catalog: &Catalog, scan: &PlanNode) -> u64 {
    let stats = match scan {
        PlanNode::RangeScan { table, column, .. } => catalog.index_stats(table, column),
        PlanNode::ExprRangeScan { table, path, .. } => {
            resolve_expression_index(catalog, table, path)
                .and_then(|meta| catalog.expression_index_stats(table, meta.index_id))
        }
        _ => None,
    };
    stats.map_or(UNKNOWN_EST, |stats| stats.total_entries)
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

/// A conjunct chosen to drive an indexed scan, plus the conjunct indices it
/// consumes (the rest become the residual Filter).
struct ConjunctionCandidate {
    plan: PlanNode,
    consumed: Vec<usize>,
    /// Estimated rows the driving probe returns (lower is more selective).
    est: u64,
    tier: u8,
}

/// Only positive bare-column membership conjuncts can use the probe rewrite.
/// Check the shape before catalog lookups or allocating a conjunct vector.
fn has_indexed_membership_shape(predicate: &Expr) -> bool {
    match predicate {
        Expr::BinaryOp(left, BinOp::And, right) => {
            has_indexed_membership_shape(left) || has_indexed_membership_shape(right)
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } => matches!(expr.as_ref(), Expr::Field(_)) && !list.is_empty() && list.len() <= 128,
        _ => false,
    }
}

/// Probe a bounded, selective literal membership list through an existing index.
/// Mutations exclude this row-producing union until RID collection supports it.
fn lower_indexed_membership(
    catalog: &Catalog,
    table: &str,
    predicate: &Expr,
    memory_limit: usize,
) -> Option<PlanNode> {
    if !has_indexed_membership_shape(predicate) {
        return None;
    }
    let memory_limit = mem_budget::remaining(memory_limit);
    let tbl = catalog.get_table(table)?;
    let mut conjuncts = Vec::new();
    flatten_and(predicate, &mut conjuncts);
    if conjuncts.iter().any(|conjunct| {
        try_extract_eq_index_key(table, conjunct)
            .and_then(|scan| coerce_candidate_keys(catalog, scan))
            .is_some_and(|scan| eq_candidate_tier(catalog, &scan) == Some(0))
    }) {
        return None;
    }
    for (conjunct_idx, conjunct) in conjuncts.iter().enumerate() {
        let Expr::InList {
            expr,
            list,
            negated: false,
        } = conjunct
        else {
            continue;
        };
        let Expr::Field(column) = expr.as_ref() else {
            continue;
        };
        if list.is_empty() || list.len() > 128 || !tbl.has_index(column) {
            continue;
        }
        let col_type = column_type(catalog, table, column)?;
        let mut keys = Vec::new();
        let mut faithful = true;
        for key in list {
            if matches!(key, Expr::Null) {
                continue;
            }
            let Some(key) = coerce_column_index_key(col_type, key, ProbeKind::Equality) else {
                faithful = false;
                break;
            };
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        if !faithful || keys.is_empty() {
            continue;
        }
        // Bound estimation itself, and leave broad membership on the scan
        // path rather than chasing many random heap fetches.
        let stats = catalog.index_stats(table, column)?;
        let unique = catalog.is_index_unique(table, column) == Some(true);
        let mut estimated_rows = 0u64;
        for key in &keys {
            let estimate = column_eq_est(catalog, table, column, key, unique, 256);
            if estimate.rows >= 256 || estimate.rows == UNKNOWN_EST {
                faithful = false;
                break;
            }
            estimated_rows = estimated_rows.saturating_add(estimate.rows);
        }
        if !faithful || estimated_rows > (stats.total_entries / 4).max(1) {
            continue;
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
            continue;
        }
        // Distinct coerced keys address disjoint row sets. IndexMultiScan
        // probes each key once, projects/reassembles overflow rows safely,
        // and charges materialized bytes against the per-query memory budget.
        let scan = PlanNode::IndexMultiScan {
            table: table.into(),
            column: column.clone(),
            keys,
        };
        let mut residual = Vec::new();
        for (i, other) in conjuncts.iter().enumerate() {
            if i != conjunct_idx {
                residual.push((*other).clone());
            }
        }
        if residual.is_empty() {
            return Some(scan);
        }
        let residual_expr = residual
            .into_iter()
            .reduce(|acc, next| Expr::BinaryOp(Box::new(acc), BinOp::And, Box::new(next)))
            .expect("residual is non-empty");
        return Some(PlanNode::Filter {
            input: Box::new(scan),
            predicate: residual_expr,
        });
    }
    None
}

/// Lane A: rewrite a `Filter(SeqScan)` whose predicate is a top-level `and`
/// chain into `Filter(residual)(index scan)` driven by the most selective
/// indexed conjunct. Returns `None` when the predicate is not a conjunction or
/// no conjunct resolves to an existing index, so the caller keeps today's
/// `Filter(SeqScan)` byte-identical.
///
/// Selection ranks candidates by `(tier, estimated rows, build order)`: a
/// unique equality estimates 1, a non-unique equality estimates the EXACT count
/// of its literal (a bounded index walk, so a hot Zipfian value no longer hides
/// behind the uniform average; the walk is only as long as the ranking needs,
/// see [`settle_estimates`]), and a range estimates its index's full size so
/// an equality still wins. Ranking is tier-first (equality before range,
/// unique before non-unique) then estimate then conjunct order. A wrong pick
/// is only ever slower, never wrong: the residual re-checks the full
/// conjunction on each fetched row.
fn lower_conjunction_scan(catalog: &Catalog, table: &str, predicate: &Expr) -> Option<PlanNode> {
    let mut conjuncts: Vec<&Expr> = Vec::new();
    flatten_and(predicate, &mut conjuncts);
    if conjuncts.len() < 2 {
        return None;
    }

    let mut candidates: Vec<ConjunctionCandidate> = Vec::new();

    // Equality candidates, in conjunct order so ties resolve to the first.
    for (i, conjunct) in conjuncts.iter().enumerate() {
        if let Some(scan) = try_extract_eq_index_key(table, conjunct) {
            // Coerce the driving literal to the column's type before probing
            // the index (a raw int key would miss a float-typed index); an
            // uncoercible key drops the candidate to the correct scan.
            if let Some(scan) = coerce_candidate_keys(catalog, scan) {
                if let Some(tier) = eq_candidate_tier(catalog, &scan) {
                    // A unique index returns at most one row. Non-unique
                    // estimates are counted by `settle_non_unique_equalities`
                    // below, and only when the ranking turns on them.
                    let est = if tier == 0 { 1 } else { UNKNOWN_EST };
                    candidates.push(ConjunctionCandidate {
                        plan: scan,
                        consumed: vec![i],
                        est,
                        tier,
                    });
                }
            }
        }
    }

    // Range candidates: merge same-column bounds into one BETWEEN scan. Only
    // the first lower and first upper bound on a target are folded in; any
    // extra bound on that target stays a residual conjunct so the recheck
    // preserves exact semantics.
    let bounds: Vec<(usize, RangeBound)> = conjuncts
        .iter()
        .enumerate()
        .filter_map(|(i, conjunct)| extract_single_bound(conjunct).map(|bound| (i, bound)))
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
        // Coerce int bounds to a float column's type (a raw int bound would
        // miss the float-typed range index); an uncoercible bound drops the
        // candidate to the correct scan.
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
        let est = range_candidate_est(catalog, &scan);
        candidates.push(ConjunctionCandidate {
            plan: scan,
            consumed,
            est,
            tier: 2,
        });
    }

    settle_non_unique_equalities(catalog, &mut candidates);

    // Rank by (tier, estimated rows, build order): a unique equality (tier 0)
    // beats any non-unique probe, a non-unique equality (tier 1) beats a range
    // (tier 2), and within a tier the lower skew-aware estimate wins. Tier leads
    // so that a non-unique literal that happens to match zero rows never
    // leapfrogs a guaranteed-<=1-row unique index. `min_by_key` keeps the first
    // element on a full tie (earliest-built: equalities in conjunct order, then
    // ranges). A wrong pick is only ever slower, never wrong: the residual
    // re-checks the full conjunction on each fetched row.
    let winner = candidates
        .into_iter()
        .enumerate()
        .min_by_key(|(build_order, candidate)| (candidate.tier, candidate.est, *build_order))?
        .1;

    let mut residual: Vec<Expr> = Vec::new();
    for (i, conjunct) in conjuncts.iter().enumerate() {
        if !winner.consumed.contains(&i) {
            residual.push((*conjunct).clone());
        }
    }
    if residual.is_empty() {
        return Some(winner.plan);
    }
    let residual_expr = residual
        .into_iter()
        .reduce(|acc, next| Expr::BinaryOp(Box::new(acc), BinOp::And, Box::new(next)))
        .expect("residual is non-empty");
    Some(PlanNode::Filter {
        input: Box::new(winner.plan),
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
    lower_unindexed_scans_impl(catalog, plan, Some(query_memory_limit))
}

fn lower_unindexed_scans_impl(
    catalog: &Catalog,
    plan: &PlanNode,
    membership_budget: Option<usize>,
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
                // Keep RangeScan whenever ANY index exists on the column:
                // unique indexes store raw column values, non-unique indexes
                // store composite (value, rid) keys that the executor walks
                // natively via BTree::range_rids. Only lower to Filter(SeqScan)
                // when the column is unindexed, or when a bound cannot
                // faithfully probe the index. The bounds are rewritten into the
                // column's own type here rather than left raw: an `Int(3)`
                // bound on a float column addresses the Int key lane and
                // stopped before the first stored float, so `.price < 3`
                // returned nothing and `.price < 3 delete` deleted nothing.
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
            // Lane A: a `Filter(SeqScan)` whose predicate is a top-level `and`
            // chain can be driven by an indexed conjunct, re-checking the rest
            // as a residual. The planner emits this shape because it is pure;
            // lowering makes the choice with real catalog knowledge.
            if let PlanNode::SeqScan { table } = input.as_ref() {
                if let Some(memory_limit) = membership_budget {
                    if let Some(lowered) =
                        lower_indexed_membership(catalog, table, predicate, memory_limit)
                    {
                        return lowered;
                    }
                }
                if let Some(lowered) = lower_conjunction_scan(catalog, table, predicate) {
                    return lowered;
                }
            }
            PlanNode::Filter {
                input: Box::new(lower_unindexed_scans_impl(
                    catalog,
                    input,
                    membership_budget,
                )),
                predicate: predicate.clone(),
            }
        }
        PlanNode::Project { input, fields } => PlanNode::Project {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
            )),
            fields: fields.clone(),
        },
        PlanNode::Sort { input, keys } => PlanNode::Sort {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
            )),
            keys: keys.clone(),
        },
        PlanNode::Limit { input, count } => PlanNode::Limit {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
            )),
            count: count.clone(),
        },
        PlanNode::Offset { input, count } => PlanNode::Offset {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
            )),
            count: count.clone(),
        },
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
            input: Box::new(lower_unindexed_scans_impl(catalog, input, None)),
            table: table.clone(),
            assignments: assignments.clone(),
            returning: *returning,
        },
        PlanNode::Delete {
            input,
            table,
            returning,
        } => PlanNode::Delete {
            input: Box::new(lower_unindexed_scans_impl(catalog, input, None)),
            table: table.clone(),
            returning: *returning,
        },
        PlanNode::Window { input, windows } => PlanNode::Window {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
            )),
            windows: windows.clone(),
        },
        PlanNode::Union { left, right, all } => PlanNode::Union {
            // Independently retained branches must not each spend the same
            // membership-materialization allowance.
            left: Box::new(lower_unindexed_scans_impl(catalog, left, None)),
            right: Box::new(lower_unindexed_scans_impl(catalog, right, None)),
            all: *all,
        },
        PlanNode::Explain { input } => PlanNode::Explain {
            input: Box::new(lower_unindexed_scans_impl(
                catalog,
                input,
                membership_budget,
            )),
        },
        PlanNode::NestedLoopJoin {
            left,
            right,
            on,
            kind,
        } => PlanNode::NestedLoopJoin {
            left: Box::new(lower_unindexed_scans_impl(catalog, left, None)),
            right: Box::new(lower_unindexed_scans_impl(catalog, right, None)),
            on: on.clone(),
            kind: *kind,
        },
        PlanNode::IndexScan { table, column, key } => {
            if let Some(tbl) = catalog.get_table(table) {
                // A literal the index cannot be probed with faithfully (an int
                // against a datetime column, a float against an int column)
                // falls through to the compiled scan below rather than
                // answering with a different row set than the scan would.
                let coerced = if tbl.has_index(column) {
                    column_type(catalog, table, column).and_then(|col_type| {
                        coerce_column_index_key(col_type, key, ProbeKind::Equality)
                    })
                } else {
                    None
                };
                if let Some(coerced) = coerced {
                    // Skew guard: a lone equality on a HOT literal (one that
                    // matches more than half the table) runs faster as a
                    // compiled `Filter(SeqScan)` -- one sequential pass with the
                    // compiled predicate -- than as an index scan that reads most
                    // rows by random rid. Rare / selective literals (<= half) keep
                    // the index. Unique indexes (<=1 row) and the empty/missing
                    // sentinel (`= null`, its own side list) are never hot, so
                    // they are left exactly as before. The count is taken with
                    // the COERCED key: probing with the raw literal counted zero
                    // entries, which made every cross-type literal look
                    // perfectly selective to the chooser and to `explain`.
                    if !hot_lone_equality(catalog, table, column, &coerced) {
                        return PlanNode::IndexScan {
                            table: table.clone(),
                            column: column.clone(),
                            key: coerced,
                        };
                    }
                    // The fallback scan re-checks the ORIGINAL literal: it is
                    // the reference answer, and the coerced key exists only to
                    // address index bytes.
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
        PlanNode::AliasScan { alias, .. } => {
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
        let _ = writeln!(
            out,
            "{indent}nested {}: {} link {}.{} (child table + correlation \
             resolved from catalog at execution)",
            nested.name,
            explain_link_cardinality(catalog, owner, &via.link_name),
            via.outer_alias,
            via.link_name
        );
        let child_owner = explain_link_target(catalog, owner, &via.link_name);
        for field in &nested.fields {
            if let NestedField::Nested(inner) = field {
                format_nested_projection(catalog, child_owner, inner, depth + 1, out);
            }
        }
        return;
    }
    let parent = if nested.parent_key.contains('.') {
        nested.parent_key.clone()
    } else {
        format!("{}.{}", nested.parent_alias, nested.parent_key)
    };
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
    out.push('\n');
    // A resolved level names its own child table, and that is what its deeper
    // levels resolve their link names against.
    for field in &nested.fields {
        if let NestedField::Nested(inner) = field {
            format_nested_projection(catalog, Some(&nested.table), inner, depth + 1, out);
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
        PlanNode::IndexScan { table, column, key } => {
            let base = format!("{indent}IndexScan table={table} column={column} key={key:?}");
            match catalog.index_stats(table, column) {
                Some(stats) => {
                    let unique = catalog.is_index_unique(table, column) == Some(true);
                    let est =
                        column_eq_est(catalog, table, column, key, unique, FULL_PROBE_CAP).rows;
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
                        .map(|key| column_eq_est(catalog, table, column, key, unique, 256).rows)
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
                    let est =
                        expr_eq_est(catalog, table, index_id, unique, key, FULL_PROBE_CAP).rows;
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
            for f in fields {
                match f {
                    NestedProjectField::Nested(nested) => {
                        format_nested_projection(catalog, owner, nested, depth + 1, &mut out);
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

    /// One fake index for one equality candidate: the literal's true count and
    /// the index's full skew probe (`probe_cap` of its size).
    struct FakeIndex {
        count: usize,
        full_cap: usize,
    }

    /// Drive `settle_estimates` over fake indexes through the exact `counted`
    /// construction the real probes use. Returns the settled rows and the total
    /// index entries the rounds walked (what the leaf walk would have cost).
    fn settle(indexes: &[FakeIndex]) -> (Vec<u64>, usize) {
        let mut walked = 0usize;
        let rows = settle_estimates(indexes.len(), |i, cap| {
            let cap = cap.min(indexes[i].full_cap);
            let count = indexes[i].count.min(cap);
            walked += count;
            EqEstimate::counted(count, cap, indexes[i].full_cap)
        });
        (rows, walked)
    }

    fn winner(rows: &[u64]) -> usize {
        (0..rows.len())
            .min_by_key(|&i| (rows[i], i))
            .expect("at least one candidate")
    }

    /// The ranking the full skew probe makes: every count taken to its own
    /// `probe_cap`, ties to build order.
    fn full_probe_winner(indexes: &[FakeIndex]) -> usize {
        (0..indexes.len())
            .min_by_key(|&i| (indexes[i].count.min(indexes[i].full_cap), i))
            .expect("at least one candidate")
    }

    /// The S4 shape: a 50/50 boolean (10K of 20K rows) textually first, a
    /// per-row-unique JSON path second. The full probe walked the boolean to
    /// its 10,001-entry cap on every execution to learn what the path's count
    /// of 1 already decided. The first round must settle it.
    #[test]
    fn a_point_shaped_conjunct_settles_against_a_hot_one_in_the_first_round() {
        let (rows, walked) = settle(&[
            FakeIndex {
                count: 10_000,
                full_cap: 10_001,
            },
            FakeIndex {
                count: 1,
                full_cap: 10_001,
            },
        ]);
        assert_eq!(winner(&rows), 1, "the unique-per-row path drives: {rows:?}");
        assert_eq!(rows[1], 1, "the winner's estimate is exact");
        assert!(
            walked <= INITIAL_RANK_CAP + 1,
            "one round at the initial cap decides it, walked {walked} entries"
        );
    }

    /// Every round restarts the leaf walk, so all-hot candidates pay the small
    /// rounds on top of the full probe. The jump in `next_rank_cap` keeps that
    /// under 1.5x the full probe (here 2 x 10,000 entries).
    #[test]
    fn an_all_hot_tie_reaches_the_full_cap_and_keeps_build_order() {
        let hot = || FakeIndex {
            count: 10_000,
            full_cap: 10_001,
        };
        let (rows, walked) = settle(&[hot(), hot()]);
        assert!(
            walked <= 30_000,
            "the doubling rounds must not add up past half the full probe: walked {walked}"
        );
        assert_eq!(
            rows,
            vec![10_000, 10_000],
            "both counts are exact at the full cap"
        );
        assert_eq!(
            winner(&rows),
            0,
            "a full tie goes to the earliest-built candidate"
        );
    }

    /// Two counts saturating at the same cap look tied, but the full probe
    /// separates them. The round must not settle on the tie.
    #[test]
    fn a_tie_at_the_cap_is_not_settled_until_a_count_is_exact() {
        let (rows, _) = settle(&[
            FakeIndex {
                count: 40,
                full_cap: 10_001,
            },
            FakeIndex {
                count: 32,
                full_cap: 10_001,
            },
        ]);
        assert_eq!(rows, vec![40, 32]);
        assert_eq!(winner(&rows), 1);
    }

    /// The case doubling exists for: a moderately selective conjunct (500 rows)
    /// beside an unselective one (33K of 100K rows, below the full probe of
    /// 50,001 so the full probe walked all 33K exactly). Doubling settles it
    /// after walking about 2K entries; the jump must not fire early here.
    #[test]
    fn a_moderate_conjunct_beside_a_hot_one_settles_long_before_the_full_probe() {
        let (rows, walked) = settle(&[
            FakeIndex {
                count: 33_333,
                full_cap: 50_001,
            },
            FakeIndex {
                count: 500,
                full_cap: 50_001,
            },
        ]);
        assert_eq!(winner(&rows), 1);
        assert_eq!(rows[1], 500, "the winner's estimate is exact");
        assert!(
            walked < 2_500,
            "the full probe walked 33,833 entries here; doubling walked {walked}"
        );
    }

    /// Two hot candidates on indexes of very different sizes: the jump is
    /// keyed to the LARGEST full probe still unsettled, so the small index
    /// settles at its own full cap during the doubling rounds and wins without
    /// the big index ever walking to its full probe.
    #[test]
    fn a_hot_small_index_beside_a_hot_big_one_settles_without_the_big_full_probe() {
        let (rows, walked) = settle(&[
            FakeIndex {
                count: 10_000,
                full_cap: 10_001,
            },
            FakeIndex {
                count: 40,
                full_cap: 33,
            },
        ]);
        assert_eq!(
            rows[1], 33,
            "settled at its own full cap, the full probe's ceiling"
        );
        assert_eq!(winner(&rows), 1);
        assert!(walked < 300, "walked {walked}");
    }

    #[test]
    fn next_rank_cap_doubles_then_jumps_to_the_full_probe() {
        assert_eq!(next_rank_cap(16, 10_001), 32);
        assert_eq!(next_rank_cap(1_024, 10_001), 2_048);
        // 4,096 x 4 >= 10,001: the small rounds so far (16..=2,048) sum to
        // under half the full probe, so the next round is the full probe.
        assert_eq!(next_rank_cap(2_048, 10_001), FULL_PROBE_CAP);
        assert_eq!(next_rank_cap(16, 33), FULL_PROBE_CAP);
        assert_eq!(next_rank_cap(16, 0), FULL_PROBE_CAP);
    }

    /// A small index whose full cap is below the round's cap settles at that
    /// cap: it is the ceiling the full probe reports, and it wins here exactly
    /// as the full probe would rank it.
    #[test]
    fn a_small_index_settles_at_its_own_full_cap() {
        let (rows, _) = settle(&[
            FakeIndex {
                count: 15,
                full_cap: 10,
            },
            FakeIndex {
                count: 12,
                full_cap: 10_001,
            },
        ]);
        assert_eq!(rows, vec![10, 12]);
        assert_eq!(winner(&rows), 0);
    }

    /// The claim the optimisation rests on: the progressive ranking picks the
    /// candidate the full-cap ranking picks, for every combination of counts
    /// (below, at and above every cap boundary) and index sizes, two and three
    /// candidates at a time.
    #[test]
    fn progressive_ranking_agrees_with_the_full_probe_ranking() {
        let counts = [
            0usize, 1, 2, 15, 16, 17, 31, 32, 33, 100, 5_000, 10_000, 20_000,
        ];
        let caps = [10usize, 33, 10_001];
        let mut cases = 0usize;
        for &a in &counts {
            for &b in &counts {
                for &ca in &caps {
                    for &cb in &caps {
                        let pair = [
                            FakeIndex {
                                count: a,
                                full_cap: ca,
                            },
                            FakeIndex {
                                count: b,
                                full_cap: cb,
                            },
                        ];
                        let (rows, _) = settle(&pair);
                        assert_eq!(
                            winner(&rows),
                            full_probe_winner(&pair),
                            "counts ({a}, {b}) caps ({ca}, {cb}) rows {rows:?}"
                        );
                        cases += 1;
                        for &c in &counts {
                            let triple = [
                                FakeIndex {
                                    count: a,
                                    full_cap: ca,
                                },
                                FakeIndex {
                                    count: b,
                                    full_cap: cb,
                                },
                                FakeIndex {
                                    count: c,
                                    full_cap: 10_001,
                                },
                            ];
                            let (rows, _) = settle(&triple);
                            assert_eq!(
                                winner(&rows),
                                full_probe_winner(&triple),
                                "counts ({a}, {b}, {c}) caps ({ca}, {cb}) rows {rows:?}"
                            );
                            cases += 1;
                        }
                    }
                }
            }
        }
        assert!(cases > 10_000, "the grid actually ran: {cases} cases");
    }

    #[test]
    fn no_candidates_settle_to_nothing() {
        assert!(settle(&[]).0.is_empty());
    }
}
