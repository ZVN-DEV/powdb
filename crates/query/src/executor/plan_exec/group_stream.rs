//! Streaming single-table grouped and constant-group accumulators.
//!
//! Walks on-disk raw heap slots directly (`try_for_each_on_disk_row`), evaluates
//! any fused filter predicate before decoding, reads only the columns referenced
//! by keys and aggregates, and folds directly into per-group typed accumulators
//! whose memory is charged to `mem_budget` before allocation.

use std::borrow::{Borrow, Cow};
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;

use powdb_storage::error::StorageError;
use powdb_storage::row::{row_is_v2, OverflowStub, ROW_MAGIC, ROW_PREFIX_SIZE};
use powdb_storage::table::OnDiskSlot;
use powdb_storage::types::{fixed_size, is_fixed_size, Schema, TypeId, Value};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::ast::{AggFunc, BinOp, Expr, GroupKey, Literal};
use crate::cancel::CancelCheck;
use crate::executor::compiled::{compile_predicate, CompiledPredicate, FastLayout};
use crate::executor::eval::{contains_subquery, eval_expr, eval_predicate, int_f64_cmp};
use crate::executor::mem_budget;
use crate::executor::plan_exec::aggregate::{
    agg_overflow_error, hash_insert_growth_bytes, hash_insert_peak_bytes, non_numeric_agg_error,
    reserve_group_slots, resolve_direct_group_expr, result_row_bytes, value_heap_bytes,
    CompensatedSum, GenericAcc,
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

    #[inline(always)]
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
    #[inline(always)]
    fn borrow(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for CompactBytes {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for CompactBytes {}

impl Hash for CompactBytes {
    #[inline(always)]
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

    #[inline(always)]
    fn is_null(&self, body: &[u8], col: usize) -> bool {
        (body[self.null_byte[col]] & self.null_mask[col]) != 0
    }

    #[inline(always)]
    fn read_i64(&self, body: &[u8], ovf: usize, col: usize) -> i64 {
        let off = self.v1_fixed_off[col] + ovf;
        i64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte int slice"))
    }

    #[inline(always)]
    fn read_f64(&self, body: &[u8], ovf: usize, col: usize) -> f64 {
        let off = self.v1_fixed_off[col] + ovf;
        f64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte float slice"))
    }

    #[inline(always)]
    fn read_bool(&self, body: &[u8], ovf: usize, col: usize) -> bool {
        body[self.v1_fixed_off[col] + ovf] != 0
    }

    #[inline(always)]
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

/// Baked var-column offsets for zero-Vec-indirection reads in tight hot loops.
#[derive(Clone, Copy)]
struct VarColSpec {
    null_byte: usize,
    null_mask: u8,
    vi: usize,
    v1_off_pos: usize,
    v1_var_data_start: usize,
    bitmap_size: usize,
}

impl VarColSpec {
    fn new(layout: &RawLayout, col: usize) -> Self {
        let vi = layout.var_idx[col].expect("var column");
        Self {
            null_byte: layout.null_byte[col],
            null_mask: layout.null_mask[col],
            vi,
            v1_off_pos: layout.v1_offset_table_start + vi * 2,
            v1_var_data_start: layout.v1_var_data_start,
            bitmap_size: layout.bitmap_size,
        }
    }

    #[inline(always)]
    fn is_null(&self, body: &[u8]) -> bool {
        (body[self.null_byte] & self.null_mask) != 0
    }

    #[inline(always)]
    fn read_inline<'a>(&self, body: &'a [u8]) -> &'a [u8] {
        let off_pos = self.v1_off_pos;
        let start = u16::from_le_bytes([body[off_pos], body[off_pos + 1]]) as usize;
        let end = u16::from_le_bytes([body[off_pos + 2], body[off_pos + 3]]) as usize;
        &body[self.v1_var_data_start + start..self.v1_var_data_start + end]
    }

    #[inline]
    fn read_maybe_overflow<'a, const HAS_OVERFLOW: bool>(
        &self,
        slot: &OnDiskSlot<'a>,
        body: &'a [u8],
        is_v2: bool,
        ovf: usize,
        memory_limit: usize,
    ) -> Result<Cow<'a, [u8]>, QueryError> {
        if !HAS_OVERFLOW || !is_v2 {
            return Ok(Cow::Borrowed(self.read_inline(body)));
        }
        let off_pos = self.v1_off_pos + ovf;
        let start = u16::from_le_bytes([body[off_pos], body[off_pos + 1]]) as usize;
        let end = u16::from_le_bytes([body[off_pos + 2], body[off_pos + 3]]) as usize;
        let var_data_start = self.v1_var_data_start + ovf;
        let raw = &body[var_data_start + start..var_data_start + end];
        let ovf_byte = body[2 + self.bitmap_size + (self.vi >> 3)];
        if (ovf_byte >> (self.vi & 7)) & 1 != 0 {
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
        Ok(Cow::Borrowed(raw))
    }
}

#[inline(always)]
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

/// Compact pre-baked descriptor for an infallible fixed-width aggregate.
/// Avoids all `RawLayout` `Vec` lookups, `Result` plumbing, and cold match arms
/// inside tight grouped/constant multi-aggregate scan loops.
#[derive(Clone, Copy)]
struct FixedAggPlan {
    kind: FixedAggKind,
    null_byte: u16,
    null_mask: u8,
    v1_off: u16,
}

#[derive(Clone, Copy)]
enum FixedAggKind {
    CountAll,
    CountCol,
    SumInt,
    AvgInt,
    SumFloat,
    AvgFloat,
    MinInt { is_datetime: bool },
    MaxInt { is_datetime: bool },
    MinFloat,
    MaxFloat,
    MinBool,
    MaxBool,
}

/// Infallible `Copy` accumulator paired 1:1 with [`FixedAggPlan`].
#[derive(Clone, Copy)]
enum FixedAcc {
    Count(i64),
    SumInt { sum: i128, seen: bool },
    AvgInt { sum: i128, count: u64 },
    SumFloat { sum: CompensatedSum, seen: bool },
    AvgFloat { sum: CompensatedSum, count: u64 },
    ExtInt(Option<i64>),
    ExtFloat(Option<f64>),
    ExtBool(Option<bool>),
}

impl FixedAggPlan {
    fn try_from_agg_plan(plan: &AggPlan, layout: &RawLayout) -> Option<Self> {
        let make = |kind: FixedAggKind, col: usize| -> Option<Self> {
            let null_byte = u16::try_from(layout.null_byte[col]).ok()?;
            let v1_off = u16::try_from(layout.v1_fixed_off[col]).ok()?;
            Some(Self {
                kind,
                null_byte,
                null_mask: layout.null_mask[col],
                v1_off,
            })
        };
        match *plan {
            AggPlan::CountAll => Some(Self {
                kind: FixedAggKind::CountAll,
                null_byte: 0,
                null_mask: 0,
                v1_off: 0,
            }),
            AggPlan::CountCol { col } => Some(Self {
                kind: FixedAggKind::CountCol,
                null_byte: u16::try_from(layout.null_byte[col]).ok()?,
                null_mask: layout.null_mask[col],
                v1_off: 0,
            }),
            AggPlan::SumInt { col } => make(FixedAggKind::SumInt, col),
            AggPlan::AvgInt { col } => make(FixedAggKind::AvgInt, col),
            AggPlan::SumFloat { col } => make(FixedAggKind::SumFloat, col),
            AggPlan::AvgFloat { col } => make(FixedAggKind::AvgFloat, col),
            AggPlan::MinInt { col } => make(FixedAggKind::MinInt { is_datetime: false }, col),
            AggPlan::MaxInt { col } => make(FixedAggKind::MaxInt { is_datetime: false }, col),
            AggPlan::MinDateTime { col } => make(FixedAggKind::MinInt { is_datetime: true }, col),
            AggPlan::MaxDateTime { col } => make(FixedAggKind::MaxInt { is_datetime: true }, col),
            AggPlan::MinFloat { col } => make(FixedAggKind::MinFloat, col),
            AggPlan::MaxFloat { col } => make(FixedAggKind::MaxFloat, col),
            AggPlan::MinBool { col } => make(FixedAggKind::MinBool, col),
            AggPlan::MaxBool { col } => make(FixedAggKind::MaxBool, col),
            _ => None,
        }
    }

    #[inline(always)]
    fn new_acc(&self) -> FixedAcc {
        match self.kind {
            FixedAggKind::CountAll | FixedAggKind::CountCol => FixedAcc::Count(0),
            FixedAggKind::SumInt => FixedAcc::SumInt {
                sum: 0,
                seen: false,
            },
            FixedAggKind::AvgInt => FixedAcc::AvgInt { sum: 0, count: 0 },
            FixedAggKind::SumFloat => FixedAcc::SumFloat {
                sum: CompensatedSum::default(),
                seen: false,
            },
            FixedAggKind::AvgFloat => FixedAcc::AvgFloat {
                sum: CompensatedSum::default(),
                count: 0,
            },
            FixedAggKind::MinInt { .. } | FixedAggKind::MaxInt { .. } => FixedAcc::ExtInt(None),
            FixedAggKind::MinFloat | FixedAggKind::MaxFloat => FixedAcc::ExtFloat(None),
            FixedAggKind::MinBool | FixedAggKind::MaxBool => FixedAcc::ExtBool(None),
        }
    }

    fn finalize(&self, acc: FixedAcc) -> Result<Value, QueryError> {
        Ok(match (self.kind, acc) {
            (FixedAggKind::CountAll | FixedAggKind::CountCol, FixedAcc::Count(c)) => Value::Int(c),
            (FixedAggKind::SumInt, FixedAcc::SumInt { sum, seen }) => {
                if !seen {
                    Value::Empty
                } else {
                    Value::Int(i64::try_from(sum).map_err(|_| agg_overflow_error("sum"))?)
                }
            }
            (FixedAggKind::AvgInt, FixedAcc::AvgInt { sum, count }) => {
                if count == 0 {
                    Value::Empty
                } else {
                    Value::Float((sum as f64) / (count as f64))
                }
            }
            (FixedAggKind::SumFloat, FixedAcc::SumFloat { sum, seen }) => {
                if !seen {
                    Value::Empty
                } else {
                    Value::Float(sum.total() + 0.0)
                }
            }
            (FixedAggKind::AvgFloat, FixedAcc::AvgFloat { sum, count }) => {
                if count == 0 {
                    Value::Empty
                } else {
                    Value::Float((sum.total() + 0.0) / (count as f64))
                }
            }
            (
                FixedAggKind::MinInt { is_datetime } | FixedAggKind::MaxInt { is_datetime },
                FixedAcc::ExtInt(v),
            ) => match v {
                None => Value::Empty,
                Some(x) if is_datetime => Value::DateTime(x),
                Some(x) => Value::Int(x),
            },
            (FixedAggKind::MinFloat | FixedAggKind::MaxFloat, FixedAcc::ExtFloat(v)) => {
                v.map(Value::Float).unwrap_or(Value::Empty)
            }
            (FixedAggKind::MinBool | FixedAggKind::MaxBool, FixedAcc::ExtBool(v)) => {
                v.map(Value::Bool).unwrap_or(Value::Empty)
            }
            _ => unreachable!("FixedAggPlan and FixedAcc always match"),
        })
    }
}

/// Tight, infallible fixed-width multi-aggregate updater. No `RawLayout` Vec
/// indirections, no `Result` error branches, and `i128` accumulation cannot
/// overflow within `< 2^64` rows (final `i64` conversion checks overflow once).
#[inline(always)]
fn update_fixed_accs<const HAS_OVERFLOW: bool>(
    plans: &[FixedAggPlan],
    accs: &mut [FixedAcc],
    body: &[u8],
    ovf: usize,
) {
    let shift = if HAS_OVERFLOW { ovf } else { 0 };
    for (plan, acc) in plans.iter().zip(accs.iter_mut()) {
        match (plan.kind, acc) {
            (FixedAggKind::CountAll, FixedAcc::Count(c)) => {
                *c += 1;
            }
            (FixedAggKind::CountCol, FixedAcc::Count(c)) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    *c += 1;
                }
            }
            (FixedAggKind::SumInt, FixedAcc::SumInt { sum, seen }) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let off = plan.v1_off as usize + shift;
                    let v = i64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte int"));
                    *sum += i128::from(v);
                    *seen = true;
                }
            }
            (FixedAggKind::AvgInt, FixedAcc::AvgInt { sum, count }) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let off = plan.v1_off as usize + shift;
                    let v = i64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte int"));
                    *sum += i128::from(v);
                    *count += 1;
                }
            }
            (FixedAggKind::SumFloat, FixedAcc::SumFloat { sum, seen }) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let off = plan.v1_off as usize + shift;
                    let v =
                        f64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte float"));
                    sum.add(v);
                    *seen = true;
                }
            }
            (FixedAggKind::AvgFloat, FixedAcc::AvgFloat { sum, count }) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let off = plan.v1_off as usize + shift;
                    let v =
                        f64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte float"));
                    sum.add(v);
                    *count += 1;
                }
            }
            (FixedAggKind::MinInt { .. }, FixedAcc::ExtInt(cur)) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let off = plan.v1_off as usize + shift;
                    let v = i64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte int"));
                    if cur.is_none_or(|c| v < c) {
                        *cur = Some(v);
                    }
                }
            }
            (FixedAggKind::MaxInt { .. }, FixedAcc::ExtInt(cur)) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let off = plan.v1_off as usize + shift;
                    let v = i64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte int"));
                    if cur.is_none_or(|c| v > c) {
                        *cur = Some(v);
                    }
                }
            }
            (FixedAggKind::MinFloat, FixedAcc::ExtFloat(cur)) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let off = plan.v1_off as usize + shift;
                    let v =
                        f64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte float"));
                    if cur.is_none_or(|c| v.total_cmp(&c).is_lt()) {
                        *cur = Some(v);
                    }
                }
            }
            (FixedAggKind::MaxFloat, FixedAcc::ExtFloat(cur)) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let off = plan.v1_off as usize + shift;
                    let v =
                        f64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte float"));
                    if cur.is_none_or(|c| v.total_cmp(&c).is_gt()) {
                        *cur = Some(v);
                    }
                }
            }
            (FixedAggKind::MinBool, FixedAcc::ExtBool(cur)) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let v = body[plan.v1_off as usize + shift] != 0;
                    if cur.is_none_or(|c| !v && c) {
                        *cur = Some(v);
                    }
                }
            }
            (FixedAggKind::MaxBool, FixedAcc::ExtBool(cur)) => {
                if (body[plan.null_byte as usize] & plan.null_mask) == 0 {
                    let v = body[plan.v1_off as usize + shift] != 0;
                    if cur.is_none_or(|c| v && !c) {
                        *cur = Some(v);
                    }
                }
            }
            _ => unreachable!("FixedAggPlan and FixedAcc always match"),
        }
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

