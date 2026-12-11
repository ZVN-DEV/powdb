//! A LIKE pattern can match a literal `%`, `_` or backslash.
//!
//! An ORM lowers `startsWith: "px_"` to `like "px\_%"`, escaping the `_` in
//! the user's value with a backslash, the default convention of PostgreSQL and
//! MySQL. PowDB's LIKE had no escape character, so that pattern looked for a
//! literal backslash and silently matched nothing: `findMany` and `count`
//! returned nothing and `deleteMany` removed nothing, with no error. A
//! backslash is now the LIKE escape character in PowQL and SQL alike, an
//! `ESCAPE '\'` clause naming it is accepted, and a pattern whose backslash
//! escapes nothing is refused instead of being guessed at.

use powdb_query::ast::{Literal, ParamValue};
use powdb_query::executor::Engine;
use powdb_query::result::QueryResult;
use powdb_storage::types::Value;

fn exec(engine: &mut Engine, query: &str) -> QueryResult {
    engine
        .execute_powql(query)
        .unwrap_or_else(|error| panic!("failed `{query}`: {error}"))
}

fn sql(engine: &mut Engine, query: &str) -> QueryResult {
    engine
        .execute_sql(query)
        .unwrap_or_else(|error| panic!("failed `{query}`: {error}"))
}

