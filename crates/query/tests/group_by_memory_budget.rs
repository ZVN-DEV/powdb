//! Grouped aggregates charge their per-group state (the group hash table, the
//! accumulators and the result rows) to the per-query memory budget. The
//! charge has to follow the memory a query really holds rather than a
//! worst-case multiple of it: high-cardinality group-bys that v0.30.0 answered
//! at the default 256 MiB budget must still be answered, and a query whose
//! state does not fit must be refused before it allocates past the budget.
//!
//! The first three tests are the PR #294 review's finding-1 cases. For the
//! last one, this binary's global allocator records each test thread's live
//! and peak heap bytes, so the test can compare what a query charges with what
//! it actually holds.

#![cfg(feature = "testing")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use powdb_query::executor::{capture_query_work, Engine};
use powdb_query::result::{QueryError, QueryResult};
use powdb_storage::types::Value;

// ─── heap tracking ──────────────────────────────────────────────────────────

// Per-thread counters: tests run on parallel threads and every query runs to
// completion on its caller's thread, so a thread-local count isolates one
// test's measurement from the others.
thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn track(delta: isize) {
    // `try_with`: the allocator also runs while a thread's locals are torn down.
    let _ = TRACKING.try_with(|on| {
        if on.get() {
            let live = LIVE.with(|l| {
                let v = l.get() + delta;
                l.set(v);
                v
            });
            PEAK.with(|p| p.set(p.get().max(live)));
        }
    });
}

struct TrackingAllocator;

// SAFETY: every call forwards its pointer and layout unchanged to `System`;
// the bookkeeping touches only const-initialized thread-local `Cell`s and never
// allocates.
unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded caller-provided layout.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            track(layout.size() as isize);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded original pointer and layout.
        unsafe { System.dealloc(ptr, layout) };
        track(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded caller-provided allocation and new size.
        let next = unsafe { System.realloc(ptr, layout, new_size) };
        if !next.is_null() {
            // Counted as a copy (new block live before the old one is freed),
            // the worst case a growing buffer can cost.
            track(new_size as isize);
            track(-(layout.size() as isize));
        }
        next
    }
}

#[global_allocator]
static ALLOCATOR: TrackingAllocator = TrackingAllocator;

/// Run `f` and return its result with the highest number of heap bytes the
/// current thread held above its starting point while it ran.
fn peak_heap_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
    LIVE.with(|l| l.set(0));
    PEAK.with(|p| p.set(0));
    TRACKING.with(|t| t.set(true));
    let out = f();
    TRACKING.with(|t| t.set(false));
    (out, PEAK.with(|p| p.get()).max(0) as usize)
}

// ─── fixtures ───────────────────────────────────────────────────────────────

const DEFAULT_BUDGET: usize = 256 * 1024 * 1024;

const FIVE_AGGS: &str = "{ .k, s: sum(.v), lo: min(.v), hi: max(.v), a: avg(.v), n: count(*) }";

fn fresh() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(dir.path()).unwrap();
    (dir, engine)
}

fn ex(e: &mut Engine, q: &str) {
    e.execute_powql(q)
        .unwrap_or_else(|err| panic!("{q}: {err}"));
}

fn ins(e: &mut Engine, table: &str, row: Vec<Value>) {
    e.catalog_mut()
        .get_table_mut(table)
        .unwrap()
        .insert(&row)
        .unwrap();
}

fn rows_of(q: &str, r: Result<QueryResult, QueryError>) -> Vec<Vec<Value>> {
    match r.unwrap_or_else(|err| panic!("{q}: {err}")) {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("{q}: expected rows, got {other:?}"),
    }
}

/// `K { k, v }` with `n` unique keys `k = i`, `v = i * 7`. `indexed` adds an
/// index on `k`, which sends `filter .k >= 0 group .k` down the materialized
/// (index-scan) group path instead of the streaming one.
fn key_table(n: i64, indexed: bool) -> (tempfile::TempDir, Engine) {
    let (d, mut e) = fresh();
    ex(&mut e, "type K { required k: int, v: int }");
    if indexed {
        ex(&mut e, "alter K add index .k");
    }
    for i in 0..n {
        ins(&mut e, "K", vec![Value::Int(i), Value::Int(i * 7)]);
    }
    (d, e)
}

