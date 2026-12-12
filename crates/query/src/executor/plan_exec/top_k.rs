//! Generalized multi-key bounded top-K and late projection (ENG-8086).
//!
//! Serves `[Project](Limit([Offset](Sort(keys, SeqScan | Filter(SeqScan)))))`
//! without materializing or sorting the full table:
//!
//! - Keeps a bounded max-heap of at most `offset + limit` rank entries
//!   keyed by `(sort keys, scan seq)` plus the row's physical [`RowId`].
//! - Decodes only predicate and sort-key dependencies during the scan (and
//!   rejects non-contenders on the leading sort key before reading secondary
//!   keys or touching the heap).
//! - Fetches and projects only the `<= limit` winning [`RowId`]s after
//!   draining and slicing off `offset` (late projection).
//! - Enforces `NULLS LAST` per sort key in both ASC and DESC, preserves exact
//!   scan-order stability on ties, handles overflow (v2) tables without
//!   reading unreferenced overflow chains, honors cooperative cancellation,
//!   and charges working and output memory against [`mem_budget`].

use std::cmp::Ordering;
use std::ops::ControlFlow;

use powdb_storage::row::{decode_column, RowLayout, RowLayoutMismatch};
use powdb_storage::table::{OnDiskSlot, Table};

use crate::cancel::CancelCheck;
use crate::executor::contains_subquery;
use crate::executor::eval::{eval_expr, eval_predicate};
use crate::executor::row_body_base;
use crate::executor::Engine;
use crate::result::{QueryError, QueryResult};

use super::fast_paths::{decode_projected_column, expr_forces_generic_on_overflow};
use super::*;

/// Cap eager heap pre-allocation so a hostile literal like `limit 99999999999`
/// cannot abort before reading a row. The heap still grows on demand up to the
/// true `offset + limit` while charging `mem_budget`.
const TOPN_PREALLOC_CAP: usize = 4_096;

/// Batch granularity for charging fixed-size heap growth to `mem_budget`.
const BUDGET_BATCH_ENTRIES: usize = 64;

const SIGN_BIT: u64 = 1u64 << 63;

enum TopKProjection<'a> {
    AllColumns,
    PlainColumns(Vec<usize>),
    Computed {
        dep_indices: Vec<usize>,
        dep_names: Vec<String>,
        fields: &'a [ProjectField],
    },
}

#[derive(Clone, Copy)]
enum FixedKeyKind {
    IntAsc,
    IntDesc,
    FloatAsc,
    FloatDesc,
    BoolAsc,
    BoolDesc,
}

#[derive(Clone, Copy)]
struct FixedKeySpec {
    bitmap_byte: usize,
    bitmap_bit: u32,
    body_data_offset: usize,
    kind: FixedKeyKind,
}

#[derive(Clone, Copy)]
struct Fixed1Entry {
    key: u64,
    seq: u64,
    rid: RowId,
}

#[derive(Clone, Copy)]
struct Fixed2Entry {
    k0: (bool, u64),
    k1: (bool, u64),
    seq: u64,
    rid: RowId,
}

struct FixedNEntry {
    keys: Vec<(bool, u64)>,
    seq: u64,
    rid: RowId,
}

struct Str1Entry {
    key: String,
    seq: u64,
    rid: RowId,
}

struct GeneralEntry {
    keys: Vec<Value>,
    seq: u64,
    rid: RowId,
}

#[inline]
fn sift_up<T>(heap: &mut [T], mut idx: usize, cmp: &impl Fn(&T, &T) -> Ordering) {
    while idx > 0 {
        let parent = (idx - 1) / 2;
        if cmp(&heap[idx], &heap[parent]) == Ordering::Greater {
            heap.swap(idx, parent);
            idx = parent;
        } else {
            break;
        }
    }
}

#[inline]
fn sift_down<T>(heap: &mut [T], mut idx: usize, cmp: &impl Fn(&T, &T) -> Ordering) {
    let len = heap.len();
    loop {
        let left = idx * 2 + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let largest = if right < len && cmp(&heap[right], &heap[left]) == Ordering::Greater {
            right
        } else {
            left
        };
        if cmp(&heap[largest], &heap[idx]) == Ordering::Greater {
            heap.swap(idx, largest);
            idx = largest;
        } else {
            break;
        }
    }
}

#[inline]
fn heap_push<T>(heap: &mut Vec<T>, item: T, cmp: &impl Fn(&T, &T) -> Ordering) {
    heap.push(item);
    let last = heap.len() - 1;
    sift_up(heap, last, cmp);
}

/// `None` when the row is too short to hold the key: a row that does not fit
/// its table's layout, which callers report as `CorruptData` (ENG-9355)
/// rather than leave out of the result.
#[inline]
fn read_fixed_rank(data: &[u8], base: usize, spec: &FixedKeySpec) -> Option<(bool, u64)> {
    let bitmap_off = base + 2 + spec.bitmap_byte;
    if data.len() <= bitmap_off {
        return None;
    }
    if (data[bitmap_off] >> spec.bitmap_bit) & 1 != 0 {
        return Some((true, 0));
    }
    let off = base + spec.body_data_offset;
    let rank = match spec.kind {
        FixedKeyKind::IntAsc => {
            if data.len() < off + 8 {
                return None;
            }
            let raw = u64::from_le_bytes(data[off..off + 8].try_into().ok()?);
            raw ^ SIGN_BIT
        }
        FixedKeyKind::IntDesc => {
            if data.len() < off + 8 {
                return None;
            }
            let raw = u64::from_le_bytes(data[off..off + 8].try_into().ok()?);
            !(raw ^ SIGN_BIT)
        }
        FixedKeyKind::FloatAsc => {
            if data.len() < off + 8 {
                return None;
            }
            let raw = u64::from_le_bytes(data[off..off + 8].try_into().ok()?);
            f64_bits_to_sortable_u64(raw)
        }
        FixedKeyKind::FloatDesc => {
            if data.len() < off + 8 {
                return None;
            }
            let raw = u64::from_le_bytes(data[off..off + 8].try_into().ok()?);
            !f64_bits_to_sortable_u64(raw)
        }
        FixedKeyKind::BoolAsc => {
            if data.len() <= off {
                return None;
            }
            u64::from(data[off] != 0)
        }
        FixedKeyKind::BoolDesc => {
            if data.len() <= off {
                return None;
            }
            u64::from(data[off] == 0)
        }
    };
    Some((false, rank))
}