fn ids(result: QueryResult) -> Vec<i64> {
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

fn scalar_int(result: QueryResult) -> i64 {
    match result {
        QueryResult::Scalar(Value::Int(n)) => n,
        other => panic!("expected an int scalar, got {other:?}"),
    }
}

/// `s` values, by id. Every row matches the unescaped pattern `px_%`; only
/// the ones with a literal underscore after `px` match the escaped one.
const ROWS: &[(i64, &str)] = &[
    (1, "px_a"),
    (2, "pxza"),
    (3, "px_"),
    (4, "px%a"),
    (5, "a_px"),
    (6, "50% off"),
    (7, "50x off"),
    (8, "back\\slash"),
    (9, "backslash"),
    (10, "px__"),
];

fn engine() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    exec(&mut engine, "type T { required id: int, s: str }");
    for (id, s) in ROWS {
        let quoted = s.replace('\\', "\\\\").replace('"', "\\\"");
        exec(
            &mut engine,
            &format!(r#"insert T {{ id := {id}, s := "{quoted}" }}"#),
        );
    }
    (dir, engine)
}

/// Run one pattern through PowQL text, PowQL parameters, SQL text and SQL with
/// an explicit `ESCAPE '\'`, and require all four to agree with `expected`.
/// `pattern` is the pattern itself, before any string-literal quoting.
fn assert_like_everywhere(engine: &mut Engine, pattern: &str, expected: &[i64]) {
    let quoted = pattern.replace('\\', "\\\\").replace('"', "\\\"");
    let powql = format!(r#"T filter .s like "{quoted}" {{ .id }}"#);
    let sql_quoted = pattern.replace('\\', "\\\\").replace('\'', "''");
    let sql_text = format!("SELECT id FROM T WHERE s LIKE '{sql_quoted}'");
    let sql_escape = format!("SELECT id FROM T WHERE s LIKE '{sql_quoted}' ESCAPE '\\\\'");

    // Twice each, so the second run is a plan-cache hit with a substituted
    // literal rather than a fresh plan.
    for _ in 0..2 {
        assert_eq!(ids(exec(engine, &powql)), expected, "PowQL: {powql}");
        assert_eq!(ids(sql(engine, &sql_text)), expected, "SQL: {sql_text}");
        assert_eq!(ids(sql(engine, &sql_escape)), expected, "SQL: {sql_escape}");
    }
    let with_params = engine
        .execute_powql_with_params(
            "T filter .s like $1 { .id }",
            &[ParamValue::Str(pattern.to_string())],
        )
        .unwrap();
    assert_eq!(ids(with_params), expected, "PowQL $1 = {pattern:?}");
}

/// The finding's own "done when": `startsWith: "px_"` matches `px_a` and not
/// `pxza`. Also covers `endsWith` and `contains` over `_` and `%`.
#[test]
fn escaped_wildcards_match_themselves_on_every_frontend() {
    let (_dir, mut engine) = engine();

    // startsWith "px_"
    assert_like_everywhere(&mut engine, "px\\_%", &[1, 3, 10]);
    // The unescaped spelling keeps its wildcard meaning.
    assert_like_everywhere(&mut engine, "px_%", &[1, 2, 3, 4, 10]);
    // endsWith "_"
    assert_like_everywhere(&mut engine, "%\\_", &[3, 10]);
    // contains "%"
    assert_like_everywhere(&mut engine, "%\\%%", &[4, 6]);
    // startsWith "50%"
    assert_like_everywhere(&mut engine, "50\\%%", &[6]);
    // contains "_px"
    assert_like_everywhere(&mut engine, "%\\_px%", &[5]);
    // A literal backslash is written as two.
    assert_like_everywhere(&mut engine, "back\\\\slash", &[8]);
    assert_like_everywhere(&mut engine, "%\\\\%", &[8]);
    // Exact match of a value holding both metacharacters.
    assert_like_everywhere(&mut engine, "px\\_\\_", &[10]);
}

/// An escaped pattern and an unescaped one with the same shape share one
/// plan-cache entry. Literal substitution must hand each run its own pattern,
/// never turn the escaped `\_` back into a wildcard or the other way round.
#[test]
fn plan_cache_substitution_keeps_escaped_and_wildcard_patterns_apart() {
    let (_dir, mut engine) = engine();
    let escaped = r#"T filter .s like "px\\_%" { .id }"#;
    let wildcard = r#"T filter .s like "px_%" { .id }"#;
    let (hits_before, _, _) = engine.plan_cache_stats();
    for _ in 0..3 {
        assert_eq!(ids(exec(&mut engine, escaped)), vec![1, 3, 10]);
        assert_eq!(ids(exec(&mut engine, wildcard)), vec![1, 2, 3, 4, 10]);
    }
    let (hits_after, _, _) = engine.plan_cache_stats();
    assert!(
        hits_after >= hits_before + 5,
        "the two spellings must share one cached shape: {hits_before} -> {hits_after}"
    );

    // The same through a prepared statement's literal slot.
    let prepared = engine.prepare(r#"T filter .s like "x" { .id }"#).unwrap();
    for (pattern, expected) in [
        ("px\\_%", vec![1, 3, 10]),
        ("px_%", vec![1, 2, 3, 4, 10]),
        ("%\\%%", vec![4, 6]),
    ] {
        let rows = engine
            .execute_prepared(&prepared, &[Literal::String(pattern.to_string())])
            .unwrap();
        assert_eq!(ids(rows), expected, "prepared pattern {pattern:?}");
    }
}

/// `count`, `not like` and `delete` are where the original bug did its damage:
/// an ORM cleanup through `deleteMany({ startsWith })` removed nothing.
#[test]
fn count_not_like_and_delete_honor_the_escape() {
    let (_dir, mut engine) = engine();
    assert_eq!(
        scalar_int(exec(&mut engine, r#"count(T filter .s like "px\\_%")"#)),
        3
    );
    assert_eq!(
        ids(exec(
            &mut engine,
            r#"T filter .s not like "px\\_%" { .id }"#
        )),
        vec![2, 4, 5, 6, 7, 8, 9]
    );
    exec(&mut engine, r#"T filter .s like "px\\_%" delete"#);
    assert_eq!(
        ids(exec(&mut engine, "T { .id }")),
        vec![2, 4, 5, 6, 7, 8, 9]
    );
    sql(
        &mut engine,
        "DELETE FROM T WHERE s LIKE '50\\\\%%' ESCAPE '\\\\'",
    );
    assert_eq!(ids(exec(&mut engine, "T { .id }")), vec![2, 4, 5, 7, 8, 9]);
}

/// A backslash before an ordinary character, or at the very end, escapes
/// nothing. Guessing (dropping it, or matching it literally) would silently
/// change some caller's meaning, so the pattern is refused: at validation for
/// a literal (empty table included), at evaluation for a pattern a row
/// supplies.
#[test]
fn a_backslash_that_escapes_nothing_is_refused() {
    let (_dir, mut engine) = engine();
    for (pattern, needle) in [
        ("back\\slash", "'\\s' is not an escape"),
        ("px\\", "ends with a lone backslash"),
    ] {
        let quoted = pattern.replace('\\', "\\\\");
        let powql = format!(r#"T filter .s like "{quoted}" {{ .id }}"#);
        let error = engine.execute_powql(&powql).unwrap_err().to_string();
        assert!(error.contains(needle), "{powql}: {error}");
        let error = engine
            .execute_sql(&format!("SELECT id FROM T WHERE s LIKE '{quoted}'"))
            .unwrap_err()
            .to_string();
        assert!(error.contains(needle), "SQL {pattern:?}: {error}");
        let error = engine
            .execute_powql_with_params(
                "T filter .s like $1 { .id }",
                &[ParamValue::Str(pattern.to_string())],
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains(needle), "$1 = {pattern:?}: {error}");
        // `not like` must not turn the refusal into "every row".
        let error = engine
            .execute_powql(&format!(r#"T filter .s not like "{quoted}" {{ .id }}"#))
            .unwrap_err()
            .to_string();
        assert!(error.contains(needle), "not like {pattern:?}: {error}");
    }

    // Refused before any row is read: an empty table gives the same error.
    exec(&mut engine, "type Empty { s: str }");
    let error = engine
        .execute_powql(r#"Empty filter .s like "a\\b""#)
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not an escape"), "{error}");

    // A pattern stored in a column is judged per row, and fails the statement.
    exec(&mut engine, "type P { required id: int, s: str, p: str }");
    exec(
        &mut engine,
        r#"insert P { id := 1, s := "a_b", p := "a\\_b" }"#,
    );
    assert_eq!(
        ids(exec(&mut engine, "P filter .s like .p { .id }")),
        vec![1]
    );
    exec(
        &mut engine,
        r#"insert P { id := 2, s := "ab", p := "a\\b" }"#,
    );
    let error = engine
        .execute_powql("P filter .s like .p { .id }")
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not an escape"), "{error}");
    // A refused delete deletes nothing.
    assert!(engine.execute_powql("P filter .s like .p delete").is_err());
    assert_eq!(ids(exec(&mut engine, "P { .id }")), vec![1, 2]);
}

#[test]
fn sql_escape_accepts_only_the_backslash() {
    let (_dir, mut engine) = engine();
    assert_eq!(
        ids(sql(
            &mut engine,
            "SELECT id FROM T WHERE s NOT LIKE 'px\\\\_%' ESCAPE '\\\\'"
        )),
        vec![2, 4, 5, 6, 7, 8, 9]
    );
    let error = engine
        .execute_sql("SELECT id FROM T WHERE s LIKE 'px#_%' ESCAPE '#'")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("ESCAPE supports only the backslash"),
        "{error}"
    );
    let error = engine
        .execute_sql("SELECT id FROM T WHERE s LIKE 'px%' ESCAPE")
        .unwrap_err()
        .to_string();
    assert!(error.contains("after ESCAPE"), "{error}");
}
