//! Streaming single-table grouped and constant-group accumulators.
//!
//! Walks on-disk raw heap slots directly (`try_for_each_on_disk_row`), evaluates
//! any fused filter predicate before decoding, reads only the columns referenced
//! by keys and aggregates, and folds directly into per-group typed accumulators
//! whose memory is charged to `mem_budget` before allocation.

use std::borrow::{Borrow, Cow};
use std::collections::hash_map::Entry;
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;

use powdb_storage::error::StorageError;
use powdb_storage::row::{row_is_v2, OverflowStub, ROW_MAGIC, ROW_PREFIX_SIZE};
use powdb_storage::table::OnDiskSlot;
use powdb_storage::types::{fixed_size, is_fixed_size, Schema, TypeId, Value};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::ast::{AggFunc, Expr, GroupKey};
use crate::cancel::CancelCheck;
use crate::executor::compiled::{CompiledPredicate, FastLayout};
use crate::executor::eval::{contains_subquery, eval_expr, eval_predicate};
use crate::executor::mem_budget;
use crate::executor::plan_exec::aggregate::{
    agg_overflow_error, non_numeric_agg_error, resolve_direct_group_expr, CompensatedSum,
    GenericAcc,
};
use crate::executor::plan_exec::fast_paths::expr_forces_generic_on_overflow;
use crate::executor::Engine;
use crate::plan::{GroupAgg, PlanNode};
use crate::result::{QueryError, QueryResult};

/// Inline capacity for [`CompactBytes`]. 22 bytes + 1 byte length + 1 byte enum
/// discriminant = 24 bytes total, matching `String` while storing short keys
/// (user IDs, status tags, titles, etc.) inline inside the hash table with no
/// heap allocation or pointer chase.
const INLINE_BYTES_CAP: usize = 22;

#[derive(Clone)]
pub(super) enum CompactBytes {
    Inline {
        len: u8,
        buf: [u8; INLINE_BYTES_CAP],
    },
    Heap(Box<[u8]>),
}

impl CompactBytes {
    #[inline]
    fn from_slice(bytes: &[u8]) -> Self {
        if bytes.len() <= INLINE_BYTES_CAP {
            let mut buf = [0u8; INLINE_BYTES_CAP];
            buf[..bytes.len()].copy_from_slice(bytes);
            CompactBytes::Inline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            CompactBytes::Heap(bytes.into())
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            CompactBytes::Inline { len, buf } => &buf[..*len as usize],
            CompactBytes::Heap(b) => b,
        }
    }

    #[inline]
    fn estimated_heap_bytes_for(len: usize) -> usize {
        if len <= INLINE_BYTES_CAP {
            0
        } else {
            len
        }
    }

    fn into_str_value(self) -> Value {
        match self {
            CompactBytes::Inline { len, buf } => {
                let s = String::from_utf8_lossy(&buf[..len as usize]).into_owned();
                Value::Str(s)
            }
            CompactBytes::Heap(b) => {
                let vec = b.into_vec();
                let s = match String::from_utf8(vec) {
                    Ok(s) => s,
                    Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
                };
                Value::Str(s)
            }
        }
    }

    fn into_bytes_value(self) -> Value {
        match self {
            CompactBytes::Inline { len, buf } => Value::Bytes(buf[..len as usize].to_vec()),
            CompactBytes::Heap(b) => Value::Bytes(b.into_vec()),
        }
    }

    fn into_json_value(self) -> Value {
        match self {
            CompactBytes::Inline { len, buf } => Value::Json(buf[..len as usize].into()),
            CompactBytes::Heap(b) => Value::Json(b),
        }
    }
}

impl Borrow<[u8]> for CompactBytes {
    #[inline]
    fn borrow(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for CompactBytes {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for CompactBytes {}

impl Hash for CompactBytes {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

/// Normalize UTF-8 bytes to match `String::from_utf8_lossy` without allocating
/// on valid UTF-8 (with a fast ASCII check for the common case).
#[inline]
fn normalize_utf8_bytes(bytes: &[u8]) -> Cow<'_, [u8]> {
    if bytes.is_ascii() {
        return Cow::Borrowed(bytes);
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => Cow::Borrowed(bytes),
        Err(_) => match String::from_utf8_lossy(bytes) {
            Cow::Borrowed(s) => Cow::Borrowed(s.as_bytes()),
            Cow::Owned(s) => Cow::Owned(s.into_bytes()),
        },
    }
}

/// Precomputed column offsets for direct zero-copy reading from on-disk rows.
struct RawLayout {
    bitmap_size: usize,
    ovf_bitmap_size: usize,
    v1_fixed_off: Vec<usize>,
    var_idx: Vec<Option<usize>>,
    v1_offset_table_start: usize,
    v1_var_data_start: usize,
    null_byte: Vec<usize>,
    null_mask: Vec<u8>,
}

impl RawLayout {
    fn new(schema: &Schema) -> Self {
        let n_cols = schema.columns.len();
        let bitmap_size = n_cols.div_ceil(8);
        let mut v1_fixed_off = vec![0usize; n_cols];
        let mut var_idx = vec![None; n_cols];
        let mut null_byte = vec![0usize; n_cols];
        let mut null_mask = vec![0u8; n_cols];
        let mut fixed_pos = 0usize;
        let mut var_count = 0usize;

        for (i, col) in schema.columns.iter().enumerate() {
            null_byte[i] = 2 + (i >> 3);
            null_mask[i] = 1u8 << (i & 7);
            if is_fixed_size(col.type_id) {
                v1_fixed_off[i] = 2 + bitmap_size + fixed_pos;
                fixed_pos += fixed_size(col.type_id).expect("fixed_size for fixed type");
            } else {
                var_idx[i] = Some(var_count);
                var_count += 1;
            }
        }

        let ovf_bitmap_size = var_count.div_ceil(8);
        let v1_offset_table_start = 2 + bitmap_size + fixed_pos;
        let v1_var_data_start = v1_offset_table_start + (var_count + 1) * 2;

        Self {
            bitmap_size,
            ovf_bitmap_size,
            v1_fixed_off,
            var_idx,
            v1_offset_table_start,
            v1_var_data_start,
            null_byte,
            null_mask,
        }
    }

    #[inline]
    fn is_null(&self, body: &[u8], col: usize) -> bool {
        (body[self.null_byte[col]] & self.null_mask[col]) != 0
    }

    #[inline]
    fn read_i64(&self, body: &[u8], ovf: usize, col: usize) -> i64 {
        let off = self.v1_fixed_off[col] + ovf;
        i64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte int slice"))
    }

    #[inline]
    fn read_f64(&self, body: &[u8], ovf: usize, col: usize) -> f64 {
        let off = self.v1_fixed_off[col] + ovf;
        f64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte float slice"))
    }

    #[inline]
    fn read_bool(&self, body: &[u8], ovf: usize, col: usize) -> bool {
        body[self.v1_fixed_off[col] + ovf] != 0
    }

    #[inline]
    fn read_uuid(&self, body: &[u8], ovf: usize, col: usize) -> [u8; 16] {
        let off = self.v1_fixed_off[col] + ovf;
        body[off..off + 16].try_into().expect("16-byte uuid slice")
    }

    /// Read raw variable-length bytes for a non-null column. On v0/v1 rows (or
    /// inline columns of v2 rows), borrows straight from `body` with zero
    /// allocations. On spilled v2 columns, verifies the remaining memory budget
    /// and reads the overflow chain via `slot.read_overflow`.
    #[inline]
    fn read_var_bytes<'a, const HAS_OVERFLOW: bool>(
        &self,
        slot: &OnDiskSlot<'a>,
        body: &'a [u8],
        is_v2: bool,
        ovf: usize,
        col: usize,
        memory_limit: usize,
    ) -> Result<Cow<'a, [u8]>, QueryError> {
        let vi = self.var_idx[col].expect("var column");
        let off_pos = self.v1_offset_table_start + ovf + vi * 2;
        let start = u16::from_le_bytes([body[off_pos], body[off_pos + 1]]) as usize;
        let end = u16::from_le_bytes([body[off_pos + 2], body[off_pos + 3]]) as usize;
        let var_data_start = self.v1_var_data_start + ovf;
        let raw = &body[var_data_start + start..var_data_start + end];
        if HAS_OVERFLOW && is_v2 {
            let ovf_byte = body[2 + self.bitmap_size + (vi >> 3)];
            if (ovf_byte >> (vi & 7)) & 1 != 0 {
                let stub = OverflowStub::from_bytes(raw).ok_or_else(|| {
                    QueryError::from(StorageError::CorruptData("malformed overflow stub".into()))
                })?;
                let needed = usize::try_from(stub.total_len).unwrap_or(usize::MAX);
                if needed > mem_budget::remaining(memory_limit) {
                    mem_budget::charge(needed, memory_limit)?;
                }
                let bytes = slot.read_overflow(&stub)?;
                return Ok(Cow::Owned(bytes));
            }
        }
        Ok(Cow::Borrowed(raw))
    }

    /// Decode a single column to `Value`, fetching overflow if needed.
    #[allow(clippy::too_many_arguments)]
    fn decode_value<const HAS_OVERFLOW: bool>(
        &self,
        schema: &Schema,
        slot: &OnDiskSlot<'_>,
        body: &[u8],
        is_v2: bool,
        ovf: usize,
        col: usize,
        memory_limit: usize,
    ) -> Result<Value, QueryError> {
        if self.is_null(body, col) {
            return Ok(Value::Empty);
        }
        Ok(match schema.columns[col].type_id {
            TypeId::Int => Value::Int(self.read_i64(body, ovf, col)),
            TypeId::Float => Value::Float(self.read_f64(body, ovf, col)),
            TypeId::Bool => Value::Bool(self.read_bool(body, ovf, col)),
            TypeId::DateTime => Value::DateTime(self.read_i64(body, ovf, col)),
            TypeId::Uuid => Value::Uuid(self.read_uuid(body, ovf, col)),
            TypeId::Str => {
                let bytes =
                    self.read_var_bytes::<HAS_OVERFLOW>(slot, body, is_v2, ovf, col, memory_limit)?;
                let s = match bytes {
                    Cow::Borrowed(b) => String::from_utf8_lossy(b).into_owned(),
                    Cow::Owned(v) => match String::from_utf8(v) {
                        Ok(s) => s,
                        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
                    },
                };
                Value::Str(s)
            }
            TypeId::Bytes => {
                let bytes =
                    self.read_var_bytes::<HAS_OVERFLOW>(slot, body, is_v2, ovf, col, memory_limit)?;
                Value::Bytes(bytes.into_owned())
            }
            TypeId::Json => {
                let bytes =
                    self.read_var_bytes::<HAS_OVERFLOW>(slot, body, is_v2, ovf, col, memory_limit)?;
                Value::Json(bytes.into_owned().into_boxed_slice())
            }
            TypeId::Empty => Value::Empty,
        })
    }
}

#[inline]
fn split_row_body<const HAS_OVERFLOW: bool>(
    data: &[u8],
    ovf_bitmap_size: usize,
) -> (&[u8], bool, usize) {
    if HAS_OVERFLOW && row_is_v2(data) {
        (&data[ROW_PREFIX_SIZE..], true, ovf_bitmap_size)
    } else if data.len() >= ROW_PREFIX_SIZE && &data[..4] == ROW_MAGIC {
        (&data[ROW_PREFIX_SIZE..], false, 0)
    } else {
        (data, false, 0)
    }
}

/// Pre-classified per-aggregate plan built once before scanning.
enum AggPlan {
    CountAll,
    CountCol {
        col: usize,
    },
    SumInt {
        col: usize,
    },
    AvgInt {
        col: usize,
    },
    SumFloat {
        col: usize,
    },
    AvgFloat {
        col: usize,
    },
    MinInt {
        col: usize,
    },
    MaxInt {
        col: usize,
    },
    MinDateTime {
        col: usize,
    },
    MaxDateTime {
        col: usize,
    },
    MinFloat {
        col: usize,
    },
    MaxFloat {
        col: usize,
    },
    MinBool {
        col: usize,
    },
    MaxBool {
        col: usize,
    },
    MinUuid {
        col: usize,
    },
    MaxUuid {
        col: usize,
    },
    MinStr {
        col: usize,
    },
    MaxStr {
        col: usize,
    },
    MinBytes {
        col: usize,
    },
    MaxBytes {
        col: usize,
    },
    MinJson {
        col: usize,
    },
    MaxJson {
        col: usize,
    },
    CountDistinctInt {
        col: usize,
    },
    CountDistinctDateTime {
        col: usize,
    },
    CountDistinctFloat {
        col: usize,
    },
    CountDistinctBool {
        col: usize,
    },
    CountDistinctUuid {
        col: usize,
    },
    CountDistinctStr {
        col: usize,
    },
    CountDistinctBytes {
        col: usize,
    },
    CountDistinctJson {
        col: usize,
    },
    /// Non-numeric Sum/Avg on a stored column: skips NULLs and produces the
    /// exact same TypeError on the first non-null value.
    NonNumericSumAvg {
        col: usize,
        is_sum: bool,
        type_id: TypeId,
    },
    /// Arbitrary expression argument evaluated against selectively-decoded
    /// scratch row columns.
    ExprAgg {
        func: AggFunc,
        agg_idx: usize,
    },
}

impl AggPlan {
    fn new_acc(&self) -> TypedAcc {
        match self {
            AggPlan::CountAll | AggPlan::CountCol { .. } => TypedAcc::Count(0),
            AggPlan::SumInt { .. } => TypedAcc::SumInt {
                sum: 0,
                seen: false,
            },
            AggPlan::AvgInt { .. } => TypedAcc::AvgInt { sum: 0, count: 0 },
            AggPlan::SumFloat { .. } => TypedAcc::SumFloat {
                sum: CompensatedSum::default(),
                seen: false,
            },
            AggPlan::AvgFloat { .. } => TypedAcc::AvgFloat {
                sum: CompensatedSum::default(),
                count: 0,
            },
            AggPlan::MinInt { .. }
            | AggPlan::MaxInt { .. }
            | AggPlan::MinDateTime { .. }
            | AggPlan::MaxDateTime { .. } => TypedAcc::ExtInt(None),
            AggPlan::MinFloat { .. } | AggPlan::MaxFloat { .. } => TypedAcc::ExtFloat(None),
            AggPlan::MinBool { .. } | AggPlan::MaxBool { .. } => TypedAcc::ExtBool(None),
            AggPlan::MinUuid { .. } | AggPlan::MaxUuid { .. } => TypedAcc::ExtUuid(None),
            AggPlan::MinStr { .. }
            | AggPlan::MaxStr { .. }
            | AggPlan::MinBytes { .. }
            | AggPlan::MaxBytes { .. }
            | AggPlan::MinJson { .. }
            | AggPlan::MaxJson { .. } => TypedAcc::ExtBytes(None),
            AggPlan::CountDistinctInt { .. } | AggPlan::CountDistinctDateTime { .. } => {
                TypedAcc::DistinctInt(None)
            }
            AggPlan::CountDistinctFloat { .. } => TypedAcc::DistinctU64(None),
            AggPlan::CountDistinctBool { .. } => TypedAcc::DistinctBool(0),
            AggPlan::CountDistinctUuid { .. } => TypedAcc::DistinctUuid(None),
            AggPlan::CountDistinctStr { .. }
            | AggPlan::CountDistinctBytes { .. }
            | AggPlan::CountDistinctJson { .. } => TypedAcc::DistinctBytes(None),
            AggPlan::NonNumericSumAvg { .. } => TypedAcc::EmptyOnly,
            AggPlan::ExprAgg { func, .. } => {
                TypedAcc::Generic(Box::new(GenericAcc::new(*func, false, false)))
            }
        }
    }

