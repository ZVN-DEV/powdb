//! Every index PowQL can create can also be dropped.
//!
//! `alter T drop index .col` used to be refused with "dropping stored-column
//! indexes is not supported", with or without `if exists`, so an index
//! experiment or a schema migration could only be undone by dropping and
//! recreating the whole table. These tests pin the dropped state through every
//! path that could resurrect the index or keep serving it: EXPLAIN, the plan
//! cache, a prepared statement, a graceful restart, WAL replay after a hard
//! crash, and recreation from the heap.

use powdb_query::ast::Literal;
use powdb_query::executor::Engine;
use powdb_query::result::QueryResult;
use powdb_storage::types::Value;

fn exec(engine: &mut Engine, query: &str) -> QueryResult {
    engine
        .execute_powql(query)
        .unwrap_or_else(|error| panic!("failed `{query}`: {error}"))
}

fn exec_err(engine: &mut Engine, query: &str) -> String {
    match engine.execute_powql(query) {
        Ok(result) => panic!("`{query}` should have been refused, got {result:?}"),
        Err(error) => error.to_string(),
    }
}

fn sorted_ids(result: QueryResult) -> Vec<i64> {
    let QueryResult::Rows { rows, .. } = result else {
        panic!("expected rows, got {result:?}");
    };
    let mut ids: Vec<i64> = rows
        .into_iter()
        .map(|row| match row.first() {
            Some(Value::Int(id)) => *id,
            value => panic!("expected integer id, got {value:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

fn message(result: QueryResult) -> String {
    match result {
        QueryResult::Executed { message } => message,
        other => panic!("expected an executed message, got {other:?}"),
    }
}

fn explain(engine: &mut Engine, query: &str) -> String {
    let QueryResult::Rows { rows, .. } = exec(engine, &format!("explain {query}")) else {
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

fn assert_seq_scan(engine: &mut Engine, query: &str) {
    let plan = explain(engine, query);
    assert!(plan.contains("SeqScan"), "expected a SeqScan:\n{plan}");
    assert!(!plan.contains("IndexScan"), "index still planned:\n{plan}");
    assert!(!plan.contains("RangeScan"), "index still planned:\n{plan}");
}

fn assert_index_scan(engine: &mut Engine, query: &str) {
    let plan = explain(engine, query);
    assert!(plan.contains("IndexScan"), "expected an IndexScan:\n{plan}");
}

fn seed(engine: &mut Engine) {
    exec(
        engine,
        "type Note { required id: int, user_id: int, title: str }",
    );
    for id in 0..40 {
        exec(
            engine,
            &format!(
                r#"insert Note {{ id := {id}, user_id := {}, title := "n{id}" }}"#,
                id % 4
            ),
        );
    }
}

const BY_USER: &str = "Note filter .user_id = 2 { .id }";
const USER_RANGE: &str = "Note filter .user_id > 2 { .id }";

fn expected_user_2() -> Vec<i64> {
    (0..40).filter(|id| id % 4 == 2).collect()
}

fn expected_user_3() -> Vec<i64> {
    (0..40).filter(|id| id % 4 == 3).collect()
}

/// The finding's own "done when": after the drop, EXPLAIN of the same filter
/// shows a SeqScan, and the answer does not change.
#[test]
fn dropping_a_column_index_returns_the_filter_to_a_seq_scan() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    seed(&mut engine);
    exec(&mut engine, "alter Note add index .user_id");
    assert_index_scan(&mut engine, BY_USER);
    // Run it more than once so the shape is in the plan cache before the drop.
    for _ in 0..3 {
        assert_eq!(sorted_ids(exec(&mut engine, BY_USER)), expected_user_2());
        assert_eq!(sorted_ids(exec(&mut engine, USER_RANGE)), expected_user_3());
    }

    assert_eq!(
        message(exec(&mut engine, "alter Note drop index .user_id")),
        "index on 'Note.user_id' dropped"
    );

    assert_seq_scan(&mut engine, BY_USER);
    assert_seq_scan(&mut engine, USER_RANGE);
    assert_eq!(sorted_ids(exec(&mut engine, BY_USER)), expected_user_2());
    assert_eq!(sorted_ids(exec(&mut engine, USER_RANGE)), expected_user_3());
    assert_eq!(
        sorted_ids(engine.execute_powql_readonly(BY_USER).unwrap()),
        expected_user_2(),
        "the shared-reader path must not keep using the dropped index"
    );
    assert!(
        !dir.path().join("Note_user_id.idx").exists(),
        "the dropped index file must be removed"
    );

    // Writes after the drop no longer touch an index, and reads still see them.
    exec(
        &mut engine,
        r#"insert Note { id := 100, user_id := 2, title := "late" }"#,
    );
    let mut expected = expected_user_2();
    expected.push(100);
    assert_eq!(sorted_ids(exec(&mut engine, BY_USER)), expected);
}

#[test]
fn if_exists_skips_a_missing_index_and_the_plain_form_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    seed(&mut engine);

    assert_eq!(
        exec_err(&mut engine, "alter Note drop index .user_id"),
        "index on 'Note.user_id' does not exist"
    );
    assert_eq!(
        message(exec(
            &mut engine,
            "alter Note drop index if exists .user_id"
        )),
        "index on 'Note.user_id' does not exist (skipped)"
    );

    exec(&mut engine, "alter Note add index .user_id");
    exec(&mut engine, "alter Note drop index if exists .user_id");
    assert!(exec_err(&mut engine, "alter Note drop index .user_id").contains("does not exist"));
    assert!(exec_err(&mut engine, "alter Nope drop index .user_id").contains("Nope"));
}

/// A unique index is the column's uniqueness constraint. Dropping it is
/// allowed, and the constraint goes with it: that is what makes the drop
/// reversible with `add unique` rather than a table rebuild.
#[test]
fn dropping_a_unique_index_also_drops_the_constraint_it_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    exec(
        &mut engine,
        "type User { required id: int, unique email: str }",
    );
    exec(&mut engine, r#"insert User { id := 1, email := "a@x" }"#);
    assert!(exec_err(&mut engine, r#"insert User { id := 2, email := "a@x" }"#).contains("unique"));

    exec(&mut engine, "alter User drop index .email");
    exec(&mut engine, r#"insert User { id := 2, email := "a@x" }"#);
    assert_eq!(
        sorted_ids(exec(&mut engine, r#"User filter .email = "a@x" { .id }"#)),
        vec![1, 2]
    );
    // Upsert needs a unique key and says how to get one back.
    assert!(exec_err(
        &mut engine,
        r#"upsert User on .email { id := 3, email := "a@x" }"#
    )
    .contains("requires a unique column"));
    // With duplicates present, the constraint cannot silently come back.
    assert!(exec_err(&mut engine, "alter User add unique .email").contains("duplicate"));
    exec(&mut engine, "User filter .id = 2 delete");
    exec(&mut engine, "alter User add unique .email");
    assert!(exec_err(&mut engine, r#"insert User { id := 4, email := "a@x" }"#).contains("unique"));
}

#[test]
fn the_drop_survives_a_graceful_restart_and_the_index_can_be_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut engine = Engine::new(dir.path()).unwrap();
        seed(&mut engine);
        exec(&mut engine, "alter Note add index .user_id");
        exec(&mut engine, "alter Note drop index .user_id");
    }
    let mut engine = Engine::new(dir.path()).unwrap();
    assert_seq_scan(&mut engine, BY_USER);
    assert_eq!(sorted_ids(exec(&mut engine, BY_USER)), expected_user_2());

    exec(&mut engine, "alter Note add index .user_id");
    assert_index_scan(&mut engine, BY_USER);
    assert_eq!(sorted_ids(exec(&mut engine, BY_USER)), expected_user_2());
}

/// The catalog file is the commit point for a column index, and WAL replay
/// only maintains the indexes the catalog lists. A hard crash (no checkpoint)
/// after the drop and after more writes must reopen without the index, with
/// every acknowledged row present, and a rebuilt index must cover them all.
#[test]
fn the_drop_survives_wal_replay_after_a_hard_crash() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut engine = Engine::new(dir.path()).unwrap();
        seed(&mut engine);
        exec(&mut engine, "alter Note add index .user_id");
        assert_eq!(sorted_ids(exec(&mut engine, BY_USER)), expected_user_2());
        exec(&mut engine, "alter Note drop index .user_id");
        exec(
            &mut engine,
            r#"insert Note { id := 200, user_id := 2, title := "after drop" }"#,
        );
        exec(&mut engine, "Note filter .id = 0 delete");
        std::mem::forget(engine); // hard crash: no Drop, no checkpoint
    }
    let mut engine = Engine::new(dir.path()).unwrap();
    assert_seq_scan(&mut engine, BY_USER);
    let mut expected = expected_user_2();
    expected.push(200);
    assert_eq!(sorted_ids(exec(&mut engine, BY_USER)), expected);
    assert!(
        matches!(
            exec(&mut engine, "count(Note)"),
            QueryResult::Scalar(Value::Int(40))
        ),
        "the delete and the insert after the drop must both replay"
    );

    exec(&mut engine, "alter Note add index .user_id");
    assert_index_scan(&mut engine, BY_USER);
    assert_eq!(sorted_ids(exec(&mut engine, BY_USER)), expected);
}

/// A prepared statement resolved against the index must not keep using it.
#[test]
fn a_prepared_statement_stops_using_a_dropped_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    exec(&mut engine, "type K { required unique id: int, v: int }");
    for id in 0..10 {
        exec(&mut engine, &format!("insert K {{ id := {id}, v := 0 }}"));
    }
    let update = engine
        .prepare("K filter .id = 3 update { v := 1 }")
        .unwrap();
    engine
        .execute_prepared(&update, &[Literal::Int(3), Literal::Int(7)])
        .unwrap();
    exec(&mut engine, "alter K drop index .id");
    engine
        .execute_prepared(&update, &[Literal::Int(4), Literal::Int(9)])
        .unwrap();
    assert_eq!(
        sorted_ids(exec(&mut engine, "K filter .v = 7 { .id }")),
        vec![3]
    );
    assert_eq!(
        sorted_ids(exec(&mut engine, "K filter .v = 9 { .id }")),
        vec![4]
    );
    assert_eq!(
        sorted_ids(exec(&mut engine, "K filter .v = 0 { .id }")).len(),
        8
    );
}

/// Link cardinality is derived from the target key's unique index on every
/// statement. Dropping that index would silently turn a to-one link into a
/// to-many one, so it is refused, naming the statement that unblocks it. A
/// non-unique index on the same key does not decide cardinality and drops.
#[test]
fn a_unique_index_a_link_reads_as_to_one_is_refused_until_the_link_goes() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    exec(
        &mut engine,
        "type User { required unique id: int, name: str }",
    );
    exec(
        &mut engine,
        "type Post { required unique id: int, uid: int }",
    );
    exec(&mut engine, "alter Post add index .uid");
    exec(&mut engine, "link Post.author -> User on uid = id");

    let refusal = exec_err(&mut engine, "alter User drop index .id");
    assert!(
        refusal.contains("cannot drop index on 'User.id'"),
        "{refusal}"
    );
    assert!(refusal.contains("drop link Post.author"), "{refusal}");
    // The refusal left the index in place.
    assert_index_scan(&mut engine, "User filter .id = 1 { .name }");

    // The owner's local-key index is not what decides cardinality.
    exec(&mut engine, "alter Post drop index .uid");

    exec(&mut engine, "drop link Post.author");
    exec(&mut engine, "alter User drop index .id");
    assert_seq_scan(&mut engine, "User filter .id = 1 { .name }");
}

#[test]
fn dropping_an_index_inside_an_explicit_transaction_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    seed(&mut engine);
    exec(&mut engine, "alter Note add index .user_id");
    exec(&mut engine, "begin");
    let refusal = exec_err(&mut engine, "alter Note drop index .user_id");
    assert!(refusal.contains("drop index"), "{refusal}");
    exec(&mut engine, "rollback");
    assert_index_scan(&mut engine, BY_USER);
}
