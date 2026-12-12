//! ENG-9350: ALTER ADD / DROP COLUMN must survive a crash at any point. The
//! directory opens with either the old schema and rows or the new ones, and
//! every later open agrees.
//!
//! A crash is modeled as on the rest of this crate's recovery tests: the
//! statement stops at a failpoint (`fail_schema_rewrite_at`, or the catalog
//! persist failpoint), its error poisons the handle, which discards every
//! unflushed page and writes nothing, and the handle is leaked with
//! `mem::forget` so no `Drop` flush or checkpoint runs.

use super::*;
use crate::table::{fail_schema_rewrite_at, rewrite_heap_file_name, SchemaRewriteStage};
use crate::wal::power_loss_model;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

const ROWS: i64 = 48;

fn col(name: &str, type_id: TypeId, required: bool, position: u16) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        type_id,
        required,
        position,
    }
}

fn churn_schema() -> Schema {
    Schema {
        table_name: "Churn".into(),
        columns: vec![
            col("id", TypeId::Int, true, 0),
            col("grp", TypeId::Int, false, 1),
            col("note", TypeId::Str, false, 2),
            col("tag", TypeId::Str, false, 3),
        ],
    }
}

/// Every third row carries a value large enough to spill into a chain of
/// several overflow pages.
fn note_for(id: i64) -> String {
    if id % 3 == 0 {
        format!("{id:06}-").repeat(1_500)
    } else {
        format!("note-{id}")
    }
}

fn churn_row(id: i64) -> Row {
    vec![
        Value::Int(id),
        Value::Int(id % 5),
        Value::Str(note_for(id)),
        Value::Str(format!("tag-{id}")),
    ]
}

#[derive(Clone, Copy, Debug)]
enum Alter {
    AddColumn,
    /// Drop an inline column, so every large value is rewritten into a new
    /// chain.
    DropTag,
    /// Drop the spilled column itself.
    DropNote,
}

const ALTERS: [Alter; 3] = [Alter::AddColumn, Alter::DropTag, Alter::DropNote];

fn run_alter(cat: &mut Catalog, alter: Alter) -> io::Result<()> {
    match alter {
        Alter::AddColumn => {
            cat.alter_table_add_column("Churn", col("extra", TypeId::Int, false, 4))
        }
        Alter::DropTag => cat.alter_table_drop_column("Churn", "tag"),
        Alter::DropNote => cat.alter_table_drop_column("Churn", "note"),
    }
}

fn columns_after(alter: Alter) -> Vec<&'static str> {
    match alter {
        Alter::AddColumn => vec!["id", "grp", "note", "tag", "extra"],
        Alter::DropTag => vec!["id", "grp", "note"],
        Alter::DropNote => vec!["id", "grp", "tag"],
    }
}

fn row_after(alter: Alter, id: i64) -> Row {
    let mut row = churn_row(id);
    match alter {
        Alter::AddColumn => row.push(Value::Empty),
        Alter::DropTag => {
            row.remove(3);
        }
        Alter::DropNote => {
            row.remove(2);
        }
    }
    row
}

/// Create `Churn` with a unique index on `id` and a plain one on `grp`, fill
/// it, and checkpoint, so its rows and their overflow chains are on disk and
/// the log is empty.
fn seed(dir: &Path) -> Catalog {
    let mut cat = Catalog::create(dir).unwrap();
    cat.create_table(churn_schema()).unwrap();
    cat.create_index_unique("Churn", "id", true).unwrap();
    cat.create_index("Churn", "grp").unwrap();
    for id in 0..ROWS {
        cat.insert("Churn", &churn_row(id)).unwrap();
        cat.commit_autocommit().unwrap();
    }
    cat.checkpoint().unwrap();
    cat
}