/// Compare raw on-disk UTF-8 bytes (under `String::from_utf8_lossy` semantics)
/// against an already-valid UTF-8 slice without allocating on valid ASCII.
#[inline]
fn cmp_raw_lossy_to_valid(raw: &[u8], valid: &[u8]) -> Ordering {
    let min_len = raw.len().min(valid.len());
    let mut i = 0;
    while i < min_len {
        let rb = raw[i];
        let vb = valid[i];
        if rb != vb {
            // `valid` is valid UTF-8 and `raw[..i] == valid[..i]`. When `vb`
            // is not a continuation byte, `i` is a UTF-8 char boundary, so
            // `raw[..i]` is complete valid UTF-8. An ASCII `rb` cannot expand
            // to U+FFFD, so `rb.cmp(&vb)` is exact at the first differing byte.
            if rb < 0x80 && (vb & 0xC0) != 0x80 {
                return rb.cmp(&vb);
            }
            return String::from_utf8_lossy(raw).as_bytes().cmp(valid);
        }
        i += 1;
    }
    if raw.len() == valid.len() {
        Ordering::Equal
    } else if raw.len() > valid.len() {
        Ordering::Greater
    } else if (valid[raw.len()] & 0xC0) != 0x80 {
        Ordering::Less
    } else {
        String::from_utf8_lossy(raw).as_bytes().cmp(valid)
    }
}

#[inline]
fn write_lossy_into(buf: &mut String, raw: &[u8]) {
    buf.clear();
    match std::str::from_utf8(raw) {
        Ok(s) => buf.push_str(s),
        Err(_) => buf.push_str(&String::from_utf8_lossy(raw)),
    }
}

