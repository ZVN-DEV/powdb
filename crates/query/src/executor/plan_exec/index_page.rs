//! Bounded ordered pages over a column B+tree index.
//!
//! Serves `[Project](Limit([Offset](Sort([k], source))))` when a single-column
//! index covers the full ORDER BY (exact single key, direction, order-faithful
//! type, and `NULLS LAST` eligibility) and any residual filter on a range scan
//! is applied during the walk. Multi-key ORDER BY (leading-key-only match)
//! deliberately declines so the bounded top-K path handles tie-breaking by
//! secondary keys.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::ops::{Bound, ControlFlow};

use powdb_storage::btree::BTREE_VERSION;
use powdb_storage::table::Table;

use crate::executor::contains_subquery;
use crate::executor::eval::{eval_expr, eval_predicate, literal_to_value};
use crate::executor::Engine;
use crate::result::{QueryError, QueryResult};

use super::*;

enum ProjectionSpec<'a> {
    AllColumns,
    PlainColumns(Vec<usize>),
    Computed {
        dep_indices: Vec<usize>,
        dep_names: Vec<String>,
        fields: &'a [ProjectField],
    },
}

struct ResidualSpec<'a> {
    predicate: &'a Expr,
    col_indices: Vec<usize>,
    col_names: Vec<String>,
}

/// Whether `col_type`'s index key order matches `Value::Ord` (`compare_order_values`).
///
/// Unique indexes store raw `Value` keys; non-unique indexes store composite
/// `(encode_composite_value, rid)` bytes where `Bytes` and `Json` are
/// length-prefixed (length-first, not lexicographic) and pre-v3 `Str` keys did
/// not NUL-escape.
///
/// A non-unique `DateTime` index is not trusted either. A PowQL datetime
/// literal is written as `Value::Int`, so its composite key carries the `Int`
/// type tag, while `now()`, `alter ... add index` and the storage API write
/// `DateTime`-tagged keys. Every `Int`-tagged key sorts before every
/// `DateTime`-tagged one whatever the timestamps, and update / delete remove
/// the old key by the heap's `DateTime` value, so they leave the `Int`-tagged
/// entry behind. Walking such an index misorders rows, returns a row twice
/// and miscounts an `offset`. A unique index stores raw values, and
/// `Value::cmp` orders `Int` and `DateTime` numerically, so it stays eligible.
fn index_order_matches_value_ord(col_type: TypeId, is_unique: bool, format_version: u16) -> bool {
    match col_type {
        TypeId::Int | TypeId::Float | TypeId::Bool | TypeId::Uuid => true,
        TypeId::DateTime => is_unique,
        TypeId::Str => is_unique || format_version >= BTREE_VERSION,
        TypeId::Bytes => is_unique,
        TypeId::Json | TypeId::Empty => false,
    }
}

fn fetch_output_row(
    tbl: &Table,
    rid: RowId,
    projection: &ProjectionSpec<'_>,
    memory_limit: usize,
) -> Result<Option<Vec<Value>>, QueryError> {
    #[cfg(feature = "testing")]
    crate::executor::work_stats::record_heap_fetch();

    let row = match projection {
        ProjectionSpec::AllColumns => tbl.get(rid).map_err(QueryError::from_storage_io)?,
        ProjectionSpec::PlainColumns(indices) => tbl
            .get_projected(rid, indices)
            .map_err(QueryError::from_storage_io)?,
        ProjectionSpec::Computed {
            dep_indices,
            dep_names,
            fields,
        } => {
            let Some(dep_vals) = tbl
                .get_projected(rid, dep_indices)
                .map_err(QueryError::from_storage_io)?
            else {
                return Ok(None);
            };
            Some(
                fields
                    .iter()
                    .map(|field| eval_expr(&field.expr, &dep_vals, dep_names))
                    .collect(),
            )
        }
    };
    if let Some(ref row) = row {
        mem_budget::charge(mem_budget::estimate_row_size(row), memory_limit)?;
    }
    Ok(row)
}

