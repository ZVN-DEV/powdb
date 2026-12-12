use powdb_query::executor::Engine;
use powdb_query::result::{QueryError, QueryResult};
use powdb_storage::types::Value;
use tempfile::tempdir;

fn rows_of(res: QueryResult) -> (Vec<String>, Vec<Vec<Value>>) {
    match res {
        QueryResult::Rows { columns, rows } => (columns, rows),
        other => panic!("expected Rows, got {other:?}"),
    }
}

#[test]
fn point_index_fast_handles_types_projections_ddl_and_rollbacks() {
    let dir = tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();

    engine
        .execute_powql(
            "type Item { required unique id: int, code: str, score: float, active: bool, tag: str }",
        )
        .unwrap();
    engine.execute_powql("alter Item add index .tag").unwrap();
    engine.execute_powql("alter Item add unique .code").unwrap();
    engine.execute_powql("alter Item add index .score").unwrap();
    engine
        .execute_powql("alter Item add index .active")
        .unwrap();

    engine
        .execute_powql(r#"insert Item { id := -5, code := "neg", score := 0.0, active := true, tag := "rare" }"#)
        .unwrap();
    engine
        .execute_powql(r#"insert Item { id := 1, code := "one", score := 1.0, active := false, tag := "hot" }"#)
        .unwrap();
    engine
        .execute_powql(r#"insert Item { id := 2, code := "two", score := 2.5, active := false, tag := "hot" }"#)
        .unwrap();
    engine
        .execute_powql(r#"insert Item { id := 3, code := "three", score := 3.5, active := false, tag := "hot" }"#)
        .unwrap();

    // Warm plan cache (miss) then hit PointIndexFast across unique int,
    // negative int, missing key, unique str, plain projection, and readonly.
    let (cols1, r1) = rows_of(engine.execute_powql("Item filter .id = 1").unwrap());
    assert_eq!(cols1, vec!["id", "code", "score", "active", "tag"]);
    assert_eq!(r1.len(), 1);
    assert_eq!(r1[0][1], Value::Str("one".into()));

    let (cols2, r2) = rows_of(engine.execute_powql("Item filter .id = -5").unwrap());
    assert_eq!(cols2, cols1);
    assert_eq!(r2.len(), 1);
    assert_eq!(r2[0][1], Value::Str("neg".into()));

    let (_, r_miss) = rows_of(engine.execute_powql("Item filter .id = 999").unwrap());
    assert!(r_miss.is_empty());

    // Read-only path hits the same cache entry and returns identical rows.
    let (ro_cols, ro_rows) = rows_of(
        engine
            .execute_powql_readonly("Item filter .id = 2")
            .unwrap(),
    );
    assert_eq!(ro_cols, cols1);
    assert_eq!(ro_rows.len(), 1);
    assert_eq!(ro_rows[0][1], Value::Str("two".into()));

    // Unique string + plain projection + alias.
    let _ = engine
        .execute_powql(r#"Item filter .code = "one" { .id, c: .code }"#)
        .unwrap();
    let (pcols, prows) = rows_of(
        engine
            .execute_powql(r#"Item filter .code = "two" { .id, c: .code }"#)
            .unwrap(),
    );
    assert_eq!(pcols, vec!["id", "c"]);
    assert_eq!(prows, vec![vec![Value::Int(2), Value::Str("two".into())]]);
    let (ro_pcols, ro_prows) = rows_of(
        engine
            .execute_powql_readonly(r#"Item filter .code = "three" { .id, c: .code }"#)
            .unwrap(),
    );
    assert_eq!(ro_pcols, vec!["id", "c"]);
    assert_eq!(
        ro_prows,
        vec![vec![Value::Int(3), Value::Str("three".into())]]
    );

    // Non-unique index: selective key ("rare", 1/4) and hot key ("hot", 3/4 > 50%).
    let _ = engine
        .execute_powql(r#"Item filter .tag = "rare" { .id }"#)
        .unwrap();
    let (_, rare_rows) = rows_of(
        engine
            .execute_powql(r#"Item filter .tag = "rare" { .id }"#)
            .unwrap(),
    );
    assert_eq!(rare_rows, vec![vec![Value::Int(-5)]]);
    let (_, mut hot_rows) = rows_of(
        engine
            .execute_powql(r#"Item filter .tag = "hot" { .id }"#)
            .unwrap(),
    );
    hot_rows.sort();
    assert_eq!(
        hot_rows,
        vec![
            vec![Value::Int(1)],
            vec![Value::Int(2)],
            vec![Value::Int(3)]
        ]
    );

    // Float 0.0 / -0.0 (total_cmp: -0.0 != +0.0) and int-to-float coercion must fall back cleanly.
    let _ = engine
        .execute_powql("Item filter .score = 2.5 { .id }")
        .unwrap();
    let (_, pos_z_rows) = rows_of(
        engine
            .execute_powql("Item filter .score = 0.0 { .id }")
            .unwrap(),
    );
    assert_eq!(pos_z_rows, vec![vec![Value::Int(-5)]]);
    let (_, neg_z_rows) = rows_of(
        engine
            .execute_powql("Item filter .score = -0.0 { .id }")
            .unwrap(),
    );
    assert!(
        neg_z_rows.is_empty(),
        "-0.0 != +0.0 under PowDB total_cmp float equality"
    );
    let (_, coerce_rows) = rows_of(
        engine
            .execute_powql("Item filter .score = 1 { .id }")
            .unwrap(),
    );
    assert_eq!(coerce_rows, vec![vec![Value::Int(1)]]);

    // Type mismatch must still fail cleanly rather than returning empty rows.
    let err = engine.execute_powql(r#"Item filter .id = "not_an_int""#);
    assert!(err.is_err(), "string literal against int column must fail");

    // SQL frontend shares the fast path on both mutable and readonly entry points.
    let _ = engine
        .execute_sql("SELECT id, code FROM Item WHERE id = 1")
        .unwrap();
    let (scols, srows) = rows_of(
        engine
            .execute_sql("SELECT id, code FROM Item WHERE id = 2")
            .unwrap(),
    );
    assert_eq!(scols, vec!["id", "code"]);
    assert_eq!(srows, vec![vec![Value::Int(2), Value::Str("two".into())]]);
    let (ro_scols, ro_srows) = rows_of(
        engine
            .execute_sql_readonly("SELECT id, code FROM Item WHERE id = 3")
            .unwrap(),
    );
    assert_eq!(ro_scols, vec!["id", "code"]);
    assert_eq!(
        ro_srows,
        vec![vec![Value::Int(3), Value::Str("three".into())]]
    );

    // Cached write statement must still be rejected by readonly executor.
    engine
        .execute_powql(
            r#"insert Item { id := 10, code := "ten", score := 10.0, active := true, tag := "x" }"#,
        )
        .unwrap();
    let ro_write = engine.execute_powql_readonly(
        r#"insert Item { id := 11, code := "eleven", score := 11.0, active := true, tag := "x" }"#,
    );
    assert!(
        matches!(ro_write, Err(QueryError::ReadonlyNeedsWrite)),
        "expected ReadonlyNeedsWrite, got {ro_write:?}"
    );

    // DDL invalidation: ADD COLUMN must surface new column in cached full-row query.
    engine
        .execute_powql("alter Item add column note: str")
        .unwrap();
    let (after_add_cols, after_add_rows) =
        rows_of(engine.execute_powql("Item filter .id = 2").unwrap());
    assert_eq!(
        after_add_cols,
        vec!["id", "code", "score", "active", "tag", "note"]
    );
    assert_eq!(after_add_rows.len(), 1);
    assert_eq!(after_add_rows[0].len(), 6);

    // DDL invalidation: DROP COLUMN must reject cached projection referencing it.
    let _ = engine
        .execute_powql("Item filter .id = 1 { .id, .note }")
        .unwrap();
    engine.execute_powql("alter Item drop column note").unwrap();
    let dropped_proj = engine.execute_powql("Item filter .id = 2 { .id, .note }");
    assert!(
        dropped_proj.is_err(),
        "projection on dropped column must fail after DDL"
    );
    let (after_drop_cols, _) = rows_of(engine.execute_powql("Item filter .id = 2").unwrap());
    assert_eq!(
        after_drop_cols,
        vec!["id", "code", "score", "active", "tag"]
    );

    // DDL invalidation: DROP INDEX must still return the matching row via scan fallback.
    engine.execute_powql("alter Item drop index .tag").unwrap();
    let (_, after_drop_idx) = rows_of(
        engine
            .execute_powql(r#"Item filter .tag = "rare" { .id }"#)
            .unwrap(),
    );
    assert_eq!(after_drop_idx, vec![vec![Value::Int(-5)]]);

    // Transaction rollback invalidation and aborted-transaction refusal.
    engine.execute_powql("begin").unwrap();
    engine
        .execute_powql(
            r#"insert Item { id := 77, code := "tmp", score := 7.0, active := true, tag := "t" }"#,
        )
        .unwrap();
    let (_, tx_rows) = rows_of(engine.execute_powql("Item filter .id = 77").unwrap());
    assert_eq!(tx_rows.len(), 1);
    engine.execute_powql("rollback").unwrap();
    let (_, post_rb) = rows_of(engine.execute_powql("Item filter .id = 77").unwrap());
    assert!(post_rb.is_empty());

    // Warm cache again, start explicit tx, force abort, confirm cached point lookup refuses.
    let _ = engine.execute_powql("Item filter .id = 1").unwrap();
    engine.execute_powql("begin").unwrap();
    let _ = engine.execute_powql("Item filter .missing_col = 1");
    let aborted = engine.execute_powql("Item filter .id = 2");
    assert!(
        matches!(aborted, Err(QueryError::TransactionAborted)),
        "aborted tx must reject cached point lookup, got {aborted:?}"
    );
    engine.execute_powql("rollback").unwrap();

    // DDL invalidation: DROP TABLE must fail with TableNotFound, and re-creating
    // with a different schema must serve the new schema.
    engine.execute_powql("drop Item").unwrap();
    let gone = engine.execute_powql("Item filter .id = 1");
    assert!(
        matches!(gone, Err(QueryError::TableNotFound(_))),
        "dropped table must error, got {gone:?}"
    );

    engine
        .execute_powql("type Item { label: str, required unique id: int }")
        .unwrap();
    engine
        .execute_powql(r#"insert Item { label := "reborn", id := 1 }"#)
        .unwrap();
    let (new_cols, new_rows) = rows_of(engine.execute_powql("Item filter .id = 1").unwrap());
    assert_eq!(new_cols, vec!["label", "id"]);
    assert_eq!(
        new_rows,
        vec![vec![Value::Str("reborn".into()), Value::Int(1)]]
    );
}

#[test]
fn point_index_fast_respects_dirty_materialized_views() {
    let dir = tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();

    engine
        .execute_powql("type Src { required unique id: int, val: str }")
        .unwrap();
    engine
        .execute_powql(r#"insert Src { id := 1, val := "v1" }"#)
        .unwrap();
    engine
        .execute_powql(r#"insert Src { id := 2, val := "v2" }"#)
        .unwrap();
    engine
        .execute_powql("materialize SrcView as Src { .id, .val }")
        .unwrap();
    engine
        .execute_powql("alter SrcView add unique .id")
        .unwrap();

    // Warm plan cache on the view (miss + hit).
    let (_, r1) = rows_of(engine.execute_powql("SrcView filter .id = 1").unwrap());
    assert_eq!(r1, vec![vec![Value::Int(1), Value::Str("v1".into())]]);
    let (_, r2) = rows_of(engine.execute_powql("SrcView filter .id = 2").unwrap());
    assert_eq!(r2, vec![vec![Value::Int(2), Value::Str("v2".into())]]);

    // Mutate base table so SrcView becomes dirty.
    engine
        .execute_powql(r#"Src filter .id = 2 update { val := "v2-updated" }"#)
        .unwrap();

    // Readonly path must escalate rather than serve stale rows from PointIndexFast.
    let ro = engine.execute_powql_readonly("SrcView filter .id = 2");
    assert!(
        matches!(ro, Err(QueryError::ReadonlyNeedsWrite)),
        "dirty view must escalate on readonly PointIndexFast, got {ro:?}"
    );

    // Mutable path must refresh and return the updated row.
    let (_, refreshed) = rows_of(engine.execute_powql("SrcView filter .id = 2").unwrap());
    assert_eq!(
        refreshed,
        vec![vec![Value::Int(2), Value::Str("v2-updated".into())]]
    );
}

#[cfg(feature = "testing")]
#[test]
fn point_index_fast_diverts_when_force_generic_path_is_set() {
    let dir = tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();

    engine
        .execute_powql("type T { required unique id: int, name: str }")
        .unwrap();
    engine
        .execute_powql(r#"insert T { id := 1, name := "a" }"#)
        .unwrap();
    engine
        .execute_powql(r#"insert T { id := 2, name := "b" }"#)
        .unwrap();

    // Warm PointIndexFast cache.
    let _ = engine.execute_powql("T filter .id = 1 { .name }").unwrap();
    let (_, fast_rows) = rows_of(engine.execute_powql("T filter .id = 2 { .name }").unwrap());

    engine.set_force_generic_path(true);
    engine.reset_forced_generic_sites();
    let (_, generic_rows) = rows_of(engine.execute_powql("T filter .id = 2 { .name }").unwrap());
    assert_eq!(fast_rows, generic_rows);
    assert!(
        !engine.forced_generic_sites().is_empty(),
        "forcing generic path must divert cached PointIndexFast through generic dispatch"
    );
}

#[test]
fn point_fast_template_handles_edge_literals_cancellation_and_errors() {
    use powdb_query::cancel::{self, CancelReason, ExecCancel};
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql("type K { required unique id: int, unique code: str, body: str }")
        .unwrap();
    engine
        .execute_powql(r#"insert K { id := 0, code := "zero", body := "b0" }"#)
        .unwrap();
    engine
        .execute_powql(r#"insert K { id := -42, code := "neg", body := "bneg" }"#)
        .unwrap();
    engine
        .execute_powql(r#"insert K { id := 9223372036854775807, code := "max", body := "bmax" }"#)
        .unwrap();
    engine
        .execute_powql(r#"insert K { id := 1, code := "a\"b", body := "besc" }"#)
        .unwrap();

    // Warm MRU template on unique int lookup.
    let (_, r0) = rows_of(engine.execute_powql("K filter .id = 0").unwrap());
    assert_eq!(r0[0][1], Value::Str("zero".into()));

    // Negative zero, negative int, leading zeros, missing int.
    let (_, rneg0) = rows_of(engine.execute_powql("K filter .id = -0").unwrap());
    assert_eq!(rneg0[0][1], Value::Str("zero".into()));
    let (_, rneg) = rows_of(engine.execute_powql("K filter .id = -42").unwrap());
    assert_eq!(rneg[0][1], Value::Str("neg".into()));
    let (_, rpad) = rows_of(engine.execute_powql("K filter .id = 000").unwrap());
    assert_eq!(rpad[0][1], Value::Str("zero".into()));

    // 19-digit i64::MAX must fall back cleanly to canonicalize_fast and match.
    let (_, rmax) = rows_of(
        engine
            .execute_powql("K filter .id = 9223372036854775807")
            .unwrap(),
    );
    assert_eq!(rmax[0][1], Value::Str("max".into()));

    // Injection-shaped / compound / malformed suffixes must never match the template.
    let (_, compound) = rows_of(
        engine
            .execute_powql("K filter .id = 0 or .id = -42")
            .unwrap(),
    );
    assert_eq!(compound.len(), 2);
    assert!(engine.execute_powql("K filter .id = -").is_err());
    assert!(engine
        .execute_powql("K filter .id = 999999999999999999999")
        .is_err());
    assert!(engine.execute_powql("K filter .id = 1.5").is_ok());

    // Unique string MRU template: plain ASCII matches, escaped quotes/compounds fall back cleanly.
    let (_, s0) = rows_of(
        engine
            .execute_powql(r#"K filter .code = "zero" { .id }"#)
            .unwrap(),
    );
    assert_eq!(s0, vec![vec![Value::Int(0)]]);
    let (_, s1) = rows_of(
        engine
            .execute_powql(r#"K filter .code = "neg" { .id }"#)
            .unwrap(),
    );
    assert_eq!(s1, vec![vec![Value::Int(-42)]]);
    let (_, sesc) = rows_of(
        engine
            .execute_powql(r#"K filter .code = "a\"b" { .id }"#)
            .unwrap(),
    );
    assert_eq!(sesc, vec![vec![Value::Int(1)]]);
    let (_, scompound) = rows_of(
        engine
            .execute_powql(r#"K filter .code = "zero" or .code = "neg" { .id }"#)
            .unwrap(),
    );
    assert_eq!(scompound.len(), 2);

    // Pre-cancelled token must still reject a warm MRU template lookup.
    let _ = engine.execute_powql("K filter .id = 0").unwrap();
    let token = Arc::new(ExecCancel::new());
    token.cancel(CancelReason::Disconnect);
    let _guard = cancel::install(token);
    let cancelled = engine.execute_powql("K filter .id = -42");
    assert!(
        matches!(cancelled, Err(QueryError::Cancelled)),
        "cancelled token must stop MRU template fast path, got {cancelled:?}"
    );
    drop(_guard);

    // Explicit transaction: storage corruption on a warm MRU template lookup must
    // abort the transaction just like run_statement does. Reopen so page 1 is
    // cold (not shadowed by the insert hot_page) before rotting it on disk.
    engine.catalog_mut().checkpoint().unwrap();
    drop(engine);
    let mut engine = Engine::new(dir.path()).unwrap();
    let _ = engine.execute_powql("K filter .id = 0").unwrap();
    let _ = engine.execute_powql("K filter .id = 0").unwrap();
    engine.execute_powql("begin").unwrap();
    let heap_path = dir.path().join("K.heap");
    let mut heap_bytes = std::fs::read(&heap_path).unwrap();
    // Flip a byte in data page 1 (page 0 is superblock).
    heap_bytes[4096 + 40] ^= 0xFF;
    std::fs::write(&heap_path, &heap_bytes).unwrap();
    let corrupt_err = engine.execute_powql("K filter .id = -42");
    assert!(
        corrupt_err.is_err(),
        "rotted page must still fail on warm MRU template lookup"
    );
    let after_err = engine.execute_powql("K filter .id = 999999");
    assert!(
        matches!(after_err, Err(QueryError::TransactionAborted)),
        "failed read inside explicit tx must abort the tx, got {after_err:?}"
    );
    // Rollback reopens the catalog from disk, which fails closed on the rotted heap.
    assert!(
        matches!(
            engine.execute_powql("rollback"),
            Err(QueryError::EnginePoisoned)
        ),
        "rollback against a rotted heap must fail closed with EnginePoisoned"
    );
}
