//! ENG-8086: Generalized multi-key bounded top-K and late projection parity.
//!
//! Compares mixed directions, ties, expression sort keys, null ordering
//! (NULLS LAST in both directions per key), offsets, late projection, overflow
//! tables, memory budgets, and cancellation against the generic executor on
//! both mutable and read-only admission surfaces.

#![cfg(feature = "testing")]

use powdb_query::executor::{capture_query_work, Engine};
use powdb_query::result::{QueryError, QueryResult};
use powdb_storage::pj1::parse_json_text;
use powdb_storage::types::Value;

fn rows(result: QueryResult) -> (Vec<String>, Vec<Vec<Value>>) {
    match result {
        QueryResult::Rows { columns, rows } => (columns, rows),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// Assert that fast mutable, fast readonly, generic mutable, and generic
/// readonly all produce identical columns and row order, AND that the top-K
/// fast path actually participated (recorded `"project-filter-sort-limit"`).
fn assert_top_k_matches_generic(engine: &mut Engine, query: &str) {
    engine.set_force_generic_path(false);
    let fast_mut = rows(engine.execute_powql(query).expect(query));
    let fast_ro = rows(engine.execute_powql_readonly(query).expect(query));

    engine.set_force_generic_path(true);
    engine.reset_forced_generic_sites();
    let generic_mut = rows(engine.execute_powql(query).expect(query));
    let declined = engine.forced_generic_sites();
    let generic_ro = rows(engine.execute_powql_readonly(query).expect(query));
    engine.set_force_generic_path(false);

    assert!(
        declined.contains(&"project-filter-sort-limit"),
        "expected `{query}` to hit top-K fast path; declined sites: {declined:?}"
    );
    assert_eq!(fast_mut, generic_mut, "mutable mismatch for `{query}`");
    assert_eq!(fast_ro, generic_ro, "readonly mismatch for `{query}`");
    assert_eq!(fast_mut, fast_ro, "surface mismatch for `{query}`");
}

fn rich_fixture() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut engine = Engine::new(dir.path()).expect("open");
    engine
        .execute_powql(
            "type Rec { \
                required id: int, \
                score: int, \
                rating: float, \
                ts: datetime, \
                title: str, \
                flag: bool, \
                tag: str, \
                doc: json, \
                body: str \
            }",
        )
        .expect("schema");

    let titles = [
        Some("alpha"),
        Some("Alpha"),
        Some("bravo"),
        Some("alpha\0zero"),
        Some("café"),
        Some("delta"),
        None,
        Some(""),
    ];
    let tags = ["red", "blue", "green", "gold"];
    let mut tbl_rows = Vec::new();
    for i in 0..180i64 {
        let score = if i % 7 == 0 {
            Value::Empty
        } else {
            Value::Int((i * 17) % 12 - 3) // deliberate heavy ties + negatives
        };
        let rating = match i % 9 {
            0 => Value::Empty,
            1 => Value::Float(-0.0),
            2 => Value::Float(0.0),
            3 => Value::Float(-5.5),
            4 => Value::Float(f64::NAN),
            _ => Value::Float(((i * 13) % 20) as f64 / 4.0 - 2.0),
        };
        let ts = if i % 11 == 0 {
            Value::Empty
        } else {
            Value::DateTime(1_700_000_000_000_000 + ((i * 53) % 30) * 1_000_000)
        };
        let title = match titles[(i as usize) % titles.len()] {
            Some(s) => Value::Str(format!("{s}_{:02}", i % 9)),
            None => Value::Empty,
        };
        let flag = if i % 5 == 0 {
            Value::Empty
        } else {
            Value::Bool(i % 2 == 0)
        };
        let tag = Value::Str(tags[(i as usize) % tags.len()].to_string());
        let doc_text = if i % 6 == 0 {
            r#"{"priority":null,"label":"none"}"#.to_string()
        } else {
            format!(r#"{{"priority":{},"label":"l{}"}}"#, (i * 7) % 15, i % 4)
        };
        let doc = Value::Json(parse_json_text(&doc_text).expect("pj1").into());
        let body = Value::Str(format!("payload-{i}-{}", "x".repeat(120)));

        tbl_rows.push(vec![
            Value::Int(i),
            score,
            rating,
            ts,
            title,
            flag,
            tag,
            doc,
            body,
        ]);
    }
    let tbl = engine.catalog_mut().get_table_mut("Rec").expect("table");
    for row in tbl_rows {
        tbl.insert(&row).expect("insert");
    }
    engine.catalog_mut().checkpoint().expect("checkpoint");
    (dir, engine)
}

#[test]
fn mixed_directions_ties_nulls_and_offsets_match_generic() {
    let (_dir, mut engine) = rich_fixture();

    let queries = [
        // Single fixed-width keys (Int, DateTime, Float) with ties, nulls, offsets, with/without Project.
        "Rec order .score desc limit 10",
        "Rec order .score asc limit 10 offset 15",
        "Rec order .score desc limit 20 offset 150", // crosses from non-null into NULLS LAST
        "Rec order .score asc limit 25 offset 160",  // deep inside NULLS LAST tail
        "Rec order .score desc limit 10 offset 500", // offset past table size
        "Rec order .ts desc limit 12",
        "Rec order .ts asc limit 12 offset 25 { .id, .ts }",
        "Rec order .rating asc limit 15 { .id, .rating }",
        "Rec order .rating desc limit 15 offset 10 { .id, .rating }",
        "Rec order .rating desc limit 30 offset 155 { .id, .rating }",
        // Single string key (ASC/DESC, UTF-8, embedded NUL, empty string, NULLS LAST, offset).
        "Rec order .title asc limit 15",
        "Rec order .title desc limit 15",
        "Rec order .title asc limit 20 offset 150 { .id, .title }",
        "Rec order .title desc limit 20 offset 150 { .id, .title }",
        "Rec order .title asc limit 10 offset 0 { t: .title, .id }",
        // 2-key fixed-width (Tier 2A): all 4 direction combos + NULLS LAST per key + offsets.
        "Rec order .score desc, .id desc limit 15",
        "Rec order .score desc, .id asc limit 15 offset 10",
        "Rec order .score asc, .rating desc limit 20 offset 5",
        "Rec order .score desc, .rating asc limit 25 offset 150", // primary NULLs ordered by secondary!
        "Rec order .flag desc, .ts asc limit 20 offset 30 { .id, .flag, .ts }",
        "Rec order .flag asc, .score desc limit 25 offset 140 { .id, .flag, .score }",
        // 3+ key fixed-width (Tier 2A N-key) with mixed directions + ties + nulls.
        "Rec order .flag asc, .score desc, .rating asc, .id desc limit 18 offset 22",
        "Rec order .score desc, .flag desc, .ts desc limit 25 offset 145 { .id, .score, .flag, .ts }",
        // Multi-key mixed types (Tier 3: str + int + float + bool).
        "Rec order .tag asc, .score desc, .id asc limit 15 offset 12",
        "Rec order .title desc, .score asc, .id desc limit 20 offset 140 { .id, .title, .score }",
        "Rec order .score desc, .title asc limit 20 offset 150 { .id, .score, .title }",
        // Filtered top-K (both compiled and non-compiled predicates).
        "Rec filter .score > 2 order .score desc, .id asc limit 10 offset 5",
        "Rec filter .tag = \"red\" order .title asc limit 10 offset 3 { .id, .title }",
        "Rec filter .flag = true order .rating desc, .id desc limit 12 offset 4 { .id, .rating }",
        "Rec filter upper(.tag) = \"GOLD\" order .score desc, .id asc limit 10 offset 2 { .id, .tag, .score }",
        "Rec filter .title != null order .title desc limit 10 offset 20 { .id, .title }",
        // Limit 0 (plain fields, no filter).
        "Rec order .score desc, .id asc limit 0",
        "Rec order .title asc limit 0 offset 5 { .id, .title }",
    ];

    for query in queries {
        assert_top_k_matches_generic(&mut engine, query);
    }
}

#[test]
fn expression_sort_keys_and_computed_late_projections_match_generic() {
    let (_dir, mut engine) = rich_fixture();

    let queries = [
        // Arithmetic expression sort keys. These decline to the generic sort
        // (a heap would evaluate them on rows the generic comparator never
        // evaluates; see `top_k_review_regressions.rs`) and must still match.
        "Rec order .score * 2 + .id desc limit 12 offset 5 { .id, .score }",
        "Rec order .id - .score asc, .id desc limit 15 offset 10",
        // String function sort key + secondary column.
        "Rec order lower(.title) asc, .id desc limit 15 offset 10 { .id, .title }",
        // Coalesce expression turning NULLs into sentinel values vs remaining NULLs.
        "Rec order (.score ?? -999) asc, .id asc limit 20 offset 10 { .id, .score }",
        "Rec order (.score ?? 999) desc, .id asc limit 20 offset 5 { .id, .score }",
        // CASE expression sort key.
        "Rec order case when .tag = \"gold\" then 0 when .tag = \"red\" then 1 else 2 end asc, .score desc, .id asc limit 15 offset 8 { .id, .tag, .score }",
        // JSON path sort key (with JSON null -> NULLS LAST).
        "Rec order .doc->priority desc, .id asc limit 20 offset 140 { .id, r: .doc->priority }",
        "Rec order .doc->priority asc, .id desc limit 15 offset 10 { .id, r: .doc->priority }",
        // Constant sort key (must preserve scan order stability).
        "Rec order 1 asc limit 10 offset 5 { .id }",
        "Rec order \"const\" desc limit 10 offset 5 { .id }",
        // Computed late projections over every tier (Tier 1, Tier 2A, Tier 2B, Tier 3).
        "Rec order .ts desc limit 10 offset 5 { k: .id * 10, .ts }",
        "Rec order .score desc, .id desc limit 10 offset 5 { s: (.score ?? 0) + .id, u: upper(.tag) }",
        "Rec order .title asc limit 10 offset 5 { dup1: .id, dup2: .id, len: length(.title) }",
        "Rec order lower(.title) desc, .score asc limit 10 offset 5 { r: .doc->priority, .id }",
    ];

    for query in queries {
        assert_top_k_matches_generic(&mut engine, query);
    }
}

#[test]
fn late_projection_fetches_only_winning_limit_rows_even_with_deep_offset() {
    let (_dir, mut engine) = rich_fixture();

    for query in [
        "Rec order .ts desc limit 7 offset 50",
        "Rec order .score desc, .id desc limit 7 offset 50",
        "Rec order .title asc limit 7 offset 50",
        "Rec order (.score ?? 0) desc, .id asc limit 7 offset 50 { .id, v: .score + 1 }",
    ] {
        let (res, work) = capture_query_work(|| engine.execute_powql(query));
        assert_eq!(rows(res.expect(query)).1.len(), 7);
        assert_eq!(work.seq_rows, 180, "must scan table once: {query}");
        assert_eq!(
            work.heap_fetches, 7,
            "late projection must fetch ONLY the 7 winning rows, not offset+limit: {query} -> {work:?}"
        );
        assert_eq!(work.index_entries, 0);
        assert_top_k_matches_generic(&mut engine, query);
    }
}

#[test]
fn wide_rows_complete_inside_tight_memory_budget_where_generic_ooms() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut engine = Engine::new(dir.path()).expect("open");
    engine
        .execute_powql(
            "type Wide { required id: int, required score: int, required ts: datetime, required title: str, required body: str }",
        )
        .expect("schema");
    let n = 600i64;
    let body = "w".repeat(1_000);
    let tbl = engine.catalog_mut().get_table_mut("Wide").expect("table");
    for i in 0..n {
        tbl.insert(&vec![
            Value::Int(i),
            Value::Int((i * 37) % 100),
            Value::DateTime(1_700_000_000_000_000 + ((i * 7919) % n) * 1_000),
            Value::Str(format!("title_{:04}", (i * 53) % n)),
            Value::Str(body.clone()),
        ])
        .expect("insert");
    }
    engine.catalog_mut().checkpoint().expect("checkpoint");

    // 600 rows * ~1,150 bytes = ~690 KB full materialization.
    // A 128 KiB budget must reject full-table sort (generic), while bounded
    // top-K succeeds and matches the unbounded generic answer.
    let tight_budget = 128 * 1024;
    for query in [
        "Wide order .ts desc limit 10",
        "Wide order .score desc, .id desc limit 10",
        "Wide order .title asc limit 10",
        // A fault-free expression key runs the general tier. An arithmetic key
        // (`.score + .id`) declines to the generic sort, because the heap would
        // evaluate it on rows the generic comparator never evaluates.
        "Wide order lower(.title) desc, .id limit 10 offset 20",
    ] {
        // Unbounded generic reference answer.
        engine.set_query_memory_limit(64 * 1024 * 1024);
        engine.set_force_generic_path(true);
        let reference = rows(engine.execute_powql(query).expect("reference"));

        // Tight budget: generic must fail with MemoryLimitExceeded.
        engine.set_query_memory_limit(tight_budget);
        let generic_err = engine.execute_powql(query);
        assert!(
            matches!(generic_err, Err(QueryError::MemoryLimitExceeded { .. })),
            "generic `{query}` should exceed tight budget, got {generic_err:?}"
        );

        // Tight budget: fast top-K must succeed on both surfaces and match reference.
        engine.set_force_generic_path(false);
        let fast_mut = rows(engine.execute_powql(query).expect("fast mut in budget"));
        let fast_ro = rows(
            engine
                .execute_powql_readonly(query)
                .expect("fast ro in budget"),
        );
        assert_eq!(fast_mut, reference, "tight-budget mut mismatch `{query}`");
        assert_eq!(fast_ro, reference, "tight-budget ro mismatch `{query}`");
    }

    // Conversely, requesting a huge limit on a tiny budget must still fail cleanly.
    engine.set_query_memory_limit(4 * 1024);
    for query in [
        "Wide order .ts desc limit 500",
        "Wide order .score desc, .id desc limit 500",
        "Wide order .title asc limit 500",
        "Wide order lower(.title) desc, .id limit 500",
    ] {
        let err = engine.execute_powql(query);
        assert!(
            matches!(err, Err(QueryError::MemoryLimitExceeded { .. })),
            "large limit `{query}` must fail tiny budget, got {err:?}"
        );
    }
}

#[test]
fn overflow_table_multi_key_and_expression_top_k_match_generic() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut engine = Engine::new(dir.path()).expect("open");
    engine
        .execute_powql("type Big { id: int, score: int, title: str, blob: bytes }")
        .expect("schema");
    let large = vec![0xABu8; 70_000];
    let tbl = engine.catalog_mut().get_table_mut("Big").expect("table");
    for (id, score, title, blob) in [
        (1, Some(10), Some("charlie"), large.as_slice()),
        (2, Some(20), Some("alpha"), b"small".as_slice()),
        (3, Some(20), Some("bravo"), large.as_slice()),
        (4, None, Some("alpha"), b"tiny".as_slice()),
        (5, Some(10), None, large.as_slice()),
    ] {
        tbl.insert(&vec![
            Value::Int(id),
            score.map(Value::Int).unwrap_or(Value::Empty),
            title.map(|s| Value::Str(s.into())).unwrap_or(Value::Empty),
            Value::Bytes(blob.to_vec()),
        ])
        .expect("insert");
    }
    assert!(engine.catalog().table_has_overflow("Big"));

    for query in [
        "Big order .score desc, .id desc limit 3 { .id, .score }",
        "Big order .score desc, .id asc limit 3 offset 1 { .id, .blob }",
        "Big order .title asc, .id desc limit 4 { .id, .title }",
        "Big order (.score ?? 0) + .id desc limit 3 { .id }",
        "Big filter .blob != null order .score desc, .id asc limit 2 { .id }",
    ] {
        assert_top_k_matches_generic(&mut engine, query);
    }
}