fn assert_five_aggs(rows: &[Vec<Value>], n: usize) {
    assert_eq!(rows.len(), n);
    for (i, row) in [0, n / 2, n - 1].into_iter().map(|i| (i, &rows[i])) {
        let k = i as i64;
        assert_eq!(
            row,
            &vec![
                Value::Int(k),
                Value::Int(k * 7),
                Value::Int(k * 7),
                Value::Int(k * 7),
                Value::Float((k * 7) as f64),
                Value::Int(1),
            ],
            "group {k}"
        );
    }
}

// ─── review finding 1 ───────────────────────────────────────────────────────

/// F1a: 500,000 groups and five aggregates on the streaming path. v0.30.0
/// answers this at the default budget (it charged only the 88-byte input rows);
/// the first cut of the streaming path charged about 577 bytes per group and
/// refused it.
#[test]
fn streaming_high_cardinality_group_by_fits_default_budget() {
    let (_d, mut e) = key_table(500_000, false);
    assert_eq!(e.query_memory_limit(), DEFAULT_BUDGET);
    let q = format!("K group .k {FIVE_AGGS}");
    let rows = rows_of(&q, e.execute_powql(&q));
    assert_five_aggs(&rows, 500_000);
}

/// F1b: 250,000 groups over an index-scan input, which takes the materialized
/// group path (as joins, subquery filters and symmetric aggregates do). That
/// path charges the input rows and the group state, since both are live at
/// once; it still has to answer what v0.30.0 answered at the default budget.
#[test]
fn materialized_high_cardinality_group_by_fits_default_budget() {
    let (_d, mut e) = key_table(250_000, true);
    assert_eq!(e.query_memory_limit(), DEFAULT_BUDGET);
    let q = format!("K filter .k >= 0 group .k {FIVE_AGGS}");
    let rows = rows_of(&q, e.execute_powql(&q));
    assert_five_aggs(&rows, 250_000);
}

/// F1c, scaled down: 2,000 groups under the per-group allowance the default
/// budget gives F1a (256 MiB / 500,000 groups, about 537 bytes a group) are
/// answered on both execution surfaces. Under 400,000 bytes they are refused,
/// and refused early: the 2,000 result rows alone (a 24-byte row vector plus
/// six 32-byte values each) take 432,000 bytes, so honest accounting cannot fit
/// them, and the refusal has to come before the scan finishes, not after the
/// memory is spent.
#[test]
fn scaled_group_by_fits_per_group_allowance_and_refuses_early_below_it() {
    let (_d, mut e) = key_table(2_000, false);
    let q = format!("K group .k {FIVE_AGGS}");

    e.set_query_memory_limit(DEFAULT_BUDGET / 500_000 * 2_000);
    assert_five_aggs(&rows_of(&q, e.execute_powql(&q)), 2_000);
    assert_five_aggs(&rows_of(&q, e.execute_powql_readonly(&q)), 2_000);

    e.set_query_memory_limit(400_000);
    let (rw, work_rw) = capture_query_work(|| e.execute_powql(&q));
    assert!(
        matches!(rw, Err(QueryError::MemoryLimitExceeded { .. })),
        "{rw:?}"
    );
    assert!(
        work_rw.seq_rows < 2_000,
        "scanned {} rows",
        work_rw.seq_rows
    );
    let (ro, work_ro) = capture_query_work(|| e.execute_powql_readonly(&q));
    assert!(
        matches!(ro, Err(QueryError::MemoryLimitExceeded { .. })),
        "{ro:?}"
    );
    assert!(
        work_ro.seq_rows < 2_000,
        "scanned {} rows",
        work_ro.seq_rows
    );
}

// ─── charge against real heap ───────────────────────────────────────────────

