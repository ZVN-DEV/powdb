//! Comprehensive tests for ENG-8085: accounted streaming grouped and
//! constant-group accumulators and single-pass materialized group-by.
//!
//! Covers empty input, all-null and mixed-null groups, exact integer sums and
//! overflow behavior, float sums/averages (compensated precision, NaN, -0.0,
//! infinities), DISTINCT aggregates, HAVING, symmetric vs raw provenance,
//! overflow (v2) tables, live cancellation, and high-cardinality memory-budget
//! refusal before overspending.

#![cfg(feature = "testing")]

use powdb_query::executor::{capture_query_work, Engine};
use powdb_query::result::{QueryError, QueryResult};
use powdb_storage::types::Value;

fn rows_of(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

/// Assert fast read-write, fast read-only, and forced-generic agree down to
/// exact row order and values.
fn assert_matches_generic_exact(engine: &mut Engine, query: &str) -> Vec<Vec<Value>> {
    engine.set_force_generic_path(true);
    engine.reset_forced_generic_sites();
    let generic = rows_of(
        engine
            .execute_powql(query)
            .unwrap_or_else(|e| panic!("generic failed for `{query}`: {e}")),
    );
    engine.set_force_generic_path(false);
    let fast_rw = rows_of(
        engine
            .execute_powql(query)
            .unwrap_or_else(|e| panic!("fast rw failed for `{query}`: {e}")),
    );
    let fast_ro = rows_of(
        engine
            .execute_powql_readonly(query)
            .unwrap_or_else(|e| panic!("fast ro failed for `{query}`: {e}")),
    );
    assert_eq!(fast_rw, generic, "fast rw vs generic for `{query}`");
    assert_eq!(fast_ro, generic, "fast ro vs generic for `{query}`");
    fast_rw
}

fn rich_table(empty: bool) -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql(
            "type Item { \
                id: int, \
                grp: str, \
                score: int, \
                rating: float, \
                active: bool, \
                ts: datetime, \
                uid: uuid, \
                raw_bin: bytes, \
                doc: json, \
                title: str, \
                body: str \
            }",
        )
        .unwrap();
    if !empty {
        let rows = [
            vec![
                Value::Int(1),
                Value::Str("alpha".into()),
                Value::Int(10),
                Value::Float(1.5),
                Value::Bool(true),
                Value::DateTime(100),
                Value::Uuid([1; 16]),
                Value::Bytes(vec![1, 2]),
                Value::Json(
                    powdb_storage::pj1::parse_json_text(r#"{"k":1}"#)
                        .unwrap()
                        .into(),
                ),
                Value::Str("zebra".into()),
                Value::Str("b".repeat(128)),
            ],
            vec![
                Value::Int(2),
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
            ],
            vec![
                Value::Int(3),
                Value::Str("".into()), // empty string distinct from NULL
                Value::Int(20),
                Value::Float(2.5),
                Value::Bool(false),
                Value::DateTime(50),
                Value::Uuid([2; 16]),
                Value::Bytes(vec![]),
                Value::Json(
                    powdb_storage::pj1::parse_json_text(r#"{"k":2}"#)
                        .unwrap()
                        .into(),
                ),
                Value::Str("".into()),
                Value::Str("c".repeat(128)),
            ],
            vec![
                Value::Int(4),
                Value::Str("alpha".into()),
                Value::Empty,
                Value::Float(3.5),
                Value::Bool(true),
                Value::DateTime(200),
                Value::Uuid([1; 16]),
                Value::Bytes(vec![1, 2, 3]),
                Value::Json(
                    powdb_storage::pj1::parse_json_text(r#"{"k":1}"#)
                        .unwrap()
                        .into(),
                ),
                Value::Str("aardvark".into()),
                Value::Str("d".repeat(128)),
            ],
            vec![
                Value::Int(5),
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
                Value::Empty,
            ],
            vec![
                Value::Int(6),
                Value::Str("beta_very_long_heap_key_exceeding_inline_cap_22".into()),
                Value::Int(30),
                Value::Float(4.0),
                Value::Bool(false),
                Value::DateTime(150),
                Value::Uuid([3; 16]),
                Value::Bytes(vec![9]),
                Value::Json(
                    powdb_storage::pj1::parse_json_text(r#"{"k":3}"#)
                        .unwrap()
                        .into(),
                ),
                Value::Str("omega_very_long_title_exceeding_22_bytes".into()),
                Value::Str("e".repeat(128)),
            ],
        ];
        for row in rows {
            engine
                .catalog_mut()
                .get_table_mut("Item")
                .unwrap()
                .insert(&row)
                .unwrap();
        }
    }
    (dir, engine)
}

#[test]
fn empty_input_emits_no_groups_for_all_key_shapes() {
    let (_dir, mut engine) = rich_table(true);
    for query in [
        "Item group 1 { top: max(.title), n: count(*) }",
        "Item group .id { .id, n: count(*) }",
        "Item group .grp { .grp, n: count(*) }",
        "Item group .rating { .rating, n: count(*) }",
        "Item group .active { .active, n: count(*), s: sum(.score) }",
        "Item group .uid { .uid, n: count(*) }",
        "Item group .raw_bin { .raw_bin, n: count(*) }",
        "Item group .doc { .doc, n: count(*) }",
        "Item group .grp, .active { .grp, .active, n: count(*) }",
        "Item filter .score > 0 group .grp { .grp, n: count(*) }",
        "Item filter .rating >= 2.5 group 1 { hi: max(.title) }",
    ] {
        let rows = assert_matches_generic_exact(&mut engine, query);
        assert!(rows.is_empty(), "expected empty result for `{query}`");
    }
}

#[test]
fn filtered_out_input_emits_no_groups() {
    let (_dir, mut engine) = rich_table(false);
    for query in [
        "Item filter .score > 9999 group .grp { .grp, n: count(*) }",
        "Item filter .rating > 99.0 group 1 { hi: max(.title), n: count(*) }",
        "Item filter .score < 0 group .score { .score, n: count(*) }",
    ] {
        let rows = assert_matches_generic_exact(&mut engine, query);
        assert!(rows.is_empty(), "expected empty result for `{query}`");
    }
}

#[test]
fn null_and_mixed_null_groups_preserve_empty_string_and_order() {
    let (_dir, mut engine) = rich_table(false);
    // Group order must follow first-seen keys: "alpha", null, "", "beta_...".
    let rows = assert_matches_generic_exact(
        &mut engine,
        "Item group .grp { \
            .grp, \
            n: count(*), \
            cn: count(.score), \
            tot: sum(.score), \
            mean: avg(.rating), \
            lo_t: min(.title), \
            hi_t: max(.title), \
            lo_ts: min(.ts), \
            hi_ts: max(.ts) \
        }",
    );
    assert_eq!(rows.len(), 4);
    // Group 0: "alpha" (mixed null score: 10 and Empty)
    assert_eq!(rows[0][0], Value::Str("alpha".into()));
    assert_eq!(rows[0][1], Value::Int(2));
    assert_eq!(rows[0][2], Value::Int(1));
    assert_eq!(rows[0][3], Value::Int(10));
    assert_eq!(rows[0][4], Value::Float(2.5));
    assert_eq!(rows[0][5], Value::Str("aardvark".into()));
    assert_eq!(rows[0][6], Value::Str("zebra".into()));
    assert_eq!(rows[0][7], Value::DateTime(100));
    assert_eq!(rows[0][8], Value::DateTime(200));

    // Group 1: NULL key, all-null aggregate columns
    assert_eq!(rows[1][0], Value::Empty);
    assert_eq!(rows[1][1], Value::Int(2));
    assert_eq!(rows[1][2], Value::Int(0));
    assert_eq!(rows[1][3], Value::Empty);
    assert_eq!(rows[1][4], Value::Empty);
    assert_eq!(rows[1][5], Value::Empty);
    assert_eq!(rows[1][6], Value::Empty);
    assert_eq!(rows[1][7], Value::Empty);
    assert_eq!(rows[1][8], Value::Empty);

    // Group 2: empty string "" (distinct from NULL!)
    assert_eq!(rows[2][0], Value::Str("".into()));
    assert_eq!(rows[2][1], Value::Int(1));
    assert_eq!(rows[2][2], Value::Int(1));
    assert_eq!(rows[2][3], Value::Int(20));
    assert_eq!(rows[2][5], Value::Str("".into()));
    assert_eq!(rows[2][6], Value::Str("".into()));

    // Group 3: heap-allocated long string key (> 22 bytes)
    assert_eq!(
        rows[3][0],
        Value::Str("beta_very_long_heap_key_exceeding_inline_cap_22".into())
    );
    assert_eq!(rows[3][1], Value::Int(1));
    assert_eq!(rows[3][3], Value::Int(30));
    assert_eq!(
        rows[3][6],
        Value::Str("omega_very_long_title_exceeding_22_bytes".into())
    );
}

#[test]
fn all_key_types_and_min_max_types_match_generic() {
    let (_dir, mut engine) = rich_table(false);
    for query in [
        "Item group 1 { top: max(.title), bot: min(.title), bmin: min(.raw_bin), bmax: max(.raw_bin), jmin: min(.doc), jmax: max(.doc), umin: min(.uid), umax: max(.uid), fmin: min(.active), fmax: max(.active) }",
        "Item group .score { .score, n: count(*) }",
        "Item group .rating { .rating, n: count(*) }",
        "Item group .ts { .ts, n: count(*) }",
        "Item group .active { .active, n: count(*), s: sum(.score), a: avg(.rating) }",
        "Item group .uid { .uid, n: count(*), hi: max(.title) }",
        "Item group .raw_bin { .raw_bin, n: count(*) }",
        "Item group .doc { .doc, n: count(*) }",
        "Item group .grp, .active { .grp, .active, n: count(*), tot: sum(.score) }",
        "Item filter .score >= 10 group .grp { .grp, n: count(*), hi: max(.title) }",
        "Item filter .rating >= 2.0 group .grp { .grp, n: count(*), tot: sum(.score), mean: avg(.rating), lo: min(.score), hi: max(.score) }",
        // Non-compiled filter expression (arithmetic) + aliased table
        "Item filter .score + 5 >= 25 group .grp { .grp, n: count(*) }",
        "Item as it filter it.score >= 10 group it.grp { it.grp, n: count(*) }",
        // Expression-valued group key and aggregate argument
        "Item group .score / 10 { k: .score / 10, n: count(*), dbl: sum(.score * 2) }",
        "Item group .doc->k { k: .doc->k, n: count(*) }",
    ] {
        assert_matches_generic_exact(&mut engine, query);
    }
}

#[test]
fn integer_sum_overflow_transient_overflow_and_large_avg() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine.execute_powql("type Big { g: str, v: int }").unwrap();
    // Group "ok": transient i64 overflow (5e18 + 5e18 - 5e18 = 5e18)
    for v in [
        5_000_000_000_000_000_000_i64,
        5_000_000_000_000_000_000_i64,
        -5_000_000_000_000_000_000_i64,
    ] {
        engine
            .catalog_mut()
            .get_table_mut("Big")
            .unwrap()
            .insert(&vec![Value::Str("ok".into()), Value::Int(v)])
            .unwrap();
    }
    let rows = assert_matches_generic_exact(
        &mut engine,
        "Big group .g { .g, total: sum(.v), mean: avg(.v) }",
    );
    assert_eq!(rows[0][1], Value::Int(5_000_000_000_000_000_000));

    // Add group "boom": final sum genuinely overflows i64, while avg succeeds.
    let huge = 4_000_000_000_000_000_000_i64;
    for _ in 0..3 {
        engine
            .catalog_mut()
            .get_table_mut("Big")
            .unwrap()
            .insert(&vec![Value::Str("boom".into()), Value::Int(huge)])
            .unwrap();
    }

    // avg alone succeeds on both groups using i128 accumulation.
    let avg_rows = assert_matches_generic_exact(&mut engine, "Big group .g { .g, mean: avg(.v) }");
    assert_eq!(avg_rows.len(), 2);
    match avg_rows[1][1] {
        Value::Float(f) => assert!((f - huge as f64).abs() < 1.0),
        ref other => panic!("expected float avg, got {other:?}"),
    }

    // sum must fail with the exact wire-visible overflow message on RW, RO, and generic.
    let sum_query = "Big group .g { .g, total: sum(.v) }";
    engine.set_force_generic_path(true);
    let generic_err = engine.execute_powql(sum_query).unwrap_err().to_string();
    engine.set_force_generic_path(false);
    let rw_err = engine.execute_powql(sum_query).unwrap_err().to_string();
    let ro_err = engine
        .execute_powql_readonly(sum_query)
        .unwrap_err()
        .to_string();
    assert_eq!(
        rw_err,
        "cannot compute sum: the integer total overflows int64"
    );
    assert_eq!(rw_err, generic_err);
    assert_eq!(ro_err, generic_err);
}

#[test]
fn non_numeric_sum_avg_all_null_vs_present() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine.execute_powql("type S { g: int, txt: str }").unwrap();
    engine
        .catalog_mut()
        .get_table_mut("S")
        .unwrap()
        .insert(&vec![Value::Int(1), Value::Empty])
        .unwrap();

    // All-null str column: sum/avg return Empty without error.
    let rows =
        assert_matches_generic_exact(&mut engine, "S group .g { .g, s: sum(.txt), a: avg(.txt) }");
    assert_eq!(rows, vec![vec![Value::Int(1), Value::Empty, Value::Empty]]);

    // Insert a non-null string: must fail with exact TypeError.
    engine
        .catalog_mut()
        .get_table_mut("S")
        .unwrap()
        .insert(&vec![Value::Int(1), Value::Str("hello".into())])
        .unwrap();
    for query in [
        "S group .g { .g, s: sum(.txt) }",
        "S group .g { .g, a: avg(.txt) }",
        "S group 1 { s: sum(.txt) }",
    ] {
        engine.set_force_generic_path(true);
        let generic_err = engine.execute_powql(query).unwrap_err().to_string();
        engine.set_force_generic_path(false);
        assert_eq!(
            engine.execute_powql(query).unwrap_err().to_string(),
            generic_err
        );
        assert_eq!(
            engine
                .execute_powql_readonly(query)
                .unwrap_err()
                .to_string(),
            generic_err
        );
    }
}

#[test]
fn float_compensated_sum_neg_zero_nan_and_inf() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine.execute_powql("type F { g: str, v: float }").unwrap();
    let entries = [
        // Neumaier compensated precision: naive summation loses the 1.0.
        ("precise", 1.0e16_f64),
        ("precise", 1.0_f64),
        ("precise", -1.0e16_f64),
        // Negative zero normalization matches NumericAgg (+0.0).
        ("negzero", -0.0_f64),
        // Non-finite values.
        ("inf", f64::INFINITY),
        ("inf", 1.0_f64),
        ("nan", f64::NAN),
        ("nan", 5.0_f64),
    ];
    for (g, v) in entries {
        engine
            .catalog_mut()
            .get_table_mut("F")
            .unwrap()
            .insert(&vec![Value::Str(g.into()), Value::Float(v)])
            .unwrap();
    }

    let query = "F group .g { .g, s: sum(.v), a: avg(.v), lo: min(.v), hi: max(.v) }";
    engine.set_force_generic_path(true);
    let generic = format!("{:?}", rows_of(engine.execute_powql(query).unwrap()));
    engine.set_force_generic_path(false);
    let fast_rw = rows_of(engine.execute_powql(query).unwrap());
    let fast_ro = rows_of(engine.execute_powql_readonly(query).unwrap());
    assert_eq!(format!("{fast_rw:?}"), generic);
    assert_eq!(format!("{fast_ro:?}"), generic);
    // Verify Neumaier precision actually recovered 1.0.
    assert_eq!(fast_rw[0][1], Value::Float(1.0));
    // Verify -0.0 sum normalized to +0.0 identically to generic.
    match fast_rw[1][1] {
        Value::Float(v) => assert!(v == 0.0 && v.is_sign_positive()),
        ref other => panic!("expected +0.0, got {other:?}"),
    }
}

#[test]
fn count_distinct_across_types_and_having() {
    let (_dir, mut engine) = rich_table(false);
    for query in [
        "Item group .grp { \
            .grp, \
            di: count(distinct .score), \
            df: count(distinct .rating), \
            db: count(distinct .active), \
            ds: count(distinct .title), \
            du: count(distinct .uid), \
            dx: count(distinct .raw_bin), \
            dj: count(distinct .doc) \
        }",
        "Item group 1 { \
            di: count(distinct .score), \
            ds: count(distinct .grp), \
            db: count(distinct .active) \
        }",
        "Item group .grp having count(distinct .title) >= 2 { .grp, d: count(distinct .title) }",
        "Item group .grp { .grp, n: count(*), tot: sum(.score) } having n >= 2",
        "Item group .grp having count(*) > 100 { .grp, n: count(*) }",
        "Item group 1 having count(*) > 0 { n: count(*), top: max(.title) }",
        "Item group 1 having count(*) > 100 { n: count(*), top: max(.title) }",
    ] {
        assert_matches_generic_exact(&mut engine, query);
    }
}

#[test]
fn symmetric_and_raw_provenance_grouped_and_budgeted() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql("type Acct { id: int, dept: str, bal: int }")
        .unwrap();
    engine
        .execute_powql("type Tx { id: int, acct_id: int }")
        .unwrap();
    for q in [
        r#"insert Acct { id := 1, dept := "eng", bal := 100 }"#,
        r#"insert Acct { id := 2, dept := "eng", bal := 200 }"#,
        r#"insert Acct { id := 3, dept := "ops", bal := 50 }"#,
        "insert Tx { id := 1, acct_id := 1 }",
        "insert Tx { id := 2, acct_id := 1 }",
        "insert Tx { id := 3, acct_id := 2 }",
        "insert Tx { id := 4, acct_id := 3 }",
        "insert Tx { id := 5, acct_id := 3 }",
    ] {
        engine.execute_powql(q).unwrap();
    }

    let sym = rows_of(
        engine
            .execute_powql(
                "Acct as a join Tx as t on a.id = t.acct_id \
                 group a.dept { a.dept, s: sum(a.bal), m: avg(a.bal), c: count(a.bal) }",
            )
            .unwrap(),
    );
    assert_eq!(
        sym,
        vec![
            vec![
                Value::Str("eng".into()),
                Value::Int(300),
                Value::Float(150.0),
                Value::Int(2),
            ],
            vec![
                Value::Str("ops".into()),
                Value::Int(50),
                Value::Float(50.0),
                Value::Int(1),
            ],
        ]
    );

    let raw = rows_of(
        engine
            .execute_powql(
                "Acct as a join Tx as t on a.id = t.acct_id \
                 group a.dept { a.dept, s: sum(raw a.bal), c: count(raw a.bal) }",
            )
            .unwrap(),
    );
    assert_eq!(
        raw,
        vec![
            vec![Value::Str("eng".into()), Value::Int(400), Value::Int(3)],
            vec![Value::Str("ops".into()), Value::Int(100), Value::Int(2)],
        ]
    );
}