/// Every row of `table` sorted by its first column, or the error or panic
/// text if the scan fails.
fn sorted_rows(cat: &Catalog, table: &str) -> Result<Vec<Row>, String> {
    let scanned = catch_unwind(AssertUnwindSafe(|| {
        cat.scan(table)
            .map_err(|e| e.to_string())?
            .map(|item| item.map(|(_, row)| row).map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, String>>()
    }));
    let mut rows = match scanned {
        Ok(result) => result?,
        Err(panic) => {
            return Err(format!(
                "scan panicked: {}",
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default()
            ))
        }
    };
    rows.sort_by_key(|row| match row[0] {
        Value::Int(id) => id,
        _ => i64::MIN,
    });
    Ok(rows)
}

fn column_names(cat: &Catalog, table: &str) -> Vec<String> {
    cat.schema(table)
        .map(|s| s.columns.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default()
}

/// The table holds exactly `ids`, in the new schema, and the unique index
/// finds each of them.
fn assert_new_schema(cat: &Catalog, alter: Alter, ids: &[i64], ctx: &str) {
    assert_eq!(column_names(cat, "Churn"), columns_after(alter), "{ctx}");
    let rows = sorted_rows(cat, "Churn").unwrap_or_else(|e| panic!("{ctx}: {e}"));
    let expected: Vec<Row> = ids.iter().map(|&id| row_after(alter, id)).collect();
    assert_eq!(rows.len(), expected.len(), "{ctx}: row count");
    for (got, want) in rows.iter().zip(&expected) {
        assert_eq!(got, want, "{ctx}: row {:?}", want[0]);
    }
    for &id in ids {
        assert_eq!(
            cat.index_lookup("Churn", "id", &Value::Int(id)).unwrap(),
            Some(row_after(alter, id)),
            "{ctx}: unique index lookup of {id}"
        );
    }
    assert!(cat.has_index("Churn", "grp"), "{ctx}: grp index lost");
}

/// Open `dir` twice, leaking each handle as a crash would, and check both
/// opens see the ALTER applied.
fn reopen_twice_expecting_new_schema(dir: &Path, alter: Alter, ids: &[i64], ctx: &str) {
    for open in 1..=2 {
        let ctx = format!("{ctx}, open {open}");
        let cat = Catalog::open(dir).unwrap_or_else(|error| panic!("{ctx}: open failed: {error}"));
        assert_new_schema(&cat, alter, ids, &ctx);
        assert!(
            !dir.join(rewrite_heap_file_name("Churn")).exists(),
            "{ctx}: an unfinished rewrite file is still here"
        );
        std::mem::forget(cat);
    }
}

fn all_ids() -> Vec<i64> {
    (0..ROWS).collect()
}

/// Mechanisms 1 and 3. The rewrite stops after some rows (their new overflow
/// chains already written) and before the flush, with a dirty-page budget of
/// two pages so rewritten pages also spill mid-rewrite. Rewriting in place,
/// the old rows on disk then pointed at chain pages a later row's new chain
/// had reused ("overflow chain corrupt" on every open), or spilled pages
/// were already in the new layout and replay decoded them with the old one.
#[test]
fn an_alter_stopped_mid_rewrite_reopens_with_the_new_schema_every_time() {
    for alter in ALTERS {
        for stop_after in [2usize, 17, ROWS as usize] {
            let dir = tempfile::tempdir().unwrap();
            let mut cat = seed(dir.path());
            cat.set_dirty_page_budget_bytes(2 * crate::page::PAGE_SIZE);
            fail_schema_rewrite_at(Some(SchemaRewriteStage::AfterRows(stop_after)));
            let stopped = run_alter(&mut cat, alter);
            fail_schema_rewrite_at(None);
            let error = stopped.expect_err("the failpoint stops the rewrite");
            assert!(
                error
                    .to_string()
                    .contains("injected schema rewrite failure"),
                "{alter:?}: {error}"
            );
            assert!(
                cat.is_sync_poisoned(),
                "{alter:?}: a logged DDL failure poisons"
            );
            std::mem::forget(cat);
            reopen_twice_expecting_new_schema(
                dir.path(),
                alter,
                &all_ids(),
                &format!("{alter:?} stopped after {stop_after} rows"),
            );
        }
    }
}

/// Mechanism 3 alone, with no overflow value anywhere. The table spans many
/// pages, the dirty-page budget is two pages, and the rewrite stops near its
/// end. Rewriting in place, most rewritten pages had already been spilled to
/// disk in the new layout without the barrier stamp, so replay took the heap
/// for unrewritten and decoded those rows with the old schema.
#[test]
fn an_alter_whose_rewrite_spilled_pages_reopens_with_the_new_schema() {
    for alter in [Alter::AddColumn, Alter::DropTag] {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(churn_schema()).unwrap();
        cat.create_index_unique("Churn", "id", true).unwrap();
        cat.create_index("Churn", "grp").unwrap();
        let ids: Vec<i64> = (0..1_500).filter(|id| id % 3 != 0).collect();
        for &id in &ids {
            cat.insert("Churn", &churn_row(id)).unwrap();
            cat.commit_autocommit().unwrap();
        }
        cat.checkpoint().unwrap();
        cat.set_dirty_page_budget_bytes(2 * crate::page::PAGE_SIZE);
        fail_schema_rewrite_at(Some(SchemaRewriteStage::AfterRows(ids.len() - 10)));
        let stopped = run_alter(&mut cat, alter);
        fail_schema_rewrite_at(None);
        stopped.expect_err("the failpoint stops the rewrite");
        std::mem::forget(cat);
        reopen_twice_expecting_new_schema(
            dir.path(),
            alter,
            &ids,
            &format!("{alter:?} stopped after spilling rewritten pages"),
        );
    }
}

/// The new heap is complete and synced but not yet renamed over the old one.
/// The old heap is untouched, so replay rewrites it from scratch.
#[test]
fn an_alter_stopped_before_the_rename_reopens_with_the_new_schema() {
    for alter in ALTERS {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = seed(dir.path());
        fail_schema_rewrite_at(Some(SchemaRewriteStage::BeforeRename));
        let stopped = run_alter(&mut cat, alter);
        fail_schema_rewrite_at(None);
        stopped.expect_err("the failpoint stops the rewrite");
        std::mem::forget(cat);
        reopen_twice_expecting_new_schema(
            dir.path(),
            alter,
            &all_ids(),
            &format!("{alter:?} stopped before the rename"),
        );
    }
}

/// The new heap replaced the old one and only the catalog write is missing:
/// replay keeps the new heap's rows as they are and only rebuilds the
/// indexes for the new schema.
#[test]
fn an_alter_stopped_before_the_catalog_write_reopens_with_the_new_schema() {
    for alter in ALTERS {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = seed(dir.path());
        CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(1));
        let stopped = run_alter(&mut cat, alter);
        CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(0));
        stopped.expect_err("the failpoint stops the catalog write");
        std::mem::forget(cat);
        reopen_twice_expecting_new_schema(
            dir.path(),
            alter,
            &all_ids(),
            &format!("{alter:?} stopped before the catalog write"),
        );
    }
}

