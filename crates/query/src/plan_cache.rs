//! Plan cache — Mission D9.
//!
//! Two queries that differ only in literal values share the same parsed +
//! planned tree. Re-running the lexer + parser + planner on every call is
//! pure overhead — easily 1-3μs per query, which is the entire budget on
//! sub-microsecond workloads like `update_by_pk`. SQLite gets around this
//! with `prepare_cached`; we get around it with this cache.
//!
//! ## How it works
//!
//! 1. [`crate::canonicalize::canonicalize`] lexes the input and produces
//!    `(canonical_hash, literals)`. The hash collapses literal *values*
//!    into placeholders, so `User filter .id = 1` and `User filter .id = 2`
//!    have the same hash.
//! 2. On the first call, [`PlanCache::insert`] stores the planned tree
//!    keyed by the canonical hash. The plan still has the *first call's*
//!    literal values baked into its `Expr::Literal` nodes — that's fine,
//!    we'll overwrite them on subsequent hits.
//! 3. On a subsequent call, [`PlanCache::get_with_substitution`] clones
//!    the cached plan and walks it depth-first, replacing each
//!    `Expr::Literal` it finds (in source order) with the corresponding
//!    literal from the new query.
//!
//! The walk order is **deterministic and matches the source order of the
//! literal list collected by `canonicalize`** — see the per-PlanNode
//! comments below for the exact traversal contract.

use crate::ast::{Assignment, Expr, Literal};
use crate::canonicalize::FastLiteral;
use crate::plan::PlanNode;
use powdb_storage::types::TypeId;
use rustc_hash::FxHashMap;

/// Cached metadata for a single-row, all-literal `PlanNode::Insert { returning: false }`
/// stored inside [`PlanCache`]. Lets `Engine::execute_powql_inner` execute
/// repeated inserts directly from canonicalized literals without cloning the
/// cached `PlanNode::Insert` or re-resolving table/column slots.
pub(crate) struct CachedLiteralInsert {
    pub(crate) table: String,
    pub(crate) fields: Vec<String>,
    /// Cached `(structure_generation, table_slot, col_indices, required_positions)`
    /// validated in O(1) via `Catalog::structure_generation()`.
    pub(crate) resolved: Option<(u64, usize, Vec<usize>, Vec<usize>)>,
}

/// Generation-guarded direct execution metadata for single-literal point
/// lookups (`IndexScan` or plain-field `Project(IndexScan)`).
///
/// Checked in O(1) against `Catalog::structure_generation()` before execution;
/// any DDL or rollback bumps the generation and falls back to full lowering.
#[derive(Clone)]
pub(crate) struct PointIndexFast {
    pub(crate) structure_generation: u64,
    pub(crate) table_name: String,
    pub(crate) table_slot: usize,
    pub(crate) indexed_col_slot: usize,
    pub(crate) col_type: TypeId,
    pub(crate) unique: bool,
    pub(crate) is_int: bool,
    pub(crate) columns: Vec<String>,
    /// `None` = full row (`IndexScan`), `Some(indices)` = plain-field `Project(IndexScan)`.
    pub(crate) proj_indices: Option<Vec<usize>>,
}

struct CacheEntry {
    canonical: Vec<u8>,
    plan: PlanNode,
    point_fast: Option<PointIndexFast>,
    checked_generation: u64,
    literal_insert: Option<CachedLiteralInsert>,
}

/// Result of a zero-clone plan-cache lookup on `&mut PlanCache`.
pub(crate) enum CacheLookup<'a> {
    /// Cache hit with generation-valid point-index fast-path metadata.
    PointFast(&'a PointIndexFast, &'a PlanNode),
    /// Cache hit on a single-row, all-literal `Insert` whose literal count
    /// matches the query (only from [`PlanCache::lookup_for_write`]). The
    /// caller executes it from the literals without cloning the template.
    LiteralInsert(&'a mut CachedLiteralInsert, &'a PlanNode),
    /// Cache hit without active fast-path metadata (caller substitutes into a clone).
    Plan {
        template: &'a PlanNode,
        needs_fast_refresh: bool,
    },
    /// Miss or canonical-form collision.
    Miss,
}

/// Owned result of a plan-cache lookup for `&self` (read-only) callers so the
/// plan-cache mutex is released before any B-tree or heap work runs.
pub(crate) enum ReadonlyCacheLookup {
    PointFast(PointIndexFast),
    Plan(PlanNode),
    /// Cached plan is not read-only (caller escalates with `ReadonlyNeedsWrite`).
    NotReadOnly,
    /// Cache miss (no stats mutated yet so non-read-only uncached queries do
    /// not bump miss counts).
    Miss,
    /// Hash collision (already counted as collision + miss).
    Collision,
}

/// Single-slot MRU exact-slice template (`<prefix><literal><suffix>`) for the
/// most recently matched single-literal [`PointIndexFast`] query.
///
/// Boundaries are restricted to bytes that cannot merge with an adjacent
/// integer or unescaped ASCII string literal during lexing, so a match is
/// guaranteed to tokenize to the exact same canonical form as the cached plan
/// without initializing `FastCanonicalForm`, hashing, or probing `FxHashMap`.
struct PointFastTemplate {
    prefix: Box<[u8]>,
    suffix: Box<[u8]>,
    structure_generation: u64,
    fast: PointIndexFast,
}

#[inline]
fn is_safe_point_fast_span(bytes: &[u8], start: usize, end: usize) -> bool {
    if start == 0 || end > bytes.len() || start >= end {
        return false;
    }
    let prev = bytes[start - 1];
    if !matches!(prev, b' ' | b'\t' | b'\n' | b'\r' | b'=' | b'(' | b',') {
        return false;
    }
    if end < bytes.len() {
        let next = bytes[end];
        if !matches!(
            next,
            b' ' | b'\t' | b'\n' | b'\r' | b'{' | b'}' | b')' | b';' | b','
        ) {
            return false;
        }
    }
    true
}

#[inline]
fn parse_inline_int(mid: &[u8]) -> Option<i64> {
    if mid.is_empty() {
        return None;
    }
    let (neg, digits) = if mid[0] == b'-' {
        (true, &mid[1..])
    } else {
        (false, mid)
    };
    if digits.is_empty() || digits.len() > 18 {
        return None;
    }
    let mut acc: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc * 10 + (b - b'0') as i64;
    }
    Some(if neg { -acc } else { acc })
}

impl PointFastTemplate {
    #[inline]
    fn match_input<'a>(&self, input: &'a str) -> Option<FastLiteral<'a>> {
        let bytes = input.as_bytes();
        let prefix_len = self.prefix.len();
        let suffix_len = self.suffix.len();
        if bytes.len() <= prefix_len + suffix_len {
            return None;
        }
        if !bytes.starts_with(&self.prefix) || !bytes.ends_with(&self.suffix) {
            return None;
        }
        let mid_end = bytes.len() - suffix_len;
        let mid = &bytes[prefix_len..mid_end];
        match self.fast.col_type {
            TypeId::Int => parse_inline_int(mid).map(FastLiteral::Int),
            TypeId::Str => {
                if mid.len() < 2
                    || mid[0] != b'"'
                    || mid[mid.len() - 1] != b'"'
                    || mid.len() - 2 > 16 * 1024 * 1024
                {
                    return None;
                }
                let inner = &mid[1..mid.len() - 1];
                if inner.iter().any(|&b| b >= 0x80 || b == b'"' || b == b'\\') {
                    return None;
                }
                Some(FastLiteral::Str(&input[prefix_len + 1..mid_end - 1]))
            }
            _ => None,
        }
    }
}

/// LRU-ish plan cache keyed by canonical query hash.
///
/// Mission F: uses FxHashMap. The keys are u64 hashes (already pre-hashed
/// by `canonicalize`), so SipHash is pure overhead — Fx is much cheaper for
/// the integer-keyed lookup.
pub struct PlanCache {
    /// Keyed by canonical hash; each entry keeps the canonical byte stream
    /// its hash covers, re-compared on every hit (see `hash_collisions`).
    cache: FxHashMap<u64, CacheEntry>,
    /// Single-slot MRU prefix/suffix template for the most recent
    /// single-literal [`PointIndexFast`] shape. Cleared on eviction/clear/DDL.
    last_point_fast: Option<PointFastTemplate>,
    capacity: usize,
    pub hits: u64,
    pub misses: u64,
    /// Hits whose stored canonical form did not match the presented one: a
    /// 64-bit FNV collision (or an engineered one). Counted separately from
    /// `misses` so a thrashing pair of colliding shapes is observable; the
    /// lookup itself degrades to an ordinary miss (replan from source).
    pub hash_collisions: u64,
}

impl PlanCache {
    pub fn new(capacity: usize) -> Self {
        PlanCache {
            cache: FxHashMap::default(),
            last_point_fast: None,
            capacity,
            hits: 0,
            misses: 0,
            hash_collisions: 0,
        }
    }

    /// Store a planned query under its canonical hash. The plan can have
    /// any literal values inside it — those will be overwritten on hit.
    ///
    /// `source_literal_count` is the number of literals
    /// [`crate::canonicalize::canonicalize`] collected from the query text.
    /// The cache only works because, on a hit, every collected literal maps
    /// 1:1 to a substitutable slot the `substitute_plan` walk can reach.
    /// If those counts disagree, the plan has literals the walk cannot
    /// re-bind — the one case today is a subquery (`in (<subquery>)` /
    /// `exists (...)`), whose inner literals `canonicalize` collects at the
    /// token level but which live in an un-walked `QueryExpr` AST inside the
    /// predicate. Caching such a plan would serve the *first* call's inner
    /// literal to every later same-shape call: silent wrong rows in release,
    /// a substitution-count assert in debug (issue #137). We refuse to cache
    /// it; the engine then plans from source on every call, which is always
    /// correct. This check runs only on the populating miss, so the hot
    /// hit-path pays nothing.
    pub fn insert(
        &mut self,
        hash: u64,
        canonical: Vec<u8>,
        plan: PlanNode,
        source_literal_count: usize,
    ) {
        self.insert_with_fast(hash, canonical, plan, source_literal_count, None, 0);
    }

