use crate::types::{RowId, TypeId, Value};
use crc32fast::Hasher as Crc32Hasher;
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::{Bound, ControlFlow};
use std::path::Path;

const ORDER: usize = 256;

// ─── On-disk btree file format ────────────────────────────────────────────
//
// Mission 3: persist b-tree indexes to disk so `CREATE INDEX` survives a
// restart. Format is a small hand-rolled little-endian blob — we explicitly
// avoid pulling in a new serializer dep (no `serde`/`bincode`/`postcard` in
// the workspace, and the tree's node shape is simple enough to encode by
// hand).
//
// Layout:
//   magic     [4]  = "BIDX"
//   version   u16
//   root      u32
//   n_nodes   u32
//   for each node:
//     tag     u8   (0 = Internal, 1 = Leaf)
//     n_keys  u32
//     for each key: encoded Value (type tag + payload — see write_value/read_value)
//     if Internal:
//       n_children u32
//       children:  u32 * n_children
//     if Leaf:
//       for each value slot: page_id u32 + slot_index u16
//       next_leaf_present u8 (0/1)
//       if present: next_leaf u32
//
// Value encoding:
//   type_id u8 + payload. For Int/Float/DateTime: 8 bytes LE. For Bool: 1
//   byte. For Str: u32 len + UTF-8 bytes. For Uuid: 16 bytes. For Bytes:
//   u32 len + raw bytes. For Empty: no payload.
const BTREE_MAGIC: &[u8; 4] = b"BIDX";
pub const LEGACY_BTREE_VERSION: u16 = 1;
/// v2 added the `empty_rids` side list. Expression indexes are written at this
/// version; their keys are raw (never composite Str), so the v3 NUL-escaping
/// does not apply to them and they keep loading unchanged.
pub const EXPRESSION_BTREE_VERSION: u16 = 2;
/// v3 NUL-escapes Str values inside non-unique composite keys (0x00 content
/// byte -> 0x00 0xFF, terminated by 0x00 0x00). This makes each value's key
/// range disjoint even for embedded-NUL strings. A non-unique column index in
/// an older version is never served: it is rebuilt from the heap on open (see
/// `Table::open`).
pub const BTREE_VERSION: u16 = 3;
const NODE_TAG_INTERNAL: u8 = 0;
const NODE_TAG_LEAF: u8 = 1;

/// Branchless `partition_point(|&k| k < target)` over a sorted `&[i64]`.
///
/// Compiles to a tight `cmp` + conditional move loop with zero branch
/// mispredictions on random keys.
#[inline]
fn lower_bound_i64(keys: &[i64], target: i64) -> usize {
    let mut base = 0usize;
    let mut len = keys.len();
    while len > 1 {
        let half = len >> 1;
        let probe = keys[base + half];
        base = if probe < target { base + half } else { base };
        len -= half;
    }
    if len == 1 && keys[base] < target {
        base + 1
    } else {
        base
    }
}

/// Branchless integer leaf lookup with software prefetching on x86_64.
///
/// While waiting on `keys[base + half]`, prefetches both candidate child
/// probes (`base + half/2` and `base + half + half/2`) to overlap DRAM cache
/// misses on multi-million-row trees, then prefetches the narrowed `values`
/// window (`base` and `base + 8`) before the final four comparisons.
#[inline]
fn lookup_int_leaf(keys: &[i64], values: &[RowId], target: i64) -> Option<RowId> {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    let pos = {
        use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
        let mut base = 0usize;
        let mut len = keys.len();
        let kptr = keys.as_ptr();
        while len > 16 {
            let half = len >> 1;
            let next_half = half >> 1;
            // SAFETY: loop invariant `base + len <= keys.len()` and `len > 16`
            // imply `base + next_half < base + half + next_half < keys.len()`.
            unsafe {
                _mm_prefetch(kptr.add(base + next_half).cast::<i8>(), _MM_HINT_T0);
                _mm_prefetch(kptr.add(base + half + next_half).cast::<i8>(), _MM_HINT_T0);
            }
            let probe = keys[base + half];
            base = if probe < target { base + half } else { base };
            len -= half;
        }
        if base < values.len() {
            let vptr = values.as_ptr();
            let second = (base + 8).min(values.len() - 1);
            // SAFETY: `base < values.len()` and `second < values.len()`.
            unsafe {
                _mm_prefetch(vptr.add(base).cast::<i8>(), _MM_HINT_T0);
                _mm_prefetch(vptr.add(second).cast::<i8>(), _MM_HINT_T0);
            }
        }
        while len > 1 {
            let half = len >> 1;
            let probe = keys[base + half];
            base = if probe < target { base + half } else { base };
            len -= half;
        }
        if len == 1 && keys[base] < target {
            base + 1
        } else {
            base
        }
    };
    #[cfg(not(all(target_arch = "x86_64", not(miri))))]
    let pos = lower_bound_i64(keys, target);

    if pos < keys.len() && keys[pos] == target {
        Some(values[pos])
    } else {
        None
    }
}

/// Branchless `partition_point(|&k| k <= target)` over a sorted `&[i64]`.
///
/// Compiles to a tight `cmp` + conditional move loop with zero branch
/// mispredictions on random keys.
#[inline]
fn upper_bound_i64(keys: &[i64], target: i64) -> usize {
    let mut base = 0usize;
    let mut len = keys.len();
    while len > 1 {
        let half = len >> 1;
        let probe = keys[base + half];
        base = if probe <= target { base + half } else { base };
        len -= half;
    }
    if len == 1 && keys[base] <= target {
        base + 1
    } else {
        base
    }
}

/// Total order matching `<Value as Ord>::cmp(&Value::Int(a), b)` without
/// constructing a temporary `Value`.
#[inline]
fn cmp_int_with_value(a: i64, b: &Value) -> std::cmp::Ordering {
    match b {
        Value::Int(v) => a.cmp(v),
        Value::Float(v) => (a as f64).total_cmp(v),
        Value::DateTime(v) => a.cmp(v),
        Value::Empty => std::cmp::Ordering::Greater,
        other => (TypeId::Int as u8).cmp(&(other.type_id() as u8)),
    }
}

/// Compact key storage for a B+tree node.
///
/// Pure integer nodes store dense 8-byte `i64` keys (4x smaller than 32-byte
/// `Value` entries, 8 keys per 64-byte cache line) and promote transparently to
/// `Generic(Vec<Value>)` if a non-`Int` key is ever inserted into that node.
/// On-disk BIDX serialization is byte-for-byte unchanged.
#[derive(Debug, Clone)]
enum NodeKeys {
    Int(Vec<i64>),
    Generic(Vec<Value>),
}

impl Default for NodeKeys {
    #[inline]
    fn default() -> Self {
        NodeKeys::Generic(Vec::new())
    }
}

impl NodeKeys {
    #[inline]
    fn new_int() -> Self {
        NodeKeys::Int(Vec::new())
    }

    #[inline]
    fn new_generic() -> Self {
        NodeKeys::Generic(Vec::new())
    }

    #[inline]
    fn single_int(key: i64) -> Self {
        NodeKeys::Int(vec![key])
    }

    #[inline]
    fn single_value(key: Value) -> Self {
        match key {
            Value::Int(i) => NodeKeys::Int(vec![i]),
            other => NodeKeys::Generic(vec![other]),
        }
    }

    fn from_values(values: Vec<Value>) -> Self {
        if values.iter().all(|v| matches!(v, Value::Int(_))) {
            let mut ints = Vec::with_capacity(values.len());
            for v in values {
                if let Value::Int(i) = v {
                    ints.push(i);
                }
            }
            NodeKeys::Int(ints)
        } else {
            NodeKeys::Generic(values)
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            NodeKeys::Int(v) => v.len(),
            NodeKeys::Generic(v) => v.len(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn get_value(&self, idx: usize) -> Value {
        match self {
            NodeKeys::Int(v) => Value::Int(v[idx]),
            NodeKeys::Generic(v) => v[idx].clone(),
        }
    }

    #[inline]
    fn first_value(&self) -> Option<Value> {
        match self {
            NodeKeys::Int(v) => v.first().copied().map(Value::Int),
            NodeKeys::Generic(v) => v.first().cloned(),
        }
    }

    #[inline]
    fn with_value_at<R>(&self, idx: usize, f: impl FnOnce(&Value) -> R) -> R {
        match self {
            NodeKeys::Int(v) => {
                let val = Value::Int(v[idx]);
                f(&val)
            }
            NodeKeys::Generic(v) => f(&v[idx]),
        }
    }

    #[inline]
    fn eq_value_at(&self, idx: usize, target: &Value) -> bool {
        match self {
            NodeKeys::Int(v) => matches!(target, Value::Int(i) if v[idx] == *i),
            NodeKeys::Generic(v) => &v[idx] == target,
        }
    }

    #[inline]
    fn cmp_value_at(&self, idx: usize, target: &Value) -> std::cmp::Ordering {
        match self {
            NodeKeys::Int(v) => cmp_int_with_value(v[idx], target),
            NodeKeys::Generic(v) => v[idx].cmp(target),
        }
    }

    #[inline]
    fn composite_prefix_at(&self, idx: usize) -> &[u8] {
        match self {
            NodeKeys::Int(_) => &[],
            NodeKeys::Generic(v) => composite_prefix_bytes(&v[idx]),
        }
    }

    #[inline]
    fn last_composite_prefix(&self) -> Option<&[u8]> {
        match self {
            NodeKeys::Int(v) => (!v.is_empty()).then_some(&[][..]),
            NodeKeys::Generic(v) => v.last().map(composite_prefix_bytes),
        }
    }

    #[inline]
    fn first_composite_prefix(&self) -> Option<&[u8]> {
        match self {
            NodeKeys::Int(v) => (!v.is_empty()).then_some(&[][..]),
            NodeKeys::Generic(v) => v.first().map(composite_prefix_bytes),
        }
    }

    #[inline]
    fn partition_point_lt(&self, target: &Value) -> usize {
        match (self, target) {
            (NodeKeys::Int(v), Value::Int(i)) => lower_bound_i64(v, *i),
            (NodeKeys::Int(v), other) => {
                v.partition_point(|&k| cmp_int_with_value(k, other).is_lt())
            }
            (NodeKeys::Generic(v), target) => v.partition_point(|k| k < target),
        }
    }

    #[inline]
    fn partition_point_le(&self, target: &Value) -> usize {
        match (self, target) {
            (NodeKeys::Int(v), Value::Int(i)) => upper_bound_i64(v, *i),
            (NodeKeys::Int(v), other) => {
                v.partition_point(|&k| cmp_int_with_value(k, other).is_le())
            }
            (NodeKeys::Generic(v), target) => v.partition_point(|k| k <= target),
        }
    }

    #[inline]
    fn binary_search_value(&self, target: &Value) -> Result<usize, usize> {
        match (self, target) {
            (NodeKeys::Int(v), Value::Int(i)) => {
                let pos = lower_bound_i64(v, *i);
                if pos < v.len() && v[pos] == *i {
                    Ok(pos)
                } else {
                    Err(pos)
                }
            }
            (NodeKeys::Int(v), other) => v.binary_search_by(|&k| cmp_int_with_value(k, other)),
            (NodeKeys::Generic(v), target) => v.binary_search(target),
        }
    }

    #[inline]
    fn lower_bound_int(&self, key: i64) -> usize {
        match self {
            NodeKeys::Int(v) => lower_bound_i64(v, key),
            NodeKeys::Generic(v) => v.partition_point(|k| match k {
                Value::Int(i) => *i < key,
                other => cmp_int_with_value(key, other).is_gt(),
            }),
        }
    }

    #[inline]
    fn upper_bound_int(&self, key: i64) -> usize {
        match self {
            NodeKeys::Int(v) => upper_bound_i64(v, key),
            NodeKeys::Generic(v) => v.partition_point(|k| match k {
                Value::Int(i) => *i <= key,
                other => cmp_int_with_value(key, other).is_ge(),
            }),
        }
    }

    #[inline]
    fn int_at(&self, idx: usize) -> Option<i64> {
        match self {
            NodeKeys::Int(v) => Some(v[idx]),
            NodeKeys::Generic(v) => match &v[idx] {
                Value::Int(i) => Some(*i),
                _ => None,
            },
        }
    }

    #[inline]
    fn last_int(&self) -> Option<i64> {
        match self {
            NodeKeys::Int(v) => v.last().copied(),
            NodeKeys::Generic(v) => match v.last() {
                Some(Value::Int(i)) => Some(*i),
                _ => None,
            },
        }
    }

    fn promote_to_generic(&mut self) -> &mut Vec<Value> {
        if let NodeKeys::Int(ints) = self {
            let generic: Vec<Value> = std::mem::take(ints).into_iter().map(Value::Int).collect();
            *self = NodeKeys::Generic(generic);
        }
        match self {
            NodeKeys::Generic(v) => v,
            NodeKeys::Int(_) => unreachable!("promoted above"),
        }
    }

    #[inline]
    fn insert_int(&mut self, pos: usize, key: i64) {
        match self {
            NodeKeys::Int(v) => v.insert(pos, key),
            NodeKeys::Generic(v) => v.insert(pos, Value::Int(key)),
        }
    }

    #[inline]
    fn insert_value(&mut self, pos: usize, key: Value) {
        match (self, key) {
            (NodeKeys::Int(v), Value::Int(i)) => v.insert(pos, i),
            (this @ NodeKeys::Int(_), other) => {
                this.promote_to_generic().insert(pos, other);
            }
            (NodeKeys::Generic(v), other) => v.insert(pos, other),
        }
    }

    #[inline]
    fn remove(&mut self, pos: usize) {
        match self {
            NodeKeys::Int(v) => {
                v.remove(pos);
            }
            NodeKeys::Generic(v) => {
                v.remove(pos);
            }
        }
    }

    #[inline]
    fn swap(&mut self, a: usize, b: usize) {
        match self {
            NodeKeys::Int(v) => v.swap(a, b),
            NodeKeys::Generic(v) => v.swap(a, b),
        }
    }

    #[inline]
    fn truncate(&mut self, len: usize) {
        match self {
            NodeKeys::Int(v) => v.truncate(len),
            NodeKeys::Generic(v) => v.truncate(len),
        }
    }

    #[inline]
    fn split_off(&mut self, at: usize) -> NodeKeys {
        match self {
            NodeKeys::Int(v) => NodeKeys::Int(v.split_off(at)),
            NodeKeys::Generic(v) => NodeKeys::Generic(v.split_off(at)),
        }
    }

    fn split_internal(&mut self, mid: usize) -> (Value, NodeKeys) {
        match self {
            NodeKeys::Int(v) => {
                let promote = v[mid];
                let right = v.split_off(mid + 1);
                v.truncate(mid);
                (Value::Int(promote), NodeKeys::Int(right))
            }
            NodeKeys::Generic(v) => {
                let promote = v[mid].clone();
                let right = v.split_off(mid + 1);
                v.truncate(mid);
                (promote, NodeKeys::Generic(right))
            }
        }
    }

    fn split_internal_int(&mut self, mid: usize) -> (i64, NodeKeys) {
        match self {
            NodeKeys::Int(v) => {
                let promote = v[mid];
                let right = v.split_off(mid + 1);
                v.truncate(mid);
                (promote, NodeKeys::Int(right))
            }
            NodeKeys::Generic(v) => {
                let promote = match &v[mid] {
                    Value::Int(i) => *i,
                    _ => unreachable!("int-keyed internal held non-int key"),
                };
                let right = v.split_off(mid + 1);
                v.truncate(mid);
                (promote, NodeKeys::Generic(right))
            }
        }
    }

    fn into_values(self) -> Vec<Value> {
        match self {
            NodeKeys::Int(v) => v.into_iter().map(Value::Int).collect(),
            NodeKeys::Generic(v) => v,
        }
    }

    fn write_all(&self, buf: &mut Vec<u8>) {
        match self {
            NodeKeys::Int(v) => {
                let tag = TypeId::Int as u8;
                buf.reserve(v.len() * 9);
                for &i in v {
                    buf.push(tag);
                    buf.extend_from_slice(&i.to_le_bytes());
                }
            }
            NodeKeys::Generic(v) => {
                for k in v {
                    write_value(buf, k);
                }
            }
        }
    }

    fn read_from_buf(buf: &[u8], pos: &mut usize, n_keys: usize) -> io::Result<Self> {
        if n_keys == 0 {
            return Ok(NodeKeys::Int(Vec::new()));
        }
        let int_tag = TypeId::Int as u8;
        if buf.get(*pos) == Some(&int_tag) {
            let mut ints = Vec::with_capacity(n_keys);
            for i in 0..n_keys {
                if buf.get(*pos) == Some(&int_tag) {
                    *pos += 1;
                    ints.push(read_i64(buf, pos)?);
                } else {
                    let mut generic = Vec::with_capacity(n_keys);
                    generic.extend(ints.into_iter().map(Value::Int));
                    for _ in i..n_keys {
                        generic.push(read_value(buf, pos)?);
                    }
                    return Ok(NodeKeys::Generic(generic));
                }
            }
            return Ok(NodeKeys::Int(ints));
        }
        let mut generic = Vec::with_capacity(n_keys);
        for _ in 0..n_keys {
            generic.push(read_value(buf, pos)?);
        }
        Ok(NodeKeys::Generic(generic))
    }
}

/// Compact 4-byte optional node index (`u32::MAX` sentinel for `None`).
///
/// Keeps `Node::Leaf` within a single 64-byte cache line on 64-bit targets
/// (matching the on-disk BIDX `u32` node-index domain).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OptNodeId(u32);

impl OptNodeId {
    const NONE: Self = Self(u32::MAX);

    #[inline]
    fn some(id: usize) -> Self {
        let raw = u32::try_from(id).expect("btree node id fits in u32");
        assert!(raw != u32::MAX, "btree node id cannot equal NONE sentinel");
        Self(raw)
    }

    #[inline]
    fn from_opt(id: Option<usize>) -> Self {
        match id {
            Some(id) => Self::some(id),
            None => Self::NONE,
        }
    }

    #[inline]
    fn get(self) -> Option<usize> {
        if self.0 == u32::MAX {
            None
        } else {
            Some(self.0 as usize)
        }
    }

    #[inline]
    fn is_none(self) -> bool {
        self.0 == u32::MAX
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(target_pointer_width = "64", repr(align(64)))]
enum Node {
    Internal {
        keys: NodeKeys,
        children: Vec<usize>, // indices into nodes vec
    },
    Leaf {
        keys: NodeKeys,
        values: Vec<RowId>,
        next_leaf: OptNodeId,
    },
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Node>() == 64);

/// Coarse per-index statistics used by the conjunction index chooser to rank
/// candidates by estimated rows per key. Read O(1) from in-memory counters via
/// [`BTree::stats`]; never persisted (recomputed on every load).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexStats {
    /// Non-empty keys physically stored in the tree (excludes the v2
    /// `empty_rids` side list).
    pub total_entries: u64,
    /// Distinct logical keys. For unique and expression trees this is the
    /// distinct raw-key count; for non-unique composite trees it is the
    /// distinct value-prefix count (composite key bytes minus the trailing
    /// 8-byte rid).
    pub distinct_keys: u64,
    /// Length of the v2 `empty_rids` side list (missing / JSON-null results).
    pub empty_count: u64,
}

/// Result of a bounded B-tree range or key cardinality estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundedRangeEstimate {
    /// Estimated number of matching entries. Exact when `exact` is true.
    pub estimated_rows: u64,
    /// True when the full matching range fit within the bounded leaf walk.
    pub exact: bool,
    /// Number of leaf nodes inspected during estimation. Strictly bounded by a
    /// small constant so planning never performs a table-sized walk.
    pub visited_leaves: usize,
}

/// Default entry cap for exact bounded counting before falling back to O(log N)
/// positional rank estimation.
pub const DEFAULT_ESTIMATE_WALK_CAP: usize = 256;
/// Maximum number of leaves inspected during bounded estimation.
const DEFAULT_ESTIMATE_MAX_LEAVES: usize = 8;

#[inline]
fn bound_is_empty(start: Bound<&Value>, end: Bound<&Value>) -> bool {
    match (start, end) {
        (Bound::Included(s), Bound::Included(e)) => s > e,
        (Bound::Included(s), Bound::Excluded(e))
        | (Bound::Excluded(s), Bound::Included(e))
        | (Bound::Excluded(s), Bound::Excluded(e)) => s >= e,
        _ => false,
    }
}

/// How the tree's physical keys map to logical keys for distinct counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    /// The physical key is the logical key: unique column indexes (one entry
    /// per key) and expression indexes (duplicate raw keys repeat physically).
    /// Distinct keys are counted by raw-key transitions along the leaf chain.
    Raw,
    /// The physical key is a composite `(col_val, rid)` blob (non-unique
    /// column indexes). Distinct keys are counted by value-prefix transitions
    /// (composite bytes minus the trailing 8-byte rid).
    Composite,
}

/// Outcome of the leaf-local neighbor check for composite distinct-key
/// maintenance during `BTree::insert`.
enum CompositeInsertCheck {
    NotApplicable,
    Pending,
    AlreadyPresent,
    DefinitelyAbsent,
    CheckNextLeaf(usize, Value),
    NeedTreeProbe(Value),
}

/// Outcome of the leaf-local neighbor check for composite distinct-key
/// maintenance during `BTree::delete`.
enum DeletePrefixOutcome {
    NotApplicable,
    StillPresent,
    Gone,
    CheckNextLeaf(usize),
    NeedTreeProbe,
}

/// Value prefix of a composite key: its bytes minus the trailing 8-byte rid.
/// Non-Bytes or too-short keys yield an empty slice (they never appear in a
/// well-formed composite tree, but the fallback keeps counting total-safe).
fn composite_prefix_bytes(key: &Value) -> &[u8] {
    match key {
        Value::Bytes(b) if b.len() >= 8 => &b[..b.len() - 8],
        _ => &[],
    }
}

/// Append a string's bytes to a composite-key buffer with order-preserving NUL
/// escaping (v3): every 0x00 content byte becomes the pair 0x00 0xFF, and the
/// string is terminated by 0x00 0x00. An escaped NUL (0x00 0xFF) can never be
/// confused with the terminator (0x00 0x00), and the terminator can never occur
/// inside the content, so the encoding is self-delimiting and prefix-free: no
/// value's encoding is a byte prefix of another's. That is exactly what keeps
/// each value's `[value|rid_min, value|rid_max]` composite-key range disjoint
/// once the raw 8-byte rid is appended, and it preserves lexicographic value
/// order (0x00 0x00 terminator < 0x00 0xFF continuation, so `"A" < "A\0"`).
/// Worst-case overhead is 2x for an all-NUL value.
fn encode_str_escaped(buf: &mut Vec<u8>, s: &[u8]) {
    for &byte in s {
        buf.push(byte);
        if byte == 0 {
            buf.push(0xFF);
        }
    }
    buf.push(0);
    buf.push(0);
}

/// In-memory B+ tree index. Keys are Values, values are RowIds.
///
/// Order 256: each node holds up to 256 keys. For 500K rows with integer keys,
/// this gives height 3 (3 node visits per lookup). For 1 billion rows: height 4.
pub struct BTree {
    nodes: Vec<Node>,
    root: usize,
    /// Backing file for on-disk persistence. Set at `create`/`load` time;
    /// `save` writes to this path atomically (write-then-rename).
    path: std::path::PathBuf,
    /// Blocker B3: has this tree been mutated in memory since the last
    /// `save_if_dirty` / `save` call? Every mutating method flips this to
    /// `true`; `save_if_dirty` skips the serialize+rename when the flag
    /// is clear, so a checkpoint that touches an untouched tree is free.
    /// Set to `false` on `create` / `load` / any successful `save_to`.
    dirty: bool,
    format_version: u16,
    /// Missing/JSON-null expression results. Kept outside the ordered key
    /// space so equality/range scans never match them; callers append this
    /// stable RID order for NULLS LAST.
    empty_rids: Vec<RowId>,
    /// Physical (non-empty) key count. Maintained exactly by every mutating
    /// method and recomputed from the leaf chain on load and at each `save`, so
    /// any drift heals at the next checkpoint or reload.
    total_entries: u64,
    /// Distinct logical key count, interpreted per `key_kind`. Maintained
    /// incrementally by every mutating method and recomputed from the leaf chain
    /// on load and at each `save`. Exact for every key shape, including
    /// embedded-NUL string values in a composite (non-unique) index: the v3
    /// escaped encoding gives each value a distinct key prefix (see
    /// `encode_str_escaped`).
    distinct_keys: u64,
    /// Distinct-counting mode. Defaults to `Raw`; the non-unique wrappers flip
    /// it to `Composite`, and `mark_composite` sets it after a load of a
    /// non-unique column index so the recount uses the value prefix.
    key_kind: KeyKind,
}

impl BTree {
    pub fn create(path: &Path) -> std::io::Result<Self> {
        let root_node = Node::Leaf {
            keys: NodeKeys::new_int(),
            values: Vec::new(),
            next_leaf: OptNodeId::NONE,
        };
        Ok(BTree {
            nodes: vec![root_node],
            root: 0,
            path: path.to_path_buf(),
            // Fresh trees have no on-disk content yet; the caller is
            // expected to `save` once after bulk-loading before the
            // dirty flag is meaningful.
            dirty: false,
            format_version: LEGACY_BTREE_VERSION,
            empty_rids: Vec::new(),
            total_entries: 0,
            distinct_keys: 0,
            key_kind: KeyKind::Raw,
        })
    }

    /// Per-index statistics. O(1) read of in-memory counters; safe to call per
    /// query execution inside runtime plan lowering.
    pub fn stats(&self) -> IndexStats {
        IndexStats {
            total_entries: self.total_entries,
            distinct_keys: self.distinct_keys,
            empty_count: self.empty_rids.len() as u64,
        }
    }

    /// Mark this tree as a non-unique composite index and recompute distinct
    /// keys by value prefix. Called after `load` for a non-unique column index
    /// (the on-disk format does not record the key kind, so the caller, which
    /// knows the index is non-unique, supplies it).
    pub fn mark_composite(&mut self) {
        self.key_kind = KeyKind::Composite;
        self.recount();
    }

    /// Pre-v0.31 datetime indexes could mix integer and datetime prefixes.
    /// The tag leads the key, so every Int (1) precedes every DateTime (5),
    /// even with negative timestamps. Skip empty leaves left by deletes.
    pub(crate) fn has_legacy_datetime_keys(&self) -> bool {
        let mut id = self.root;
        while let Node::Internal { children, .. } = &self.nodes[id] {
            id = children[0];
        }
        self.first_non_empty_leaf_prefix(Some(id))
            .is_some_and(|prefix| prefix.first() == Some(&(TypeId::Int as u8)))
    }

    /// Recompute `total_entries` and `distinct_keys` from the leaf chain in the
    /// current `key_kind`. Used on load and by the `insert_duplicate` rebuild
    /// fallback, both of which already touch every key.
    fn recount(&mut self) {
        let mut total: u64 = 0;
        let mut distinct: u64 = 0;
        let mut prev_raw: Option<Value> = None;
        let mut prev_int: Option<i64> = None;
        let mut prev_prefix: Option<Vec<u8>> = None;
        let mut node_id = self.root;
        while let Node::Internal { children, .. } = &self.nodes[node_id] {
            node_id = children[0];
        }
        let mut current = Some(node_id);
        while let Some(id) = current {
            let Node::Leaf {
                keys, next_leaf, ..
            } = &self.nodes[id]
            else {
                break;
            };
            match (self.key_kind, keys) {
                (KeyKind::Raw, NodeKeys::Int(ints)) => {
                    if let Some(prev) = prev_raw.take() {
                        prev_int = match prev {
                            Value::Int(i) => Some(i),
                            other => {
                                prev_raw = Some(other);
                                None
                            }
                        };
                    }
                    for &k in ints {
                        total += 1;
                        if prev_raw.is_some() {
                            distinct += 1;
                            prev_raw = None;
                            prev_int = Some(k);
                        } else if prev_int != Some(k) {
                            distinct += 1;
                            prev_int = Some(k);
                        }
                    }
                }
                (KeyKind::Raw, NodeKeys::Generic(generic)) => {
                    if let Some(i) = prev_int.take() {
                        prev_raw = Some(Value::Int(i));
                    }
                    for key in generic {
                        total += 1;
                        if prev_raw.as_ref() != Some(key) {
                            distinct += 1;
                            prev_raw = Some(key.clone());
                        }
                    }
                }
                (KeyKind::Composite, NodeKeys::Int(ints)) => {
                    for _ in ints {
                        total += 1;
                        let prefix: &[u8] = &[];
                        if prev_prefix.as_deref() != Some(prefix) {
                            distinct += 1;
                            prev_prefix = Some(Vec::new());
                        }
                    }
                }
                (KeyKind::Composite, NodeKeys::Generic(generic)) => {
                    for key in generic {
                        total += 1;
                        let prefix = composite_prefix_bytes(key);
                        if prev_prefix.as_deref() != Some(prefix) {
                            distinct += 1;
                            prev_prefix = Some(prefix.to_vec());
                        }
                    }
                }
            }
            current = next_leaf.get();
        }
        self.total_entries = total;
        self.distinct_keys = distinct;
    }