#[test]
fn drop_replay_precedes_legacy_datetime_index_migration() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    cat.create_table(Schema {
        table_name: "Event".into(),
        columns: vec![
            col("ts", TypeId::DateTime, true, 0),
            col("old", TypeId::Int, true, 1),
        ],
    })
    .unwrap();
    cat.create_index("Event", "ts").unwrap();
    let rid = cat
        .insert("Event", &vec![Value::DateTime(42), Value::Int(7)])
        .unwrap();
    cat.commit_autocommit().unwrap();
    cat.checkpoint().unwrap();
    CATALOG_PERSIST_FAILPOINT.with(|fp| fp.set(1));
    let stopped = cat.alter_table_drop_column("Event", "old");
    CATALOG_PERSIST_FAILPOINT.with(|fp| fp.set(0));
    stopped.expect_err("stop after the heap swap");
    std::mem::forget(cat);
    // Reproduce the previous binary's index still present beside the
    // shorter heap. Reading that heap with the catalog layout must fail.
    let path = dir.path().join("Event_ts.idx");
    let mut old = crate::btree::BTree::create_non_unique(&path).unwrap();
    old.insert_non_unique(Value::Int(42), rid);
    old.save().unwrap();
    for _ in 0..2 {
        let cat = Catalog::open(dir.path()).unwrap();
        let table = cat.get_table("Event").unwrap();
        assert_eq!(table.schema().columns.len(), 1);
        let ids = table.index_lookup_all("ts", &Value::DateTime(42));
        assert_eq!(ids.len(), 1);
        assert_eq!(table.get(ids[0]).unwrap().unwrap(), [Value::DateTime(42)]);
    }
}

