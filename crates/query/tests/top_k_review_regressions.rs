//! Regressions from the correctness review of the bounded ordered-read paths
//! (PR #293: generalized index paging and bounded top-K).
//!
//! Each finding test passed on main before the PR and failed on its first
//! head. F1 to F4 assert main's behaviour. F5 asserts the documented new
//! memory-budget accounting for projected top-N queries.

#![cfg(feature = "testing")]

use powdb_query::executor::{capture_query_work, Engine};
use powdb_query::result::{QueryError, QueryResult};
use powdb_storage::types::Value;

fn fresh() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(dir.path()).unwrap();
    (dir, engine)
}

fn ex(e: &mut Engine, q: &str) {
    e.execute_powql(q)
        .unwrap_or_else(|err| panic!("{q}: {err}"));
}

fn rows(result: QueryResult) -> (Vec<String>, Vec<Vec<Value>>) {
    match result {
        QueryResult::Rows { columns, rows } => (columns, rows),
        other => panic!("expected rows, got {other:?}"),
    }
}

fn ids(e: &mut Engine, q: &str) -> Vec<i64> {
    match e
        .execute_powql(q)
        .unwrap_or_else(|err| panic!("{q}: {err}"))
    {
        QueryResult::Rows { rows, .. } => rows
            .into_iter()
            .map(|r| match r[0] {
                Value::Int(i) => i,
                ref v => panic!("{v:?}"),
            })
            .collect(),
        other => panic!("{other:?}"),
    }
}

/// Run `query` on the fast and the forced-generic path, on both the mutable
/// and the read-only surface, and require one identical answer.
fn powql_parity(e: &mut Engine, query: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    e.set_force_generic_path(false);
    let fast_mut = rows(
        e.execute_powql(query)
            .unwrap_or_else(|err| panic!("{query}: {err}")),
    );
    let fast_ro = rows(
        e.execute_powql_readonly(query)
            .unwrap_or_else(|err| panic!("{query}: {err}")),
    );
    e.set_force_generic_path(true);
    let generic_mut = rows(
        e.execute_powql(query)
            .unwrap_or_else(|err| panic!("{query}: {err}")),
    );
    let generic_ro = rows(
        e.execute_powql_readonly(query)
            .unwrap_or_else(|err| panic!("{query}: {err}")),
    );
    e.set_force_generic_path(false);
    assert_eq!(fast_mut, generic_mut, "mutable mismatch for `{query}`");
    assert_eq!(fast_ro, generic_ro, "read-only mismatch for `{query}`");
    assert_eq!(fast_mut, fast_ro, "surface mismatch for `{query}`");
    fast_mut
}

/// Same as [`powql_parity`], through the SQL frontend.
fn sql_parity(e: &mut Engine, query: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    e.set_force_generic_path(false);
    let fast_mut = rows(
        e.execute_sql(query)
            .unwrap_or_else(|err| panic!("{query}: {err}")),
    );
    let fast_ro = rows(
        e.execute_sql_readonly(query)
            .unwrap_or_else(|err| panic!("{query}: {err}")),
    );
    e.set_force_generic_path(true);
    let generic_mut = rows(
        e.execute_sql(query)
            .unwrap_or_else(|err| panic!("{query}: {err}")),
    );
    let generic_ro = rows(
        e.execute_sql_readonly(query)
            .unwrap_or_else(|err| panic!("{query}: {err}")),
    );
    e.set_force_generic_path(false);
    assert_eq!(fast_mut, generic_mut, "mutable mismatch for `{query}`");
    assert_eq!(fast_ro, generic_ro, "read-only mismatch for `{query}`");
    assert_eq!(fast_mut, fast_ro, "surface mismatch for `{query}`");
    fast_mut
}