    pub(crate) fn insert_with_fast(
        &mut self,
        hash: u64,
        canonical: Vec<u8>,
        plan: PlanNode,
        source_literal_count: usize,
        point_fast: Option<PointIndexFast>,
        checked_generation: u64,
    ) {
        // GROUP BY planning lifts aggregate arguments out of their source
        // projection positions, and the parser accepts HAVING both before and
        // after that projection. The physical plan does not retain which
        // clause order the source used, so a literal-slot walk cannot safely
        // reconstruct source order for grouped HAVING queries. Refuse to
        // cache that shape until plans carry explicit source-slot ordinals.
        // Replanning is cheaper than ever serving silently rebound literals.
        if contains_grouped_having(&plan) {
            return;
        }
        // Nested-projection plans are cacheable: their residual/limit/offset
        // literal slots are walked in source order by
        // `substitute_nested_projection`. The one form that walk cannot
        // rebind is a nested block that wrote `offset` before `limit`
        // (source literal order [offset, limit], walk order [limit, offset]);
        // refuse it and replan from source on every call instead.
        if nested_projection_defeats_cache(&plan) {
            return;
        }
        // A projection may be written before or after order/limit/offset, and the plan
        // keeps no record of which, so when both carry a literal the walk
        // cannot know which one the source wrote first. Same reasoning as
        // grouped HAVING above: replanning is cheaper than ever serving
        // silently rebound literals.
        if projection_and_slice_or_sort_literals_are_ambiguous(&plan) {
            return;
        }
        if count_literal_slots(&plan) != source_literal_count {
            return;
        }
        if self.cache.len() >= self.capacity && !self.cache.contains_key(&hash) {
            // Crude eviction: when full, drop everything. Plan cache is
            // small (capacity ~256) and bench loops only ever fill a
            // handful of slots, so this is acceptable for now. A real LRU
            // would matter once we have hundreds of distinct query shapes.
            self.cache.clear();
            self.last_point_fast = None;
        }
        let literal_insert = match &plan {
            PlanNode::Insert {
                table,
                rows,
                returning: false,
            } if rows.len() == 1
                && rows[0].len() == source_literal_count
                && rows[0].iter().all(|a| matches!(a.value, Expr::Literal(_))) =>
            {
                Some(CachedLiteralInsert {
                    table: table.clone(),
                    fields: rows[0].iter().map(|a| a.field.clone()).collect(),
                    resolved: None,
                })
            }
            _ => None,
        };
        self.cache.insert(
            hash,
            CacheEntry {
                canonical,
                plan,
                point_fast,
                checked_generation,
                literal_insert,
            },
        );
    }