/// Mechanism 2. Recovery's own rewrite of the ALTER fails partway. A failed
/// open must leave the directory exactly as recoverable as it found it:
/// rewriting in place, the failed attempt had already reused overflow pages
/// the old rows on disk still pointed at, so every later open refused, or
/// decoded rows in the wrong layout and panicked.
#[test]
fn a_failed_recovery_of_an_alter_leaves_the_directory_recoverable() {
    for alter in ALTERS {
        for recovery_stops_at in ["its rewrite", "its catalog write"] {
            let ctx = format!("{alter:?}, recovery stopped at {recovery_stops_at}");
            let dir = tempfile::tempdir().unwrap();
            let mut cat = seed(dir.path());
            fail_schema_rewrite_at(Some(SchemaRewriteStage::AfterRows(1)));
            let stopped = run_alter(&mut cat, alter);
            fail_schema_rewrite_at(None);
            stopped.expect_err("the failpoint stops the rewrite");
            std::mem::forget(cat);

            // Either before recovery's new heap replaces the old one, or
            // after, with the catalog still describing the old schema.
            if recovery_stops_at == "its rewrite" {
                fail_schema_rewrite_at(Some(SchemaRewriteStage::AfterRows(30)));
            } else {
                CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(1));
            }
            let refused = Catalog::open(dir.path());
            fail_schema_rewrite_at(None);
            CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(0));
            if let Ok(cat) = refused {
                std::mem::forget(cat);
                panic!("{ctx}: the failpoint stops recovery");
            }
            reopen_twice_expecting_new_schema(dir.path(), alter, &all_ids(), &ctx);
        }
    }
}

/// Mechanism 4. The post-recovery sweep logs an `OverflowFree` for the
/// chains of deleted rows. An ALTER after it rewrites the heap, and its new
/// chains are logged by no record. Replaying that free after a later crash
/// put the pages back on the free list even though they now held rewritten
/// rows' values, the sweep kept them there, and the next large value written
/// went over a live chain: a row whose stub pointed into another value's
/// chain, with no ALTER left in the log.
#[test]
fn an_overflow_free_logged_before_an_alter_frees_none_of_the_new_heap() {
    for alter in [Alter::AddColumn, Alter::DropTag] {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = seed(dir.path());
        let doomed: Vec<RowId> = cat
            .scan("Churn")
            .unwrap()
            .map(|item| item.unwrap())
            .filter(|(_, row)| matches!(row[0], Value::Int(id) if id % 6 == 0))
            .map(|(rid, _)| rid)
            .collect();
        for rid in doomed {
            cat.delete("Churn", rid).unwrap();
            cat.commit_autocommit().unwrap();
        }
        std::mem::forget(cat);

        let mut cat = Catalog::open(dir.path()).unwrap();
        let frees = cat
            .wal
            .read_all()
            .unwrap()
            .iter()
            .filter(|rec| rec.record_type == WalRecordType::OverflowFree)
            .count();
        assert_eq!(frees, 1, "{alter:?}: the sweep logs the freed chains");
        run_alter(&mut cat, alter).unwrap();
        std::mem::forget(cat);

        let survivors: Vec<i64> = (0..ROWS).filter(|id| id % 6 != 0).collect();
        let mut cat = Catalog::open(dir.path()).unwrap();
        for id in 1_000..1_012 {
            let mut row = churn_row(id);
            row[2] = Value::Str(format!("{id:06}+").repeat(1_500));
            match alter {
                Alter::AddColumn => row.push(Value::Int(id)),
                Alter::DropTag => {
                    row.remove(3);
                }
                Alter::DropNote => unreachable!(),
            }
            cat.insert("Churn", &row).unwrap();
            cat.commit_autocommit().unwrap();
        }
        let check = |cat: &Catalog, ctx: &str| {
            let rows = sorted_rows(cat, "Churn").unwrap_or_else(|e| panic!("{alter:?} {ctx}: {e}"));
            let ids: Vec<i64> = rows
                .iter()
                .map(|row| match row[0] {
                    Value::Int(id) => id,
                    _ => panic!("{alter:?} {ctx}: id is not an int"),
                })
                .collect();
            let mut want = survivors.clone();
            want.extend(1_000..1_012);
            assert_eq!(ids, want, "{alter:?} {ctx}");
            for row in &rows {
                let Value::Int(id) = row[0] else {
                    unreachable!()
                };
                let note = if id >= 1_000 {
                    format!("{id:06}+").repeat(1_500)
                } else {
                    note_for(id)
                };
                assert_eq!(row[2], Value::Str(note), "{alter:?} {ctx}: note of {id}");
            }
        };
        check(&cat, "after new large values");
        std::mem::forget(cat);
        let cat = Catalog::open(dir.path()).unwrap();
        check(&cat, "after another crash");
    }
}