    fn needs_scratch_row(&self) -> bool {
        matches!(self, AggPlan::ExprAgg { .. })
    }
}

/// Compact per-group accumulator state (kept small so multiple accumulators
/// per group sit in the same cache line).
enum TypedAcc {
    Count(i64),
    SumInt { sum: i128, seen: bool },
    AvgInt { sum: i128, count: u64 },
    SumFloat { sum: CompensatedSum, seen: bool },
    AvgFloat { sum: CompensatedSum, count: u64 },
    ExtInt(Option<i64>),
    ExtFloat(Option<f64>),
    ExtBool(Option<bool>),
    ExtUuid(Option<[u8; 16]>),
    ExtBytes(Option<Vec<u8>>),
    DistinctInt(Option<Box<FxHashSet<i64>>>),
    DistinctU64(Option<Box<FxHashSet<u64>>>),
    DistinctBool(u8),
    DistinctUuid(Option<Box<FxHashSet<[u8; 16]>>>),
    DistinctBytes(Option<Box<FxHashSet<CompactBytes>>>),
    EmptyOnly,
    Generic(Box<GenericAcc>),
}

/// Conservative charge per entry in a `FxHashSet<T>` (accounts for 2x load
/// factor / table doubling + control bytes).
#[inline]
const fn hash_set_entry_bytes<T>() -> usize {
    std::mem::size_of::<T>() * 2 + 16
}

/// Conservative charge per entry in a `FxHashMap<K, V>` (accounts for 2x load
/// factor / table doubling + control bytes).
#[inline]
const fn hash_map_entry_bytes<K, V>() -> usize {
    (std::mem::size_of::<K>() + std::mem::size_of::<V>()) * 2 + 16
}

/// Update an `ExtBytes` accumulator in place if `candidate` beats the current
/// extreme, charging any backing buffer growth to `mem_budget` beforehand.
#[inline]
fn update_ext_bytes(
    slot: &mut Option<Vec<u8>>,
    candidate: &[u8],
    is_min: bool,
    is_json: bool,
    memory_limit: usize,
) -> Result<(), QueryError> {
    let replace = match slot.as_ref() {
        None => true,
        Some(cur) => {
            let ord = if is_json {
                powdb_storage::pj1::pj1_cmp(candidate, cur)
            } else {
                candidate.cmp(cur.as_slice())
            };
            if is_min {
                ord.is_lt()
            } else {
                ord.is_gt()
            }
        }
    };
    if !replace {
        return Ok(());
    }
    match slot {
        Some(buf) => {
            if candidate.len() > buf.capacity() {
                let delta = candidate.len().saturating_sub(buf.capacity());
                mem_budget::charge(delta, memory_limit)?;
            }
            buf.clear();
            buf.extend_from_slice(candidate);
        }
        None => {
            if !candidate.is_empty() {
                mem_budget::charge(candidate.len(), memory_limit)?;
            }
            let mut buf = Vec::with_capacity(candidate.len());
            buf.extend_from_slice(candidate);
            *slot = Some(buf);
        }
    }
    Ok(())
}

/// Update one `TypedAcc` from the raw on-disk row bytes.
#[inline]
#[allow(clippy::too_many_arguments)]
fn update_acc<const HAS_OVERFLOW: bool>(
    plan: &AggPlan,
    acc: &mut TypedAcc,
    layout: &RawLayout,
    slot: &OnDiskSlot<'_>,
    body: &[u8],
    is_v2: bool,
    ovf: usize,
    aggregates: &[GroupAgg],
    columns: &[String],
    scratch_row: &[Value],
    memory_limit: usize,
) -> Result<(), QueryError> {
    match (plan, acc) {
        (AggPlan::CountAll, TypedAcc::Count(c)) => {
            *c += 1;
        }
        (AggPlan::CountCol { col }, TypedAcc::Count(c)) => {
            if !layout.is_null(body, *col) {
                *c += 1;
            }
        }
        (AggPlan::SumInt { col }, TypedAcc::SumInt { sum, seen }) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_i64(body, ovf, *col);
                *sum = sum
                    .checked_add(i128::from(v))
                    .ok_or_else(|| agg_overflow_error("sum"))?;
                *seen = true;
            }
        }
        (AggPlan::AvgInt { col }, TypedAcc::AvgInt { sum, count }) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_i64(body, ovf, *col);
                *sum = sum
                    .checked_add(i128::from(v))
                    .ok_or_else(|| agg_overflow_error("avg"))?;
                *count += 1;
            }
        }
        (AggPlan::SumFloat { col }, TypedAcc::SumFloat { sum, seen }) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_f64(body, ovf, *col);
                sum.add(v);
                *seen = true;
            }
        }
        (AggPlan::AvgFloat { col }, TypedAcc::AvgFloat { sum, count }) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_f64(body, ovf, *col);
                sum.add(v);
                *count += 1;
            }
        }
        (AggPlan::MinInt { col } | AggPlan::MinDateTime { col }, TypedAcc::ExtInt(cur)) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_i64(body, ovf, *col);
                if cur.is_none_or(|c| v < c) {
                    *cur = Some(v);
                }
            }
        }
        (AggPlan::MaxInt { col } | AggPlan::MaxDateTime { col }, TypedAcc::ExtInt(cur)) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_i64(body, ovf, *col);
                if cur.is_none_or(|c| v > c) {
                    *cur = Some(v);
                }
            }
        }
        (AggPlan::MinFloat { col }, TypedAcc::ExtFloat(cur)) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_f64(body, ovf, *col);
                if cur.is_none_or(|c| v.total_cmp(&c).is_lt()) {
                    *cur = Some(v);
                }
            }
        }
        (AggPlan::MaxFloat { col }, TypedAcc::ExtFloat(cur)) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_f64(body, ovf, *col);
                if cur.is_none_or(|c| v.total_cmp(&c).is_gt()) {
                    *cur = Some(v);
                }
            }
        }
        (AggPlan::MinBool { col }, TypedAcc::ExtBool(cur)) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_bool(body, ovf, *col);
                if cur.is_none_or(|c| !v && c) {
                    *cur = Some(v);
                }
            }
        }
        (AggPlan::MaxBool { col }, TypedAcc::ExtBool(cur)) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_bool(body, ovf, *col);
                if cur.is_none_or(|c| v && !c) {
                    *cur = Some(v);
                }
            }
        }
        (AggPlan::MinUuid { col }, TypedAcc::ExtUuid(cur)) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_uuid(body, ovf, *col);
                if cur.is_none_or(|c| v < c) {
                    *cur = Some(v);
                }
            }
        }
        (AggPlan::MaxUuid { col }, TypedAcc::ExtUuid(cur)) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_uuid(body, ovf, *col);
                if cur.is_none_or(|c| v > c) {
                    *cur = Some(v);
                }
            }
        }
        (AggPlan::MinStr { col }, TypedAcc::ExtBytes(cur)) => {
            if !layout.is_null(body, *col) {
                let raw = layout.read_var_bytes::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    *col,
                    memory_limit,
                )?;
                let norm = normalize_utf8_bytes(&raw);
                update_ext_bytes(cur, &norm, true, false, memory_limit)?;
            }
        }
        (AggPlan::MaxStr { col }, TypedAcc::ExtBytes(cur)) => {
            if !layout.is_null(body, *col) {
                let raw = layout.read_var_bytes::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    *col,
                    memory_limit,
                )?;
                let norm = normalize_utf8_bytes(&raw);
                update_ext_bytes(cur, &norm, false, false, memory_limit)?;
            }
        }
        (AggPlan::MinBytes { col }, TypedAcc::ExtBytes(cur)) => {
            if !layout.is_null(body, *col) {
                let raw = layout.read_var_bytes::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    *col,
                    memory_limit,
                )?;
                update_ext_bytes(cur, &raw, true, false, memory_limit)?;
            }
        }
        (AggPlan::MaxBytes { col }, TypedAcc::ExtBytes(cur)) => {
            if !layout.is_null(body, *col) {
                let raw = layout.read_var_bytes::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    *col,
                    memory_limit,
                )?;
                update_ext_bytes(cur, &raw, false, false, memory_limit)?;
            }
        }
        (AggPlan::MinJson { col }, TypedAcc::ExtBytes(cur)) => {
            if !layout.is_null(body, *col) {
                let raw = layout.read_var_bytes::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    *col,
                    memory_limit,
                )?;
                update_ext_bytes(cur, &raw, true, true, memory_limit)?;
            }
        }
        (AggPlan::MaxJson { col }, TypedAcc::ExtBytes(cur)) => {
            if !layout.is_null(body, *col) {
                let raw = layout.read_var_bytes::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    *col,
                    memory_limit,
                )?;
                update_ext_bytes(cur, &raw, false, true, memory_limit)?;
            }
        }
        (
            AggPlan::CountDistinctInt { col } | AggPlan::CountDistinctDateTime { col },
            TypedAcc::DistinctInt(set_opt),
        ) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_i64(body, ovf, *col);
                let set = match set_opt {
                    Some(s) => s,
                    None => {
                        mem_budget::charge(std::mem::size_of::<FxHashSet<i64>>(), memory_limit)?;
                        set_opt.insert(Box::new(FxHashSet::default()))
                    }
                };
                if !set.contains(&v) {
                    mem_budget::charge(hash_set_entry_bytes::<i64>(), memory_limit)?;
                    set.insert(v);
                }
            }
        }
        (AggPlan::CountDistinctFloat { col }, TypedAcc::DistinctU64(set_opt)) => {
            if !layout.is_null(body, *col) {
                let bits = layout.read_f64(body, ovf, *col).to_bits();
                let set = match set_opt {
                    Some(s) => s,
                    None => {
                        mem_budget::charge(std::mem::size_of::<FxHashSet<u64>>(), memory_limit)?;
                        set_opt.insert(Box::new(FxHashSet::default()))
                    }
                };
                if !set.contains(&bits) {
                    mem_budget::charge(hash_set_entry_bytes::<u64>(), memory_limit)?;
                    set.insert(bits);
                }
            }
        }
        (AggPlan::CountDistinctBool { col }, TypedAcc::DistinctBool(mask)) => {
            if !layout.is_null(body, *col) {
                let bit = if layout.read_bool(body, ovf, *col) {
                    2
                } else {
                    1
                };
                *mask |= bit;
            }
        }
        (AggPlan::CountDistinctUuid { col }, TypedAcc::DistinctUuid(set_opt)) => {
            if !layout.is_null(body, *col) {
                let v = layout.read_uuid(body, ovf, *col);
                let set = match set_opt {
                    Some(s) => s,
                    None => {
                        mem_budget::charge(
                            std::mem::size_of::<FxHashSet<[u8; 16]>>(),
                            memory_limit,
                        )?;
                        set_opt.insert(Box::new(FxHashSet::default()))
                    }
                };
                if !set.contains(&v) {
                    mem_budget::charge(hash_set_entry_bytes::<[u8; 16]>(), memory_limit)?;
                    set.insert(v);
                }
            }
        }
        (AggPlan::CountDistinctStr { col }, TypedAcc::DistinctBytes(set_opt)) => {
            if !layout.is_null(body, *col) {
                let raw = layout.read_var_bytes::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    *col,
                    memory_limit,
                )?;
                let norm = normalize_utf8_bytes(&raw);
                let set = match set_opt {
                    Some(s) => s,
                    None => {
                        mem_budget::charge(
                            std::mem::size_of::<FxHashSet<CompactBytes>>(),
                            memory_limit,
                        )?;
                        set_opt.insert(Box::new(FxHashSet::default()))
                    }
                };
                if !set.contains(norm.as_ref()) {
                    let bytes = hash_set_entry_bytes::<CompactBytes>()
                        .saturating_add(CompactBytes::estimated_heap_bytes_for(norm.len()));
                    mem_budget::charge(bytes, memory_limit)?;
                    set.insert(CompactBytes::from_slice(&norm));
                }
            }
        }
        (
            AggPlan::CountDistinctBytes { col } | AggPlan::CountDistinctJson { col },
            TypedAcc::DistinctBytes(set_opt),
        ) => {
            if !layout.is_null(body, *col) {
                let raw = layout.read_var_bytes::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    *col,
                    memory_limit,
                )?;
                let set = match set_opt {
                    Some(s) => s,
                    None => {
                        mem_budget::charge(
                            std::mem::size_of::<FxHashSet<CompactBytes>>(),
                            memory_limit,
                        )?;
                        set_opt.insert(Box::new(FxHashSet::default()))
                    }
                };
                if !set.contains(raw.as_ref()) {
                    let bytes = hash_set_entry_bytes::<CompactBytes>()
                        .saturating_add(CompactBytes::estimated_heap_bytes_for(raw.len()));
                    mem_budget::charge(bytes, memory_limit)?;
                    set.insert(CompactBytes::from_slice(&raw));
                }
            }
        }
        (
            AggPlan::NonNumericSumAvg {
                col,
                is_sum,
                type_id,
            },
            TypedAcc::EmptyOnly,
        ) => {
            if !layout.is_null(body, *col) {
                let label = if *is_sum { "sum" } else { "avg" };
                return Err(non_numeric_agg_error_type(label, *type_id));
            }
        }
        (AggPlan::ExprAgg { agg_idx, .. }, TypedAcc::Generic(gen)) => {
            let value = eval_expr(&aggregates[*agg_idx].argument, scratch_row, columns);
            gen.push(value, None, memory_limit)?;
        }
        _ => unreachable!("AggPlan and TypedAcc always match by construction"),
    }
    Ok(())
}