    /// Walk `next_leaf` from `start_leaf` until the first non-empty leaf and
    /// return the composite value prefix of its first key, or `None` if no
    /// non-empty leaf follows.
    fn first_non_empty_leaf_prefix(&self, start_leaf: Option<usize>) -> Option<&[u8]> {
        let mut current = start_leaf;
        while let Some(id) = current {
            let Node::Leaf {
                keys, next_leaf, ..
            } = &self.nodes[id]
            else {
                return None;
            };
            if let Some(prefix) = keys.first_composite_prefix() {
                return Some(prefix);
            }
            current = next_leaf.get();
        }
        None
    }

    /// Whether any physical key OTHER than `composite` shares its value prefix.
    /// Used only on the rare left-boundary (`pos == 0`) fallback after a
    /// composite insert so the common path avoids a second tree descent.
    fn composite_prefix_has_other(&self, composite: &Value) -> bool {
        let Value::Bytes(bytes) = composite else {
            return false;
        };
        if bytes.len() < 8 {
            return false;
        }
        let target_prefix = &bytes[..bytes.len() - 8];
        let mut start_bytes = Vec::with_capacity(bytes.len());
        start_bytes.extend_from_slice(target_prefix);
        start_bytes.extend_from_slice(&0u64.to_be_bytes());
        let start = Value::Bytes(start_bytes);

        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            node_id = children[keys.partition_point_lt(&start)];
        }
        let mut current = Some(node_id);
        while let Some(id) = current {
            let Node::Leaf {
                keys, next_leaf, ..
            } = &self.nodes[id]
            else {
                return false;
            };
            let pos = keys.partition_point_lt(&start);
            for idx in pos..keys.len() {
                if keys.composite_prefix_at(idx) != target_prefix {
                    return false;
                }
                if !keys.eq_value_at(idx, composite) {
                    return true;
                }
            }
            current = next_leaf.get();
        }
        false
    }