/// The new heap is padded to the old heap's page count. Records logged
/// before the ALTER name pages of the old heap, and replay skips a record
/// only when its page carries the record's LSN or a later one; a page past
/// the end of a smaller new heap reads as LSN 0, so those records were redone
/// onto it in the old layout.
#[test]
fn records_logged_before_an_alter_stay_skipped_when_the_new_heap_is_smaller() {
    for alter in [Alter::AddColumn, Alter::DropTag, Alter::DropNote] {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(churn_schema()).unwrap();
        cat.create_index_unique("Churn", "id", true).unwrap();
        cat.create_index("Churn", "grp").unwrap();
        cat.checkpoint().unwrap();
        // Small rows only, so the survivors' layout is all inline; ids that
        // are multiples of 3 would spill, so they are skipped.
        let ids: Vec<i64> = (0..1_600).filter(|id| id % 3 != 0).collect();
        let mut rids = Vec::new();
        for &id in &ids {
            rids.push(cat.insert("Churn", &churn_row(id)).unwrap());
            cat.commit_autocommit().unwrap();
        }
        let old_pages = cat.get_table("Churn").unwrap().heap.num_pages();
        let mut survivors = Vec::new();
        for (i, (&id, &rid)) in ids.iter().zip(&rids).enumerate() {
            if i % 75 == 0 {
                survivors.push(id);
            } else {
                cat.delete("Churn", rid).unwrap();
                cat.commit_autocommit().unwrap();
            }
        }
        assert!(
            survivors.iter().any(|&id| id > 1_200),
            "a survivor sits on a late page"
        );
        run_alter(&mut cat, alter).unwrap();
        assert!(
            cat.get_table("Churn").unwrap().heap.num_pages() >= old_pages,
            "{alter:?}: the new heap is padded to the old page count"
        );
        std::mem::forget(cat);
        reopen_twice_expecting_new_schema(
            dir.path(),
            alter,
            &survivors,
            &format!("{alter:?} with the pre-ALTER log still present"),
        );
    }
}

/// A file a crashed rewrite left beside the heap is never read, and the next
/// read-write open removes it.
#[test]
fn a_leftover_rewrite_file_is_ignored_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = seed(dir.path());
    fail_schema_rewrite_at(Some(SchemaRewriteStage::AfterRows(5)));
    let stopped = run_alter(&mut cat, Alter::AddColumn);
    fail_schema_rewrite_at(None);
    stopped.expect_err("the failpoint stops the rewrite");
    std::mem::forget(cat);
    let leftover = dir.path().join(rewrite_heap_file_name("Churn"));
    fs::write(&leftover, vec![0xAB; 3 * crate::page::PAGE_SIZE]).unwrap();
    reopen_twice_expecting_new_schema(dir.path(), Alter::AddColumn, &all_ids(), "leftover file");

    // A read-only open leaves the directory alone, leftover included.
    let cat = Catalog::open(dir.path()).unwrap();
    drop(cat);
    fs::write(&leftover, b"leftover").unwrap();
    let cat = Catalog::open_read_only(dir.path()).unwrap();
    drop(cat);
    assert!(leftover.exists(), "a read-only open must not remove files");
    let cat = Catalog::open(dir.path()).unwrap();
    assert!(!leftover.exists(), "a read-write open removes the leftover");
    drop(cat);
}

/// A finished ALTER leaves no rewrite file, and its result survives a crash
/// and a clean close alike.
#[test]
fn a_finished_alter_leaves_one_heap_file_per_table() {
    for alter in ALTERS {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = seed(dir.path());
        run_alter(&mut cat, alter).unwrap();
        assert_new_schema(&cat, alter, &all_ids(), &format!("{alter:?} live"));
        assert!(!dir.path().join(rewrite_heap_file_name("Churn")).exists());
        std::mem::forget(cat);
        reopen_twice_expecting_new_schema(dir.path(), alter, &all_ids(), &format!("{alter:?}"));
        let cat = Catalog::open(dir.path()).unwrap();
        drop(cat);
        let cat = Catalog::open(dir.path()).unwrap();
        assert_new_schema(
            &cat,
            alter,
            &all_ids(),
            &format!("{alter:?} after a clean close"),
        );
    }
}

fn doc_schema() -> Schema {
    Schema {
        table_name: "Doc".into(),
        columns: vec![
            col("id", TypeId::Int, true, 0),
            col("data", TypeId::Json, false, 1),
            col("padding", TypeId::Str, false, 2),
        ],
    }
}