/// Heap one group's `TypedAcc`s allocate up front: the boxed accumulator of
/// each expression aggregate. (Distinct sets and min/max buffers charge their
/// own growth as values arrive.)
fn typed_acc_heap_bytes(plans: &[AggPlan]) -> usize {
    plans
        .iter()
        .filter(|plan| matches!(plan, AggPlan::ExprAgg { .. }))
        .count()
        .saturating_mul(std::mem::size_of::<GenericAcc>())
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
                    mem_budget::charge(
                        hash_insert_peak_bytes::<i64>(set.len(), set.capacity()),
                        memory_limit,
                    )?;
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
                    mem_budget::charge(
                        hash_insert_peak_bytes::<u64>(set.len(), set.capacity()),
                        memory_limit,
                    )?;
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
                    mem_budget::charge(
                        hash_insert_peak_bytes::<[u8; 16]>(set.len(), set.capacity()),
                        memory_limit,
                    )?;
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
                    let norm = normalize_utf8_bytes(&raw);
                    if !set.contains(norm.as_ref()) {
                        let bytes =
                            hash_insert_peak_bytes::<CompactBytes>(set.len(), set.capacity())
                                .saturating_add(CompactBytes::estimated_heap_bytes_for(norm.len()));
                        mem_budget::charge(bytes, memory_limit)?;
                        set.insert(CompactBytes::from_slice(&norm));
                    }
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
                    let bytes = hash_insert_peak_bytes::<CompactBytes>(set.len(), set.capacity())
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

/// Zero-vtable inline filter for single-column fixed-width predicates.
/// Operates directly on the already-parsed `(body, ovf)` so v0, v1, and v2 rows
/// all take the exact same fast path without re-parsing `PROW` or calling a
/// boxed closure.
#[derive(Clone, Copy)]
enum InlineFilter {
    IntCmp {
        null_byte: usize,
        null_mask: u8,
        v1_off: usize,
        op: CmpOp,
        lit: i64,
    },
    /// Fast IEEE float compare for finite non-zero literals (identical to
    /// `is_nan` + `total_cmp` across all 2^64 bit patterns because `-0.0` vs
    /// `+0.0` cannot match a non-zero literal and IEEE `NaN <op> lit` is false
    /// except `!=` which is true).
    FloatCmpFast {
        null_byte: usize,
        null_mask: u8,
        v1_off: usize,
        op: CmpOp,
        lit: f64,
    },
    /// Exact `is_nan` + `total_cmp` fallback for `0.0` / `-0.0` / `NaN` literals.
    FloatCmpTotal {
        null_byte: usize,
        null_mask: u8,
        v1_off: usize,
        op: CmpOp,
        lit: f64,
    },
}

#[derive(Clone, Copy)]
enum CmpOp {
    Eq,
    Neq,
    Lt,
    Gt,
    Lte,
    Gte,
}

impl CmpOp {
    fn from_binop(op: BinOp) -> Option<Self> {
        match op {
            BinOp::Eq => Some(CmpOp::Eq),
            BinOp::Neq => Some(CmpOp::Neq),
            BinOp::Lt => Some(CmpOp::Lt),
            BinOp::Gt => Some(CmpOp::Gt),
            BinOp::Lte => Some(CmpOp::Lte),
            BinOp::Gte => Some(CmpOp::Gte),
            _ => None,
        }
    }

    fn flip(self) -> Self {
        match self {
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Lte => CmpOp::Gte,
            CmpOp::Gte => CmpOp::Lte,
            other => other,
        }
    }
}

impl InlineFilter {
    #[inline(always)]
    fn matches<const HAS_OVERFLOW: bool>(&self, body: &[u8], ovf: usize) -> bool {
        let shift = if HAS_OVERFLOW { ovf } else { 0 };
        match *self {
            InlineFilter::IntCmp {
                null_byte,
                null_mask,
                v1_off,
                op,
                lit,
            } => {
                let off = v1_off + shift;
                if body.len() < off + 8 || (body[null_byte] & null_mask) != 0 {
                    return false;
                }
                let v = i64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte int"));
                match op {
                    CmpOp::Eq => v == lit,
                    CmpOp::Neq => v != lit,
                    CmpOp::Lt => v < lit,
                    CmpOp::Gt => v > lit,
                    CmpOp::Lte => v <= lit,
                    CmpOp::Gte => v >= lit,
                }
            }
            InlineFilter::FloatCmpFast {
                null_byte,
                null_mask,
                v1_off,
                op,
                lit,
            } => {
                let off = v1_off + shift;
                if body.len() < off + 8 || (body[null_byte] & null_mask) != 0 {
                    return false;
                }
                let v = f64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte float"));
                match op {
                    CmpOp::Eq => v == lit,
                    CmpOp::Neq => v != lit,
                    CmpOp::Lt => v < lit,
                    CmpOp::Gt => v > lit,
                    CmpOp::Lte => v <= lit,
                    CmpOp::Gte => v >= lit,
                }
            }
            InlineFilter::FloatCmpTotal {
                null_byte,
                null_mask,
                v1_off,
                op,
                lit,
            } => {
                let off = v1_off + shift;
                if body.len() < off + 8 || (body[null_byte] & null_mask) != 0 {
                    return false;
                }
                let v = f64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte float"));
                if v.is_nan() || lit.is_nan() {
                    return matches!(op, CmpOp::Neq);
                }
                let ord = v.total_cmp(&lit);
                match op {
                    CmpOp::Eq => ord.is_eq(),
                    CmpOp::Neq => !ord.is_eq(),
                    CmpOp::Lt => ord.is_lt(),
                    CmpOp::Gt => ord.is_gt(),
                    CmpOp::Lte => !ord.is_gt(),
                    CmpOp::Gte => !ord.is_lt(),
                }
            }
        }
    }
}

fn try_build_inline_filter(
    expr: &Expr,
    columns: &[String],
    layout: &RawLayout,
    schema: &Schema,
) -> Option<InlineFilter> {
    let Expr::BinaryOp(left, op, right) = expr else {
        return None;
    };
    let cmp_op = CmpOp::from_binop(*op)?;

    let (name, lit_expr, cmp_op) = match (left.as_ref(), right.as_ref()) {
        (Expr::Field(name), lit @ Expr::Literal(_)) => (name, lit, cmp_op),
        (lit @ Expr::Literal(_), Expr::Field(name)) => (name, lit, cmp_op.flip()),
        _ => return None,
    };

    let col = columns.iter().position(|c| c == name)?;
    let null_byte = layout.null_byte[col];
    let null_mask = layout.null_mask[col];
    let v1_off = layout.v1_fixed_off[col];

    match (schema.columns[col].type_id, lit_expr) {
        (TypeId::Int | TypeId::DateTime, Expr::Literal(Literal::Int(lit))) => {
            Some(InlineFilter::IntCmp {
                null_byte,
                null_mask,
                v1_off,
                op: cmp_op,
                lit: *lit,
            })
        }
        (TypeId::Float, Expr::Literal(Literal::Float(lit))) => {
            let lit = *lit;
            if !lit.is_nan() && lit != 0.0 {
                Some(InlineFilter::FloatCmpFast {
                    null_byte,
                    null_mask,
                    v1_off,
                    op: cmp_op,
                    lit,
                })
            } else {
                Some(InlineFilter::FloatCmpTotal {
                    null_byte,
                    null_mask,
                    v1_off,
                    op: cmp_op,
                    lit,
                })
            }
        }
        (TypeId::Float, Expr::Literal(Literal::Int(v))) => {
            let w = *v as f64;
            if *v != 0 && int_f64_cmp(*v, w) == Ordering::Equal {
                Some(InlineFilter::FloatCmpFast {
                    null_byte,
                    null_mask,
                    v1_off,
                    op: cmp_op,
                    lit: w,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Only pure, deterministic, fault-free literals qualify for `KeyStrategy::Constant`.
/// Compound constant expressions (such as `1 / 0` or `now()`) fall through to
/// `KeyStrategy::MultiOrExpr` so empty/filtered-out inputs never trigger lazy
/// faults and non-deterministic functions evaluate per surviving row just like
/// the generic executor.
fn expr_is_constant(expr: &Expr) -> bool {
    matches!(expr, Expr::Literal(_) | Expr::ValueLit(_) | Expr::Null)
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
    /// Inline fixed-width comparison with zero indirect call overhead.
    Inline(InlineFilter),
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
            StreamFilter::Inline(f) => Ok(f.matches::<HAS_OVERFLOW>(body, ovf)),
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

    fn needs_scratch(&self) -> bool {
        matches!(
            self,
            StreamFilter::CompiledWithV2Fallback { .. } | StreamFilter::Selective { .. }
        )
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
    fixed_plans: Option<Vec<FixedAggPlan>>,
    having: &'a Option<Expr>,
    filter: StreamFilter<'a>,
    scratch_cols: Vec<usize>,
    memory_limit: usize,
}

/// Strategy for grouping keys during streaming execution.
enum KeyStrategy {
    Constant,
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

/// Run a streaming on-disk scan with the filter check monomorphized outside the
/// hot loop so unfiltered scans pay zero filter overhead and inline int/float
/// filters execute with zero indirect calls.
fn scan_filtered_rows<const HAS_OVERFLOW: bool>(
    engine: &Engine,
    ctx: &StreamCtx<'_>,
    mut on_row: impl FnMut(&OnDiskSlot<'_>, &[u8], bool, usize) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    let poll_cancel = crate::cancel::has_active_install();
    let mut cancel = CancelCheck::new();
    let mut error: Option<QueryError> = None;
    let ovf_bitmap_size = ctx.layout.ovf_bitmap_size;

    match &ctx.filter {
        StreamFilter::None => {
            engine
                .catalog
                .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                    #[cfg(feature = "testing")]
                    crate::executor::work_stats::record_seq_row();
                    if poll_cancel {
                        if let Err(err) = cancel.tick() {
                            error = Some(err);
                            return ControlFlow::Break(());
                        }
                    }
                    let (body, is_v2, ovf) =
                        split_row_body::<HAS_OVERFLOW>(slot.bytes(), ovf_bitmap_size);
                    if let Err(err) = on_row(&slot, body, is_v2, ovf) {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                })
                .map_err(QueryError::from_storage_io)?;
        }
        StreamFilter::Inline(inline) => {
            let filter = *inline;
            engine
                .catalog
                .try_for_each_on_disk_row(ctx.table, |_rid, slot| {
                    #[cfg(feature = "testing")]
                    crate::executor::work_stats::record_seq_row();
                    if poll_cancel {
                        if let Err(err) = cancel.tick() {
                            error = Some(err);
                            return ControlFlow::Break(());
                        }
                    }
                    let (body, is_v2, ovf) =
                        split_row_body::<HAS_OVERFLOW>(slot.bytes(), ovf_bitmap_size);
                    if !filter.matches::<HAS_OVERFLOW>(body, ovf) {
                        return ControlFlow::Continue(());
                    }
                    if let Err(err) = on_row(&slot, body, is_v2, ovf) {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                })
                .map_err(QueryError::from_storage_io)?;
        }
        StreamFilter::Compiled(pred) => {
            engine
                .catalog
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
                    if !pred(data) {
                        return ControlFlow::Continue(());
                    }
                    let (body, is_v2, ovf) = split_row_body::<HAS_OVERFLOW>(data, ovf_bitmap_size);
                    if let Err(err) = on_row(&slot, body, is_v2, ovf) {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                })
                .map_err(QueryError::from_storage_io)?;
        }
        StreamFilter::CompiledWithV2Fallback { .. } | StreamFilter::Selective { .. } => {
            let mut pred_scratch =
                make_scratch_if(ctx.filter.needs_scratch(), ctx.schema.columns.len());
            engine
                .catalog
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
                    let (body, is_v2, ovf) = split_row_body::<HAS_OVERFLOW>(data, ovf_bitmap_size);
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
                    if let Err(err) = on_row(&slot, body, is_v2, ovf) {
                        error = Some(err);
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                })
                .map_err(QueryError::from_storage_io)?;
        }
    }

    if let Some(err) = error {
        return Err(err);
    }
    Ok(())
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
            KeyStrategy::Constant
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

        let layout = RawLayout::new(schema);
        let fixed_plans: Option<Vec<FixedAggPlan>> = agg_plans
            .iter()
            .map(|p| FixedAggPlan::try_from_agg_plan(p, &layout))
            .collect();

        let has_overflow = self.catalog.table_has_overflow(table);
        let filter = match predicate {
            None => StreamFilter::None,
            Some(pred) => {
                if alias.is_none()
                    && !self.generic_path_forced("aggregate:stream-group-by:predicate")
                {
                    if let Some(inline) = try_build_inline_filter(pred, &columns, &layout, schema) {
                        StreamFilter::Inline(inline)
                    } else {
                        let fast = FastLayout::new(schema);
                        match compile_predicate(pred, &columns, &fast, schema) {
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
                } else {
                    let mut cols = Vec::new();
                    collect_expr_col_indices(pred, &columns, &mut cols);
                    cols.sort_unstable();
                    cols.dedup();
                    StreamFilter::Selective { expr: pred, cols }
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
            layout,
            columns,
            out_columns,
            keys,
            aggregates,
            agg_plans,
            fixed_plans,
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
            KeyStrategy::Constant => {
                if let Some(fixed_plans) = ctx.fixed_plans.as_deref() {
                    return self.stream_constant_fixed::<HAS_OVERFLOW>(&ctx, fixed_plans);
                }
                if ctx.agg_plans.len() == 1 {
                    match ctx.agg_plans[0] {
                        AggPlan::MaxStr { col } => {
                            return self
                                .stream_constant_extreme_str::<HAS_OVERFLOW>(&ctx, col, false);
                        }
                        AggPlan::MinStr { col } => {
                            return self
                                .stream_constant_extreme_str::<HAS_OVERFLOW>(&ctx, col, true);
                        }
                        _ => {}
                    }
                }
                self.stream_constant_group::<HAS_OVERFLOW>(&ctx)
            }
            KeyStrategy::SingleInt { col, is_datetime } => {
                if count_all_only {
                    self.stream_single_int_count_only::<HAS_OVERFLOW>(&ctx, col, is_datetime)
                } else if let Some(fixed_plans) = ctx.fixed_plans.as_deref() {
                    self.stream_single_int_fixed::<HAS_OVERFLOW>(
                        &ctx,
                        col,
                        is_datetime,
                        fixed_plans,
                    )
                } else {
                    self.stream_single_int_multi::<HAS_OVERFLOW>(&ctx, col, is_datetime)
                }
            }
            KeyStrategy::SingleBytes { col, kind } => {
                if count_all_only {
                    self.stream_single_bytes_count_only::<HAS_OVERFLOW>(&ctx, col, kind)
                } else if let Some(fixed_plans) = ctx.fixed_plans.as_deref() {
                    self.stream_single_bytes_fixed::<HAS_OVERFLOW>(&ctx, col, kind, fixed_plans)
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

    /// Constant-key fixed-width multi-aggregate fast loop (e.g. `group 1` with
    /// count/sum/avg/min/max over fixed columns).
    fn stream_constant_fixed<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        fixed_plans: &[FixedAggPlan],
    ) -> Result<QueryResult, QueryError> {
        let mut accs: Vec<FixedAcc> = fixed_plans.iter().map(FixedAggPlan::new_acc).collect();
        let mut seen = false;

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |_slot, body, _is_v2, ovf| {
            seen = true;
            update_fixed_accs::<HAS_OVERFLOW>(fixed_plans, &mut accs, body, ovf);
            Ok(())
        })?;

        let mut rows = Vec::new();
        if seen {
            let mut row = Vec::with_capacity(ctx.keys.len() + fixed_plans.len());
            for key in ctx.keys {
                row.push(eval_expr(&key.expr, &[], &[]));
            }
            for (plan, acc) in fixed_plans.iter().zip(accs) {
                row.push(plan.finalize(acc)?);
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

    /// Single-aggregate `min(.str)` / `max(.str)` constant-group fast loop.
    /// Uses a 1-byte ASCII fast-reject check so >90% of rows skip UTF-8
    /// validation and full byte comparisons entirely.
    fn stream_constant_extreme_str<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        col: usize,
        is_min: bool,
    ) -> Result<QueryResult, QueryError> {
        let spec = VarColSpec::new(&ctx.layout, col);
        let mut best: Option<Vec<u8>> = None;
        let mut seen = false;

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
            seen = true;
            if spec.is_null(body) {
                return Ok(());
            }
            let raw =
                spec.read_maybe_overflow::<HAS_OVERFLOW>(slot, body, is_v2, ovf, ctx.memory_limit)?;
            let slice = raw.as_ref();
            if let Some(cur) = best.as_deref() {
                // Fast ASCII leading-byte reject: an ASCII byte (< 0x80) never
                // turns into U+FFFD (0xEF) under lossy UTF-8 decoding, so if
                // byte 0 already loses we skip scanning the rest of the string.
                if let (Some(&b0), Some(&c0)) = (slice.first(), cur.first()) {
                    if !is_min && b0 < 0x80 && b0 < c0 {
                        return Ok(());
                    }
                    if is_min && c0 < 0x80 && b0 > c0 {
                        return Ok(());
                    }
                }
            }
            let norm = normalize_utf8_bytes(slice);
            update_ext_bytes(&mut best, &norm, is_min, false, ctx.memory_limit)
        })?;

        let mut rows = Vec::new();
        if seen {
            let mut row = Vec::with_capacity(ctx.keys.len() + 1);
            for key in ctx.keys {
                row.push(eval_expr(&key.expr, &[], &[]));
            }
            let val = match best {
                None => Value::Empty,
                Some(bytes) => {
                    let s = match String::from_utf8(bytes) {
                        Ok(s) => s,
                        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
                    };
                    Value::Str(s)
                }
            };
            row.push(val);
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

    /// General constant-key or zero-key group (mixed fixed/var/distinct/expr
    /// aggregates).
    fn stream_constant_group<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
    ) -> Result<QueryResult, QueryError> {
        let mut accs: Vec<TypedAcc> = ctx.agg_plans.iter().map(AggPlan::new_acc).collect();
        let mut seen = false;
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
            seen = true;
            update_group_accs::<HAS_OVERFLOW>(
                ctx,
                &mut accs,
                slot,
                body,
                is_v2,
                ovf,
                &mut expr_scratch,
            )
        })?;

        let mut rows = Vec::new();
        if seen {
            let mut row = Vec::with_capacity(ctx.keys.len() + ctx.agg_plans.len());
            for key in ctx.keys {
                row.push(eval_expr(&key.expr, &[], &[]));
            }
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
    fn stream_single_int_count_only<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
        is_datetime: bool,
    ) -> Result<QueryResult, QueryError> {
        let mut map: FxHashMap<i64, (u32, i64)> = FxHashMap::default();
        let mut null_group: Option<(u32, i64)> = None;
        let mut next_order: u32 = 0;
        let key_null_byte = ctx.layout.null_byte[key_col];
        let key_null_mask = ctx.layout.null_mask[key_col];
        let key_v1_off = ctx.layout.v1_fixed_off[key_col];
        // Per group: its result row and its slot in the first-seen order buffer.
        let group_bytes = result_row_bytes(1 + ctx.agg_plans.len())
            .saturating_add(std::mem::size_of::<(Value, i64)>());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |_slot, body, _is_v2, ovf| {
            if (body[key_null_byte] & key_null_mask) != 0 {
                match &mut null_group {
                    Some(entry) => entry.1 += 1,
                    None => {
                        mem_budget::charge(group_bytes, ctx.memory_limit)?;
                        null_group = Some((next_order, 1));
                        next_order += 1;
                    }
                }
            } else {
                let off = key_v1_off + if HAS_OVERFLOW { ovf } else { 0 };
                let key = i64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte int"));
                if let Some(entry) = map.get_mut(&key) {
                    entry.1 += 1;
                } else {
                    let growth =
                        hash_insert_growth_bytes::<(i64, (u32, i64))>(map.len(), map.capacity());
                    mem_budget::charge(group_bytes.saturating_add(growth), ctx.memory_limit)?;
                    map.insert(key, (next_order, 1));
                    next_order += 1;
                }
            }
            Ok(())
        })?;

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

    /// Single `Int`/`DateTime` group key with fixed-width multi-aggregates.
    fn stream_single_int_fixed<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
        is_datetime: bool,
        fixed_plans: &[FixedAggPlan],
    ) -> Result<QueryResult, QueryError> {
        let stride = fixed_plans.len();
        let mut map: FxHashMap<i64, u32> = FxHashMap::default();
        let mut null_group: Option<u32> = None;
        let mut accs: Vec<FixedAcc> = Vec::new();
        let mut next_group: u32 = 0;
        let key_null_byte = ctx.layout.null_byte[key_col];
        let key_null_mask = ctx.layout.null_mask[key_col];
        let key_v1_off = ctx.layout.v1_fixed_off[key_col];
        // Per group: its result row and its slot in the ordered key buffer.
        let group_bytes = result_row_bytes(1 + stride).saturating_add(std::mem::size_of::<Value>());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |_slot, body, _is_v2, ovf| {
            let gid = if (body[key_null_byte] & key_null_mask) != 0 {
                match null_group {
                    Some(g) => g,
                    None => {
                        mem_budget::charge(group_bytes, ctx.memory_limit)?;
                        reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                        let g = next_group;
                        next_group += 1;
                        null_group = Some(g);
                        accs.extend(fixed_plans.iter().map(FixedAggPlan::new_acc));
                        g
                    }
                }
            } else {
                let off = key_v1_off + if HAS_OVERFLOW { ovf } else { 0 };
                let key = i64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte int"));
                if let Some(&g) = map.get(&key) {
                    g
                } else {
                    let growth = hash_insert_growth_bytes::<(i64, u32)>(map.len(), map.capacity());
                    mem_budget::charge(group_bytes.saturating_add(growth), ctx.memory_limit)?;
                    reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                    let g = next_group;
                    next_group += 1;
                    map.insert(key, g);
                    accs.extend(fixed_plans.iter().map(FixedAggPlan::new_acc));
                    g
                }
            };
            let base = gid as usize * stride;
            update_fixed_accs::<HAS_OVERFLOW>(
                fixed_plans,
                &mut accs[base..base + stride],
                body,
                ovf,
            );
            Ok(())
        })?;

        let mut ordered_keys: Vec<Value> = vec![Value::Empty; next_group as usize];
        for (k, g) in map {
            ordered_keys[g as usize] = if is_datetime {
                Value::DateTime(k)
            } else {
                Value::Int(k)
            };
        }
        finalize_single_key_fixed_groups(ordered_keys, accs, fixed_plans, ctx)
    }

    /// Single `Str`/`Bytes`/`Json` group key with only `count(*)` (or 0)
    /// aggregates. Probes directly by raw `&[u8]` without UTF-8 validation on
    /// cache hits; normalizes UTF-8 only on cache misses.
    fn stream_single_bytes_count_only<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
        kind: BytesKeyKind,
    ) -> Result<QueryResult, QueryError> {
        let key_spec = VarColSpec::new(&ctx.layout, key_col);
        let mut map: FxHashMap<CompactBytes, (u32, i64)> = FxHashMap::default();
        let mut null_group: Option<(u32, i64)> = None;
        let mut next_order: u32 = 0;
        // Per group: its result row and its slot in the first-seen order buffer.
        let base_entry_bytes = result_row_bytes(1 + ctx.agg_plans.len())
            .saturating_add(std::mem::size_of::<(Value, i64)>());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
            if key_spec.is_null(body) {
                match &mut null_group {
                    Some(entry) => entry.1 += 1,
                    None => {
                        mem_budget::charge(base_entry_bytes, ctx.memory_limit)?;
                        null_group = Some((next_order, 1));
                        next_order += 1;
                    }
                }
            } else {
                let raw = key_spec.read_maybe_overflow::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.memory_limit,
                )?;
                let raw_slice = raw.as_ref();
                if let Some(entry) = map.get_mut(raw_slice) {
                    entry.1 += 1;
                } else {
                    let key_bytes = match kind {
                        BytesKeyKind::Str => normalize_utf8_bytes(raw_slice),
                        BytesKeyKind::Bytes | BytesKeyKind::Json => Cow::Borrowed(raw_slice),
                    };
                    if matches!(key_bytes, Cow::Owned(_)) {
                        if let Some(entry) = map.get_mut(key_bytes.as_ref()) {
                            entry.1 += 1;
                            return Ok(());
                        }
                    }
                    // The key's bytes are stored once: inline in the table and
                    // copied out to the result, or on the heap and moved there.
                    let charge_bytes = base_entry_bytes
                        .saturating_add(key_bytes.len())
                        .saturating_add(hash_insert_growth_bytes::<(CompactBytes, (u32, i64))>(
                            map.len(),
                            map.capacity(),
                        ));
                    mem_budget::charge(charge_bytes, ctx.memory_limit)?;
                    map.insert(CompactBytes::from_slice(&key_bytes), (next_order, 1));
                    next_order += 1;
                }
            }
            Ok(())
        })?;

        finalize_count_only_groups(
            next_order as usize,
            null_group,
            map.into_iter()
                .map(|(k, (order, count))| (order, kind.into_value(k), count)),
            ctx,
        )
    }

    /// Single `Str`/`Bytes`/`Json` group key with fixed-width multi-aggregates.
    /// Zero UTF-8 validation on cache hits and tight infallible fixed-width
    /// accumulation in the inner loop.
    fn stream_single_bytes_fixed<const HAS_OVERFLOW: bool>(
        &self,
        ctx: &StreamCtx<'_>,
        key_col: usize,
        kind: BytesKeyKind,
        fixed_plans: &[FixedAggPlan],
    ) -> Result<QueryResult, QueryError> {
        let key_spec = VarColSpec::new(&ctx.layout, key_col);
        let stride = fixed_plans.len();
        let mut map: FxHashMap<CompactBytes, u32> = FxHashMap::default();
        let mut null_group: Option<u32> = None;
        let mut accs: Vec<FixedAcc> = Vec::new();
        let mut next_group: u32 = 0;
        // Per group: its result row and its slot in the ordered key buffer.
        let base_group_bytes =
            result_row_bytes(1 + stride).saturating_add(std::mem::size_of::<Value>());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
            let gid = if key_spec.is_null(body) {
                match null_group {
                    Some(g) => g,
                    None => {
                        mem_budget::charge(base_group_bytes, ctx.memory_limit)?;
                        reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                        let g = next_group;
                        next_group += 1;
                        null_group = Some(g);
                        accs.extend(fixed_plans.iter().map(FixedAggPlan::new_acc));
                        g
                    }
                }
            } else {
                let raw = key_spec.read_maybe_overflow::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.memory_limit,
                )?;
                let raw_slice = raw.as_ref();
                if let Some(&g) = map.get(raw_slice) {
                    g
                } else {
                    let key_bytes = match kind {
                        BytesKeyKind::Str => normalize_utf8_bytes(raw_slice),
                        BytesKeyKind::Bytes | BytesKeyKind::Json => Cow::Borrowed(raw_slice),
                    };
                    if matches!(key_bytes, Cow::Owned(_)) {
                        if let Some(&g) = map.get(key_bytes.as_ref()) {
                            let base = g as usize * stride;
                            update_fixed_accs::<HAS_OVERFLOW>(
                                fixed_plans,
                                &mut accs[base..base + stride],
                                body,
                                ovf,
                            );
                            return Ok(());
                        }
                    }
                    let charge_bytes = base_group_bytes
                        .saturating_add(key_bytes.len())
                        .saturating_add(hash_insert_growth_bytes::<(CompactBytes, u32)>(
                            map.len(),
                            map.capacity(),
                        ));
                    mem_budget::charge(charge_bytes, ctx.memory_limit)?;
                    reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                    let g = next_group;
                    next_group += 1;
                    map.insert(CompactBytes::from_slice(&key_bytes), g);
                    accs.extend(fixed_plans.iter().map(FixedAggPlan::new_acc));
                    g
                }
            };
            let base = gid as usize * stride;
            update_fixed_accs::<HAS_OVERFLOW>(
                fixed_plans,
                &mut accs[base..base + stride],
                body,
                ovf,
            );
            Ok(())
        })?;

        let mut ordered_keys: Vec<Value> = vec![Value::Empty; next_group as usize];
        for (k, g) in map {
            ordered_keys[g as usize] = kind.into_value(k);
        }
        finalize_single_key_fixed_groups(ordered_keys, accs, fixed_plans, ctx)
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
        let key_null_byte = ctx.layout.null_byte[key_col];
        let key_null_mask = ctx.layout.null_mask[key_col];
        let key_v1_off = ctx.layout.v1_fixed_off[key_col];
        // Per group: its result row and its slot in the first-seen order buffer.
        let group_bytes = result_row_bytes(1 + ctx.agg_plans.len())
            .saturating_add(std::mem::size_of::<(Value, i64)>());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |_slot, body, _is_v2, ovf| {
            if (body[key_null_byte] & key_null_mask) != 0 {
                match &mut null_group {
                    Some(entry) => entry.1 += 1,
                    None => {
                        mem_budget::charge(group_bytes, ctx.memory_limit)?;
                        null_group = Some((next_order, 1));
                        next_order += 1;
                    }
                }
            } else {
                let off = key_v1_off + if HAS_OVERFLOW { ovf } else { 0 };
                let bits = f64::from_le_bytes(body[off..off + 8].try_into().expect("8-byte float"))
                    .to_bits();
                if let Some(entry) = map.get_mut(&bits) {
                    entry.1 += 1;
                } else {
                    let growth =
                        hash_insert_growth_bytes::<(u64, (u32, i64))>(map.len(), map.capacity());
                    mem_budget::charge(group_bytes.saturating_add(growth), ctx.memory_limit)?;
                    map.insert(bits, (next_order, 1));
                    next_order += 1;
                }
            }
            Ok(())
        })?;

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
        // Per group: its result row, its slot in the ordered key buffer and the
        // boxed accumulators of expression aggregates.
        let group_bytes = result_row_bytes(1 + stride)
            .saturating_add(std::mem::size_of::<Value>())
            .saturating_add(typed_acc_heap_bytes(&ctx.agg_plans));
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
            let gid = if ctx.layout.is_null(body, key_col) {
                match null_group {
                    Some(g) => g,
                    None => {
                        mem_budget::charge(group_bytes, ctx.memory_limit)?;
                        reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                        let g = next_group;
                        next_group += 1;
                        null_group = Some(g);
                        accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                        g
                    }
                }
            } else {
                let key = ctx.layout.read_i64(body, ovf, key_col);
                if let Some(&g) = map.get(&key) {
                    g
                } else {
                    let growth = hash_insert_growth_bytes::<(i64, u32)>(map.len(), map.capacity());
                    mem_budget::charge(group_bytes.saturating_add(growth), ctx.memory_limit)?;
                    reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                    let g = next_group;
                    next_group += 1;
                    map.insert(key, g);
                    accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                    g
                }
            };
            update_group_accs::<HAS_OVERFLOW>(
                ctx,
                &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                slot,
                body,
                is_v2,
                ovf,
                &mut expr_scratch,
            )
        })?;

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
        let key_spec = VarColSpec::new(&ctx.layout, key_col);
        let stride = ctx.agg_plans.len();
        let mut map: FxHashMap<CompactBytes, u32> = FxHashMap::default();
        let mut null_group: Option<u32> = None;
        let mut accs: Vec<TypedAcc> = Vec::new();
        let mut next_group: u32 = 0;
        // Per group: its result row, its slot in the ordered key buffer and the
        // boxed accumulators of expression aggregates.
        let base_group_bytes = result_row_bytes(1 + stride)
            .saturating_add(std::mem::size_of::<Value>())
            .saturating_add(typed_acc_heap_bytes(&ctx.agg_plans));
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
            let gid = if key_spec.is_null(body) {
                match null_group {
                    Some(g) => g,
                    None => {
                        mem_budget::charge(base_group_bytes, ctx.memory_limit)?;
                        reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                        let g = next_group;
                        next_group += 1;
                        null_group = Some(g);
                        accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                        g
                    }
                }
            } else {
                let raw = key_spec.read_maybe_overflow::<HAS_OVERFLOW>(
                    slot,
                    body,
                    is_v2,
                    ovf,
                    ctx.memory_limit,
                )?;
                let raw_slice = raw.as_ref();
                if let Some(&g) = map.get(raw_slice) {
                    g
                } else {
                    let key_bytes = match kind {
                        BytesKeyKind::Str => normalize_utf8_bytes(raw_slice),
                        BytesKeyKind::Bytes | BytesKeyKind::Json => Cow::Borrowed(raw_slice),
                    };
                    if matches!(key_bytes, Cow::Owned(_)) {
                        if let Some(&g) = map.get(key_bytes.as_ref()) {
                            return update_group_accs::<HAS_OVERFLOW>(
                                ctx,
                                &mut accs[g as usize * stride..(g as usize + 1) * stride],
                                slot,
                                body,
                                is_v2,
                                ovf,
                                &mut expr_scratch,
                            );
                        }
                    }
                    let charge_bytes = base_group_bytes
                        .saturating_add(key_bytes.len())
                        .saturating_add(hash_insert_growth_bytes::<(CompactBytes, u32)>(
                            map.len(),
                            map.capacity(),
                        ));
                    mem_budget::charge(charge_bytes, ctx.memory_limit)?;
                    reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                    let g = next_group;
                    next_group += 1;
                    map.insert(CompactBytes::from_slice(&key_bytes), g);
                    accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                    g
                }
            };
            update_group_accs::<HAS_OVERFLOW>(
                ctx,
                &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                slot,
                body,
                is_v2,
                ovf,
                &mut expr_scratch,
            )
        })?;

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
        // Per group: its result row, its slot in the ordered key buffer and the
        // boxed accumulators of expression aggregates.
        let group_bytes = result_row_bytes(1 + stride)
            .saturating_add(std::mem::size_of::<Value>())
            .saturating_add(typed_acc_heap_bytes(&ctx.agg_plans));
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
            let gid = if ctx.layout.is_null(body, key_col) {
                match null_group {
                    Some(g) => g,
                    None => {
                        mem_budget::charge(group_bytes, ctx.memory_limit)?;
                        reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                        let g = next_group;
                        next_group += 1;
                        null_group = Some(g);
                        accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                        g
                    }
                }
            } else {
                let bits = ctx.layout.read_f64(body, ovf, key_col).to_bits();
                if let Some(&g) = map.get(&bits) {
                    g
                } else {
                    let growth = hash_insert_growth_bytes::<(u64, u32)>(map.len(), map.capacity());
                    mem_budget::charge(group_bytes.saturating_add(growth), ctx.memory_limit)?;
                    reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                    let g = next_group;
                    next_group += 1;
                    map.insert(bits, g);
                    accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                    g
                }
            };
            update_group_accs::<HAS_OVERFLOW>(
                ctx,
                &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                slot,
                body,
                is_v2,
                ovf,
                &mut expr_scratch,
            )
        })?;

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
        // Per group: its result row and the boxed accumulators of expression
        // aggregates (`ordered_keys` holds at most three keys, preallocated).
        let group_bytes =
            result_row_bytes(1 + stride).saturating_add(typed_acc_heap_bytes(&ctx.agg_plans));
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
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
                    mem_budget::charge(group_bytes, ctx.memory_limit)?;
                    reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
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
            update_group_accs::<HAS_OVERFLOW>(
                ctx,
                &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                slot,
                body,
                is_v2,
                ovf,
                &mut expr_scratch,
            )
        })?;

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
        // Per group: its result row, its slot in the ordered key buffer and the
        // boxed accumulators of expression aggregates.
        let group_bytes = result_row_bytes(1 + stride)
            .saturating_add(std::mem::size_of::<Value>())
            .saturating_add(typed_acc_heap_bytes(&ctx.agg_plans));
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
            let gid = if ctx.layout.is_null(body, key_col) {
                match null_group {
                    Some(g) => g,
                    None => {
                        mem_budget::charge(group_bytes, ctx.memory_limit)?;
                        reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                        let g = next_group;
                        next_group += 1;
                        null_group = Some(g);
                        accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                        g
                    }
                }
            } else {
                let key = ctx.layout.read_uuid(body, ovf, key_col);
                if let Some(&g) = map.get(&key) {
                    g
                } else {
                    let growth =
                        hash_insert_growth_bytes::<([u8; 16], u32)>(map.len(), map.capacity());
                    mem_budget::charge(group_bytes.saturating_add(growth), ctx.memory_limit)?;
                    reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
                    let g = next_group;
                    next_group += 1;
                    map.insert(key, g);
                    accs.extend(ctx.agg_plans.iter().map(AggPlan::new_acc));
                    g
                }
            };
            update_group_accs::<HAS_OVERFLOW>(
                ctx,
                &mut accs[gid as usize * stride..(gid as usize + 1) * stride],
                slot,
                body,
                is_v2,
                ovf,
                &mut expr_scratch,
            )
        })?;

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
        // Per group: its result row, its slot in the ordered key buffer and the
        // boxed accumulators of expression aggregates.
        let base_group_bytes = result_row_bytes(ctx.keys.len() + stride)
            .saturating_add(std::mem::size_of::<Vec<Value>>())
            .saturating_add(typed_acc_heap_bytes(&ctx.agg_plans));
        let mut expr_scratch =
            make_scratch_if(!ctx.scratch_cols.is_empty(), ctx.schema.columns.len());
        let mut key_buf: Vec<Value> = Vec::with_capacity(ctx.keys.len());

        scan_filtered_rows::<HAS_OVERFLOW>(self, ctx, |slot, body, is_v2, ovf| {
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
            key_buf.clear();
            for (key, col_opt) in ctx.keys.iter().zip(key_cols) {
                let v = match col_opt {
                    Some(col) => ctx.layout.decode_value::<HAS_OVERFLOW>(
                        ctx.schema,
                        slot,
                        body,
                        is_v2,
                        ovf,
                        *col,
                        ctx.memory_limit,
                    )?,
                    None => eval_expr(&key.expr, &expr_scratch, &ctx.columns),
                };
                key_buf.push(v);
            }
            let gid = if let Some(&g) = map.get(key_buf.as_slice()) {
                g
            } else {
                // The stored key is a clone of `key_buf`: exactly `len`
                // values, plus each value's heap.
                let key_bytes = key_buf
                    .iter()
                    .map(|v| std::mem::size_of::<Value>() + value_heap_bytes(v))
                    .sum::<usize>();
                let charge_bytes = base_group_bytes.saturating_add(key_bytes).saturating_add(
                    hash_insert_growth_bytes::<(Vec<Value>, u32)>(map.len(), map.capacity()),
                );
                mem_budget::charge(charge_bytes, ctx.memory_limit)?;
                reserve_group_slots(&mut accs, stride, ctx.memory_limit)?;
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
                    &expr_scratch,
                    ctx.memory_limit,
                )?;
            }
            Ok(())
        })?;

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

fn finalize_single_key_fixed_groups(
    ordered_keys: Vec<Value>,
    accs: Vec<FixedAcc>,
    fixed_plans: &[FixedAggPlan],
    ctx: &StreamCtx<'_>,
) -> Result<QueryResult, QueryError> {
    let stride = fixed_plans.len();
    let mut out_rows = Vec::with_capacity(ordered_keys.len());
    let mut cancel = CancelCheck::new();
    let mut acc_iter = accs.into_iter();
    for kv in ordered_keys {
        cancel.tick()?;
        let mut row = Vec::with_capacity(1 + stride);
        row.push(kv);
        for plan in fixed_plans {
            let acc = acc_iter.next().expect("fixed accumulator slot per group");
            row.push(plan.finalize(acc)?);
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
