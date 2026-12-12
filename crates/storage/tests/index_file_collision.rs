//! ENG-9349: column index files are named `<table>_<column>.idx`, so
//! `a`.`b_c` and `a_b`.`c` shared `a_b_c.idx` and each overwrote the other's
//! tree. Creating the second index is now refused. The file naming itself is
//! on-disk format and is unchanged.

use powdb_storage::catalog::Catalog;
use powdb_storage::types::{ColumnDef, Schema, TypeId, Value};

fn col(name: &str, type_id: TypeId, required: bool, position: u16) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        type_id,
        required,
        position,
    }
}

fn one_int_column(table: &str, column: &str) -> Schema {
    Schema {
        table_name: table.into(),
        columns: vec![col(column, TypeId::Int, true, 0)],
    }
}

#[test]
fn an_index_whose_file_another_table_already_uses_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(one_int_column("a", "b_c")).unwrap();
        cat.create_table(one_int_column("a_b", "c")).unwrap();
        cat.create_index_unique("a", "b_c", true).unwrap();
        cat.insert("a", &vec![Value::Int(1)]).unwrap();
        cat.commit_autocommit().unwrap();

        assert_eq!(
            cat.column_index_file_conflict("a_b", "c"),
            Some(("a".to_string(), "b_c".to_string()))
        );
        for unique in [true, false] {
            let error = cat
                .create_index_unique("a_b", "c", unique)
                .expect_err("the second index on a_b_c.idx must be refused");
            let message = error.to_string();
            for expected in ["cannot create an index on 'a_b.c'", "a_b_c.idx", "'a.b_c'"] {
                assert!(
                    message.contains(expected),
                    "{expected:?} missing: {message}"
                );
            }
        }
        assert!(!cat.has_index("a_b", "c"));
        // Re-adding the index that owns the file is still the usual no-op.
        cat.create_index("a", "b_c").unwrap();

        cat.insert("a_b", &vec![Value::Int(2)]).unwrap();
        cat.commit_autocommit().unwrap();
        cat.checkpoint().unwrap();
    }
    let mut cat = Catalog::open(dir.path()).unwrap();
    assert!(cat
        .index_lookup("a", "b_c", &Value::Int(1))
        .unwrap()
        .is_some());
    assert!(cat
        .index_lookup("a", "b_c", &Value::Int(2))
        .unwrap()
        .is_none());
    assert!(
        cat.insert("a", &vec![Value::Int(1)]).is_err(),
        "a's unique index must still answer from a's own tree"
    );
    // Dropping a_b no longer deletes a's index file.
    cat.drop_table("a_b").unwrap();
    assert!(dir.path().join("a_b_c.idx").exists());
    drop(cat);
    let mut cat = Catalog::open(dir.path()).unwrap();
    assert!(cat
        .index_lookup("a", "b_c", &Value::Int(1))
        .unwrap()
        .is_some());
    assert!(cat.insert("a", &vec![Value::Int(1)]).is_err());
    // A re-created a_b still cannot take a's file.
    cat.create_table(one_int_column("a_b", "c")).unwrap();
    assert!(cat.create_index("a_b", "c").is_err());
}

#[test]
fn the_collision_is_refused_in_either_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    cat.create_table(one_int_column("a", "b_c")).unwrap();
    cat.create_table(one_int_column("a_b", "c")).unwrap();
    cat.create_index("a_b", "c").unwrap();
    let error = cat
        .create_index_unique("a", "b_c", true)
        .expect_err("refused");
    assert!(error.to_string().contains("'a_b.c'"), "{error}");
    assert!(!cat.has_index("a", "b_c"));
    // Names that only share a prefix are not a collision.
    cat.create_table(one_int_column("ab", "c")).unwrap();
    cat.create_index("ab", "c").unwrap();
}
