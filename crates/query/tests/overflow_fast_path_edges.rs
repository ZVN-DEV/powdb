//! Edge cases for the overflow-table fast paths: a spilled row whose fixed
//! column is null, deleted spilled rows, a table emptied after it spilled,
//! top-N null ordering and ties across inline and spilled rows, and an
//! indexed projection wide enough to take the batched page read.
//!
//! Every case is compared with the forced generic path and with the readonly
//! surface. Values are also asserted directly, so a shared mistake in both
//! paths still fails.

use powdb_query::executor::Engine;
use powdb_query::result::QueryResult;
use powdb_storage::types::Value;

const LARGE_LEN: usize = 70_000;

fn result_value(result: QueryResult) -> Result<Value, Vec<Vec<Value>>> {
    match result {
        QueryResult::Scalar(value) => Ok(value),
        QueryResult::Rows { rows, .. } => Err(rows),
        other => panic!("expected scalar or rows, got {other:?}"),
    }
}

fn run_all(engine: &mut Engine, query: &str) -> Result<Value, Vec<Vec<Value>>> {
    engine.set_force_generic_path(true);
    let generic = result_value(engine.execute_powql(query).unwrap());
    engine.set_force_generic_path(false);
    let fast = result_value(engine.execute_powql(query).unwrap());
    let readonly = result_value(engine.execute_powql_readonly(query).unwrap());
    assert_eq!(fast, generic, "{query}: fast vs generic");
    assert_eq!(readonly, generic, "{query}: readonly vs generic");
    fast
}

fn scalar(engine: &mut Engine, query: &str) -> Value {
    run_all(engine, query).unwrap_or_else(|rows| panic!("{query}: expected scalar, got {rows:?}"))
}

fn rows(engine: &mut Engine, query: &str) -> Vec<Vec<Value>> {
    match run_all(engine, query) {
        Err(rows) => rows,
        Ok(value) => panic!("{query}: expected rows, got {value:?}"),
    }
}

fn insert(engine: &mut Engine, row: Vec<Value>) {
    engine
        .catalog_mut()
        .get_table_mut("T")
        .unwrap()
        .insert(&row)
        .unwrap();
}

fn big(byte: u8) -> Value {
    Value::Bytes(vec![byte; LARGE_LEN])
}

/// Rows, in insert order:
/// - id 1, score 1.5, spilled
/// - id null, score null, spilled
/// - id 2, score null, inline
/// - id 2, score 4.0, spilled (ties with the inline id 2)
/// - id null, score -1.0, inline
fn seed() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql("type T { id: int, score: float, payload: bytes }")
        .unwrap();
    insert(
        &mut engine,
        vec![Value::Int(1), Value::Float(1.5), big(0x11)],
    );
    insert(&mut engine, vec![Value::Empty, Value::Empty, big(0x22)]);
    insert(
        &mut engine,
        vec![Value::Int(2), Value::Empty, Value::Bytes(b"two".to_vec())],
    );
    insert(
        &mut engine,
        vec![Value::Int(2), Value::Float(4.0), big(0x33)],
    );
    insert(
        &mut engine,
        vec![
            Value::Empty,
            Value::Float(-1.0),
            Value::Bytes(b"n".to_vec()),
        ],
    );
    assert!(engine.catalog().table_has_overflow("T"));
    (dir, engine)
}

#[test]
fn aggregates_skip_nulls_inside_spilled_rows() {
    let (_dir, mut engine) = seed();
    assert_eq!(scalar(&mut engine, "count(T)"), Value::Int(5));
    assert_eq!(scalar(&mut engine, "count(T { .id })"), Value::Int(3));
    assert_eq!(scalar(&mut engine, "sum(T { .id })"), Value::Int(5));
    assert_eq!(scalar(&mut engine, "min(T { .id })"), Value::Int(1));
    assert_eq!(scalar(&mut engine, "max(T { .id })"), Value::Int(2));
    assert_eq!(scalar(&mut engine, "sum(T { .score })"), Value::Float(4.5));
    assert_eq!(scalar(&mut engine, "avg(T { .score })"), Value::Float(1.5));
    assert_eq!(scalar(&mut engine, "min(T { .score })"), Value::Float(-1.0));
    assert_eq!(scalar(&mut engine, "max(T { .score })"), Value::Float(4.0));
    assert_eq!(
        scalar(&mut engine, "count(T filter .id = 2)"),
        Value::Int(2)
    );
    assert_eq!(
        scalar(&mut engine, "sum(T filter .id = 2 { .score })"),
        Value::Float(4.0)
    );
    assert_eq!(
        scalar(&mut engine, "count(T filter .score > 100.0)"),
        Value::Int(0)
    );
    assert_eq!(
        scalar(&mut engine, "sum(T filter .score > 100.0 { .id })"),
        Value::Empty
    );
}