fn non_numeric_agg_error_type(label: &str, type_id: TypeId) -> QueryError {
    let dummy = match type_id {
        TypeId::Bool => Value::Bool(false),
        TypeId::Str => Value::Str(String::new()),
        TypeId::DateTime => Value::DateTime(0),
        TypeId::Uuid => Value::Uuid([0; 16]),
        TypeId::Bytes => Value::Bytes(Vec::new()),
        TypeId::Json => Value::Json(Box::new([])),
        TypeId::Int => Value::Int(0),
        TypeId::Float => Value::Float(0.0),
        TypeId::Empty => Value::Empty,
    };
    non_numeric_agg_error(label, &dummy)
}

fn finalize_acc(plan: &AggPlan, acc: TypedAcc) -> Result<Value, QueryError> {
    Ok(match (plan, acc) {
        (AggPlan::CountAll | AggPlan::CountCol { .. }, TypedAcc::Count(c)) => Value::Int(c),
        (AggPlan::SumInt { .. }, TypedAcc::SumInt { sum, seen }) => {
            if !seen {
                Value::Empty
            } else {
                Value::Int(i64::try_from(sum).map_err(|_| agg_overflow_error("sum"))?)
            }
        }
        (AggPlan::AvgInt { .. }, TypedAcc::AvgInt { sum, count }) => {
            if count == 0 {
                Value::Empty
            } else {
                Value::Float((sum as f64) / (count as f64))
            }
        }
        (AggPlan::SumFloat { .. }, TypedAcc::SumFloat { sum, seen }) => {
            if !seen {
                Value::Empty
            } else {
                // `+ 0.0` matches `NumericAgg::sum` (`float_sum.total() + int_sum as f64`)
                // so a single `-0.0` normalizes identically across paths.
                Value::Float(sum.total() + 0.0)
            }
        }
        (AggPlan::AvgFloat { .. }, TypedAcc::AvgFloat { sum, count }) => {
            if count == 0 {
                Value::Empty
            } else {
                Value::Float((sum.total() + 0.0) / (count as f64))
            }
        }
        (AggPlan::MinInt { .. } | AggPlan::MaxInt { .. }, TypedAcc::ExtInt(v)) => {
            v.map(Value::Int).unwrap_or(Value::Empty)
        }
        (AggPlan::MinDateTime { .. } | AggPlan::MaxDateTime { .. }, TypedAcc::ExtInt(v)) => {
            v.map(Value::DateTime).unwrap_or(Value::Empty)
        }
        (AggPlan::MinFloat { .. } | AggPlan::MaxFloat { .. }, TypedAcc::ExtFloat(v)) => {
            v.map(Value::Float).unwrap_or(Value::Empty)
        }
        (AggPlan::MinBool { .. } | AggPlan::MaxBool { .. }, TypedAcc::ExtBool(v)) => {
            v.map(Value::Bool).unwrap_or(Value::Empty)
        }
        (AggPlan::MinUuid { .. } | AggPlan::MaxUuid { .. }, TypedAcc::ExtUuid(v)) => {
            v.map(Value::Uuid).unwrap_or(Value::Empty)
        }
        (AggPlan::MinStr { .. } | AggPlan::MaxStr { .. }, TypedAcc::ExtBytes(v)) => match v {
            None => Value::Empty,
            Some(bytes) => {
                let s = match String::from_utf8(bytes) {
                    Ok(s) => s,
                    Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
                };
                Value::Str(s)
            }
        },
        (AggPlan::MinBytes { .. } | AggPlan::MaxBytes { .. }, TypedAcc::ExtBytes(v)) => {
            v.map(Value::Bytes).unwrap_or(Value::Empty)
        }
        (AggPlan::MinJson { .. } | AggPlan::MaxJson { .. }, TypedAcc::ExtBytes(v)) => v
            .map(|b| Value::Json(b.into_boxed_slice()))
            .unwrap_or(Value::Empty),
        (
            AggPlan::CountDistinctInt { .. } | AggPlan::CountDistinctDateTime { .. },
            TypedAcc::DistinctInt(s),
        ) => Value::Int(s.map_or(0, |s| s.len() as i64)),
        (AggPlan::CountDistinctFloat { .. }, TypedAcc::DistinctU64(s)) => {
            Value::Int(s.map_or(0, |s| s.len() as i64))
        }
        (AggPlan::CountDistinctBool { .. }, TypedAcc::DistinctBool(mask)) => {
            Value::Int(mask.count_ones() as i64)
        }
        (AggPlan::CountDistinctUuid { .. }, TypedAcc::DistinctUuid(s)) => {
            Value::Int(s.map_or(0, |s| s.len() as i64))
        }
        (
            AggPlan::CountDistinctStr { .. }
            | AggPlan::CountDistinctBytes { .. }
            | AggPlan::CountDistinctJson { .. },
            TypedAcc::DistinctBytes(s),
        ) => Value::Int(s.map_or(0, |s| s.len() as i64)),
        (AggPlan::NonNumericSumAvg { .. }, TypedAcc::EmptyOnly) => Value::Empty,
        (AggPlan::ExprAgg { .. }, TypedAcc::Generic(gen)) => gen.finalize()?,
        _ => unreachable!("AggPlan and TypedAcc always match by construction"),
    })
}