fn first_ints(result: &(Vec<String>, Vec<Vec<Value>>)) -> Vec<Option<i64>> {
    result
        .1
        .iter()
        .map(|row| match row[0] {
            Value::Int(i) => Some(i),
            Value::Empty => None,
            ref v => panic!("{v:?}"),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// F1 (crash): a huge literal limit sized an allocation up front.
// ---------------------------------------------------------------------------

#[test]
fn f1_huge_limit_does_not_crash() {
    let (_d, mut e) = fresh();
    ex(&mut e, "type K { required id: int, x: int }");
    for i in 0..5 {
        ex(
            &mut e,
            &format!("insert K {{ id := {i}, x := {} }}", 10 - i),
        );
    }
    assert_eq!(
        ids(&mut e, "K order .x limit 9223372036854775807 { .id }"),
        vec![4, 3, 2, 1, 0]
    );
}

/// The limits that crashed: `i64::MAX` overflowed `Vec`'s capacity, 1e17
/// asked for 800 PB and aborted, and 99999999999 asked for 800 GB (an abort
/// on Linux with default overcommit).
const HUGE_LIMITS: [&str; 3] = ["9223372036854775807", "100000000000000000", "99999999999"];

/// One nullable column per single-key top-K tier: int, float and datetime use
/// the fixed 8-byte tier, str the inline string tier. Every column holds a
/// NULL so the NULL tail is collected too.
fn huge_limit_fixture(indexed: bool) -> (tempfile::TempDir, Engine) {
    let (d, mut e) = fresh();
    ex(
        &mut e,
        "type K { required id: int, x: int, f: float, ts: datetime, s: str }",
    );
    if indexed {
        // Non-unique indexes on nullable columns: the index page declines when
        // `offset + limit` exceeds the index entry count, so these reach top-K.
        for col in ["x", "f", "ts", "s"] {
            ex(&mut e, &format!("alter K add index .{col}"));
        }
    }
    let data: [(i64, &str, &str, &str, &str); 6] = [
        (0, "10", "1.5", "300", "\"delta\""),
        (1, "9", "-2.25", "100", "\"alpha\""),
        (2, "null", "null", "null", "null"),
        (3, "7", "8.0", "200", "\"charlie\""),
        (4, "6", "0.0", "50", "\"bravo\""),
        (5, "9", "-2.25", "100", "\"alpha\""),
    ];
    for (id, x, f, ts, s) in data {
        ex(
            &mut e,
            &format!("insert K {{ id := {id}, x := {x}, f := {f}, ts := {ts}, s := {s} }}"),
        );
    }
    (d, e)
}

fn assert_huge_limits_match_generic(indexed: bool) {
    let (_d, mut e) = huge_limit_fixture(indexed);
    let expected: [(&str, &str, Vec<Option<i64>>); 8] = [
        (
            "x",
            "",
            vec![Some(4), Some(3), Some(1), Some(5), Some(0), Some(2)],
        ),
        (
            "x",
            "desc",
            vec![Some(0), Some(1), Some(5), Some(3), Some(4), Some(2)],
        ),
        (
            "f",
            "",
            vec![Some(1), Some(5), Some(4), Some(0), Some(3), Some(2)],
        ),
        (
            "f",
            "desc",
            vec![Some(3), Some(0), Some(4), Some(1), Some(5), Some(2)],
        ),
        (
            "ts",
            "",
            vec![Some(4), Some(1), Some(5), Some(3), Some(0), Some(2)],
        ),
        (
            "ts",
            "desc",
            vec![Some(0), Some(3), Some(1), Some(5), Some(4), Some(2)],
        ),
        (
            "s",
            "",
            vec![Some(1), Some(5), Some(4), Some(3), Some(0), Some(2)],
        ),
        (
            "s",
            "desc",
            vec![Some(0), Some(3), Some(4), Some(1), Some(5), Some(2)],
        ),
    ];
    for limit in HUGE_LIMITS {
        for (col, dir, want) in &expected {
            // Projected, bare, and with an offset that keeps `offset + limit`
            // in range.
            let projected = format!("K order .{col} {dir} limit {limit} {{ .id }}");
            assert_eq!(
                first_ints(&powql_parity(&mut e, &projected)),
                *want,
                "{projected}"
            );
            let bare = format!("K order .{col} {dir} limit {limit}");
            assert_eq!(first_ints(&powql_parity(&mut e, &bare)), *want, "{bare}");
            if limit != HUGE_LIMITS[0] {
                let offset = format!("K order .{col} {dir} limit {limit} offset 2 {{ .id }}");
                assert_eq!(
                    first_ints(&powql_parity(&mut e, &offset)),
                    want[2..].to_vec(),
                    "{offset}"
                );
            }
            // A predicate takes the compiled-predicate variant of each tier.
            let filtered = format!("K filter .id >= 1 order .{col} {dir} limit {limit} {{ .id }}");
            let want_filtered: Vec<Option<i64>> =
                want.iter().copied().filter(|id| *id != Some(0)).collect();
            assert_eq!(
                first_ints(&powql_parity(&mut e, &filtered)),
                want_filtered,
                "{filtered}"
            );
        }
        // Multi-key and expression keys use the tiers that size from a capped
        // pre-allocation; keep them covered at the same limits.
        for query in [
            format!("K order .x desc, .id asc limit {limit} {{ .id }}"),
            format!("K order .x, .f, .id desc limit {limit} {{ .id }}"),
            format!("K order .s, .id desc limit {limit} {{ .id }}"),
            format!("K order lower(.s) desc limit {limit} {{ .id }}"),
        ] {
            assert_eq!(powql_parity(&mut e, &query).1.len(), 6, "{query}");
        }
    }
    // `offset + limit` overflowing usize declines to the generic path.
    let overflow = "K order .x limit 9223372036854775807 offset 9223372036854775807 { .id }";
    assert!(powql_parity(&mut e, overflow).1.is_empty());
}

#[test]
fn f1_huge_limits_on_unindexed_columns_match_generic() {
    assert_huge_limits_match_generic(false);
}

#[test]
fn f1_huge_limits_on_indexed_nullable_columns_match_generic() {
    assert_huge_limits_match_generic(true);
}

#[test]
fn f1_huge_limit_through_the_sql_frontend() {
    let (_d, mut e) = huge_limit_fixture(false);
    for limit in HUGE_LIMITS {
        for (col, dir, want) in [
            (
                "x",
                "DESC",
                vec![Some(0), Some(1), Some(5), Some(3), Some(4), Some(2)],
            ),
            (
                "x",
                "ASC",
                vec![Some(4), Some(3), Some(1), Some(5), Some(0), Some(2)],
            ),
            (
                "s",
                "DESC",
                vec![Some(0), Some(3), Some(4), Some(1), Some(5), Some(2)],
            ),
            (
                "ts",
                "ASC",
                vec![Some(4), Some(1), Some(5), Some(3), Some(0), Some(2)],
            ),
            (
                "f",
                "DESC",
                vec![Some(3), Some(0), Some(4), Some(1), Some(5), Some(2)],
            ),
        ] {
            let query = format!("SELECT id FROM K ORDER BY {col} {dir} LIMIT {limit}");
            assert_eq!(first_ints(&sql_parity(&mut e, &query)), want, "{query}");
            let star = format!("SELECT * FROM K ORDER BY {col} {dir} LIMIT {limit}");
            assert_eq!(first_ints(&sql_parity(&mut e, &star)), want, "{star}");
        }
    }
}

// ---------------------------------------------------------------------------
// F2 (wrong answer): a non-unique datetime index mixes Int- and
// DateTime-tagged keys and keeps stale entries after update and delete.
// ---------------------------------------------------------------------------

#[test]
fn f2a_datetime_index_order() {
    let (_d, mut e) = fresh();
    ex(&mut e, "type E { required id: int, required ts: datetime }");
    ex(&mut e, "insert E { id := 1, ts := 300 }");
    ex(&mut e, "insert E { id := 2, ts := 100 }");
    ex(&mut e, "alter E add index .ts");
    ex(&mut e, "insert E { id := 3, ts := 200 }");
    ex(&mut e, "insert E { id := 4, ts := 50 }");
    assert_eq!(ids(&mut e, "E order .ts limit 4 { .id }"), vec![4, 2, 3, 1]);
    assert_eq!(
        ids(&mut e, "E order .ts desc limit 4 { .id }"),
        vec![1, 3, 2, 4]
    );
}

#[test]
fn f2b_datetime_index_duplicate_row_after_update() {
    let (_d, mut e) = fresh();
    ex(&mut e, "type E { required id: int, required ts: datetime }");
    ex(&mut e, "alter E add index .ts");
    ex(&mut e, "insert E { id := 1, ts := 100 }");
    ex(&mut e, "insert E { id := 2, ts := 200 }");
    ex(&mut e, "E filter .id = 2 update { ts := 300 }");
    assert_eq!(ids(&mut e, "E order .ts limit 10 { .id }"), vec![1, 2]);
}

#[test]
fn f2b_datetime_index_order_after_now_update() {
    let (_d, mut e) = fresh();
    ex(&mut e, "type E { required id: int, required ts: datetime }");
    ex(&mut e, "alter E add index .ts");
    ex(&mut e, "insert E { id := 1, ts := 9000000000000000 }");
    ex(&mut e, "insert E { id := 2, ts := 5 }");
    ex(&mut e, "E filter .id = 2 update { ts := now() }");
    assert_eq!(ids(&mut e, "E order .ts desc limit 2 { .id }"), vec![1, 2]);
}

#[test]
fn f2c_datetime_index_offset_after_delete() {
    let (_d, mut e) = fresh();
    ex(&mut e, "type E { required id: int, required ts: datetime }");
    ex(&mut e, "alter E add index .ts");
    ex(&mut e, "insert E { id := 1, ts := 100 }");
    ex(&mut e, "insert E { id := 2, ts := 200 }");
    ex(&mut e, "insert E { id := 3, ts := 300 }");
    ex(&mut e, "E filter .id = 1 delete");
    assert_eq!(ids(&mut e, "E order .ts limit 1 offset 1 { .id }"), vec![3]);
}

#[test]
fn f2_both_datetime_indexes_walk_after_updates_and_deletes() {
    let (_d, mut e) = fresh();
    ex(&mut e, "type E { required id: int, required ts: datetime }");
    ex(&mut e, "alter E add index .ts");
    ex(
        &mut e,
        "type U { required id: int, required unique ts: datetime }",
    );
    for (id, ts) in [(1, 300), (2, 100), (3, 200), (4, 50), (5, 400)] {
        ex(&mut e, &format!("insert E {{ id := {id}, ts := {ts} }}"));
        ex(&mut e, &format!("insert U {{ id := {id}, ts := {ts} }}"));
    }
    // Literal updates and a delete: the unique index replaces its raw keys,
    // so it stays exact.
    ex(&mut e, "U filter .id = 3 update { ts := 450 }");
    ex(&mut e, "U filter .id = 4 delete");
    ex(&mut e, "E filter .id = 3 update { ts := 450 }");
    ex(&mut e, "E filter .id = 4 delete");

    for query in [
        "E order .ts limit 3 { .id, .ts }",
        "E order .ts desc limit 2 offset 1 { .id, .ts }",
        "U order .ts limit 3 { .id, .ts }",
        "U order .ts desc limit 2 offset 1 { .id, .ts }",
    ] {
        powql_parity(&mut e, query);
    }
    assert_eq!(
        ids(&mut e, "U order .ts desc limit 10 { .id }"),
        vec![3, 5, 1, 2]
    );
    assert_eq!(
        ids(&mut e, "E order .ts desc limit 10 { .id }"),
        vec![3, 5, 1, 2]
    );

    let (res, work) = capture_query_work(|| e.execute_powql("E order .ts desc limit 2 { .id }"));
    assert_eq!(first_ints(&rows(res.unwrap())), vec![Some(3), Some(5)]);
    assert_eq!(work.seq_rows, 0);
    assert_eq!(work.index_entries, 3);
    assert_eq!(work.heap_fetches, 2);
    let (res, work) = capture_query_work(|| e.execute_powql("U order .ts desc limit 2 { .id }"));
    assert_eq!(first_ints(&rows(res.unwrap())), vec![Some(3), Some(5)]);
    assert_eq!(work.seq_rows, 0, "unique datetime index walk: {work:?}");
    assert!(
        work.index_entries > 0,
        "unique datetime index walk: {work:?}"
    );
}

// ---------------------------------------------------------------------------
// F3 and F4 (error contract): which rows an expression is evaluated on
// decides whether an arithmetic fault fails the statement.
// ---------------------------------------------------------------------------

fn fault_table(rows: &[(i64, i64, i64)]) -> (tempfile::TempDir, Engine) {
    let (d, mut e) = fresh();
    ex(
        &mut e,
        "type F { required a: int, required b: int, required c: int }",
    );
    for (a, b, c) in rows {
        ex(
            &mut e,
            &format!("insert F {{ a := {a}, b := {b}, c := {c} }}"),
        );
    }
    (d, e)
}

/// Run `query` on every surface and path and require the same outcome: the
/// same rows, or an error on all four.
fn outcome_parity(e: &mut Engine, query: &str) -> Result<Vec<Vec<Value>>, String> {
    let mut outcomes = Vec::new();
    for forced in [false, true] {
        e.set_force_generic_path(forced);
        outcomes.push(
            e.execute_powql(query)
                .map(|r| rows(r).1)
                .map_err(|err| err.to_string()),
        );
        outcomes.push(
            e.execute_powql_readonly(query)
                .map(|r| rows(r).1)
                .map_err(|err| err.to_string()),
        );
    }
    e.set_force_generic_path(false);
    for other in &outcomes[1..] {
        assert_eq!(&outcomes[0], other, "outcome mismatch for `{query}`");
    }
    outcomes.swap_remove(0)
}

#[test]
fn f3a_secondary_key_fault_not_raised_by_main() {
    let (_d, mut e) = fault_table(&[(1, 1, 0), (2, 1, 1)]);
    assert_eq!(
        ids(&mut e, "F order .a, .b / .c limit 2 { .a }"),
        vec![1, 2]
    );
    outcome_parity(&mut e, "F order .a, .b / .c limit 2 { .a }").unwrap();
}

#[test]
fn f3b_single_row_expression_key_fault_not_raised_by_main() {
    let (_d, mut e) = fault_table(&[(1, 1, 0), (2, 1, 1)]);
    assert_eq!(
        ids(&mut e, "F filter .a = 1 order .b / .c limit 1 { .a }"),
        vec![1]
    );
    outcome_parity(&mut e, "F filter .a = 1 order .b / .c limit 1 { .a }").unwrap();
}

#[test]
fn f4a_secondary_key_fault_raised_by_main() {
    let (_d, mut e) = fault_table(&[(1, 1, 1), (2, 1, 0), (2, 1, 1)]);
    assert!(e
        .execute_powql("F order .a, .b / .c limit 1 { .a }")
        .is_err());
    let err = outcome_parity(&mut e, "F order .a, .b / .c limit 1 { .a }").unwrap_err();
    assert!(err.contains("divide by zero"), "{err}");
}

#[test]
fn predicate_and_projection_faults_match_the_generic_path() {
    // Top-K evaluates its filter on every row, like the generic `Filter`, and
    // a computed projection only on the rows it returns, like the generic
    // `Project` above `Limit`. Both already agree; keep them pinned.
    let (_d, mut e) = fault_table(&[(1, 1, 1), (2, 1, 0), (3, 1, 1)]);
    for query in [
        "F filter .b / .c > 0 order .a limit 1 { .a }",
        "F filter .b / .c > 0 order .a desc, .b limit 1",
        "F filter .b / .c > 0 or .a = 2 order .a limit 1 { .a }",
    ] {
        let err = outcome_parity(&mut e, query).unwrap_err();
        assert!(err.contains("divide by zero"), "{query}: {err}");
    }
    // The faulting row is never projected: no error, here or on the generic path.
    assert_eq!(
        outcome_parity(&mut e, "F order .a desc limit 1 { v: .b / .c }").unwrap(),
        vec![vec![Value::Int(1)]]
    );
    // The faulting row is projected: an error everywhere.
    assert!(outcome_parity(&mut e, "F order .a limit 2 offset 1 { v: .b / .c }").is_err());
}

#[test]
fn f4b_residual_fault_raised_by_main() {
    let (_d, mut e) = fresh();
    ex(
        &mut e,
        "type G { required unique k: int, required a: int, required b: int }",
    );
    for k in 1..=10 {
        let b = if k == 10 { 0 } else { 1 };
        ex(
            &mut e,
            &format!("insert G {{ k := {k}, a := 5, b := {b} }}"),
        );
    }
    assert!(e
        .execute_powql("G filter .k > 0 and .a / .b > 0 order .k limit 1 { .k }")
        .is_err());
    for query in [
        "G filter .k > 0 and .a / .b > 0 order .k limit 1 { .k }",
        "G filter .k > 0 and .a / .b > 0 order .k desc limit 1 offset 1 { .k }",
    ] {
        let err = outcome_parity(&mut e, query).unwrap_err();
        assert!(err.contains("divide by zero"), "{query}: {err}");
    }
    // A residual that cannot fault on these rows answers the same everywhere.
    assert_eq!(
        outcome_parity(&mut e, "G filter .k > 0 and .a * .b > 0 order .k limit 1").unwrap(),
        vec![vec![Value::Int(1), Value::Int(5), Value::Int(1)]]
    );
}

#[test]
fn fault_free_keys_and_residuals_keep_the_fast_paths() {
    let (_d, mut e) = fresh();
    ex(
        &mut e,
        "type W { required unique id: int, required score: int, required title: str, \
         required body: str }",
    );
    let body = "w".repeat(1_000);
    for i in 0..600i64 {
        e.catalog_mut()
            .get_table_mut("W")
            .unwrap()
            .insert(&vec![
                Value::Int(i),
                Value::Int((i * 37) % 100),
                Value::Str(format!("title_{:04}", (i * 53) % 600)),
                Value::Str(body.clone()),
            ])
            .unwrap();
    }
    // About 690 KB of rows: a 128 KiB budget refuses the generic full sort,
    // so a query that completes under it ran a bounded path.
    let tight = 128 * 1024;
    let bounded = [
        // Plain multi-key ORDER BY, the shape of the lane's `a.multi_key`.
        "W order .score desc, .id desc limit 10",
        "W order .score, .id desc limit 10 offset 20 { .id, .score }",
        // Fault-free expression keys and a literal LIKE stay on top-K.
        "W order lower(.title) desc limit 10 { .id }",
        "W filter .title like \"title_%\" order .score desc, .id limit 5 { .id }",
        // A fault-free residual stays on the index walk.
        "W filter .id >= 100 and .score >= 0 order .id limit 3 { .id }",
    ];
    for query in bounded {
        e.set_query_memory_limit(64 * 1024 * 1024);
        let (_, reference) = powql_parity(&mut e, query);
        e.set_query_memory_limit(tight);
        e.set_force_generic_path(true);
        assert!(
            matches!(
                e.execute_powql(query),
                Err(QueryError::MemoryLimitExceeded { .. })
            ),
            "generic `{query}` should exceed the tight budget"
        );
        e.set_force_generic_path(false);
        assert_eq!(
            rows(
                e.execute_powql(query)
                    .unwrap_or_else(|err| panic!("{query}: {err}"))
            )
            .1,
            reference,
            "{query}"
        );
    }
    // An arithmetic key now takes the generic path, so it needs the full sort's
    // memory again.
    e.set_query_memory_limit(tight);
    assert!(matches!(
        e.execute_powql("W order .score + .id desc limit 10"),
        Err(QueryError::MemoryLimitExceeded { .. })
    ));
}

// ---------------------------------------------------------------------------
// F5 (memory budget): projected top-N now charges its output rows.
// ---------------------------------------------------------------------------

#[test]
fn f5_projected_top_n_charges_output_rows_to_the_budget() {
    let (_d, mut e) = fresh();
    ex(&mut e, "type M { required id: int, payload: str }");
    let pad = "x".repeat(900);
    for i in 0..1000 {
        e.catalog_mut()
            .get_table_mut("M")
            .unwrap()
            .insert(&vec![
                Value::Int((i * 7919) % 1000),
                Value::Str(pad.clone()),
            ])
            .unwrap();
    }
    e.set_query_memory_limit(64 * 1024);
    // 200 output rows of about 900 bytes do not fit in 64 KiB. The fast path
    // main removed served this unaccounted; it is now refused.
    for query in [
        "M order .id limit 200 { .id, .payload }",
        "M order .id desc limit 200 { .id, .payload }",
    ] {
        for result in [e.execute_powql(query), e.execute_powql_readonly(query)] {
            assert!(
                matches!(result, Err(QueryError::MemoryLimitExceeded { .. })),
                "`{query}` should exceed the budget, got {result:?}"
            );
        }
    }
    // 40 rows fit and are still served by the bounded path.
    let (_, page) = rows(
        e.execute_powql("M order .id limit 40 { .id, .payload }")
            .unwrap(),
    );
    assert_eq!(page.len(), 40);
    assert_eq!(page[0][0], Value::Int(0));
    assert_eq!(page[39][0], Value::Int(39));
    // With room for the output, the 200-row page is served.
    e.set_query_memory_limit(1024 * 1024);
    let (_, page) = rows(
        e.execute_powql("M order .id desc limit 200 { .id, .payload }")
            .unwrap(),
    );
    assert_eq!(page.len(), 200);
    assert_eq!(page[0][0], Value::Int(999));
}