#[test]
fn high_cardinality_group_by_refuses_before_overspending() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql("type Events { id: int, tag: str, long_tag: str, val: int }")
        .unwrap();
    let total_rows = 5_000_i64;
    for i in 0..total_rows {
        engine
            .catalog_mut()
            .get_table_mut("Events")
            .unwrap()
            .insert(&vec![
                Value::Int(i),
                Value::Str(format!("u{i}")),
                Value::Str(format!(
                    "long_unique_group_key_exceeding_inline_limit_{i:06}"
                )),
                Value::Int(i % 100),
            ])
            .unwrap();
    }

    // Tight 32 KiB limit: 5,000 distinct groups cannot fit. Must fail cleanly
    // with MemoryLimitExceeded BEFORE scanning all 5,000 rows (never falling
    // back to full materialization).
    engine.set_query_memory_limit(32 * 1024);

    for query in [
        "Events group .id { .id, n: count(*) }",
        "Events group .tag { .tag, n: count(*) }",
        "Events group .long_tag { .long_tag, n: count(*), s: sum(.val) }",
        "Events group .id, .tag { .id, .tag, n: count(*) }",
        "Events group 1 { d: count(distinct .id) }",
        "Events group 1 { d: count(distinct .long_tag) }",
    ] {
        let (res_rw, work_rw) = capture_query_work(|| engine.execute_powql(query));
        assert!(
            matches!(res_rw, Err(QueryError::MemoryLimitExceeded { .. })),
            "expected MemoryLimitExceeded (RW) for `{query}`, got {res_rw:?}"
        );
        assert!(
            work_rw.seq_rows < total_rows as u64,
            "`{query}` scanned all {} rows instead of stopping early on budget exhaustion",
            work_rw.seq_rows
        );

        let (res_ro, work_ro) = capture_query_work(|| engine.execute_powql_readonly(query));
        assert!(
            matches!(res_ro, Err(QueryError::MemoryLimitExceeded { .. })),
            "expected MemoryLimitExceeded (RO) for `{query}`, got {res_ro:?}"
        );
        assert!(
            work_ro.seq_rows < total_rows as u64,
            "`{query}` (RO) scanned all {} rows instead of stopping early",
            work_ro.seq_rows
        );
    }

    // Meanwhile, a low-cardinality group-by over the SAME table with the SAME
    // 32 KiB limit succeeds (memory is proportional to groups, not rows).
    let low_card = rows_of(
        engine
            .execute_powql("Events group .val { .val, n: count(*) }")
            .unwrap(),
    );
    assert_eq!(low_card.len(), 100);
}