fn expr_is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::ValueLit(_) | Expr::Null => true,
        Expr::UnaryOp(_, inner) | Expr::Cast(inner, _) => expr_is_constant(inner),
        Expr::BinaryOp(l, _, r) | Expr::Coalesce(l, r) => {
            expr_is_constant(l) && expr_is_constant(r)
        }
        Expr::ScalarFunc(_, args) => args.iter().all(expr_is_constant),
        Expr::InList { expr, list, .. } => {
            expr_is_constant(expr) && list.iter().all(expr_is_constant)
        }
        Expr::Case { whens, else_expr } => {
            whens
                .iter()
                .all(|(w, t)| expr_is_constant(w) && expr_is_constant(t))
                && else_expr.as_ref().is_none_or(|e| expr_is_constant(e))
        }
        _ => false,
    }
}

/// Collect every column index referenced anywhere inside `expr`, including
/// qualified fields and JSON path bases.
fn collect_expr_col_indices(expr: &Expr, columns: &[String], out: &mut Vec<usize>) {
    match expr {
        Expr::Field(name) if name != "*" => {
            if let Ok(idx) = super::aggregate::resolve_group_column(name, columns) {
                out.push(idx);
            }
        }
        Expr::QualifiedField { qualifier, field } => {
            if let Ok(idx) =
                super::aggregate::resolve_group_column(&format!("{qualifier}.{field}"), columns)
            {
                out.push(idx);
            }
        }
        Expr::JsonPath { base, .. } => {
            collect_expr_col_indices(base, columns, out);
        }
        Expr::BinaryOp(l, _, r) | Expr::Coalesce(l, r) => {
            collect_expr_col_indices(l, columns, out);
            collect_expr_col_indices(r, columns, out);
        }
        Expr::UnaryOp(_, inner) | Expr::FunctionCall(_, inner, _) | Expr::Cast(inner, _) => {
            collect_expr_col_indices(inner, columns, out);
        }
        Expr::ScalarFunc(_, args) => {
            for arg in args {
                collect_expr_col_indices(arg, columns, out);
            }
        }
        Expr::InList { expr, list, .. } => {
            collect_expr_col_indices(expr, columns, out);
            for item in list {
                collect_expr_col_indices(item, columns, out);
            }
        }
        Expr::Case { whens, else_expr } => {
            for (c, r) in whens {
                collect_expr_col_indices(c, columns, out);
                collect_expr_col_indices(r, columns, out);
            }
            if let Some(e) = else_expr {
                collect_expr_col_indices(e, columns, out);
            }
        }
        _ => {}
    }
}

fn build_agg_plan(
    agg: &GroupAgg,
    agg_idx: usize,
    direct_col: Option<usize>,
    schema: &Schema,
) -> AggPlan {
    if agg.function == AggFunc::Count && matches!(&agg.argument, Expr::Field(n) if n == "*") {
        return AggPlan::CountAll;
    }
    let Some(col) = direct_col else {
        return AggPlan::ExprAgg {
            func: agg.function,
            agg_idx,
        };
    };
    let type_id = schema.columns[col].type_id;
    match agg.function {
        AggFunc::Count => AggPlan::CountCol { col },
        AggFunc::Sum => match type_id {
            TypeId::Int => AggPlan::SumInt { col },
            TypeId::Float => AggPlan::SumFloat { col },
            _ => AggPlan::NonNumericSumAvg {
                col,
                is_sum: true,
                type_id,
            },
        },
        AggFunc::Avg => match type_id {
            TypeId::Int => AggPlan::AvgInt { col },
            TypeId::Float => AggPlan::AvgFloat { col },
            _ => AggPlan::NonNumericSumAvg {
                col,
                is_sum: false,
                type_id,
            },
        },
        AggFunc::Min => match type_id {
            TypeId::Int => AggPlan::MinInt { col },
            TypeId::DateTime => AggPlan::MinDateTime { col },
            TypeId::Float => AggPlan::MinFloat { col },
            TypeId::Bool => AggPlan::MinBool { col },
            TypeId::Uuid => AggPlan::MinUuid { col },
            TypeId::Str => AggPlan::MinStr { col },
            TypeId::Bytes => AggPlan::MinBytes { col },
            TypeId::Json => AggPlan::MinJson { col },
            TypeId::Empty => AggPlan::ExprAgg {
                func: agg.function,
                agg_idx,
            },
        },
        AggFunc::Max => match type_id {
            TypeId::Int => AggPlan::MaxInt { col },
            TypeId::DateTime => AggPlan::MaxDateTime { col },
            TypeId::Float => AggPlan::MaxFloat { col },
            TypeId::Bool => AggPlan::MaxBool { col },
            TypeId::Uuid => AggPlan::MaxUuid { col },
            TypeId::Str => AggPlan::MaxStr { col },
            TypeId::Bytes => AggPlan::MaxBytes { col },
            TypeId::Json => AggPlan::MaxJson { col },
            TypeId::Empty => AggPlan::ExprAgg {
                func: agg.function,
                agg_idx,
            },
        },
        AggFunc::CountDistinct => match type_id {
            TypeId::Int => AggPlan::CountDistinctInt { col },
            TypeId::DateTime => AggPlan::CountDistinctDateTime { col },
            TypeId::Float => AggPlan::CountDistinctFloat { col },
            TypeId::Bool => AggPlan::CountDistinctBool { col },
            TypeId::Uuid => AggPlan::CountDistinctUuid { col },
            TypeId::Str => AggPlan::CountDistinctStr { col },
            TypeId::Bytes => AggPlan::CountDistinctBytes { col },
            TypeId::Json => AggPlan::CountDistinctJson { col },
            TypeId::Empty => AggPlan::ExprAgg {
                func: agg.function,
                agg_idx,
            },
        },
    }
}