/// Recovery of `drop column` on a column an expression index is built on.
/// The replay arm rebuilt the indexes before it removed that expression
/// index, and the rebuild refuses an index whose root column is gone, so a
/// crash anywhere after the record left a directory that would not open.
#[test]
fn a_crashed_drop_of_a_column_under_an_expression_index_replays() {
    for stop in ["rewrite", "catalog write", "recovery's catalog write"] {
        let dir = tempfile::tempdir().unwrap();
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(doc_schema()).unwrap();
        let path = crate::stored_json_path::StoredJsonPathV1::new(
            "data",
            vec![crate::stored_json_path::StoredJsonPathSegmentV1::Key(
                "author".into(),
            )],
        );
        let index_id = cat
            .create_expression_index_metadata("Doc", 1, path.canonical_text(), path, false)
            .unwrap();
        for id in 0..12i64 {
            let data = crate::pj1::parse_json_text(&format!(r#"{{"author":"a{id}"}}"#)).unwrap();
            let row = vec![
                Value::Int(id),
                Value::Json(data.into_boxed_slice()),
                Value::Str(if id % 4 == 0 {
                    "p".repeat(9_000)
                } else {
                    format!("p{id}")
                }),
            ];
            cat.insert("Doc", &row).unwrap();
            cat.commit_autocommit().unwrap();
        }
        cat.checkpoint().unwrap();
        let index_file = dir.path().join(expression_index_file_name("Doc", index_id));
        assert!(index_file.exists());
        if stop == "catalog write" {
            CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(1));
        } else {
            fail_schema_rewrite_at(Some(SchemaRewriteStage::AfterRows(3)));
        }
        let stopped = cat.alter_table_drop_column("Doc", "data");
        fail_schema_rewrite_at(None);
        CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(0));
        stopped.expect_err("the failpoint stops the drop");
        std::mem::forget(cat);
        if stop == "recovery's catalog write" {
            // Recovery's new heap replaces the old one, then its catalog
            // write fails: the catalog on disk still lists the expression
            // index, so its file has to be there for the next open.
            CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(1));
            let refused = Catalog::open(dir.path());
            CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(0));
            if let Ok(cat) = refused {
                std::mem::forget(cat);
                panic!("the failpoint stops recovery's catalog write");
            }
            assert!(index_file.exists(), "the catalog still lists this index");
        }
        for open in 1..=2 {
            let cat = Catalog::open(dir.path())
                .unwrap_or_else(|error| panic!("stopped at the {stop}, open {open}: {error}"));
            assert_eq!(column_names(&cat, "Doc"), vec!["id", "padding"]);
            assert!(cat.expression_index_metadata("Doc").unwrap().is_empty());
            let rows = sorted_rows(&cat, "Doc").unwrap();
            assert_eq!(rows.len(), 12, "stopped at the {stop}, open {open}");
            for (id, row) in rows.iter().enumerate() {
                let id = id as i64;
                let padding = if id % 4 == 0 {
                    "p".repeat(9_000)
                } else {
                    format!("p{id}")
                };
                assert_eq!(row, &vec![Value::Int(id), Value::Str(padding)]);
            }
            std::mem::forget(cat);
        }
        assert!(
            !index_file.exists(),
            "stopped at the {stop}: index file left"
        );
    }
}

// ─── ENG-9353: a power loss keeps only the WAL bytes an fsync covered ──────

fn wal_len(dir: &Path) -> u64 {
    fs::metadata(dir.join(WAL_FILE)).unwrap().len()
}

/// Emulate a power loss at this moment: `wal.log` keeps only the bytes the
/// last fsync on this thread covered (see `power_loss_model`). Every other
/// file is left as it is: the heap swap fsyncs the new heap and the directory
/// before the rename can matter, and the catalog write never happened.
fn lose_power(dir: &Path, ctx: &str) {
    let durable = power_loss_model::durable_len();
    let wal = fs::OpenOptions::new()
        .write(true)
        .open(dir.join(WAL_FILE))
        .unwrap();
    let len = wal.metadata().unwrap().len();
    assert!(len >= durable, "{ctx}: the model lost track of the WAL");
    wal.set_len(durable).unwrap();
}

/// The record a live `run_alter` logs, as `(type, payload)`.
fn alter_record(alter: Alter) -> (WalRecordType, Vec<u8>) {
    match alter {
        Alter::AddColumn => (
            WalRecordType::DdlAddColumn,
            encode_ddl_alter_add_column("Churn", &col("extra", TypeId::Int, false, 4)),
        ),
        Alter::DropTag => (
            WalRecordType::DdlDropColumn,
            encode_ddl_alter_drop_column("Churn", "tag"),
        ),
        Alter::DropNote => (
            WalRecordType::DdlDropColumn,
            encode_ddl_alter_drop_column("Churn", "note"),
        ),
    }
}