    /// Whether any physical key shares the value prefix of `composite`
    /// (composite bytes minus the trailing 8-byte rid). O(tree height): drives
    /// the Composite-mode distinct maintenance (a new prefix on insert, the
    /// last one gone on delete). Keys sharing a prefix are contiguous in sort
    /// order, so inspecting the first key at or after the prefix suffices.
    fn composite_prefix_present(&self, composite: &Value) -> bool {
        let Value::Bytes(bytes) = composite else {
            return false;
        };
        if bytes.len() < 8 {
            return false;
        }
        let target_prefix = &bytes[..bytes.len() - 8];
        let mut start_bytes = Vec::with_capacity(bytes.len());
        start_bytes.extend_from_slice(target_prefix);
        start_bytes.extend_from_slice(&0u64.to_be_bytes());
        let start = Value::Bytes(start_bytes);

        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            node_id = children[keys.partition_point_lt(&start)];
        }
        let mut current = Some(node_id);
        while let Some(id) = current {
            let Node::Leaf {
                keys, next_leaf, ..
            } = &self.nodes[id]
            else {
                return false;
            };
            let pos = keys.partition_point_lt(&start);
            if pos < keys.len() {
                return keys.composite_prefix_at(pos) == target_prefix;
            }
            current = next_leaf.get();
        }
        false
    }

    /// Whether any physical entry stores the raw `key`. Unlike [`BTree::lookup`]
    /// (rightmost descent to a single candidate leaf), this is duplicate-aware:
    /// equal raw keys may span several leaves above the leaf order, so it does a
    /// leftmost descent and walks the leaf chain forward to the first key at or
    /// after `key`, exactly as [`BTree::composite_prefix_present`] does. Cost is
    /// O(tree height) plus the bounded walk across the boundary leaves that hold
    /// `key`. Drives Raw-mode distinct maintenance in `insert_duplicate` and
    /// `delete_pair`.
    fn raw_key_present(&self, key: &Value) -> bool {
        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            node_id = children[keys.partition_point_lt(key)];
        }
        let mut current = Some(node_id);
        while let Some(id) = current {
            let Node::Leaf {
                keys, next_leaf, ..
            } = &self.nodes[id]
            else {
                return false;
            };
            let pos = keys.partition_point_lt(key);
            if pos < keys.len() {
                return keys.eq_value_at(pos, key);
            }
            current = next_leaf.get();
        }
        false
    }

    /// Create the v2 expression-index shape. Unique column indexes continue
    /// using [`BTree::create`] and remain v1; non-unique column indexes use
    /// [`BTree::create_non_unique`] (v3).
    pub fn create_v2(path: &Path) -> std::io::Result<Self> {
        let mut tree = Self::create(path)?;
        tree.format_version = EXPRESSION_BTREE_VERSION;
        Ok(tree)
    }

    /// Create a v3 non-unique column index: composite keys with NUL-escaped Str
    /// values (see [`BTREE_VERSION`]). Sets `key_kind` to `Composite` up front
    /// so a tree that never receives an insert still persists at v3 and is not
    /// re-migrated on the next open.
    pub fn create_non_unique(path: &Path) -> std::io::Result<Self> {
        let mut tree = Self::create(path)?;
        if let Node::Leaf { keys, .. } = &mut tree.nodes[0] {
            *keys = NodeKeys::new_generic();
        }
        tree.format_version = BTREE_VERSION;
        tree.key_kind = KeyKind::Composite;
        Ok(tree)
    }

    pub fn format_version(&self) -> u16 {
        self.format_version
    }

    pub fn insert_empty(&mut self, rid: RowId) {
        self.dirty = true;
        let pair = (rid.page_id, rid.slot_index);
        let position = self
            .empty_rids
            .partition_point(|existing| (existing.page_id, existing.slot_index) < pair);
        if self.empty_rids.get(position) != Some(&rid) {
            self.empty_rids.insert(position, rid);
        }
    }

    pub fn delete_empty(&mut self, rid: RowId) -> bool {
        self.dirty = true;
        let pair = (rid.page_id, rid.slot_index);
        let position = self
            .empty_rids
            .partition_point(|existing| (existing.page_id, existing.slot_index) < pair);
        if self.empty_rids.get(position) == Some(&rid) {
            self.empty_rids.remove(position);
            true
        } else {
            false
        }
    }

    pub fn empty_rids(&self) -> &[RowId] {
        &self.empty_rids
    }

    pub fn insert(&mut self, key: Value, rid: RowId) {
        // Blocker B3: any mutation flips the dirty flag. Callers
        // (Table::insert, Table::update_hinted, ...) defer the actual
        // disk write to the next `save_if_dirty` — typically at
        // `Catalog::checkpoint` or on `Drop`.
        self.dirty = true;
        // Statistics maintenance. In Composite mode we check immediate leaf
        // neighbors inside `insert_recursive` so ~99% of inserts avoid a second
        // descent and allocation; only boundary cases fall back to probing the
        // next leaf or tree.
        let mut replaced = false;
        let mut composite_check = match self.key_kind {
            KeyKind::Raw => CompositeInsertCheck::NotApplicable,
            KeyKind::Composite => CompositeInsertCheck::Pending,
        };
        let root = self.root;
        if let Some((mid_key, new_node_id)) =
            self.insert_recursive(root, key, rid, true, &mut replaced, &mut composite_check)
        {
            // Root was split — create new root
            let new_root = Node::Internal {
                keys: NodeKeys::single_value(mid_key),
                children: vec![self.root, new_node_id],
            };
            let new_root_id = self.nodes.len();
            self.nodes.push(new_root);
            self.root = new_root_id;
        }
        if !replaced {
            self.total_entries += 1;
        }
        // Raw mode: a non-replacing insert is a new distinct key. Composite
        // mode: a replace implies the (value, rid) pair existed, so the prefix
        // was present; distinct only advances when no other entry shares the
        // prefix.
        let distinct_added = match self.key_kind {
            KeyKind::Raw => !replaced,
            KeyKind::Composite => match composite_check {
                CompositeInsertCheck::AlreadyPresent => false,
                CompositeInsertCheck::DefinitelyAbsent => true,
                CompositeInsertCheck::CheckNextLeaf(next_id, key_copy) => {
                    self.first_non_empty_leaf_prefix(Some(next_id))
                        != Some(composite_prefix_bytes(&key_copy))
                }
                CompositeInsertCheck::NeedTreeProbe(key_copy) => {
                    !self.composite_prefix_has_other(&key_copy)
                }
                CompositeInsertCheck::NotApplicable | CompositeInsertCheck::Pending => false,
            },
        };
        if distinct_added {
            self.distinct_keys += 1;
        }
    }

    /// Insert a raw key/value pair without replacing an existing equal key.
    /// Equal keys may span multiple leaves; lookup and pair deletion use a
    /// left-biased descent and leaf-chain walk so split boundaries are
    /// transparent.
    pub fn insert_duplicate(&mut self, key: Value, rid: RowId) {
        if key.is_empty() {
            self.insert_empty(rid);
            return;
        }
        let rid_key = (rid.page_id, rid.slot_index);
        let last_rid = self.last_rid_for_raw_key(&key);
        if last_rid == Some(rid) {
            return;
        }
        if last_rid.is_some_and(|last| (last.page_id, last.slot_index) > rid_key) {
            let existing = self.lookup_all(&key);
            if existing.contains(&rid) {
                return;
            }
            let mut pairs = self.ordered_pairs();
            pairs.push((key, rid));
            pairs.sort_by(|(left_key, left_rid), (right_key, right_rid)| {
                left_key.cmp(right_key).then_with(|| {
                    (left_rid.page_id, left_rid.slot_index)
                        .cmp(&(right_rid.page_id, right_rid.slot_index))
                })
            });
            self.nodes = vec![Node::Leaf {
                keys: NodeKeys::new_int(),
                values: Vec::new(),
                next_leaf: OptNodeId::NONE,
            }];
            self.root = 0;
            for (stored_key, stored_rid) in pairs {
                let root = self.root;
                let mut rebuilt_replaced = false;
                let mut unused_check = CompositeInsertCheck::NotApplicable;
                if let Some((mid_key, new_node_id)) = self.insert_recursive(
                    root,
                    stored_key,
                    stored_rid,
                    false,
                    &mut rebuilt_replaced,
                    &mut unused_check,
                ) {
                    let new_root_id = self.nodes.len();
                    self.nodes.push(Node::Internal {
                        keys: NodeKeys::single_value(mid_key),
                        children: vec![self.root, new_node_id],
                    });
                    self.root = new_root_id;
                }
            }
            self.dirty = true;
            // Whole-tree rebuild fallback: the incremental new-vs-replace
            // signal is not available here, so recompute both counters from
            // the freshly built leaf chain rather than guess.
            self.recount();
            return;
        }
        self.dirty = true;
        // Normal duplicate insert always adds a physical entry. The raw key is a
        // new distinct key only when no copy existed before. Duplicates can span
        // leaves, so use the duplicate-aware probe: `last_rid` reflects only the
        // rightmost candidate leaf and would miss copies held in a lower leaf.
        let key_was_present = self.raw_key_present(&key);
        let mut duplicate_replaced = false;
        let mut unused_check = CompositeInsertCheck::NotApplicable;
        let root = self.root;
        if let Some((mid_key, new_node_id)) = self.insert_recursive(
            root,
            key,
            rid,
            false,
            &mut duplicate_replaced,
            &mut unused_check,
        ) {
            let new_root = Node::Internal {
                keys: NodeKeys::single_value(mid_key),
                children: vec![self.root, new_node_id],
            };
            let new_root_id = self.nodes.len();
            self.nodes.push(new_root);
            self.root = new_root_id;
        }
        self.total_entries += 1;
        if !key_was_present {
            self.distinct_keys += 1;
        }
    }

    fn last_rid_for_raw_key(&self, key: &Value) -> Option<RowId> {
        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            node_id = children[keys.partition_point_le(key)];
        }
        let Node::Leaf { keys, values, .. } = &self.nodes[node_id] else {
            unreachable!("B+tree descent ended at an internal node");
        };
        let position = keys.partition_point_le(key);
        position
            .checked_sub(1)
            .filter(|position| keys.eq_value_at(*position, key))
            .map(|position| values[position])
    }

    /// Mission C Phase 15: specialised int-keyed insert.
    ///
    /// Same rationale as `lookup_int` / `delete_int`: every comparison in
    /// the generic path runs through `<Value as Ord>::cmp`, which matches
    /// on both sides' discriminants before forwarding to `i64::cmp`. On
    /// `insert_batch_1k` (1000 rows, one index on `id`, ~8 comparisons
    /// per descent) that's enough dispatch traffic to show up in the
    /// bench. This path takes the key as a raw `i64`, does single-sided
    /// discriminant matching in the binary-search loop, and stores the
    /// key as `Value::Int(i64)` so the on-disk representation stays
    /// compatible with the generic `insert` / `lookup` paths.
    #[inline]
    pub fn insert_int(&mut self, key: i64, rid: RowId) {
        // Blocker B3: mark dirty; checkpoint flushes later.
        self.dirty = true;
        // Int fast path is only used by unique int column indexes (Raw mode,
        // one entry per key), so a new key advances both counters by one.
        // New-vs-replace is reported by the recursion's replace branch; no
        // separate probe descent.
        let mut replaced = false;
        let root = self.root;
        if let Some((mid_key, new_node_id)) =
            self.insert_recursive_int(root, key, rid, &mut replaced)
        {
            let new_root = Node::Internal {
                keys: NodeKeys::single_int(mid_key),
                children: vec![self.root, new_node_id],
            };
            let new_root_id = self.nodes.len();
            self.nodes.push(new_root);
            self.root = new_root_id;
        }
        if !replaced {
            self.total_entries += 1;
            self.distinct_keys += 1;
        }
    }

    fn insert_recursive_int(
        &mut self,
        node_id: usize,
        key: i64,
        rid: RowId,
        replaced: &mut bool,
    ) -> Option<(i64, usize)> {
        match &mut self.nodes[node_id] {
            Node::Leaf { keys, values, .. } => {
                let pos = keys.lower_bound_int(key);

                // Duplicate key — overwrite rid in place.
                if pos < keys.len() && keys.int_at(pos) == Some(key) {
                    values[pos] = rid;
                    *replaced = true;
                    return None;
                }

                keys.insert_int(pos, key);
                values.insert(pos, rid);

                if keys.len() <= ORDER {
                    return None;
                }

                // Overflow — split (same shape as `insert_recursive`).
                let mid = keys.len() / 2;
                let right_keys = keys.split_off(mid);
                let right_values = values.split_off(mid);
                let mid_key = right_keys
                    .int_at(0)
                    .expect("int-keyed btree held non-int key");
                let captured_next_leaf = match &self.nodes[node_id] {
                    Node::Leaf { next_leaf, .. } => *next_leaf,
                    _ => unreachable!(),
                };

                let right_id = self.nodes.len();
                self.nodes.push(Node::Leaf {
                    keys: right_keys,
                    values: right_values,
                    next_leaf: captured_next_leaf,
                });
                if let Node::Leaf { next_leaf, .. } = &mut self.nodes[node_id] {
                    *next_leaf = OptNodeId::some(right_id);
                }

                Some((mid_key, right_id))
            }
            Node::Internal { keys, children } => {
                let pos = keys.upper_bound_int(key);
                let child_id = children[pos];
                // Drop the borrow on self.nodes[node_id] before recursing.

                let (mid_key, new_child_id) =
                    self.insert_recursive_int(child_id, key, rid, replaced)?;

                // Re-borrow to insert the promoted key; possibly split.
                let split_payload = match &mut self.nodes[node_id] {
                    Node::Internal { keys, children } => {
                        keys.insert_int(pos, mid_key);
                        children.insert(pos + 1, new_child_id);
                        if keys.len() <= ORDER {
                            None
                        } else {
                            let mid = keys.len() / 2;
                            let (promote_key, right_keys) = keys.split_internal_int(mid);
                            let right_children: Vec<usize> = children.drain(mid + 1..).collect();
                            Some((promote_key, right_keys, right_children))
                        }
                    }
                    _ => unreachable!(),
                };

                if let Some((promote_key, right_keys, right_children)) = split_payload {
                    let right_id = self.nodes.len();
                    self.nodes.push(Node::Internal {
                        keys: right_keys,
                        children: right_children,
                    });
                    Some((promote_key, right_id))
                } else {
                    None
                }
            }
        }
    }

    fn insert_recursive(
        &mut self,
        node_id: usize,
        key: Value,
        rid: RowId,
        replace_duplicate: bool,
        replaced: &mut bool,
        composite_check: &mut CompositeInsertCheck,
    ) -> Option<(Value, usize)> {
        // Mission C Phase 6: in-place insert.
        //
        // The previous implementation did `let node = self.nodes[node_id].clone();`
        // at the top of every recursive call. For the common int-keyed leaf
        // that's a Vec<Value> of up to 256 entries + a Vec<RowId> of the same
        // length — roughly 4-6 KB of memcpy per insert recursion. With a
        // height-3 tree that's 12-18 KB of allocator + memcpy traffic on
        // every insert, which on a 100K-row bench loop dominates the whole
        // operation.
        //
        // The rewrite below does three things:
        //   1. **Hot path (leaf, no split):** a single `&mut self.nodes[node_id]`
        //      match, binary search, `Vec::insert` — zero clones.
        //   2. **Leaf split:** still in place; the only allocation is the
        //      new right-leaf Node we push onto `self.nodes`.
        //   3. **Internal descend:** reads `pos` and `child_id` under a
        //      short borrow, drops the borrow, recurses, then re-borrows to
        //      insert the promoted key. No node-level clone anywhere.
        match &mut self.nodes[node_id] {
            Node::Leaf {
                keys,
                values,
                next_leaf,
            } => {
                let mut pos = keys.partition_point_lt(&key);

                if !replace_duplicate {
                    while pos < keys.len()
                        && keys.eq_value_at(pos, &key)
                        && (values[pos].page_id, values[pos].slot_index)
                            < (rid.page_id, rid.slot_index)
                    {
                        pos += 1;
                    }
                }

                // Duplicate key — update in place.
                if replace_duplicate && pos < keys.len() && keys.eq_value_at(pos, &key) {
                    values[pos] = rid;
                    *replaced = true;
                    if matches!(composite_check, CompositeInsertCheck::Pending) {
                        *composite_check = CompositeInsertCheck::AlreadyPresent;
                    }
                    return None;
                }

                if matches!(composite_check, CompositeInsertCheck::Pending) {
                    let target_prefix = composite_prefix_bytes(&key);
                    let left_same = pos > 0 && keys.composite_prefix_at(pos - 1) == target_prefix;
                    let right_same =
                        pos < keys.len() && keys.composite_prefix_at(pos) == target_prefix;
                    *composite_check = if left_same || right_same {
                        CompositeInsertCheck::AlreadyPresent
                    } else if pos > 0 && pos < keys.len() {
                        CompositeInsertCheck::DefinitelyAbsent
                    } else if pos > 0 && pos == keys.len() {
                        match next_leaf.get() {
                            None => CompositeInsertCheck::DefinitelyAbsent,
                            Some(nid) => CompositeInsertCheck::CheckNextLeaf(nid, key.clone()),
                        }
                    } else {
                        // pos == 0: check previous leaf via fallback probe.
                        CompositeInsertCheck::NeedTreeProbe(key.clone())
                    };
                }

                keys.insert_value(pos, key);
                values.insert(pos, rid);

                if keys.len() <= ORDER {
                    return None;
                }

                // Overflow — split. Do the split work while we still hold
                // the borrow on the current leaf, capture the right-half
                // buffers + mid_key, drop the borrow, then push the new
                // leaf onto `self.nodes` and fix up the left leaf's
                // `next_leaf` pointer.
                let mid = keys.len() / 2;
                let right_keys = keys.split_off(mid);
                let right_values = values.split_off(mid);
                let mid_key = right_keys.get_value(0);
                let captured_next_leaf = *next_leaf;
                // The borrow on self.nodes[node_id] ends here.

                let right_id = self.nodes.len();
                self.nodes.push(Node::Leaf {
                    keys: right_keys,
                    values: right_values,
                    next_leaf: captured_next_leaf,
                });
                if let Node::Leaf { next_leaf, .. } = &mut self.nodes[node_id] {
                    *next_leaf = OptNodeId::some(right_id);
                }

                Some((mid_key, right_id))
            }
            Node::Internal { keys, children } => {
                // Pick the child whose separator is strictly greater than
                // `key`. We only need `pos` and `child_id` — drop the borrow
                // before recursing.
                let pos = keys.partition_point_le(&key);
                let child_id = children[pos];
                // Borrow on self.nodes[node_id] ends here.

                let (mid_key, new_child_id) = self.insert_recursive(
                    child_id,
                    key,
                    rid,
                    replace_duplicate,
                    replaced,
                    composite_check,
                )?;

                // Re-borrow to insert the promoted key; possibly split this
                // internal node. All work that needs the borrow happens
                // inside the match arm; `self.nodes.push` for the split
                // right-half runs after the borrow drops.
                let split_payload = match &mut self.nodes[node_id] {
                    Node::Internal { keys, children } => {
                        keys.insert_value(pos, mid_key);
                        children.insert(pos + 1, new_child_id);
                        if keys.len() <= ORDER {
                            None
                        } else {
                            let mid = keys.len() / 2;
                            let (promote_key, right_keys) = keys.split_internal(mid);
                            let right_children: Vec<usize> = children.drain(mid + 1..).collect();
                            Some((promote_key, right_keys, right_children))
                        }
                    }
                    _ => unreachable!(),
                };

                if let Some((promote_key, right_keys, right_children)) = split_payload {
                    let right_id = self.nodes.len();
                    self.nodes.push(Node::Internal {
                        keys: right_keys,
                        children: right_children,
                    });
                    Some((promote_key, right_id))
                } else {
                    None
                }
            }
        }
    }

    /// Point lookup: find the RowId for a given key.
    ///
    /// Mission D1: binary search instead of linear scan. With ORDER=256 nodes,
    /// linear scan was ~128 comparisons average; binary search is ~8. The
    /// `Value` Ord impl is total, so `binary_search` is sound. Mission F's
    /// `#[inline]` is preserved so LTO can still fold this into the index-
    /// lookup fast path.
    #[inline]
    pub fn lookup(&self, key: &Value) -> Option<RowId> {
        let mut node_id = self.root;
        loop {
            match &self.nodes[node_id] {
                Node::Leaf { keys, values, .. } => {
                    return match keys.binary_search_value(key) {
                        Ok(i) => Some(values[i]),
                        Err(_) => None,
                    };
                }
                Node::Internal { keys, children } => {
                    // First child whose separator is strictly greater than `key`.
                    let pos = keys.partition_point_le(key);
                    node_id = children[pos];
                }
            }
        }
    }

    /// Return every RowId stored under an equal raw key. Unlike the legacy
    /// non-unique composite-key helper, the key remains its original `Value`
    /// (including `Empty`).
    pub fn lookup_all(&self, key: &Value) -> Vec<RowId> {
        if key.is_empty() {
            return Vec::new();
        }
        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            node_id = children[keys.partition_point_lt(key)];
        }

        let mut matches = Vec::new();
        let mut current = Some(node_id);
        while let Some(id) = current {
            let Node::Leaf {
                keys,
                values,
                next_leaf,
            } = &self.nodes[id]
            else {
                unreachable!("leaf chain pointed at an internal node");
            };
            for (idx, rid) in values.iter().enumerate() {
                match keys.cmp_value_at(idx, key) {
                    std::cmp::Ordering::Less => {}
                    std::cmp::Ordering::Equal => matches.push(*rid),
                    std::cmp::Ordering::Greater => return matches,
                }
            }
            current = next_leaf.get();
        }
        matches
    }

    /// Delete exactly one raw `(key, RowId)` pair while preserving other
    /// duplicate entries.
    pub fn delete_pair(&mut self, key: &Value, rid: RowId) -> bool {
        if key.is_empty() {
            return self.delete_empty(rid);
        }
        self.dirty = true;
        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            node_id = children[keys.partition_point_lt(key)];
        }

        let mut current = Some(node_id);
        while let Some(id) = current {
            let (found, next, passed_key) = match &self.nodes[id] {
                Node::Leaf {
                    keys,
                    values,
                    next_leaf,
                } => (
                    (0..keys.len())
                        .position(|idx| keys.eq_value_at(idx, key) && values[idx] == rid),
                    next_leaf.get(),
                    !keys.is_empty() && keys.cmp_value_at(keys.len() - 1, key).is_gt(),
                ),
                Node::Internal { .. } => unreachable!("leaf chain pointed at an internal node"),
            };
            if let Some(position) = found {
                if let Node::Leaf { keys, values, .. } = &mut self.nodes[id] {
                    keys.remove(position);
                    values.remove(position);
                }
                self.total_entries = self.total_entries.saturating_sub(1);
                // Raw duplicate tree (expression index): the raw key stays a
                // distinct key while any other rid under it remains. The
                // remaining copies can live in a different leaf, so probe with
                // the duplicate-aware `raw_key_present` rather than the
                // single-leaf `lookup`, which would misreport the key as gone
                // once the boundary leaf's copies are the ones removed.
                if !self.raw_key_present(key) {
                    self.distinct_keys = self.distinct_keys.saturating_sub(1);
                }
                return true;
            }
            if passed_key {
                return false;
            }
            current = next;
        }
        false
    }

    /// Snapshot every raw `(Value, RowId)` pair in B+tree key order.
    pub fn ordered_pairs(&self) -> Vec<(Value, RowId)> {
        let mut node_id = self.root;
        while let Node::Internal { children, .. } = &self.nodes[node_id] {
            node_id = children[0];
        }
        let mut pairs = Vec::with_capacity(self.len());
        let mut current = Some(node_id);
        while let Some(id) = current {
            let Node::Leaf {
                keys,
                values,
                next_leaf,
            } = &self.nodes[id]
            else {
                unreachable!("leaf chain pointed at an internal node");
            };
            match keys {
                NodeKeys::Int(ints) => {
                    pairs.extend(
                        ints.iter()
                            .copied()
                            .map(Value::Int)
                            .zip(values.iter().copied()),
                    );
                }
                NodeKeys::Generic(generic) => {
                    pairs.extend(generic.iter().cloned().zip(values.iter().copied()));
                }
            }
            current = next_leaf.get();
        }
        pairs.sort_by(|(left_key, left_rid), (right_key, right_rid)| {
            left_key.cmp(right_key).then_with(|| {
                (left_rid.page_id, left_rid.slot_index)
                    .cmp(&(right_rid.page_id, right_rid.slot_index))
            })
        });
        pairs
    }

    /// Ordered raw pairs followed by missing/JSON-null RIDs. This is the
    /// expression-index ORDER BY contract: ordinary typed values use the
    /// B+tree order while the side set is appended as NULLS LAST.
    pub fn ordered_pairs_nulls_last(&self) -> Vec<(Value, RowId)> {
        let mut pairs = self.ordered_pairs();
        pairs.extend(
            self.empty_rids
                .iter()
                .copied()
                .map(|rid| (Value::Empty, rid)),
        );
        pairs
    }

    /// Inclusive range over raw typed keys. Empty/null side-set entries are
    /// deliberately excluded from range semantics.
    pub fn raw_range_rids(&self, start: Option<&Value>, end: Option<&Value>) -> Vec<RowId> {
        let lo = start.map_or(Bound::Unbounded, Bound::Included);
        let hi = end.map_or(Bound::Unbounded, Bound::Included);
        self.collect_rids_in_bounds(lo, hi)
    }

    /// Collect all RowIds whose stored key falls inside `[start, end]` without
    /// cloning stored keys. Leaves are binary-searched and matching RowId
    /// slices are copied directly.
    fn collect_rids_in_bounds(&self, start: Bound<&Value>, end: Bound<&Value>) -> Vec<RowId> {
        if bound_is_empty(start, end) {
            return Vec::new();
        }
        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            let pos = match start {
                Bound::Included(v) => keys.partition_point_lt(v),
                Bound::Excluded(v) => keys.partition_point_le(v),
                Bound::Unbounded => 0,
            };
            node_id = children[pos];
        }
        let mut out = Vec::new();
        let mut current = Some(node_id);
        while let Some(nid) = current {
            let Node::Leaf {
                keys,
                values,
                next_leaf,
            } = &self.nodes[nid]
            else {
                break;
            };
            let lo = match start {
                Bound::Included(v) => keys.partition_point_lt(v),
                Bound::Excluded(v) => keys.partition_point_le(v),
                Bound::Unbounded => 0,
            };
            let hi = match end {
                Bound::Included(v) => keys.partition_point_le(v),
                Bound::Excluded(v) => keys.partition_point_lt(v),
                Bound::Unbounded => keys.len(),
            };
            if hi > lo {
                out.extend_from_slice(&values[lo..hi]);
            }
            if hi < keys.len() {
                break;
            }
            current = next_leaf.get();
        }
        out
    }

    /// Estimate the fractional position in `[0.0, 1.0]` of a stored key bound
    /// in O(tree height) using internal-node fanout and leaf slot position.
    fn key_fractional_rank(&self, bound: Bound<&Value>, is_upper: bool) -> f64 {
        if matches!(bound, Bound::Unbounded) {
            return if is_upper { 1.0 } else { 0.0 };
        }
        let mut lo = 0.0f64;
        let mut hi = 1.0f64;
        let mut node_id = self.root;
        loop {
            match &self.nodes[node_id] {
                Node::Internal { keys, children } => {
                    let m = children.len();
                    if m == 0 {
                        return lo;
                    }
                    let pos = match (bound, is_upper) {
                        (Bound::Included(v), false) => keys.partition_point_lt(v),
                        (Bound::Excluded(v), false) => keys.partition_point_le(v),
                        (Bound::Included(v), true) => keys.partition_point_le(v),
                        (Bound::Excluded(v), true) => keys.partition_point_lt(v),
                        (Bound::Unbounded, _) => unreachable!(),
                    };
                    let span = hi - lo;
                    let next_lo = lo + span * (pos as f64 / m as f64);
                    let next_hi = lo + span * ((pos + 1) as f64 / m as f64);
                    lo = next_lo;
                    hi = next_hi;
                    node_id = children[pos];
                }
                Node::Leaf { keys, .. } => {
                    let n = keys.len();
                    if n == 0 {
                        return lo;
                    }
                    let pos = match (bound, is_upper) {
                        (Bound::Included(v), false) => keys.partition_point_lt(v),
                        (Bound::Excluded(v), false) => keys.partition_point_le(v),
                        (Bound::Included(v), true) => keys.partition_point_le(v),
                        (Bound::Excluded(v), true) => keys.partition_point_lt(v),
                        (Bound::Unbounded, _) => unreachable!(),
                    };
                    return lo + (hi - lo) * (pos as f64 / n as f64);
                }
            }
        }
    }

    /// Estimate the number of stored entries in `[start, end]` in strictly
    /// bounded O(log N + max_leaves) time:
    ///   1. Descend to the first candidate leaf and count matches via per-leaf
    ///      binary search, stopping as soon as the range ends, `count >= walk_cap`,
    ///      or `visited_leaves >= max_leaves`. Selective ranges and rare keys
    ///      complete here with an exact count in 1-2 leaves.
    ///   2. If the range extends past the walk bound, fall back to O(log N)
    ///      B-tree positional rank difference scaled by `total_entries`,
    ///      clamped to `[count, total_entries]`.
    fn estimate_stored_range_bounded(
        &self,
        start: Bound<&Value>,
        end: Bound<&Value>,
        walk_cap: usize,
        max_leaves: usize,
    ) -> BoundedRangeEstimate {
        if self.total_entries == 0 || bound_is_empty(start, end) {
            return BoundedRangeEstimate {
                estimated_rows: 0,
                exact: true,
                visited_leaves: 0,
            };
        }
        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            let pos = match start {
                Bound::Included(v) => keys.partition_point_lt(v),
                Bound::Excluded(v) => keys.partition_point_le(v),
                Bound::Unbounded => 0,
            };
            node_id = children[pos];
        }
        let mut count = 0usize;
        let mut visited_leaves = 0usize;
        let mut current = Some(node_id);
        let mut reached_end = false;
        while let Some(nid) = current {
            let Node::Leaf {
                keys, next_leaf, ..
            } = &self.nodes[nid]
            else {
                break;
            };
            visited_leaves += 1;
            let lo = match start {
                Bound::Included(v) => keys.partition_point_lt(v),
                Bound::Excluded(v) => keys.partition_point_le(v),
                Bound::Unbounded => 0,
            };
            let hi = match end {
                Bound::Included(v) => keys.partition_point_le(v),
                Bound::Excluded(v) => keys.partition_point_lt(v),
                Bound::Unbounded => keys.len(),
            };
            if hi > lo {
                count = count.saturating_add(hi - lo);
            }
            if hi < keys.len() || next_leaf.is_none() {
                reached_end = true;
                break;
            }
            if count >= walk_cap || visited_leaves >= max_leaves {
                break;
            }
            current = next_leaf.get();
        }
        if reached_end {
            return BoundedRangeEstimate {
                estimated_rows: count as u64,
                exact: true,
                visited_leaves,
            };
        }
        let start_rank = self.key_fractional_rank(start, false);
        let end_rank = self.key_fractional_rank(end, true);
        let frac = (end_rank - start_rank).clamp(0.0, 1.0);
        let rank_est = (frac * self.total_entries as f64).round() as u64;
        let estimated_rows = rank_est.max(count as u64).min(self.total_entries);
        BoundedRangeEstimate {
            estimated_rows,
            exact: false,
            visited_leaves,
        }
    }

    /// Bounded estimate of raw-key entries equal to `key`.
    pub fn estimate_raw_key(&self, key: &Value, walk_cap: usize) -> BoundedRangeEstimate {
        self.estimate_stored_range_bounded(
            Bound::Included(key),
            Bound::Included(key),
            walk_cap,
            DEFAULT_ESTIMATE_MAX_LEAVES,
        )
    }

    /// Bounded estimate of raw-key entries inside `[start, end]`.
    pub fn estimate_raw_range(
        &self,
        start: Bound<&Value>,
        end: Bound<&Value>,
        walk_cap: usize,
    ) -> BoundedRangeEstimate {
        self.estimate_stored_range_bounded(start, end, walk_cap, DEFAULT_ESTIMATE_MAX_LEAVES)
    }

    /// Bounded estimate of composite-key entries whose value prefix equals `col_val`.
    pub fn estimate_prefix(&self, col_val: &Value, walk_cap: usize) -> BoundedRangeEstimate {
        let start = Self::make_prefix_start(col_val);
        let end = Self::make_prefix_end(col_val);
        self.estimate_stored_range_bounded(
            Bound::Included(&start),
            Bound::Included(&end),
            walk_cap,
            DEFAULT_ESTIMATE_MAX_LEAVES,
        )
    }

    /// Bounded estimate of composite-key entries matching `(start, end)` bounds
    /// where each bound carries `(value, inclusive)`.
    pub fn estimate_composite_range(
        &self,
        start: Option<(&Value, bool)>,
        end: Option<(&Value, bool)>,
        walk_cap: usize,
    ) -> BoundedRangeEstimate {
        let lo_storage = start.map(|(v, inc)| {
            if inc {
                (Self::make_prefix_start(v), true)
            } else {
                (Self::make_prefix_end(v), false)
            }
        });
        let hi_storage = end.map(|(v, inc)| {
            if inc {
                (Self::make_prefix_end(v), true)
            } else {
                (Self::make_prefix_start(v), false)
            }
        });
        let lo = match &lo_storage {
            Some((val, true)) => Bound::Included(val),
            Some((val, false)) => Bound::Excluded(val),
            None => Bound::Unbounded,
        };
        let hi = match &hi_storage {
            Some((val, true)) => Bound::Included(val),
            Some((val, false)) => Bound::Excluded(val),
            None => Bound::Unbounded,
        };
        self.estimate_stored_range_bounded(lo, hi, walk_cap, DEFAULT_ESTIMATE_MAX_LEAVES)
    }

    pub fn ordered_rids_nulls_last(&self) -> Vec<RowId> {
        self.ordered_pairs_nulls_last()
            .into_iter()
            .map(|(_, rid)| rid)
            .collect()
    }

    pub fn bounded_ordered_rids_nulls_last(
        &self,
        descending: bool,
        offset: usize,
        limit: usize,
    ) -> Vec<RowId> {
        self.bounded_ordered_rids_with_stats(descending, offset, limit)
            .0
    }

    fn bounded_ordered_rids_with_stats(
        &self,
        descending: bool,
        offset: usize,
        limit: usize,
    ) -> (Vec<RowId>, usize, usize) {
        if limit == 0 {
            return (Vec::new(), 0, 0);
        }
        let mut remaining_offset = offset;
        // LIMIT is user-controlled. Cap eager allocation while allowing the
        // result to grow naturally for a genuinely large successful query.
        let mut result = Vec::with_capacity(limit.min(4_096));
        let mut visited_scalars = 0;
        let mut peak_reverse_group = 0;
        if descending {
            let mut reverse_group = ReverseKeyGroup::default();
            if self.visit_reverse_bounded(
                self.root,
                &mut remaining_offset,
                limit,
                &mut result,
                &mut visited_scalars,
                &mut reverse_group,
            ) {
                return (result, visited_scalars, reverse_group.peak);
            }
            if flush_reverse_key_group(
                &mut reverse_group.rids,
                &mut remaining_offset,
                limit,
                &mut result,
            ) {
                return (result, visited_scalars, reverse_group.peak);
            }
            peak_reverse_group = reverse_group.peak;
        } else {
            let mut node_id = self.root;
            while let Node::Internal { children, .. } = &self.nodes[node_id] {
                node_id = children[0];
            }
            let mut current = Some(node_id);
            while let Some(id) = current {
                let Node::Leaf {
                    values, next_leaf, ..
                } = &self.nodes[id]
                else {
                    unreachable!("leaf chain pointed at an internal node");
                };
                for rid in values {
                    visited_scalars += 1;
                    if remaining_offset > 0 {
                        remaining_offset -= 1;
                    } else {
                        result.push(*rid);
                        if result.len() == limit {
                            return (result, visited_scalars, peak_reverse_group);
                        }
                    }
                }
                current = next_leaf.get();
            }
        }

        for rid in &self.empty_rids {
            if remaining_offset > 0 {
                remaining_offset -= 1;
            } else {
                result.push(*rid);
                if result.len() == limit {
                    break;
                }
            }
        }
        (result, visited_scalars, peak_reverse_group)
    }

    fn visit_reverse_bounded(
        &self,
        node_id: usize,
        remaining_offset: &mut usize,
        limit: usize,
        result: &mut Vec<RowId>,
        visited_scalars: &mut usize,
        reverse_group: &mut ReverseKeyGroup,
    ) -> bool {
        match &self.nodes[node_id] {
            Node::Internal { children, .. } => {
                for child in children.iter().rev() {
                    if self.visit_reverse_bounded(
                        *child,
                        remaining_offset,
                        limit,
                        result,
                        visited_scalars,
                        reverse_group,
                    ) {
                        return true;
                    }
                }
                false
            }
            Node::Leaf { keys, values, .. } => {
                for idx in (0..keys.len()).rev() {
                    let rid = values[idx];
                    *visited_scalars += 1;
                    if reverse_group
                        .current_key
                        .as_ref()
                        .is_some_and(|current| !keys.eq_value_at(idx, current))
                    {
                        if flush_reverse_key_group(
                            &mut reverse_group.rids,
                            remaining_offset,
                            limit,
                            result,
                        ) {
                            return true;
                        }
                        reverse_group.current_key = Some(keys.get_value(idx));
                    } else if reverse_group.current_key.is_none() {
                        reverse_group.current_key = Some(keys.get_value(idx));
                    }
                    // Reverse traversal sees the largest RID first. Only the
                    // smallest `offset + remaining limit` RIDs can contribute
                    // to this query window, so discard older/larger entries
                    // instead of buffering an unbounded duplicate-key group.
                    let group_window =
                        (*remaining_offset).saturating_add(limit.saturating_sub(result.len()));
                    if reverse_group.rids.len() == group_window {
                        let _ = reverse_group.rids.pop_front();
                    }
                    reverse_group.rids.push_back(rid);
                    reverse_group.peak = reverse_group.peak.max(reverse_group.rids.len());
                    debug_assert!(reverse_group.rids.len() <= group_window);
                }
                false
            }
        }
    }

    /// Mission D7: specialized int-keyed point lookup.
    ///
    /// For an int-keyed index (the overwhelming common case — primary keys,
    /// foreign keys, `created_at` timestamps), every comparison inside
    /// `lookup` goes through `<Value as Ord>::cmp`, which matches on the
    /// discriminant of **both** sides before forwarding to `i64::cmp`. Even
    /// with `#[inline]` that's 5-10ns of pure dispatch per comparison. With
    /// binary search on an order-256 B+tree of ~100K rows we do ~24
    /// comparisons per lookup — that's 120-240ns of overhead on top of the
    /// actual work. On the 124ns `point_lookup_indexed` measurement that's
    /// essentially all the cost.
    ///
    /// This fast path:
    ///   1. Takes the key as a raw `i64` (no `Value::Int` allocation).
    ///   2. At every comparison, extracts the stored `i64` directly via a
    ///      single-sided match, cutting out half of the dispatch.
    ///   3. Uses `debug_unreachable!`-style fallback for non-int keys — the
    ///      caller is expected to only call this on an int-keyed index.
    ///
    /// Callers that are unsure of the index type should use `lookup` instead;
    /// the old path remains correct for every type.
    #[inline]
    pub fn lookup_int(&self, key: i64) -> Option<RowId> {
        let mut node_id = self.root;
        loop {
            match &self.nodes[node_id] {
                Node::Leaf { keys, values, .. } => match keys {
                    NodeKeys::Int(keys) => return lookup_int_leaf(keys, values, key),
                    NodeKeys::Generic(keys) => {
                        let result = keys.binary_search_by(|k| match k {
                            Value::Int(i) => i.cmp(&key),
                            other => cmp_int_with_value(key, other).reverse(),
                        });
                        return match result {
                            Ok(i) => Some(values[i]),
                            Err(_) => None,
                        };
                    }
                },
                Node::Internal { keys, children } => {
                    // First child whose separator is strictly greater than `key`.
                    let pos = keys.upper_bound_int(key);
                    node_id = children[pos];
                }
            }
        }
    }

    /// Mission C Phase 11: specialised int-keyed delete.
    ///
    /// Same rationale as `lookup_int`: the generic `delete` path runs every
    /// key comparison through `<Value as Ord>::cmp`, which matches on the
    /// discriminant of **both** sides before forwarding to `i64::cmp`. On
    /// `delete_by_filter` (~3300 rows per iteration × 3 iterations × ~12
    /// comparisons per descent = ~120K dispatch-heavy comparisons) that's a
    /// measurable fraction of the total. This fast path takes the key as a
    /// raw `i64` and uses branchless `i64` search on compact integer nodes.
    ///
    /// Returns `true` if the key was found and removed.
    #[inline]
    pub fn delete_int(&mut self, key: i64) -> bool {
        // Blocker B3: we mark dirty optimistically even if the key
        // turns out to be missing — the cost of re-checking is higher
        // than the cost of one no-op save.
        self.dirty = true;
        let mut node_id = self.root;
        loop {
            match &self.nodes[node_id] {
                Node::Internal { keys, children } => {
                    let pos = keys.upper_bound_int(key);
                    node_id = children[pos];
                    continue;
                }
                Node::Leaf { .. } => {}
            }
            if let Node::Leaf { keys, values, .. } = &mut self.nodes[node_id] {
                let pos = match keys {
                    NodeKeys::Int(ints) => {
                        let p = lower_bound_i64(ints, key);
                        (p < ints.len() && ints[p] == key).then_some(p)
                    }
                    NodeKeys::Generic(generic) => generic
                        .binary_search_by(|k| match k {
                            Value::Int(i) => i.cmp(&key),
                            _ => std::cmp::Ordering::Less,
                        })
                        .ok(),
                };
                if let Some(pos) = pos {
                    keys.remove(pos);
                    values.remove(pos);
                    // Unique int column index (Raw, one entry per key).
                    self.total_entries = self.total_entries.saturating_sub(1);
                    self.distinct_keys = self.distinct_keys.saturating_sub(1);
                    return true;
                }
                return false;
            }
            unreachable!();
        }
    }

    /// Mission C Phase 12: batch-delete many int keys in a single tree walk.
    ///
    /// Given a **sorted ascending** list of int keys to remove, walks the
    /// leaf chain in order and compacts each affected leaf in a single pass.
    ///
    /// For a bulk delete of ~20% of rows, this replaces ~20K individual
    /// `Vec::remove` operations (each O(n) memmove of up to 4KB of `Value`
    /// entries) with a single compact per affected leaf (one pass of
    /// swap-and-truncate). On a 100K-row `delete_by_filter` bench that
    /// collapses ~80MB of pure memmove work down to ~3MB — the difference
    /// between losing to SQLite and winning.
    ///
    /// Keys not present in the tree are silently skipped. Returns the
    /// number of keys actually removed.
    ///
    /// Caller contract: `sorted_keys` must be sorted ascending. Duplicates
    /// are tolerated (the first removes, subsequent see nothing to remove).
    pub fn delete_many_int(&mut self, sorted_keys: &[i64]) -> usize {
        if sorted_keys.is_empty() {
            return 0;
        }
        // Blocker B3: mark dirty; non-empty input means we will try
        // at least one leaf compaction, which may or may not remove
        // anything — still cheaper than a counted "only on match" flip.
        self.dirty = true;

        // Walk to the leftmost leaf. From there we can follow `next_leaf`
        // to visit every leaf in order — matching the sorted-key cursor.
        let mut node_id = self.root;
        while let Node::Internal { children, .. } = &self.nodes[node_id] {
            node_id = children[0];
        }

        let mut total_removed = 0usize;
        let mut key_cursor = 0usize;
        let mut current = Some(node_id);

        while let Some(nid) = current {
            // Early exit: no more keys to delete.
            if key_cursor >= sorted_keys.len() {
                break;
            }

            let next_leaf = if let Node::Leaf {
                keys,
                values,
                next_leaf,
            } = &mut self.nodes[nid]
            {
                // Skip leaves whose highest key is strictly below the next
                // delete target.
                if let Some(last) = keys.last_int() {
                    if last < sorted_keys[key_cursor] {
                        current = next_leaf.get();
                        continue;
                    }
                }
                let mut write = 0usize;
                for read in 0..keys.len() {
                    let k_opt = keys.int_at(read);

                    // Advance cursor past any delete-keys smaller than the
                    // current leaf key. Those were either in a previous
                    // leaf or not present in the tree at all.
                    if let Some(k) = k_opt {
                        while key_cursor < sorted_keys.len() && sorted_keys[key_cursor] < k {
                            key_cursor += 1;
                        }
                        if key_cursor < sorted_keys.len() && sorted_keys[key_cursor] == k {
                            // Match — skip this entry from the output.
                            // Duplicates in sorted_keys still only drop one
                            // btree entry; advance cursor once, then let
                            // any further duplicates drop through to the
                            // "< k" advance on the next iteration.
                            key_cursor += 1;
                            total_removed += 1;
                            continue;
                        }
                    }

                    // Keep this entry. Move it down to the write index if
                    // we've already dropped anything.
                    if read != write {
                        keys.swap(read, write);
                        values.swap(read, write);
                    }
                    write += 1;
                }
                keys.truncate(write);
                values.truncate(write);
                next_leaf.get()
            } else {
                break;
            };

            current = next_leaf;
        }

        // Batch int delete is only used by unique int column indexes (Raw,
        // one entry per key), so each removal drops one distinct key too.
        self.total_entries = self.total_entries.saturating_sub(total_removed as u64);
        self.distinct_keys = self.distinct_keys.saturating_sub(total_removed as u64);
        total_removed
    }

    /// Batch-delete a sorted ascending slice of keys (either `KeyKind::Raw`
    /// unique non-int keys or `KeyKind::Composite` non-unique keys) in a single
    /// linear leaf-chain pass, maintaining exact `total_entries` and
    /// `distinct_keys` without per-key `Vec::remove` memmoves or extra descents.
    pub fn delete_many_sorted(&mut self, sorted_keys: &[Value]) -> usize {
        if sorted_keys.is_empty() {
            return 0;
        }
        self.dirty = true;

        let mut node_id = self.root;
        while let Node::Internal { children, .. } = &self.nodes[node_id] {
            node_id = children[0];
        }

        let is_composite = self.key_kind == KeyKind::Composite;
        let mut total_removed = 0usize;
        let mut distinct_removed = 0u64;
        let mut key_cursor = 0usize;
        let mut current = Some(node_id);

        // Composite distinct-key tracking across leaf boundaries.
        let mut last_surviving_prefix: Option<Vec<u8>> = None;
        let mut pending_deleted_prefix: Option<Vec<u8>> = None;

        while let Some(nid) = current {
            if key_cursor >= sorted_keys.len() {
                break;
            }

            let next_leaf = if let Node::Leaf {
                keys,
                values,
                next_leaf,
            } = &mut self.nodes[nid]
            {
                if keys.is_empty() {
                    next_leaf.get()
                } else if keys
                    .cmp_value_at(keys.len() - 1, &sorted_keys[key_cursor])
                    .is_lt()
                {
                    if is_composite {
                        if let Some(pending) = pending_deleted_prefix.take() {
                            if keys.composite_prefix_at(0) != pending.as_slice() {
                                distinct_removed += 1;
                            }
                        }
                        let last_pfx = keys.composite_prefix_at(keys.len() - 1);
                        if last_pfx == composite_prefix_bytes(&sorted_keys[key_cursor]) {
                            last_surviving_prefix = Some(last_pfx.to_vec());
                        } else {
                            last_surviving_prefix = None;
                        }
                    }
                    next_leaf.get()
                } else {
                    let mut write = 0usize;
                    let mut prev_surviving_in_leaf: Option<usize> = None;

                    for read in 0..keys.len() {
                        while key_cursor < sorted_keys.len()
                            && keys.cmp_value_at(read, &sorted_keys[key_cursor]).is_gt()
                        {
                            key_cursor += 1;
                        }
                        if key_cursor < sorted_keys.len()
                            && keys.eq_value_at(read, &sorted_keys[key_cursor])
                        {
                            if is_composite {
                                let del_prefix = keys.composite_prefix_at(read);
                                let already_survived = match prev_surviving_in_leaf {
                                    Some(idx) => keys.composite_prefix_at(idx) == del_prefix,
                                    None => last_surviving_prefix.as_deref() == Some(del_prefix),
                                };
                                if !already_survived
                                    && pending_deleted_prefix.as_deref() != Some(del_prefix)
                                {
                                    if pending_deleted_prefix.is_some() {
                                        distinct_removed += 1;
                                    }
                                    pending_deleted_prefix = Some(del_prefix.to_vec());
                                }
                            }
                            key_cursor += 1;
                            total_removed += 1;
                            continue;
                        }

                        if is_composite {
                            if let Some(pending) = pending_deleted_prefix.take() {
                                if keys.composite_prefix_at(read) != pending.as_slice() {
                                    distinct_removed += 1;
                                }
                            }
                        }
                        if read != write {
                            keys.swap(read, write);
                            values.swap(read, write);
                        }
                        prev_surviving_in_leaf = Some(write);
                        write += 1;
                    }
                    keys.truncate(write);
                    values.truncate(write);

                    if is_composite && write > 0 {
                        let last_pfx = keys.composite_prefix_at(write - 1);
                        if key_cursor < sorted_keys.len()
                            && last_pfx == composite_prefix_bytes(&sorted_keys[key_cursor])
                        {
                            last_surviving_prefix = Some(last_pfx.to_vec());
                        } else {
                            last_surviving_prefix = None;
                        }
                    }
                    next_leaf.get()
                }
            } else {
                break;
            };

            current = next_leaf;
        }

        if is_composite {
            if let Some(pending) = pending_deleted_prefix.as_deref() {
                if self.first_non_empty_leaf_prefix(current) != Some(pending) {
                    distinct_removed += 1;
                }
            }
            self.total_entries = self.total_entries.saturating_sub(total_removed as u64);
            self.distinct_keys = self.distinct_keys.saturating_sub(distinct_removed);
        } else {
            self.total_entries = self.total_entries.saturating_sub(total_removed as u64);
            self.distinct_keys = self.distinct_keys.saturating_sub(total_removed as u64);
        }
        total_removed
    }

    /// Return a clone of the first key in the first non-empty leaf reachable
    /// from `start_leaf`, if any.
    fn first_non_empty_leaf_key(&self, mut start_leaf: Option<usize>) -> Option<Value> {
        while let Some(id) = start_leaf {
            match &self.nodes[id] {
                Node::Leaf {
                    keys, next_leaf, ..
                } => {
                    if let Some(first) = keys.first_value() {
                        return Some(first);
                    }
                    start_leaf = next_leaf.get();
                }
                Node::Internal { .. } => return None,
            }
        }
        None
    }

    /// Bulk-insert `entries` (any order) in a single sorted leaf-chain merge
    /// followed by a compact bottom-up rebuild of the internal levels. Avoids
    /// O(K) random descents and per-key `Vec::insert` leaf shifts while
    /// maintaining exact `total_entries`, `distinct_keys`, and B+tree
    /// invariants across both `KeyKind::Raw` and `KeyKind::Composite`.
    pub fn insert_many_sorted(&mut self, mut entries: Vec<(Value, RowId)>) {
        if entries.is_empty() {
            return;
        }
        if entries.len() < 32 {
            for (k, rid) in entries {
                self.insert(k, rid);
            }
            return;
        }
        self.dirty = true;

        // Stable sort so duplicate keys preserve last-write-wins semantics.
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut deduped_len = 0usize;
        for i in 0..entries.len() {
            if i + 1 < entries.len() && entries[i].0 == entries[i + 1].0 {
                continue;
            }
            if deduped_len != i {
                entries.swap(deduped_len, i);
            }
            deduped_len += 1;
        }
        entries.truncate(deduped_len);

        let mut leftmost = self.root;
        while let Node::Internal { children, .. } = &self.nodes[leftmost] {
            leftmost = children[0];
        }

        let is_composite = self.key_kind == KeyKind::Composite;
        let mut added_entries = 0u64;
        let mut added_distinct = 0u64;
        let mut prev_leaf_last_prefix: Option<Vec<u8>> = None;
        let mut entries_iter = entries.into_iter().peekable();
        let mut current = Some(leftmost);

        while let Some(nid) = current {
            if entries_iter.peek().is_none() {
                break;
            }
            let old_next_leaf = match &self.nodes[nid] {
                Node::Leaf { next_leaf, .. } => next_leaf.get(),
                Node::Internal { .. } => break,
            };
            let upper_key = self.first_non_empty_leaf_key(old_next_leaf);
            let has_entries = match (&upper_key, entries_iter.peek()) {
                (Some(ub), Some((k, _))) => k < ub,
                (None, Some(_)) => true,
                (_, None) => false,
            };

            if !has_entries {
                if is_composite {
                    if let Node::Leaf { keys, .. } = &self.nodes[nid] {
                        if let Some(last) = keys.last_composite_prefix() {
                            prev_leaf_last_prefix = Some(last.to_vec());
                        }
                    }
                }
                current = old_next_leaf;
                continue;
            }

            let (old_keys, old_values) = match &mut self.nodes[nid] {
                Node::Leaf { keys, values, .. } => {
                    (std::mem::take(keys).into_values(), std::mem::take(values))
                }
                Node::Internal { .. } => break,
            };
            let mut merged_keys = Vec::with_capacity(old_keys.len() + 16);
            let mut merged_values = Vec::with_capacity(old_values.len() + 16);
            let mut old_iter = old_keys.into_iter().zip(old_values).peekable();

            loop {
                let next_in_bounds = entries_iter
                    .peek()
                    .is_some_and(|(k, _)| upper_key.as_ref().is_none_or(|ub| k < ub));
                match (old_iter.peek(), next_in_bounds) {
                    (Some((ok, _)), true) => {
                        let new_k = &entries_iter.peek().expect("checked in bounds").0;
                        match ok.cmp(new_k) {
                            std::cmp::Ordering::Less => {
                                let (k, v) = old_iter.next().expect("checked peek");
                                merged_keys.push(k);
                                merged_values.push(v);
                            }
                            std::cmp::Ordering::Equal => {
                                let _ = old_iter.next();
                                let (k, v) = entries_iter.next().expect("checked peek");
                                merged_keys.push(k);
                                merged_values.push(v);
                            }
                            std::cmp::Ordering::Greater => {
                                let (new_k, new_v) = entries_iter.next().expect("checked peek");
                                added_entries += 1;
                                if is_composite {
                                    let pfx = composite_prefix_bytes(&new_k);
                                    let matches_prev = match merged_keys.last() {
                                        Some(prev) => composite_prefix_bytes(prev) == pfx,
                                        None => prev_leaf_last_prefix.as_deref() == Some(pfx),
                                    };
                                    let matches_next_old = match old_iter.peek() {
                                        Some((next_ok, _)) => {
                                            composite_prefix_bytes(next_ok) == pfx
                                        }
                                        None => upper_key
                                            .as_ref()
                                            .is_some_and(|ub| composite_prefix_bytes(ub) == pfx),
                                    };
                                    if !matches_prev && !matches_next_old {
                                        added_distinct += 1;
                                    }
                                } else {
                                    added_distinct += 1;
                                }
                                merged_keys.push(new_k);
                                merged_values.push(new_v);
                            }
                        }
                    }
                    (Some(_), false) => {
                        for (k, v) in old_iter {
                            merged_keys.push(k);
                            merged_values.push(v);
                        }
                        break;
                    }
                    (None, true) => {
                        while entries_iter
                            .peek()
                            .is_some_and(|(k, _)| upper_key.as_ref().is_none_or(|ub| k < ub))
                        {
                            let (new_k, new_v) = entries_iter.next().expect("checked peek");
                            added_entries += 1;
                            if is_composite {
                                let pfx = composite_prefix_bytes(&new_k);
                                let matches_prev = match merged_keys.last() {
                                    Some(prev) => composite_prefix_bytes(prev) == pfx,
                                    None => prev_leaf_last_prefix.as_deref() == Some(pfx),
                                };
                                let matches_next_old = upper_key
                                    .as_ref()
                                    .is_some_and(|ub| composite_prefix_bytes(ub) == pfx);
                                if !matches_prev && !matches_next_old {
                                    added_distinct += 1;
                                }
                            } else {
                                added_distinct += 1;
                            }
                            merged_keys.push(new_k);
                            merged_values.push(new_v);
                        }
                        break;
                    }
                    (None, false) => break,
                }
            }

            if is_composite {
                if let Some(last) = merged_keys.last() {
                    prev_leaf_last_prefix = Some(composite_prefix_bytes(last).to_vec());
                }
            }

            if merged_keys.len() <= ORDER {
                self.nodes[nid] = Node::Leaf {
                    keys: NodeKeys::from_values(merged_keys),
                    values: merged_values,
                    next_leaf: OptNodeId::from_opt(old_next_leaf),
                };
            } else {
                // Split evenly into chunks of at most ORDER (targeting ~75% fill
                // so nearby future inserts do not immediately re-split).
                let total = merged_keys.len();
                let target = (ORDER * 3) / 4;
                let chunks = total.div_ceil(target).max(2);
                let chunk_size = total.div_ceil(chunks);
                debug_assert!(chunk_size <= ORDER);

                let mut key_iter = merged_keys.into_iter();
                let mut val_iter = merged_values.into_iter();
                let first_keys: Vec<Value> = key_iter.by_ref().take(chunk_size).collect();
                let first_vals: Vec<RowId> = val_iter.by_ref().take(chunk_size).collect();

                let mut tail_ids = Vec::with_capacity(chunks - 1);
                for _ in 1..chunks {
                    let ck: Vec<Value> = key_iter.by_ref().take(chunk_size).collect();
                    let cv: Vec<RowId> = val_iter.by_ref().take(chunk_size).collect();
                    if ck.is_empty() {
                        break;
                    }
                    let id = self.nodes.len();
                    self.nodes.push(Node::Leaf {
                        keys: NodeKeys::from_values(ck),
                        values: cv,
                        next_leaf: OptNodeId::NONE,
                    });
                    tail_ids.push(id);
                }

                let first_next = tail_ids.first().copied().or(old_next_leaf);
                self.nodes[nid] = Node::Leaf {
                    keys: NodeKeys::from_values(first_keys),
                    values: first_vals,
                    next_leaf: OptNodeId::from_opt(first_next),
                };
                for idx in 0..tail_ids.len() {
                    let next = tail_ids.get(idx + 1).copied().or(old_next_leaf);
                    if let Node::Leaf { next_leaf, .. } = &mut self.nodes[tail_ids[idx]] {
                        *next_leaf = OptNodeId::from_opt(next);
                    }
                }
            }

            current = old_next_leaf;
        }

        self.total_entries += added_entries;
        self.distinct_keys += added_distinct;
        self.rebuild_internal_from_leaf_chain(leftmost);
    }

    /// Compact the leaf chain starting at `leftmost` into contiguous leaf slots
    /// and rebuild balanced internal levels bottom-up with exact separators.
    fn rebuild_internal_from_leaf_chain(&mut self, leftmost: usize) {
        let mut new_nodes: Vec<Node> = Vec::with_capacity(self.nodes.len());
        let mut cur = Some(leftmost);
        while let Some(id) = cur {
            let next = match &self.nodes[id] {
                Node::Leaf { next_leaf, .. } => next_leaf.get(),
                Node::Internal { .. } => break,
            };
            let node = std::mem::replace(
                &mut self.nodes[id],
                Node::Leaf {
                    keys: NodeKeys::new_generic(),
                    values: Vec::new(),
                    next_leaf: OptNodeId::NONE,
                },
            );
            if let Node::Leaf { keys, values, .. } = node {
                if !keys.is_empty() {
                    new_nodes.push(Node::Leaf {
                        keys,
                        values,
                        next_leaf: OptNodeId::NONE,
                    });
                }
            }
            cur = next;
        }

        if new_nodes.is_empty() {
            new_nodes.push(Node::Leaf {
                keys: NodeKeys::new_int(),
                values: Vec::new(),
                next_leaf: OptNodeId::NONE,
            });
            self.nodes = new_nodes;
            self.root = 0;
            return;
        }

        let n_leaves = new_nodes.len();
        let mut level: Vec<(Value, usize)> = Vec::with_capacity(n_leaves);
        for (i, node) in new_nodes.iter_mut().enumerate() {
            if let Node::Leaf {
                keys, next_leaf, ..
            } = node
            {
                *next_leaf = if i + 1 < n_leaves {
                    OptNodeId::some(i + 1)
                } else {
                    OptNodeId::NONE
                };
                level.push((keys.get_value(0), i));
            }
        }

        while level.len() > 1 {
            let max_children = ORDER + 1;
            let groups = level.len().div_ceil(max_children);
            let per_group = level.len().div_ceil(groups);
            debug_assert!(per_group <= max_children);

            let mut next_level: Vec<(Value, usize)> = Vec::with_capacity(groups);
            let mut iter = level.into_iter();
            for _ in 0..groups {
                let mut group: Vec<(Value, usize)> = iter.by_ref().take(per_group).collect();
                if group.is_empty() {
                    break;
                }
                let first_key = group[0].0.clone();
                let mut keys = Vec::with_capacity(group.len().saturating_sub(1));
                let mut children = Vec::with_capacity(group.len());
                for (idx, (k, child_id)) in group.drain(..).enumerate() {
                    if idx > 0 {
                        keys.push(k);
                    }
                    children.push(child_id);
                }
                let internal_id = new_nodes.len();
                new_nodes.push(Node::Internal {
                    keys: NodeKeys::from_values(keys),
                    children,
                });
                next_level.push((first_key, internal_id));
            }
            level = next_level;
        }

        self.root = level[0].1;
        self.nodes = new_nodes;
    }

    /// Delete a key from the tree. Returns true if the key was found and removed.
    pub fn delete(&mut self, key: &Value) -> bool {
        // Mark dirty; see `delete_int` for the optimistic marking rationale.
        self.dirty = true;
        // Deletion does not rebalance: leaves may become underfull but the tree
        // stays valid; lookups and range scans are unaffected.
        let is_composite = self.key_kind == KeyKind::Composite;
        let mut node_id = self.root;
        let mut delete_outcome = DeletePrefixOutcome::NotApplicable;
        let removed = loop {
            let is_leaf = matches!(self.nodes[node_id], Node::Leaf { .. });
            if is_leaf {
                let mut hit = false;
                if let Node::Leaf {
                    keys,
                    values,
                    next_leaf,
                } = &mut self.nodes[node_id]
                {
                    // Mission D1: binary search the leaf for an exact match.
                    if let Ok(pos) = keys.binary_search_value(key) {
                        keys.remove(pos);
                        values.remove(pos);
                        hit = true;
                        if is_composite {
                            let target_prefix = composite_prefix_bytes(key);
                            let left_same =
                                pos > 0 && keys.composite_prefix_at(pos - 1) == target_prefix;
                            let right_same =
                                pos < keys.len() && keys.composite_prefix_at(pos) == target_prefix;
                            delete_outcome = if left_same || right_same {
                                DeletePrefixOutcome::StillPresent
                            } else if pos > 0 && pos < keys.len() {
                                DeletePrefixOutcome::Gone
                            } else if pos > 0 && pos == keys.len() {
                                match next_leaf.get() {
                                    None => DeletePrefixOutcome::Gone,
                                    Some(nid) => DeletePrefixOutcome::CheckNextLeaf(nid),
                                }
                            } else {
                                DeletePrefixOutcome::NeedTreeProbe
                            };
                        }
                    }
                }
                break hit;
            }
            match &self.nodes[node_id] {
                Node::Internal { keys, children } => {
                    // Mission D1: binary search for child descent.
                    let pos = keys.partition_point_le(key);
                    node_id = children[pos];
                }
                _ => unreachable!(),
            }
        };
        if removed {
            self.total_entries = self.total_entries.saturating_sub(1);
            // Raw: unique column index (one entry per key) drops a distinct
            // key. Composite: only when no other rid shares the value prefix.
            let distinct_gone = match self.key_kind {
                KeyKind::Raw => true,
                KeyKind::Composite => match delete_outcome {
                    DeletePrefixOutcome::StillPresent => false,
                    DeletePrefixOutcome::Gone => true,
                    DeletePrefixOutcome::CheckNextLeaf(nid) => {
                        self.first_non_empty_leaf_prefix(Some(nid))
                            != Some(composite_prefix_bytes(key))
                    }
                    DeletePrefixOutcome::NeedTreeProbe | DeletePrefixOutcome::NotApplicable => {
                        !self.composite_prefix_present(key)
                    }
                },
            };
            if distinct_gone {
                self.distinct_keys = self.distinct_keys.saturating_sub(1);
            }
        }
        removed
    }

    /// Visit a range in ascending key order without collecting matching keys.
    ///
    /// Bounds apply to the stored keys (composite keys for non-unique indexes).
    /// `checkpoint` runs before every tree node, including empty leaves, so a
    /// caller can cancel traversal even when no entries reach `visit`. Returning
    /// `Break` from `visit` stops immediately. Visitor/checkpoint errors are
    /// propagated without visiting further entries. Traversal uses constant
    /// auxiliary space and borrows keys rather than cloning them.
    pub fn try_for_each_range<E>(
        &self,
        start: Bound<&Value>,
        end: Bound<&Value>,
        checkpoint: impl FnMut() -> Result<(), E>,
        visit: impl FnMut(&Value, RowId) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        self.try_for_each_range_skip(start, end, 0, checkpoint, visit)
    }

    /// Visit a range in ascending key order, skipping the first `skip` matching
    /// entries without passing them to `visit`.
    ///
    /// Whole leaves that fall completely inside the skipped prefix are bypassed
    /// in O(1) without touching individual keys, keeping deep offsets cheap.
    /// `checkpoint` still runs before every visited tree node.
    pub fn try_for_each_range_skip<E>(
        &self,
        start: Bound<&Value>,
        end: Bound<&Value>,
        skip: usize,
        mut checkpoint: impl FnMut() -> Result<(), E>,
        mut visit: impl FnMut(&Value, RowId) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        let mut remaining_skip = skip;
        let mut node_id = self.root;
        loop {
            checkpoint()?;
            match &self.nodes[node_id] {
                Node::Internal { keys, children } => {
                    // Inclusive seeks must also find duplicates straddling
                    // leaves, including a key equal to an internal separator.
                    let pos = match start {
                        Bound::Included(value) => keys.partition_point_lt(value),
                        Bound::Excluded(value) => keys.partition_point_le(value),
                        Bound::Unbounded => 0,
                    };
                    node_id = children[pos];
                }
                Node::Leaf {
                    keys,
                    values,
                    next_leaf,
                } => {
                    if !keys.is_empty() {
                        let first = match start {
                            Bound::Unbounded => 0,
                            Bound::Included(value) => {
                                if keys.cmp_value_at(0, value).is_ge() {
                                    0
                                } else {
                                    keys.partition_point_lt(value)
                                }
                            }
                            Bound::Excluded(value) => {
                                if keys.cmp_value_at(0, value).is_gt() {
                                    0
                                } else {
                                    keys.partition_point_le(value)
                                }
                            }
                        };
                        let last_excl = match end {
                            Bound::Unbounded => keys.len(),
                            Bound::Included(value) => {
                                if keys.cmp_value_at(keys.len() - 1, value).is_le() {
                                    keys.len()
                                } else {
                                    keys.partition_point_le(value)
                                }
                            }
                            Bound::Excluded(value) => {
                                if keys.cmp_value_at(keys.len() - 1, value).is_lt() {
                                    keys.len()
                                } else {
                                    keys.partition_point_lt(value)
                                }
                            }
                        };
                        if first < last_excl {
                            let avail = last_excl - first;
                            if remaining_skip >= avail {
                                remaining_skip -= avail;
                            } else {
                                let begin = first + remaining_skip;
                                remaining_skip = 0;
                                for (offset, &rid) in values[begin..last_excl].iter().enumerate() {
                                    let index = begin + offset;
                                    if keys.with_value_at(index, |val| visit(val, rid))?.is_break()
                                    {
                                        return Ok(());
                                    }
                                }
                            }
                        }
                        if last_excl < keys.len() {
                            return Ok(());
                        }
                    }
                    match next_leaf.get() {
                        Some(next) => node_id = next,
                        None => return Ok(()),
                    }
                }
            }
        }
    }

    /// Visit a range in descending key order, skipping the first `skip`
    /// matching entries without passing them to `visit`.
    ///
    /// Bounds apply to the stored keys. Uses O(tree height) stack space and
    /// skips whole leaves whose entries all fall within `skip`. `checkpoint`
    /// runs before every visited tree node.
    pub fn try_for_each_range_rev<E>(
        &self,
        start: Bound<&Value>,
        end: Bound<&Value>,
        skip: usize,
        mut checkpoint: impl FnMut() -> Result<(), E>,
        mut visit: impl FnMut(&Value, RowId) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        let mut remaining_skip = skip;
        let _ = self.visit_range_rev_node(
            self.root,
            start,
            end,
            &mut remaining_skip,
            &mut checkpoint,
            &mut visit,
        )?;
        Ok(())
    }

    fn visit_range_rev_node<E>(
        &self,
        node_id: usize,
        start: Bound<&Value>,
        end: Bound<&Value>,
        remaining_skip: &mut usize,
        checkpoint: &mut impl FnMut() -> Result<(), E>,
        visit: &mut impl FnMut(&Value, RowId) -> Result<ControlFlow<()>, E>,
    ) -> Result<ControlFlow<()>, E> {
        checkpoint()?;
        match &self.nodes[node_id] {
            Node::Internal { keys, children } => {
                if children.is_empty() {
                    return Ok(ControlFlow::Continue(()));
                }
                let lo_child = match start {
                    Bound::Unbounded => 0,
                    Bound::Included(value) => keys.partition_point_lt(value),
                    Bound::Excluded(value) => keys.partition_point_le(value),
                };
                let hi_child = match end {
                    Bound::Unbounded => children.len() - 1,
                    Bound::Included(value) => keys.partition_point_le(value),
                    Bound::Excluded(value) => keys.partition_point_lt(value),
                };
                if lo_child > hi_child {
                    return Ok(ControlFlow::Continue(()));
                }
                for child_idx in (lo_child..=hi_child).rev() {
                    if self
                        .visit_range_rev_node(
                            children[child_idx],
                            start,
                            end,
                            remaining_skip,
                            checkpoint,
                            visit,
                        )?
                        .is_break()
                    {
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            }
            Node::Leaf { keys, values, .. } => {
                if keys.is_empty() {
                    return Ok(ControlFlow::Continue(()));
                }
                let lo = match start {
                    Bound::Unbounded => 0,
                    Bound::Included(value) => {
                        if keys.cmp_value_at(0, value).is_ge() {
                            0
                        } else {
                            keys.partition_point_lt(value)
                        }
                    }
                    Bound::Excluded(value) => {
                        if keys.cmp_value_at(0, value).is_gt() {
                            0
                        } else {
                            keys.partition_point_le(value)
                        }
                    }
                };
                if lo == keys.len() {
                    return Ok(ControlFlow::Break(()));
                }
                let hi = match end {
                    Bound::Unbounded => keys.len(),
                    Bound::Included(value) => {
                        if keys.cmp_value_at(keys.len() - 1, value).is_le() {
                            keys.len()
                        } else {
                            keys.partition_point_le(value)
                        }
                    }
                    Bound::Excluded(value) => {
                        if keys.cmp_value_at(keys.len() - 1, value).is_lt() {
                            keys.len()
                        } else {
                            keys.partition_point_lt(value)
                        }
                    }
                };
                if hi <= lo {
                    return Ok(if lo > 0 {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    });
                }
                let avail = hi - lo;
                if *remaining_skip >= avail {
                    *remaining_skip -= avail;
                    return Ok(if lo > 0 {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    });
                }
                let rev_hi = hi - *remaining_skip;
                *remaining_skip = 0;
                for index in (lo..rev_hi).rev() {
                    if keys
                        .with_value_at(index, |val| visit(val, values[index]))?
                        .is_break()
                    {
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(if lo > 0 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            }
        }
    }

    fn composite_bounds(start: Bound<&Value>, end: Bound<&Value>) -> (Bound<Value>, Bound<Value>) {
        let lo = match start {
            Bound::Included(value) => Bound::Included(Self::make_prefix_start(value)),
            Bound::Excluded(value) => Bound::Excluded(Self::make_prefix_end(value)),
            Bound::Unbounded => Bound::Unbounded,
        };
        let hi = match end {
            Bound::Included(value) => Bound::Included(Self::make_prefix_end(value)),
            Bound::Excluded(value) => Bound::Excluded(Self::make_prefix_start(value)),
            Bound::Unbounded => Bound::Unbounded,
        };
        (lo, hi)
    }

    /// Visit a non-unique composite index range in ascending `(column_value,
    /// rid)` order, skipping the first `skip` matching entries.
    ///
    /// Callers must only invoke this on order-preserving composite key types
    /// (`Int`, `DateTime`, `Float`, `Bool`, v3 `Str`, `Uuid`); `Bytes` and
    /// `Json` are length-prefixed in composite keys and are not ordered by
    /// `Value::Ord`. Each visit receives the encoded value-prefix bytes
    /// (excluding the trailing 8-byte rid) and the row's `RowId`.
    pub fn try_for_each_composite_range_skip<E>(
        &self,
        start: Bound<&Value>,
        end: Bound<&Value>,
        skip: usize,
        checkpoint: impl FnMut() -> Result<(), E>,
        mut visit: impl FnMut(&[u8], RowId) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        let (lo, hi) = Self::composite_bounds(start, end);
        self.try_for_each_range_skip(lo.as_ref(), hi.as_ref(), skip, checkpoint, |key, rid| {
            visit(composite_prefix_bytes(key), rid)
        })
    }

    /// Visit a non-unique composite index range in descending `(column_value,
    /// rid)` order.
    ///
    /// Entries sharing an equal column value arrive in descending `RowId`
    /// order; callers needing stable ascending `RowId` tie-breaking group by
    /// the borrowed prefix bytes and flush each group backwards. See
    /// [`Self::try_for_each_composite_range_skip`] for type requirements.
    pub fn try_for_each_composite_range_rev<E>(
        &self,
        start: Bound<&Value>,
        end: Bound<&Value>,
        checkpoint: impl FnMut() -> Result<(), E>,
        mut visit: impl FnMut(&[u8], RowId) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        let (lo, hi) = Self::composite_bounds(start, end);
        self.try_for_each_range_rev(lo.as_ref(), hi.as_ref(), 0, checkpoint, |key, rid| {
            visit(composite_prefix_bytes(key), rid)
        })
    }

    /// Range scan: returns all (key, rid) pairs where start <= key <= end.
    pub fn range<'a>(
        &'a self,
        start: &Value,
        end: &Value,
    ) -> impl Iterator<Item = (Value, RowId)> + 'a {
        // Find the leaf containing `start`
        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            // Mission D1: binary search for child descent.
            let pos = keys.partition_point_le(start);
            node_id = children[pos];
        }

        // Walk leaf chain collecting results
        let end = end.clone();
        let start = start.clone();
        let mut results = Vec::new();
        let mut current = Some(node_id);
        while let Some(nid) = current {
            match &self.nodes[nid] {
                Node::Leaf {
                    keys,
                    values,
                    next_leaf,
                } => {
                    let mut done = false;
                    for (i, &rid) in values.iter().enumerate() {
                        if keys.cmp_value_at(i, &end).is_gt() {
                            done = true;
                            break;
                        }
                        if keys.cmp_value_at(i, &start).is_ge() {
                            results.push((keys.get_value(i), rid));
                        }
                    }
                    if done {
                        break;
                    }
                    current = next_leaf.get();
                }
                _ => break,
            }
        }
        results.into_iter()
    }

    /// Range scan from `start` to the end of the tree (start <= key).
    pub fn range_from(&self, start: &Value) -> Vec<(Value, RowId)> {
        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            let pos = keys.partition_point_le(start);
            node_id = children[pos];
        }
        let start = start.clone();
        let mut results = Vec::new();
        let mut current = Some(node_id);
        while let Some(nid) = current {
            match &self.nodes[nid] {
                Node::Leaf {
                    keys,
                    values,
                    next_leaf,
                } => {
                    for (i, &rid) in values.iter().enumerate() {
                        if keys.cmp_value_at(i, &start).is_ge() {
                            results.push((keys.get_value(i), rid));
                        }
                    }
                    current = next_leaf.get();
                }
                _ => break,
            }
        }
        results
    }

    /// Range scan from the beginning of the tree to `end` (key <= end).
    pub fn range_to(&self, end: &Value) -> Vec<(Value, RowId)> {
        // Find the leftmost leaf.
        let mut node_id = self.root;
        while let Node::Internal { children, .. } = &self.nodes[node_id] {
            node_id = children[0];
        }
        let end = end.clone();
        let mut results = Vec::new();
        let mut current = Some(node_id);
        while let Some(nid) = current {
            match &self.nodes[nid] {
                Node::Leaf {
                    keys,
                    values,
                    next_leaf,
                } => {
                    let mut done = false;
                    for (i, &rid) in values.iter().enumerate() {
                        if keys.cmp_value_at(i, &end).is_gt() {
                            done = true;
                            break;
                        }
                        results.push((keys.get_value(i), rid));
                    }
                    if done {
                        break;
                    }
                    current = next_leaf.get();
                }
                _ => break,
            }
        }
        results
    }

    // ─── Non-unique index support ─────────────────────────────────────────
    //
    // Secondary indexes on non-unique columns (e.g. `dept`) use the
    // "composite key" pattern: the stored key is `(column_value, row_id)`
    // so every entry is unique even when many rows share the same column
    // value. This is how SQLite, InnoDB, and MongoDB handle non-unique
    // indexes.
    //
    // The RowId is encoded as `Value::Int((page_id as i64) << 16 | slot_index as i64)`.
    // This gives a total order that is compatible with Value::Ord and
    // survives round-tripping through the on-disk format unchanged.

    /// Build a composite key: `[column_value, rid_as_int]`. The B+ tree
    /// treats this 2-element sequence as a single `Value::Bytes` blob
    /// whose `Ord` implementation naturally sorts by column value first,
    /// then by RowId.
    ///
    /// Encoding: type_tag(1) + column_value_bytes + rid_i64(8).
    /// We use a `Value::Bytes` wrapper so the existing `Value::Ord` gives
    /// us lexicographic byte comparison, which matches the intended
    /// (column_value, rid) sort order for same-type keys.
    ///
    /// Encode a column value into `buf` for a composite non-unique key, up to
    /// but not including the trailing 8-byte rid. Shared by
    /// [`BTree::make_composite_key`], [`BTree::make_prefix_start`], and
    /// [`BTree::make_prefix_end`] so the three encodings can never drift apart.
    ///
    /// NUL safety (v3): a `Str` value is written with order-preserving escaping
    /// (see [`encode_str_escaped`]) so that no value's encoding is a byte
    /// prefix of another's. That prefix-freeness is what makes each value's
    /// composite-key range `[value|rid_min, value|rid_max]` disjoint, even when
    /// a value contains an embedded NUL (`"A\0"`); before v3 the bare-0x00
    /// terminator let the raw rid suffix bridge `"A"` and `"A\0"`, returning
    /// wrong rows.
    ///
    /// Bytes/Json are length-prefixed (`u32` big-endian length + raw bytes),
    /// which is already self-delimiting and therefore prefix-free, so they never
    /// had the embedded-NUL ambiguity and are unchanged. (Length-prefixing is
    /// not order-preserving across differing lengths, so Bytes/Json range scans
    /// across distinct values are not ordered; equality lookup, which only needs
    /// disjoint ranges, is correct. Str keeps the escape encoding precisely
    /// because it must preserve value order for range scans.)
    ///
    /// No decoder unescapes these bytes back into a value: the only readers of a
    /// composite key are [`BTree::rid_from_composite`] (last 8 bytes, never
    /// escaped) and [`composite_prefix_bytes`] (everything but the last 8 bytes,
    /// compared byte-for-byte), both of which are escaping-agnostic.
    fn encode_composite_value(buf: &mut Vec<u8>, col_val: &Value) {
        // Type tag so equal-typed keys compare within one lane.
        buf.push(col_val.type_id() as u8);
        match col_val {
            Value::Int(i) => {
                // Big-endian with sign-flip so byte comparison matches i64 order.
                let flipped = (*i as u64) ^ (1u64 << 63);
                buf.extend_from_slice(&flipped.to_be_bytes());
            }
            Value::Float(f) => {
                let bits = f.to_bits();
                let ordered = if bits >> 63 == 1 {
                    !bits
                } else {
                    bits ^ (1u64 << 63)
                };
                buf.extend_from_slice(&ordered.to_be_bytes());
            }
            Value::Bool(b) => buf.push(if *b { 1 } else { 0 }),
            Value::Str(s) => encode_str_escaped(buf, s.as_bytes()),
            Value::DateTime(t) => {
                let flipped = (*t as u64) ^ (1u64 << 63);
                buf.extend_from_slice(&flipped.to_be_bytes());
            }
            Value::Uuid(u) => buf.extend_from_slice(u),
            Value::Bytes(b) => {
                buf.extend_from_slice(&(b.len() as u32).to_be_bytes());
                buf.extend_from_slice(b);
            }
            // Json keys are not produced by the column-index mechanism (path
            // indexes extract scalars), but encode reversibly like Bytes so no
            // key path can panic on a Json value.
            Value::Json(b) => {
                buf.extend_from_slice(&(b.len() as u32).to_be_bytes());
                buf.extend_from_slice(b);
            }
            Value::Empty => {}
        }
    }

    pub(crate) fn make_composite_key(col_val: &Value, rid: RowId) -> Value {
        let mut buf = Vec::with_capacity(32);
        Self::encode_composite_value(&mut buf, col_val);
        // Append RowId as big-endian u64 so it sorts correctly.
        let rid_bits = ((rid.page_id as u64) << 16) | rid.slot_index as u64;
        buf.extend_from_slice(&rid_bits.to_be_bytes());
        Value::Bytes(buf)
    }

    /// Build a prefix key for scanning: everything before the RowId suffix.
    fn make_prefix_start(col_val: &Value) -> Value {
        let mut buf = Vec::with_capacity(32);
        Self::encode_composite_value(&mut buf, col_val);
        // Append the smallest possible RowId (all zeros).
        buf.extend_from_slice(&0u64.to_be_bytes());
        Value::Bytes(buf)
    }

    /// Build the upper bound prefix for scanning: same column value but
    /// with the maximum possible RowId appended.
    fn make_prefix_end(col_val: &Value) -> Value {
        let mut buf = Vec::with_capacity(32);
        Self::encode_composite_value(&mut buf, col_val);
        // Append the largest possible RowId.
        buf.extend_from_slice(&u64::MAX.to_be_bytes());
        Value::Bytes(buf)
    }

    /// Insert into a non-unique secondary index by reference (avoids cloning
    /// `Str`/`Bytes` values before encoding the composite key).
    pub fn insert_non_unique_ref(&mut self, col_val: &Value, rid: RowId) {
        self.key_kind = KeyKind::Composite;
        if self.format_version < BTREE_VERSION {
            self.format_version = BTREE_VERSION;
        }
        let composite = Self::make_composite_key(col_val, rid);
        self.insert(composite, rid);
    }

    /// Insert into a non-unique secondary index. The key stored in the
    /// tree is `make_composite_key(col_val, rid)`, which is unique even
    /// when many rows share the same `col_val`.
    pub fn insert_non_unique(&mut self, col_val: Value, rid: RowId) {
        self.insert_non_unique_ref(&col_val, rid);
    }

    /// Int-specialized variant of `insert_non_unique`. Still builds a
    /// composite key (as Bytes), so this routes through the generic
    /// `insert` — the int fast path only applies to keys that are
    /// literally `Value::Int`, not `Value::Bytes`.
    pub fn insert_non_unique_int(&mut self, col_val: i64, rid: RowId) {
        self.insert_non_unique(Value::Int(col_val), rid);
    }

    /// Look up all RowIds matching a column value in a non-unique
    /// secondary index. Binary-searches the composite-key range
    /// `[make_prefix_start(col_val), make_prefix_end(col_val)]` and reads
    /// RowIds straight from leaf value slots without cloning composite keys.
    pub fn lookup_prefix(&self, col_val: &Value) -> Vec<RowId> {
        let start = Self::make_prefix_start(col_val);
        let end = Self::make_prefix_end(col_val);
        self.collect_rids_in_bounds(Bound::Included(&start), Bound::Included(&end))
    }

    /// Int-specialized variant of `lookup_prefix`.
    pub fn lookup_prefix_int(&self, col_val: i64) -> Vec<RowId> {
        self.lookup_prefix(&Value::Int(col_val))
    }

    /// Count entries whose non-unique composite value-prefix equals `col_val`,
    /// stopping once `cap` matches are seen (the return value never exceeds
    /// `cap`). Allocation-free leaf walk mirroring `lookup_prefix`; the planner's
    /// skew guard uses it to detect a hot literal in `O(min(count, cap))` without
    /// materialising the (possibly huge) RowId list.
    pub fn count_prefix_capped(&self, col_val: &Value, cap: usize) -> usize {
        let start = Self::make_prefix_start(col_val);
        let end = Self::make_prefix_end(col_val);
        self.count_range_capped(&start, &end, cap)
    }

    /// Count entries whose raw key equals `key`, capped at `cap`. Mirrors
    /// `lookup_all` for unique / expression (raw-key) trees, where equal keys
    /// repeat physically along the leaf chain.
    pub fn count_key_capped(&self, key: &Value, cap: usize) -> usize {
        self.count_range_capped(key, key, cap)
    }

    /// Shared allocation-free counter for `count_prefix_capped` /
    /// `count_key_capped`: descend to the leaf holding the first key `>= start`,
    /// then walk the leaf chain counting keys in `[start, end]`, stopping as soon
    /// as `cap` is reached. Never clones a key or allocates.
    fn count_range_capped(&self, start: &Value, end: &Value, cap: usize) -> usize {
        if cap == 0 || start > end {
            return 0;
        }
        let mut node_id = self.root;
        while let Node::Internal { keys, children } = &self.nodes[node_id] {
            let pos = keys.partition_point_lt(start);
            node_id = children[pos];
        }
        let mut count = 0usize;
        let mut current = Some(node_id);
        while let Some(nid) = current {
            match &self.nodes[nid] {
                Node::Leaf {
                    keys, next_leaf, ..
                } => {
                    let lo = keys.partition_point_lt(start);
                    let hi = keys.partition_point_le(end);
                    if hi > lo {
                        count = count.saturating_add(hi - lo);
                        if count >= cap {
                            return cap;
                        }
                    }
                    if hi < keys.len() {
                        return count;
                    }
                    current = next_leaf.get();
                }
                _ => break,
            }
        }
        count
    }

    /// Range scan over a NON-unique index: return RowIds for all entries
    /// whose column value lies in [start, end] (inclusive; pass None for
    /// an unbounded side). Composite-key bounds reuse the prefix encoding:
    /// (start, RowId::MIN) .. (end, RowId::MAX). The caller is expected to
    /// recheck exclusive bounds against the decoded row.
    pub fn range_rids(&self, start: Option<&Value>, end: Option<&Value>) -> Vec<RowId> {
        let lo_val = start.map(Self::make_prefix_start);
        let hi_val = end.map(Self::make_prefix_end);
        let lo = lo_val.as_ref().map_or(Bound::Unbounded, Bound::Included);
        let hi = hi_val.as_ref().map_or(Bound::Unbounded, Bound::Included);
        self.collect_rids_in_bounds(lo, hi)
    }

    /// Delete a specific (col_val, rid) entry from a non-unique
    /// secondary index.
    pub fn delete_non_unique(&mut self, col_val: &Value, rid: RowId) -> bool {
        // Ensure `delete` counts distinct keys by value prefix.
        self.key_kind = KeyKind::Composite;
        let composite = Self::make_composite_key(col_val, rid);
        self.delete(&composite)
    }

    /// Int-specialized variant of `delete_non_unique`.
    pub fn delete_non_unique_int(&mut self, col_val: i64, rid: RowId) -> bool {
        self.delete_non_unique(&Value::Int(col_val), rid)
    }

    /// Number of entries in the tree.
    pub fn len(&self) -> usize {
        let mut count = 0;
        let mut node_id = self.root;
        // Find leftmost leaf
        while let Node::Internal { children, .. } = &self.nodes[node_id] {
            node_id = children[0];
        }
        // Walk leaf chain
        let mut current = Some(node_id);
        while let Some(nid) = current {
            match &self.nodes[nid] {
                Node::Leaf {
                    keys, next_leaf, ..
                } => {
                    count += keys.len();
                    current = next_leaf.get();
                }
                _ => break,
            }
        }
        count
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Mission 3: the on-disk file this tree is backed by. Callers (Table
    /// lifecycle) use this to know where to write when they call
    /// `save`/`save_to_path`.
    pub fn file_path(&self) -> &Path {
        &self.path
    }

    /// Persist the tree to its backing file atomically. Writes to a
    /// sibling `.tmp` path then renames over the target, matching the
    /// catalog's persist strategy.
    pub fn save(&mut self) -> io::Result<()> {
        // Checkpoint-time heal: recompute both counters from the leaf chain in
        // the current `key_kind`. Incremental maintenance keeps them exact, so
        // this is a belt-and-braces invariant that caps any future drift at one
        // checkpoint interval for a long-lived process. `save_to` walks every
        // key anyway, so the extra pass is free.
        self.recount();
        let path = self.path.clone();
        self.save_to(&path)?;
        self.dirty = false;
        Ok(())
    }

    /// Blocker B3: persist the tree only if it has been mutated since
    /// the last successful `save` / `save_if_dirty`. Wired into
    /// [`crate::catalog::Catalog::checkpoint`] and its `Drop` impl so
    /// the write cost is paid at most once per checkpoint instead of
    /// once per insert/update/delete on the hot path.
    pub fn save_if_dirty(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.save()
    }

    /// Is there unflushed work in this tree? Exposed for tests + the
    /// `Table::rebuild_dirty_indexes_from_heap` recovery path.
    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Force the dirty flag. Used by crash-recovery paths that know
    /// the in-memory tree may lag the heap (e.g. after WAL replay).
    #[inline]
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Clear the dirty flag *without* persisting, so the next
    /// `save_if_dirty` becomes a no-op. Used by ROLLBACK: the catalog
    /// about to be dropped holds uncommitted, in-memory index mutations
    /// that must NOT reach disk via the drop-time checkpoint. The live
    /// tree is re-loaded from the (clean) on-disk `.idx` by the freshly
    /// opened replacement catalog, so discarding the flag here is exactly
    /// what reverts the rolled-back index writes.
    #[inline]
    pub fn discard_dirty(&mut self) {
        self.dirty = false;
    }

    /// Persist the tree to an arbitrary path. Primarily used by tests
    /// and by the create-index rebuild path, which wants to write the
    /// file at a location supplied by the caller. Does NOT update
    /// `self.path` or the dirty flag.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let mut buf: Vec<u8> = Vec::with_capacity(64 + 32 * self.nodes.len());
        buf.extend_from_slice(BTREE_MAGIC);
        buf.extend_from_slice(&self.format_version.to_le_bytes());
        buf.extend_from_slice(&(self.root as u32).to_le_bytes());
        buf.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        for node in &self.nodes {
            match node {
                Node::Internal { keys, children } => {
                    buf.push(NODE_TAG_INTERNAL);
                    buf.extend_from_slice(&(keys.len() as u32).to_le_bytes());
                    keys.write_all(&mut buf);
                    buf.extend_from_slice(&(children.len() as u32).to_le_bytes());
                    for &c in children {
                        buf.extend_from_slice(&(c as u32).to_le_bytes());
                    }
                }
                Node::Leaf {
                    keys,
                    values,
                    next_leaf,
                } => {
                    buf.push(NODE_TAG_LEAF);
                    buf.extend_from_slice(&(keys.len() as u32).to_le_bytes());
                    keys.write_all(&mut buf);
                    // values align 1:1 with keys, so we don't repeat the
                    // count — caller reads `n_keys` rids.
                    for rid in values {
                        buf.extend_from_slice(&rid.page_id.to_le_bytes());
                        buf.extend_from_slice(&rid.slot_index.to_le_bytes());
                    }
                    match next_leaf.get() {
                        Some(nid) => {
                            buf.push(1);
                            buf.extend_from_slice(&(nid as u32).to_le_bytes());
                        }
                        None => {
                            buf.push(0);
                        }
                    }
                }
            }
        }
        // v1 trees (unique column indexes, still a current writer version)
        // persist without the empty_rids section; v2+ trees (expression
        // indexes since v0.13.0, non-unique column indexes at v3 since
        // v0.16.0) append it. See docs/FORMAT.md.
        if self.format_version >= 2 {
            buf.extend_from_slice(&(self.empty_rids.len() as u32).to_le_bytes());
            for rid in &self.empty_rids {
                buf.extend_from_slice(&rid.page_id.to_le_bytes());
                buf.extend_from_slice(&rid.slot_index.to_le_bytes());
            }
        }

        // Append CRC32 checksum as the last 4 bytes of the serialized data.
        let mut hasher = Crc32Hasher::new();
        hasher.update(&buf);
        let checksum = hasher.finalize();
        buf.extend_from_slice(&checksum.to_le_bytes());

        // Atomic write: sibling .tmp then rename. Mirrors the catalog's
        // persist strategy so a crash between write and rename leaves
        // the old file intact.
        let mut tmp = path.to_path_buf();
        let tmp_name = match path.file_name() {
            Some(n) => {
                let mut s = n.to_os_string();
                s.push(".tmp");
                s
            }
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "btree path has no file name",
                ))
            }
        };
        tmp.set_file_name(tmp_name);

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let mut f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(&buf)?;
        f.sync_data()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Reload a tree from disk. The returned tree's `path` is set to the
    /// supplied path so subsequent `save()` calls hit the same file.
    ///
    /// Guards against corrupted or maliciously large files without capping
    /// the size of a valid index (ENG-9327: a fixed 512 MiB cap here once made
    /// a large table's database refuse to open). A file over
    /// [`STREAMING_CHECKSUM_THRESHOLD`] has its CRC32 trailer verified in a
    /// constant-memory streaming pass before a buffer the size of the file is
    /// allocated, so a large file PowDB did not write (garbage, truncated, or
    /// a corrupted size) is refused without being read into memory. Node
    /// counts above 10 million are rejected, and serialized counts must fit
    /// the remaining bytes before they can reserve vector capacity.
    pub fn load(path: &Path) -> io::Result<Self> {
        let mut f = fs::File::open(path)?;
        let file_size = f.metadata()?.len();
        if file_size > STREAMING_CHECKSUM_THRESHOLD {
            verify_file_checksum(&mut f, file_size)?;
            f.seek(SeekFrom::Start(0))?;
        }
        // `File::read_to_end` reserves the file size fallibly, so a valid
        // file too large for this machine's memory is an `OutOfMemory` error
        // rather than an abort.
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;

        // Verify CRC32 checksum (last 4 bytes of file) over the bytes actually
        // parsed, even after a streaming pass: the file may have changed since.
        if buf.len() < MIN_BTREE_FILE_LEN {
            return Err(too_short_error());
        }
        let data_len = buf.len() - 4;
        let stored_crc = u32::from_le_bytes([
            buf[data_len],
            buf[data_len + 1],
            buf[data_len + 2],
            buf[data_len + 3],
        ]);
        let mut hasher = Crc32Hasher::new();
        hasher.update(&buf[..data_len]);
        let computed_crc = hasher.finalize();
        if stored_crc != computed_crc {
            return Err(checksum_mismatch_error(stored_crc, computed_crc));
        }
        // Trim the checksum bytes so the rest of deserialization works unchanged.
        buf.truncate(data_len);

        let mut pos = 0usize;
        if buf.len() < 14 || &buf[0..4] != BTREE_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad btree magic",
            ));
        }
        pos += 4;
        let version = read_u16(&buf, &mut pos)?;
        if version == 0 || version > BTREE_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported btree version: {version}"),
            ));
        }
        let root = read_u32(&buf, &mut pos)? as usize;
        let n_nodes = read_u32(&buf, &mut pos)? as usize;

        if n_nodes > 10_000_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("btree file corrupt: unreasonable node count {n_nodes} (limit 10M)"),
            ));
        }

        // Even an empty leaf needs a tag, key count and next-leaf flag.
        check_serialized_count(n_nodes, 6, buf.len() - pos, "node")?;
        let mut nodes: Vec<Node> = Vec::with_capacity(n_nodes);
        for _ in 0..n_nodes {
            let tag = read_u8(&buf, &mut pos)?;
            match tag {
                NODE_TAG_INTERNAL => {
                    let n_keys = read_u32(&buf, &mut pos)? as usize;
                    // Every Value has at least a type tag. Reserve space for
                    // the child-count field as well; do not impose a new order
                    // or fanout restriction on previously valid files.
                    check_serialized_count(
                        n_keys,
                        1,
                        (buf.len() - pos).saturating_sub(4),
                        "internal key",
                    )?;
                    let keys = NodeKeys::read_from_buf(&buf, &mut pos, n_keys)?;
                    let n_children = read_u32(&buf, &mut pos)? as usize;
                    check_serialized_count(n_children, 4, buf.len() - pos, "child")?;
                    let mut children = Vec::with_capacity(n_children);
                    for _ in 0..n_children {
                        children.push(read_u32(&buf, &mut pos)? as usize);
                    }
                    nodes.push(Node::Internal { keys, children });
                }
                NODE_TAG_LEAF => {
                    let n_keys = read_u32(&buf, &mut pos)? as usize;
                    // A key's tag plus its six-byte RID, then the next flag.
                    check_serialized_count(
                        n_keys,
                        7,
                        (buf.len() - pos).saturating_sub(1),
                        "leaf key",
                    )?;
                    let keys = NodeKeys::read_from_buf(&buf, &mut pos, n_keys)?;
                    let mut values = Vec::with_capacity(n_keys);
                    for _ in 0..n_keys {
                        let page_id = read_u32(&buf, &mut pos)?;
                        let slot_index = read_u16(&buf, &mut pos)?;
                        values.push(RowId {
                            page_id,
                            slot_index,
                        });
                    }
                    let has_next = read_u8(&buf, &mut pos)? != 0;
                    let next_leaf = if has_next {
                        let raw = read_u32(&buf, &mut pos)?;
                        if raw as usize >= n_nodes {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("btree next_leaf index {raw} out of range ({n_nodes})"),
                            ));
                        }
                        OptNodeId::some(raw as usize)
                    } else {
                        OptNodeId::NONE
                    };
                    nodes.push(Node::Leaf {
                        keys,
                        values,
                        next_leaf,
                    });
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unknown btree node tag: {other}"),
                    ));
                }
            }
        }

        // Legacy read branch: v1 files (the only version before v0.13.0, and
        // still written today for unique column indexes) carry no empty_rids
        // side list. The v1 path is not removable while unique column indexes
        // write v1. A v1/v2 NON-unique column index is legacy since v0.16.0
        // and is rebuilt from the heap on open (see `Table::open`); per the
        // docs/FORMAT.md support policy that rebuild path may be removed in
        // v0.20.0 at the earliest.
        let mut empty_rids = Vec::new();
        if version >= 2 {
            let count = read_u32(&buf, &mut pos)? as usize;
            if count > (buf.len().saturating_sub(pos)) / 6 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "btree empty RID count exceeds remaining file size",
                ));
            }
            empty_rids.reserve(count);
            for _ in 0..count {
                empty_rids.push(RowId {
                    page_id: read_u32(&buf, &mut pos)?,
                    slot_index: read_u16(&buf, &mut pos)?,
                });
            }
            if empty_rids.windows(2).any(|pair| {
                (pair[0].page_id, pair[0].slot_index) >= (pair[1].page_id, pair[1].slot_index)
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "btree empty RID side set is not strictly ordered",
                ));
            }
        }
        if pos != buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "btree file has trailing bytes",
            ));
        }

        if root >= nodes.len() && !nodes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "btree root index out of range",
            ));
        }

        let mut tree = BTree {
            nodes,
            root,
            path: path.to_path_buf(),
            // Loaded tree matches its backing file exactly.
            dirty: false,
            format_version: version,
            empty_rids,
            total_entries: 0,
            distinct_keys: 0,
            // Load cannot tell a unique/expression (Raw) tree from a
            // non-unique composite one from the bytes alone. Count in Raw
            // mode; a non-unique column index caller invokes `mark_composite`
            // to switch and recount by value prefix.
            key_kind: KeyKind::Raw,
        };
        tree.recount();
        Ok(tree)
    }
}