/// Smallest budget `q` succeeds under. Charging is monotonic and deterministic,
/// so this is exactly the number of bytes the query charges.
fn min_budget(e: &mut Engine, q: &str) -> usize {
    let (mut lo, mut hi) = (0usize, 1usize << 31);
    e.set_query_memory_limit(hi);
    rows_of(q, e.execute_powql(q));
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        e.set_query_memory_limit(mid);
        match e.execute_powql(q) {
            Ok(_) => hi = mid,
            Err(QueryError::MemoryLimitExceeded { .. }) => lo = mid,
            Err(err) => panic!("{q}: {err}"),
        }
    }
    hi
}

/// For every group-path shape, the bytes a query charges stay close to the
/// heap it actually holds at its peak: never meaningfully below it (the budget
/// must not be overspent) and never a large multiple of it (the budget must not
/// refuse work that fits).
#[test]
fn group_by_charge_tracks_peak_heap() {
    let (_d, mut e) = fresh();
    ex(
        &mut e,
        "type G { required k: int, v: int, s: str, f: float }",
    );
    ex(&mut e, "type GI { required k: int, v: int }");
    ex(&mut e, "alter GI add index .k");
    let n = 20_000i64;
    for i in 0..n {
        ins(
            &mut e,
            "G",
            vec![
                Value::Int(i),
                Value::Int(i * 7),
                Value::Str(format!("name-{i:06}")),
                Value::Float(i as f64 * 0.5),
            ],
        );
        ins(&mut e, "GI", vec![Value::Int(i), Value::Int(i * 7)]);
    }

    let n = n as usize;
    let mut report = String::new();
    let mut most_under = 0usize;
    let mut most_over = 0.0f64;
    for (q, groups) in [
        ("G group .k { .k, n: count(*) }".to_string(), n),
        (format!("G group .k {FIVE_AGGS}"), n),
        ("G group .s { .s, n: count(*) }".to_string(), n),
        (
            "G group .s { .s, t: sum(.v), lo: min(.v), n: count(*) }".to_string(),
            n,
        ),
        ("G group .f { .f, t: sum(.v) }".to_string(), n),
        (
            "G group .k { .k, d: count(distinct .s), m: max(.s) }".to_string(),
            n,
        ),
        ("G group .k, .s { n: count(*) }".to_string(), n),
        (
            "G group .k * 2 { n: count(*), t: sum(.v * 2) }".to_string(),
            n,
        ),
        ("G group 1 { d: count(distinct .s) }".to_string(), 1),
        ("G group 1 { d: count(distinct .k) }".to_string(), 1),
        (format!("GI filter .k >= 0 group .k {FIVE_AGGS}"), n),
        (
            "GI filter .k >= 0 group 1 { d: count(distinct .v) }".to_string(),
            1,
        ),
    ] {
        e.set_query_memory_limit(1 << 31);
        // Warm the plan cache so the measured run allocates only execution state.
        rows_of(&q, e.execute_powql(&q));
        let (r, peak) = peak_heap_during(|| e.execute_powql(&q));
        assert_eq!(rows_of(&q, r).len(), groups, "{q}");
        let charged = min_budget(&mut e, &q);
        let ratio = charged as f64 / peak as f64;
        most_under = most_under.max(peak.saturating_sub(charged));
        most_over = most_over.max(ratio);
        report.push_str(&format!(
            "{q}\n    charged={charged} peak_heap={peak} ratio={ratio:.3}\n"
        ));
    }
    eprintln!("{report}");
    // Never below the real peak, apart from a few KiB of per-query overhead
    // that is not group state (the plan, the result header): a query is
    // refused before it holds more than its budget. The tracker counts every
    // reallocation as a copy (old and new block live together), the worst
    // case for a growing buffer.
    assert!(
        most_under <= 4096,
        "a query held {most_under} bytes more than it charged:\n{report}"
    );
    // Never a large multiple of it. What remains above 1.0 is state that is
    // charged as a sum but freed before (or while) the state after it is
    // built: the group table and key buffers before the result rows, and
    // accumulator heap (distinct sets, chunks) while the rows are built. The
    // widest gap is a two-column key with one aggregate (about 1.6x), where
    // the table and the key buffers are large next to the result rows.
    assert!(
        most_over <= 1.7,
        "a query charged {most_over:.3}x what it held:\n{report}"
    );
}