/// ENG-9353. The server runs every statement with its WAL fsync deferred to
/// group commit, and `Normal` mode leaves it to a background thread. The
/// ALTER's record was only handed to the OS when the rewritten heap, already
/// fsynced, was renamed over the table's heap, so a power loss before the
/// catalog write could keep the new heap and lose the record. Recovery then
/// read every row with the old schema (add column) or refused to open (drop
/// column). The record is now fsynced before the rewrite starts.
#[test]
fn a_power_loss_after_the_heap_swap_keeps_the_alter_record() {
    for mode in ["group commit", "normal"] {
        for alter in ALTERS {
            let ctx = format!("{alter:?} under {mode}, power lost before the catalog write");
            let dir = tempfile::tempdir().unwrap();
            let mut cat = seed(dir.path());
            if mode == "group commit" {
                cat.set_wal_sync_deferred(true);
            } else {
                cat.set_wal_sync_mode(WalSyncMode::Normal);
            }
            power_loss_model::assume_durable(wal_len(dir.path()));
            CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(1));
            let stopped = run_alter(&mut cat, alter);
            CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(0));
            stopped.expect_err("the failpoint stops the catalog write");
            // Stop the Normal-mode flusher thread instead of leaking it. Its
            // fsyncs run on that thread, so the model ignores them.
            cat.wal.set_sync_mode(WalSyncMode::Full);
            std::mem::forget(cat);
            lose_power(dir.path(), &ctx);
            reopen_twice_expecting_new_schema(dir.path(), alter, &all_ids(), &ctx);
        }
    }
}

/// ENG-9353, recovery side. A process killed after an ALTER record reached
/// the OS but before its fsync leaves the record in the page cache only.
/// Recovery replays it, which renames recovery's own rewritten heap over the
/// table's heap before the catalog write, so recovery makes the log durable
/// before it replays anything.
#[test]
fn a_power_loss_during_recovery_of_an_alter_keeps_its_record() {
    for alter in ALTERS {
        let ctx = format!("{alter:?}, power lost during recovery's catalog write");
        let dir = tempfile::tempdir().unwrap();
        let mut cat = seed(dir.path());
        let durable = wal_len(dir.path());
        // What a kill between the append and the fsync leaves behind: the
        // record in the file, and nothing else changed.
        cat.set_wal_sync_deferred(true);
        let (record_type, payload) = alter_record(alter);
        cat.wal.append(0, record_type, &payload).unwrap();
        cat.wal.flush().unwrap();
        std::mem::forget(cat);

        power_loss_model::assume_durable(durable);
        CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(1));
        let refused = Catalog::open(dir.path());
        CATALOG_PERSIST_FAILPOINT.with(|failpoint| failpoint.set(0));
        if let Ok(cat) = refused {
            std::mem::forget(cat);
            panic!("{ctx}: the failpoint stops recovery");
        }
        lose_power(dir.path(), &ctx);
        reopen_twice_expecting_new_schema(dir.path(), alter, &all_ids(), &ctx);
    }
}

// ─── WAL before data: checkpoint and create index ───────────────────────────

/// Commit one more row under group commit, so its WAL records reach the OS
/// but their fsync is still deferred, the state a server statement leaves
/// until its ticket is settled.
fn commit_a_row_with_its_fsync_deferred(dir: &Path, cat: &mut Catalog, ctx: &str) {
    cat.set_wal_sync_deferred(true);
    power_loss_model::assume_durable(wal_len(dir));
    cat.insert("Churn", &churn_row(ROWS)).unwrap();
    cat.commit_autocommit().unwrap();
    assert!(
        power_loss_model::durable_len() < wal_len(dir),
        "{ctx}: precondition, the commit's fsync is still deferred"
    );
}

/// A checkpoint fsyncs every dirty heap page and index before it truncates
/// the log, and only the truncate settled the deferred fsync. A power loss
/// during the heap fsync could keep pages whose records it lost, a statement
/// recovery can neither redo nor undo. The log is now durable before any
/// page is written.
#[test]
fn a_checkpoint_makes_the_log_durable_before_it_writes_pages() {
    let ctx = "checkpoint under group commit";
    let dir = tempfile::tempdir().unwrap();
    let mut cat = seed(dir.path());
    commit_a_row_with_its_fsync_deferred(dir.path(), &mut cat, ctx);
    cat.flush_checkpoint_state().unwrap();
    assert_eq!(
        power_loss_model::durable_len(),
        wal_len(dir.path()),
        "{ctx}: heap pages were fsynced before the records behind them"
    );
}