/// Minimum: 4 magic + 2 version + 4 root + 4 n_nodes + 4 crc = 18.
const MIN_BTREE_FILE_LEN: usize = 18;

/// Index files larger than this are checksummed by [`verify_file_checksum`]
/// before `BTree::load` reads them into memory. Smaller files are read first
/// and checked in memory, as they always were: allocating one of them before
/// the check is harmless, and the extra pass (about a fifth of load time)
/// stays off the common open path.
const STREAMING_CHECKSUM_THRESHOLD: u64 = 64 * 1024 * 1024;

/// Read size of [`verify_file_checksum`]'s streaming pass.
const CHECKSUM_CHUNK_LEN: usize = 64 * 1024;

fn too_short_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "btree file too short to contain header + checksum",
    )
}

fn checksum_mismatch_error(stored_crc: u32, computed_crc: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "btree CRC32 checksum mismatch: stored {stored_crc:#010x}, computed {computed_crc:#010x}"
        ),
    )
}

/// Verify the CRC32 trailer of a `file_size`-byte index file by streaming it
/// through a fixed-size chunk, so a file that does not match its own checksum
/// is refused before `BTree::load` allocates a buffer the size of the file.
/// Every file `save_to` writes passes, so this never refuses a valid index.
fn verify_file_checksum(f: &mut fs::File, file_size: u64) -> io::Result<()> {
    if file_size < MIN_BTREE_FILE_LEN as u64 {
        return Err(too_short_error());
    }
    let mut remaining = file_size - 4;
    // Both mins are at most CHECKSUM_CHUNK_LEN, so the casts cannot truncate.
    let mut chunk = vec![0u8; remaining.min(CHECKSUM_CHUNK_LEN as u64) as usize];
    let mut hasher = Crc32Hasher::new();
    while remaining > 0 {
        let n = remaining.min(chunk.len() as u64) as usize;
        f.read_exact(&mut chunk[..n])?;
        hasher.update(&chunk[..n]);
        remaining -= n as u64;
    }
    let mut stored = [0u8; 4];
    f.read_exact(&mut stored)?;
    let stored_crc = u32::from_le_bytes(stored);
    let computed_crc = hasher.finalize();
    if stored_crc != computed_crc {
        return Err(checksum_mismatch_error(stored_crc, computed_crc));
    }
    Ok(())
}