fn passes_residual(
    tbl: &Table,
    rid: RowId,
    residual: &ResidualSpec<'_>,
) -> Result<bool, QueryError> {
    #[cfg(feature = "testing")]
    crate::executor::work_stats::record_heap_fetch();

    let Some(vals) = tbl
        .get_projected(rid, &residual.col_indices)
        .map_err(QueryError::from_storage_io)?
    else {
        return Ok(false);
    };
    Ok(eval_predicate(
        residual.predicate,
        &vals,
        &residual.col_names,
    ))
}

impl Engine {
    /// Serve a bounded ordered page directly from a column B+tree index when
    /// the index order covers the full ORDER BY, null ordering, and any
    /// residual predicate on a driving range scan. Both mutable and read-only
    /// admission surfaces call this helper.
    pub(crate) fn try_bounded_index_page(
        &self,
        plan: &PlanNode,
    ) -> Result<Option<QueryResult>, QueryError> {
        let (plan, fields) = match plan {
            PlanNode::Project { input, fields } => (input.as_ref(), Some(fields.as_slice())),
            _ => (plan, None),
        };
        let PlanNode::Limit { input, count } = plan else {
            return Ok(None);
        };
        let Some(limit) = literal_limit(count) else {
            return Ok(None);
        };
        let (sort_node, offset) = match input.as_ref() {
            PlanNode::Offset { input, count } => {
                let Some(offset) = literal_limit(count) else {
                    return Ok(None);
                };
                (input.as_ref(), offset)
            }
            other => (other, 0usize),
        };
        let PlanNode::Sort { input, keys } = sort_node else {
            return Ok(None);
        };
        // Full ORDER BY coverage only: a multi-key ORDER BY cannot stop early
        // on a single-column index because ties on the leading key must be
        // broken by subsequent keys.
        let [SortKey {
            expr: Expr::Field(sort_column),
            descending,
        }] = keys.as_slice()
        else {
            return Ok(None);
        };
        let descending = *descending;

        let (table, start, end, residual_expr) = match input.as_ref() {
            PlanNode::SeqScan { table } => (table, None, None, None),
            PlanNode::RangeScan {
                table,
                column,
                start,
                end,
            } if column == sort_column => (table, start.as_ref(), end.as_ref(), None),
            PlanNode::Filter {
                input: filter_input,
                predicate,
            } if !contains_subquery(predicate) => match filter_input.as_ref() {
                PlanNode::RangeScan {
                    table,
                    column,
                    start,
                    end,
                } if column == sort_column => {
                    (table, start.as_ref(), end.as_ref(), Some(predicate))
                }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };

        if self.generic_path_forced("bounded-index-page") || self.view_registry.is_dirty(table) {
            return Ok(None);
        }
        let Some(tbl) = self.catalog.get_table(table) else {
            return Ok(None);
        };
        let schema = tbl.schema();
        let Some(sort_index) = schema.column_index(sort_column) else {
            return Ok(None);
        };
        let Some(is_unique) = tbl.is_index_unique(sort_column) else {
            return Ok(None);
        };
        let Some(index) = tbl.index(sort_column) else {
            return Ok(None);
        };
        let col_type = schema.columns[sort_index].type_id;
        if !index_order_matches_value_ord(col_type, is_unique, index.format_version()) {
            return Ok(None);
        }
        if col_type == TypeId::Bytes && (start.is_some() || end.is_some()) {
            return Ok(None);
        }

        let start_value = start.map(|(expr, _)| literal_to_value(expr)).transpose()?;
        let end_value = end.map(|(expr, _)| literal_to_value(expr)).transpose()?;
        if start_value
            .iter()
            .chain(end_value.iter())
            .any(|value| value.is_empty() || value.type_id() != col_type)
        {
            return Ok(None);
        }
        let start_inclusive = start.is_none_or(|(_, inc)| *inc);
        let end_inclusive = end.is_none_or(|(_, inc)| *inc);

        let residual_spec = match residual_expr {
            Some(predicate) => {
                // `limit == 0` with a residual filter falls back so any
                // arithmetic fault inside the residual still surfaces.
                if limit == 0 {
                    return Ok(None);
                }
                // The walk stops at the page boundary, so it evaluates the
                // residual on fewer rows than the generic `Filter(RangeScan)`,
                // which evaluates it on every row in range. A residual that can
                // record an arithmetic fault would then return rows where the
                // generic path fails the statement.
                if expr_can_record_fault(predicate) {
                    return Ok(None);
                }
                let mut col_indices = Vec::new();
                if !collect_simple_expr_deps(predicate, schema, &mut col_indices) {
                    return Ok(None);
                }
                col_indices.sort_unstable();
                col_indices.dedup();
                let col_names = col_indices
                    .iter()
                    .map(|&idx| schema.columns[idx].name.clone())
                    .collect();
                Some(ResidualSpec {
                    predicate,
                    col_indices,
                    col_names,
                })
            }
            None => None,
        };

        let projection = match fields {
            None => ProjectionSpec::AllColumns,
            Some(fields) => {
                let plain: Option<Vec<usize>> = fields
                    .iter()
                    .map(|field| match &field.expr {
                        Expr::Field(name) => schema.column_index(name),
                        _ => None,
                    })
                    .collect();
                if let Some(indices) = plain {
                    ProjectionSpec::PlainColumns(indices)
                } else {
                    // Computed projection: decode only dependency columns for
                    // the winning rows. If any field cannot be evaluated on
                    // plain row dependencies, decline so `Project` recurses
                    // into `Limit`, which still runs the bounded index page.
                    let mut dep_indices = Vec::new();
                    for field in fields {
                        if !collect_simple_expr_deps(&field.expr, schema, &mut dep_indices) {
                            return Ok(None);
                        }
                    }
                    dep_indices.sort_unstable();
                    dep_indices.dedup();
                    let dep_names = dep_indices
                        .iter()
                        .map(|&idx| schema.columns[idx].name.clone())
                        .collect();
                    ProjectionSpec::Computed {
                        dep_indices,
                        dep_names,
                        fields,
                    }
                }
            }
        };

        let columns: Vec<String> = match fields {
            Some(fields) => fields
                .iter()
                .map(|field| {
                    field
                        .alias
                        .clone()
                        .unwrap_or_else(|| projection_output_name(&field.expr))
                })
                .collect(),
            None => schema.columns.iter().map(|col| col.name.clone()).collect(),
        };

        if limit == 0 {
            return Ok(Some(QueryResult::Rows {
                columns,
                rows: Vec::new(),
            }));
        }

        // Plain column indexes omit NULLs (`Value::Empty`). Since ORDER BY is
        // NULLS LAST in both ASC and DESC, an unfiltered nullable order is
        // still eligible whenever the index holds at least `offset + limit`
        // non-null entries (so no NULL can reach the output window).
        let nulls_excluded =
            schema.columns[sort_index].required || start.is_some() || end.is_some();
        if !nulls_excluded {
            let Some(needed) = offset.checked_add(limit) else {
                return Ok(None);
            };
            if (index.stats().total_entries as usize) < needed {
                return Ok(None);
            }
        }

        // Inverted or empty range bounds cannot match any row.
        if let (Some(lo), Some(hi)) = (&start_value, &end_value) {
            let empty_range = match lo.cmp(hi) {
                Ordering::Greater => true,
                Ordering::Equal => !start_inclusive || !end_inclusive,
                Ordering::Less => false,
            };
            if empty_range {
                return Ok(Some(QueryResult::Rows {
                    columns,
                    rows: Vec::new(),
                }));
            }
        }

        fn to_bound(value: Option<&Value>, inclusive: bool) -> Bound<&Value> {
            match (value, inclusive) {
                (Some(value), true) => Bound::Included(value),
                (Some(value), false) => Bound::Excluded(value),
                (None, _) => Bound::Unbounded,
            }
        }
        let start_bound = to_bound(start_value.as_ref(), start_inclusive);
        let end_bound = to_bound(end_value.as_ref(), end_inclusive);

        let memory_limit = self.query_memory_limit();
        let mut rows: Vec<Vec<Value>> = Vec::with_capacity(limit.min(4_096));

        if is_unique || !descending {
            let skip = if residual_spec.is_none() { offset } else { 0 };
            let mut remaining_offset = if residual_spec.is_some() { offset } else { 0 };
            let mut on_entry = |rid: RowId| -> Result<ControlFlow<()>, QueryError> {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_index_entry();

                if let Some(ref residual) = residual_spec {
                    if !passes_residual(tbl, rid, residual)? {
                        return Ok(ControlFlow::Continue(()));
                    }
                    if remaining_offset > 0 {
                        remaining_offset -= 1;
                        return Ok(ControlFlow::Continue(()));
                    }
                }
                if let Some(row) = fetch_output_row(tbl, rid, &projection, memory_limit)? {
                    rows.push(row);
                    if rows.len() == limit {
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            };

            if is_unique {
                if descending {
                    index.try_for_each_range_rev(
                        start_bound,
                        end_bound,
                        skip,
                        crate::cancel::check,
                        |_key, rid| on_entry(rid),
                    )?;
                } else {
                    index.try_for_each_range_skip(
                        start_bound,
                        end_bound,
                        skip,
                        crate::cancel::check,
                        |_key, rid| on_entry(rid),
                    )?;
                }
            } else {
                index.try_for_each_composite_range_skip(
                    start_bound,
                    end_bound,
                    skip,
                    crate::cancel::check,
                    |_prefix, rid| on_entry(rid),
                )?;
            }
        } else {
            // Non-unique descending walk: equal-key entries arrive in
            // descending RowId order. Buffer each equal-key group in a bounded
            // deque of size `remaining_offset + remaining_limit` and flush
            // backwards so tie order matches the generic stable sort
            // (ascending scan/RowId order).
            let mut remaining_offset = offset;
            let mut current_prefix: Vec<u8> = Vec::new();
            let mut has_group = false;
            let mut group_rids: VecDeque<RowId> = VecDeque::new();
            let mut charged_slots: usize = 0;

            let flush_group = |group_rids: &mut VecDeque<RowId>,
                               remaining_offset: &mut usize,
                               rows: &mut Vec<Vec<Value>>|
             -> Result<bool, QueryError> {
                while let Some(rid) = group_rids.pop_back() {
                    if *remaining_offset > 0 {
                        *remaining_offset -= 1;
                    } else if let Some(row) = fetch_output_row(tbl, rid, &projection, memory_limit)?
                    {
                        rows.push(row);
                        if rows.len() == limit {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            };

            index.try_for_each_composite_range_rev(
                start_bound,
                end_bound,
                crate::cancel::check,
                |prefix, rid| {
                    #[cfg(feature = "testing")]
                    crate::executor::work_stats::record_index_entry();

                    if has_group && current_prefix.as_slice() != prefix {
                        if flush_group(&mut group_rids, &mut remaining_offset, &mut rows)? {
                            return Ok(ControlFlow::Break(()));
                        }
                        current_prefix.clear();
                        current_prefix.extend_from_slice(prefix);
                    } else if !has_group {
                        current_prefix.extend_from_slice(prefix);
                        has_group = true;
                    }

                    if let Some(ref residual) = residual_spec {
                        if !passes_residual(tbl, rid, residual)? {
                            return Ok(ControlFlow::Continue(()));
                        }
                    }

                    let group_window =
                        remaining_offset.saturating_add(limit.saturating_sub(rows.len()));
                    if group_window == 0 {
                        return Ok(ControlFlow::Break(()));
                    }
                    if group_rids.len() == group_window {
                        let _ = group_rids.pop_front();
                    } else if group_rids.len() >= charged_slots {
                        let batch = 64usize;
                        mem_budget::charge(
                            batch.saturating_mul(std::mem::size_of::<RowId>()),
                            memory_limit,
                        )?;
                        charged_slots = charged_slots.saturating_add(batch);
                    }
                    group_rids.push_back(rid);
                    Ok(ControlFlow::Continue(()))
                },
            )?;

            if rows.len() < limit && !group_rids.is_empty() {
                let _ = flush_group(&mut group_rids, &mut remaining_offset, &mut rows)?;
            }
        }

        // Defensive check for unfiltered nullable orders: if the index did not
        // produce a full page of live non-null rows, decline so NULL rows are
        // not dropped.
        if !nulls_excluded && rows.len() < limit {
            return Ok(None);
        }

        Ok(Some(QueryResult::Rows { columns, rows }))
    }
}
