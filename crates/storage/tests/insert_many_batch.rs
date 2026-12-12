//! `Catalog::insert_many` batches non-unique index maintenance once a batch
//! reaches 64 rows. With the WAL off, a row that spills to overflow pages
//! ends the batched prefix: it and the rows after it go through the regular
//! per-row `insert`. Every row and every index entry must land either way.
use powdb_storage::catalog::Catalog;
use powdb_storage::types::{ColumnDef, Schema, TypeId, Value};
use powdb_storage::wal::WalSyncMode;

fn schema() -> Schema {
    let col = |name: &str, type_id, required, position| ColumnDef {
        name: name.into(),
        type_id,
        required,
        position,
    };
    Schema {
        table_name: "T".into(),
        columns: vec![
            col("id", TypeId::Int, true, 0),
            col("g", TypeId::Int, true, 1),
            col("payload", TypeId::Str, false, 2),
        ],
    }
}

fn check(cat: &Catalog, rows: &[Vec<Value>]) {
    let tbl = cat.get_table("T").unwrap();
    assert_eq!(cat.scan("T").unwrap().count(), rows.len());
    for row in rows {
        let (_, found) = tbl
            .index_lookup("id", &row[0])
            .unwrap()
            .expect("unique id lookup finds every row");
        assert_eq!(&found, row);
    }
    for g in 0..7i64 {
        let want = rows.iter().filter(|r| r[1] == Value::Int(g)).count();
        assert_eq!(
            tbl.index_lookup_all("g", &Value::Int(g)).len(),
            want,
            "g = {g}"
        );
    }
}

#[test]
fn wal_off_insert_many_with_a_spill_row_maintains_every_index() {
    for spill_at in [0usize, 1, 50, 99] {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.set_wal_sync_mode(WalSyncMode::Off);
        cat.create_table(schema()).unwrap();
        cat.create_index_unique("T", "id", true).unwrap();
        cat.create_index("T", "g").unwrap();

        let rows: Vec<Vec<Value>> = (0..100i64)
            .map(|i| {
                let payload = if i as usize == spill_at {
                    "x".repeat(10_000)
                } else {
                    format!("row {i}")
                };
                vec![Value::Int(i), Value::Int(i % 7), Value::Str(payload)]
            })
            .collect();
        cat.insert_many("T", &rows).unwrap();
        check(&cat, &rows);
    }
}

#[test]
fn wal_off_insert_many_without_a_spill_row_maintains_every_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    cat.set_wal_sync_mode(WalSyncMode::Off);
    cat.create_table(schema()).unwrap();
    cat.create_index_unique("T", "id", true).unwrap();
    cat.create_index("T", "g").unwrap();
    let rows: Vec<Vec<Value>> = (0..100i64)
        .map(|i| {
            vec![
                Value::Int(i),
                Value::Int(i % 7),
                Value::Str(format!("r{i}")),
            ]
        })
        .collect();
    cat.insert_many("T", &rows).unwrap();
    check(&cat, &rows);
}

#[test]
fn logged_batch_matches_serial_heap_across_page_runs_and_spills() {
    let rows: Vec<_> = (0..320i64)
        .map(|i| {
            let len = if i == 135 { 12_000 } else { 500 };
            vec![
                Value::Int(i),
                Value::Int(i % 7),
                Value::Str("x".repeat(len)),
            ]
        })
        .collect();
    let write = |batch: bool| {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema()).unwrap();
        cat.create_index_unique("T", "id", true).unwrap();
        cat.create_index("T", "g").unwrap();
        cat.begin_transaction().unwrap();
        if batch {
            cat.insert_many("T", &rows).unwrap();
        } else {
            for row in &rows {
                cat.insert("T", row).unwrap();
            }
        }
        cat.commit_transaction().unwrap();
        check(&cat, &rows);
        drop(cat);
        let reopened = Catalog::open(dir.path()).unwrap();
        check(&reopened, &rows);
        std::fs::read(dir.path().join("T.heap")).unwrap()
    };
    let serial = write(false);
    let batch = write(true);
    assert_eq!(batch.len(), serial.len());
    assert!(batch == serial, "heap bytes diverged from serial inserts");
}
