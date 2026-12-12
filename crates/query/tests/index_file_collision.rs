//! ENG-9349: column index files are named `<table>_<column>.idx`, so an index
//! on `a`.`b_c` and one on `a_b`.`c` would share `a_b_c.idx` and overwrite
//! each other's tree. Every PowQL and SQL path that creates a column index
//! refuses the second one, and a `type` declaration with a colliding `unique`
//! field is refused before the type exists, not left behind without its
//! uniqueness.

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

fn assert_names_both(message: &str, table: &str, column: &str) {
    for expected in [
        format!("cannot create an index on '{table}.{column}'"),
        "a_b_c.idx".to_string(),
    ] {
        assert!(
            message.contains(&expected),
            "{expected:?} missing from: {message}"
        );
    }
}

#[test]
fn a_type_whose_unique_field_collides_is_refused_before_it_exists() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    exec(&mut engine, "type a { required unique b_c: int }");
    exec(&mut engine, "insert a { b_c := 1 }");

    let message = exec_err(&mut engine, "type a_b { required unique c: int }");
    assert_names_both(&message, "a_b", "c");
    assert!(
        engine.catalog().schema("a_b").is_none(),
        "a refused type must not be created without its unique index"
    );

    // The same refusal through SQL.
    let message = engine
        .execute_sql("CREATE TABLE a_b (c INT NOT NULL UNIQUE)")
        .expect_err("refused")
        .to_string();
    assert_names_both(&message, "a_b", "c");
    assert!(engine.catalog().schema("a_b").is_none());

    // Without the unique field the type is fine, but no index on c.
    exec(&mut engine, "type a_b { required c: int }");
    for query in ["alter a_b add index .c", "alter a_b add unique .c"] {
        assert_names_both(&exec_err(&mut engine, query), "a_b", "c");
    }
    let message = engine
        .execute_sql("CREATE UNIQUE INDEX a_b_c ON a_b (c)")
        .expect_err("refused")
        .to_string();
    assert_names_both(&message, "a_b", "c");
    assert!(!engine.catalog().has_index("a_b", "c"));

    // a's own unique index is untouched.
    exec(&mut engine, "insert a_b { c := 1 }");
    let dup = exec_err(&mut engine, "insert a { b_c := 1 }");
    assert!(
        dup.contains("unique"),
        "a must still reject a duplicate: {dup}"
    );
    drop(engine);

    let mut engine = Engine::new(dir.path()).unwrap();
    let QueryResult::Rows { rows, .. } = exec(&mut engine, "a filter .b_c = 1 { .b_c }") else {
        panic!("expected rows");
    };
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
    exec_err(&mut engine, "insert a { b_c := 1 }");
}
