//! ENG-9337: writes, index builds and probes must all use the same timestamp
//! key. Compare correlated and IN-subquery results with an unindexed twin.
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

/// Create the non-unique index before inserting any integer literals.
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
fn unique_datetime_exclusive_bounds_exclude_the_endpoint_after_literal_inserts() {
    let (_dir, mut e) = fresh();
    ex(
        &mut e,
        "type T { required id: int, required unique ts: datetime }",
    );
    for i in 1..=3 {
        ex(&mut e, &format!("insert T {{ id := {i}, ts := {i} }}"));
    }
    for (op, expected) in [(">", 3), ("<", 1)] {
        let q = format!("T filter .ts {op} 2 {{ .id }}");
        assert_eq!(ids_both(&mut e, &q), (vec![expected], vec![expected]));
    }
    ex(&mut e, "T filter .ts < 2 delete");
    let q = "T order .id { .id }";
    assert_eq!(ids_both(&mut e, q), (vec![2, 3], vec![2, 3]));
}

#[test]
fn datetime_keys_survive_mixed_writes_and_reopen() {
    let (dir, mut e) = datetime_fixture();
    ex(&mut e, "E filter .ts = 100 update { ts := 200 }");
    ex(&mut e, "E filter .ts = 300 delete");
    let check = |e: &Engine| {
        let table = e.catalog().get_table("E").unwrap();
        let index = table.index("ts").unwrap();
        assert_eq!(index.stats().total_entries, 2);
        assert_eq!(index.stats().distinct_keys, 1);
        assert_eq!(index.lookup_prefix(&Value::DateTime(200)).len(), 2);
        assert!(index.lookup_prefix(&Value::Int(200)).is_empty());
        let key = Value::Int(200);
        let (slot, _, _) = table.indexed_col_slot("ts").unwrap();
        assert!(table.index_lookup("ts", &key).unwrap().is_some());
        assert_eq!(table.index_lookup_all("ts", &key).len(), 2);
        assert_eq!(table.index_lookup_all_by_slot(slot, &key).len(), 2);
        assert!(table.index_is_hot_by_slot(slot, &key));
        let catalog = e.catalog();
        assert_eq!(catalog.index_key_count_capped("E", "ts", &key, 10), Some(2));
        assert_eq!(
            catalog
                .index_key_estimate_bounded("E", "ts", &key, 10)
                .unwrap()
                .estimated_rows,
            2
        );
        let bound = Some((&key, true));
        assert_eq!(
            catalog
                .index_range_estimate_bounded("E", "ts", bound, bound, 10)
                .unwrap()
                .estimated_rows,
            2
        );
    };
    check(&e);
    e.catalog_mut().checkpoint().unwrap();
    drop(e);
    check(&Engine::new(dir.path()).unwrap());
}

#[test]
fn legacy_mixed_datetime_index_rebuilds_without_writing_readonly_snapshots() {
    let (dir, mut e) = datetime_fixture();
    let table = e.catalog_mut().get_table_mut("E").unwrap();
    let rid = table.scan().next().unwrap().unwrap().0;
    let index = table.index_mut("ts").unwrap();
    // Model a v0.30 index containing both a live integer key and a dangling
    // one from a previous update. Re-tagging the latter would duplicate a row.
    index.delete_non_unique(&Value::DateTime(100), rid);
    index.insert_non_unique(Value::Int(100), rid);
    index.insert_non_unique(Value::Int(999), rid);
    e.catalog_mut().checkpoint().unwrap();
    drop(e);
    let path = dir.path().join("E_ts.idx");
    let original = std::fs::read(&path).unwrap();
    let check = |e: &Engine| {
        let index = e.catalog().get_table("E").unwrap().index("ts").unwrap();
        assert_eq!(index.stats().total_entries, 3);
        assert_eq!(index.lookup_prefix(&Value::DateTime(100)), [rid]);
        let q = "E order .ts desc limit 2 { .id }";
        assert_eq!(to_ids(q, e.execute_powql_readonly(q)), [3, 2]);
    };
    check(&Engine::open_read_only(dir.path()).unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    check(&Engine::new(dir.path()).unwrap());
    let saved = powdb_storage::btree::BTree::load(&path).unwrap();
    assert_eq!(saved.stats().total_entries, 3);
    assert_eq!(saved.lookup_prefix(&Value::DateTime(100)), [rid]);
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

/// Row 4 predates the index. Rows 1 to 3 and 5 were inserted after it;
/// row 5 spills its body to an overflow page.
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