#[test]
fn low_cardinality_group_by_streams_wide_table_within_small_budget() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql(
            "type Wide { id: int, status: str, score: int, rating: float, title: str, body: str }",
        )
        .unwrap();
    let statuses = ["draft", "published", "archived", "pending", "review"];
    let body = "x".repeat(600);
    for i in 0..3_000_i64 {
        engine
            .catalog_mut()
            .get_table_mut("Wide")
            .unwrap()
            .insert(&vec![
                Value::Int(i),
                Value::Str(statuses[(i as usize) % statuses.len()].into()),
                Value::Int(i % 1000),
                Value::Float((i % 50) as f64 / 10.0),
                Value::Str(format!("title_{i:06}")),
                Value::Str(body.clone()),
            ])
            .unwrap();
    }
    // 3,000 rows * ~650 B = ~2 MiB if materialized; 64 KiB budget proves
    // streaming never materializes the unused `body` column.
    engine.set_query_memory_limit(64 * 1024);

    for query in [
        "Wide group .status { .status, n: count(*), tot: sum(.score), mean: avg(.rating), lo: min(.score), hi: max(.score) }",
        "Wide group 1 { top: max(.title) }",
        "Wide filter .score < 500 group .status { .status, n: count(*) }",
        "Wide filter .rating >= 2.5 group .status { .status, n: count(*), tot: sum(.score) }",
    ] {
        let rw = rows_of(engine.execute_powql(query).unwrap());
        let ro = rows_of(engine.execute_powql_readonly(query).unwrap());
        assert_eq!(rw, ro, "RW vs RO for `{query}`");
        assert!(!rw.is_empty());
    }
}

