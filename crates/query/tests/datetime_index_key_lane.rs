//! A non-unique `datetime` index can hold one row under an Int-tagged key and
//! another under a DateTime-tagged key (ENG-9337): `coerce_value` keeps the
//! `Value::Int` a PowQL integer literal writes, while `alter ... add index`
//! keys every existing row from the `Value::DateTime` it decodes. A probe built
//! from a DateTime-typed key searches only the DateTime lane.
//!
//! Correlated subqueries carry an outer `datetime` as `Expr::ValueLit`, and a
//! materialized IN-subquery list does too. Those keys must not become index
//! probes (equality, range or IN-list) on a non-unique `datetime` index, or the
//! Int-lane rows silently drop out. Every query here runs against an indexed
//! table and an identical unindexed twin; the twin's scan is the reference.
//! Review PR #295, query finding F1.
#![cfg(feature = "testing")]

use powdb_query::executor::Engine;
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

fn to_ids(q: &str, r: Result<QueryResult, QueryError>) -> Vec<i64> {
    match r.unwrap_or_else(|err| panic!("{q}: {err}")) {
        QueryResult::Rows { rows, .. } => rows
            .into_iter()
            .map(|r| match r[0] {
                Value::Int(i) => i,
                ref v => panic!("{q}: {v:?}"),
            })
            .collect(),
        other => panic!("{q}: {other:?}"),
    }
}

/// Runs `q` on the mutable path and the read-only path and returns both.
fn ids_both(e: &mut Engine, q: &str) -> (Vec<i64>, Vec<i64>) {
    let m = to_ids(q, e.execute_powql(q));
    let r = to_ids(q, e.execute_powql_readonly(q));
    (m, r)
}

fn sorted(mut v: Vec<i64>) -> Vec<i64> {
    v.sort_unstable();
    v
}

/// A non-unique datetime index created BEFORE the rows, so the rows written
/// with integer literals sit under Int-tagged keys.
fn datetime_fixture() -> (tempfile::TempDir, Engine) {
    let (d, mut e) = fresh();
    ex(
        &mut e,
        "type E { required id: int, required ts: datetime, k: int }",
    );
    ex(&mut e, "alter E add index .ts");
    ex(&mut e, "insert E { id := 1, ts := 100, k := 1 }");
    ex(&mut e, "insert E { id := 2, ts := 200, k := 1 }");
    ex(&mut e, "insert E { id := 3, ts := 300, k := 1 }");
    ex(&mut e, "type F { required id: int, required ts: datetime }");
    ex(&mut e, "insert F { id := 10, ts := 100 }");
    ex(&mut e, "insert F { id := 20, ts := 250 }");
    ex(&mut e, "insert F { id := 30, ts := 50 }");
    (d, e)
}

#[test]
fn correlated_exists_eq_on_datetime_index() {
    let (_d, mut e) = datetime_fixture();
    let q = "F as f filter exists(E as e filter e.ts = f.ts) { f.id }";
    assert_eq!(ids_both(&mut e, q), (vec![10], vec![10]));
}

#[test]
fn correlated_exists_eq_unaliased_inner() {
    let (_d, mut e) = datetime_fixture();
    // The outer column has a different name, so the bare inner `.ts` is not
    // ambiguous.
    ex(
        &mut e,
        "type G { required gid: int, required gts: datetime }",
    );
    ex(&mut e, "insert G { gid := 10, gts := 100 }");
    ex(&mut e, "insert G { gid := 20, gts := 250 }");
    let q = "G as g filter exists(E filter .ts = g.gts and .k = 1) { g.gid }";
    assert_eq!(ids_both(&mut e, q), (vec![10], vec![10]));
}

#[test]
fn correlated_not_exists_on_datetime_index() {
    let (_d, mut e) = datetime_fixture();
    let q = "F as f filter not exists(E as e filter e.ts = f.ts) { f.id }";
    assert_eq!(ids_both(&mut e, q), (vec![20, 30], vec![20, 30]));
}

#[test]
fn correlated_exists_range_on_datetime_index() {
    let (_d, mut e) = datetime_fixture();
    let q = "F as f filter exists(E as e filter e.ts > f.ts) { f.id }";
    assert_eq!(ids_both(&mut e, q), (vec![10, 20, 30], vec![10, 20, 30]));
    let q = "F as f filter exists(E as e filter e.ts >= f.ts) { f.id }";
    assert_eq!(ids_both(&mut e, q), (vec![10, 20, 30], vec![10, 20, 30]));
}

