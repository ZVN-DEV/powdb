//! Regression test for the PR #302 review (M1): SQL read-only execution must
//! not record the PowQL point-lookup text template. The literal span it had
//! comes from the lowered PowQL text, not the SQL input, so a later PowQL call
//! with SQL-shaped text could match the template and answer with the row keyed
//! by whatever number sat at that offset, where the generic path returns a
//! parse error.
use powdb_query::executor::Engine;

fn engine() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = Engine::new(dir.path()).unwrap();
    e.execute_powql("type T { required unique id: int, name: str }")
        .unwrap();
    for i in 0..100 {
        e.execute_powql(&format!(r#"insert T {{ id := {i}, name := "n{i}" }}"#))
            .unwrap();
    }
    (dir, e)
}

fn show(r: Result<powdb_query::result::QueryResult, powdb_query::result::QueryError>) -> String {
    match r {
        Ok(v) => format!("Ok({v:?})"),
        Err(e) => format!("Err({e})"),
    }
}

#[test]
fn sql_readonly_template_span() {
    // Canonical PowQL for this SQL is `T filter .id = 5`, whose literal sits
    // at bytes 15..16. In the SQL text below, bytes 14 and 16 are spaces, so
    // the boundary check passes and the template is recorded as
    //   prefix = "SELECT * FROM  ", suffix = " WHERE id = 5".
    let sql = "SELECT * FROM  T WHERE id = 5";
    let probe = "SELECT * FROM  42 WHERE id = 5"; // not PowQL

    let (_d1, mut fast) = engine();
    let (_d2, mut generic) = engine();
    generic.set_force_generic_path(true);

    eprintln!(
        "canonical: {:?}",
        powdb_query::sql::parse_sql_with_canonical(sql)
            .unwrap()
            .canonical_powql
    );
    eprintln!("sql ro (fast):    {}", show(fast.execute_sql_readonly(sql)));
    eprintln!(
        "sql ro (generic): {}",
        show(generic.execute_sql_readonly(sql))
    );

    let ro_fast = show(fast.execute_powql_readonly(probe));
    let ro_gen = show(generic.execute_powql_readonly(probe));
    let rw_fast = show(fast.execute_powql(probe));
    let rw_gen = show(generic.execute_powql(probe));
    eprintln!("powql ro {probe:?}\n  fast:    {ro_fast}\n  generic: {ro_gen}");
    eprintln!("powql rw {probe:?}\n  fast:    {rw_fast}\n  generic: {rw_gen}");
    assert_eq!(
        ro_fast, ro_gen,
        "read-only PowQL path diverged after a SQL read"
    );
    assert_eq!(
        rw_fast, rw_gen,
        "read-write PowQL path diverged after a SQL read"
    );
}

/// How often do ordinary SQL spellings record a bogus template? For each SQL
/// point query below: run it through `execute_sql_readonly`, rebuild the text
/// with the bytes at the canonical literal span replaced by `42`, and send that
/// to the PowQL read path on a template engine and a generic engine.
#[test]
fn sql_readonly_template_span_sweep() {
    let tables = ["T", "Users", "orders", "Account"];
    let projections = ["*", "id", "name", "id, name", "name, id"];
    let tails = ["", ";", " ", " LIMIT 1", "\n"];
    let cols = ["id", "name"];
    let mut tried = 0;
    let mut diverged = Vec::new();
    for t in tables {
        let dir = tempfile::tempdir().unwrap();
        let mut fast = Engine::new(dir.path()).unwrap();
        let gdir = tempfile::tempdir().unwrap();
        let mut generic = Engine::new(gdir.path()).unwrap();
        generic.set_force_generic_path(true);
        for e in [&mut fast, &mut generic] {
            e.execute_powql(&format!(
                "type {t} {{ required unique id: int, unique name: str }}"
            ))
            .unwrap();
            for i in 0..100 {
                e.execute_powql(&format!(r#"insert {t} {{ id := {i}, name := "n{i}" }}"#))
                    .unwrap();
            }
        }
        for proj in projections {
            for col in cols {
                for kw in ["SELECT", "select"] {
                    for tail in tails {
                        let lit = if col == "id" {
                            "5".to_string()
                        } else {
                            "'n5'".to_string()
                        };
                        let sql = format!("{kw} {proj} FROM {t} WHERE {col} = {lit}{tail}");
                        let Ok(parsed) = powdb_query::sql::parse_sql_with_canonical(&sql) else {
                            continue;
                        };
                        let canon = parsed.canonical_powql;
                        let needle = if col == "id" { "= 5" } else { "= \"n5\"" };
                        let Some(at) = canon.find(needle) else {
                            continue;
                        };
                        let (s, e) = (at + 2, at + needle.len());
                        if fast.execute_sql_readonly(&sql).is_err() {
                            continue;
                        }
                        tried += 1;
                        if e > sql.len() || s == 0 {
                            continue;
                        }
                        let replacement = if col == "id" { "42" } else { "\"n42\"" };
                        let probe = format!("{}{}{}", &sql[..s], replacement, &sql[e..]);
                        let a = show(fast.execute_powql_readonly(&probe));
                        let b = show(generic.execute_powql_readonly(&probe));
                        if a != b {
                            diverged.push(format!("sql={sql:?} canonical={canon:?}\n    powql({probe:?}) fast={a} generic={b}"));
                        }
                    }
                }
            }
        }
    }
    eprintln!("tried {tried} SQL point reads, {} diverged", diverged.len());
    for d in &diverged {
        eprintln!("  {d}");
    }
    assert!(diverged.is_empty());
}