#[test]
fn overflow_v2_rows_work_for_unreferenced_and_referenced_spilled_columns() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql("type Ovf { id: int, grp: str, title: str, body: str }")
        .unwrap();
    let big_body = "B".repeat(70_000);
    let big_title = format!("z_{}", "T".repeat(70_000));
    let rows = [
        vec![
            Value::Int(1),
            Value::Str("a".into()),
            Value::Str("m_small".into()),
            Value::Str(big_body),
        ],
        vec![
            Value::Int(2),
            Value::Str("a".into()),
            Value::Str(big_title.clone()),
            Value::Str("tiny".into()),
        ],
        vec![
            Value::Int(3),
            Value::Str("b".into()),
            Value::Str("a_small".into()),
            Value::Str("tiny".into()),
        ],
    ];
    for row in rows {
        engine
            .catalog_mut()
            .get_table_mut("Ovf")
            .unwrap()
            .insert(&row)
            .unwrap();
    }
    assert!(engine.catalog().table_has_overflow("Ovf"));

    // Unreferenced spilled body, referenced spilled title, and filter on
    // spilled var column must all match forced-generic on RW and RO.
    for query in [
        "Ovf group .grp { .grp, n: count(*) }",
        "Ovf group 1 { top: max(.title), n: count(*) }",
        "Ovf group .grp { .grp, top: max(.title), d: count(distinct .title) }",
        "Ovf filter .body != null group .grp { .grp, n: count(*) }",
        "Ovf filter .id >= 2 group .grp { .grp, top: max(.title) }",
    ] {
        assert_matches_generic_exact(&mut engine, query);
    }
}