    /// Borrow a cached entry on `&mut PlanCache` without cloning the template
    /// when a generation-valid [`PointIndexFast`] is available.
    #[inline]
    pub(crate) fn lookup_ref(
        &mut self,
        hash: u64,
        canonical: &[u8],
        structure_generation: u64,
    ) -> CacheLookup<'_> {
        self.lookup_entry(hash, canonical, structure_generation, None)
    }

    /// [`Self::lookup_ref`] for the write-capable PowQL path: additionally
    /// returns [`CacheLookup::LiteralInsert`] for a single-row literal
    /// `Insert` whose field count matches `literal_count`, so repeated inserts
    /// skip cloning `PlanNode::Insert` and re-resolving table/column slots.
    #[inline]
    pub(crate) fn lookup_for_write(
        &mut self,
        hash: u64,
        canonical: &[u8],
        structure_generation: u64,
        literal_count: usize,
    ) -> CacheLookup<'_> {
        self.lookup_entry(hash, canonical, structure_generation, Some(literal_count))
    }

    fn lookup_entry(
        &mut self,
        hash: u64,
        canonical: &[u8],
        structure_generation: u64,
        literal_insert_count: Option<usize>,
    ) -> CacheLookup<'_> {
        match self.cache.get_mut(&hash) {
            Some(entry) if entry.canonical.as_slice() != canonical => {
                self.hash_collisions += 1;
                self.misses += 1;
                CacheLookup::Miss
            }
            Some(entry) => {
                self.hits += 1;
                let point_fast_valid = entry
                    .point_fast
                    .as_ref()
                    .is_some_and(|fast| fast.structure_generation == structure_generation);
                if point_fast_valid {
                    let entry: &CacheEntry = entry;
                    let fast = entry.point_fast.as_ref().expect("point_fast checked above");
                    return CacheLookup::PointFast(fast, &entry.plan);
                }
                let literal_insert_valid = literal_insert_count.is_some_and(|n| {
                    entry
                        .literal_insert
                        .as_ref()
                        .is_some_and(|ins| ins.fields.len() == n)
                });
                if literal_insert_valid {
                    let CacheEntry {
                        literal_insert,
                        plan,
                        ..
                    } = entry;
                    let ins = literal_insert
                        .as_mut()
                        .expect("literal_insert checked above");
                    return CacheLookup::LiteralInsert(ins, plan);
                }
                CacheLookup::Plan {
                    template: &entry.plan,
                    needs_fast_refresh: entry.checked_generation != structure_generation,
                }
            }
            None => {
                self.misses += 1;
                CacheLookup::Miss
            }
        }
    }

    /// Refresh the cached [`PointIndexFast`] metadata after DDL bumped
    /// `structure_generation`.
    pub(crate) fn update_point_fast(
        &mut self,
        hash: u64,
        canonical: &[u8],
        point_fast: Option<PointIndexFast>,
        checked_generation: u64,
    ) {
        self.last_point_fast = None;
        if let Some(entry) = self.cache.get_mut(&hash) {
            if entry.canonical.as_slice() == canonical {
                entry.point_fast = point_fast;
                entry.checked_generation = checked_generation;
            }
        }
    }

    /// Record the MRU prefix/suffix template for a generation-valid
    /// single-literal [`PointIndexFast`] query when its literal boundaries are
    /// lex-safe.
    pub(crate) fn record_point_fast_template(
        &mut self,
        input: &str,
        span: (usize, usize),
        fast: &PointIndexFast,
    ) {
        if !matches!(fast.col_type, TypeId::Int | TypeId::Str) {
            return;
        }
        let bytes = input.as_bytes();
        if !is_safe_point_fast_span(bytes, span.0, span.1) {
            return;
        }
        let prefix = &bytes[..span.0];
        let suffix = &bytes[span.1..];
        if let Some(existing) = &self.last_point_fast {
            if existing.structure_generation == fast.structure_generation
                && existing.prefix.as_ref() == prefix
                && existing.suffix.as_ref() == suffix
            {
                return;
            }
        }
        self.last_point_fast = Some(PointFastTemplate {
            prefix: prefix.into(),
            suffix: suffix.into(),
            structure_generation: fast.structure_generation,
            fast: fast.clone(),
        });
    }

    /// Fast-path match against the MRU unique point-lookup template. Only
    /// increments `self.hits` when `accept(&tmpl.fast)` returns `true` (used to
    /// verify the target table is not a dirty view before claiming the hit).
    #[inline]
    pub(crate) fn match_unique_point_fast_template<'a>(
        &mut self,
        input: &'a str,
        structure_generation: u64,
        accept: impl FnOnce(&PointIndexFast) -> bool,
    ) -> Option<(&PointIndexFast, FastLiteral<'a>)> {
        let tmpl = self.last_point_fast.as_ref()?;
        if !tmpl.fast.unique || tmpl.structure_generation != structure_generation {
            return None;
        }
        let lit = tmpl.match_input(input)?;
        if !accept(&tmpl.fast) {
            return None;
        }
        self.hits += 1;
        let fast = &self
            .last_point_fast
            .as_ref()
            .expect("checked Some above")
            .fast;
        Some((fast, lit))
    }

    /// Fast-path match against the MRU point-lookup template (unique or
    /// non-unique) for the read-only (`&self`) path, cloning the small metadata
    /// so the cache mutex can drop before B-tree / heap I/O.
    #[inline]
    pub(crate) fn match_point_fast_template_owned<'a>(
        &mut self,
        input: &'a str,
        structure_generation: u64,
        accept: impl FnOnce(&PointIndexFast) -> bool,
    ) -> Option<(PointIndexFast, FastLiteral<'a>)> {
        let tmpl = self.last_point_fast.as_ref()?;
        if tmpl.structure_generation != structure_generation {
            return None;
        }
        let lit = tmpl.match_input(input)?;
        if !accept(&tmpl.fast) {
            return None;
        }
        self.hits += 1;
        Some((tmpl.fast.clone(), lit))
    }

    /// Look up a cached plan for `&self` (read-only) execution, checking
    /// `is_read_only(&entry.plan)` while holding the cache lock and returning
    /// owned data so the lock drops before any B-tree or heap I/O.
    pub(crate) fn lookup_readonly(
        &mut self,
        hash: u64,
        canonical: &[u8],
        literals_fn: impl FnOnce() -> Vec<Literal>,
        structure_generation: u64,
        is_read_only: impl FnOnce(&PlanNode) -> bool,
    ) -> ReadonlyCacheLookup {
        match self.cache.get(&hash) {
            Some(entry) if entry.canonical.as_slice() != canonical => {
                self.hash_collisions += 1;
                self.misses += 1;
                ReadonlyCacheLookup::Collision
            }
            Some(entry) => {
                if !is_read_only(&entry.plan) {
                    return ReadonlyCacheLookup::NotReadOnly;
                }
                self.hits += 1;
                if let Some(ref fast) = entry.point_fast {
                    if fast.structure_generation == structure_generation {
                        return ReadonlyCacheLookup::PointFast(fast.clone());
                    }
                }
                let literals = literals_fn();
                ReadonlyCacheLookup::Plan(substitute_plan_clone(&entry.plan, &literals))
            }
            None => ReadonlyCacheLookup::Miss,
        }
    }

    /// Clone and substitute an already-hit cached plan without mutating hit/miss
    /// counters (used when a read-only `PointIndexFast` declines execution).
    pub(crate) fn clone_substituted_if_present(
        &self,
        hash: u64,
        canonical: &[u8],
        literals: &[Literal],
    ) -> Option<PlanNode> {
        let entry = self.cache.get(&hash)?;
        if entry.canonical.as_slice() != canonical {
            return None;
        }
        Some(substitute_plan_clone(&entry.plan, literals))
    }

    /// Look up a plan by canonical hash and return a clone with the new
    /// literals substituted into every `Expr::Literal` slot in source
    /// order.
    ///
    /// Returns `Some(plan)` on a hit and bumps `self.hits`. Returns `None`
    /// on a miss and bumps `self.misses`. Returning `None` instead of
    /// reaching for the planner here keeps this module dependency-free
    /// from `planner` — the engine handles the miss path.
    ///
    /// The substitution is done on a **clone** of the cached plan, not the
    /// stored copy. The cached plan stays pristine for the next call.
    pub fn get_with_substitution(
        &mut self,
        hash: u64,
        canonical: &[u8],
        literals: &[Literal],
    ) -> Option<PlanNode> {
        match self.cache.get(&hash) {
            // Verify-on-hit: the stored canonical byte stream must match the
            // presented one. A 64-bit FNV-1a key alone is forgeable (the
            // debug_assert on substitution count compiles out in release),
            // and serving a colliding shape would execute the WRONG PLAN —
            // a silent wrong answer no downstream gate catches. A mismatch
            // is a counted miss; the engine replans from source, which is
            // always correct.
            Some(entry) if entry.canonical.as_slice() != canonical => {
                self.hash_collisions += 1;
                self.misses += 1;
                None
            }
            Some(entry) => {
                self.hits += 1;
                Some(substitute_plan_clone(&entry.plan, literals))
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    pub fn len(&self) -> usize {
        self.cache.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    pub fn clear(&mut self) {
        self.cache.clear();
        self.last_point_fast = None;
    }
}

/// Clone `template` and substitute `literals` into every `Expr::Literal` slot
/// in source order.
pub(crate) fn substitute_plan_clone(template: &PlanNode, literals: &[Literal]) -> PlanNode {
    let mut plan = template.clone();
    let mut idx = 0usize;
    substitute_plan(&mut plan, literals, &mut idx);
    debug_assert_eq!(
        idx,
        literals.len(),
        "plan substitution consumed {idx} literals but query had {}",
        literals.len(),
    );
    plan
}

/// True when a nested projection anywhere in the plan wrote `offset` before
/// `limit` in its source block. The literal-slot walk visits limit before
/// offset, so that form's source literal order cannot be safely rebound;
/// both the cache (see `insert`) and `Engine::prepare` refuse it.
pub(crate) fn nested_projection_defeats_cache(plan: &PlanNode) -> bool {
    fn nested_defeats(nested: &crate::plan::NestedProjection) -> bool {
        // Link traversals resolve against the live catalog at execution, so a
        // cached (unresolved) plan must never be served.
        nested.via_link.is_some()
            || nested.offset_before_limit
            || nested.fields.iter().any(|field| match field {
                crate::plan::NestedField::Nested(inner) => nested_defeats(inner),
                crate::plan::NestedField::Scalar { .. } => false,
            })
    }
    fn walk(plan: &PlanNode) -> bool {
        match plan {
            PlanNode::NestedProject { input, fields } => {
                walk(input)
                    || fields.iter().any(|field| match field {
                        crate::plan::NestedProjectField::Nested(nested) => nested_defeats(nested),
                        crate::plan::NestedProjectField::Plain(_) => false,
                        // Scalar link paths resolve against the live catalog at
                        // execution; never serve them from cache.
                        crate::plan::NestedProjectField::Link(_) => true,
                    })
            }
            PlanNode::Filter { input, .. }
            | PlanNode::Alias { input, .. }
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
            | PlanNode::Explain { input } => walk(input),
            PlanNode::NestedLoopJoin { left, right, .. } | PlanNode::Union { left, right, .. } => {
                walk(left) || walk(right)
            }
            _ => false,
        }
    }
    walk(plan)
}

/// Walk one nested projection's literal slots in source order: residual
/// filter (the correlation predicate and order keys carry no literals),
/// then limit, then offset. `limit`-then-`offset` matches source order
/// because plans whose source wrote `offset` before `limit` are refused at
/// insert (`offset_before_limit`). Shared shape with
/// [`count_nested_projection`]; both must stay in lockstep.
fn substitute_nested_projection(
    nested: &mut crate::plan::NestedProjection,
    literals: &[Literal],
    idx: &mut usize,
) {
    if let Some(residual) = &mut nested.residual {
        substitute_expr(residual, literals, idx);
    }
    if let Some(limit) = &mut nested.limit {
        substitute_expr(limit, literals, idx);
    }
    if let Some(offset) = &mut nested.offset {
        substitute_expr(offset, literals, idx);
    }
    // The `{ ... }` block comes last in source; deeper nested blocks
    // contribute their slots in field order.
    for field in &mut nested.fields {
        if let crate::plan::NestedField::Nested(inner) = field {
            substitute_nested_projection(inner, literals, idx);
        }
    }
}

/// Count one nested projection's literal slots; mirrors
/// [`substitute_nested_projection`].
fn count_nested_projection(nested: &crate::plan::NestedProjection, n: &mut usize) {
    if let Some(residual) = &nested.residual {
        count_expr(residual, n);
    }
    if let Some(limit) = &nested.limit {
        count_expr(limit, n);
    }
    if let Some(offset) = &nested.offset {
        count_expr(offset, n);
    }
    for field in &nested.fields {
        if let crate::plan::NestedField::Nested(inner) = field {
            count_nested_projection(inner, n);
        }
    }
}

/// Whether the plan has a literal in a projection field AND a literal in a
/// sort key or slice, whose source order the plan cannot reconstruct.
fn projection_and_slice_or_sort_literals_are_ambiguous(plan: &PlanNode) -> bool {
    let (mut projection, mut sort) = (false, false);
    scan_literal_clauses(plan, &mut projection, &mut sort);
    projection && sort
}

fn scan_literal_clauses(plan: &PlanNode, projection: &mut bool, sort: &mut bool) {
    match plan {
        PlanNode::Project { input, fields } => {
            *projection |= fields.iter().any(|field| expr_has_literal(&field.expr));
            scan_literal_clauses(input, projection, sort);
        }
        PlanNode::Sort { input, keys } => {
            *sort |= keys.iter().any(|key| expr_has_literal(&key.expr));
            scan_literal_clauses(input, projection, sort);
        }
        PlanNode::Limit { input, count } | PlanNode::Offset { input, count } => {
            *sort |= expr_has_literal(count);
            scan_literal_clauses(input, projection, sort);
        }
        PlanNode::Filter { input, .. }
        | PlanNode::Alias { input, .. }
        | PlanNode::Aggregate { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::GroupBy { input, .. }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Window { input, .. }
        | PlanNode::NestedProject { input, .. }
        | PlanNode::Explain { input } => scan_literal_clauses(input, projection, sort),
        PlanNode::NestedLoopJoin { left, right, .. } | PlanNode::Union { left, right, .. } => {
            scan_literal_clauses(left, projection, sort);
            scan_literal_clauses(right, projection, sort);
        }
        _ => {}
    }
}

fn expr_has_literal(expr: &Expr) -> bool {
    let mut n = 0usize;
    count_expr(expr, &mut n);
    n > 0
}

fn contains_grouped_having(plan: &PlanNode) -> bool {
    match plan {
        PlanNode::GroupBy {
            having: Some(_), ..
        } => true,
        PlanNode::Filter { input, .. }
        | PlanNode::Alias { input, .. }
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
        | PlanNode::NestedProject { input, .. }
        | PlanNode::Explain { input } => contains_grouped_having(input),
        PlanNode::NestedLoopJoin { left, right, .. } | PlanNode::Union { left, right, .. } => {
            contains_grouped_having(left) || contains_grouped_having(right)
        }
        PlanNode::SeqScan { .. }
        | PlanNode::AliasScan { .. }
        | PlanNode::IndexScan { .. }
        | PlanNode::IndexMultiScan { .. }
        | PlanNode::RangeScan { .. }
        | PlanNode::ExprIndexScan { .. }
        | PlanNode::ExprRangeScan { .. }
        | PlanNode::OrderedExprIndexScan { .. }
        | PlanNode::AlterTable { .. }
        | PlanNode::DropTable { .. }
        | PlanNode::Insert { .. }
        | PlanNode::Upsert { .. }
        | PlanNode::CreateTable { .. }
        | PlanNode::CreateLink { .. }
        | PlanNode::DropLink { .. }
        | PlanNode::ListTypes
        | PlanNode::Describe { .. }
        | PlanNode::ListLinks
        | PlanNode::CreateView { .. }
        | PlanNode::RefreshView { .. }
        | PlanNode::DropView { .. }
        | PlanNode::Begin
        | PlanNode::Commit
        | PlanNode::Rollback => false,
    }
}

/// Walk a plan tree depth-first, replacing every `Expr::Literal` with the
/// next literal from `literals` (consumed by index). The traversal order
/// is deterministic and matches the source order produced by
/// [`crate::canonicalize::canonicalize`].
///
/// **Walk contract** — the cache only works because both ends agree on
/// this order:
///   - Children of recursive nodes (`Filter`, `Project`, `Sort`, `Limit`,
///     `Offset`, `Aggregate`, `Update`, `Delete`) are visited *before*
///     the local expressions, because the source `User filter ... { ... }`
///     reads the table → predicate → projection in that order, and the
///     planner wraps `SeqScan → Filter → Project` accordingly.
///   - For `Update`, the input plan is visited first (which holds the
///     filter literal), then assignments in declaration order — same
///     order as the source `User filter .id = 42 update { age := 31 }`.
///
/// `pub(crate)` so the executor's prepared-statement API can reuse the
/// exact same walk — same order as canonicalise, same as the cache.
pub(crate) fn substitute_plan(plan: &mut PlanNode, literals: &[Literal], idx: &mut usize) {
    match plan {
        PlanNode::SeqScan { .. } => {}
        PlanNode::AliasScan { .. } => {}
        PlanNode::Alias { input, .. } => substitute_plan(input, literals, idx),
        PlanNode::IndexScan { key, .. } => {
            substitute_expr(key, literals, idx);
        }
        PlanNode::IndexMultiScan { keys, .. } => {
            for key in keys {
                substitute_expr(key, literals, idx);
            }
        }
        PlanNode::RangeScan { start, end, .. } => {
            if let Some((expr, _)) = start {
                substitute_expr(expr, literals, idx);
            }
            if let Some((expr, _)) = end {
                substitute_expr(expr, literals, idx);
            }
        }
        PlanNode::ExprIndexScan { key, .. } => substitute_expr(key, literals, idx),
        PlanNode::ExprRangeScan { start, end, .. } => {
            if let Some((expr, _)) = start {
                substitute_expr(expr, literals, idx);
            }
            if let Some((expr, _)) = end {
                substitute_expr(expr, literals, idx);
            }
        }
        PlanNode::OrderedExprIndexScan { limit, offset, .. } => {
            substitute_expr(limit, literals, idx);
            if let Some(offset) = offset {
                substitute_expr(offset, literals, idx);
            }
        }
        PlanNode::Filter { input, predicate } => {
            substitute_plan(input, literals, idx);
            substitute_expr(predicate, literals, idx);
        }
        PlanNode::Project { input, fields } => {
            if let PlanNode::GroupBy {
                input: group_input,
                keys,
                aggregates,
                having: None,
            } = input.as_mut()
            {
                // GROUP BY lifts aggregate arguments out of their projection
                // positions. Walk the grouped input/keys first, then replay
                // each lifted argument at the exact projection position where
                // it appeared in source, preserving literal ordinals.
                substitute_plan(group_input, literals, idx);
                for key in keys {
                    substitute_expr(&mut key.expr, literals, idx);
                }
                let mut visited = std::collections::HashSet::new();
                for field in fields {
                    substitute_group_projection_expr(
                        &mut field.expr,
                        aggregates,
                        &mut visited,
                        literals,
                        idx,
                    );
                }
            } else if let PlanNode::Limit {
                input: limited,
                count,
            } = input.as_mut()
            {
                // `{ ... } limit N offset M` writes the projection first, but
                // the planner puts `Project` ON TOP of `Limit(Offset(..))`.
                // A plain child-then-local walk therefore reached the limit
                // before the projection and bound the projection's literal to
                // it: the second execution of `D { x: .n + 1 } limit 5`
                // answered `.n + 5`, and one with an offset skipped rows
                // nobody asked it to skip. Walk what is under the slice, then
                // the projection, then the counts.
                if let PlanNode::Offset {
                    input: inner,
                    count: off_count,
                } = limited.as_mut()
                {
                    substitute_plan(inner, literals, idx);
                    substitute_fields(fields, literals, idx);
                    substitute_expr(count, literals, idx);
                    substitute_expr(off_count, literals, idx);
                } else {
                    substitute_plan(limited, literals, idx);
                    substitute_fields(fields, literals, idx);
                    substitute_expr(count, literals, idx);
                }
            } else if let PlanNode::Offset {
                input: inner,
                count,
            } = input.as_mut()
            {
                substitute_plan(inner, literals, idx);
                substitute_fields(fields, literals, idx);
                substitute_expr(count, literals, idx);
            } else {
                substitute_plan(input, literals, idx);
                substitute_fields(fields, literals, idx);
            }
        }
        PlanNode::NestedProject { input, fields } => {
            // Source order: parent pipeline first, then projection fields
            // left to right. Within a nested field the block reads
            // `filter <correlation + residuals> { ... }`; the correlation
            // predicate carries no literals, so walking the residual covers
            // the block's literal slots in source order.
            substitute_plan(input, literals, idx);
            for field in fields {
                match field {
                    crate::plan::NestedProjectField::Plain(f) => {
                        substitute_expr(&mut f.expr, literals, idx);
                    }
                    crate::plan::NestedProjectField::Nested(nested) => {
                        substitute_nested_projection(nested, literals, idx);
                    }
                    // Never cached (defeats the cache above); no literals.
                    crate::plan::NestedProjectField::Link(_) => {}
                }
            }
        }
        PlanNode::Sort { input, keys } => {
            substitute_plan(input, literals, idx);
            for key in keys {
                substitute_expr(&mut key.expr, literals, idx);
            }
        }
        PlanNode::AlterTable { .. } => {}
        PlanNode::DropTable { .. } => {}
        PlanNode::Limit { input, count } => {
            // Source order for `filter ... limit N offset M` is
            // [filter literals, N, M]. The planner now builds
            // Limit(Offset(...)) so that execution skips M rows *before*
            // taking N. Naively walking "input then count" would yield
            // [filter, M, N] — wrong. Special-case `Limit(Offset(...))`
            // to descend into Offset's own input (which holds the filter
            // literals), then visit Limit.count, then Offset.count, so
            // the literal stream stays in source order.
            if let PlanNode::Offset {
                input: inner,
                count: off_count,
            } = input.as_mut()
            {
                substitute_plan(inner, literals, idx);
                substitute_expr(count, literals, idx);
                substitute_expr(off_count, literals, idx);
            } else {
                substitute_plan(input, literals, idx);
                substitute_expr(count, literals, idx);
            }
        }
        PlanNode::Offset { input, count } => {
            // Bare Offset (no wrapping Limit) — source order is
            // [..., offset literal] so descend first then visit count.
            substitute_plan(input, literals, idx);
            substitute_expr(count, literals, idx);
        }
        PlanNode::Aggregate {
            input, argument, ..
        } => {
            substitute_plan(input, literals, idx);
            if let Some(argument) = argument {
                substitute_expr(argument, literals, idx);
            }
        }
        PlanNode::NestedLoopJoin {
            left, right, on, ..
        } => {
            // Walk order: left subtree → right subtree → on predicate.
            // Matches canonicalise's source-order literal collection for
            // joined queries: left source tokens come first, then right
            // source tokens, then the `on` expression's literals (if any).
            substitute_plan(left, literals, idx);
            substitute_plan(right, literals, idx);
            if let Some(pred) = on {
                substitute_expr(pred, literals, idx);
            }
        }
        PlanNode::Distinct { input } => {
            substitute_plan(input, literals, idx);
        }
        PlanNode::GroupBy {
            input,
            keys,
            aggregates,
            having,
        } => {
            substitute_plan(input, literals, idx);
            for key in keys {
                substitute_expr(&mut key.expr, literals, idx);
            }
            for aggregate in aggregates {
                substitute_expr(&mut aggregate.argument, literals, idx);
            }
            if let Some(pred) = having {
                substitute_expr(pred, literals, idx);
            }
        }
        PlanNode::Insert { rows, .. } => {
            for assignments in rows {
                substitute_assignments(assignments, literals, idx);
            }
        }
        PlanNode::Upsert {
            assignments,
            on_conflict,
            ..
        } => {
            substitute_assignments(assignments, literals, idx);
            substitute_assignments(on_conflict, literals, idx);
        }
        PlanNode::Update {
            input, assignments, ..
        } => {
            substitute_plan(input, literals, idx);
            substitute_assignments(assignments, literals, idx);
        }
        PlanNode::Delete { input, .. } => {
            substitute_plan(input, literals, idx);
        }
        PlanNode::CreateTable { .. } => {}
        PlanNode::CreateLink { .. } => {}
        PlanNode::DropLink { .. } => {}
        PlanNode::CreateView { .. } => {}
        PlanNode::RefreshView { .. } => {}
        PlanNode::DropView { .. } => {}
        PlanNode::Window { input, windows } => {
            substitute_plan(input, literals, idx);
            for w in windows {
                for arg in &mut w.args {
                    substitute_expr(arg, literals, idx);
                }
                for expr in &mut w.partition_by {
                    substitute_expr(expr, literals, idx);
                }
                for key in &mut w.order_by {
                    substitute_expr(&mut key.expr, literals, idx);
                }
            }
        }
        PlanNode::Union { left, right, .. } => {
            substitute_plan(left, literals, idx);
            substitute_plan(right, literals, idx);
        }
        PlanNode::Explain { input } => {
            substitute_plan(input, literals, idx);
        }
        PlanNode::ListTypes | PlanNode::Describe { .. } | PlanNode::ListLinks => {}
        PlanNode::Begin | PlanNode::Commit | PlanNode::Rollback => {}
    }
}

fn substitute_fields(
    fields: &mut [crate::plan::ProjectField],
    literals: &[Literal],
    idx: &mut usize,
) {
    for field in fields {
        substitute_expr(&mut field.expr, literals, idx);
    }
}

fn substitute_assignments(assignments: &mut [Assignment], literals: &[Literal], idx: &mut usize) {
    for a in assignments {
        substitute_expr(&mut a.value, literals, idx);
    }
}

fn substitute_group_projection_expr(
    expr: &mut Expr,
    aggregates: &mut [crate::plan::GroupAgg],
    visited: &mut std::collections::HashSet<String>,
    literals: &[Literal],
    idx: &mut usize,
) {
    if let Expr::Field(name) = expr {
        if visited.insert(name.clone()) {
            if let Some(aggregate) = aggregates.iter_mut().find(|agg| agg.output_name == *name) {
                substitute_expr(&mut aggregate.argument, literals, idx);
                return;
            }
        }
    }
    match expr {
        Expr::BinaryOp(left, _, right) | Expr::Coalesce(left, right) => {
            substitute_group_projection_expr(left, aggregates, visited, literals, idx);
            substitute_group_projection_expr(right, aggregates, visited, literals, idx);
        }
        Expr::UnaryOp(_, inner) | Expr::Cast(inner, _) => {
            substitute_group_projection_expr(inner, aggregates, visited, literals, idx);
        }
        Expr::ScalarFunc(_, args) => {
            for arg in args {
                substitute_group_projection_expr(arg, aggregates, visited, literals, idx);
            }
        }
        Expr::InList { expr, list, .. } => {
            substitute_group_projection_expr(expr, aggregates, visited, literals, idx);
            for item in list {
                substitute_group_projection_expr(item, aggregates, visited, literals, idx);
            }
        }
        Expr::Case { whens, else_expr } => {
            for (condition, result) in whens {
                substitute_group_projection_expr(condition, aggregates, visited, literals, idx);
                substitute_group_projection_expr(result, aggregates, visited, literals, idx);
            }
            if let Some(expr) = else_expr {
                substitute_group_projection_expr(expr, aggregates, visited, literals, idx);
            }
        }
        _ => substitute_expr(expr, literals, idx),
    }
}

/// Count every `Expr::Literal` slot reachable from `plan` using the same
/// walk order as [`substitute_plan`]. Used by `Engine::prepare` to validate
/// that calls to `execute_prepared` pass the right number of literals, and
/// to fail early if a caller prepares a query with zero literals (which
/// would be a no-op for the prepared API — better to catch that up front).
pub(crate) fn count_literal_slots(plan: &PlanNode) -> usize {
    let mut n = 0usize;
    count_plan(plan, &mut n);
    n
}

fn count_plan(plan: &PlanNode, n: &mut usize) {
    match plan {
        PlanNode::SeqScan { .. } => {}
        PlanNode::AliasScan { .. } => {}
        PlanNode::Alias { input, .. } => count_plan(input, n),
        PlanNode::IndexScan { key, .. } => count_expr(key, n),
        PlanNode::IndexMultiScan { keys, .. } => {
            for key in keys {
                count_expr(key, n);
            }
        }
        PlanNode::RangeScan { start, end, .. } => {
            if let Some((expr, _)) = start {
                count_expr(expr, n);
            }
            if let Some((expr, _)) = end {
                count_expr(expr, n);
            }
        }
        PlanNode::ExprIndexScan { key, .. } => count_expr(key, n),
        PlanNode::ExprRangeScan { start, end, .. } => {
            if let Some((expr, _)) = start {
                count_expr(expr, n);
            }
            if let Some((expr, _)) = end {
                count_expr(expr, n);
            }
        }
        PlanNode::OrderedExprIndexScan { limit, offset, .. } => {
            count_expr(limit, n);
            if let Some(offset) = offset {
                count_expr(offset, n);
            }
        }
        PlanNode::Filter { input, predicate } => {
            count_plan(input, n);
            count_expr(predicate, n);
        }
        PlanNode::Project { input, fields } => {
            if let PlanNode::GroupBy {
                input: group_input,
                keys,
                aggregates,
                having: None,
            } = input.as_ref()
            {
                count_plan(group_input, n);
                for key in keys {
                    count_expr(&key.expr, n);
                }
                let mut visited = std::collections::HashSet::new();
                for field in fields {
                    count_group_projection_expr(&field.expr, aggregates, &mut visited, n);
                }
            } else {
                count_plan(input, n);
                for f in fields {
                    count_expr(&f.expr, n);
                }
            }
        }
        PlanNode::NestedProject { input, fields } => {
            // Mirrors the substitute walk: parent pipeline, then fields left
            // to right, with nested blocks contributing their residual slots.
            count_plan(input, n);
            for field in fields {
                match field {
                    crate::plan::NestedProjectField::Plain(f) => count_expr(&f.expr, n),
                    crate::plan::NestedProjectField::Nested(nested) => {
                        count_nested_projection(nested, n);
                    }
                    crate::plan::NestedProjectField::Link(_) => {}
                }
            }
        }
        PlanNode::Sort { input, keys } => {
            count_plan(input, n);
            for key in keys {
                count_expr(&key.expr, n);
            }
        }
        PlanNode::Limit { input, count } => {
            // Mirror the substitute walk: `Limit(Offset(...))` descends
            // into the offset's child first, then counts Limit.count,
            // then Offset.count. Source order is
            // [..., limit literal, offset literal].
            if let PlanNode::Offset {
                input: inner,
                count: off_count,
            } = input.as_ref()
            {
                count_plan(inner, n);
                count_expr(count, n);
                count_expr(off_count, n);
            } else {
                count_plan(input, n);
                count_expr(count, n);
            }
        }
        PlanNode::Offset { input, count } => {
            count_plan(input, n);
            count_expr(count, n);
        }
        PlanNode::Aggregate {
            input, argument, ..
        } => {
            count_plan(input, n);
            if let Some(argument) = argument {
                count_expr(argument, n);
            }
        }
        PlanNode::NestedLoopJoin {
            left, right, on, ..
        } => {
            count_plan(left, n);
            count_plan(right, n);
            if let Some(pred) = on {
                count_expr(pred, n);
            }
        }
        PlanNode::Distinct { input } => count_plan(input, n),
        PlanNode::GroupBy {
            input,
            keys,
            aggregates,
            having,
        } => {
            count_plan(input, n);
            for key in keys {
                count_expr(&key.expr, n);
            }
            for aggregate in aggregates {
                count_expr(&aggregate.argument, n);
            }
            if let Some(pred) = having {
                count_expr(pred, n);
            }
        }
        PlanNode::Insert { rows, .. } => {
            for assignments in rows {
                for a in assignments {
                    count_expr(&a.value, n);
                }
            }
        }
        PlanNode::Upsert {
            assignments,
            on_conflict,
            ..
        } => {
            for a in assignments {
                count_expr(&a.value, n);
            }
            for a in on_conflict {
                count_expr(&a.value, n);
            }
        }
        PlanNode::Update {
            input, assignments, ..
        } => {
            count_plan(input, n);
            for a in assignments {
                count_expr(&a.value, n);
            }
        }
        PlanNode::Delete { input, .. } => count_plan(input, n),
        PlanNode::CreateTable { .. } => {}
        PlanNode::CreateLink { .. } => {}
        PlanNode::DropLink { .. } => {}
        PlanNode::AlterTable { .. } => {}
        PlanNode::DropTable { .. } => {}
        PlanNode::CreateView { .. } => {}
        PlanNode::RefreshView { .. } => {}
        PlanNode::DropView { .. } => {}
        PlanNode::Window { input, windows } => {
            count_plan(input, n);
            for w in windows {
                for arg in &w.args {
                    count_expr(arg, n);
                }
                for expr in &w.partition_by {
                    count_expr(expr, n);
                }
                for key in &w.order_by {
                    count_expr(&key.expr, n);
                }
            }
        }
        PlanNode::Union { left, right, .. } => {
            count_plan(left, n);
            count_plan(right, n);
        }
        PlanNode::Explain { input } => {
            count_plan(input, n);
        }
        PlanNode::ListTypes | PlanNode::Describe { .. } | PlanNode::ListLinks => {}
        PlanNode::Begin | PlanNode::Commit | PlanNode::Rollback => {}
    }
}

fn count_group_projection_expr(
    expr: &Expr,
    aggregates: &[crate::plan::GroupAgg],
    visited: &mut std::collections::HashSet<String>,
    n: &mut usize,
) {
    if let Expr::Field(name) = expr {
        if visited.insert(name.clone()) {
            if let Some(aggregate) = aggregates.iter().find(|agg| agg.output_name == *name) {
                count_expr(&aggregate.argument, n);
                return;
            }
        }
    }
    match expr {
        Expr::BinaryOp(left, _, right) | Expr::Coalesce(left, right) => {
            count_group_projection_expr(left, aggregates, visited, n);
            count_group_projection_expr(right, aggregates, visited, n);
        }
        Expr::UnaryOp(_, inner) | Expr::Cast(inner, _) => {
            count_group_projection_expr(inner, aggregates, visited, n);
        }
        Expr::ScalarFunc(_, args) => {
            for arg in args {
                count_group_projection_expr(arg, aggregates, visited, n);
            }
        }
        Expr::InList { expr, list, .. } => {
            count_group_projection_expr(expr, aggregates, visited, n);
            for item in list {
                count_group_projection_expr(item, aggregates, visited, n);
            }
        }
        Expr::Case { whens, else_expr } => {
            for (condition, result) in whens {
                count_group_projection_expr(condition, aggregates, visited, n);
                count_group_projection_expr(result, aggregates, visited, n);
            }
            if let Some(expr) = else_expr {
                count_group_projection_expr(expr, aggregates, visited, n);
            }
        }
        _ => count_expr(expr, n),
    }
}

fn count_expr(expr: &Expr, n: &mut usize) {
    match expr {
        Expr::Literal(_) => *n += 1,
        Expr::Field(_) | Expr::QualifiedField { .. } | Expr::Param(_) => {}
        Expr::BinaryOp(l, _, r) => {
            count_expr(l, n);
            count_expr(r, n);
        }
        Expr::UnaryOp(_, inner) => count_expr(inner, n),
        Expr::FunctionCall(_, inner, _) => count_expr(inner, n),
        Expr::Coalesce(l, r) => {
            count_expr(l, n);
            count_expr(r, n);
        }
        Expr::InList { expr, list, .. } => {
            count_expr(expr, n);
            for item in list {
                count_expr(item, n);
            }
        }
        Expr::ScalarFunc(_, args) => {
            for a in args {
                count_expr(a, n);
            }
        }
        Expr::Cast(inner, _) => count_expr(inner, n),
        Expr::Case { whens, else_expr } => {
            for (cond, result) in whens {
                count_expr(cond, n);
                count_expr(result, n);
            }
            if let Some(e) = else_expr {
                count_expr(e, n);
            }
        }
        Expr::InSubquery { expr, .. } => {
            count_expr(expr, n);
            // Subquery literals are not counted — the subquery is
            // re-planned/executed separately.
        }
        Expr::ExistsSubquery { .. } => {
            // Subquery literals are not counted — the subquery is
            // re-planned/executed separately.
        }
        Expr::Window {
            args,
            partition_by,
            order_by,
            ..
        } => {
            for a in args {
                count_expr(a, n);
            }
            for expr in partition_by {
                count_expr(expr, n);
            }
            for key in order_by {
                count_expr(&key.expr, n);
            }
        }
        // JSON path segments are STRUCTURAL, never literal slots (#137): only
        // the base can carry literals (it can't today — it is a Field — but
        // recursing keeps this correct if the base grammar ever widens).
        Expr::JsonPath { base, .. } => count_expr(base, n),
        // Runtime-only literal (correlated/subquery substitution); never
        // reaches the plan cache, and it occupies no source literal slot.
        Expr::ValueLit(_) => {}
        Expr::Null => {}
        // Plans carrying nested projections are never inserted into the
        // cache (see `plan_contains_nested_project`), so this node's inner
        // literal slots are never walked.
        Expr::NestedQuery(_) => {}
        // Structural only, no literals; plans carrying link paths are never
        // cached (they resolve against the live catalog).
        Expr::LinkPath { .. } => {}
    }
}

fn substitute_expr(expr: &mut Expr, literals: &[Literal], idx: &mut usize) {
    match expr {
        Expr::Literal(_) => {
            // The cached plan held the *first* call's literal at this
            // slot; replace with the new call's value at the matching
            // source position.
            *expr = Expr::Literal(literals[*idx].clone());
            *idx += 1;
        }
        Expr::Field(_) | Expr::QualifiedField { .. } | Expr::Param(_) => {}
        Expr::BinaryOp(l, _, r) => {
            substitute_expr(l, literals, idx);
            substitute_expr(r, literals, idx);
        }
        Expr::UnaryOp(_, inner) => {
            substitute_expr(inner, literals, idx);
        }
        Expr::FunctionCall(_, inner, _) => {
            substitute_expr(inner, literals, idx);
        }
        Expr::Coalesce(l, r) => {
            substitute_expr(l, literals, idx);
            substitute_expr(r, literals, idx);
        }
        Expr::InList { expr, list, .. } => {
            substitute_expr(expr, literals, idx);
            for item in list {
                substitute_expr(item, literals, idx);
            }
        }
        Expr::ScalarFunc(_, args) => {
            for a in args {
                substitute_expr(a, literals, idx);
            }
        }
        Expr::Cast(inner, _) => substitute_expr(inner, literals, idx),
        Expr::Case { whens, else_expr } => {
            for (cond, result) in whens {
                substitute_expr(cond, literals, idx);
                substitute_expr(result, literals, idx);
            }
            if let Some(e) = else_expr {
                substitute_expr(e, literals, idx);
            }
        }
        Expr::InSubquery { expr, .. } => {
            substitute_expr(expr, literals, idx);
        }
        Expr::ExistsSubquery { .. } => {
            // Subquery has its own literal list; nothing to substitute
            // at this level.
        }
        Expr::Window {
            args,
            partition_by,
            order_by,
            ..
        } => {
            for a in args {
                substitute_expr(a, literals, idx);
            }
            for expr in partition_by {
                substitute_expr(expr, literals, idx);
            }
            for key in order_by {
                substitute_expr(&mut key.expr, literals, idx);
            }
        }
        // JSON path segments are STRUCTURAL (#137): substitution only recurses
        // into the base, mirroring `count_expr`, so the slot walk stays aligned.
        Expr::JsonPath { base, .. } => substitute_expr(base, literals, idx),
        // Runtime-only literal (correlated/subquery substitution); never
        // reaches the plan cache, so there is nothing to substitute.
        Expr::ValueLit(_) => {}
        Expr::Null => {}
        // Never cached (see `plan_contains_nested_project`); nothing to
        // substitute.
        Expr::NestedQuery(_) => {}
        Expr::LinkPath { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonicalize::{canonicalize, canonicalize_with_form};
    use crate::planner;

    #[test]
    fn test_cache_hit_substitutes_literal() {
        let mut cache = PlanCache::new(100);

        // First call: "User filter .id = 42" — miss, plan + insert.
        let q1 = "User filter .id = 42";
        let (h1, canon_h1, lits1) = canonicalize_with_form(q1).unwrap();
        let p1 = planner::plan(q1).unwrap();
        cache.insert(h1, canon_h1.clone(), p1, lits1.len());

        // Second call with a different literal — should hit and produce
        // a plan with the new literal substituted in.
        let q2 = "User filter .id = 99";
        let (h2, canon_h2, lits2) = canonicalize_with_form(q2).unwrap();
        assert_eq!(h1, h2, "different literals must hash the same");

        let plan = cache
            .get_with_substitution(h2, &canon_h2, &lits2)
            .expect("hit");

        // The plan should be `IndexScan { key: Literal::Int(99) }`.
        match plan {
            PlanNode::IndexScan { key, .. } => {
                assert_eq!(key, Expr::Literal(Literal::Int(99)));
            }
            other => panic!("expected IndexScan, got {other:?}"),
        }

        // First call's literal vector still holds 42, untouched — proves
        // we substituted on a clone, not the cached template.
        assert_eq!(lits1, vec![Literal::Int(42)]);
        assert_eq!(cache.hits, 1);
        assert_eq!(cache.misses, 0);
    }

    #[test]
    fn a_hash_collision_between_different_shapes_is_a_miss_not_a_wrong_plan() {
        // The cache key is a 64-bit FNV-1a, which is non-cryptographic:
        // colliding shapes are constructible by an adversary who can submit
        // query text, and before verify-on-hit existed a collision meant
        // executing the OTHER shape's plan — a silent wrong answer no gate
        // (oracle, dual-path) would catch in production. Building a real
        // collision needs a ~2^32 search, so this test files two different
        // canonical forms under the SAME key by hand; the mechanism under
        // test is the stored-canonical comparison, which cannot care how
        // the key collided.
        let mut cache = PlanCache::new(16);

        let q_user = "User filter .id = 42";
        let (h_user, canon_user, lits_user) = canonicalize_with_form(q_user).unwrap();
        let p_user = planner::plan(q_user).unwrap();
        cache.insert(h_user, canon_user.clone(), p_user, lits_user.len());

        let q_order = "Order filter .total = 7";
        let (_h_order, canon_order, lits_order) = canonicalize_with_form(q_order).unwrap();
        assert_ne!(canon_user, canon_order, "sanity: different shapes");

        // Simulated collision: the Order shape presents the User shape's key.
        assert!(
            cache
                .get_with_substitution(h_user, &canon_order, &lits_order)
                .is_none(),
            "a colliding shape must miss (and replan from source), never \
             execute the other shape's cached plan"
        );
        assert_eq!(cache.hash_collisions, 1, "the collision must be counted");

        // The genuine same-shape hit still works, canonical form and all.
        let (h2, canon2, lits2) = canonicalize_with_form("User filter .id = 99").unwrap();
        assert_eq!(h2, h_user);
        assert_eq!(canon2, canon_user);
        assert!(cache.get_with_substitution(h2, &canon2, &lits2).is_some());
    }

    #[test]
    fn canonicalize_with_form_bytes_are_exactly_what_the_hash_covers() {
        // The verify-on-hit comparison is only sound if the stored bytes and
        // the hash describe the same canonical stream: same shape => same
        // bytes AND same hash; different shape => different bytes.
        let (h1, c1, _) = canonicalize_with_form("User filter .id = 1").unwrap();
        let (h2, c2, _) = canonicalize_with_form("User  filter .id =   2 # c").unwrap();
        assert_eq!(h1, h2, "same shape must share the hash");
        assert_eq!(c1, c2, "same shape must share the canonical bytes");

        let (h3, c3, _) = canonicalize_with_form("Order filter .id = 1").unwrap();
        assert_ne!(c1, c3, "different shapes must differ in canonical bytes");
        assert_ne!(h1, h3);

        // And the wrapper agrees with the _with_form spelling.
        let (h4, _canon_h4, lits4) = canonicalize_with_form("User filter .id = 1").unwrap();
        assert_eq!(h4, h1);
        assert_eq!(lits4, vec![Literal::Int(1)]);
    }

    #[test]
    fn test_subquery_plan_not_cached() {
        // #137: `canonicalize` collects the inner `100` literal at the token
        // level, but it lives in an un-walked subquery AST that
        // `substitute_plan` can't reach (`count_literal_slots` returns 0).
        // The counts disagree, so the cache must refuse to store the plan —
        // otherwise a later same-shape call with a different inner literal
        // would be served this plan's stale `100`.
        let mut cache = PlanCache::new(100);
        let q = "User filter .id in (Ord filter .total > 100 { .user_id })";
        let (h, canon_h, lits) = canonicalize_with_form(q).unwrap();
        assert_eq!(lits.len(), 1, "canonicalize collects the inner literal");
        let plan = planner::plan(q).unwrap();
        assert_eq!(
            count_literal_slots(&plan),
            0,
            "the subquery literal is not a reachable substitution slot"
        );
        cache.insert(h, canon_h.clone(), plan, lits.len());
        assert!(cache.is_empty(), "subquery plans must not be cached (#137)");
        assert!(cache.get_with_substitution(h, &canon_h, &lits).is_none());
    }

    #[test]
    fn test_cache_miss_returns_none_and_bumps_counter() {
        let mut cache = PlanCache::new(100);
        assert!(cache.get_with_substitution(99999, &[], &[]).is_none());
        assert_eq!(cache.misses, 1);
        assert_eq!(cache.hits, 0);
    }

    #[test]
    fn test_multi_literal_filter_substitution() {
        let mut cache = PlanCache::new(100);
        let q1 = r#"User filter .age > 30 and .status = "active" { .name }"#;
        let (h1, canon_h1, lits1) = canonicalize_with_form(q1).unwrap();
        cache.insert(
            h1,
            canon_h1.clone(),
            planner::plan(q1).unwrap(),
            lits1.len(),
        );

        let q2 = r#"User filter .age > 50 and .status = "pending" { .name }"#;
        let (h2, canon_h2, lits2) = canonicalize_with_form(q2).unwrap();
        let plan = cache
            .get_with_substitution(h2, &canon_h2, &lits2)
            .expect("hit");

        // Walk the plan and pull out every literal — should be [50, "pending"].
        let mut found = Vec::new();
        collect_literals_for_test(&plan, &mut found);
        assert_eq!(
            found,
            vec![Literal::Int(50), Literal::String("pending".into()),]
        );
    }

    #[test]
    fn test_grouped_join_having_is_not_cached_without_source_slot_ordinals() {
        // Qualified grouped joins have the same ambiguity as single-table
        // grouped HAVING: planning no longer retains whether HAVING appeared
        // before or after the projection, so matching slot counts alone do not
        // make literal replay safe.
        let mut cache = PlanCache::new(100);
        let q1 = "User as u join Order as o on u.id = o.user_id \
                  group u.status having count(o.total) > 1 { u.status, n: count(o.total) }";
        let (h1, canon_h1, lits1) = canonicalize_with_form(q1).unwrap();
        let p1 = planner::plan(q1).unwrap();

        // Only the HAVING `1` is a substitutable literal; the slot count still
        // matches, proving the grouped-HAVING shape guard is what protects the
        // cache rather than an incidental count mismatch.
        assert_eq!(lits1.len(), 1, "only the HAVING literal is collected");
        assert_eq!(
            count_literal_slots(&p1),
            lits1.len(),
            "group keys/args are structural, so slots == literals (#137)"
        );
        cache.insert(h1, canon_h1.clone(), p1, lits1.len());
        assert!(cache.is_empty(), "grouped HAVING plans must not cache");

        let q2 = "User as u join Order as o on u.id = o.user_id \
                  group u.status having count(o.total) > 5 { u.status, n: count(o.total) }";
        let (h2, canon_h2, lits2) = canonicalize_with_form(q2).unwrap();
        assert_eq!(h1, h2, "different HAVING literal must hash the same");

        assert!(cache.get_with_substitution(h2, &canon_h2, &lits2).is_none());
        assert_eq!(cache.hits, 0);
        assert_eq!(cache.misses, 1);
    }

    #[test]
    fn json_path_slot_count_invariant() {
        // #137 property: over path-bearing queries, count_literal_slots(plan)
        // must equal the source literal count from canonicalize. Path segments
        // (keys and array indexes) are structural and must not inflate either
        // side, so the plan is cacheable.
        for q in [
            r#"Post filter .data->author->name = "x""#,
            r#"Post filter .data->tags->0 = "rust""#,
            r#"Post filter .data->age > 21 and .data->year = 2026"#,
            r#"Post filter .data->"weird key" = 1 { .id }"#,
            r#"Post { author: .data->author, first_tag: .data->tags->0 }"#,
        ] {
            let (_, lits) = canonicalize(q).unwrap();
            let plan = planner::plan(q).unwrap();
            assert_eq!(
                count_literal_slots(&plan),
                lits.len(),
                "slot count must equal source literal count for `{q}`"
            );
        }
    }

    #[test]
    fn json_path_plan_round_trips_cache() {
        // A path-bearing query caches on first call and, on a second call with
        // a DIFFERENT comparison literal but the SAME path, hits the cache and
        // substitutes the new literal (no panic, no stale value).
        let mut cache = PlanCache::new(100);
        let q1 = r#"Post filter .data->age > 21"#;
        let (h1, canon_h1, lits1) = canonicalize_with_form(q1).unwrap();
        let p1 = planner::plan(q1).unwrap();
        assert_eq!(count_literal_slots(&p1), lits1.len());
        cache.insert(h1, canon_h1.clone(), p1, lits1.len());
        assert_eq!(cache.len(), 1, "path plan must cache");

        let q2 = r#"Post filter .data->age > 65"#;
        let (h2, canon_h2, lits2) = canonicalize_with_form(q2).unwrap();
        assert_eq!(h1, h2, "same path, different literal → same hash");
        let plan = cache
            .get_with_substitution(h2, &canon_h2, &lits2)
            .expect("hit");

        let mut found = Vec::new();
        collect_literals_for_test(&plan, &mut found);
        assert_eq!(found, vec![Literal::Int(65)], "new literal substituted");
        assert_eq!(cache.hits, 1);
    }

    #[test]
    fn json_path_different_path_is_a_cache_miss() {
        let mut cache = PlanCache::new(100);
        let q1 = r#"Post filter .data->age > 21"#;
        let (h1, canon_h1, lits1) = canonicalize_with_form(q1).unwrap();
        cache.insert(
            h1,
            canon_h1.clone(),
            planner::plan(q1).unwrap(),
            lits1.len(),
        );

        // Different key → different shape → miss (would otherwise serve a plan
        // that walks the wrong path).
        let q2 = r#"Post filter .data->year > 21"#;
        let (h2, canon_h2, lits2) = canonicalize_with_form(q2).unwrap();
        assert!(
            cache.get_with_substitution(h2, &canon_h2, &lits2).is_none(),
            "a different path must not hit the cached plan"
        );
    }

    #[test]
    fn expression_aggregate_literal_substitutes_on_cache_hit() {
        let mut cache = PlanCache::new(8);
        let q1 = "Post group .data->kind { total: sum(.data->age + 1) }";
        let (h1, canon_h1, literals1) = canonicalize_with_form(q1).unwrap();
        let plan1 = planner::plan(q1).unwrap();
        assert_eq!(count_literal_slots(&plan1), literals1.len());
        cache.insert(h1, canon_h1.clone(), plan1, literals1.len());

        let q2 = "Post group .data->kind { total: sum(.data->age + 7) }";
        let (h2, canon_h2, literals2) = canonicalize_with_form(q2).unwrap();
        assert_eq!(h1, h2);
        let plan = cache
            .get_with_substitution(h2, &canon_h2, &literals2)
            .expect("hit");
        let mut found = Vec::new();
        collect_literals_for_test(&plan, &mut found);
        assert_eq!(found, vec![Literal::Int(7)]);
    }

    #[test]
    fn expression_index_equality_and_range_bounds_substitute_on_cache_hits() {
        let mut cache = PlanCache::new(8);

        let q1 = "Post filter .data->age = 21";
        let (h1, canon_h1, literals1) = canonicalize_with_form(q1).unwrap();
        let plan1 = planner::plan(q1).unwrap();
        assert!(matches!(plan1, PlanNode::ExprIndexScan { .. }));
        assert_eq!(count_literal_slots(&plan1), literals1.len());
        cache.insert(h1, canon_h1.clone(), plan1, literals1.len());

        let q2 = "Post filter .data->age = 65";
        let (h2, canon_h2, literals2) = canonicalize_with_form(q2).unwrap();
        assert_eq!(h1, h2);
        let plan = cache
            .get_with_substitution(h2, &canon_h2, &literals2)
            .expect("hit");
        let mut found = Vec::new();
        collect_literals_for_test(&plan, &mut found);
        assert_eq!(found, vec![Literal::Int(65)]);

        let q3 = "Post filter .data->age >= 18 and .data->age < 65";
        let (h3, canon_h3, literals3) = canonicalize_with_form(q3).unwrap();
        let plan3 = planner::plan(q3).unwrap();
        assert!(matches!(plan3, PlanNode::ExprRangeScan { .. }));
        assert_eq!(count_literal_slots(&plan3), literals3.len());
        cache.insert(h3, canon_h3.clone(), plan3, literals3.len());

        let q4 = "Post filter .data->age >= 25 and .data->age < 80";
        let (h4, canon_h4, literals4) = canonicalize_with_form(q4).unwrap();
        assert_eq!(h3, h4);
        let plan = cache
            .get_with_substitution(h4, &canon_h4, &literals4)
            .expect("hit");
        let mut found = Vec::new();
        collect_literals_for_test(&plan, &mut found);
        assert_eq!(found, vec![Literal::Int(25), Literal::Int(80)]);
    }

    #[test]
    fn ordered_expression_scan_limit_offset_substitute_in_canonical_order() {
        let mut cache = PlanCache::new(8);
        let q1 = "Post order .data->age desc limit 10 offset 2";
        let (h1, canon_h1, literals1) = canonicalize_with_form(q1).unwrap();
        let plan1 = planner::plan(q1).unwrap();
        assert!(matches!(plan1, PlanNode::OrderedExprIndexScan { .. }));
        assert_eq!(count_literal_slots(&plan1), literals1.len());
        cache.insert(h1, canon_h1.clone(), plan1, literals1.len());

        let q2 = "Post order .data->age desc limit 20 offset 3";
        let (h2, canon_h2, literals2) = canonicalize_with_form(q2).unwrap();
        assert_eq!(h1, h2);
        let plan = cache
            .get_with_substitution(h2, &canon_h2, &literals2)
            .expect("hit");
        let mut found = Vec::new();
        collect_literals_for_test(&plan, &mut found);
        assert_eq!(found, vec![Literal::Int(20), Literal::Int(3)]);
    }

    #[test]
    fn test_update_by_pk_substitution() {
        let mut cache = PlanCache::new(100);
        let q1 = "User filter .id = 1 update { age := 100 }";
        let (h1, canon_h1, lits1) = canonicalize_with_form(q1).unwrap();
        cache.insert(
            h1,
            canon_h1.clone(),
            planner::plan(q1).unwrap(),
            lits1.len(),
        );

        let q2 = "User filter .id = 7 update { age := 200 }";
        let (h2, canon_h2, lits2) = canonicalize_with_form(q2).unwrap();
        let plan = cache
            .get_with_substitution(h2, &canon_h2, &lits2)
            .expect("hit");

        let mut found = Vec::new();
        collect_literals_for_test(&plan, &mut found);
        assert_eq!(found, vec![Literal::Int(7), Literal::Int(200)]);
    }

    #[test]
    fn test_insert_substitution() {
        let mut cache = PlanCache::new(100);
        let q1 = r#"insert User { id := 1, name := "Alice", age := 20 }"#;
        let (h1, canon_h1, lits1) = canonicalize_with_form(q1).unwrap();
        cache.insert(
            h1,
            canon_h1.clone(),
            planner::plan(q1).unwrap(),
            lits1.len(),
        );

        let q2 = r#"insert User { id := 2, name := "Bob", age := 30 }"#;
        let (h2, canon_h2, lits2) = canonicalize_with_form(q2).unwrap();
        let plan = cache
            .get_with_substitution(h2, &canon_h2, &lits2)
            .expect("hit");

        let mut found = Vec::new();
        collect_literals_for_test(&plan, &mut found);
        assert_eq!(
            found,
            vec![
                Literal::Int(2),
                Literal::String("Bob".into()),
                Literal::Int(30),
            ]
        );
    }

    /// #151/#140-class: `uuid("…")` const-fold sugar plans as
    /// `Cast(Literal::String, Uuid)` — one substitutable slot. It must cache
    /// AND rebind the inner string on a same-shape second call (a bulk load).
    #[test]
    fn test_insert_uuid_sugar_cacheable_and_substitutes() {
        let mut cache = PlanCache::new(100);
        let q1 = r#"insert User { id := uuid("00000000-0000-0000-0000-000000000001") }"#;
        let (h1, canon_h1, lits1) = canonicalize_with_form(q1).unwrap();
        assert_eq!(lits1.len(), 1, "the inner string is the only literal");
        let plan = planner::plan(q1).unwrap();
        assert_eq!(
            count_literal_slots(&plan),
            1,
            "Cast wrapping a Literal is a reachable substitution slot"
        );
        cache.insert(h1, canon_h1.clone(), plan, lits1.len());
        assert!(!cache.is_empty(), "uuid() insert must be cacheable");

        let q2 = r#"insert User { id := uuid("00000000-0000-0000-0000-000000000002") }"#;
        let (h2, canon_h2, lits2) = canonicalize_with_form(q2).unwrap();
        assert_eq!(h1, h2, "same shape hashes identically");
        let subst = cache
            .get_with_substitution(h2, &canon_h2, &lits2)
            .expect("hit");

        let mut found = Vec::new();
        collect_literals_for_test(&subst, &mut found);
        assert_eq!(
            found,
            vec![Literal::String(
                "00000000-0000-0000-0000-000000000002".into()
            )],
            "the second call's uuid must be substituted in, not the cached one"
        );
    }

    /// Two-arg `cast(.x, "uuid")` bakes the target into the AST but leaves the
    /// `"uuid"` string as a collected literal with no matching plan slot, so
    /// the count-mismatch guard refuses to cache it (pre-existing behavior,
    /// now confirmed for the uuid target).
    #[test]
    fn test_two_arg_cast_uuid_not_cached() {
        let mut cache = PlanCache::new(100);
        let q = r#"User filter .id = cast(.other, "uuid")"#;
        let (h, canon_h, lits) = canonicalize_with_form(q).unwrap();
        assert_eq!(
            lits.len(),
            1,
            "canonicalize collects the cast-target string"
        );
        let plan = planner::plan(q).unwrap();
        assert_eq!(
            count_literal_slots(&plan),
            0,
            "the cast target is baked into the AST, not a slot"
        );
        cache.insert(h, canon_h.clone(), plan, lits.len());
        assert!(cache.is_empty(), "cast(x, \"uuid\") must not be cached");
    }

    #[test]
    fn test_eviction_on_capacity() {
        let mut cache = PlanCache::new(2);
        let q1 = "User";
        let q2 = "User filter .age > 1";
        let _q3 = "User filter .age > 2";
        // q3 has same canonical as q2 — won't trigger eviction.
        // Use a different shape to force eviction.
        let q3_distinct = "User filter .id = 5";

        let (h1, canon_h1, lits1) = canonicalize_with_form(q1).unwrap();
        let (h2, canon_h2, lits2) = canonicalize_with_form(q2).unwrap();
        let (h3, canon_h3, lits3) = canonicalize_with_form(q3_distinct).unwrap();
        cache.insert(
            h1,
            canon_h1.clone(),
            planner::plan(q1).unwrap(),
            lits1.len(),
        );
        cache.insert(
            h2,
            canon_h2.clone(),
            planner::plan(q2).unwrap(),
            lits2.len(),
        );
        // Cache full → inserting a third *new* shape should clear.
        cache.insert(
            h3,
            canon_h3.clone(),
            planner::plan(q3_distinct).unwrap(),
            lits3.len(),
        );
        assert!(cache.cache.contains_key(&h3));
        assert_eq!(cache.cache.len(), 1);
    }

    /// Test helper — depth-first walk that pulls out every Literal in the
    /// same order `substitute_plan` would visit them. Used to verify
    /// substitution actually wrote to the right slots.
    fn collect_literals_for_test(plan: &PlanNode, out: &mut Vec<Literal>) {
        match plan {
            PlanNode::SeqScan { .. } => {}
            PlanNode::AliasScan { .. } => {}
            PlanNode::Alias { input, .. } => collect_literals_for_test(input, out),
            PlanNode::IndexScan { key, .. } => collect_expr_literals(key, out),
            PlanNode::IndexMultiScan { keys, .. } => {
                for key in keys {
                    collect_expr_literals(key, out);
                }
            }
            PlanNode::RangeScan { start, end, .. } => {
                if let Some((expr, _)) = start {
                    collect_expr_literals(expr, out);
                }
                if let Some((expr, _)) = end {
                    collect_expr_literals(expr, out);
                }
            }
            PlanNode::ExprIndexScan { key, .. } => collect_expr_literals(key, out),
            PlanNode::ExprRangeScan { start, end, .. } => {
                if let Some((expr, _)) = start {
                    collect_expr_literals(expr, out);
                }
                if let Some((expr, _)) = end {
                    collect_expr_literals(expr, out);
                }
            }
            PlanNode::OrderedExprIndexScan { limit, offset, .. } => {
                collect_expr_literals(limit, out);
                if let Some(offset) = offset {
                    collect_expr_literals(offset, out);
                }
            }
            PlanNode::Filter { input, predicate } => {
                collect_literals_for_test(input, out);
                collect_expr_literals(predicate, out);
            }
            PlanNode::Project { input, fields } => {
                collect_literals_for_test(input, out);
                for f in fields {
                    collect_expr_literals(&f.expr, out);
                }
            }
            PlanNode::NestedProject { input, fields } => {
                fn collect_nested(nested: &crate::plan::NestedProjection, out: &mut Vec<Literal>) {
                    if let Some(residual) = &nested.residual {
                        collect_expr_literals(residual, out);
                    }
                    if let Some(limit) = &nested.limit {
                        collect_expr_literals(limit, out);
                    }
                    if let Some(offset) = &nested.offset {
                        collect_expr_literals(offset, out);
                    }
                    for field in &nested.fields {
                        if let crate::plan::NestedField::Nested(inner) = field {
                            collect_nested(inner, out);
                        }
                    }
                }
                collect_literals_for_test(input, out);
                for field in fields {
                    match field {
                        crate::plan::NestedProjectField::Plain(f) => {
                            collect_expr_literals(&f.expr, out);
                        }
                        crate::plan::NestedProjectField::Nested(nested) => {
                            collect_nested(nested, out);
                        }
                        crate::plan::NestedProjectField::Link(_) => {}
                    }
                }
            }
            PlanNode::Sort { input, keys } => {
                collect_literals_for_test(input, out);
                for key in keys {
                    collect_expr_literals(&key.expr, out);
                }
            }
            PlanNode::Limit { input, count } => {
                collect_literals_for_test(input, out);
                collect_expr_literals(count, out);
            }
            PlanNode::Offset { input, count } => {
                collect_literals_for_test(input, out);
                collect_expr_literals(count, out);
            }
            PlanNode::Aggregate {
                input, argument, ..
            } => {
                collect_literals_for_test(input, out);
                if let Some(argument) = argument {
                    collect_expr_literals(argument, out);
                }
            }
            PlanNode::NestedLoopJoin {
                left, right, on, ..
            } => {
                collect_literals_for_test(left, out);
                collect_literals_for_test(right, out);
                if let Some(pred) = on {
                    collect_expr_literals(pred, out);
                }
            }
            PlanNode::Insert { rows, .. } => {
                for assignments in rows {
                    for a in assignments {
                        collect_expr_literals(&a.value, out);
                    }
                }
            }
            PlanNode::Upsert {
                assignments,
                on_conflict,
                ..
            } => {
                for a in assignments {
                    collect_expr_literals(&a.value, out);
                }
                for a in on_conflict {
                    collect_expr_literals(&a.value, out);
                }
            }
            PlanNode::Update {
                input, assignments, ..
            } => {
                collect_literals_for_test(input, out);
                for a in assignments {
                    collect_expr_literals(&a.value, out);
                }
            }
            PlanNode::Distinct { input } => collect_literals_for_test(input, out),
            PlanNode::GroupBy {
                input,
                keys,
                aggregates,
                having,
            } => {
                collect_literals_for_test(input, out);
                for key in keys {
                    collect_expr_literals(&key.expr, out);
                }
                for aggregate in aggregates {
                    collect_expr_literals(&aggregate.argument, out);
                }
                if let Some(pred) = having {
                    collect_expr_literals(pred, out);
                }
            }
            PlanNode::Delete { input, .. } => collect_literals_for_test(input, out),
            PlanNode::CreateTable { .. } => {}
            PlanNode::CreateLink { .. } => {}
            PlanNode::DropLink { .. } => {}
            PlanNode::AlterTable { .. } => {}
            PlanNode::DropTable { .. } => {}
            PlanNode::CreateView { .. } => {}
            PlanNode::RefreshView { .. } => {}
            PlanNode::DropView { .. } => {}
            PlanNode::Window { input, windows } => {
                collect_literals_for_test(input, out);
                for w in windows {
                    for arg in &w.args {
                        collect_expr_literals(arg, out);
                    }
                    for expr in &w.partition_by {
                        collect_expr_literals(expr, out);
                    }
                    for key in &w.order_by {
                        collect_expr_literals(&key.expr, out);
                    }
                }
            }
            PlanNode::Union { left, right, .. } => {
                collect_literals_for_test(left, out);
                collect_literals_for_test(right, out);
            }
            PlanNode::Explain { input } => {
                collect_literals_for_test(input, out);
            }
            PlanNode::ListTypes | PlanNode::Describe { .. } | PlanNode::ListLinks => {}
            PlanNode::Begin | PlanNode::Commit | PlanNode::Rollback => {}
        }
    }

    fn collect_expr_literals(expr: &Expr, out: &mut Vec<Literal>) {
        match expr {
            Expr::Literal(l) => out.push(l.clone()),
            Expr::Field(_) | Expr::QualifiedField { .. } | Expr::Param(_) => {}
            Expr::BinaryOp(l, _, r) => {
                collect_expr_literals(l, out);
                collect_expr_literals(r, out);
            }
            Expr::UnaryOp(_, inner) => collect_expr_literals(inner, out),
            Expr::FunctionCall(_, inner, _) => collect_expr_literals(inner, out),
            Expr::Coalesce(l, r) => {
                collect_expr_literals(l, out);
                collect_expr_literals(r, out);
            }
            Expr::InList { expr, list, .. } => {
                collect_expr_literals(expr, out);
                for item in list {
                    collect_expr_literals(item, out);
                }
            }
            Expr::ScalarFunc(_, args) => {
                for a in args {
                    collect_expr_literals(a, out);
                }
            }
            Expr::Cast(inner, _) => collect_expr_literals(inner, out),
            Expr::Case { whens, else_expr } => {
                for (cond, result) in whens {
                    collect_expr_literals(cond, out);
                    collect_expr_literals(result, out);
                }
                if let Some(e) = else_expr {
                    collect_expr_literals(e, out);
                }
            }
            Expr::InSubquery { expr, .. } => {
                collect_expr_literals(expr, out);
            }
            Expr::ExistsSubquery { .. } => {}
            Expr::Window {
                args,
                partition_by,
                order_by,
                ..
            } => {
                for a in args {
                    collect_expr_literals(a, out);
                }
                for expr in partition_by {
                    collect_expr_literals(expr, out);
                }
                for key in order_by {
                    collect_expr_literals(&key.expr, out);
                }
            }
            // JSON path segments are structural, never literals — mirror
            // count_expr/substitute_expr and recurse into the base only.
            Expr::JsonPath { base, .. } => collect_expr_literals(base, out),
            Expr::ValueLit(_) => {}
            Expr::Null => {}
            // Never cached; mirrors count_expr/substitute_expr.
            Expr::NestedQuery(_) => {}
            Expr::LinkPath { .. } => {}
        }
    }
}