/// Walk live on-disk rows with cooperative cancellation only when a cancel
/// token is installed, recording `seq_rows` under `testing`.
#[inline]
fn visit_on_disk_rows_cancellable<F>(tbl: &Table, mut f: F) -> Result<(), QueryError>
where
    F: FnMut(RowId, OnDiskSlot<'_>) -> Result<ControlFlow<()>, QueryError>,
{
    let poll = crate::cancel::has_active_install();
    let mut cancel = CancelCheck::new();
    let mut err: Option<QueryError> = None;
    tbl.try_for_each_on_disk_row(|rid, slot| {
        #[cfg(feature = "testing")]
        crate::executor::work_stats::record_seq_row();

        if poll {
            if let Err(cancel_err) = cancel.tick() {
                err = Some(cancel_err);
                return ControlFlow::Break(());
            }
        }
        match f(rid, slot) {
            Ok(flow) => flow,
            Err(e) => {
                err = Some(e);
                ControlFlow::Break(())
            }
        }
    })
    .map_err(QueryError::from_storage_io)?;
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Charge fixed-size entry growth in small batches to avoid per-row TLS work.
#[inline]
fn charge_fixed_batch(
    current_entries: usize,
    charged_entries: &mut usize,
    entry_bytes: usize,
    memory_limit: usize,
) -> Result<(), QueryError> {
    if current_entries >= *charged_entries {
        let batch = BUDGET_BATCH_ENTRIES;
        mem_budget::charge(batch.saturating_mul(entry_bytes), memory_limit)?;
        *charged_entries = charged_entries.saturating_add(batch);
    }
    Ok(())
}

/// Capacity for the winning `RowId` list of a single-key tier.
///
/// `limit` comes straight from the query text, so it must never size an
/// allocation on its own: `limit 9223372036854775807` overflowed `Vec`'s
/// capacity, and a smaller huge literal asked the allocator for hundreds of
/// gigabytes and aborted the process. The output can hold at most the entries
/// actually collected (the heap plus the NULL tail), whatever the literal says.
#[inline]
fn winning_capacity(limit: usize, heap_len: usize, null_len: usize) -> usize {
    limit.min(heap_len.saturating_add(null_len))
}

fn estimate_general_entry_size(keys: &[Value]) -> usize {
    let mut total = std::mem::size_of::<GeneralEntry>();
    for value in keys {
        total = total.saturating_add(mem_budget::estimate_value_size(value));
    }
    total
}

fn materialize_winning_rids(
    tbl: &Table,
    winning_rids: &[RowId],
    projection: &TopKProjection<'_>,
    columns: Vec<String>,
    memory_limit: usize,
) -> Result<QueryResult, QueryError> {
    if winning_rids.is_empty() {
        return Ok(QueryResult::Rows {
            columns,
            rows: Vec::new(),
        });
    }
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(winning_rids.len().min(4_096));
    let mut cancel = CancelCheck::new();

    for chunk in winning_rids.chunks(4_096) {
        for _ in chunk {
            cancel.tick()?;
            #[cfg(feature = "testing")]
            crate::executor::work_stats::record_heap_fetch();
        }
        match projection {
            TopKProjection::AllColumns => {
                let fetched = if chunk.len() == 1 {
                    vec![tbl.get(chunk[0]).map_err(QueryError::from_storage_io)?]
                } else {
                    tbl.get_many(chunk, 16)
                        .map_err(QueryError::from_storage_io)?
                };
                for row in fetched.into_iter().flatten() {
                    mem_budget::charge(mem_budget::estimate_row_size(&row), memory_limit)?;
                    rows.push(row);
                }
            }
            TopKProjection::PlainColumns(indices) => {
                let fetched = if chunk.len() == 1 {
                    vec![tbl
                        .get_projected(chunk[0], indices)
                        .map_err(QueryError::from_storage_io)?]
                } else {
                    tbl.get_many_projected(chunk, indices, 16)
                        .map_err(QueryError::from_storage_io)?
                };
                for row in fetched.into_iter().flatten() {
                    mem_budget::charge(mem_budget::estimate_row_size(&row), memory_limit)?;
                    rows.push(row);
                }
            }
            TopKProjection::Computed {
                dep_indices,
                dep_names,
                fields,
            } => {
                let fetched = if chunk.len() == 1 {
                    vec![tbl
                        .get_projected(chunk[0], dep_indices)
                        .map_err(QueryError::from_storage_io)?]
                } else {
                    tbl.get_many_projected(chunk, dep_indices, 16)
                        .map_err(QueryError::from_storage_io)?
                };
                for dep_vals in fetched.into_iter().flatten() {
                    let row: Vec<Value> = fields
                        .iter()
                        .map(|field| eval_expr(&field.expr, &dep_vals, dep_names))
                        .collect();
                    mem_budget::charge(mem_budget::estimate_row_size(&row), memory_limit)?;
                    rows.push(row);
                }
            }
        }
    }

    Ok(QueryResult::Rows { columns, rows })
}

impl Engine {
    /// Serve `[Project](Limit([Offset](Sort(keys, SeqScan | Filter(SeqScan)))))`
    /// with a bounded top-K heap of size `offset + limit` and late projection
    /// of the `<= limit` winning rows. Shared by both mutable and read-only
    /// dispatchers.
    pub(crate) fn try_top_k_scan(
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
        if keys.is_empty() {
            return Ok(None);
        }
        let (table, predicate): (&str, Option<&Expr>) = match input.as_ref() {
            PlanNode::SeqScan { table } => (table.as_str(), None),
            PlanNode::Filter {
                input: filter_input,
                predicate,
            } if !contains_subquery(predicate) => match filter_input.as_ref() {
                PlanNode::SeqScan { table } => (table.as_str(), Some(predicate)),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };

        if self.generic_path_forced("project-filter-sort-limit")
            || self.view_registry.is_dirty(table)
        {
            return Ok(None);
        }

        let Some(cap) = offset.checked_add(limit) else {
            return Ok(None);
        };
        let Some(tbl) = self.catalog.get_table(table) else {
            return Ok(None);
        };
        let schema = tbl.schema();

        // Validate projection dependencies. If a projection expression cannot be
        // evaluated from plain single-table dependencies, decline so `Project`
        // recurses into `Limit`, which still runs top-K with `fields = None`.
        let projection = match fields {
            None => TopKProjection::AllColumns,
            Some(fields) => {
                let plain: Option<Vec<usize>> = fields
                    .iter()
                    .map(|field| match &field.expr {
                        Expr::Field(name) => schema.column_index(name),
                        _ => None,
                    })
                    .collect();
                if let Some(indices) = plain {
                    TopKProjection::PlainColumns(indices)
                } else {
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
                    TopKProjection::Computed {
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
            None => schema.columns.iter().map(|c| c.name.clone()).collect(),
        };

        // Validate sort-key and predicate column dependencies.
        let mut all_plain_field_keys = true;
        let mut key_dep_check = Vec::new();
        for key in keys {
            if !matches!(key.expr, Expr::Field(_)) {
                all_plain_field_keys = false;
            }
            if !collect_simple_expr_deps(&key.expr, schema, &mut key_dep_check) {
                return Ok(None);
            }
            // The heap evaluates every key of every row that reaches it, and
            // rejects a row on its leading key before evaluating the rest. The
            // generic `Sort` evaluates expression keys lazily in its
            // comparator, so a key that can fault would raise errors the
            // generic path does not raise, and miss ones it does. Plain
            // columns and fault-free expressions keep the fast path.
            if expr_can_record_fault(&key.expr) {
                return Ok(None);
            }
        }
        let mut pred_dep_cols = Vec::new();
        if let Some(pred) = predicate {
            if !collect_simple_expr_deps(pred, schema, &mut pred_dep_cols) {
                return Ok(None);
            }
            pred_dep_cols.sort_unstable();
            pred_dep_cols.dedup();
        }

        if limit == 0 {
            if all_plain_field_keys && predicate.is_none() {
                return Ok(Some(QueryResult::Rows {
                    columns,
                    rows: Vec::new(),
                }));
            }
            // Fall back so any runtime arithmetic fault inside a filter or
            // sort expression still surfaces identically to the generic path.
            return Ok(None);
        }

        let all_columns: Vec<String> = schema.columns.iter().map(|c| c.name.clone()).collect();
        let fast = FastLayout::new(schema);
        let has_overflow = tbl.has_overflow_rows();

        let compiled_pred: Option<CompiledPredicate> = match predicate {
            Some(pred) => {
                if has_overflow && expr_forces_generic_on_overflow(pred, schema) {
                    None
                } else {
                    self.compile_predicate_unless_forced(
                        "project-filter-sort-limit:predicate",
                        pred,
                        &all_columns,
                        &fast,
                        schema,
                    )
                }
            }
            None => None,
        };

        let prealloc = cap.min(TOPN_PREALLOC_CAP);
        let memory_limit = self.query_memory_limit();
        let pred_ready_for_raw = predicate.is_none() || compiled_pred.is_some();

        let winning_rids = if !has_overflow && pred_ready_for_raw {
            // Tier 1: Single fixed-width 8-byte key (Int / DateTime / Float).
            if keys.len() == 1 {
                if let Expr::Field(col_name) = &keys[0].expr {
                    let col_idx = schema.column_index(col_name).expect("validated above");
                    let col_type = schema.columns[col_idx].type_id;
                    if matches!(col_type, TypeId::Int | TypeId::DateTime | TypeId::Float) {
                        let fixed_off = fast.fixed_offsets[col_idx]
                            .expect("fixed 8-byte column has fixed offset");
                        let rids = top_k_single_fixed8(
                            tbl,
                            col_idx / 8,
                            (col_idx % 8) as u32,
                            2 + fast.bitmap_size + fixed_off,
                            col_type == TypeId::Float,
                            keys[0].descending,
                            compiled_pred.as_ref(),
                            offset,
                            limit,
                            cap,
                            prealloc,
                            memory_limit,
                        )?;
                        return materialize_winning_rids(
                            tbl,
                            &rids,
                            &projection,
                            columns,
                            memory_limit,
                        )
                        .map(Some);
                    }
                    // Tier 2B: Single inline Str key (zero-alloc prefix compare).
                    if col_type == TypeId::Str {
                        let var_idx = fast.var_indices[col_idx].expect("str column has var index");
                        let rids = top_k_single_str(
                            tbl,
                            col_idx / 8,
                            (col_idx % 8) as u32,
                            var_idx,
                            2 + fast.bitmap_size + fast.fixed_region_size,
                            2 + fast.bitmap_size + fast.fixed_region_size + (fast.n_var + 1) * 2,
                            keys[0].descending,
                            compiled_pred.as_ref(),
                            offset,
                            limit,
                            cap,
                            prealloc,
                            memory_limit,
                        )?;
                        return materialize_winning_rids(
                            tbl,
                            &rids,
                            &projection,
                            columns,
                            memory_limit,
                        )
                        .map(Some);
                    }
                }
            }

            // Tier 2A: Multi-key fixed-width (Int / DateTime / Float / Bool).
            if keys.len() >= 2 {
                if let Some(specs) = build_multi_fixed_specs(keys, schema, &fast) {
                    let rids = if specs.len() == 2 {
                        top_k_multi_fixed2(
                            tbl,
                            specs[0],
                            specs[1],
                            compiled_pred.as_ref(),
                            offset,
                            cap,
                            prealloc,
                            memory_limit,
                        )?
                    } else {
                        top_k_multi_fixed_n(
                            tbl,
                            &specs,
                            compiled_pred.as_ref(),
                            offset,
                            cap,
                            prealloc,
                            memory_limit,
                        )?
                    };
                    return materialize_winning_rids(
                        tbl,
                        &rids,
                        &projection,
                        columns,
                        memory_limit,
                    )
                    .map(Some);
                }
            }

            // Tier 3 fallback for inline tables (expressions, mixed var+fixed,
            // Uuid/Bytes/Json/Bool single-key, etc.).
            top_k_general(
                tbl,
                schema,
                &all_columns,
                keys,
                predicate,
                compiled_pred.as_ref(),
                &pred_dep_cols,
                offset,
                cap,
                prealloc,
                memory_limit,
            )?
        } else {
            // Tier 3: Overflow tables or non-compiled predicates. Decodes only
            // predicate and sort-key dependency columns (reconstructing spilled
            // columns only if referenced by the predicate or sort keys).
            top_k_general(
                tbl,
                schema,
                &all_columns,
                keys,
                predicate,
                compiled_pred.as_ref(),
                &pred_dep_cols,
                offset,
                cap,
                prealloc,
                memory_limit,
            )?
        };

        materialize_winning_rids(tbl, &winning_rids, &projection, columns, memory_limit).map(Some)
    }
}

fn build_multi_fixed_specs(
    keys: &[SortKey],
    schema: &Schema,
    fast: &FastLayout,
) -> Option<Vec<FixedKeySpec>> {
    let mut specs = Vec::with_capacity(keys.len());
    for key in keys {
        let Expr::Field(name) = &key.expr else {
            return None;
        };
        let col_idx = schema.column_index(name)?;
        let fixed_off = fast.fixed_offsets[col_idx]?;
        let kind = match (schema.columns[col_idx].type_id, key.descending) {
            (TypeId::Int | TypeId::DateTime, false) => FixedKeyKind::IntAsc,
            (TypeId::Int | TypeId::DateTime, true) => FixedKeyKind::IntDesc,
            (TypeId::Float, false) => FixedKeyKind::FloatAsc,
            (TypeId::Float, true) => FixedKeyKind::FloatDesc,
            (TypeId::Bool, false) => FixedKeyKind::BoolAsc,
            (TypeId::Bool, true) => FixedKeyKind::BoolDesc,
            _ => return None,
        };
        specs.push(FixedKeySpec {
            bitmap_byte: col_idx / 8,
            bitmap_bit: (col_idx % 8) as u32,
            body_data_offset: 2 + fast.bitmap_size + fixed_off,
            kind,
        });
    }
    Some(specs)
}

#[allow(clippy::too_many_arguments)]
fn top_k_single_fixed8(
    tbl: &Table,
    bitmap_byte: usize,
    bitmap_bit: u32,
    body_data_offset: usize,
    is_float: bool,
    descending: bool,
    compiled_pred: Option<&CompiledPredicate>,
    offset: usize,
    limit: usize,
    cap: usize,
    prealloc: usize,
    memory_limit: usize,
) -> Result<Vec<RowId>, QueryError> {
    let mut heap: Vec<Fixed1Entry> = Vec::with_capacity(prealloc);
    let mut null_rids: Vec<RowId> = Vec::new();
    let mut seq: u64 = 0;
    let mut threshold: u64 = u64::MAX;
    let mut charged_entries: usize = 0;

    let cmp = |a: &Fixed1Entry, b: &Fixed1Entry| a.key.cmp(&b.key).then_with(|| a.seq.cmp(&b.seq));

    macro_rules! run_fixed8_loop {
        ($to_rank:expr) => {{
            let mut process = |rid: RowId, data: &[u8]| -> Result<ControlFlow<()>, QueryError> {
                let base = row_body_base(data);
                let off = base + body_data_offset;
                if data.len() < off + 8 || data.len() <= base + 2 + bitmap_byte {
                    return Err(RowLayoutMismatch.into());
                }
                if (data[base + 2 + bitmap_byte] >> bitmap_bit) & 1 != 0 {
                    if null_rids.len() < cap.saturating_sub(heap.len()) {
                        charge_fixed_batch(
                            heap.len() + null_rids.len(),
                            &mut charged_entries,
                            std::mem::size_of::<Fixed1Entry>(),
                            memory_limit,
                        )?;
                        null_rids.push(rid);
                    }
                    return Ok(ControlFlow::Continue(()));
                }
                let raw = u64::from_le_bytes(
                    data[off..off + 8]
                        .try_into()
                        .unwrap_or_else(|_| unreachable!()),
                );
                let key: u64 = ($to_rank)(raw);
                if heap.len() == cap {
                    if key >= threshold {
                        return Ok(ControlFlow::Continue(()));
                    }
                    seq += 1;
                    heap[0] = Fixed1Entry { key, seq, rid };
                    sift_down(&mut heap, 0, &cmp);
                    threshold = heap[0].key;
                } else {
                    charge_fixed_batch(
                        heap.len() + null_rids.len(),
                        &mut charged_entries,
                        std::mem::size_of::<Fixed1Entry>(),
                        memory_limit,
                    )?;
                    seq += 1;
                    heap_push(&mut heap, Fixed1Entry { key, seq, rid }, &cmp);
                    if heap.len() == cap {
                        threshold = heap[0].key;
                    }
                }
                Ok(ControlFlow::Continue(()))
            };
            if let Some(pred) = compiled_pred {
                visit_on_disk_rows_cancellable(tbl, |rid, slot| {
                    let data = slot.bytes();
                    if !pred(data) {
                        return Ok(ControlFlow::Continue(()));
                    }
                    process(rid, data)
                })?;
            } else {
                visit_on_disk_rows_cancellable(tbl, |rid, slot| process(rid, slot.bytes()))?;
            }
        }};
    }

    match (is_float, descending) {
        (false, false) => run_fixed8_loop!(|raw: u64| raw ^ SIGN_BIT),
        (false, true) => run_fixed8_loop!(|raw: u64| !(raw ^ SIGN_BIT)),
        (true, false) => run_fixed8_loop!(f64_bits_to_sortable_u64),
        (true, true) => run_fixed8_loop!(|raw: u64| !f64_bits_to_sortable_u64(raw)),
    }

    cooperative_stable_sort_by(&mut heap, memory_limit, cmp)?;
    let mut winning = Vec::with_capacity(winning_capacity(limit, heap.len(), null_rids.len()));
    if offset < heap.len() {
        let end = cap.min(heap.len());
        winning.extend(heap[offset..end].iter().map(|entry| entry.rid));
    }
    if winning.len() < limit {
        let null_skip = offset.saturating_sub(heap.len());
        let null_take = limit - winning.len();
        winning.extend(null_rids.into_iter().skip(null_skip).take(null_take));
    }
    Ok(winning)
}

#[allow(clippy::too_many_arguments)]
fn top_k_multi_fixed2(
    tbl: &Table,
    spec0: FixedKeySpec,
    spec1: FixedKeySpec,
    compiled_pred: Option<&CompiledPredicate>,
    offset: usize,
    cap: usize,
    prealloc: usize,
    memory_limit: usize,
) -> Result<Vec<RowId>, QueryError> {
    let mut heap: Vec<Fixed2Entry> = Vec::with_capacity(prealloc);
    let mut seq: u64 = 0;
    let mut threshold_k0: (bool, u64) = (true, u64::MAX);
    let mut charged_entries: usize = 0;

    let cmp = |a: &Fixed2Entry, b: &Fixed2Entry| {
        a.k0.cmp(&b.k0)
            .then_with(|| a.k1.cmp(&b.k1))
            .then_with(|| a.seq.cmp(&b.seq))
    };

    let mut process = |rid: RowId, data: &[u8]| -> Result<ControlFlow<()>, QueryError> {
        let base = row_body_base(data);
        let Some(k0) = read_fixed_rank(data, base, &spec0) else {
            return Err(RowLayoutMismatch.into());
        };
        if heap.len() == cap {
            // Fast rejection on leading key alone without decoding key 1.
            if k0 > threshold_k0 {
                return Ok(ControlFlow::Continue(()));
            }
            let Some(k1) = read_fixed_rank(data, base, &spec1) else {
                return Err(RowLayoutMismatch.into());
            };
            let top = &heap[0];
            if (k0, k1) >= (top.k0, top.k1) {
                return Ok(ControlFlow::Continue(()));
            }
            seq += 1;
            heap[0] = Fixed2Entry { k0, k1, seq, rid };
            sift_down(&mut heap, 0, &cmp);
            threshold_k0 = heap[0].k0;
        } else {
            let Some(k1) = read_fixed_rank(data, base, &spec1) else {
                return Err(RowLayoutMismatch.into());
            };
            charge_fixed_batch(
                heap.len(),
                &mut charged_entries,
                std::mem::size_of::<Fixed2Entry>(),
                memory_limit,
            )?;
            seq += 1;
            heap_push(&mut heap, Fixed2Entry { k0, k1, seq, rid }, &cmp);
            if heap.len() == cap {
                threshold_k0 = heap[0].k0;
            }
        }
        Ok(ControlFlow::Continue(()))
    };

    if let Some(pred) = compiled_pred {
        visit_on_disk_rows_cancellable(tbl, |rid, slot| {
            let data = slot.bytes();
            if !pred(data) {
                return Ok(ControlFlow::Continue(()));
            }
            process(rid, data)
        })?;
    } else {
        visit_on_disk_rows_cancellable(tbl, |rid, slot| process(rid, slot.bytes()))?;
    }

    cooperative_stable_sort_by(&mut heap, memory_limit, cmp)?;
    let end = cap.min(heap.len());
    if offset >= end {
        return Ok(Vec::new());
    }
    Ok(heap[offset..end].iter().map(|entry| entry.rid).collect())
}

#[allow(clippy::too_many_arguments)]
fn top_k_multi_fixed_n(
    tbl: &Table,
    specs: &[FixedKeySpec],
    compiled_pred: Option<&CompiledPredicate>,
    offset: usize,
    cap: usize,
    prealloc: usize,
    memory_limit: usize,
) -> Result<Vec<RowId>, QueryError> {
    let n_keys = specs.len();
    let mut heap: Vec<FixedNEntry> = Vec::with_capacity(prealloc);
    let mut scratch: Vec<(bool, u64)> = Vec::with_capacity(n_keys);
    let mut seq: u64 = 0;
    let mut threshold_k0: (bool, u64) = (true, u64::MAX);
    let mut charged_entries: usize = 0;
    let entry_bytes = std::mem::size_of::<FixedNEntry>()
        .saturating_add(n_keys.saturating_mul(std::mem::size_of::<(bool, u64)>()));

    let cmp =
        |a: &FixedNEntry, b: &FixedNEntry| a.keys.cmp(&b.keys).then_with(|| a.seq.cmp(&b.seq));

    let mut process = |rid: RowId, data: &[u8]| -> Result<ControlFlow<()>, QueryError> {
        let base = row_body_base(data);
        let Some(k0) = read_fixed_rank(data, base, &specs[0]) else {
            return Err(RowLayoutMismatch.into());
        };
        if heap.len() == cap {
            if k0 > threshold_k0 {
                return Ok(ControlFlow::Continue(()));
            }
            scratch.clear();
            scratch.push(k0);
            for spec in &specs[1..] {
                let Some(ki) = read_fixed_rank(data, base, spec) else {
                    return Err(RowLayoutMismatch.into());
                };
                scratch.push(ki);
            }
            if scratch.as_slice() >= heap[0].keys.as_slice() {
                return Ok(ControlFlow::Continue(()));
            }
            seq += 1;
            heap[0].keys.clear();
            heap[0].keys.extend_from_slice(&scratch);
            heap[0].seq = seq;
            heap[0].rid = rid;
            sift_down(&mut heap, 0, &cmp);
            threshold_k0 = heap[0].keys[0];
        } else {
            let mut keys_vec = Vec::with_capacity(n_keys);
            keys_vec.push(k0);
            for spec in &specs[1..] {
                let Some(ki) = read_fixed_rank(data, base, spec) else {
                    return Err(RowLayoutMismatch.into());
                };
                keys_vec.push(ki);
            }
            charge_fixed_batch(heap.len(), &mut charged_entries, entry_bytes, memory_limit)?;
            seq += 1;
            heap_push(
                &mut heap,
                FixedNEntry {
                    keys: keys_vec,
                    seq,
                    rid,
                },
                &cmp,
            );
            if heap.len() == cap {
                threshold_k0 = heap[0].keys[0];
            }
        }
        Ok(ControlFlow::Continue(()))
    };

    if let Some(pred) = compiled_pred {
        visit_on_disk_rows_cancellable(tbl, |rid, slot| {
            let data = slot.bytes();
            if !pred(data) {
                return Ok(ControlFlow::Continue(()));
            }
            process(rid, data)
        })?;
    } else {
        visit_on_disk_rows_cancellable(tbl, |rid, slot| process(rid, slot.bytes()))?;
    }

    cooperative_stable_sort_by(&mut heap, memory_limit, cmp)?;
    let end = cap.min(heap.len());
    if offset >= end {
        return Ok(Vec::new());
    }
    Ok(heap[offset..end].iter().map(|entry| entry.rid).collect())
}

#[allow(clippy::too_many_arguments)]
fn top_k_single_str(
    tbl: &Table,
    bitmap_byte: usize,
    bitmap_bit: u32,
    var_idx: usize,
    var_offset_table_start: usize,
    var_data_start: usize,
    descending: bool,
    compiled_pred: Option<&CompiledPredicate>,
    offset: usize,
    limit: usize,
    cap: usize,
    prealloc: usize,
    memory_limit: usize,
) -> Result<Vec<RowId>, QueryError> {
    let mut heap: Vec<Str1Entry> = Vec::with_capacity(prealloc);
    let mut null_rids: Vec<RowId> = Vec::new();
    let mut seq: u64 = 0;
    let mut charged_nulls: usize = 0;
    let off_pos_rel = var_offset_table_start + var_idx * 2;

    let cmp = |a: &Str1Entry, b: &Str1Entry| {
        let key_cmp = if descending {
            b.key.cmp(&a.key)
        } else {
            a.key.cmp(&b.key)
        };
        key_cmp.then_with(|| a.seq.cmp(&b.seq))
    };

    let mut process = |rid: RowId, data: &[u8]| -> Result<ControlFlow<()>, QueryError> {
        let base = row_body_base(data);
        let bm_off = base + 2 + bitmap_byte;
        if data.len() <= bm_off {
            return Err(RowLayoutMismatch.into());
        }
        if (data[bm_off] >> bitmap_bit) & 1 != 0 {
            if null_rids.len() < cap.saturating_sub(heap.len()) {
                charge_fixed_batch(
                    null_rids.len(),
                    &mut charged_nulls,
                    std::mem::size_of::<RowId>(),
                    memory_limit,
                )?;
                null_rids.push(rid);
            }
            return Ok(ControlFlow::Continue(()));
        }
        let off_pos = base + off_pos_rel;
        if data.len() < off_pos + 4 {
            return Err(RowLayoutMismatch.into());
        }
        let var_start = u16::from_le_bytes([data[off_pos], data[off_pos + 1]]) as usize;
        let var_end = u16::from_le_bytes([data[off_pos + 2], data[off_pos + 3]]) as usize;
        let abs_start = base + var_data_start + var_start;
        let abs_end = base + var_data_start + var_end;
        if abs_end > data.len() || abs_start > abs_end {
            return Err(RowLayoutMismatch.into());
        }
        let raw_bytes = &data[abs_start..abs_end];

        if heap.len() == cap {
            let ord = cmp_raw_lossy_to_valid(raw_bytes, heap[0].key.as_bytes());
            let better = if descending {
                ord == Ordering::Greater
            } else {
                ord == Ordering::Less
            };
            if !better {
                return Ok(ControlFlow::Continue(()));
            }
            let old_cap = heap[0].key.capacity();
            write_lossy_into(&mut heap[0].key, raw_bytes);
            let new_cap = heap[0].key.capacity();
            if new_cap > old_cap {
                mem_budget::charge(new_cap - old_cap, memory_limit)?;
            }
            seq += 1;
            heap[0].seq = seq;
            heap[0].rid = rid;
            sift_down(&mut heap, 0, &cmp);
        } else {
            let mut owned = String::with_capacity(raw_bytes.len());
            write_lossy_into(&mut owned, raw_bytes);
            mem_budget::charge(
                std::mem::size_of::<Str1Entry>().saturating_add(owned.capacity()),
                memory_limit,
            )?;
            seq += 1;
            heap_push(
                &mut heap,
                Str1Entry {
                    key: owned,
                    seq,
                    rid,
                },
                &cmp,
            );
        }
        Ok(ControlFlow::Continue(()))
    };

    if let Some(pred) = compiled_pred {
        visit_on_disk_rows_cancellable(tbl, |rid, slot| {
            let data = slot.bytes();
            if !pred(data) {
                return Ok(ControlFlow::Continue(()));
            }
            process(rid, data)
        })?;
    } else {
        visit_on_disk_rows_cancellable(tbl, |rid, slot| process(rid, slot.bytes()))?;
    }

    cooperative_stable_sort_by(&mut heap, memory_limit, cmp)?;
    let mut winning = Vec::with_capacity(winning_capacity(limit, heap.len(), null_rids.len()));
    if offset < heap.len() {
        let end = cap.min(heap.len());
        winning.extend(heap[offset..end].iter().map(|entry| entry.rid));
    }
    if winning.len() < limit {
        let null_skip = offset.saturating_sub(heap.len());
        let null_take = limit - winning.len();
        winning.extend(null_rids.into_iter().skip(null_skip).take(null_take));
    }
    Ok(winning)
}

enum GeneralKeyPlan<'a> {
    PlainCol { col_idx: usize },
    Expr { expr: &'a Expr },
}

#[allow(clippy::too_many_arguments)]
fn top_k_general(
    tbl: &Table,
    schema: &Schema,
    all_columns: &[String],
    keys: &[SortKey],
    predicate: Option<&Expr>,
    compiled_pred: Option<&CompiledPredicate>,
    pred_dep_cols: &[usize],
    offset: usize,
    cap: usize,
    prealloc: usize,
    memory_limit: usize,
) -> Result<Vec<RowId>, QueryError> {
    let row_layout = RowLayout::new(schema);
    let has_overflow = tbl.has_overflow_rows();

    let key_plans: Vec<GeneralKeyPlan<'_>> = keys
        .iter()
        .map(|key| match &key.expr {
            Expr::Field(name) => GeneralKeyPlan::PlainCol {
                col_idx: schema.column_index(name).expect("validated above"),
            },
            expr => GeneralKeyPlan::Expr { expr },
        })
        .collect();
    let directions: Vec<bool> = keys.iter().map(|k| k.descending).collect();

    // Split dependencies into three disjoint phases so each row decodes only
    // what is needed before rejection:
    //   1. predicate columns (only when predicate is not compiled)
    //   2. key-0 columns not already decoded by phase 1
    //   3. remaining key columns (keys 1..m) not already decoded by phases 1-2
    let pred_decoded_cols: &[usize] = if predicate.is_some() && compiled_pred.is_none() {
        pred_dep_cols
    } else {
        &[]
    };
    let mut key0_cols = Vec::new();
    let _ = collect_simple_expr_deps(&keys[0].expr, schema, &mut key0_cols);
    key0_cols.sort_unstable();
    key0_cols.dedup();
    key0_cols.retain(|col| !pred_decoded_cols.contains(col));

    let mut rest_cols = Vec::new();
    for key in &keys[1..] {
        let _ = collect_simple_expr_deps(&key.expr, schema, &mut rest_cols);
    }
    rest_cols.sort_unstable();
    rest_cols.dedup();
    rest_cols.retain(|col| !pred_decoded_cols.contains(col) && !key0_cols.contains(col));

    let decode_col = |slot: &OnDiskSlot<'_>, col: usize| -> Result<Value, QueryError> {
        if has_overflow {
            decode_projected_column(schema, &row_layout, slot.bytes(), col, |stub| {
                slot.read_overflow(stub)
            })
        } else {
            Ok(decode_column(schema, &row_layout, slot.bytes(), col)?)
        }
    };

    let mut sparse_row: Vec<Value> = vec![Value::Empty; schema.columns.len()];
    let mut cand_keys: Vec<Value> = Vec::with_capacity(keys.len());
    let mut heap: Vec<GeneralEntry> = Vec::with_capacity(prealloc);
    let mut seq: u64 = 0;

    let cmp = |a: &GeneralEntry, b: &GeneralEntry| -> Ordering {
        for (idx, &desc) in directions.iter().enumerate() {
            let c = compare_order_values(&a.keys[idx], &b.keys[idx], desc);
            if c != Ordering::Equal {
                return c;
            }
        }
        a.seq.cmp(&b.seq)
    };

    visit_on_disk_rows_cancellable(tbl, |rid, slot| {
        if let Some(pred) = compiled_pred {
            if !pred(slot.bytes()) {
                return Ok(ControlFlow::Continue(()));
            }
        } else if let Some(pred) = predicate {
            for &col in pred_decoded_cols {
                sparse_row[col] = decode_col(&slot, col)?;
            }
            if !eval_predicate(pred, &sparse_row, all_columns) {
                return Ok(ControlFlow::Continue(()));
            }
        }

        for &col in &key0_cols {
            sparse_row[col] = decode_col(&slot, col)?;
        }
        let val0 = match &key_plans[0] {
            GeneralKeyPlan::PlainCol { col_idx } => {
                if rest_cols.is_empty() && key_plans.len() == 1 {
                    std::mem::replace(&mut sparse_row[*col_idx], Value::Empty)
                } else {
                    sparse_row[*col_idx].clone()
                }
            }
            GeneralKeyPlan::Expr { expr } => eval_expr(expr, &sparse_row, all_columns),
        };

        if heap.len() == cap {
            let ord0 = compare_order_values(&val0, &heap[0].keys[0], directions[0]);
            if ord0 == Ordering::Greater || (ord0 == Ordering::Equal && key_plans.len() == 1) {
                return Ok(ControlFlow::Continue(()));
            }
            for &col in &rest_cols {
                sparse_row[col] = decode_col(&slot, col)?;
            }
            cand_keys.clear();
            cand_keys.push(val0);
            for plan in &key_plans[1..] {
                let val = match plan {
                    GeneralKeyPlan::PlainCol { col_idx } => sparse_row[*col_idx].clone(),
                    GeneralKeyPlan::Expr { expr } => eval_expr(expr, &sparse_row, all_columns),
                };
                cand_keys.push(val);
            }
            // Compare full candidate tuple against current worst (`heap[0]`).
            // Equal on all keys still loses because `new_seq > top.seq`.
            let mut full_ord = ord0;
            if full_ord == Ordering::Equal {
                for (idx, &desc) in directions.iter().enumerate().skip(1) {
                    let c = compare_order_values(&cand_keys[idx], &heap[0].keys[idx], desc);
                    if c != Ordering::Equal {
                        full_ord = c;
                        break;
                    }
                }
            }
            if full_ord != Ordering::Less {
                return Ok(ControlFlow::Continue(()));
            }
            let old_size = estimate_general_entry_size(&heap[0].keys);
            let new_size = estimate_general_entry_size(&cand_keys);
            if new_size > old_size {
                mem_budget::charge(new_size - old_size, memory_limit)?;
            }
            seq += 1;
            std::mem::swap(&mut heap[0].keys, &mut cand_keys);
            heap[0].seq = seq;
            heap[0].rid = rid;
            sift_down(&mut heap, 0, &cmp);
        } else {
            for &col in &rest_cols {
                sparse_row[col] = decode_col(&slot, col)?;
            }
            let mut entry_keys = Vec::with_capacity(key_plans.len());
            entry_keys.push(val0);
            for plan in &key_plans[1..] {
                let val = match plan {
                    GeneralKeyPlan::PlainCol { col_idx } => sparse_row[*col_idx].clone(),
                    GeneralKeyPlan::Expr { expr } => eval_expr(expr, &sparse_row, all_columns),
                };
                entry_keys.push(val);
            }
            mem_budget::charge(estimate_general_entry_size(&entry_keys), memory_limit)?;
            seq += 1;
            heap_push(
                &mut heap,
                GeneralEntry {
                    keys: entry_keys,
                    seq,
                    rid,
                },
                &cmp,
            );
        }
        Ok(ControlFlow::Continue(()))
    })?;

    cooperative_stable_sort_by(&mut heap, memory_limit, cmp)?;
    let end = cap.min(heap.len());
    if offset >= end {
        return Ok(Vec::new());
    }
    Ok(heap[offset..end].iter().map(|entry| entry.rid).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmp_raw_lossy_to_valid_matches_from_utf8_lossy_on_edge_bytes() {
        let valid_samples = [
            "",
            "\0",
            "a",
            "alpha",
            "alpha 001",
            "alpha\0zero",
            "bravo",
            "café",
            "é",
            "éa",
            "🦀",
            "\u{FFFD}",
        ];
        let raw_samples: &[&[u8]] = &[
            b"",
            b"\0",
            b"a",
            b"alpha",
            b"alpha 000",
            b"alpha 002",
            b"alpha\0",
            b"alpha\0zero",
            b"bravo",
            "café".as_bytes(),
            "é".as_bytes(),
            &[0xC3],             // truncated lead byte of "é"
            &[0xC3, 0x20],       // invalid continuation after 0xC3
            &[0x80],             // stray continuation byte
            &[0xFF],             // invalid byte
            b"alpha\xFF",        // ASCII prefix + invalid tail
            &[0xF0, 0x9F, 0xA6], // truncated 4-byte emoji
        ];
        for &raw in raw_samples {
            let lossy = String::from_utf8_lossy(raw);
            for &valid in &valid_samples {
                assert_eq!(
                    cmp_raw_lossy_to_valid(raw, valid.as_bytes()),
                    lossy.as_bytes().cmp(valid.as_bytes()),
                    "mismatch raw={raw:?} vs valid={valid:?}"
                );
            }
        }
    }

    #[test]
    fn f64_rank_matches_total_cmp_on_special_values() {
        let vals = [
            f64::from_bits(0xFFF8_0000_0000_0001), // -NaN
            f64::NEG_INFINITY,
            -1e100,
            -1.0,
            -f64::MIN_POSITIVE,
            -f64::from_bits(1), // negative subnormal
            -0.0,
            0.0,
            f64::from_bits(1), // positive subnormal
            f64::MIN_POSITIVE,
            1.0,
            1e100,
            f64::INFINITY,
            f64::from_bits(0x7FF8_0000_0000_0001), // +NaN
        ];
        for &a in &vals {
            let ra = f64_bits_to_sortable_u64(a.to_bits());
            for &b in &vals {
                let rb = f64_bits_to_sortable_u64(b.to_bits());
                assert_eq!(ra.cmp(&rb), a.total_cmp(&b), "ASC mismatch {a:?} vs {b:?}");
                assert_eq!(
                    (!ra).cmp(&(!rb)),
                    a.total_cmp(&b).reverse(),
                    "DESC mismatch {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn bounded_max_heap_maintains_top_k_with_stable_ties() {
        let cmp = |a: &(i32, usize), b: &(i32, usize)| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1));
        let input = [5, 1, 3, 1, 9, 2, 1, 4, 0, 2, 1, 8, 3];
        let k = 5;
        let mut heap: Vec<(i32, usize)> = Vec::new();
        for (seq, &val) in input.iter().enumerate() {
            let entry = (val, seq);
            if heap.len() < k {
                heap_push(&mut heap, entry, &cmp);
            } else if cmp(&entry, &heap[0]) == Ordering::Less {
                heap[0] = entry;
                sift_down(&mut heap, 0, &cmp);
            }
        }
        heap.sort_by(cmp);
        let mut expected: Vec<(i32, usize)> = input
            .iter()
            .copied()
            .enumerate()
            .map(|(s, v)| (v, s))
            .collect();
        expected.sort_by(cmp);
        expected.truncate(k);
        assert_eq!(heap, expected);
    }
}