#[test]
fn deleted_spilled_rows_are_not_counted_and_an_emptied_table_is_empty() {
    let (_dir, mut engine) = seed();
    engine.execute_powql("T filter .id = 1 delete").unwrap();
    assert!(engine.catalog().table_has_overflow("T"));
    assert_eq!(scalar(&mut engine, "count(T)"), Value::Int(4));
    assert_eq!(scalar(&mut engine, "sum(T { .id })"), Value::Int(4));
    assert_eq!(scalar(&mut engine, "min(T { .score })"), Value::Float(-1.0));

    engine.execute_powql("T delete").unwrap();
    assert!(
        engine.catalog().table_has_overflow("T"),
        "the overflow flag outlives the rows, so the fast paths still run"
    );
    assert_eq!(scalar(&mut engine, "count(T)"), Value::Int(0));
    assert_eq!(scalar(&mut engine, "count(T { .id })"), Value::Int(0));
    assert_eq!(scalar(&mut engine, "sum(T { .id })"), Value::Empty);
    assert_eq!(scalar(&mut engine, "avg(T { .score })"), Value::Empty);
    assert_eq!(scalar(&mut engine, "max(T { .score })"), Value::Empty);
    assert!(rows(&mut engine, "T order .id limit 3 { .id }").is_empty());
    assert!(rows(&mut engine, "T limit 3 { .payload }").is_empty());
}

#[test]
fn top_n_orders_nulls_last_and_keeps_ties_in_scan_order() {
    let (_dir, mut engine) = seed();
    let ids =
        |rows: Vec<Vec<Value>>| -> Vec<Value> { rows.into_iter().map(|r| r[0].clone()).collect() };

    // Ascending: 1, then the two id-2 rows in insert order, then nulls.
    let asc = rows(&mut engine, "T order .id limit 5 { .id, .score }");
    assert_eq!(
        asc,
        vec![
            vec![Value::Int(1), Value::Float(1.5)],
            vec![Value::Int(2), Value::Empty],
            vec![Value::Int(2), Value::Float(4.0)],
            vec![Value::Empty, Value::Empty],
            vec![Value::Empty, Value::Float(-1.0)],
        ]
    );
    // Descending keeps tie order and still puts nulls last.
    let desc = rows(&mut engine, "T order .id desc limit 4 { .id, .score }");
    assert_eq!(
        desc,
        vec![
            vec![Value::Int(2), Value::Empty],
            vec![Value::Int(2), Value::Float(4.0)],
            vec![Value::Int(1), Value::Float(1.5)],
            vec![Value::Empty, Value::Empty],
        ]
    );
    // A limit that cuts through the tie keeps the first-scanned row.
    assert_eq!(
        ids(rows(
            &mut engine,
            "T order .id desc limit 1 { .id, .score }"
        )),
        vec![Value::Int(2)]
    );
    assert_eq!(
        rows(&mut engine, "T order .id desc limit 1 { .score }"),
        vec![vec![Value::Empty]]
    );
    // Float key with nulls, projecting a spilled column of the winner.
    let by_score = rows(&mut engine, "T order .score desc limit 2 { .id, .payload }");
    assert_eq!(
        by_score,
        vec![
            vec![Value::Int(2), big(0x33)],
            vec![Value::Int(1), big(0x11)],
        ]
    );
}