/// `E` (indexed on `.ts`) and `EN` (no index) hold the same rows. Row 4 was
/// written before the index existed, so the index keys it in the DateTime
/// lane; rows 1 to 3 and 5 were written after, in the Int lane. Row 5 spills
/// its body to an overflow page, so `E` is an overflow table.
fn mixed_lane_fixture() -> (tempfile::TempDir, Engine) {
    let (d, mut e) = fresh();
    let big = "B".repeat(6000);
    for t in ["E", "EN"] {
        ex(
            &mut e,
            &format!("type {t} {{ required id: int, required ts: datetime, k: int, body: str }}"),
        );
        ex(
            &mut e,
            &format!("insert {t} {{ id := 4, ts := 400, k := 1, body := \"b\" }}"),
        );
    }
    ex(&mut e, "alter E add index .ts");
    for t in ["E", "EN"] {
        for (id, ts) in [(1, 100), (2, 200), (3, 300)] {
            ex(
                &mut e,
                &format!("insert {t} {{ id := {id}, ts := {ts}, k := 1, body := \"b\" }}"),
            );
        }
        ex(
            &mut e,
            &format!("insert {t} {{ id := 5, ts := 500, k := 2, body := \"{big}\" }}"),
        );
    }
    ex(&mut e, "type F { required id: int, required ts: datetime }");
    for (id, ts) in [(10, 100), (20, 250), (30, 50), (40, 400), (50, 500)] {
        ex(&mut e, &format!("insert F {{ id := {id}, ts := {ts} }}"));
    }
    ex(
        &mut e,
        "type G { required gid: int, required gts: datetime, gk: int }",
    );
    for (gid, gts, gk) in [(1, 100, 1), (2, 400, 1), (3, 500, 1), (4, 200, 2)] {
        ex(
            &mut e,
            &format!("insert G {{ gid := {gid}, gts := {gts}, gk := {gk} }}"),
        );
    }
    (d, e)
}

/// Runs the query against the indexed `E` and the unindexed `EN` on both
/// execution paths and requires the same row set everywhere.
fn assert_matches_unindexed(e: &mut Engine, template: &str) {
    let indexed = template.replace("{T}", "E");
    let reference = template.replace("{T}", "EN");
    let (rm, rr) = ids_both(e, &reference);
    let (rm, rr) = (sorted(rm), sorted(rr));
    assert_eq!(rm, rr, "reference paths disagree: {reference}");
    let (im, ir) = ids_both(e, &indexed);
    assert_eq!(sorted(im), rm, "mutable path: {indexed}");
    assert_eq!(sorted(ir), rm, "read-only path: {indexed}");
}

#[test]
fn mixed_lane_correlated_predicates_match_the_scan() {
    let (_d, mut e) = mixed_lane_fixture();
    for template in [
        "F as f filter exists({T} as e filter e.ts = f.ts) { f.id }",
        "F as f filter not exists({T} as e filter e.ts = f.ts) { f.id }",
        "F as f filter exists({T} as e filter e.ts > f.ts) { f.id }",
        "F as f filter exists({T} as e filter e.ts >= f.ts) { f.id }",
        "F as f filter exists({T} as e filter e.ts < f.ts) { f.id }",
        "F as f filter exists({T} as e filter e.ts <= f.ts) { f.id }",
        "F as f filter exists({T} as e filter e.ts = f.ts and e.k = 1) { f.id }",
        "G as g filter exists({T} filter .ts = g.gts) { g.gid }",
        "G as g filter exists({T} filter .ts >= g.gts and .k = 1) { g.gid }",
    ] {
        assert_matches_unindexed(&mut e, template);
    }
}

#[test]
fn mixed_lane_datetime_in_lists_match_the_scan() {
    let (_d, mut e) = mixed_lane_fixture();
    // PowQL has no correlated IN-list spelling (`in (f.ts)` parses as a
    // subquery), so the datetime keys here come from a materialized
    // IN-subquery. `E` has an overflow row, which main never probed.
    for template in [
        "{T} filter .ts in (G filter .gk = 1 { .gts }) { .id }",
        "{T} as e filter e.ts in (G filter .gk = 1 { .gts }) { e.id }",
        "{T} filter .k = 1 and .ts in (G filter .gk = 1 { .gts }) { .id }",
    ] {
        assert_matches_unindexed(&mut e, template);
    }
}

#[test]
fn unique_datetime_index_correlation_still_matches_the_scan() {
    let (_d, mut e) = fresh();
    for t in ["E", "EN"] {
        ex(
            &mut e,
            &format!("type {t} {{ required id: int, required ts: datetime }}"),
        );
        ex(&mut e, &format!("insert {t} {{ id := 4, ts := 400 }}"));
    }
    e.catalog_mut()
        .create_index_unique("E", "ts", true)
        .unwrap();
    for t in ["E", "EN"] {
        ex(&mut e, &format!("insert {t} {{ id := 1, ts := 100 }}"));
    }
    ex(&mut e, "type F { required id: int, required ts: datetime }");
    for (id, ts) in [(10, 100), (20, 250), (40, 400)] {
        ex(&mut e, &format!("insert F {{ id := {id}, ts := {ts} }}"));
    }
    for template in [
        "F as f filter exists({T} as e filter e.ts = f.ts) { f.id }",
        "F as f filter exists({T} as e filter e.ts > f.ts) { f.id }",
    ] {
        assert_matches_unindexed(&mut e, template);
    }
}