fn check_serialized_count(
    count: usize,
    minimum_bytes: usize,
    remaining: usize,
    name: &str,
) -> io::Result<()> {
    // Division avoids multiplying an untrusted count (and overflowing) before
    // validation. This bounds eager reservations by the actual encoded input;
    // it is not a process-wide memory allowance for otherwise valid files.
    if count > remaining / minimum_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("btree {name} count exceeds remaining file size"),
        ));
    }
    Ok(())
}

#[derive(Default)]
struct ReverseKeyGroup {
    current_key: Option<Value>,
    rids: VecDeque<RowId>,
    peak: usize,
}

/// Reverse tree traversal visits equal-key entries in reverse RID order. Flush
/// each complete key group backwards so descending ORDER BY reverses keys but
/// preserves the same stable scan/RID order as the generic sort within ties.
fn flush_reverse_key_group(
    reverse_group: &mut VecDeque<RowId>,
    remaining_offset: &mut usize,
    limit: usize,
    result: &mut Vec<RowId>,
) -> bool {
    while let Some(rid) = reverse_group.pop_back() {
        if *remaining_offset > 0 {
            *remaining_offset -= 1;
        } else {
            result.push(rid);
            if result.len() == limit {
                return true;
            }
        }
    }
    false
}

// ─── on-disk value encoding ────────────────────────────────────────────────

fn write_value(buf: &mut Vec<u8>, v: &Value) {
    buf.push(v.type_id() as u8);
    match v {
        Value::Int(i) => buf.extend_from_slice(&i.to_le_bytes()),
        Value::Float(f) => buf.extend_from_slice(&f.to_le_bytes()),
        Value::Bool(b) => buf.push(if *b { 1 } else { 0 }),
        Value::Str(s) => {
            let bytes = s.as_bytes();
            buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            buf.extend_from_slice(bytes);
        }
        Value::DateTime(t) => buf.extend_from_slice(&t.to_le_bytes()),
        Value::Uuid(u) => buf.extend_from_slice(u),
        Value::Bytes(b) => {
            buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
            buf.extend_from_slice(b);
        }
        Value::Json(b) => {
            buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
            buf.extend_from_slice(b);
        }
        Value::Empty => {}
    }
}

fn read_value(buf: &[u8], pos: &mut usize) -> io::Result<Value> {
    let tag = read_u8(buf, pos)?;
    let type_id = type_id_from_u8(tag)?;
    match type_id {
        TypeId::Int => {
            let v = read_i64(buf, pos)?;
            Ok(Value::Int(v))
        }
        TypeId::Float => {
            let raw = read_u64(buf, pos)?;
            Ok(Value::Float(f64::from_bits(raw)))
        }
        TypeId::Bool => {
            let b = read_u8(buf, pos)?;
            Ok(Value::Bool(b != 0))
        }
        TypeId::Str => {
            let n = read_u32(buf, pos)? as usize;
            if n > buf.len().saturating_sub(*pos) {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated btree str",
                ));
            }
            let s = std::str::from_utf8(&buf[*pos..*pos + n])
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 in btree str"))?
                .to_string();
            *pos += n;
            Ok(Value::Str(s))
        }
        TypeId::DateTime => {
            let v = read_i64(buf, pos)?;
            Ok(Value::DateTime(v))
        }
        TypeId::Uuid => {
            if *pos + 16 > buf.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated btree uuid",
                ));
            }
            let mut u = [0u8; 16];
            u.copy_from_slice(&buf[*pos..*pos + 16]);
            *pos += 16;
            Ok(Value::Uuid(u))
        }
        TypeId::Bytes => {
            let n = read_u32(buf, pos)? as usize;
            if n > buf.len().saturating_sub(*pos) {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated btree bytes",
                ));
            }
            let v = buf[*pos..*pos + n].to_vec();
            *pos += n;
            Ok(Value::Bytes(v))
        }
        TypeId::Json => {
            let n = read_u32(buf, pos)? as usize;
            if n > buf.len().saturating_sub(*pos) {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated btree json",
                ));
            }
            let v = buf[*pos..*pos + n].to_vec();
            *pos += n;
            Ok(Value::Json(v.into()))
        }
        TypeId::Empty => Ok(Value::Empty),
    }
}

fn type_id_from_u8(v: u8) -> io::Result<TypeId> {
    match v {
        0 => Ok(TypeId::Empty),
        1 => Ok(TypeId::Int),
        2 => Ok(TypeId::Float),
        3 => Ok(TypeId::Bool),
        4 => Ok(TypeId::Str),
        5 => Ok(TypeId::DateTime),
        6 => Ok(TypeId::Uuid),
        7 => Ok(TypeId::Bytes),
        8 => Ok(TypeId::Json),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown btree value tag: {other}"),
        )),
    }
}

