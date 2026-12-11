//! The execute_plan method and associated helpers.

use crate::ast::*;
use crate::cancel::CancelCheck;
use crate::plan::*;
use crate::result::QueryError;
use powdb_storage::catalog::{Catalog, ExpressionIndexMeta};
use powdb_storage::stored_json_path::StoredJsonPathV1;
use powdb_storage::types::*;
use std::ops::ControlFlow;

use super::compiled::*;
use super::mem_budget;

/// Whether a `count` aggregate counts every row rather than the non-null
/// values of a target column. `count(T)` carries no argument and `count(*)`
/// carries the `*` sentinel field; anything else names a column, and
/// `count(T { .col })` must then skip nulls (the grouped path and SQL's
/// `COUNT(col)` both do).
pub(crate) fn counts_every_row(argument: Option<&Expr>) -> bool {
    argument.is_none_or(|argument| matches!(argument, Expr::Field(name) if name == "*"))
}

/// The bound a `Limit` node's count names, or `None` when it is not something a
/// fast path may act on.
///
/// A fast path that carries its own bound must **decline** on `None` and let the
/// generic `PlanNode::Limit` arm run: that arm is the single place that reports
/// `limit must be integer literal`, and negative counts are already refused up
/// front by `validate_slice_counts` (`validate.rs`). Substituting `usize::MAX` for a count the
/// fast path could not read is what made `F limit 1 + 1 { .id }` answer the whole
/// table while the same query without the projection was rejected, and because
/// the top-N heap takes its capacity from the same number, it also lifted the
/// bound that keeps a rejected query from heaping every row in the table.
pub(super) fn literal_limit(count: &Expr) -> Option<usize> {
    match count {
        Expr::Literal(Literal::Int(value)) if *value >= 0 => Some(*value as usize),
        _ => None,
    }
}

/// Combine the two branches of a `union`.
///
/// Without `all` the result is a set, and a duplicate is dropped wherever it
/// came from. Seeding the seen-set with the left branch and then testing only
/// the right one against it kept every duplicate the left branch carried, so
/// `T { .k } union T { .k }` answered x, x, y over rows x, x, y. Both dispatch
/// arms carried their own copy of that loop, which is why they agreed on the
/// wrong answer; they now share this one.
pub(crate) fn union_rows(
    left_rows: Vec<Vec<Value>>,
    right_rows: Vec<Vec<Value>>,
    all: bool,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let mut cancel = CancelCheck::new();
    if all {
        let mut combined = left_rows;
        for row in right_rows {
            cancel.tick()?;
            combined.push(row);
        }
        return Ok(combined);
    }
    let mut seen = std::collections::HashSet::new();
    let mut combined = Vec::with_capacity(left_rows.len() + right_rows.len());
    for row in left_rows.into_iter().chain(right_rows) {
        cancel.tick()?;
        if seen.insert(row.clone()) {
            combined.push(row);
        }
    }
    Ok(combined)
}

/// Maximum number of elements sorted by the standard-library stable sort
/// without an intervening cancellation checkpoint. Larger inputs are sorted
/// as bounded stable runs and cooperatively merged below.
const CANCELLABLE_SORT_RUN: usize = 2_048;

