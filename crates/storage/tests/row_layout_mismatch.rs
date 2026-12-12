//! ENG-9355: a stored row that does not fit its table's column layout is a
//! `CorruptData` error, never a panic.
//!
//! The row decoder sliced its offsets without bounds checks. A row written
//! under one layout and read under another (the catalog and the heap
//! disagreeing about a table's columns) indexed past the end of the row, and
//! under the release profile's `panic = "abort"` that killed the server on
//! every read of the table. The v0.31 durability gate hit it twice: a power
//! loss between an ALTER's heap swap and its catalog record, and a v0.30.0 log
//! holding a refused `add required` column (gate findings F1 and F2).
//!
//! These tests build exactly that state, rows of the old layout opened under
//! a schema with one more column, and check every read path the table offers.

use powdb_storage::error::{StorageError, StorageErrorKind};
use powdb_storage::row::{decode_column, decode_row, encode_row, raw_stub, RowLayout};
use powdb_storage::table::Table;
use powdb_storage::types::{ColumnDef, RowId, Schema, TypeId, Value};

fn column(name: &str, type_id: TypeId, position: u16, required: bool) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        type_id,
        position,
        required,
    }
}

/// `T { id: int, note: str, n: int }`: the layout the rows were written in.
fn written_schema() -> Schema {
    Schema {
        table_name: "T".into(),
        columns: vec![
            column("id", TypeId::Int, 0, true),
            column("note", TypeId::Str, 1, false),
            column("n", TypeId::Int, 2, false),
        ],
    }
}

/// The same table after `alter T add required x: int` reached the catalog
/// but not the rows (gate finding F2's shape).
fn catalog_schema() -> Schema {
    let mut schema = written_schema();
    schema.columns.push(column("x", TypeId::Int, 3, true));
    schema
}

/// Notes of different lengths so the misread offsets land both short of and
/// beyond the row: an empty note, a short one and one longer than the new
/// fixed region.
const NOTES: [&str; 3] = ["", "a", "a note long enough to misread"];

fn write_rows(dir: &std::path::Path) -> Vec<RowId> {
    let mut table = Table::create(written_schema(), dir).unwrap();
    NOTES
        .iter()
        .enumerate()
        .map(|(i, note)| {
            table
                .insert(&vec![
                    Value::Int(i as i64),
                    Value::Str((*note).into()),
                    Value::Int(i as i64 * 10),
                ])
                .unwrap()
        })
        .collect()
}

fn assert_corrupt(result: std::io::Result<impl std::fmt::Debug>, what: &str) {
    match result {
        Ok(value) => panic!("{what}: a row that does not fit the layout decoded as {value:?}"),
        Err(err) => assert_eq!(
            StorageError::kind_of_io_error(&err),
            Some(StorageErrorKind::CorruptData),
            "{what}: {err}"
        ),
    }
}

#[test]
fn rows_written_under_another_layout_are_corrupt_data_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let rids = write_rows(dir.path());

    let mut table = Table::open(catalog_schema(), dir.path()).unwrap();
    for &rid in &rids {
        assert_corrupt(table.get(rid), "get");
        assert_corrupt(table.get_projected(rid, &[1]), "get_projected note");
        // `x` alone may land inside a long row's bytes and misread: a
        // single fixed column has nothing to check it against. It must not
        // panic either way.
        let _ = table.get_projected(rid, &[3]);
    }
    assert_corrupt(table.get_many(&rids, 4), "get_many");
    assert_corrupt(
        table.get_many_projected(&rids, &[1, 3], 4),
        "get_many_projected",
    );
    assert_corrupt(
        table.scan().collect::<std::io::Result<Vec<_>>>(),
        "full scan",
    );
    // Building an index decodes the column from every row.
    assert_corrupt(
        table
            .create_index("note", dir.path())
            .map(|()| "index built"),
        "create_index",
    );
}

/// Decoding a mismatched row directly: every decoder entry point refuses it
/// with the typed error, and the refusal converts to `CorruptData`.
#[test]
fn row_decoders_refuse_a_row_of_another_layout() {
    let written = written_schema();
    let catalog = catalog_schema();
    let layout = RowLayout::new(&catalog);
    for note in NOTES {
        let bytes = encode_row(
            &written,
            &[Value::Int(7), Value::Str(note.into()), Value::Int(70)],
        );
        let err = decode_row(&catalog, &bytes).expect_err("decode_row");
        let io: std::io::Error = err.into();
        assert_eq!(
            StorageError::kind_of_io_error(&io),
            Some(StorageErrorKind::CorruptData),
            "{io}"
        );
        for col in 0..catalog.columns.len() {
            // A fixed column inside the row's bytes may still decode (to a
            // misread value); what must never happen is a panic. The var
            // column and the new fixed column lie past the row's real data.
            let _ = decode_column(&catalog, &layout, &bytes, col);
        }
        assert!(
            decode_column(&catalog, &layout, &bytes, 1).is_err(),
            "note {note:?}"
        );
        assert_eq!(
            raw_stub(&catalog, &layout, &bytes, 1),
            Ok(None),
            "v1 row has no stubs"
        );
    }
}
