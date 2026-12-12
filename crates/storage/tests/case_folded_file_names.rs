//! ENG-9351: on a case-insensitive file system (APFS, the macOS default, and
//! Windows) `T.heap` and `t.heap` are one file. Creating table `t` next to `T`
//! truncated `T`'s heap, and after a reopen `T` had no rows. Index files
//! (`<table>_<column>.idx`) collide the same way. Creating a table or an
//! index whose file name matches an existing one in any letter case is now
//! refused on every platform, so a data directory stays portable between
//! Linux and macOS. The file naming itself is unchanged.

use powdb_storage::catalog::Catalog;
use powdb_storage::types::{ColumnDef, Schema, TypeId, Value};

fn col(name: &str, position: u16) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        type_id: TypeId::Int,
        required: false,
        position,
    }
}

fn schema(table: &str, columns: &[&str]) -> Schema {
    Schema {
        table_name: table.into(),
        columns: columns
            .iter()
            .enumerate()
            .map(|(at, name)| col(name, at as u16))
            .collect(),
    }
}

fn row_count(cat: &Catalog, table: &str) -> usize {
    cat.scan(table).unwrap().count()
}

fn assert_mentions(message: &str, expected: &[&str]) {
    for want in expected {
        assert!(message.contains(want), "{want:?} missing from: {message}");
    }
}

#[test]
fn a_table_whose_name_differs_only_in_case_is_refused_and_takes_nothing_over() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema("T", &["id"])).unwrap();
        for id in 0..3 {
            cat.insert("T", &vec![Value::Int(id)]).unwrap();
        }
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();

        for name in ["t", "T"] {
            let error = cat
                .create_table(schema(name, &["id"]))
                .expect_err("a second table on T.heap must be refused");
            let message = error.to_string();
            if name == "T" {
                assert_mentions(&message, &["'T' already exists"]);
            } else {
                assert_mentions(
                    &message,
                    &[
                        "cannot create table 't'",
                        "'t.heap'",
                        "'T.heap'",
                        "letter case",
                    ],
                );
            }
        }
        assert_eq!(cat.table_file_conflict("t"), Some("T"));
        assert_eq!(cat.table_file_conflict("T"), None);
        assert!(cat.schema("t").is_none());
        assert_eq!(row_count(&cat, "T"), 3, "the live T lost its rows");
    }
    let files: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".heap"))
        .collect();
    assert_eq!(files, vec!["T.heap".to_string()]);
    let cat = Catalog::open(dir.path()).unwrap();
    assert_eq!(row_count(&cat, "T"), 3, "T lost its rows across a reopen");
    assert!(cat.schema("t").is_none());
}

#[test]
fn an_index_whose_file_differs_only_in_case_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    // Two columns of one table: T_A.idx and T_a.idx.
    cat.create_table(schema("T", &["A", "a"])).unwrap();
    cat.create_index_unique("T", "A", true).unwrap();
    for unique in [true, false] {
        let message = cat
            .create_index_unique("T", "a", unique)
            .expect_err("T_a.idx is T_A.idx on macOS")
            .to_string();
        assert_mentions(
            &message,
            &[
                "cannot create an index on 'T.a'",
                "'T_a.idx'",
                "'T_A.idx'",
                "'T.A'",
                "letter case",
            ],
        );
    }
    assert!(!cat.has_index("T", "a"));
    // Re-adding the index that owns the file is still a no-op.
    cat.create_index("T", "A").unwrap();

    // Two tables: a_B_c.idx and a_b_c.idx.
    cat.create_table(schema("a", &["B_c"])).unwrap();
    cat.create_table(schema("a_b", &["c"])).unwrap();
    cat.create_index("a", "B_c").unwrap();
    assert_eq!(
        cat.column_index_file_conflict("a_b", "c"),
        Some(("a".to_string(), "B_c".to_string()))
    );
    let message = cat
        .create_index_unique("a_b", "c", true)
        .expect_err("a_b_c.idx is a_B_c.idx on macOS")
        .to_string();
    assert_mentions(&message, &["'a_b_c.idx'", "'a_B_c.idx'", "'a.B_c'"]);
    assert!(!cat.has_index("a_b", "c"));
}

#[test]
fn a_new_table_whose_declared_indexes_collide_in_case_is_refused_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    let message = cat
        .create_table_with_indexes(
            schema("U", &["Key", "key"]),
            Vec::new(),
            Vec::new(),
            &[("Key", true), ("key", true)],
        )
        .expect_err("U_Key.idx and U_key.idx are one file on macOS")
        .to_string();
    assert_mentions(&message, &["'U.key'", "'U_key.idx'", "'U_Key.idx'"]);
    assert!(cat.schema("U").is_none(), "a refused type must not exist");
    assert!(!dir.path().join("U.heap").exists());

    // Against an existing index of another table too.
    cat.create_table(schema("v", &["W_x"])).unwrap();
    cat.create_index("v", "W_x").unwrap();
    let message = cat
        .create_table_with_indexes(
            schema("V_w", &["x"]),
            Vec::new(),
            Vec::new(),
            &[("x", true)],
        )
        .expect_err("V_w_x.idx is v_W_x.idx on macOS")
        .to_string();
    assert_mentions(&message, &["'V_w.x'", "'v.W_x'"]);
    assert!(cat.schema("V_w").is_none());
}