// Test-only instrumentation: counts how often the O(N*M) `generic_rid_match`
// fallback runs, so a shape test can assert an index-driven mutation never
// degrades into it. Compiled out entirely in non-test builds.
#[cfg(test)]
thread_local! {
    static GENERIC_RID_MATCH_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn reset_generic_rid_match_calls() {
    GENERIC_RID_MATCH_CALLS.with(|calls| calls.set(0));
}

#[cfg(test)]
pub(super) fn generic_rid_match_calls() -> u64 {
    GENERIC_RID_MATCH_CALLS.with(std::cell::Cell::get)
}

/// Compare ORDER BY values with the engine-wide `NULLS LAST` contract.
///
/// `Value::Empty` represents both SQL/PowQL null and a missing JSON path.
/// Direction only reverses non-null values, so nulls remain last for both
/// ascending and descending order.
pub(super) fn compare_order_values(
    left: &Value,
    right: &Value,
    descending: bool,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    match (left, right) {
        (Value::Empty, Value::Empty) => Ordering::Equal,
        (Value::Empty, _) => Ordering::Greater,
        (_, Value::Empty) => Ordering::Less,
        _ if descending => left.cmp(right).reverse(),
        _ => left.cmp(right),
    }
}

/// Stable sort with cooperative cancellation throughout the sort itself.
///
/// We sort original positions rather than moving potentially large rows on
/// every merge pass. Each bounded run uses Rust's stable sort, with immediate
/// checks on both sides; bottom-up merges poll while emitting positions and
/// prefer the left run on equality, preserving global stability. The final
/// permutation is applied in place and also polls. Two `usize` arrays are the
/// only scratch allocation and are charged to the query memory budget.
pub(super) fn cooperative_stable_sort_by<T, F>(
    values: &mut [T],
    memory_limit: usize,
    compare: F,
) -> Result<(), QueryError>
where
    F: Fn(&T, &T) -> std::cmp::Ordering,
{
    crate::cancel::check()?;
    let len = values.len();
    if len < 2 {
        return Ok(());
    }

    let scratch_bytes = len
        .saturating_mul(std::mem::size_of::<usize>())
        .saturating_mul(2);
    mem_budget::charge(scratch_bytes, memory_limit)?;

    let mut order: Vec<usize> = (0..len).collect();
    let mut scratch = vec![0usize; len];

    for run in order.chunks_mut(CANCELLABLE_SORT_RUN) {
        crate::cancel::check()?;
        run.sort_by(|&a, &b| compare(&values[a], &values[b]));
        crate::cancel::check()?;
    }

    let mut cancel = CancelCheck::new();
    let mut width = CANCELLABLE_SORT_RUN;
    while width < len {
        let step = width.saturating_mul(2);
        let mut start = 0usize;
        while start < len {
            let mid = start.saturating_add(width).min(len);
            let end = start.saturating_add(step).min(len);
            let (mut left, mut right, mut out) = (start, mid, start);

            while left < mid && right < end {
                cancel.tick()?;
                if compare(&values[order[left]], &values[order[right]])
                    != std::cmp::Ordering::Greater
                {
                    scratch[out] = order[left];
                    left += 1;
                } else {
                    scratch[out] = order[right];
                    right += 1;
                }
                out += 1;
            }
            while left < mid {
                cancel.tick()?;
                scratch[out] = order[left];
                left += 1;
                out += 1;
            }
            while right < end {
                cancel.tick()?;
                scratch[out] = order[right];
                right += 1;
                out += 1;
            }
            start = start.saturating_add(step);
        }
        std::mem::swap(&mut order, &mut scratch);
        width = step;
    }

    // `order[new_position] = old_position`; invert it to a destination for
    // each item, then apply permutation cycles without cloning row payloads.
    for (new_position, &old_position) in order.iter().enumerate() {
        cancel.tick()?;
        scratch[old_position] = new_position;
    }
    drop(order);
    for position in 0..len {
        while scratch[position] != position {
            cancel.tick()?;
            let destination = scratch[position];
            values.swap(position, destination);
            scratch.swap(position, destination);
        }
    }
    Ok(())
}

/// Run a raw table scan with cooperative cancellation while preserving the
/// existing allocation-free callback shape used by hot read paths.
pub(super) fn for_each_row_raw_cancellable(
    catalog: &Catalog,
    table: &str,
    mut f: impl FnMut(RowId, &[u8]),
) -> Result<(), QueryError> {
    #[cfg(feature = "testing")]
    let mut f = |rid, data: &[u8]| {
        crate::executor::work_stats::record_seq_row();
        f(rid, data);
    };
    // Embedded/direct execution normally has no cancellation token. Preserve
    // the original zero-poll raw-scan hot path in that case instead of paying
    // a counter increment and mask branch for every row. The active-install
    // flag is a process-wide hint, so a true result still enters the
    // authoritative thread-local polling path below.
    if !crate::cancel::has_active_install() {
        return catalog
            .for_each_row_raw(table, f)
            .map_err(QueryError::from_storage_io);
    }

    let mut cancel = CancelCheck::new();
    let mut cancel_err: Option<QueryError> = None;
    catalog
        .try_for_each_row_raw(table, |rid, data| {
            if let Err(err) = cancel.tick() {
                cancel_err = Some(err);
                return ControlFlow::Break(());
            }
            f(rid, data);
            ControlFlow::Continue(())
        })
        .map_err(QueryError::from_storage_io)?;
    match cancel_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn resolve_expression_index(
    catalog: &Catalog,
    table: &str,
    path: &StoredJsonPathV1,
) -> Option<ExpressionIndexMeta> {
    catalog
        .expression_index_metadata(table)?
        .into_iter()
        .find(|metadata| metadata.canonical_version == 1 && metadata.json_path == *path)
}

fn expression_index_fallback(plan: &PlanNode) -> Option<PlanNode> {
    match plan {
        PlanNode::ExprIndexScan { table, path, key } => Some(PlanNode::Filter {
            input: Box::new(PlanNode::SeqScan {
                table: table.clone(),
            }),
            predicate: Expr::BinaryOp(
                Box::new(stored_json_path_expr(path)),
                BinOp::Eq,
                Box::new(key.clone()),
            ),
        }),
        PlanNode::ExprRangeScan {
            table,
            path,
            start,
            end,
        } => Some(PlanNode::Filter {
            input: Box::new(PlanNode::SeqScan {
                table: table.clone(),
            }),
            predicate: synthesize_expr_range_predicate(path, start, end),
        }),
        PlanNode::OrderedExprIndexScan {
            table,
            path,
            descending,
            limit,
            offset,
        } => {
            let sorted = PlanNode::Sort {
                input: Box::new(PlanNode::SeqScan {
                    table: table.clone(),
                }),
                keys: vec![SortKey {
                    expr: stored_json_path_expr(path),
                    descending: *descending,
                }],
            };
            let sliced = match offset {
                Some(count) => PlanNode::Offset {
                    input: Box::new(sorted),
                    count: count.clone(),
                },
                None => sorted,
            };
            Some(PlanNode::Limit {
                input: Box::new(sliced),
                count: limit.clone(),
            })
        }
        _ => None,
    }
}

#[derive(Debug)]
pub(crate) struct ProvenanceRows {
    pub(super) columns: Vec<String>,
    pub(super) rows: Vec<Vec<Value>>,
    source_aliases: Vec<String>,
    provenance: Vec<Vec<Option<RowId>>>,
}

impl ProvenanceRows {
    fn source_index(&self, alias: &str) -> Option<usize> {
        self.source_aliases
            .iter()
            .position(|source| source == alias)
    }
}

/// Apply a projection to already-materialized rows without cloning values when
/// the projection is a direct column rename/subset/reorder.
pub(crate) fn project_materialized_rows(
    columns: Vec<String>,
    mut rows: Vec<Vec<Value>>,
    fields: &[ProjectField],
) -> Result<crate::result::QueryResult, QueryError> {
    use super::eval::{eval_expr, resolve_column_index};

    let proj_columns: Vec<String> = fields
        .iter()
        .map(|f| {
            f.alias
                .clone()
                .unwrap_or_else(|| projection_output_name(&f.expr))
        })
        .collect();

    // Check whether every projected field resolves to a direct input column.
    let mut direct_indices: Option<Vec<usize>> = Some(Vec::with_capacity(fields.len()));
    if let Some(indices) = direct_indices.as_mut() {
        for f in fields {
            let idx = match &f.expr {
                Expr::Field(name) => resolve_column_index(name, &columns),
                Expr::QualifiedField { qualifier, field } => {
                    let q = qualifier.as_bytes();
                    let fld = field.as_bytes();
                    columns.iter().position(|c| {
                        let b = c.as_bytes();
                        b.len() == q.len() + 1 + fld.len()
                            && b[..q.len()] == *q
                            && b[q.len()] == b'.'
                            && b[q.len() + 1..] == *fld
                    })
                }
                _ => None,
            };
            match idx {
                Some(i) => indices.push(i),
                None => {
                    direct_indices = None;
                    break;
                }
            }
        }
    }

    if let Some(indices) = direct_indices {
        // Identity column mapping (only renaming aliases): zero allocations,
        // zero clones, O(1) handoff.
        if indices.len() == columns.len()
            && indices.iter().enumerate().all(|(pos, &idx)| pos == idx)
        {
            return Ok(crate::result::QueryResult::Rows {
                columns: proj_columns,
                rows,
            });
        }

        // Unique subset/permutation: move each value out once instead of
        // scanning column names and cloning strings per row.
        let mut unique = true;
        for i in 0..indices.len() {
            if indices[i + 1..].contains(&indices[i]) {
                unique = false;
                break;
            }
        }
        if unique {
            let mut cancel = CancelCheck::new();
            let mut proj_rows: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
            for row in &mut rows {
                cancel.tick()?;
                let mut out = Vec::with_capacity(indices.len());
                for &idx in &indices {
                    out.push(std::mem::replace(&mut row[idx], Value::Empty));
                }
                proj_rows.push(out);
            }
            return Ok(crate::result::QueryResult::Rows {
                columns: proj_columns,
                rows: proj_rows,
            });
        }
    }

    let mut cancel = CancelCheck::new();
    let mut proj_rows: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
    for row in &rows {
        cancel.tick()?;
        proj_rows.push(
            fields
                .iter()
                .map(|f| eval_expr(&f.expr, row, &columns))
                .collect(),
        );
    }
    Ok(crate::result::QueryResult::Rows {
        columns: proj_columns,
        rows: proj_rows,
    })
}

/// True when `node` is `Sort(..)` or `Offset(Sort(..))`, i.e. the child of a
/// bounded ordered `Limit` node that may qualify for index-ordered paging or
/// bounded top-K execution.
#[inline]
pub(crate) fn is_ordered_limit_input(node: &PlanNode) -> bool {
    match node {
        PlanNode::Sort { .. } => true,
        PlanNode::Offset { input, .. } => matches!(input.as_ref(), PlanNode::Sort { .. }),
        _ => false,
    }
}

/// Collect the schema column indices referenced by a single-table scalar
/// expression. Returns `false` if the expression uses an unknown column or a
/// construct that must stay on the generic executor (qualified fields,
/// subqueries, aggregates, windows, nested projections, links, or unbound
/// parameters).
pub(super) fn collect_simple_expr_deps(expr: &Expr, schema: &Schema, out: &mut Vec<usize>) -> bool {
    match expr {
        Expr::Field(name) => match schema.column_index(name) {
            Some(idx) => {
                out.push(idx);
                true
            }
            None => false,
        },
        Expr::Literal(_) | Expr::ValueLit(_) | Expr::Null => true,
        Expr::BinaryOp(left, _, right) | Expr::Coalesce(left, right) => {
            collect_simple_expr_deps(left, schema, out)
                && collect_simple_expr_deps(right, schema, out)
        }
        Expr::UnaryOp(_, inner) | Expr::Cast(inner, _) | Expr::JsonPath { base: inner, .. } => {
            collect_simple_expr_deps(inner, schema, out)
        }
        Expr::ScalarFunc(_, args) => args
            .iter()
            .all(|arg| collect_simple_expr_deps(arg, schema, out)),
        Expr::InList { expr, list, .. } => {
            collect_simple_expr_deps(expr, schema, out)
                && list
                    .iter()
                    .all(|item| collect_simple_expr_deps(item, schema, out))
        }
        Expr::Case { whens, else_expr } => {
            whens.iter().all(|(cond, then)| {
                collect_simple_expr_deps(cond, schema, out)
                    && collect_simple_expr_deps(then, schema, out)
            }) && else_expr
                .as_ref()
                .is_none_or(|e| collect_simple_expr_deps(e, schema, out))
        }
        Expr::QualifiedField { .. }
        | Expr::Param(_)
        | Expr::FunctionCall(..)
        | Expr::InSubquery { .. }
        | Expr::ExistsSubquery { .. }
        | Expr::Window { .. }
        | Expr::NestedQuery(_)
        | Expr::LinkPath { .. } => false,
    }
}

/// Whether evaluating `expr` on some row can record an arithmetic fault
/// (`eval::arith_fault`), which fails the whole statement.
///
/// The fault sources are integer `+ - * /` (overflow, zero divisor) and a
/// `like` whose pattern only a row supplies (a literal pattern is judged at
/// validation). This is deliberately conservative: arithmetic is flagged
/// whatever its operand types, and any construct not listed is flagged.
///
/// The bounded ordered paths use it to decline. Whether a fault surfaces
/// depends on which rows an expression is evaluated for. The generic `Sort`
/// evaluates expression keys lazily in its comparator (a secondary key only
/// for pairs tied on the earlier keys, no key at all for a single row) and the
/// generic `Filter` evaluates a residual on every row in range. A top-K heap or
/// an index walk that stops early evaluates a different set of rows, so it
/// would raise faults the generic path does not, and miss ones it does.
pub(super) fn expr_can_record_fault(expr: &Expr) -> bool {
    match expr {
        Expr::Field(_) | Expr::Literal(_) | Expr::ValueLit(_) | Expr::Null => false,
        Expr::BinaryOp(left, op, right) => {
            let op_can_fault = match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => true,
                BinOp::Like => !matches!(right.as_ref(), Expr::Literal(Literal::String(_))),
                BinOp::Eq
                | BinOp::Neq
                | BinOp::Lt
                | BinOp::Gt
                | BinOp::Lte
                | BinOp::Gte
                | BinOp::And
                | BinOp::Or => false,
            };
            op_can_fault || expr_can_record_fault(left) || expr_can_record_fault(right)
        }
        Expr::Coalesce(left, right) => expr_can_record_fault(left) || expr_can_record_fault(right),
        Expr::UnaryOp(_, inner) | Expr::Cast(inner, _) | Expr::JsonPath { base: inner, .. } => {
            expr_can_record_fault(inner)
        }
        Expr::ScalarFunc(_, args) => args.iter().any(expr_can_record_fault),
        Expr::InList { expr, list, .. } => {
            expr_can_record_fault(expr) || list.iter().any(expr_can_record_fault)
        }
        Expr::Case { whens, else_expr } => {
            whens
                .iter()
                .any(|(cond, then)| expr_can_record_fault(cond) || expr_can_record_fault(then))
                || else_expr.as_deref().is_some_and(expr_can_record_fault)
        }
        Expr::QualifiedField { .. }
        | Expr::Param(_)
        | Expr::FunctionCall(..)
        | Expr::InSubquery { .. }
        | Expr::ExistsSubquery { .. }
        | Expr::Window { .. }
        | Expr::NestedQuery(_)
        | Expr::LinkPath { .. } => true,
    }
}

mod aggregate;
mod coerce;
mod dispatch;
mod fast_paths;
mod group_stream;
mod index_page;
mod join;
mod lowering;
mod mutation;
mod scan;
mod top_k;
mod validate;

use lowering::{stored_json_path_expr, synthesize_expr_range_predicate};

pub(crate) use aggregate::{
    aggregate_rows, aggregate_rows_with_provenance, exec_group_by, exec_group_by_with_provenance,
    execute_window,
};
#[cfg(test)]
pub(crate) use aggregate::{compute_group_aggregate, GroupAggregateContext};
pub(crate) use dispatch::{nested_fields_have_via_link, scan_source_table};
#[cfg(test)]
pub(crate) use join::check_nested_loop_pair_limit;
pub(crate) use join::execute_materialized_join;
pub(crate) use lowering::{
    format_plan_tree, range_matches, synthesize_range_predicate, LoweredPlan,
};
pub(crate) use validate::{predicate_column_indices_json, validate_plan};