#[test]
fn projected_scans_return_spilled_and_inline_values() {
    let (_dir, mut engine) = seed();
    let all = rows(&mut engine, "T { .id, .payload }");
    assert_eq!(all.len(), 5);
    assert_eq!(all[1], vec![Value::Empty, big(0x22)]);
    assert_eq!(all[2], vec![Value::Int(2), Value::Bytes(b"two".to_vec())]);
    assert_eq!(
        rows(&mut engine, "T filter .id = 2 limit 5 { .payload, .id }"),
        vec![
            vec![Value::Bytes(b"two".to_vec()), Value::Int(2)],
            vec![big(0x33), Value::Int(2)],
        ]
    );
}

/// Enough matching rows on enough pages that the index projection takes
/// `get_many_projected` with more than one reader thread.
#[test]
fn wide_indexed_projection_over_spilled_rows_matches_generic() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql("type T { id: int, k: int, payload: bytes }")
        .unwrap();
    for id in 0..400_i64 {
        let payload = if id % 7 == 0 {
            big((id % 251) as u8)
        } else {
            Value::Bytes(vec![(id % 251) as u8; 300])
        };
        insert(
            &mut engine,
            vec![Value::Int(id), Value::Int(id % 3), payload],
        );
    }
    engine.execute_powql("alter T add index .k").unwrap();
    // Flush and reopen so the row pages are on disk, not in the hot page or
    // the dirty buffer, which `HeapFile::get_many` serves without the batch.
    engine.catalog_mut().checkpoint().unwrap();
    drop(engine);
    let mut engine = Engine::new(dir.path()).unwrap();
    assert!(engine.catalog().table_has_overflow("T"));
    let table = engine.catalog().get_table("T").unwrap();
    let pages: std::collections::BTreeSet<u32> = table
        .index_lookup_all("k", &Value::Int(1))
        .iter()
        .map(|rid| rid.page_id)
        .collect();
    assert!(
        pages.len() >= powdb_storage::heap::MIN_PARALLEL_PAGES,
        "the batch needs {} disk pages to use reader threads, got {}",
        powdb_storage::heap::MIN_PARALLEL_PAGES,
        pages.len()
    );

    // Cached pages are read on the calling thread. Reads that look cold send
    // the rest of the batch to the reader threads. Both must agree.
    for cold in [false, true] {
        powdb_storage::heap::testing::treat_page_reads_as_cold(cold);
        let ids = rows(&mut engine, "T filter .k = 1 { .id }");
        let expected: Vec<Vec<Value>> = (0..400_i64)
            .filter(|id| id % 3 == 1)
            .map(|id| vec![Value::Int(id)])
            .collect();
        let mut sorted = ids.clone();
        sorted.sort_by_key(|row| match row[0] {
            Value::Int(id) => id,
            _ => unreachable!(),
        });
        assert_eq!(sorted, expected, "cold reads {cold}");

        let with_payload = rows(&mut engine, "T filter .k = 1 { .id, .payload }");
        assert_eq!(with_payload.len(), expected.len(), "cold reads {cold}");
        for row in with_payload {
            let Value::Int(id) = row[0] else {
                panic!("id column");
            };
            let want = if id % 7 == 0 {
                big((id % 251) as u8)
            } else {
                Value::Bytes(vec![(id % 251) as u8; 300])
            };
            assert_eq!(row[1], want, "payload for id {id}, cold reads {cold}");
        }
    }
    powdb_storage::heap::testing::treat_page_reads_as_cold(false);
}

/// `T { id, payload }` with two rows: id 1 with a spilled payload whose
/// chain is rewritten to a short chunk (every page still passes its CRC, the
/// chain length does not match the stub), and id 2 inline.
fn seed_bad_chain() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path()).unwrap();
    engine
        .execute_powql("type T { id: int, payload: bytes }")
        .unwrap();
    insert(&mut engine, vec![Value::Int(1), big(0xAB)]);
    insert(
        &mut engine,
        vec![Value::Int(2), Value::Bytes(b"hi".to_vec())],
    );
    let table = engine.catalog_mut().get_table_mut("T").unwrap();
    let rid = table.heap.scan().next().unwrap().unwrap().0;
    let raw = table.heap.get(rid).unwrap().unwrap();
    let stub = powdb_storage::row::raw_stub(table.schema(), table.row_layout(), &raw, 1)
        .unwrap()
        .expect("payload must be spilled");
    table
        .heap
        .write_overflow_page(
            stub.first_page,
            powdb_storage::page::OVERFLOW_CHAIN_END,
            b"corrupt",
            0,
        )
        .unwrap();
    (dir, engine)
}