/// Fused filter evaluator for streaming scans.
enum StreamFilter<'a> {
    None,
    /// Compiled predicate safe for every row (either table has no overflow, or
    /// predicate only references fixed columns which never spill).
    Compiled(CompiledPredicate),
    /// Compiled predicate for v0/v1 rows, with overflow-aware selective decode
    /// fallback for v2 rows (because `CompiledPredicate`'s v2 fallback reports
    /// spilled var columns as Empty).
    CompiledWithV2Fallback {
        compiled: CompiledPredicate,
        expr: &'a Expr,
        cols: Vec<usize>,
    },
    /// Generic predicate evaluated on selectively-decoded columns into a
    /// reusable scratch row.
    Selective {
        expr: &'a Expr,
        cols: Vec<usize>,
    },
}

impl<'a> StreamFilter<'a> {
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn matches<const HAS_OVERFLOW: bool>(
        &self,
        data: &[u8],
        slot: &OnDiskSlot<'_>,
        body: &[u8],
        is_v2: bool,
        ovf: usize,
        schema: &Schema,
        layout: &RawLayout,
        columns: &[String],
        pred_scratch: &mut [Value],
        memory_limit: usize,
    ) -> Result<bool, QueryError> {
        match self {
            StreamFilter::None => Ok(true),
            StreamFilter::Compiled(pred) => Ok(pred(data)),
            StreamFilter::CompiledWithV2Fallback {
                compiled,
                expr,
                cols,
            } => {
                if !HAS_OVERFLOW || !is_v2 {
                    Ok(compiled(data))
                } else {
                    for &ci in cols {
                        pred_scratch[ci] = layout.decode_value::<HAS_OVERFLOW>(
                            schema,
                            slot,
                            body,
                            is_v2,
                            ovf,
                            ci,
                            memory_limit,
                        )?;
                    }
                    Ok(eval_predicate(expr, pred_scratch, columns))
                }
            }
            StreamFilter::Selective { expr, cols } => {
                for &ci in cols {
                    pred_scratch[ci] = layout.decode_value::<HAS_OVERFLOW>(
                        schema,
                        slot,
                        body,
                        is_v2,
                        ovf,
                        ci,
                        memory_limit,
                    )?;
                }
                Ok(eval_predicate(expr, pred_scratch, columns))
            }
        }
    }
}

/// Shared execution context passed into the specialized streaming scan loops.
struct StreamCtx<'a> {
    table: &'a str,
    schema: &'a Schema,
    layout: RawLayout,
    columns: Vec<String>,
    out_columns: Vec<String>,
    keys: &'a [GroupKey],
    aggregates: &'a [GroupAgg],
    agg_plans: Vec<AggPlan>,
    having: &'a Option<Expr>,
    filter: StreamFilter<'a>,
    scratch_cols: Vec<usize>,
    memory_limit: usize,
}

/// Strategy for grouping keys during streaming execution.
enum KeyStrategy {
    Constant(Vec<Value>),
    SingleInt { col: usize, is_datetime: bool },
    SingleFloat { col: usize },
    SingleBool { col: usize },
    SingleUuid { col: usize },
    SingleBytes { col: usize, kind: BytesKeyKind },
    MultiOrExpr { key_cols: Vec<Option<usize>> },
}

#[derive(Clone, Copy)]
enum BytesKeyKind {
    Str,
    Bytes,
    Json,
}

impl BytesKeyKind {
    fn into_value(self, key: CompactBytes) -> Value {
        match self {
            BytesKeyKind::Str => key.into_str_value(),
            BytesKeyKind::Bytes => key.into_bytes_value(),
            BytesKeyKind::Json => key.into_json_value(),
        }
    }
}

