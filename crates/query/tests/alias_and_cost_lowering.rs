//! Integration tests for ENG-8083:
//! 1. Scope-preserving `AliasScan` lowering for nested-projection parents
//!    (equality, range, IN-list, conjunctions, entity links, same-named
//!    columns, and alias-hiding / unknown-qualifier rejection).
//! 2. Unified bounded work estimates comparing equalities, ranges, and
//!    IN-lists (including sort/LIMIT), invariant to predicate ordering and
//!    skewed distributions, without table-sized estimate walks.

use powdb_query::executor::{
    capture_query_work, estimate_leaf_visits, reset_estimate_leaf_visits, Engine,
};
use powdb_query::result::{QueryError, QueryResult};
use powdb_storage::types::Value;

fn explain_text(engine: &mut Engine, query: &str) -> String {
    let QueryResult::Rows { rows, .. } = engine
        .execute_powql(&format!("explain {query}"))
        .unwrap_or_else(|e| panic!("explain failed for `{query}`: {e}"))
    else {
        panic!("expected EXPLAIN rows");
    };
    rows.into_iter()
        .filter_map(|row| match row.into_iter().next() {
            Some(Value::Str(line)) => Some(line),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn sorted_rows(result: QueryResult) -> (Vec<String>, Vec<Vec<Value>>) {
    let QueryResult::Rows { columns, mut rows } = result else {
        panic!("expected Rows, got {result:?}");
    };
    rows.sort();
    (columns, rows)
}

fn seed_nested_fixture(engine: &mut Engine, with_indexes: bool) {
    // Deliberately share column names (`id`, `user_id`, `body`, `title`) across
    // parent (`Note`) and child (`Comment`) to verify alias scoping stays
    // unambiguous when `AliasScan` lowers to `Alias(<index scan>)`.
    engine
        .execute_powql(
            "type Note { required id: int, required user_id: str, required title: str, required body: str, required score: int }",
        )
        .unwrap();
    engine
        .execute_powql(
            "type Comment { required id: int, required note_id: int, required user_id: str, required title: str, required body: str }",
        )
        .unwrap();
    for id in 1..=200i64 {
        let user_id = format!("u{}", (id - 1) / 5); // 40 users, 5 notes each
        engine
            .catalog_mut()
            .get_table_mut("Note")
            .unwrap()
            .insert(&vec![
                Value::Int(id),
                Value::Str(user_id),
                Value::Str(format!("note-title-{id}")),
                Value::Str(format!("note-body-{id}")),
                Value::Int(id % 10),
            ])
            .unwrap();
        for c in 0..3i64 {
            let cid = (id - 1) * 3 + c + 1;
            engine
                .catalog_mut()
                .get_table_mut("Comment")
                .unwrap()
                .insert(&vec![
                    Value::Int(cid),
                    Value::Int(id),
                    Value::Str(format!("commenter-{}", cid % 7)),
                    Value::Str(format!("comment-title-{cid}")),
                    Value::Str(format!("comment-body-{cid}")),
                ])
                .unwrap();
        }
    }
    if with_indexes {
        engine.execute_powql("alter Note add unique .id").unwrap();
        engine
            .execute_powql("alter Note add index .user_id")
            .unwrap();
        engine.execute_powql("alter Note add index .score").unwrap();
        engine
            .execute_powql("alter Comment add index .note_id")
            .unwrap();
    }
}

#[test]
fn alias_parent_lowers_to_index_preserving_scope_and_same_named_columns() {
    let ref_dir = tempfile::tempdir().unwrap();
    let mut reference = Engine::new(ref_dir.path()).unwrap();
    seed_nested_fixture(&mut reference, false);

    let idx_dir = tempfile::tempdir().unwrap();
    let mut indexed = Engine::new(idx_dir.path()).unwrap();
    seed_nested_fixture(&mut indexed, true);

    let queries = [
        // Equality on aliased parent + nested child sharing `id`, `title`, `body`
        r#"Note as t0 filter t0.user_id = "u3" order t0.id { t0.id, t0.title, t0.body, comments: Comment as c filter c.note_id = t0.id order c.id { c.id, c.title, c.body } }"#,
        // Conjunction on aliased parent with residual on non-driving column
        r#"Note as t0 filter t0.user_id = "u3" and t0.score >= 5 order t0.id { t0.id, t0.body, comments: Comment as c filter c.note_id = t0.id order c.id { c.id, c.body } }"#,
        // Range on aliased parent
        r#"Note as t0 filter t0.id >= 10 and t0.id <= 14 order t0.id { t0.id, t0.title, comments: Comment as c filter c.note_id = t0.id order c.id { c.id, c.body } }"#,
        // IN-list on aliased parent
        r#"Note as t0 filter t0.user_id in ("u1", "u4") order t0.id { t0.id, t0.title, comments: Comment as c filter c.note_id = t0.id order c.id { c.id, c.body } }"#,
        // Bare field reference on aliased parent
        r#"Note as t0 filter .user_id = "u2" order t0.id { t0.id, comments: Comment as c filter c.note_id = t0.id order c.id { c.id } }"#,
    ];

    for query in queries {
        let plan = explain_text(&mut indexed, query);
        assert!(
            plan.contains("Alias alias=t0")
                && (plan.contains("IndexScan table=Note") || plan.contains("RangeScan table=Note"))
                && !plan.contains("AliasScan"),
            "expected lowered Alias(<index/range scan>) for `{query}`, got:\n{plan}"
        );

        let expected = sorted_rows(reference.execute_powql(query).unwrap());
        let (actual_mut, work_mut) = capture_query_work(|| indexed.execute_powql(query).unwrap());
        let (actual_ro, work_ro) =
            capture_query_work(|| indexed.execute_powql_readonly(query).unwrap());
        assert_eq!(sorted_rows(actual_mut), expected, "mutable parity: {query}");
        assert_eq!(sorted_rows(actual_ro), expected, "readonly parity: {query}");
        assert_eq!(
            work_mut.seq_rows, 0,
            "mutable indexed nested read must not scan parent or child heap: {query}, work={work_mut:?}"
        );
        assert_eq!(
            work_ro.seq_rows, 0,
            "readonly indexed nested read must not scan parent or child heap: {query}, work={work_ro:?}"
        );
        assert!(
            work_mut.index_probes > 0,
            "expected child/parent index probes for `{query}`, work={work_mut:?}"
        );
    }

    // Alias scoping errors must remain intact: base table name is hidden by `as t0`,
    // and an unknown qualifier must be refused even when an index exists on `user_id`.
    let hidden_table = indexed.execute_powql(
        r#"Note as t0 filter Note.user_id = "u3" { t0.id, comments: Comment as c filter c.note_id = t0.id { c.id } }"#,
    );
    assert!(
        matches!(hidden_table, Err(QueryError::ColumnNotFound { .. })),
        "base table qualifier hidden by alias must error, got {hidden_table:?}"
    );
    let unknown_qual = indexed.execute_powql(
        r#"Note as t0 filter other.user_id = "u3" { t0.id, comments: Comment as c filter c.note_id = t0.id { c.id } }"#,
    );
    assert!(
        matches!(unknown_qual, Err(QueryError::ColumnNotFound { .. })),
        "unknown qualifier must error, got {unknown_qual:?}"
    );
    let bad_residual_qual = indexed.execute_powql(
        r#"Note as t0 filter t0.user_id = "u3" and Note.score > 1 { t0.id, comments: Comment as c filter c.note_id = t0.id { c.id } }"#,
    );
    assert!(
        matches!(bad_residual_qual, Err(QueryError::ColumnNotFound { .. })),
        "hidden qualifier in residual conjunct must error, got {bad_residual_qual:?}"
    );
}

#[test]
fn alias_parent_lowering_preserves_entity_links() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql(
            "type User { required unique id: int, required name: str, required org: str }",
        )
        .unwrap();
    engine
        .execute_powql(
            "type Post { required unique id: int, required user_id: int, required title: str }",
        )
        .unwrap();
    engine.execute_powql("alter User add index .org").unwrap();
    engine
        .execute_powql("alter Post add index .user_id")
        .unwrap();
    engine
        .execute_powql("link Post.author -> User on user_id = id")
        .unwrap();
    engine
        .execute_powql("link User.posts -> Post on id = user_id")
        .unwrap();

    for i in 1..=50i64 {
        engine
            .execute_powql(&format!(
                r#"insert User {{ id := {i}, name := "user-{i}", org := "org-{}" }}"#,
                i % 10
            ))
            .unwrap();
        engine
            .execute_powql(&format!(
                r#"insert Post {{ id := {i}, user_id := {i}, title := "post-{i}" }}"#
            ))
            .unwrap();
    }

    // To-many block link over indexed aliased parent
    let q_many =
        r#"User as u filter u.org = "org-1" order u.id { u.id, u.name, posts: u.posts { title } }"#;
    let plan_many = explain_text(&mut engine, q_many);
    assert!(
        plan_many.contains("Alias alias=u")
            && plan_many.contains("IndexScan table=User column=org"),
        "to-many link parent must use index: {plan_many}"
    );
    let QueryResult::Rows { rows, .. } = engine.execute_powql(q_many).unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(rows.len(), 5);
    let QueryResult::Rows { rows: ro_rows, .. } = engine.execute_powql_readonly(q_many).unwrap()
    else {
        panic!("expected rows");
    };
    assert_eq!(rows, ro_rows);

    // Scalar to-one link path over indexed aliased parent
    let q_one = r#"Post as p filter p.user_id = 7 { p.id, p.title, p.author.name }"#;
    let plan_one = explain_text(&mut engine, q_one);
    assert!(
        plan_one.contains("Alias alias=p")
            && plan_one.contains("IndexScan table=Post column=user_id"),
        "scalar to-one link parent must use index: {plan_one}"
    );
    let QueryResult::Rows { rows, .. } = engine.execute_powql(q_one).unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(
        rows,
        vec![vec![
            Value::Int(7),
            Value::Str("post-7".into()),
            Value::Str("user-7".into()),
        ]]
    );
}

fn seed_skewed_events(engine: &mut Engine, with_indexes: bool) {
    engine
        .execute_powql(
            "type Events { required id: int, required status: str, required ts: int, required bucket: int }",
        )
        .unwrap();
    // 10,000 rows:
    // - `status`: 95% "hot" (9,500 rows), 500 rows with rare values "rare-0".."rare-99" (5 rows each)
    // - `ts`: unique 0..10_000
    // - `bucket`: id % 20 (500 rows per bucket)
    for id in 0..10_000i64 {
        let status = if id < 9_500 {
            "hot".to_string()
        } else {
            format!("rare-{}", (id - 9_500) % 100)
        };
        engine
            .catalog_mut()
            .get_table_mut("Events")
            .unwrap()
            .insert(&vec![
                Value::Int(id),
                Value::Str(status),
                Value::Int(id),
                Value::Int(id % 20),
            ])
            .unwrap();
    }
    if with_indexes {
        engine
            .execute_powql("alter Events add index .status")
            .unwrap();
        engine.execute_powql("alter Events add unique .ts").unwrap();
        engine
            .execute_powql("alter Events add index .bucket")
            .unwrap();
    }
}

#[test]
fn selective_range_beats_hot_equality_regardless_of_predicate_order_with_bounded_estimates() {
    let ref_dir = tempfile::tempdir().unwrap();
    let mut reference = Engine::new(ref_dir.path()).unwrap();
    seed_skewed_events(&mut reference, false);

    let idx_dir = tempfile::tempdir().unwrap();
    let mut indexed = Engine::new(idx_dir.path()).unwrap();
    seed_skewed_events(&mut indexed, true);

    // 1. Selective range (~10 rows) vs hot non-unique equality (~9,500 rows):
    //    range MUST win in BOTH predicate orders, including upper-bound-first.
    for query in [
        r#"Events filter .status = "hot" and .ts >= 9490 and .ts < 9500 { .id }"#,
        r#"Events filter .ts >= 9490 and .ts < 9500 and .status = "hot" { .id }"#,
        r#"Events filter .ts < 9500 and .status = "hot" and .ts >= 9490 { .id }"#,
        r#"Events filter .bucket = 3 and .ts >= 9990 { .id }"#,
        r#"Events filter .ts >= 9990 and .bucket = 3 { .id }"#,
    ] {
        reset_estimate_leaf_visits();
        let plan = explain_text(&mut indexed, query);
        let leaves = estimate_leaf_visits();
        assert!(
            plan.contains("RangeScan table=Events column=ts"),
            "selective range must beat low-selectivity equality for `{query}`, got:\n{plan}"
        );
        assert!(
            leaves <= 24,
            "estimation must stay bounded (visited {leaves} leaves) for `{query}`"
        );

        let expected = sorted_rows(reference.execute_powql(query).unwrap());
        let actual_mut = sorted_rows(indexed.execute_powql(query).unwrap());
        let actual_ro = sorted_rows(indexed.execute_powql_readonly(query).unwrap());
        assert_eq!(actual_mut, expected, "mutable parity: {query}");
        assert_eq!(actual_ro, expected, "readonly parity: {query}");
    }

    // 2. Rare equality (5 rows) vs broad range (~9,900 rows):
    //    rare equality MUST win in BOTH predicate orders.
    for query in [
        r#"Events filter .ts >= 100 and .status = "rare-7" { .id }"#,
        r#"Events filter .status = "rare-7" and .ts >= 100 { .id }"#,
    ] {
        reset_estimate_leaf_visits();
        let plan = explain_text(&mut indexed, query);
        let leaves = estimate_leaf_visits();
        assert!(
            plan.contains("IndexScan table=Events column=status"),
            "rare equality must beat broad range for `{query}`, got:\n{plan}"
        );
        assert!(
            leaves <= 24,
            "estimation must stay bounded (visited {leaves} leaves) for `{query}`"
        );

        let expected = sorted_rows(reference.execute_powql(query).unwrap());
        let actual_mut = sorted_rows(indexed.execute_powql(query).unwrap());
        let actual_ro = sorted_rows(indexed.execute_powql_readonly(query).unwrap());
        assert_eq!(actual_mut, expected, "mutable parity: {query}");
        assert_eq!(actual_ro, expected, "readonly parity: {query}");
    }

    // 3. Hot lone equality and broad conjunction must NEVER perform a table-sized
    //    estimate walk (10,000 rows spans ~60+ leaves; bounded estimator visits <= 8 per candidate).
    for query in [
        r#"Events filter .status = "hot" { .id }"#,
        r#"Events filter .status = "hot" and .ts >= 100 { .id }"#,
        r#"Events filter .ts >= 100 and .ts <= 9900 { .id }"#,
    ] {
        reset_estimate_leaf_visits();
        let _ = explain_text(&mut indexed, query);
        let leaves = estimate_leaf_visits();
        assert!(
            leaves <= 24,
            "hot/broad estimate must never walk whole table (visited {leaves} leaves) for `{query}`"
        );
        let expected = sorted_rows(reference.execute_powql(query).unwrap());
        let actual = sorted_rows(indexed.execute_powql(query).unwrap());
        assert_eq!(actual, expected, "parity: {query}");
    }

    // 4. Sort + LIMIT with upper-bound-first range lowers to bare RangeScan and
    //    uses bounded ordered index traversal (only fetching `limit` rows).
    let sort_limit_q = "Events filter .ts <= 9000 and .ts >= 100 order .ts asc limit 5 { .id }";
    let expected_sl = reference.execute_powql(sort_limit_q).unwrap();
    let (actual_sl, work_sl) = capture_query_work(|| indexed.execute_powql(sort_limit_q).unwrap());
    assert_eq!(
        format!("{actual_sl:?}"),
        format!("{expected_sl:?}"),
        "sort+limit parity"
    );
    assert_eq!(work_sl.seq_rows, 0, "sort+limit range must not seq-scan");
    assert!(
        work_sl.heap_fetches <= 5,
        "sort+limit ordered range must stop after 5 rows, got {work_sl:?}"
    );
}