/// A chain whose pages pass their checksums but whose content is wrong. The
/// generic scan used to turn every column of that row into Empty, so `sum`
/// dropped the row and a top-N ranked it as null. The fast paths read the
/// fixed columns from the row itself and fail only when the chain is
/// projected.
#[test]
fn a_bad_chain_with_valid_page_checksums_does_not_blank_the_row() {
    let (_dir, mut engine) = seed_bad_chain();

    for query_result in [
        engine.execute_powql("sum(T { .id })"),
        engine.execute_powql_readonly("sum(T { .id })"),
    ] {
        assert_eq!(result_value(query_result.unwrap()), Ok(Value::Int(3)));
    }
    for query_result in [
        engine.execute_powql("T order .id limit 1 { .id }"),
        engine.execute_powql_readonly("T order .id limit 1 { .id }"),
    ] {
        assert_eq!(
            result_value(query_result.unwrap()),
            Err(vec![vec![Value::Int(1)]])
        );
    }
    for query_result in [
        engine.execute_powql("T { .id }"),
        engine.execute_powql_readonly("T { .id }"),
    ] {
        assert_eq!(
            result_value(query_result.unwrap()),
            Err(vec![vec![Value::Int(1)], vec![Value::Int(2)]])
        );
    }
    for query_result in [
        engine.execute_powql("T { .id, .payload }"),
        engine.execute_powql_readonly("T { .id, .payload }"),
    ] {
        let error = query_result.expect_err("a projected bad chain must error, not read as empty");
        assert!(error.to_string().contains("overflow"), "{error}");
    }
}

/// ENG-9328: the same bad chain must fail every read that decodes the whole
/// row, never come back as a row of Empty cells. That covers a full scan, an
/// unprojected filter or sort, the forced generic path (which materializes
/// every column, so it reads the chain even for `sum(T { .id })`), and the
/// storage-level scan and raw visitors underneath them.
#[test]
fn a_bad_chain_fails_full_row_scans_instead_of_reading_as_empty() {
    let (_dir, mut engine) = seed_bad_chain();

    for query in ["T", "T filter .id > 0", "T order .id", "T filter .id = 1"] {
        for query_result in [
            engine.execute_powql(query),
            engine.execute_powql_readonly(query),
        ] {
            let error = query_result
                .expect_err("a full-row read of a bad chain must error, not read as empty");
            assert!(error.to_string().contains("overflow"), "{query}: {error}");
        }
    }

    engine.set_force_generic_path(true);
    for query in ["sum(T { .id })", "T { .id }", "count(T filter .id > 0)"] {
        let error = engine
            .execute_powql(query)
            .expect_err("the generic path decodes every column, so it must error");
        assert!(error.to_string().contains("overflow"), "{query}: {error}");
    }
    engine.set_force_generic_path(false);

    let table = engine.catalog().get_table("T").unwrap();
    let scanned: Vec<_> = table.scan().collect();
    assert_eq!(scanned.len(), 2, "one item per live row");
    let error = scanned
        .iter()
        .find_map(|item| item.as_ref().err())
        .expect("the bad chain is an Err item, not a row of Empty cells");
    assert!(error.to_string().contains("overflow"), "{error}");
    assert!(
        scanned
            .iter()
            .filter_map(|item| item.as_ref().ok())
            .all(|(_, row)| row.iter().all(|value| !value.is_empty())),
        "no row comes back blanked"
    );

    let mut visited = 0;
    let error = table
        .for_each_row_raw(|_, _| visited += 1)
        .expect_err("the raw visitor must not skip a bad chain");
    assert!(error.to_string().contains("overflow"), "{error}");
    let error = table
        .try_for_each_row_raw(|_, _| std::ops::ControlFlow::Continue(()))
        .expect_err("the early-exit raw visitor must not skip a bad chain");
    assert!(error.to_string().contains("overflow"), "{error}");
}