fn read_u8(buf: &[u8], pos: &mut usize) -> io::Result<u8> {
    if *pos >= buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated btree",
        ));
    }
    let v = buf[*pos];
    *pos += 1;
    Ok(v)
}
fn read_u16(buf: &[u8], pos: &mut usize) -> io::Result<u16> {
    if *pos + 2 > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated btree",
        ));
    }
    let v = u16::from_le_bytes(
        buf[*pos..*pos + 2]
            .try_into()
            .unwrap_or_else(|_| unreachable!()),
    );
    *pos += 2;
    Ok(v)
}
fn read_u32(buf: &[u8], pos: &mut usize) -> io::Result<u32> {
    if *pos + 4 > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated btree",
        ));
    }
    let v = u32::from_le_bytes(
        buf[*pos..*pos + 4]
            .try_into()
            .unwrap_or_else(|_| unreachable!()),
    );
    *pos += 4;
    Ok(v)
}
fn read_u64(buf: &[u8], pos: &mut usize) -> io::Result<u64> {
    if *pos + 8 > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated btree",
        ));
    }
    let v = u64::from_le_bytes(
        buf[*pos..*pos + 8]
            .try_into()
            .unwrap_or_else(|_| unreachable!()),
    );
    *pos += 8;
    Ok(v)
}
fn read_i64(buf: &[u8], pos: &mut usize) -> io::Result<i64> {
    Ok(read_u64(buf, pos)? as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_btree(name: &str) -> BTree {
        let path = std::env::temp_dir().join(format!("powdb_btree_{name}_{}", std::process::id()));
        BTree::create(&path).unwrap()
    }

    #[test]
    fn test_insert_and_lookup() {
        let mut bt = temp_btree("basic");
        let rid = RowId {
            page_id: 1,
            slot_index: 0,
        };
        bt.insert(Value::Int(42), rid);
        assert_eq!(bt.lookup(&Value::Int(42)), Some(rid));
        assert_eq!(bt.lookup(&Value::Int(99)), None);
    }

    #[test]
    fn test_many_inserts_and_lookups() {
        let mut bt = temp_btree("many");
        for i in 0..1000 {
            bt.insert(
                Value::Int(i),
                RowId {
                    page_id: (i / 100) as u32,
                    slot_index: (i % 100) as u16,
                },
            );
        }
        assert_eq!(bt.len(), 1000);
        for i in 0..1000 {
            let rid = bt
                .lookup(&Value::Int(i))
                .unwrap_or_else(|| panic!("key {i} missing"));
            assert_eq!(rid.page_id, (i / 100) as u32);
            assert_eq!(rid.slot_index, (i % 100) as u16);
        }
    }

    #[test]
    fn test_range_visitor_seeks_and_stops_without_walking_the_remaining_leaves() {
        let mut tree = temp_btree("range_visitor_stop");
        for value in 0..20_000 {
            tree.insert(
                Value::Int(value),
                RowId {
                    page_id: value as u32,
                    slot_index: 0,
                },
            );
        }
        let lower = Value::Int(10_000);
        let mut nodes = 0;
        let mut hits = Vec::new();
        tree.try_for_each_range::<()>(
            Bound::Excluded(&lower),
            Bound::Unbounded,
            || {
                nodes += 1;
                Ok(())
            },
            |key, rid| {
                hits.push((key.clone(), rid.page_id));
                Ok(if hits.len() == 3 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            },
        )
        .expect("visit");
        assert_eq!(
            hits,
            vec![
                (Value::Int(10_001), 10_001),
                (Value::Int(10_002), 10_002),
                (Value::Int(10_003), 10_003)
            ]
        );
        assert!(
            nodes < 10,
            "seek and one page must not walk every leaf: {nodes}"
        );
    }

    #[test]
    fn test_range_visitor_bounds_duplicates_and_errors() {
        let mut tree = temp_btree("range_visitor_bounds");
        // Equal raw keys may span several leaves, as on expression indexes.
        for value in 0..1000 {
            tree.insert_duplicate(
                Value::Int(value / 300),
                RowId {
                    page_id: value as u32,
                    slot_index: 0,
                },
            );
        }
        let one = Value::Int(1);
        let two = Value::Int(2);
        for (start, end, expected) in [
            (Bound::Included(&one), Bound::Included(&two), 600),
            (Bound::Excluded(&one), Bound::Excluded(&two), 0),
            (Bound::Included(&one), Bound::Excluded(&two), 300),
            (Bound::Excluded(&two), Bound::Included(&one), 0),
        ] {
            let mut hits = 0;
            tree.try_for_each_range::<()>(
                start,
                end,
                || Ok(()),
                |_, _| {
                    hits += 1;
                    Ok(ControlFlow::Continue(()))
                },
            )
            .expect("bounds");
            assert_eq!(hits, expected);
        }
        let mut nodes = 0;
        let mut hits = 0;
        let outcome = tree.try_for_each_range(
            Bound::Unbounded,
            Bound::Unbounded,
            || {
                nodes += 1;
                if nodes == 2 {
                    Err("cancelled")
                } else {
                    Ok(())
                }
            },
            |_, _| {
                hits += 1;
                Ok(ControlFlow::Continue(()))
            },
        );
        assert_eq!(outcome, Err("cancelled"));
        assert_eq!(hits, 0, "cancellation during descent must precede entries");
        let outcome = tree.try_for_each_range(
            Bound::Unbounded,
            Bound::Unbounded,
            || Ok(()),
            |_, _| Err::<ControlFlow<()>, _>("visitor error"),
        );
        assert_eq!(outcome, Err("visitor error"));
    }

    #[test]
    fn test_range_visitor_cancels_across_empty_leaves() {
        let mut tree = temp_btree("range_visitor_empty_leaves");
        for value in 0..2000 {
            tree.insert(
                Value::Int(value),
                RowId {
                    page_id: value as u32,
                    slot_index: 0,
                },
            );
        }
        for value in 0..2000 {
            assert!(tree.delete(&Value::Int(value)));
        }
        let mut checkpoints = 0;
        let result = tree.try_for_each_range(
            Bound::Unbounded,
            Bound::Unbounded,
            || {
                checkpoints += 1;
                if checkpoints == 4 {
                    Err("cancelled empty traversal")
                } else {
                    Ok(())
                }
            },
            |_, _| panic!("deleted keys must not be visited"),
        );
        assert_eq!(result, Err("cancelled empty traversal"));
    }

    #[test]
    fn test_range_scan() {
        let mut bt = temp_btree("range");
        for i in 0..100 {
            bt.insert(
                Value::Int(i),
                RowId {
                    page_id: 0,
                    slot_index: i as u16,
                },
            );
        }
        let results: Vec<_> = bt.range(&Value::Int(10), &Value::Int(20)).collect();
        assert_eq!(results.len(), 11); // 10..=20 inclusive
        assert_eq!(results[0].0, Value::Int(10));
        assert_eq!(results[10].0, Value::Int(20));
    }

    #[test]
    fn test_string_keys() {
        let mut bt = temp_btree("strings");
        bt.insert(
            Value::Str("alice".into()),
            RowId {
                page_id: 0,
                slot_index: 0,
            },
        );
        bt.insert(
            Value::Str("bob".into()),
            RowId {
                page_id: 0,
                slot_index: 1,
            },
        );
        bt.insert(
            Value::Str("charlie".into()),
            RowId {
                page_id: 0,
                slot_index: 2,
            },
        );
        assert_eq!(bt.lookup(&Value::Str("bob".into())).unwrap().slot_index, 1);
        assert_eq!(bt.lookup(&Value::Str("dave".into())), None);
    }

    #[test]
    fn test_delete() {
        let mut bt = temp_btree("delete");
        bt.insert(
            Value::Int(1),
            RowId {
                page_id: 0,
                slot_index: 0,
            },
        );
        bt.insert(
            Value::Int(2),
            RowId {
                page_id: 0,
                slot_index: 1,
            },
        );
        assert!(bt.delete(&Value::Int(1)));
        assert_eq!(bt.lookup(&Value::Int(1)), None);
        assert_eq!(bt.lookup(&Value::Int(2)).unwrap().slot_index, 1);
        assert_eq!(bt.len(), 1);
    }

    #[test]
    fn test_duplicate_key_updates() {
        let mut bt = temp_btree("dup");
        bt.insert(
            Value::Int(42),
            RowId {
                page_id: 0,
                slot_index: 0,
            },
        );
        bt.insert(
            Value::Int(42),
            RowId {
                page_id: 1,
                slot_index: 5,
            },
        );
        // Should update, not duplicate
        assert_eq!(bt.len(), 1);
        assert_eq!(
            bt.lookup(&Value::Int(42)).unwrap(),
            RowId {
                page_id: 1,
                slot_index: 5
            }
        );
    }

    #[test]
    fn test_large_tree_splits() {
        let mut bt = temp_btree("large");
        // Insert enough to force multiple splits
        for i in 0..5000 {
            bt.insert(
                Value::Int(i),
                RowId {
                    page_id: (i / 256) as u32,
                    slot_index: (i % 256) as u16,
                },
            );
        }
        assert_eq!(bt.len(), 5000);
        // Verify all entries
        for i in 0..5000 {
            assert!(
                bt.lookup(&Value::Int(i)).is_some(),
                "key {i} not found after splits"
            );
        }
        // Range scan across splits
        let results: Vec<_> = bt.range(&Value::Int(2000), &Value::Int(3000)).collect();
        assert_eq!(results.len(), 1001);
    }

    #[test]
    fn test_insert_int_matches_insert() {
        // Mission C Phase 15: specialized int insert path must produce a
        // tree indistinguishable from repeated generic `insert` calls
        // across the full key space, including updates (duplicate keys),
        // splits, and interleaved reads.
        let mut bt_fast = temp_btree("insert_int_fast");
        let mut bt_refn = temp_btree("insert_int_refn");
        for i in 0..5000i64 {
            let rid = RowId {
                page_id: (i / 256) as u32,
                slot_index: (i % 256) as u16,
            };
            bt_fast.insert_int(i, rid);
            bt_refn.insert(Value::Int(i), rid);
        }
        // Cross-check every key 0..5000 and a few missing ones on the
        // edges.
        for i in -5..5005 {
            assert_eq!(
                bt_fast.lookup_int(i),
                bt_refn.lookup_int(i),
                "divergence at key {i}"
            );
        }
        assert_eq!(bt_fast.len(), bt_refn.len());

        // Duplicate-key update via the fast path should land on the same
        // slot as the generic insert.
        let new_rid = RowId {
            page_id: 999,
            slot_index: 42,
        };
        bt_fast.insert_int(100, new_rid);
        bt_refn.insert(Value::Int(100), new_rid);
        assert_eq!(bt_fast.lookup_int(100), Some(new_rid));
        assert_eq!(bt_refn.lookup_int(100), Some(new_rid));
        assert_eq!(bt_fast.len(), bt_refn.len());
    }

    #[test]
    fn test_insert_int_reverse_order_splits() {
        // Exercise descending-key insertion, which stresses the leaf
        // split path because every insert lands at position 0.
        let mut bt = temp_btree("insert_int_reverse");
        for i in (0..1000i64).rev() {
            bt.insert_int(
                i,
                RowId {
                    page_id: 0,
                    slot_index: i as u16,
                },
            );
        }
        for i in 0..1000i64 {
            assert_eq!(
                bt.lookup_int(i),
                Some(RowId {
                    page_id: 0,
                    slot_index: i as u16
                }),
                "missing key {i}",
            );
        }
        assert_eq!(bt.len(), 1000);
    }

    #[test]
    fn test_lookup_int_matches_lookup() {
        // Mission D7: specialized int path must return identical results
        // to the generic `lookup` for every key, present or absent, across
        // a tree large enough to exercise multiple levels + splits.
        let mut bt = temp_btree("lookup_int");
        for i in 0..5000 {
            bt.insert(
                Value::Int(i),
                RowId {
                    page_id: (i / 256) as u32,
                    slot_index: (i % 256) as u16,
                },
            );
        }
        for i in -5..5005 {
            let generic = bt.lookup(&Value::Int(i));
            let specialized = bt.lookup_int(i);
            assert_eq!(generic, specialized, "divergence at key {i}");
        }
    }

    #[test]
    fn test_delete_many_int_matches_per_key_delete() {
        // Mission C Phase 12: batch delete must agree with repeated
        // per-key `delete_int` calls on every lookup across the full tree.
        let mut bt_batch = temp_btree("delete_many_batch");
        let mut bt_refn = temp_btree("delete_many_refn");
        for i in 0..5000i64 {
            let rid = RowId {
                page_id: (i / 256) as u32,
                slot_index: (i % 256) as u16,
            };
            bt_batch.insert(Value::Int(i), rid);
            bt_refn.insert(Value::Int(i), rid);
        }

        // Delete every 3rd key, plus some missing keys for good measure.
        let mut to_delete: Vec<i64> = (0..5000).filter(|i| i % 3 == 0).collect();
        // Inject missing keys that shouldn't affect anything.
        to_delete.push(7000);
        to_delete.push(-5);
        to_delete.sort();

        let removed = bt_batch.delete_many_int(&to_delete);
        // 5000 / 3 rounded up = 1667 present keys deleted; the two missing
        // keys should be silently skipped.
        let expected_removed = to_delete.iter().filter(|k| **k >= 0 && **k < 5000).count();
        assert_eq!(removed, expected_removed);

        for k in &to_delete {
            bt_refn.delete_int(*k);
        }

        // Cross-check every key 0..5000 (present or absent).
        for i in 0..5000i64 {
            let a = bt_batch.lookup_int(i);
            let b = bt_refn.lookup_int(i);
            assert_eq!(a, b, "divergence at key {i}");
        }
        assert_eq!(bt_batch.len(), bt_refn.len());
    }

    #[test]
    fn test_delete_many_int_empty_slice() {
        let mut bt = temp_btree("delete_many_empty");
        for i in 0..100 {
            bt.insert(
                Value::Int(i),
                RowId {
                    page_id: 0,
                    slot_index: i as u16,
                },
            );
        }
        let removed = bt.delete_many_int(&[]);
        assert_eq!(removed, 0);
        assert_eq!(bt.len(), 100);
    }

    #[test]
    fn test_delete_many_int_all_missing() {
        let mut bt = temp_btree("delete_many_missing");
        for i in 0..100 {
            bt.insert(
                Value::Int(i),
                RowId {
                    page_id: 0,
                    slot_index: i as u16,
                },
            );
        }
        let removed = bt.delete_many_int(&[1000, 2000, 3000]);
        assert_eq!(removed, 0);
        assert_eq!(bt.len(), 100);
    }

    #[test]
    fn test_delete_many_int_all_keys() {
        let mut bt = temp_btree("delete_many_all");
        let keys: Vec<i64> = (0..500).collect();
        for &i in &keys {
            bt.insert(
                Value::Int(i),
                RowId {
                    page_id: 0,
                    slot_index: i as u16,
                },
            );
        }
        let removed = bt.delete_many_int(&keys);
        assert_eq!(removed, 500);
        assert_eq!(bt.len(), 0);
        for i in &keys {
            assert_eq!(bt.lookup_int(*i), None);
        }
    }

    #[test]
    fn test_save_load_roundtrip_int_keys() {
        // Mission 3: save + load must reproduce an equivalent tree for
        // both small (single-leaf) and large (multi-level) int-keyed
        // trees. "Equivalent" means every key looks up to the same
        // RowId, and the total length matches.
        let tmp =
            std::env::temp_dir().join(format!("powdb_btree_save_int_{}.idx", std::process::id()));
        let _ = std::fs::remove_file(&tmp);

        let mut bt = BTree::create(&tmp).unwrap();
        for i in 0..2000i64 {
            bt.insert_int(
                i,
                RowId {
                    page_id: (i / 256) as u32,
                    slot_index: (i % 256) as u16,
                },
            );
        }
        bt.save().unwrap();

        let reloaded = BTree::load(&tmp).unwrap();
        assert_eq!(reloaded.len(), bt.len());
        for i in 0..2000i64 {
            let orig = bt.lookup_int(i);
            let round = reloaded.lookup_int(i);
            assert_eq!(orig, round, "mismatch at key {i}");
            assert!(round.is_some());
        }
        // Missing keys stay missing.
        assert_eq!(reloaded.lookup_int(-1), None);
        assert_eq!(reloaded.lookup_int(9999), None);
        // Range scan across splits should match order.
        let orig_range: Vec<_> = bt.range(&Value::Int(500), &Value::Int(600)).collect();
        let round_range: Vec<_> = reloaded.range(&Value::Int(500), &Value::Int(600)).collect();
        assert_eq!(orig_range, round_range);

        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn test_save_load_roundtrip_mixed_value_types() {
        // String keys exercise the variable-length value encoder path.
        let tmp =
            std::env::temp_dir().join(format!("powdb_btree_save_mixed_{}.idx", std::process::id()));
        let _ = std::fs::remove_file(&tmp);

        let mut bt = BTree::create(&tmp).unwrap();
        let keys = [
            (
                "alice",
                RowId {
                    page_id: 1,
                    slot_index: 0,
                },
            ),
            (
                "bob",
                RowId {
                    page_id: 2,
                    slot_index: 1,
                },
            ),
            (
                "charlie",
                RowId {
                    page_id: 3,
                    slot_index: 2,
                },
            ),
            (
                "diana",
                RowId {
                    page_id: 4,
                    slot_index: 3,
                },
            ),
            (
                "",
                RowId {
                    page_id: 5,
                    slot_index: 4,
                },
            ),
            (
                "unicode ⚡",
                RowId {
                    page_id: 6,
                    slot_index: 5,
                },
            ),
        ];
        for (k, rid) in keys.iter() {
            bt.insert(Value::Str((*k).into()), *rid);
        }
        bt.save().unwrap();

        let reloaded = BTree::load(&tmp).unwrap();
        assert_eq!(reloaded.len(), keys.len());
        for (k, expected_rid) in keys.iter() {
            let got = reloaded.lookup(&Value::Str((*k).into()));
            assert_eq!(got, Some(*expected_rid), "mismatch at key {k:?}");
        }
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn test_save_load_empty_tree() {
        // A freshly created empty tree must round-trip (one empty leaf,
        // root = 0).
        let tmp =
            std::env::temp_dir().join(format!("powdb_btree_save_empty_{}.idx", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let mut bt = BTree::create(&tmp).unwrap();
        bt.save().unwrap();
        let reloaded = BTree::load(&tmp).unwrap();
        assert_eq!(reloaded.len(), 0);
        assert!(reloaded.is_empty());
        assert_eq!(reloaded.lookup(&Value::Int(42)), None);
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn test_reverse_insert_order() {
        let mut bt = temp_btree("reverse");
        for i in (0..500).rev() {
            bt.insert(
                Value::Int(i),
                RowId {
                    page_id: 0,
                    slot_index: i as u16,
                },
            );
        }
        assert_eq!(bt.len(), 500);
        // Range scan should return sorted order
        let results: Vec<_> = bt.range(&Value::Int(0), &Value::Int(499)).collect();
        for (j, (k, _)) in results.iter().enumerate() {
            assert_eq!(*k, Value::Int(j as i64));
        }
    }

    // ─── Non-unique index tests ──────────────────────────────────────────

    #[test]
    fn test_non_unique_insert_and_lookup_prefix() {
        let mut bt = temp_btree("nonunique_basic");
        // Insert 5 rows with 3 distinct values.
        let rids = [
            RowId {
                page_id: 0,
                slot_index: 0,
            },
            RowId {
                page_id: 0,
                slot_index: 1,
            },
            RowId {
                page_id: 0,
                slot_index: 2,
            },
            RowId {
                page_id: 0,
                slot_index: 3,
            },
            RowId {
                page_id: 0,
                slot_index: 4,
            },
        ];
        bt.insert_non_unique(Value::Str("Eng".into()), rids[0]);
        bt.insert_non_unique(Value::Str("Eng".into()), rids[1]);
        bt.insert_non_unique(Value::Str("Sales".into()), rids[2]);
        bt.insert_non_unique(Value::Str("Eng".into()), rids[3]);
        bt.insert_non_unique(Value::Str("HR".into()), rids[4]);

        // All 5 entries should exist.
        assert_eq!(bt.len(), 5);

        // lookup_prefix for "Eng" should return 3 RowIds.
        let eng_rids = bt.lookup_prefix(&Value::Str("Eng".into()));
        assert_eq!(eng_rids.len(), 3, "Eng should have 3 rows");
        assert!(eng_rids.contains(&rids[0]));
        assert!(eng_rids.contains(&rids[1]));
        assert!(eng_rids.contains(&rids[3]));

        // lookup_prefix for "Sales" should return 1 RowId.
        let sales_rids = bt.lookup_prefix(&Value::Str("Sales".into()));
        assert_eq!(sales_rids.len(), 1);
        assert_eq!(sales_rids[0], rids[2]);

        // lookup_prefix for "HR" should return 1 RowId.
        let hr_rids = bt.lookup_prefix(&Value::Str("HR".into()));
        assert_eq!(hr_rids.len(), 1);
        assert_eq!(hr_rids[0], rids[4]);

        // lookup_prefix for missing value should return empty.
        let missing = bt.lookup_prefix(&Value::Str("Legal".into()));
        assert!(missing.is_empty());
    }

    #[test]
    fn test_non_unique_int_insert_and_lookup() {
        let mut bt = temp_btree("nonunique_int");
        let rids: Vec<RowId> = (0..10)
            .map(|i| RowId {
                page_id: 0,
                slot_index: i,
            })
            .collect();

        // Three distinct int keys: 100, 200, 300.
        bt.insert_non_unique_int(100, rids[0]);
        bt.insert_non_unique_int(200, rids[1]);
        bt.insert_non_unique_int(100, rids[2]);
        bt.insert_non_unique_int(300, rids[3]);
        bt.insert_non_unique_int(100, rids[4]);
        bt.insert_non_unique_int(200, rids[5]);

        assert_eq!(bt.len(), 6);

        let hits = bt.lookup_prefix_int(100);
        assert_eq!(hits.len(), 3);
        assert!(hits.contains(&rids[0]));
        assert!(hits.contains(&rids[2]));
        assert!(hits.contains(&rids[4]));

        let hits = bt.lookup_prefix_int(200);
        assert_eq!(hits.len(), 2);

        let hits = bt.lookup_prefix_int(300);
        assert_eq!(hits.len(), 1);

        let hits = bt.lookup_prefix_int(999);
        assert!(hits.is_empty());
    }

    #[test]
    fn test_non_unique_range_rids() {
        let mut bt = temp_btree("nonunique_range");
        let rids: Vec<RowId> = (0..6u32)
            .map(|i| RowId {
                page_id: i,
                slot_index: 0,
            })
            .collect();
        for (i, rid) in rids.iter().enumerate() {
            bt.insert_non_unique_int((i as i64) * 10, *rid); // 0,10,20,30,40,50
        }
        // 10 <= v <= 30 → rids[1..=3]
        let hits = bt.range_rids(Some(&Value::Int(10)), Some(&Value::Int(30)));
        assert_eq!(hits, vec![rids[1], rids[2], rids[3]]);
        // unbounded below
        let hits = bt.range_rids(None, Some(&Value::Int(10)));
        assert_eq!(hits, vec![rids[0], rids[1]]);
        // unbounded above
        let hits = bt.range_rids(Some(&Value::Int(40)), None);
        assert_eq!(hits, vec![rids[4], rids[5]]);
        // duplicates within the range all come back
        bt.insert_non_unique_int(
            20,
            RowId {
                page_id: 99,
                slot_index: 7,
            },
        );
        let hits = bt.range_rids(Some(&Value::Int(20)), Some(&Value::Int(20)));
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn test_non_unique_delete() {
        let mut bt = temp_btree("nonunique_delete");
        let rids = [
            RowId {
                page_id: 1,
                slot_index: 0,
            },
            RowId {
                page_id: 1,
                slot_index: 1,
            },
            RowId {
                page_id: 1,
                slot_index: 2,
            },
        ];
        bt.insert_non_unique(Value::Str("Eng".into()), rids[0]);
        bt.insert_non_unique(Value::Str("Eng".into()), rids[1]);
        bt.insert_non_unique(Value::Str("Eng".into()), rids[2]);

        assert_eq!(bt.len(), 3);

        // Delete one specific (value, rid) pair.
        let deleted = bt.delete_non_unique(&Value::Str("Eng".into()), rids[1]);
        assert!(deleted, "delete should succeed");
        assert_eq!(bt.len(), 2);

        // The remaining two should still be findable.
        let remaining = bt.lookup_prefix(&Value::Str("Eng".into()));
        assert_eq!(remaining.len(), 2);
        assert!(remaining.contains(&rids[0]));
        assert!(remaining.contains(&rids[2]));
        assert!(!remaining.contains(&rids[1]));
    }

    #[test]
    fn test_non_unique_delete_int() {
        let mut bt = temp_btree("nonunique_delete_int");
        let rids = [
            RowId {
                page_id: 2,
                slot_index: 0,
            },
            RowId {
                page_id: 2,
                slot_index: 1,
            },
            RowId {
                page_id: 2,
                slot_index: 2,
            },
        ];
        bt.insert_non_unique_int(42, rids[0]);
        bt.insert_non_unique_int(42, rids[1]);
        bt.insert_non_unique_int(42, rids[2]);

        assert_eq!(bt.len(), 3);

        bt.delete_non_unique_int(42, rids[0]);
        let remaining = bt.lookup_prefix_int(42);
        assert_eq!(remaining.len(), 2);
        assert!(!remaining.contains(&rids[0]));
    }

    #[test]
    fn test_non_unique_save_load_roundtrip() {
        let tmp = std::env::temp_dir().join(format!(
            "powdb_btree_nonunique_roundtrip_{}.idx",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);

        let rids = [
            RowId {
                page_id: 0,
                slot_index: 0,
            },
            RowId {
                page_id: 0,
                slot_index: 1,
            },
            RowId {
                page_id: 0,
                slot_index: 2,
            },
        ];

        {
            let mut bt = BTree::create(&tmp).unwrap();
            bt.insert_non_unique(Value::Str("Eng".into()), rids[0]);
            bt.insert_non_unique(Value::Str("Eng".into()), rids[1]);
            bt.insert_non_unique(Value::Str("Sales".into()), rids[2]);
            bt.save().unwrap();
        }

        let reloaded = BTree::load(&tmp).unwrap();
        assert_eq!(reloaded.len(), 3);

        let eng = reloaded.lookup_prefix(&Value::Str("Eng".into()));
        assert_eq!(eng.len(), 2);
        assert!(eng.contains(&rids[0]));
        assert!(eng.contains(&rids[1]));

        let sales = reloaded.lookup_prefix(&Value::Str("Sales".into()));
        assert_eq!(sales.len(), 1);
        assert_eq!(sales[0], rids[2]);

        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn test_non_unique_many_duplicates() {
        // Stress test: 1000 rows with only 5 distinct values.
        let mut bt = temp_btree("nonunique_many");
        let depts = ["Eng", "Sales", "HR", "Legal", "Support"];
        for i in 0..1000u16 {
            let dept = depts[i as usize % 5];
            bt.insert_non_unique(
                Value::Str(dept.into()),
                RowId {
                    page_id: (i / 256) as u32,
                    slot_index: i,
                },
            );
        }
        assert_eq!(bt.len(), 1000);

        for dept in &depts {
            let hits = bt.lookup_prefix(&Value::Str((*dept).into()));
            assert_eq!(hits.len(), 200, "each dept should have 200 rows");
        }

        // Delete all "HR" rows one by one.
        for i in (2..1000u16).step_by(5) {
            let rid = RowId {
                page_id: (i / 256) as u32,
                slot_index: i,
            };
            bt.delete_non_unique(&Value::Str("HR".into()), rid);
        }
        let hr = bt.lookup_prefix(&Value::Str("HR".into()));
        assert!(hr.is_empty(), "all HR rows should be deleted");
        assert_eq!(bt.len(), 800);
    }

    #[test]
    fn bounded_raw_order_visits_only_offset_plus_limit_scalars() {
        let path = std::env::temp_dir().join(format!(
            "powdb_btree_bounded_raw_{}.idx",
            std::process::id()
        ));
        let mut tree = BTree::create_v2(&path).unwrap();
        for value in 0..10_000u32 {
            tree.insert_duplicate(
                Value::Int(value as i64),
                RowId {
                    page_id: value,
                    slot_index: 0,
                },
            );
        }

        let (asc, asc_visited, asc_peak_group) = tree.bounded_ordered_rids_with_stats(false, 10, 5);
        assert_eq!(
            asc.iter().map(|rid| rid.page_id).collect::<Vec<_>>(),
            vec![10, 11, 12, 13, 14]
        );
        assert_eq!(asc_visited, 15);
        assert_eq!(asc_peak_group, 0);

        let (desc, desc_visited, desc_peak_group) =
            tree.bounded_ordered_rids_with_stats(true, 10, 5);
        assert_eq!(
            desc.iter().map(|rid| rid.page_id).collect::<Vec<_>>(),
            vec![9_989, 9_988, 9_987, 9_986, 9_985]
        );
        assert_eq!(
            desc_visited, 16,
            "descending traversal reads one lookahead key to close the final tie group"
        );
        assert_eq!(desc_peak_group, 1);
    }

    #[test]
    fn bounded_raw_order_keeps_empty_side_set_last_in_both_directions() {
        let path = std::env::temp_dir().join(format!(
            "powdb_btree_bounded_empty_{}.idx",
            std::process::id()
        ));
        let mut tree = BTree::create_v2(&path).unwrap();
        for value in 1..=3u32 {
            tree.insert_duplicate(
                Value::Int(value as i64),
                RowId {
                    page_id: value,
                    slot_index: 0,
                },
            );
        }
        tree.insert_empty(RowId {
            page_id: 4,
            slot_index: 0,
        });
        tree.insert_empty(RowId {
            page_id: 5,
            slot_index: 0,
        });

        assert_eq!(
            tree.bounded_ordered_rids_nulls_last(false, 2, 3)
                .iter()
                .map(|rid| rid.page_id)
                .collect::<Vec<_>>(),
            vec![3, 4, 5]
        );
        assert_eq!(
            tree.bounded_ordered_rids_nulls_last(true, 2, 3)
                .iter()
                .map(|rid| rid.page_id)
                .collect::<Vec<_>>(),
            vec![1, 4, 5]
        );
        assert_eq!(
            tree.bounded_ordered_rids_nulls_last(true, 0, 2)
                .iter()
                .map(|rid| rid.page_id)
                .collect::<Vec<_>>(),
            vec![3, 2],
            "a satisfied descending scalar limit must not append null-side RIDs"
        );
    }

    #[test]
    fn bounded_descending_order_preserves_rid_order_inside_duplicate_key_groups() {
        let path = std::env::temp_dir().join(format!(
            "powdb_btree_bounded_desc_ties_{}.idx",
            std::process::id()
        ));
        let mut tree = BTree::create_v2(&path).unwrap();

        // More than one leaf of duplicate keys catches the boundary case: a
        // reverse leaf walk must reverse key groups, not every RID entry.
        for page_id in 0..600 {
            tree.insert_duplicate(
                Value::Int(20),
                RowId {
                    page_id,
                    slot_index: 0,
                },
            );
        }
        for page_id in [1_000, 1_001] {
            tree.insert_duplicate(
                Value::Int(30),
                RowId {
                    page_id,
                    slot_index: 0,
                },
            );
        }

        let (first_window, _, first_peak_group) = tree.bounded_ordered_rids_with_stats(true, 0, 4);
        assert_eq!(
            first_window
                .iter()
                .map(|rid| rid.page_id)
                .collect::<Vec<_>>(),
            vec![1_000, 1_001, 0, 1]
        );
        assert_eq!(
            first_peak_group, 2,
            "the earlier key group fills two result slots, leaving only two buffered tie rows"
        );

        let (offset_window, _, offset_peak_group) =
            tree.bounded_ordered_rids_with_stats(true, 1, 3);
        assert_eq!(
            offset_window
                .iter()
                .map(|rid| rid.page_id)
                .collect::<Vec<_>>(),
            vec![1_001, 0, 1],
            "OFFSET/LIMIT must cut through a tie in stable RID order"
        );
        assert_eq!(
            offset_peak_group, 2,
            "buffering tracks the remaining window, not the 600-row tie cardinality"
        );
    }

    // --- Per-index statistics ---------------------------------------------

    fn stat_rid(page: u32, slot: u16) -> RowId {
        RowId {
            page_id: page,
            slot_index: slot,
        }
    }

    fn temp_btree_v2(name: &str) -> BTree {
        let path =
            std::env::temp_dir().join(format!("powdb_btree_v2_{name}_{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        BTree::create_v2(&path).unwrap()
    }

    /// Remove a tree's backing file (and any leftover `.tmp` sibling) so the
    /// stats tests do not litter the temp directory.
    fn cleanup(bt: &BTree) {
        let path = bt.file_path().to_path_buf();
        let _ = std::fs::remove_file(&path);
        if let Some(name) = path.file_name() {
            let mut tmp = name.to_os_string();
            tmp.push(".tmp");
            let _ = std::fs::remove_file(path.with_file_name(tmp));
        }
    }

    #[test]
    fn count_prefix_capped_is_exact_below_cap_and_saturates_above() {
        // Skew-shaped non-unique index: value 0 is hot (30 rows), value 7 rare
        // (1 row). The planner's skew guard relies on exact-below-cap counting
        // and saturation at the cap.
        let mut bt = temp_btree("count_prefix_capped");
        for slot in 0..30u16 {
            bt.insert_non_unique_int(0, stat_rid(0, slot));
        }
        bt.insert_non_unique_int(7, stat_rid(1, 0));

        // Below the cap: the exact count is returned.
        assert_eq!(bt.count_prefix_capped(&Value::Int(7), 100), 1);
        assert_eq!(bt.count_prefix_capped(&Value::Int(0), 100), 30);
        // A missing value counts zero.
        assert_eq!(bt.count_prefix_capped(&Value::Int(999), 100), 0);
        // At/above the cap: the walk stops and the return never exceeds the cap.
        assert_eq!(bt.count_prefix_capped(&Value::Int(0), 10), 10);
        assert_eq!(bt.count_prefix_capped(&Value::Int(0), 30), 30);
        // A zero cap short-circuits.
        assert_eq!(bt.count_prefix_capped(&Value::Int(0), 0), 0);
        cleanup(&bt);
    }

    #[test]
    fn count_key_capped_counts_duplicate_raw_keys() {
        // Raw-key (expression-style) tree: equal keys repeat physically.
        let mut bt = temp_btree("count_key_capped");
        for slot in 0..5u16 {
            bt.insert_duplicate(Value::Int(42), stat_rid(0, slot));
        }
        bt.insert_duplicate(Value::Int(99), stat_rid(1, 0));
        assert_eq!(bt.count_key_capped(&Value::Int(42), 100), 5);
        assert_eq!(bt.count_key_capped(&Value::Int(42), 3), 3); // saturates at cap
        assert_eq!(bt.count_key_capped(&Value::Int(99), 100), 1);
        assert_eq!(bt.count_key_capped(&Value::Int(0), 100), 0);
        cleanup(&bt);
    }

    #[test]
    fn stats_exact_through_insert_replace_delete_int() {
        let mut bt = temp_btree("stats_int");
        assert_eq!(bt.stats().total_entries, 0);
        assert_eq!(bt.stats().distinct_keys, 0);

        for i in 0..50i64 {
            bt.insert_int(i, stat_rid(0, i as u16));
        }
        assert_eq!(bt.stats().total_entries, 50);
        assert_eq!(bt.stats().distinct_keys, 50);

        // Replacing an existing key must move neither counter.
        bt.insert_int(10, stat_rid(9, 9));
        assert_eq!(bt.stats().total_entries, 50);
        assert_eq!(bt.stats().distinct_keys, 50);

        assert!(bt.delete_int(10));
        assert_eq!(bt.stats().total_entries, 49);
        assert_eq!(bt.stats().distinct_keys, 49);

        // Deleting a missing key changes nothing.
        assert!(!bt.delete_int(10));
        assert_eq!(bt.stats().total_entries, 49);
        assert_eq!(bt.stats().distinct_keys, 49);
    }

    #[test]
    fn stats_exact_through_insert_replace_delete_str() {
        let mut bt = temp_btree("stats_str");
        for i in 0..30 {
            bt.insert(Value::Str(format!("k{i:02}")), stat_rid(0, i as u16));
        }
        assert_eq!(bt.stats().total_entries, 30);
        assert_eq!(bt.stats().distinct_keys, 30);

        bt.insert(Value::Str("k05".into()), stat_rid(7, 7));
        assert_eq!(bt.stats().total_entries, 30);
        assert_eq!(bt.stats().distinct_keys, 30);

        assert!(bt.delete(&Value::Str("k05".into())));
        assert_eq!(bt.stats().total_entries, 29);
        assert_eq!(bt.stats().distinct_keys, 29);
    }

    #[test]
    fn stats_non_unique_composite_duplicates() {
        let mut bt = temp_btree("stats_nonuniq");
        // Same logical key "A" gets three distinct rids.
        bt.insert_non_unique(Value::Str("A".into()), stat_rid(0, 1));
        bt.insert_non_unique(Value::Str("A".into()), stat_rid(0, 2));
        bt.insert_non_unique(Value::Str("A".into()), stat_rid(0, 3));
        assert_eq!(bt.stats().total_entries, 3);
        assert_eq!(bt.stats().distinct_keys, 1);

        // A second logical key.
        bt.insert_non_unique(Value::Str("B".into()), stat_rid(1, 1));
        assert_eq!(bt.stats().total_entries, 4);
        assert_eq!(bt.stats().distinct_keys, 2);

        // Delete one of A's rids: still one distinct A.
        assert!(bt.delete_non_unique(&Value::Str("A".into()), stat_rid(0, 2)));
        assert_eq!(bt.stats().total_entries, 3);
        assert_eq!(bt.stats().distinct_keys, 2);

        // Delete A's remaining rids: A disappears as a distinct key.
        assert!(bt.delete_non_unique(&Value::Str("A".into()), stat_rid(0, 1)));
        assert!(bt.delete_non_unique(&Value::Str("A".into()), stat_rid(0, 3)));
        assert_eq!(bt.stats().total_entries, 1);
        assert_eq!(bt.stats().distinct_keys, 1);

        // Re-inserting the same (col_val, rid) is a no-op replace, not a bump.
        bt.insert_non_unique(Value::Str("B".into()), stat_rid(1, 1));
        assert_eq!(bt.stats().total_entries, 1);
        assert_eq!(bt.stats().distinct_keys, 1);
    }

    #[test]
    fn stats_non_unique_int_composite() {
        let mut bt = temp_btree("stats_nonuniq_int");
        for slot in 0..5u16 {
            bt.insert_non_unique_int(100, stat_rid(0, slot));
        }
        bt.insert_non_unique_int(200, stat_rid(1, 0));
        assert_eq!(bt.stats().total_entries, 6);
        assert_eq!(bt.stats().distinct_keys, 2);

        for slot in 0..5u16 {
            assert!(bt.delete_non_unique_int(100, stat_rid(0, slot)));
        }
        assert_eq!(bt.stats().total_entries, 1);
        assert_eq!(bt.stats().distinct_keys, 1);
    }

    #[test]
    fn stats_empty_values_excluded_and_counted() {
        let mut bt = temp_btree_v2("stats_empty");
        bt.insert_duplicate(Value::Int(1), stat_rid(0, 0));
        bt.insert_duplicate(Value::Int(1), stat_rid(0, 1));
        bt.insert_duplicate(Value::Int(2), stat_rid(0, 2));
        // Empty (missing/null) keys route to the side list.
        bt.insert_duplicate(Value::Empty, stat_rid(9, 0));
        bt.insert_empty(stat_rid(9, 1));

        let stats = bt.stats();
        assert_eq!(stats.total_entries, 3, "empties excluded from total");
        assert_eq!(stats.distinct_keys, 2, "empties excluded from distinct");
        assert_eq!(stats.empty_count, 2, "both empties counted separately");

        assert!(bt.delete_empty(stat_rid(9, 0)));
        assert_eq!(bt.stats().empty_count, 1);
        assert_eq!(bt.stats().total_entries, 3);
        assert_eq!(bt.stats().distinct_keys, 2);
    }

    #[test]
    fn stats_duplicate_raw_tree() {
        // Expression-index shape: duplicate raw keys repeat physically.
        let mut bt = temp_btree_v2("stats_dup_raw");
        bt.insert_duplicate(Value::Int(7), stat_rid(0, 0));
        bt.insert_duplicate(Value::Int(7), stat_rid(0, 1));
        bt.insert_duplicate(Value::Int(7), stat_rid(0, 2));
        bt.insert_duplicate(Value::Int(8), stat_rid(0, 3));
        assert_eq!(bt.stats().total_entries, 4);
        assert_eq!(bt.stats().distinct_keys, 2);

        // Removing one rid of key 7 keeps 7 as a distinct key.
        assert!(bt.delete_pair(&Value::Int(7), stat_rid(0, 1)));
        assert_eq!(bt.stats().total_entries, 3);
        assert_eq!(bt.stats().distinct_keys, 2);

        // Removing 7's last two rids drops it as a distinct key.
        assert!(bt.delete_pair(&Value::Int(7), stat_rid(0, 0)));
        assert!(bt.delete_pair(&Value::Int(7), stat_rid(0, 2)));
        assert_eq!(bt.stats().total_entries, 1);
        assert_eq!(bt.stats().distinct_keys, 1);
    }

    #[test]
    fn stats_duplicate_raw_distinct_survives_multi_leaf_delete() {
        // Regression: a raw key's duplicates span several leaves once they
        // exceed the 256-key leaf order. The distinct-maintenance probe used to
        // descend to a single rightmost candidate leaf (`lookup` / `last_rid`),
        // so deleting the duplicates that happen to live in the boundary leaves
        // misreported the key as gone and drifted `distinct_keys` permanently.
        // `raw_key_present` walks the leaf chain, so the count stays truthful.
        let mut bt = temp_btree_v2("stats_dup_multileaf");
        for slot in 0..600u16 {
            bt.insert_duplicate(Value::Int(7), stat_rid(0, slot));
            bt.insert_duplicate(Value::Int(8), stat_rid(1, slot));
        }
        assert_eq!(bt.stats().total_entries, 1200);
        assert_eq!(bt.stats().distinct_keys, 2);

        // Delete the 500 highest-rid pairs of key 7. 100 low-rid copies remain,
        // so 7 is still a distinct key alongside 8.
        for slot in (100..600u16).rev() {
            assert!(bt.delete_pair(&Value::Int(7), stat_rid(0, slot)));
        }
        assert_eq!(bt.stats().total_entries, 700);
        assert_eq!(
            bt.stats().distinct_keys,
            2,
            "7 is still present via its low-rid copies in the leftmost leaves"
        );
    }

    #[test]
    fn stats_composite_embedded_nul() {
        // v3 escaped encoding: "A" and "A\0" are two distinct values. The live
        // incremental counter and the leaf-chain recount must agree on 2 both
        // in memory and after a save/load round trip and a checkpoint recount.
        let mut bt = temp_btree_v2("stats_embedded_nul");
        bt.key_kind = KeyKind::Composite;
        bt.insert_non_unique(Value::Str("A".into()), stat_rid(0, 5));
        bt.insert_non_unique(Value::Str("A\0".into()), stat_rid(0, 3));
        bt.insert_non_unique(Value::Str("A".into()), stat_rid(0, 7));
        assert_eq!(bt.stats().total_entries, 3);
        assert_eq!(
            bt.stats().distinct_keys,
            2,
            "\"A\" and \"A\\0\" are two distinct values under v3 escaping"
        );

        // Checkpoint recount agrees with the live counter.
        bt.save().unwrap();
        assert_eq!(bt.stats().total_entries, 3);
        assert_eq!(bt.stats().distinct_keys, 2, "recount agrees: 2 distinct");

        // Reload from disk (v3 file) and switch to composite counting: still 2.
        let mut reloaded = BTree::load(bt.file_path()).unwrap();
        reloaded.mark_composite();
        assert_eq!(reloaded.stats().total_entries, 3);
        assert_eq!(reloaded.stats().distinct_keys, 2, "2 distinct after reload");
        cleanup(&bt);
    }

    #[test]
    fn stats_heal_after_rollback() {
        let dir = std::env::temp_dir().join(format!("powdb_stats_rollback_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("rollback.idx");

        // Committed state on disk: 20 keys.
        {
            let mut bt = BTree::create(&path).unwrap();
            for i in 0..20i64 {
                bt.insert_int(i, stat_rid(0, i as u16));
            }
            bt.save_to(&path).unwrap();
        }
        let committed = BTree::load(&path).unwrap().stats();
        assert_eq!(committed.total_entries, 20);
        assert_eq!(committed.distinct_keys, 20);

        // Load, mutate in memory, then discard the dirty flag (ROLLBACK): the
        // uncommitted mutations never reach disk, so a fresh load heals to the
        // committed counters.
        {
            let mut bt = BTree::load(&path).unwrap();
            for i in 20..40i64 {
                bt.insert_int(i, stat_rid(1, i as u16));
            }
            assert_eq!(bt.stats().total_entries, 40);
            bt.discard_dirty();
        }
        let after_rollback = BTree::load(&path).unwrap().stats();
        assert_eq!(after_rollback, committed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stats_insert_duplicate_rebuild_fallback() {
        // Force the out-of-order rebuild branch: insert a smaller rid after a
        // larger one under the same raw key. The rebuild path recomputes both
        // counters via a full leaf walk, so they must match a ground-truth
        // reload.
        let mut bt = temp_btree_v2("stats_dup_rebuild");
        bt.insert_duplicate(Value::Int(5), stat_rid(0, 10));
        bt.insert_duplicate(Value::Int(5), stat_rid(0, 20));
        // Now insert an out-of-order (smaller) rid for the same key.
        bt.insert_duplicate(Value::Int(5), stat_rid(0, 1));
        bt.insert_duplicate(Value::Int(6), stat_rid(0, 30));

        assert_eq!(bt.stats().total_entries, 4);
        assert_eq!(bt.stats().distinct_keys, 2);

        // Ground truth: reload from a save recomputes independently.
        let path =
            std::env::temp_dir().join(format!("powdb_dup_rebuild_gt_{}", std::process::id()));
        bt.save_to(&path).unwrap();
        let reloaded = BTree::load(&path).unwrap();
        assert_eq!(reloaded.stats().total_entries, bt.stats().total_entries);
        assert_eq!(reloaded.stats().distinct_keys, bt.stats().distinct_keys);
        let _ = std::fs::remove_file(&path);
    }

    // ─── NUL-safe composite keys (v0.16 Workstream 1) ─────────────────────

    /// The three-key repro from the plan: an embedded-NUL value must not
    /// interleave with the keys of a shorter plain value. Before the escape
    /// fix, `lookup_prefix("A")` returned the "A\0" rid too, and
    /// `lookup_prefix("A\0")` returned all three.
    #[test]
    fn lookup_prefix_embedded_nul_disjoint() {
        let mut bt = temp_btree_v2("nul_lookup_prefix");
        bt.key_kind = KeyKind::Composite;
        bt.insert_non_unique(Value::Str("A".into()), stat_rid(0, 5));
        bt.insert_non_unique(Value::Str("A\0".into()), stat_rid(0, 3));
        bt.insert_non_unique(Value::Str("A".into()), stat_rid(0, 7));

        let mut a = bt.lookup_prefix(&Value::Str("A".into()));
        a.sort_by_key(|r| r.slot_index);
        assert_eq!(
            a,
            vec![stat_rid(0, 5), stat_rid(0, 7)],
            "\"A\" must not see \"A\\0\""
        );

        let a_nul = bt.lookup_prefix(&Value::Str("A\0".into()));
        assert_eq!(
            a_nul,
            vec![stat_rid(0, 3)],
            "\"A\\0\" must see only its own rid"
        );

        // Same guarantee after a save/load round trip (v3 file).
        bt.save().unwrap();
        let mut reloaded = BTree::load(bt.file_path()).unwrap();
        reloaded.mark_composite();
        let mut a2 = reloaded.lookup_prefix(&Value::Str("A".into()));
        a2.sort_by_key(|r| r.slot_index);
        assert_eq!(a2, vec![stat_rid(0, 5), stat_rid(0, 7)]);
        assert_eq!(
            reloaded.lookup_prefix(&Value::Str("A\0".into())),
            vec![stat_rid(0, 3)]
        );
        assert_eq!(reloaded.format_version(), BTREE_VERSION, "v3 file on disk");
        cleanup(&bt);
    }

    /// The escape encoding must be prefix-free and order-preserving over
    /// arbitrary byte content: NUL at start/middle/end, repeated NUL, 0xFF
    /// adjacency, and the empty string. Prefix-freeness is what makes each
    /// value's composite-key range disjoint once the raw rid is appended;
    /// order-preservation is what keeps Str range scans correct.
    #[test]
    fn escape_encoding_prefix_free_and_ordered() {
        let samples: Vec<Vec<u8>> = vec![
            vec![],
            vec![0],
            vec![0, 0],
            vec![0x41],
            vec![0x41, 0],
            vec![0, 0x41],
            vec![0x41, 0, 0x42],
            vec![0x41, 0x42],
            vec![0x42],
            vec![0xFF],
            vec![0x41, 0xFF],
            vec![0, 0xFF],
            vec![0xFF, 0],
            vec![0x41, 0, 0xFF],
            vec![0xFF, 0xFF],
        ];
        let enc = |s: &[u8]| {
            let mut b = Vec::new();
            encode_str_escaped(&mut b, s);
            b
        };
        for a in &samples {
            for b in &samples {
                let (ea, eb) = (enc(a), enc(b));
                assert_eq!(
                    ea.cmp(&eb),
                    a.cmp(b),
                    "order must be preserved for {a:?} vs {b:?}"
                );
                if a == b {
                    assert_eq!(ea, eb);
                } else {
                    assert!(
                        !ea.starts_with(&eb) && !eb.starts_with(&ea),
                        "encoding must be prefix-free for {a:?} vs {b:?}"
                    );
                }
            }
        }
    }

    /// Prefix-freeness turned into the property that actually matters: no
    /// value's escaped encoding plus any rid can land inside another value's
    /// [rid_min, rid_max] composite range. The rid's top byte can be 0xFF (the
    /// original bug's bridge), so probe that corner explicitly.
    #[test]
    fn escape_ranges_disjoint_under_any_rid() {
        let values = [
            Value::Str("A".into()),
            Value::Str("A\0".into()),
            Value::Str("A\0\0".into()),
            Value::Str("".into()),
            Value::Str("\0".into()),
            Value::Str("B".into()),
        ];
        // A rid whose big-endian bytes start with 0xFF (page_id high bits set).
        let hot_rid = RowId {
            page_id: 0xFFFF_FFFF,
            slot_index: 0xFFFF,
        };
        for target in &values {
            let lo = BTree::make_prefix_start(target);
            let hi = BTree::make_prefix_end(target);
            for other in &values {
                for rid in [stat_rid(0, 0), hot_rid] {
                    let key = BTree::make_composite_key(other, rid);
                    let in_range = key >= lo && key <= hi;
                    assert_eq!(
                        in_range,
                        other == target,
                        "{other:?} (rid {rid:?}) in range of {target:?}?"
                    );
                }
            }
        }
    }

    /// Twin-engine parity: a non-unique index over mixed NUL/plain strings must
    /// return exactly the ground-truth rids for every value, through inserts,
    /// deletes, and delete-then-reinsert (the shape index-driven updates take).
    #[test]
    fn nonunique_twin_parity_mixed_nul() {
        use std::collections::BTreeMap;

        let mut bt = temp_btree_v2("twin_nul");
        bt.key_kind = KeyKind::Composite;
        // Ground truth: value bytes -> set of rids.
        let mut truth: BTreeMap<Vec<u8>, Vec<RowId>> = BTreeMap::new();

        let values = ["A", "A\0", "A\0\0", "", "\0", "AB", "A\0B", "B"];
        let mut n = 0u16;
        for round in 0..4u16 {
            for v in values {
                let rid = stat_rid(round as u32, n);
                n = n.wrapping_add(1);
                bt.insert_non_unique(Value::Str(v.into()), rid);
                truth.entry(v.as_bytes().to_vec()).or_default().push(rid);
            }
        }

        let check = |bt: &BTree, truth: &BTreeMap<Vec<u8>, Vec<RowId>>| {
            for (bytes, expected) in truth {
                let v = Value::Str(String::from_utf8(bytes.clone()).unwrap());
                let mut got = bt.lookup_prefix(&v);
                got.sort_by_key(|r| (r.page_id, r.slot_index));
                let mut want = expected.clone();
                want.sort_by_key(|r| (r.page_id, r.slot_index));
                assert_eq!(got, want, "lookup parity for {bytes:?}");
            }
        };
        check(&bt, &truth);

        // Delete every "A\0" rid (index-driven delete): "A" must be untouched.
        let a_nul = truth.remove("A\0".as_bytes()).unwrap();
        for rid in &a_nul {
            assert!(bt.delete_non_unique(&Value::Str("A\0".into()), *rid));
        }
        truth.insert(b"A\0".to_vec(), Vec::new());
        check(&bt, &truth);

        // Delete-then-reinsert an "A" rid at a fresh rid (update shape).
        let moved = truth.get_mut(b"A".as_slice()).unwrap().pop().unwrap();
        assert!(bt.delete_non_unique(&Value::Str("A".into()), moved));
        let new_rid = stat_rid(99, 1);
        bt.insert_non_unique(Value::Str("A".into()), new_rid);
        truth.get_mut(b"A".as_slice()).unwrap().push(new_rid);
        check(&bt, &truth);

        // Distinct-key stats count only values with live rids; a value whose
        // rids were all deleted no longer contributes.
        bt.save().unwrap();
        let live: u64 = truth.values().filter(|rids| !rids.is_empty()).count() as u64;
        assert_eq!(bt.stats().distinct_keys, live, "distinct == live values");
        cleanup(&bt);
    }

    #[test]
    fn stats_composite_insert_delete_leaf_neighbor_matches_recount() {
        let mut bt = temp_btree_v2("comp_neighbor");
        bt.key_kind = KeyKind::Composite;
        let mut inserted: Vec<(Value, RowId)> = Vec::new();
        // Mix ascending, reverse, and high-duplicate keys spanning multiple
        // leaves so inserts/deletes hit pos == 0, interior, pos == len, and
        // emptied leaves.
        for i in (0..1_200u32).rev() {
            let key = Value::Str(format!("u{:04}", i % 180));
            let rid = stat_rid(i / 30, (i % 30) as u16);
            bt.insert_non_unique_ref(&key, rid);
            inserted.push((key, rid));
        }
        // Add a single hot key with 350 entries (spans >1 leaf on its own).
        for j in 0..350u32 {
            let key = Value::Str("hot_key".into());
            let rid = stat_rid(100 + j / 30, (j % 30) as u16);
            bt.insert_non_unique_ref(&key, rid);
            inserted.push((key, rid));
        }

        let live_stats = bt.stats();
        bt.recount();
        assert_eq!(
            live_stats,
            bt.stats(),
            "stats after inserts must match recount"
        );

        // Delete half the keys, including whole leaves and partial groups.
        for (idx, (k, rid)) in inserted.iter().enumerate() {
            if idx % 2 == 0 || (200..500).contains(&idx) {
                assert!(bt.delete_non_unique(k, *rid));
            }
        }
        let after_del = bt.stats();
        bt.recount();
        assert_eq!(
            after_del,
            bt.stats(),
            "stats after deletes must match recount"
        );

        // Re-insert into a tree containing emptied leaves.
        for (idx, (k, rid)) in inserted.iter().enumerate() {
            if idx % 4 == 0 {
                bt.insert_non_unique_ref(k, *rid);
            }
        }
        let after_reinsert = bt.stats();
        bt.recount();
        assert_eq!(
            after_reinsert,
            bt.stats(),
            "stats after reinserts must match recount"
        );
        cleanup(&bt);
    }

    #[test]
    fn test_delete_many_sorted_composite_matches_per_key_and_recount() {
        let mut bt_batch = temp_btree_v2("del_many_comp_a");
        bt_batch.key_kind = KeyKind::Composite;
        let mut bt_single = temp_btree_v2("del_many_comp_b");
        bt_single.key_kind = KeyKind::Composite;

        let mut all: Vec<(Value, RowId)> = Vec::new();
        // Mix: singletons (1 entry), pairs (2 entries), groups of 5, and a
        // 300-entry multi-leaf group.
        for i in 0..400u32 {
            let v = Value::Str(format!("solo_{i:04}"));
            let rid = stat_rid(1, i as u16);
            all.push((v, rid));
        }
        for i in 0..200u32 {
            for r in 0..2u16 {
                let v = Value::Str(format!("pair_{i:04}"));
                let rid = stat_rid(2 + r as u32, i as u16);
                all.push((v, rid));
            }
        }
        for i in 0..150u32 {
            for r in 0..5u16 {
                let v = Value::Str(format!("grp_{i:04}"));
                let rid = stat_rid(10 + r as u32, i as u16);
                all.push((v, rid));
            }
        }
        for r in 0..320u32 {
            let v = Value::Str("mega_group".into());
            let rid = stat_rid(50 + r / 64, (r % 64) as u16);
            all.push((v, rid));
        }

        for (v, rid) in &all {
            bt_batch.insert_non_unique_ref(v, *rid);
            bt_single.insert_non_unique_ref(v, *rid);
        }

        // Delete: all of some singletons, 1 of some pairs, both of other pairs,
        // whole leaf runs in mega_group, and a few non-existent keys.
        let mut to_delete: Vec<Value> = Vec::new();
        for (idx, (v, rid)) in all.iter().enumerate() {
            let delete_it = match v {
                Value::Str(s) if s.starts_with("solo_") => idx % 3 == 0,
                Value::Str(s) if s.starts_with("pair_") => {
                    let n: u32 = s[5..].parse().unwrap();
                    n.is_multiple_of(3) || (n % 3 == 1 && rid.page_id == 2)
                }
                Value::Str(s) if s.starts_with("grp_") => rid.page_id != 12,
                Value::Str(s) if s == "mega_group" => rid.page_id != 52,
                _ => false,
            };
            if delete_it {
                assert!(bt_single.delete_non_unique(v, *rid));
                to_delete.push(BTree::make_composite_key(v, *rid));
            }
        }
        // Include a missing key and a duplicate key to test robustness.
        to_delete.push(BTree::make_composite_key(
            &Value::Str("missing_key".into()),
            stat_rid(999, 1),
        ));
        if let Some(first) = to_delete.first().cloned() {
            to_delete.push(first);
        }
        to_delete.sort_unstable();

        let removed = bt_batch.delete_many_sorted(&to_delete);
        assert_eq!(
            removed as u64,
            all.len() as u64 - bt_single.stats().total_entries
        );
        assert_eq!(
            bt_batch.stats(),
            bt_single.stats(),
            "batch delete stats must match per-key delete"
        );
        let batch_stats = bt_batch.stats();
        bt_batch.recount();
        assert_eq!(
            batch_stats,
            bt_batch.stats(),
            "batch delete stats must match recount"
        );
        assert_eq!(bt_batch.ordered_pairs(), bt_single.ordered_pairs());

        cleanup(&bt_batch);
        cleanup(&bt_single);
    }

    #[test]
    fn test_delete_many_sorted_raw_unique_str() {
        let mut bt = temp_btree("del_many_raw_str");
        for i in 0..800u32 {
            bt.insert(Value::Str(format!("k{i:04}")), stat_rid(1, i as u16));
        }
        let mut victims: Vec<Value> = (0..800u32)
            .filter(|i| i % 4 == 0)
            .map(|i| Value::Str(format!("k{i:04}")))
            .collect();
        victims.push(Value::Str("k9999".into()));
        victims.sort_unstable();

        let removed = bt.delete_many_sorted(&victims);
        assert_eq!(removed, 200);
        assert_eq!(bt.stats().total_entries, 600);
        assert_eq!(bt.stats().distinct_keys, 600);
        let s = bt.stats();
        bt.recount();
        assert_eq!(s, bt.stats());
        cleanup(&bt);
    }

    #[test]
    fn bounded_estimation_never_walks_whole_skewed_tree() {
        // Miri interprets every insert: two 20,000-entry trees alone ran the
        // `btree-stats` miri shard past its 20 minute limit. 2,000 rows still
        // put the hot key and the broad range far past the walk cap, so the
        // bounded paths are what the assertions exercise at either size.
        bounded_estimation_case(if cfg!(miri) { 2_000 } else { 20_000 });
    }

    /// The miri size must keep proving the bound natively too, or shrinking it
    /// could quietly turn every assertion into an exact walk.
    #[test]
    #[cfg(not(miri))]
    fn bounded_estimation_miri_size_still_exercises_the_bound() {
        bounded_estimation_case(2_000);
    }

    fn bounded_estimation_case(n: i64) {
        let tag = format!("bounded_est_{n}");
        let mut comp = temp_btree_v2(&format!("{tag}_comp"));
        let mut unique = temp_btree_v2(&format!("{tag}_unique"));
        // 95% of rows carry key=0 (hot); the rest carry keys 1..=rare_n.
        let hot_n = n * 95 / 100;
        let rare_n = n - hot_n;
        assert!(hot_n > DEFAULT_ESTIMATE_WALK_CAP as i64 && rare_n >= 42);
        for i in 0..n {
            let rid = stat_rid((i / 256) as u32, (i % 256) as u16);
            let k = if i < hot_n { 0 } else { i - hot_n + 1 };
            comp.insert_non_unique_int(k, rid);
            unique.insert_int(i, rid);
        }
        // Hot prefix: bounded walk stops at <= 8 leaves, positional rank sees
        // most of the table.
        let hot = comp.estimate_prefix(&Value::Int(0), DEFAULT_ESTIMATE_WALK_CAP);
        assert!(
            hot.visited_leaves <= DEFAULT_ESTIMATE_MAX_LEAVES,
            "hot estimate walked {} leaves",
            hot.visited_leaves
        );
        assert!(!hot.exact);
        assert!(
            hot.estimated_rows >= (n * 7 / 10) as u64 && hot.estimated_rows <= n as u64,
            "hot estimate should reflect ~{hot_n} rows, got {}",
            hot.estimated_rows
        );
        // Rare prefix: exact count = 1 in <= 2 leaves.
        let rare = comp.estimate_prefix(&Value::Int(42), DEFAULT_ESTIMATE_WALK_CAP);
        assert!(rare.exact);
        assert_eq!(rare.estimated_rows, 1);
        assert!(rare.visited_leaves <= 2);

        // Selective composite range over the last 10 rare keys: exact = 10 in
        // <= 2 leaves.
        let sel_range = comp.estimate_composite_range(
            Some((&Value::Int(rare_n - 9), true)),
            Some((&Value::Int(rare_n), true)),
            DEFAULT_ESTIMATE_WALK_CAP,
        );
        assert!(sel_range.exact);
        assert_eq!(sel_range.estimated_rows, 10);
        assert!(sel_range.visited_leaves <= 2);

        // Exclusive composite range (0, 5): exact = 4 (keys 1, 2, 3, 4).
        let excl_range = comp.estimate_composite_range(
            Some((&Value::Int(0), false)),
            Some((&Value::Int(5), false)),
            DEFAULT_ESTIMATE_WALK_CAP,
        );
        assert!(excl_range.exact);
        assert_eq!(excl_range.estimated_rows, 4);

        // Broad unique range [100, n - 100]: <= 8 leaves walked, estimates
        // most of the table.
        let broad = unique.estimate_raw_range(
            Bound::Included(&Value::Int(100)),
            Bound::Included(&Value::Int(n - 100)),
            DEFAULT_ESTIMATE_WALK_CAP,
        );
        assert!(broad.visited_leaves <= DEFAULT_ESTIMATE_MAX_LEAVES);
        assert!(!broad.exact);
        assert!(
            broad.estimated_rows >= (n * 3 / 4) as u64 && broad.estimated_rows <= n as u64,
            "broad range estimate got {}",
            broad.estimated_rows
        );

        // Selective unique range over the last 50 keys: exact = 50.
        let tight = unique.estimate_raw_range(
            Bound::Included(&Value::Int(n - 50)),
            Bound::Included(&Value::Int(n - 1)),
            DEFAULT_ESTIMATE_WALK_CAP,
        );
        assert!(tight.exact);
        assert_eq!(tight.estimated_rows, 50);

        cleanup(&comp);
        cleanup(&unique);
    }

    #[test]
    fn range_skip_and_rev_match_reference_across_bounds_offsets_and_deletions() {
        let mut bt = temp_btree_v2("range_skip_rev");
        let n = 1_200i64;
        // Insert in scrambled order so splits occur across multiple leaves.
        for i in 0..n {
            let k = (i * 7919) % n;
            bt.insert_int(
                k,
                RowId {
                    page_id: (k / 100) as u32,
                    slot_index: (k % 100) as u16,
                },
            );
        }
        // Delete a wide band covering multiple full leaves to produce empty leaves.
        let mut deleted = std::collections::HashSet::new();
        for k in 300..750 {
            assert!(bt.delete_int(k));
            deleted.insert(k);
        }
        let all_live: Vec<(i64, RowId)> = (0..n)
            .filter(|k| !deleted.contains(k))
            .map(|k| {
                (
                    k,
                    RowId {
                        page_id: (k / 100) as u32,
                        slot_index: (k % 100) as u16,
                    },
                )
            })
            .collect();

        let bounds = [
            Bound::Unbounded,
            Bound::Included(Value::Int(0)),
            Bound::Excluded(Value::Int(0)),
            Bound::Included(Value::Int(299)),
            Bound::Excluded(Value::Int(299)),
            Bound::Included(Value::Int(500)),
            Bound::Excluded(Value::Int(500)),
            Bound::Included(Value::Int(750)),
            Bound::Excluded(Value::Int(750)),
            Bound::Included(Value::Int(1199)),
            Bound::Excluded(Value::Int(1199)),
            Bound::Included(Value::Int(2000)),
        ];
        let skips = [0usize, 1, 7, 130, 350, 749, 750, 2000];

        let matches_range = |k: i64, start: Bound<&Value>, end: Bound<&Value>| -> bool {
            let ok_lo = match start {
                Bound::Unbounded => true,
                Bound::Included(Value::Int(s)) => k >= *s,
                Bound::Excluded(Value::Int(s)) => k > *s,
                _ => unreachable!(),
            };
            let ok_hi = match end {
                Bound::Unbounded => true,
                Bound::Included(Value::Int(e)) => k <= *e,
                Bound::Excluded(Value::Int(e)) => k < *e,
                _ => unreachable!(),
            };
            ok_lo && ok_hi
        };

        for start in &bounds {
            for end in &bounds {
                let expected_asc: Vec<RowId> = all_live
                    .iter()
                    .filter(|(k, _)| matches_range(*k, start.as_ref(), end.as_ref()))
                    .map(|(_, rid)| *rid)
                    .collect();
                let mut expected_desc = expected_asc.clone();
                expected_desc.reverse();

                for &skip in &skips {
                    let mut got_asc = Vec::new();
                    bt.try_for_each_range_skip(
                        start.as_ref(),
                        end.as_ref(),
                        skip,
                        || Ok::<(), ()>(()),
                        |_k, rid| {
                            got_asc.push(rid);
                            Ok(ControlFlow::Continue(()))
                        },
                    )
                    .unwrap();
                    let want_asc: Vec<RowId> = expected_asc.iter().skip(skip).copied().collect();
                    assert_eq!(
                        got_asc, want_asc,
                        "asc mismatch start={start:?} end={end:?} skip={skip}"
                    );

                    let mut got_desc = Vec::new();
                    bt.try_for_each_range_rev(
                        start.as_ref(),
                        end.as_ref(),
                        skip,
                        || Ok::<(), ()>(()),
                        |_k, rid| {
                            got_desc.push(rid);
                            Ok(ControlFlow::Continue(()))
                        },
                    )
                    .unwrap();
                    let want_desc: Vec<RowId> = expected_desc.iter().skip(skip).copied().collect();
                    assert_eq!(
                        got_desc, want_desc,
                        "desc mismatch start={start:?} end={end:?} skip={skip}"
                    );
                }

                // Early Break after 5 items on both asc and desc.
                let mut got_asc_5 = Vec::new();
                bt.try_for_each_range_skip(
                    start.as_ref(),
                    end.as_ref(),
                    3,
                    || Ok::<(), ()>(()),
                    |_k, rid| {
                        got_asc_5.push(rid);
                        Ok(if got_asc_5.len() == 5 {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        })
                    },
                )
                .unwrap();
                let want_asc_5: Vec<RowId> = expected_asc.iter().skip(3).take(5).copied().collect();
                assert_eq!(got_asc_5, want_asc_5);

                let mut got_desc_5 = Vec::new();
                bt.try_for_each_range_rev(
                    start.as_ref(),
                    end.as_ref(),
                    3,
                    || Ok::<(), ()>(()),
                    |_k, rid| {
                        got_desc_5.push(rid);
                        Ok(if got_desc_5.len() == 5 {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        })
                    },
                )
                .unwrap();
                let want_desc_5: Vec<RowId> =
                    expected_desc.iter().skip(3).take(5).copied().collect();
                assert_eq!(got_desc_5, want_desc_5);
            }
        }

        // Checkpoint error must abort reverse walk immediately.
        let mut checkpoints = 0usize;
        let mut visited = 0usize;
        let err = bt.try_for_each_range_rev(
            Bound::Unbounded,
            Bound::Unbounded,
            0,
            || {
                checkpoints += 1;
                if checkpoints >= 3 {
                    Err("cancelled")
                } else {
                    Ok(())
                }
            },
            |_k, _rid| {
                visited += 1;
                Ok(ControlFlow::Continue(()))
            },
        );
        assert_eq!(err, Err("cancelled"));
        assert!(visited < all_live.len());
        cleanup(&bt);
    }

    #[test]
    fn test_non_unique_insert_many_sorted_after_deletes_and_reopen() {
        let mut bt_batch = temp_btree_v2("ins_many_comp_batch");
        bt_batch.format_version = BTREE_VERSION;
        bt_batch.key_kind = KeyKind::Composite;
        let mut bt_single = temp_btree_v2("ins_many_comp_single");
        bt_single.format_version = BTREE_VERSION;
        bt_single.key_kind = KeyKind::Composite;

        // Seed 1,200 composite keys across ~5 leaves, then delete an entire
        // middle range to create empty/underfull leaves and stale separators.
        let mut del_keys = Vec::new();
        for i in 0..1_200u32 {
            let group = i % 150;
            let val = Value::Str(format!("g{group:04}"));
            let rid = stat_rid(1 + i / 200, (i % 200) as u16);
            bt_batch.insert_non_unique_ref(&val, rid);
            bt_single.insert_non_unique_ref(&val, rid);
            if (30..90).contains(&group) {
                del_keys.push(BTree::make_composite_key(&val, rid));
            }
        }
        del_keys.sort_unstable();
        bt_batch.delete_many_sorted(&del_keys);
        for k in &del_keys {
            bt_single.delete(k);
        }

        // Now bulk-insert 2,000 mixed keys: some sharing existing prefixes,
        // some filling deleted prefix gaps, some brand-new prefixes, plus a
        // few exact overwrites and intra-batch duplicates.
        let mut entries = Vec::with_capacity(2_010);
        for i in 0..2_000u32 {
            let group = (i * 37) % 300;
            let val = Value::Str(format!("g{group:04}"));
            let rid = stat_rid(20 + i / 200, (i % 200) as u16);
            let ck = BTree::make_composite_key(&val, rid);
            entries.push((ck.clone(), rid));
            bt_single.insert(ck, rid);
        }
        // Overwrite an existing entry and add an intra-batch duplicate.
        let dup_val = Value::Str("g0005".into());
        let dup_rid = stat_rid(1, 5);
        let dup_ck = BTree::make_composite_key(&dup_val, dup_rid);
        entries.push((dup_ck.clone(), dup_rid));
        bt_single.insert(dup_ck, dup_rid);

        bt_batch.insert_many_sorted(entries);

        assert_eq!(
            bt_batch.stats(),
            bt_single.stats(),
            "batch insert stats must match per-key insert"
        );
        let batch_stats = bt_batch.stats();
        bt_batch.recount();
        assert_eq!(
            batch_stats,
            bt_batch.stats(),
            "batch insert stats must match recount"
        );
        assert_eq!(bt_batch.ordered_pairs(), bt_single.ordered_pairs());

        // Verify point lookups and save/load round-trip on the rebuilt tree.
        for g in [0u32, 5, 45, 149, 250, 299] {
            let v = Value::Str(format!("g{g:04}"));
            assert_eq!(bt_batch.lookup_prefix(&v), bt_single.lookup_prefix(&v));
        }
        bt_batch.save().unwrap();
        let mut reloaded = BTree::load(bt_batch.file_path()).unwrap();
        reloaded.mark_composite();
        assert_eq!(reloaded.ordered_pairs(), bt_single.ordered_pairs());
        assert_eq!(reloaded.stats(), bt_single.stats());

        cleanup(&bt_batch);
        cleanup(&bt_single);
    }

    #[test]
    fn test_insert_many_sorted_raw_from_empty_and_merge() {
        let mut bt = temp_btree("ins_many_raw");
        let first: Vec<(Value, RowId)> = (0..600i64)
            .rev()
            .map(|i| (Value::Int(i * 2), stat_rid(1, i as u16)))
            .collect();
        bt.insert_many_sorted(first);
        assert_eq!(bt.stats().total_entries, 600);
        assert_eq!(bt.stats().distinct_keys, 600);

        let mut second: Vec<(Value, RowId)> = (0..600i64)
            .map(|i| (Value::Int(i * 2 + 1), stat_rid(2, i as u16)))
            .collect();
        // Include overwrites of existing keys.
        second.push((Value::Int(10), stat_rid(9, 9)));
        second.push((Value::Int(10), stat_rid(9, 10)));
        bt.insert_many_sorted(second);

        assert_eq!(bt.stats().total_entries, 1200);
        assert_eq!(bt.stats().distinct_keys, 1200);
        assert_eq!(bt.lookup_int(10), Some(stat_rid(9, 10)));
        for i in 0..1200i64 {
            assert!(bt.lookup_int(i).is_some(), "missing key {i}");
        }
        let s = bt.stats();
        bt.recount();
        assert_eq!(s, bt.stats());
        cleanup(&bt);
    }

    #[test]
    fn composite_range_skip_and_rev_match_reference_with_ties_and_nuls() {
        let path = std::env::temp_dir()
            .join(format!("powdb_btree_comp_range_{}.idx", std::process::id(),));
        let _ = std::fs::remove_file(&path);
        let mut bt = BTree::create_non_unique(&path).unwrap();

        let keys = ["", "\0", "A", "A\0", "A\0\0", "AA", "B", "C"];
        let mut expected: Vec<(String, RowId)> = Vec::new();
        for (ki, &k) in keys.iter().enumerate() {
            // Multiple duplicates per key, enough to span leaves across the tree.
            for rep in 0..80u32 {
                let rid = RowId {
                    page_id: rep,
                    slot_index: ki as u16,
                };
                bt.insert_non_unique(Value::Str(k.to_string()), rid);
                expected.push((k.to_string(), rid));
            }
        }
        expected.sort_by(|(lk, lr), (rk, rr)| {
            lk.cmp(rk)
                .then_with(|| (lr.page_id, lr.slot_index).cmp(&(rr.page_id, rr.slot_index)))
        });

        let bounds = [
            Bound::Unbounded,
            Bound::Included(Value::Str("".into())),
            Bound::Excluded(Value::Str("".into())),
            Bound::Included(Value::Str("A".into())),
            Bound::Excluded(Value::Str("A".into())),
            Bound::Included(Value::Str("A\0".into())),
            Bound::Excluded(Value::Str("A\0".into())),
            Bound::Included(Value::Str("B".into())),
            Bound::Excluded(Value::Str("B".into())),
        ];

        for start in &bounds {
            for end in &bounds {
                let want_asc: Vec<RowId> = expected
                    .iter()
                    .filter(|(k, _)| {
                        let ok_lo = match start {
                            Bound::Unbounded => true,
                            Bound::Included(Value::Str(s)) => k >= s,
                            Bound::Excluded(Value::Str(s)) => k > s,
                            _ => unreachable!(),
                        };
                        let ok_hi = match end {
                            Bound::Unbounded => true,
                            Bound::Included(Value::Str(e)) => k <= e,
                            Bound::Excluded(Value::Str(e)) => k < e,
                            _ => unreachable!(),
                        };
                        ok_lo && ok_hi
                    })
                    .map(|(_, rid)| *rid)
                    .collect();

                for skip in [0usize, 5, 160, 400] {
                    let mut got_asc = Vec::new();
                    bt.try_for_each_composite_range_skip(
                        start.as_ref(),
                        end.as_ref(),
                        skip,
                        || Ok::<(), ()>(()),
                        |_prefix, rid| {
                            got_asc.push(rid);
                            Ok(ControlFlow::Continue(()))
                        },
                    )
                    .unwrap();
                    let expected_slice: Vec<RowId> = want_asc.iter().skip(skip).copied().collect();
                    assert_eq!(
                        got_asc, expected_slice,
                        "composite asc start={start:?} end={end:?} skip={skip}"
                    );
                }

                // Reverse walk yields descending (key, rid); grouping by prefix
                // and reversing each group must recover descending key + ascending rid.
                let mut want_desc_stable: Vec<(String, RowId)> = expected
                    .iter()
                    .filter(|(k, _)| {
                        let ok_lo = match start {
                            Bound::Unbounded => true,
                            Bound::Included(Value::Str(s)) => k >= s,
                            Bound::Excluded(Value::Str(s)) => k > s,
                            _ => unreachable!(),
                        };
                        let ok_hi = match end {
                            Bound::Unbounded => true,
                            Bound::Included(Value::Str(e)) => k <= e,
                            Bound::Excluded(Value::Str(e)) => k < e,
                            _ => unreachable!(),
                        };
                        ok_lo && ok_hi
                    })
                    .cloned()
                    .collect();
                want_desc_stable.sort_by(|(lk, lr), (rk, rr)| {
                    rk.cmp(lk)
                        .then_with(|| (lr.page_id, lr.slot_index).cmp(&(rr.page_id, rr.slot_index)))
                });
                let want_desc_rids: Vec<RowId> =
                    want_desc_stable.into_iter().map(|(_, rid)| rid).collect();

                let mut got_desc_rids = Vec::new();
                let mut cur_prefix: Option<Vec<u8>> = None;
                let mut group: Vec<RowId> = Vec::new();
                bt.try_for_each_composite_range_rev(
                    start.as_ref(),
                    end.as_ref(),
                    || Ok::<(), ()>(()),
                    |prefix, rid| {
                        if cur_prefix.as_deref() != Some(prefix) {
                            got_desc_rids.extend(group.drain(..).rev());
                            cur_prefix = Some(prefix.to_vec());
                        }
                        group.push(rid);
                        Ok(ControlFlow::Continue(()))
                    },
                )
                .unwrap();
                got_desc_rids.extend(group.drain(..).rev());
                assert_eq!(
                    got_desc_rids, want_desc_rids,
                    "composite desc start={start:?} end={end:?}"
                );
            }
        }
        cleanup(&bt);
    }

    #[test]
    fn test_lookup_int_compact_nodes_and_branchless_bounds() {
        // 1. Exhaustive verification of branchless lower_bound_i64 / upper_bound_i64
        // against std slice::partition_point across empty, odd, even, duplicate, and
        // extreme-value slices.
        let slices: &[&[i64]] = &[
            &[],
            &[0],
            &[i64::MIN, i64::MAX],
            &[-10, -5, 0, 5, 10],
            &[1, 2, 2, 2, 3, 4, 4, 9],
            &[1, 3, 5, 7, 9, 11, 13, 15, 17],
        ];
        let probes = [
            i64::MIN,
            i64::MIN + 1,
            -11,
            -10,
            -6,
            -5,
            0,
            1,
            2,
            3,
            4,
            5,
            8,
            9,
            10,
            15,
            17,
            18,
            i64::MAX - 1,
            i64::MAX,
        ];
        for s in slices {
            for &p in &probes {
                assert_eq!(
                    lower_bound_i64(s, p),
                    s.partition_point(|&k| k < p),
                    "lower_bound mismatch for slice={s:?} target={p}"
                );
                assert_eq!(
                    upper_bound_i64(s, p),
                    s.partition_point(|&k| k <= p),
                    "upper_bound mismatch for slice={s:?} target={p}"
                );
            }
        }

        // 2. cmp_int_with_value must match Value::Int(a).cmp(&b) across all Value variants.
        let targets = [
            Value::Empty,
            Value::Int(i64::MIN),
            Value::Int(-1),
            Value::Int(0),
            Value::Int(42),
            Value::Int(i64::MAX),
            Value::Float(f64::NEG_INFINITY),
            Value::Float(-0.0),
            Value::Float(0.0),
            Value::Float(42.0),
            Value::Float(42.5),
            Value::Float(f64::INFINITY),
            Value::Float(f64::NAN),
            Value::Bool(false),
            Value::Bool(true),
            Value::Str("42".into()),
            Value::DateTime(-1),
            Value::DateTime(0),
            Value::DateTime(42),
            Value::Uuid([0u8; 16]),
            Value::Bytes(vec![1, 2, 3]),
            Value::Json(vec![0u8].into()),
        ];
        for a in [i64::MIN, -1, 0, 42, i64::MAX] {
            for b in &targets {
                assert_eq!(
                    cmp_int_with_value(a, b),
                    Value::Int(a).cmp(b),
                    "cmp_int_with_value({a}, {b:?}) diverged from Value::Ord"
                );
            }
        }

        // 3. Pure-int tree stays compact across insert_int, save, and load, and
        // seamlessly promotes to Generic if a mixed-type key arrives.
        let mut bt = temp_btree("compact_int");
        let n = if cfg!(miri) { 300i64 } else { 1500i64 };
        for i in 0..n {
            bt.insert_int(
                i * 3,
                RowId {
                    page_id: (i / 100) as u32 + 1,
                    slot_index: (i % 100) as u16,
                },
            );
        }
        assert!(bt.nodes.iter().all(|node| match node {
            Node::Internal { keys, .. } | Node::Leaf { keys, .. } => {
                matches!(keys, NodeKeys::Int(_))
            }
        }));
        bt.save().unwrap();
        let mut reloaded = BTree::load(bt.file_path()).unwrap();
        assert!(reloaded.nodes.iter().all(|node| match node {
            Node::Internal { keys, .. } | Node::Leaf { keys, .. } => {
                matches!(keys, NodeKeys::Int(_))
            }
        }));
        for i in 0..n {
            let expected = Some(RowId {
                page_id: (i / 100) as u32 + 1,
                slot_index: (i % 100) as u16,
            });
            assert_eq!(reloaded.lookup_int(i * 3), expected);
            assert_eq!(reloaded.lookup(&Value::Int(i * 3)), expected);
            assert_eq!(reloaded.lookup_int(i * 3 + 1), None);
        }
        // Cross-type lookup (Float/DateTime) against compact Int nodes matches Value::Ord.
        assert_eq!(
            reloaded.lookup(&Value::Float(9.0)),
            reloaded.lookup(&Value::Int(9))
        );
        assert_eq!(
            reloaded.lookup(&Value::DateTime(9)),
            reloaded.lookup(&Value::Int(9))
        );
        // Mixed-type insert promotes the touched node cleanly without losing any key.
        reloaded.insert(
            Value::Str("mixed".into()),
            RowId {
                page_id: 99,
                slot_index: 1,
            },
        );
        assert_eq!(
            reloaded.lookup(&Value::Str("mixed".into())),
            Some(RowId {
                page_id: 99,
                slot_index: 1,
            })
        );
        for i in 0..n {
            assert!(reloaded.lookup_int(i * 3).is_some());
        }
        cleanup(&bt);
    }
}