#[test]
fn failed_drop_wal_barrier_does_not_flush_dirty_tables() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = seed(dir.path());
    let before = ["Churn.heap", "Churn_id.idx", "Churn_grp.idx"].map(|name| {
        let path = dir.path().join(name);
        let bytes = std::fs::read(&path).unwrap();
        (path, bytes)
    });
    cat.set_wal_sync_deferred(true);
    // An inline row fits an existing page, so a heap write here would come
    // from the destructor, not allocation or an overflow chain.
    cat.insert("Churn", &churn_row(ROWS + 1)).unwrap();
    cat.commit_autocommit().unwrap();
    let retained = wal_len(dir.path());
    assert!(retained > 0);
    cat.inject_next_fsync_failure_for_testing();
    drop(cat);
    assert_eq!(wal_len(dir.path()), retained);
    for (path, bytes) in before {
        assert!(
            std::fs::read(&path).unwrap() == bytes,
            "{} changed",
            path.display()
        );
    }
}

#[test]
fn failed_index_barrier_abandons_pages_even_when_sync_owns_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = seed(dir.path());
    let heap = dir.path().join("Churn.heap");
    let before = std::fs::read(&heap).unwrap();
    cat.set_wal_sync_deferred(true);
    cat.insert("Churn", &churn_row(ROWS + 1)).unwrap();
    cat.commit_autocommit().unwrap();
    let retained = wal_len(dir.path());
    // Drop cannot run a plain checkpoint in a sync-managed directory.
    let sync = dir.path().join(SYNC_STATE_DIR);
    std::fs::create_dir_all(&sync).unwrap();
    std::fs::write(sync.join(SYNC_IDENTITY_FILE), b"{}").unwrap();
    cat.inject_next_fsync_failure_for_testing();
    cat.create_index("Churn", "tag").unwrap_err();
    assert!(cat.is_sync_poisoned());
    drop(cat);
    assert_eq!(wal_len(dir.path()), retained);
    assert!(std::fs::read(heap).unwrap() == before);
    assert!(!dir.path().join("Churn_tag.idx").exists());
}

/// `create index` builds the index from the heap as it stands and fsyncs the
/// index file and the catalog. Another statement's committed row can still
/// be waiting on its deferred fsync, so a power loss could keep an index key
/// for a row the heap does not have. The log is now durable first.
#[test]
fn create_index_makes_the_log_durable_before_it_writes_the_index() {
    let ctx = "create index under group commit";
    let dir = tempfile::tempdir().unwrap();
    let mut cat = seed(dir.path());
    commit_a_row_with_its_fsync_deferred(dir.path(), &mut cat, ctx);
    cat.create_index("Churn", "tag").unwrap();
    assert_eq!(
        power_loss_model::durable_len(),
        wal_len(dir.path()),
        "{ctx}: the index was written before the records behind it"
    );
}

/// The same ordering for an expression index.
#[test]
fn create_expression_index_makes_the_log_durable_before_it_writes_the_index() {
    let ctx = "create expression index under group commit";
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::create(dir.path()).unwrap();
    cat.create_table(doc_schema()).unwrap();
    cat.checkpoint().unwrap();
    cat.set_wal_sync_deferred(true);
    power_loss_model::assume_durable(wal_len(dir.path()));
    let data = crate::pj1::parse_json_text(r#"{"author":"a1"}"#).unwrap();
    let row = vec![
        Value::Int(1),
        Value::Json(data.into_boxed_slice()),
        Value::Str("p1".into()),
    ];
    cat.insert("Doc", &row).unwrap();
    cat.commit_autocommit().unwrap();
    assert!(
        power_loss_model::durable_len() < wal_len(dir.path()),
        "{ctx}: precondition, the commit's fsync is still deferred"
    );
    let path = crate::stored_json_path::StoredJsonPathV1::new(
        "data",
        vec![crate::stored_json_path::StoredJsonPathSegmentV1::Key(
            "author".into(),
        )],
    );
    cat.create_expression_index_metadata("Doc", 1, path.canonical_text(), path, false)
        .unwrap();
    assert_eq!(
        power_loss_model::durable_len(),
        wal_len(dir.path()),
        "{ctx}: the index was written before the records behind it"
    );
}