impl Engine {
    /// Stream a single-table `GroupBy` directly from on-disk heap slots into
    /// accounted per-group accumulators without materializing input rows.
    ///
    /// Returns `Ok(None)` when the shape must fall back to the generic executor
    /// (joins, subqueries, dirty materialized views, symmetric provenance, or
    /// forced-generic test mode). Memory budget errors return `Err` immediately
    /// before overspending rather than falling back to full materialization.
    pub(in crate::executor) fn try_stream_group_by(
        &self,
        input: &PlanNode,
        keys: &[GroupKey],
        aggregates: &[GroupAgg],
        having: &Option<Expr>,
    ) -> Result<Option<QueryResult>, QueryError> {
        if aggregates
            .iter()
            .any(|aggregate| aggregate.provenance_alias.is_some())
        {
            return Ok(None);
        }

        let (table, alias, predicate): (&str, Option<&str>, Option<&Expr>) = match input {
            PlanNode::SeqScan { table } => (table.as_str(), None, None),
            PlanNode::AliasScan { table, alias } => (table.as_str(), Some(alias.as_str()), None),
            PlanNode::Filter {
                input: inner,
                predicate,
            } => {
                if contains_subquery(predicate) {
                    return Ok(None);
                }
                match inner.as_ref() {
                    PlanNode::SeqScan { table } => (table.as_str(), None, Some(predicate)),
                    PlanNode::AliasScan { table, alias } => {
                        (table.as_str(), Some(alias.as_str()), Some(predicate))
                    }
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        };

        // The generic scan owns dirty materialized view refresh and readonly escalation.
        if self.view_registry.is_dirty(table) {
            return Ok(None);
        }

        if keys.iter().any(|k| contains_subquery(&k.expr))
            || aggregates.iter().any(|a| contains_subquery(&a.argument))
        {
            return Ok(None);
        }

        let schema = self
            .catalog
            .schema(table)
            .ok_or_else(|| QueryError::TableNotFound(table.to_string()))?;

        let is_const_group = keys.is_empty() || keys.iter().all(|key| expr_is_constant(&key.expr));
        if is_const_group {
            if self.generic_path_forced("aggregate:stream-constant-group") {
                return Ok(None);
            }
        } else if self.generic_path_forced("aggregate:stream-group-by") {
            return Ok(None);
        }

        let columns: Vec<String> = match alias {
            Some(a) => schema
                .columns
                .iter()
                .map(|c| format!("{a}.{}", c.name))
                .collect(),
            None => schema.columns.iter().map(|c| c.name.clone()).collect(),
        };

        // Validate/resolve direct key and aggregate column references up front so
        // missing or ambiguous columns surface the exact same errors as generic.
        let key_indices: Vec<Option<usize>> = keys
            .iter()
            .map(|k| resolve_direct_group_expr(&k.expr, &columns))
            .collect::<Result<Vec<_>, _>>()?;
        let agg_indices: Vec<Option<usize>> = aggregates
            .iter()
            .map(|a| resolve_direct_group_expr(&a.argument, &columns))
            .collect::<Result<Vec<_>, _>>()?;

        let agg_plans: Vec<AggPlan> = aggregates
            .iter()
            .enumerate()
            .map(|(ai, agg)| build_agg_plan(agg, ai, agg_indices[ai], schema))
            .collect();

        let key_strategy = if is_const_group {
            let const_vals = keys.iter().map(|k| eval_expr(&k.expr, &[], &[])).collect();
            KeyStrategy::Constant(const_vals)
        } else if keys.len() == 1 {
            if let Some(col) = key_indices[0] {
                match schema.columns[col].type_id {
                    TypeId::Int => KeyStrategy::SingleInt {
                        col,
                        is_datetime: false,
                    },
                    TypeId::DateTime => KeyStrategy::SingleInt {
                        col,
                        is_datetime: true,
                    },
                    TypeId::Float => KeyStrategy::SingleFloat { col },
                    TypeId::Bool => KeyStrategy::SingleBool { col },
                    TypeId::Uuid => KeyStrategy::SingleUuid { col },
                    TypeId::Str => KeyStrategy::SingleBytes {
                        col,
                        kind: BytesKeyKind::Str,
                    },
                    TypeId::Bytes => KeyStrategy::SingleBytes {
                        col,
                        kind: BytesKeyKind::Bytes,
                    },
                    TypeId::Json => KeyStrategy::SingleBytes {
                        col,
                        kind: BytesKeyKind::Json,
                    },
                    TypeId::Empty => KeyStrategy::MultiOrExpr {
                        key_cols: key_indices,
                    },
                }
            } else {
                KeyStrategy::MultiOrExpr {
                    key_cols: key_indices,
                }
            }
        } else {
            KeyStrategy::MultiOrExpr {
                key_cols: key_indices,
            }
        };

        // Collect columns that expression-valued keys or expression-valued
        // aggregates require in the reusable scratch row.
        let mut scratch_cols: Vec<usize> = Vec::new();
        if let KeyStrategy::MultiOrExpr { ref key_cols } = key_strategy {
            for (k, col_opt) in keys.iter().zip(key_cols) {
                if col_opt.is_none() {
                    collect_expr_col_indices(&k.expr, &columns, &mut scratch_cols);
                }
            }
        }
        for (plan, agg) in agg_plans.iter().zip(aggregates) {
            if plan.needs_scratch_row() {
                collect_expr_col_indices(&agg.argument, &columns, &mut scratch_cols);
            }
        }
        scratch_cols.sort_unstable();
        scratch_cols.dedup();

        let has_overflow = self.catalog.table_has_overflow(table);
        let filter = match predicate {
            None => StreamFilter::None,
            Some(pred) => {
                // `compile_predicate` only matches bare `Expr::Field` against
                // schema column names. For `SeqScan` we compile directly;
                // `AliasScan` or non-compilable shapes stream with selective decode.
                let compiled = if alias.is_none() {
                    let fast = FastLayout::new(schema);
                    self.compile_predicate_unless_forced(
                        "aggregate:stream-group-by:predicate",
                        pred,
                        &columns,
                        &fast,
                        schema,
                    )
                } else {
                    None
                };
                match compiled {
                    Some(cp) => {
                        if has_overflow && expr_forces_generic_on_overflow(pred, schema) {
                            let mut cols = Vec::new();
                            collect_expr_col_indices(pred, &columns, &mut cols);
                            cols.sort_unstable();
                            cols.dedup();
                            StreamFilter::CompiledWithV2Fallback {
                                compiled: cp,
                                expr: pred,
                                cols,
                            }
                        } else {
                            StreamFilter::Compiled(cp)
                        }
                    }
                    None => {
                        let mut cols = Vec::new();
                        collect_expr_col_indices(pred, &columns, &mut cols);
                        cols.sort_unstable();
                        cols.dedup();
                        StreamFilter::Selective { expr: pred, cols }
                    }
                }
            }
        };

        let mut out_columns: Vec<String> = keys.iter().map(|k| k.output_name()).collect();
        out_columns.extend(aggregates.iter().map(|a| a.output_name.clone()));

        let memory_limit = self.query_memory_limit();

        // Charge fixed setup state before touching any input row so a tiny
        // budget refuses cleanly with 0 rows scanned.
        let setup_bytes = schema
            .columns
            .len()
            .saturating_mul(64)
            .saturating_add(keys.len().saturating_mul(64))
            .saturating_add(
                aggregates
                    .len()
                    .saturating_mul(std::mem::size_of::<TypedAcc>() + 128),
            )
            .saturating_add(
                out_columns
                    .iter()
                    .map(|name| name.len().saturating_mul(2))
                    .sum::<usize>(),
            )
            .saturating_add(512);
        mem_budget::charge(setup_bytes, memory_limit)?;

        let ctx = StreamCtx {
            table,
            schema,
            layout: RawLayout::new(schema),
            columns,
            out_columns,
            keys,
            aggregates,
            agg_plans,
            having,
            filter,
            scratch_cols,
            memory_limit,
        };

        let result = if has_overflow {
            self.run_streaming_group_by::<true>(ctx, key_strategy)?
        } else {
            self.run_streaming_group_by::<false>(ctx, key_strategy)?
        };
        Ok(Some(result))
    }

    fn run_streaming_group_by<const HAS_OVERFLOW: bool>(
        &self,
        ctx: StreamCtx<'_>,
        strategy: KeyStrategy,
    ) -> Result<QueryResult, QueryError> {
        let count_all_only = ctx
            .agg_plans
            .iter()
            .all(|plan| matches!(plan, AggPlan::CountAll));

        match strategy {
            KeyStrategy::Constant(const_keys) => {
                self.stream_constant_group::<HAS_OVERFLOW>(&ctx, const_keys)
            }
            KeyStrategy::SingleInt { col, is_datetime } => {
                if count_all_only {
                    self.stream_single_int_count_only::<HAS_OVERFLOW>(&ctx, col, is_datetime)
                } else {
                    self.stream_single_int_multi::<HAS_OVERFLOW>(&ctx, col, is_datetime)
                }
            }
            KeyStrategy::SingleBytes { col, kind } => {
                if count_all_only {
                    self.stream_single_bytes_count_only::<HAS_OVERFLOW>(&ctx, col, kind)
                } else {
                    self.stream_single_bytes_multi::<HAS_OVERFLOW>(&ctx, col, kind)
                }
            }
            KeyStrategy::SingleFloat { col } => {
                if count_all_only {
                    self.stream_single_float_count_only::<HAS_OVERFLOW>(&ctx, col)
                } else {
                    self.stream_single_float_multi::<HAS_OVERFLOW>(&ctx, col)
                }
            }
            KeyStrategy::SingleBool { col } => self.stream_single_bool::<HAS_OVERFLOW>(&ctx, col),
            KeyStrategy::SingleUuid { col } => self.stream_single_uuid::<HAS_OVERFLOW>(&ctx, col),
            KeyStrategy::MultiOrExpr { key_cols } => {
                self.stream_multi_or_expr::<HAS_OVERFLOW>(&ctx, &key_cols)
            }
        }
    }

    /// Constant-key or zero-key group: zero hash table overhead, single flat
    /// accumulator vector.
    fn stream_constant_group<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        const_keys: Vec<Value>,
    ) -> Result<QueryResult, QueryError> {
        let mut accs: Vec<TypedAcc> = ctx.agg_plans.iter().map(AggPlan::new_acc).collect();
        let mut seen = false;
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                seen = true;
                if !ctx.scratch_cols.is_empty() {
                    for &ci in &ctx.scratch_cols {
                        match ctx.layout.decode_value::<HAS_OVERFLOW>(
                            ctx.schema,
                            &slot,
                            body,
                            is_v2,
                            ovf,
                            ci,
                            ctx.memory_limit,
                        ) {
                            Ok(v) => expr_scratch[ci] = v,
                            Err(err) => {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                        }
                    }
                }
                for (plan, acc) in ctx.agg_plans.iter().zip(accs.iter_mut()) {
                    if let Err(err) = update_acc::<HAS_OVERFLOW>(
                        plan,
                        acc,
                        &ctx.layout,
                        &slot,
                        body,
                        is_v2,
                        ovf,
                        ctx.aggregates,
                        &ctx.columns,
                        &expr_scratch,
                        ctx.memory_limit,
                    ) {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        let mut rows = Vec::new();
        if seen {
            let mut row = Vec::with_capacity(const_keys.len() + ctx.agg_plans.len());
            row.extend(const_keys);
            for (plan, acc) in ctx.agg_plans.iter().zip(accs) {
                row.push(finalize_acc(plan, acc)?);
            }
            if ctx
                .having
                .as_ref()
                .is_none_or(|h| eval_predicate(h, &row, &ctx.out_columns))
            {
                rows.push(row);
            }
        }
        Ok(QueryResult::Rows {
            columns: ctx.out_columns.clone(),
            rows,
        })
    }

    /// Single `Int`/`DateTime` group key with only `count(*)` (or 0) aggregates.
    /// Stores `(first_seen_order, count)` inline in the map value.
    fn stream_single_int_count_only<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
        is_datetime: bool,
    ) -> Result<QueryResult, QueryError> {
        let mut map: FxHashMap<i64, (u32, i64)> = FxHashMap::default();
        let mut null_group: Option<(u32, i64)> = None;
        let mut next_order: u32 = 0;
        let out_row_base = std::mem::size_of::<Vec<Value>>()
            .saturating_add((1 + ctx.agg_plans.len()).saturating_mul(std::mem::size_of::<Value>()));
        let entry_bytes = hash_map_entry_bytes::<i64, (u32, i64)>().saturating_add(out_row_base);
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                if ctx.layout.is_null(body, key_col) {
                    match &mut null_group {
                        Some(entry) => entry.1 += 1,
                        None => {
                            if let Err(err) = mem_budget::charge(entry_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            null_group = Some((next_order, 1));
                            next_order += 1;
                        }
                    }
                } else {
                    let key = ctx.layout.read_i64(body, ovf, key_col);
                    match map.entry(key) {
                        Entry::Occupied(mut occ) => {
                            occ.get_mut().1 += 1;
                        }
                        Entry::Vacant(vac) => {
                            if let Err(err) = mem_budget::charge(entry_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            vac.insert((next_order, 1));
                            next_order += 1;
                        }
                    }
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        finalize_count_only_groups(
            next_order as usize,
            null_group,
            map.into_iter().map(|(k, (order, count))| {
                let kv = if is_datetime {
                    Value::DateTime(k)
                } else {
                    Value::Int(k)
                };
                (order, kv, count)
            }),
            ctx,
        )
    }

    /// Single `Str`/`Bytes`/`Json` group key with only `count(*)` (or 0)
    /// aggregates. Probes by `&[u8]` with zero allocation on cache hits and
    /// inline storage for keys <= 22 bytes.
    fn stream_single_bytes_count_only<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
        kind: BytesKeyKind,
    ) -> Result<QueryResult, QueryError> {
        let mut map: FxHashMap<CompactBytes, (u32, i64)> = FxHashMap::default();
        let mut null_group: Option<(u32, i64)> = None;
        let mut next_order: u32 = 0;
        let out_row_base = std::mem::size_of::<Vec<Value>>()
            .saturating_add((1 + ctx.agg_plans.len()).saturating_mul(std::mem::size_of::<Value>()));
        let base_entry_bytes =
            hash_map_entry_bytes::<CompactBytes, (u32, i64)>().saturating_add(out_row_base);
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                if ctx.layout.is_null(body, key_col) {
                    match &mut null_group {
                        Some(entry) => entry.1 += 1,
                        None => {
                            if let Err(err) = mem_budget::charge(base_entry_bytes, ctx.memory_limit)
                            {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            null_group = Some((next_order, 1));
                            next_order += 1;
                        }
                    }
                } else {
                    let raw = match ctx.layout.read_var_bytes::<HAS_OVERFLOW>(
                        &slot,
                        body,
                        is_v2,
                        ovf,
                        key_col,
                        ctx.memory_limit,
                    ) {
                        Ok(r) => r,
                        Err(err) => {
                            error = Some(err);
                            return ControlFlow::Break(());
                        }
                    };
                    let key_bytes = match kind {
                        BytesKeyKind::Str => normalize_utf8_bytes(&raw),
                        BytesKeyKind::Bytes | BytesKeyKind::Json => raw,
                    };
                    if let Some(entry) = map.get_mut(key_bytes.as_ref()) {
                        entry.1 += 1;
                    } else {
                        let charge_bytes = base_entry_bytes
                            .saturating_add(key_bytes.len())
                            .saturating_add(CompactBytes::estimated_heap_bytes_for(
                                key_bytes.len(),
                            ));
                        if let Err(err) = mem_budget::charge(charge_bytes, ctx.memory_limit) {
                            error = Some(err);
                            return ControlFlow::Break(());
                        }
                        map.insert(CompactBytes::from_slice(&key_bytes), (next_order, 1));
                        next_order += 1;
                    }
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        finalize_count_only_groups(
            next_order as usize,
            null_group,
            map.into_iter()
                .map(|(k, (order, count))| (order, kind.into_value(k), count)),
            ctx,
        )
    }

    /// Single `Float` group key with only `count(*)` (or 0) aggregates.
    fn stream_single_float_count_only<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
    ) -> Result<QueryResult, QueryError> {
        let mut map: FxHashMap<u64, (u32, i64)> = FxHashMap::default();
        let mut null_group: Option<(u32, i64)> = None;
        let mut next_order: u32 = 0;
        let out_row_base = std::mem::size_of::<Vec<Value>>()
            .saturating_add((1 + ctx.agg_plans.len()).saturating_mul(std::mem::size_of::<Value>()));
        let entry_bytes = hash_map_entry_bytes::<u64, (u32, i64)>().saturating_add(out_row_base);
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                if ctx.layout.is_null(body, key_col) {
                    match &mut null_group {
                        Some(entry) => entry.1 += 1,
                        None => {
                            if let Err(err) = mem_budget::charge(entry_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            null_group = Some((next_order, 1));
                            next_order += 1;
                        }
                    }
                } else {
                    let bits = ctx.layout.read_f64(body, ovf, key_col).to_bits();
                    match map.entry(bits) {
                        Entry::Occupied(mut occ) => {
                            occ.get_mut().1 += 1;
                        }
                        Entry::Vacant(vac) => {
                            if let Err(err) = mem_budget::charge(entry_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            vac.insert((next_order, 1));
                            next_order += 1;
                        }
                    }
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        finalize_count_only_groups(
            next_order as usize,
            null_group,
            map.into_iter()
                .map(|(bits, (order, count))| (order, Value::Float(f64::from_bits(bits)), count)),
            ctx,
        )
    }

    /// Single `Int`/`DateTime` group key with arbitrary aggregates.
    fn stream_single_int_multi<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
        is_datetime: bool,
    ) -> Result<QueryResult, QueryError> {
        let stride = ctx.agg_plans.len();
        let mut map: FxHashMap<i64, u32> = FxHashMap::default();
        let mut null_group: Option<u32> = None;
        let mut accs: Vec<TypedAcc> = Vec::new();
        let mut next_group: u32 = 0;
        let out_row_base = std::mem::size_of::<Vec<Value>>()
            .saturating_add((1 + stride).saturating_mul(std::mem::size_of::<Value>()));
        let group_bytes = hash_map_entry_bytes::<i64, u32>()
            .saturating_add(stride.saturating_mul(std::mem::size_of::<TypedAcc>() * 2))
            .saturating_add(out_row_base);
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let gid = if ctx.layout.is_null(body, key_col) {
                    match null_group {
                        Some(g) => g,
                        None => {
                            if let Err(err) = mem_budget::charge(group_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            let g = next_group;
                            next_group += 1;
                            null_group = Some(g);
                            accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                            g
                        }
                    }
                } else {
                    let key = ctx.layout.read_i64(body, ovf, key_col);
                    match map.entry(key) {
                        Entry::Occupied(occ) => *occ.get(),
                        Entry::Vacant(vac) => {
                            if let Err(err) = mem_budget::charge(group_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            let g = next_group;
                            next_group += 1;
                            vac.insert(g);
                            accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                            g
                        }
                    }
                };
                if let Err(err) = update_group_accs::<HAS_OVERFLOW>(
                    ctx,
                    &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    &mut expr_scratch,
                ) {
                    error = Some(err);
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        let mut ordered_keys: Vec<Value> = vec![Value::Empty; next_group as usize];
        for (k, g) in map {
            ordered_keys[g as usize] = if is_datetime {
                Value::DateTime(k)
            } else {
                Value::Int(k)
            };
        }
        finalize_single_key_multi_groups(ordered_keys, accs, ctx)
    }

    /// Single `Str`/`Bytes`/`Json` group key with arbitrary aggregates.
    fn stream_single_bytes_multi<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
        kind: BytesKeyKind,
    ) -> Result<QueryResult, QueryError> {
        let stride = ctx.agg_plans.len();
        let mut map: FxHashMap<CompactBytes, u32> = FxHashMap::default();
        let mut null_group: Option<u32> = None;
        let mut accs: Vec<TypedAcc> = Vec::new();
        let mut next_group: u32 = 0;
        let out_row_base = std::mem::size_of::<Vec<Value>>()
            .saturating_add((1 + stride).saturating_mul(std::mem::size_of::<Value>()));
        let base_group_bytes = hash_map_entry_bytes::<CompactBytes, u32>()
            .saturating_add(stride.saturating_mul(std::mem::size_of::<TypedAcc>() * 2))
            .saturating_add(out_row_base);
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let gid = if ctx.layout.is_null(body, key_col) {
                    match null_group {
                        Some(g) => g,
                        None => {
                            if let Err(err) = mem_budget::charge(base_group_bytes, ctx.memory_limit)
                            {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            let g = next_group;
                            next_group += 1;
                            null_group = Some(g);
                            accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                            g
                        }
                    }
                } else {
                    let raw = match ctx.layout.read_var_bytes::<HAS_OVERFLOW>(
                        &slot,
                        body,
                        is_v2,
                        ovf,
                        key_col,
                        ctx.memory_limit,
                    ) {
                        Ok(r) => r,
                        Err(err) => {
                            error = Some(err);
                            return ControlFlow::Break(());
                        }
                    };
                    let key_bytes = match kind {
                        BytesKeyKind::Str => normalize_utf8_bytes(&raw),
                        BytesKeyKind::Bytes | BytesKeyKind::Json => raw,
                    };
                    if let Some(&g) = map.get(key_bytes.as_ref()) {
                        g
                    } else {
                        let charge_bytes = base_group_bytes
                            .saturating_add(key_bytes.len())
                            .saturating_add(CompactBytes::estimated_heap_bytes_for(
                                key_bytes.len(),
                            ));
                        if let Err(err) = mem_budget::charge(charge_bytes, ctx.memory_limit) {
                            error = Some(err);
                            return ControlFlow::Break(());
                        }
                        let g = next_group;
                        next_group += 1;
                        map.insert(CompactBytes::from_slice(&key_bytes), g);
                        accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                        g
                    }
                };
                if let Err(err) = update_group_accs::<HAS_OVERFLOW>(
                    ctx,
                    &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    &mut expr_scratch,
                ) {
                    error = Some(err);
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        let mut ordered_keys: Vec<Value> = vec![Value::Empty; next_group as usize];
        for (k, g) in map {
            ordered_keys[g as usize] = kind.into_value(k);
        }
        finalize_single_key_multi_groups(ordered_keys, accs, ctx)
    }

    /// Single `Float` group key with arbitrary aggregates.
    fn stream_single_float_multi<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
    ) -> Result<QueryResult, QueryError> {
        let stride = ctx.agg_plans.len();
        let mut map: FxHashMap<u64, u32> = FxHashMap::default();
        let mut null_group: Option<u32> = None;
        let mut accs: Vec<TypedAcc> = Vec::new();
        let mut next_group: u32 = 0;
        let out_row_base = std::mem::size_of::<Vec<Value>>()
            .saturating_add((1 + stride).saturating_mul(std::mem::size_of::<Value>()));
        let group_bytes = hash_map_entry_bytes::<u64, u32>()
            .saturating_add(stride.saturating_mul(std::mem::size_of::<TypedAcc>() * 2))
            .saturating_add(out_row_base);
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let gid = if ctx.layout.is_null(body, key_col) {
                    match null_group {
                        Some(g) => g,
                        None => {
                            if let Err(err) = mem_budget::charge(group_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            let g = next_group;
                            next_group += 1;
                            null_group = Some(g);
                            accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                            g
                        }
                    }
                } else {
                    let bits = ctx.layout.read_f64(body, ovf, key_col).to_bits();
                    match map.entry(bits) {
                        Entry::Occupied(occ) => *occ.get(),
                        Entry::Vacant(vac) => {
                            if let Err(err) = mem_budget::charge(group_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            let g = next_group;
                            next_group += 1;
                            vac.insert(g);
                            accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                            g
                        }
                    }
                };
                if let Err(err) = update_group_accs::<HAS_OVERFLOW>(
                    ctx,
                    &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    &mut expr_scratch,
                ) {
                    error = Some(err);
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        let mut ordered_keys: Vec<Value> = vec![Value::Empty; next_group as usize];
        for (bits, g) in map {
            ordered_keys[g as usize] = Value::Float(f64::from_bits(bits));
        }
        finalize_single_key_multi_groups(ordered_keys, accs, ctx)
    }

    /// Single `Bool` group key: at most 3 groups (`Empty`, `false`, `true`),
    /// indexed directly without hashing.
    fn stream_single_bool<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
    ) -> Result<QueryResult, QueryError> {
        let stride = ctx.agg_plans.len();
        let mut slots: [Option<u32>; 3] = [None; 3];
        let mut ordered_keys: Vec<Value> = Vec::with_capacity(3);
        let mut accs: Vec<TypedAcc> = Vec::new();
        let group_bytes = stride
            .saturating_mul(std::mem::size_of::<TypedAcc>() * 2)
            .saturating_add(64);
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let bucket = if ctx.layout.is_null(body, key_col) {
                    0
                } else if ctx.layout.read_bool(body, ovf, key_col) {
                    2
                } else {
                    1
                };
                let gid = match slots[bucket] {
                    Some(g) => g,
                    None => {
                        if let Err(err) = mem_budget::charge(group_bytes, ctx.memory_limit) {
                            error = Some(err);
                            return ControlFlow::Break(());
                        }
                        let g = ordered_keys.len() as u32;
                        slots[bucket] = Some(g);
                        ordered_keys.push(match bucket {
                            0 => Value::Empty,
                            1 => Value::Bool(false),
                            _ => Value::Bool(true),
                        });
                        accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                        g
                    }
                };
                if let Err(err) = update_group_accs::<HAS_OVERFLOW>(
                    ctx,
                    &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    &mut expr_scratch,
                ) {
                    error = Some(err);
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        finalize_single_key_multi_groups(ordered_keys, accs, ctx)
    }

    /// Single `Uuid` group key.
    fn stream_single_uuid<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
    ) -> Result<QueryResult, QueryError> {
        let stride = ctx.agg_plans.len();
        let mut map: FxHashMap<[u8; 16], u32> = FxHashMap::default();
        let mut null_group: Option<u32> = None;
        let mut accs: Vec<TypedAcc> = Vec::new();
        let mut next_group: u32 = 0;
        let out_row_base = std::mem::size_of::<Vec<Value>>()
            .saturating_add((1 + stride).saturating_mul(std::mem::size_of::<Value>()));
        let group_bytes = hash_map_entry_bytes::<[u8; 16], u32>()
            .saturating_add(stride.saturating_mul(std::mem::size_of::<TypedAcc>() * 2))
            .saturating_add(out_row_base);
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let gid = if ctx.layout.is_null(body, key_col) {
                    match null_group {
                        Some(g) => g,
                        None => {
                            if let Err(err) = mem_budget::charge(group_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            let g = next_group;
                            next_group += 1;
                            null_group = Some(g);
                            accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                            g
                        }
                    }
                } else {
                    let key = ctx.layout.read_uuid(body, ovf, key_col);
                    match map.entry(key) {
                        Entry::Occupied(occ) => *occ.get(),
                        Entry::Vacant(vac) => {
                            if let Err(err) = mem_budget::charge(group_bytes, ctx.memory_limit) {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                            let g = next_group;
                            next_group += 1;
                            vac.insert(g);
                            accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                            g
                        }
                    }
                };
                if let Err(err) = update_group_accs::<HAS_OVERFLOW>(
                    ctx,
                    &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    &mut expr_scratch,
                ) {
                    error = Some(err);
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        let mut ordered_keys: Vec<Value> = vec![Value::Empty; next_group as usize];
        for (k, g) in map {
            ordered_keys[g as usize] = Value::Uuid(k);
        }
        finalize_single_key_multi_groups(ordered_keys, accs, ctx)
    }

    /// Multi-column or expression-valued group keys: decodes only referenced
    /// columns, probes `FxHashMap<Vec<Value>, u32>` by slice (`&[Value]`) with
    /// zero key-vector allocation on cache hits, and charges every new group
    /// before insertion.
    fn stream_multi_or_expr<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_cols: &[Option<usize>],
    ) -> Result<QueryResult, QueryError> {
        let stride = ctx.agg_plans.len();
        let mut map: FxHashMap<Vec<Value>, u32> = FxHashMap::default();
        let mut accs: Vec<TypedAcc> = Vec::new();
        let mut next_group: u32 = 0;
        let out_row_base = std::mem::size_of::<Vec<Value>>()
            .saturating_add((ctx.keys.len() + stride).saturating_mul(std::mem::size_of::<Value>()));
        let base_group_bytes = hash_map_entry_bytes::<Vec<Value>, u32>()
            .saturating_add(stride.saturating_mul(std::mem::size_of::<TypedAcc>() * 2))
            .saturating_add(out_row_base);
        let mut pred_scratch = make_scratch_if(
            !matches!(ctx.filter, StreamFilter::None | StreamFilter::Compiled(_)),
            ctx.schema.columns.len(),
        );
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());
        let mut key_buf: Vec<Value> = Vec::with_capacity(ctx.keys.len());
        let poll_cancel = crate::cancel::has_active_install();
        let mut cancel = CancelCheck::new();
        let mut error: Option<QueryError> = None;

        self.catalog
            .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                #[cfg(feature = "testing")]
                crate::executor::work_stats::record_seq_row();
                if poll_cancel {
                    if let Err(err) = cancel.tick() {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                let data = slot.bytes();
                let (body, is_v2, ovf) =
                    split_row_body::<HAS_OVERFLOW>(data, ctx.layout.ovf_bitmap_size);
                match ctx.filter.matches::<HAS_OVERFLOW>(
                    data,
                    &slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.schema,
                    &ctx.layout,
                    &ctx.columns,
                    &mut pred_scratch,
                    ctx.memory_limit,
                ) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(err) => {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                if !ctx.scratch_cols.is_empty() {
                    for &ci in &ctx.scratch_cols {
                        match ctx.layout.decode_value::<HAS_OVERFLOW>(
                            ctx.schema,
                            &slot,
                            body,
                            is_v2,
                            ovf,
                            ci,
                            ctx.memory_limit,
                        ) {
                            Ok(v) => expr_scratch[ci] = v,
                            Err(err) => {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                        }
                    }
                }
                key_buf.clear();
                for (key, col_opt) in ctx.keys.iter().zip(key_cols) {
                    let v = match col_opt {
                        Some(col) => match ctx.layout.decode_value::<HAS_OVERFLOW>(
                            ctx.schema,
                            &slot,
                            body,
                            is_v2,
                            ovf,
                            *col,
                            ctx.memory_limit,
                        ) {
                            Ok(v) => v,
                            Err(err) => {
                                error = Some(err);
                                return ControlFlow::Break(());
                            }
                        },
                        None => eval_expr(&key.expr, &expr_scratch, &ctx.columns),
                    };
                    key_buf.push(v);
                }
                let gid = if let Some(&g) = map.get(key_buf.as_slice()) {
                    g
                } else {
                    let charge_bytes =
                        base_group_bytes.saturating_add(mem_budget::estimate_row_size(&key_buf));
                    if let Err(err) = mem_budget::charge(charge_bytes, ctx.memory_limit) {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                    let g = next_group;
                    next_group += 1;
                    map.insert(key_buf.clone(), g);
                    accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                    g
                };
                for (plan, acc) in ctx
                    .agg_plans
                    .iter()
                    .zip(&mut accs[gid as usize * stride..(gid as usize + 1) * stride])
                {
                    if let Err(err) = update_acc::<HAS_OVERFLOW>(
                        plan,
                        acc,
                        &ctx.layout,
                        &slot,
                        body,
                        is_v2,
                        ovf,
                        ctx.aggregates,
                        &ctx.columns,
                        &expr_scratch,
                        ctx.memory_limit,
                    ) {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            })
            .map_err(QueryError::from_storage_io)?;

        if let Some(err) = error {
            return Err(err);
        }

        let n_groups = next_group as usize;
        let mut ordered_keys: Vec<Vec<Value>> = vec![Vec::new(); n_groups];
        for (k, g) in map {
            ordered_keys[g as usize] = k;
        }
        let mut out_rows = Vec::with_capacity(n_groups);
        let mut cancel = CancelCheck::new();
        let mut acc_iter = accs.into_iter();
        for key_vals in ordered_keys {
            cancel.tick()?;
            let mut row = Vec::with_capacity(key_vals.len() + stride);
            row.extend(key_vals);
            for plan in &ctx.agg_plans {
                let acc = acc_iter.next().expect("accumulator slot per group");
                row.push(finalize_acc(plan, acc)?);
            }
            if ctx
                .having
                .as_ref()
                .is_none_or(|h| eval_predicate(h, &row, &ctx.out_columns))
            {
                out_rows.push(row);
            }
        }
        Ok(QueryResult::Rows {
            columns: ctx.out_columns.clone(),
            rows: out_rows,
        })
    }
}

#[inline]
fn make_scratch_if(needed: bool, ncols: usize) -> Vec<Value> {
    if needed {
        vec![Value::Empty; ncols]
    } else {
        Vec::new()
    }
}

#[inline]
fn update_group_accs<const HAS_OVERFLOW: bool>(
    ctx: &StreamCtx<'_>,
    group_accs: &mut [TypedAcc],
    slot: &OnDiskSlot<'_>,
    body: &[u8],
    is_v2: bool,
    ovf: usize,
    expr_scratch: &mut [Value],
) -> Result<(), QueryError> {
    if !ctx.scratch_cols.is_empty() {
        for &ci in &ctx.scratch_cols {
            expr_scratch[ci] = ctx.layout.decode_value::<HAS_OVERFLOW>(
                ctx.schema,
                slot,
                body,
                is_v2,
                ovf,
                ci,
                ctx.memory_limit,
            )?;
        }
    }
    for (plan, acc) in ctx.agg_plans.iter().zip(group_accs.iter_mut()) {
        update_acc::<HAS_OVERFLOW>(
            plan,
            acc,
            &ctx.layout,
            slot,
            body,
            is_v2,
            ovf,
            ctx.aggregates,
            &ctx.columns,
            expr_scratch,
            ctx.memory_limit,
        )?;
    }
    Ok(())
}

fn finalize_count_only_groups(
    n_groups: usize,
    null_group: Option<(u32, i64)>,
    entries: impl Iterator<Item = (u32, Value, i64)>,
    ctx: &StreamCtx<'_>,
) -> Result<QueryResult, QueryError> {
    let n_aggs = ctx.agg_plans.len();
    let mut ordered: Vec<(Value, i64)> = vec![(Value::Empty, 0); n_groups];
    if let Some((order, count)) = null_group {
        ordered[order as usize] = (Value::Empty, count);
    }
    for (order, kv, count) in entries {
        ordered[order as usize] = (kv, count);
    }
    let mut out_rows = Vec::with_capacity(n_groups);
    let mut cancel = CancelCheck::new();
    for (kv, count) in ordered {
        cancel.tick()?;
        let mut row = Vec::with_capacity(1 + n_aggs);
        row.push(kv);
        for _ in 0..n_aggs {
            row.push(Value::Int(count));
        }
        if ctx
            .having
            .as_ref()
            .is_none_or(|h| eval_predicate(h, &row, &ctx.out_columns))
        {
            out_rows.push(row);
        }
    }
    Ok(QueryResult::Rows {
        columns: ctx.out_columns.clone(),
        rows: out_rows,
    })
}

fn finalize_single_key_multi_groups(
    ordered_keys: Vec<Value>,
    accs: Vec<TypedAcc>,
    ctx: &StreamCtx<'_>,
) -> Result<QueryResult, QueryError> {
    let stride = ctx.agg_plans.len();
    let mut out_rows = Vec::with_capacity(ordered_keys.len());
    let mut cancel = CancelCheck::new();
    let mut acc_iter = accs.into_iter();
    for kv in ordered_keys {
        cancel.tick()?;
        let mut row = Vec::with_capacity(1 + stride);
        row.push(kv);
        for plan in &ctx.agg_plans {
            let acc = acc_iter.next().expect("accumulator slot per group");
            row.push(finalize_acc(plan, acc)?);
        }
        if ctx
            .having
            .as_ref()
            .is_none_or(|h| eval_predicate(h, &row, &ctx.out_columns))
        {
            out_rows.push(row);
        }
    }
    Ok(QueryResult::Rows {
        columns: ctx.out_columns.clone(),
        rows: out_rows,
    })
}
