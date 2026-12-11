//! Total application-allocator bytes during cold readonly grouped aggregates.
//! Verifies that grouped streaming accumulators allocate O(groups) memory, not
//! O(rows), as table size scales 10x with fixed group cardinality.
use powdb_query::executor::Engine;
use powdb_storage::types::Value;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct CountingAllocator;
static TRACK: AtomicBool = AtomicBool::new(false);
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

fn allocated(bytes: usize) {
    if TRACK.load(Ordering::Relaxed) {
        ALLOCATED.fetch_add(bytes, Ordering::Relaxed);
    }
}

// SAFETY: pointers/layouts are forwarded unchanged to System; counters do not
// allocate. This binary runs one synchronous test with tracking enabled only
// during cold queries, not during fixture construction.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded caller-provided layout.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded original pointer and layout.
        unsafe { System.dealloc(ptr, layout) };
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: forwarded caller-provided allocation and new size.
        let next = unsafe { System.realloc(ptr, layout, size) };
        if !next.is_null() && TRACK.load(Ordering::Relaxed) {
            allocated(size);
        }
        next
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn measure_grouped_alloc(rows: i64, query: &str) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql(
            "type Post { id: int, status: str, score: int, rating: float, title: str, body: str }",
        )
        .unwrap();
    let statuses = ["draft", "published", "archived", "pending", "review"];
    let body = "x".repeat(256);
    for id in 0..rows {
        engine
            .catalog_mut()
            .get_table_mut("Post")
            .unwrap()
            .insert(&vec![
                Value::Int(id),
                Value::Str(statuses[(id as usize) % statuses.len()].into()),
                Value::Int(id % 100),
                Value::Float((id % 50) as f64 / 10.0),
                Value::Str(format!("t_{id:06}")),
                Value::Str(body.clone()),
            ])
            .unwrap();
    }
    ALLOCATED.store(0, Ordering::Relaxed);
    TRACK.store(true, Ordering::Relaxed);
    let result = engine.execute_powql_readonly(query);
    TRACK.store(false, Ordering::Relaxed);
    assert!(result.is_ok(), "`{query}` failed: {result:?}");
    ALLOCATED.load(Ordering::Relaxed)
}

#[test]
fn grouped_and_max_title_allocations_scale_with_groups_not_rows() {
    for query in [
        "Post group .status { .status, n: count(*), total: sum(.score), mean: avg(.rating), lo: min(.score), hi: max(.score) }",
        "Post group .score { .score, n: count(*) }",
        "Post group 1 { top: max(.title) }",
        "Post filter .score < 50 group .status { .status, n: count(*) }",
    ] {
        let small = measure_grouped_alloc(2_000, query);
        let large = measure_grouped_alloc(20_000, query);
        eprintln!("grouped alloc `{query}`: small={small}, large={large}");
        assert!(
            large <= 1024 * 1024,
            "`{query}` materialized input: {large} bytes"
        );
        assert!(
            large <= small + 16 * 1024,
            "`{query}` allocated per row: small={small}, large={large}"
        );
    }
}
