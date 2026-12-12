//! ENG-9351: `type T` and `type t` share `T.heap` on a case-insensitive file
//! system (macOS, Windows), and creating the second wiped out the first
//! table's rows. Every PowQL and SQL path that creates a table or a column
//! index refuses a file name that matches an existing one in any letter
//! case, on every platform.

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

fn ids(engine: &mut Engine, table: &str) -> Vec<Vec<Value>> {
    match exec(engine, &format!("{table} order .id {{ .id }}")) {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn a_type_whose_name_differs_only_in_case_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    exec(&mut engine, "type T { required id: int }");
    for id in 0..3 {
        exec(&mut engine, &format!("insert T {{ id := {id} }}"));
    }

    let message = exec_err(&mut engine, "type t { required id: int }");
    for expected in [
        "cannot create type 't'",
        "'t.heap'",
        "'T.heap'",
        "letter case",
    ] {
        assert!(
            message.contains(expected),
            "{expected:?} missing: {message}"
        );
    }
    let message = exec_err(&mut engine, "type t if not exists { required id: int }");
    assert!(message.contains("cannot create type 't'"), "{message}");
    let message = engine
        .execute_sql("CREATE TABLE t (id INT NOT NULL)")
        .expect_err("refused")
        .to_string();
    assert!(message.contains("'t.heap'"), "{message}");
    assert!(engine.catalog().schema("t").is_none());

    let expected: Vec<Vec<Value>> = (0..3).map(|id| vec![Value::Int(id)]).collect();
    assert_eq!(ids(&mut engine, "T"), expected);
    drop(engine);
    let mut engine = Engine::new(dir.path()).unwrap();
    assert_eq!(
        ids(&mut engine, "T"),
        expected,
        "T lost rows across a reopen"
    );
}

#[test]
fn unique_fields_whose_index_files_differ_only_in_case_are_refused_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    let message = exec_err(&mut engine, "type X { unique Key: int, unique key: int }");
    for expected in [
        "cannot create an index on 'X.key'",
        "'X_key.idx'",
        "'X_Key.idx'",
    ] {
        assert!(
            message.contains(expected),
            "{expected:?} missing: {message}"
        );
    }
    assert!(
        engine.catalog().schema("X").is_none(),
        "a refused type must not be created without its uniqueness"
    );

    exec(&mut engine, "type X { unique Key: int, key: int }");
    for query in ["alter X add index .key", "alter X add unique .key"] {
        let message = exec_err(&mut engine, query);
        assert!(message.contains("'X_Key.idx'"), "{query}: {message}");
    }
    assert!(!engine.catalog().has_index("X", "key"));
}