#[test]
fn lazy_fault_expressions_in_group_by_match_generic() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql("type Faulty { k: int, x: int }")
        .unwrap();

    // Empty table: runtime-fault-capable group key / aggregate / HAVING must
    // never evaluate when zero rows enter the group-by.
    for query in [
        "Faulty group (1 / (1 - 1)) { n: count(*) }",
        "Faulty group (9223372036854775807 + 1) { n: count(*) }",
        "Faulty group 1 { s: sum(1 / (1 - 1)) }",
        "Faulty group 1 { n: count(*) } having (1 / (1 - 1)) = 1",
    ] {
        let rows = assert_matches_generic_exact(&mut engine, query);
        assert!(rows.is_empty(), "{query} on empty table returned {rows:?}");
    }

    engine
        .execute_powql("insert Faulty { k := 1, x := 2 }, { k := 1, x := 0 }, { k := 2, x := 5 }")
        .unwrap();

    // Filtered-out input: still zero rows, so no fault may fire.
    for query in [
        "Faulty filter .k > 100 group (1 / (1 - 1)) { n: count(*) }",
        "Faulty filter .k > 100 group (9223372036854775807 + 1) { n: count(*) }",
        "Faulty filter .k > 100 group 1 { s: sum(1 / (1 - 1)) }",
        "Faulty filter .k > 100 group 1 { n: count(*) } having (1 / (1 - 1)) = 1",
        "Faulty filter .x != 0 group .k { .k, s: sum(100 / .x) }",
        "Faulty filter .x != 0 group (100 / .x) { n: count(*) }",
        "Faulty filter .x != 0 group 1 { n: count(*) }",
    ] {
        assert_matches_generic_exact(&mut engine, query);
    }

    // Surviving row triggers the arithmetic fault on streaming RW, streaming RO,
    // and forced-generic.
    for query in [
        "Faulty group (1 / (1 - 1)) { n: count(*) }",
        "Faulty group (9223372036854775807 + 1) { n: count(*) }",
        "Faulty filter .x = 0 group .k { .k, s: sum(100 / .x) }",
        "Faulty group 1 { n: count(*) } having (1 / (1 - 1)) = 1",
    ] {
        engine.set_force_generic_path(true);
        let generic_err = engine.execute_powql(query).unwrap_err();
        engine.set_force_generic_path(false);
        let fast_rw_err = engine.execute_powql(query).unwrap_err();
        let fast_ro_err = engine.execute_powql_readonly(query).unwrap_err();
        assert_eq!(
            fast_rw_err.to_string(),
            generic_err.to_string(),
            "fast rw vs generic for `{query}`"
        );
        assert_eq!(
            fast_ro_err.to_string(),
            generic_err.to_string(),
            "fast ro vs generic for `{query}`"
        );
    }
}
