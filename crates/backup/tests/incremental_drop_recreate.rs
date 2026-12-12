//! PR #297 review follow-up: an incremental backup chain across DROP TABLE +
//! CREATE TABLE of the same name. The increment carries the new heap's pages
//! whose LSN is newer than the base, and `apply_page_delta` overlays them on
//! the base's heap file. It only ever grows that file, so base pages of the
//! old instance beyond the new heap's length, and any page of the new heap
//! whose LSN is not newer than the base, could survive the restore.

use powdb_storage::catalog::Catalog;
use powdb_storage::types::{ColumnDef, Schema, TypeId, Value};

fn schema_t() -> Schema {
    Schema {
        table_name: "T".into(),
        columns: vec![ColumnDef {
            name: "id".into(),
            type_id: TypeId::Int,
            required: true,
            position: 0,
        }],
    }
}

fn tmp_root() -> std::path::PathBuf {
    // The tests in this file run in parallel. The clock alone is not unique
    // enough: macOS reports `SystemTime` in microseconds, so two tests could
    // pick the same directory. The counter makes every call distinct.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "powdb_inc_drop_recreate_{}_{}_{}",
        std::process::id(),
        n,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn ids(cat: &Catalog) -> Vec<i64> {
    let mut ids: Vec<i64> = cat
        .scan("T")
        .unwrap()
        .map(|item| match &item.unwrap().1[0] {
            Value::Int(n) => *n,
            other => panic!("unexpected value {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn restore_chain_across_drop_and_recreate_matches_the_source() {
    let root = tmp_root();
    let src = root.join("src");
    let mut cat = Catalog::create(&src).unwrap();
    cat.create_table(schema_t()).unwrap();
    for i in 0..5000 {
        cat.insert("T", &vec![Value::Int(i)]).unwrap();
    }
    cat.sync_wal().unwrap();

    let base_dir = root.join("base");
    let base = powdb_backup::full_backup(&mut cat, &base_dir).unwrap();
    let base_pages = std::fs::metadata(base_dir.join("T.heap")).unwrap().len() / 4096;

    cat.drop_table("T").unwrap();
    cat.create_table(schema_t()).unwrap();
    for i in 100_000..100_010 {
        cat.insert("T", &vec![Value::Int(i)]).unwrap();
    }
    cat.sync_wal().unwrap();
    let live = ids(&cat);
    assert_eq!(live.len(), 10);

    let inc_dir = root.join("inc");
    powdb_backup::incremental_backup(&mut cat, &base, &inc_dir).unwrap();
    let source_pages = std::fs::metadata(src.join("T.heap")).unwrap().len() / 4096;
    drop(cat);
    assert!(
        source_pages < base_pages,
        "precondition: the new heap ({source_pages} pages) is shorter than the base's ({base_pages})"
    );

    let restored = root.join("restored");
    powdb_backup::restore_chain(&base_dir, &[&inc_dir], &restored).unwrap();
    let restored_pages = std::fs::metadata(restored.join("T.heap")).unwrap().len() / 4096;
    let cat2 = Catalog::open(&restored).unwrap();
    let got = ids(&cat2);
    let back: Vec<i64> = got
        .iter()
        .filter(|id| live.binary_search(id).is_err())
        .copied()
        .collect();
    assert!(
        back.is_empty() && got.len() == live.len(),
        "the chain restore must match the source: restored {} rows ({} pages, source {} pages), \
         {} of them from the dropped table (first {:?})",
        got.len(),
        restored_pages,
        source_pages,
        back.len(),
        back.iter().take(5).collect::<Vec<_>>()
    );
    assert_eq!(
        restored_pages, source_pages,
        "the restored heap must be as long as the source's"
    );
}

// ENG-9345 follow-ups: a restored heap matches the source page for page.

fn schema_u() -> Schema {
    Schema {
        table_name: "U".into(),
        columns: vec![ColumnDef {
            name: "id".into(),
            type_id: TypeId::Int,
            required: true,
            position: 0,
        }],
    }
}

fn restore_one(
    root: &std::path::Path,
    base_dir: &std::path::Path,
    inc_dir: &std::path::Path,
) -> std::path::PathBuf {
    let restored = root.join("restored");
    powdb_backup::restore_chain(base_dir, &[inc_dir], &restored).unwrap();
    restored
}

/// Rows a rolled-back transaction placed in the re-created heap leave pages
/// that no logged write stamped (LSN 0) at indexes where the base held the
/// dropped table's rows. An LSN at or below the base did not mean
/// "unchanged" for those pages, so they kept the old rows on restore.
#[test]
fn rolled_back_pages_of_a_recreated_heap_do_not_restore_the_dropped_rows() {
    let root = tmp_root();
    let src = root.join("src");
    let mut cat = Catalog::create(&src).unwrap();
    cat.create_table(schema_t()).unwrap();
    for i in 0..5000 {
        cat.insert("T", &vec![Value::Int(i)]).unwrap();
    }
    cat.sync_wal().unwrap();
    let base_dir = root.join("base");
    let base = powdb_backup::full_backup(&mut cat, &base_dir).unwrap();
    let base_pages = std::fs::metadata(base_dir.join("T.heap")).unwrap().len() / 4096;

    cat.drop_table("T").unwrap();
    cat.create_table(schema_t()).unwrap();
    for i in 100_000..100_010 {
        cat.insert("T", &vec![Value::Int(i)]).unwrap();
    }
    cat.sync_wal().unwrap();
    cat.begin_transaction().unwrap();
    for i in 200_000..203_000 {
        cat.insert("T", &vec![Value::Int(i)]).unwrap();
    }
    cat.rollback_to_last_sync().unwrap();
    let live = ids(&cat);
    assert_eq!(live.len(), 10);

    let inc_dir = root.join("inc");
    powdb_backup::incremental_backup(&mut cat, &base, &inc_dir).unwrap();
    let source_heap = std::fs::read(src.join("T.heap")).unwrap();
    drop(cat);
    let source_pages = source_heap.len() as u64 / 4096;
    assert!(
        source_pages > 2 && source_pages <= base_pages,
        "precondition: the rolled-back rows grew the new heap ({source_pages} pages) into \
         the range the base's heap ({base_pages} pages) held rows in"
    );

    let restored = restore_one(&root, &base_dir, &inc_dir);
    let cat2 = Catalog::open(&restored).unwrap();
    assert_eq!(
        ids(&cat2),
        live,
        "the restore brought back rows the source does not hold"
    );
    drop(cat2);
    let restored_heap = std::fs::read(restored.join("T.heap")).unwrap();
    assert!(
        restored_heap == source_heap,
        "the restored heap differs from the source ({} vs {} bytes)",
        restored_heap.len(),
        source_heap.len()
    );
}

/// A table created after the base: its heap header page carries LSN 0 and
/// was left out of the increment, so the restored heap started with a page
/// of zeros instead of its header.
#[test]
fn a_table_created_after_the_base_restores_byte_for_byte() {
    let root = tmp_root();
    let src = root.join("src");
    let mut cat = Catalog::create(&src).unwrap();
    cat.create_table(schema_t()).unwrap();
    cat.insert("T", &vec![Value::Int(1)]).unwrap();
    cat.sync_wal().unwrap();
    let base_dir = root.join("base");
    let base = powdb_backup::full_backup(&mut cat, &base_dir).unwrap();

    cat.create_table(schema_u()).unwrap();
    for i in 0..500 {
        cat.insert("U", &vec![Value::Int(i)]).unwrap();
    }
    cat.sync_wal().unwrap();
    let inc_dir = root.join("inc");
    powdb_backup::incremental_backup(&mut cat, &base, &inc_dir).unwrap();
    let source_t = std::fs::read(src.join("T.heap")).unwrap();
    let source_u = std::fs::read(src.join("U.heap")).unwrap();
    drop(cat);

    let restored = restore_one(&root, &base_dir, &inc_dir);
    assert!(std::fs::read(restored.join("T.heap")).unwrap() == source_t);
    assert!(
        std::fs::read(restored.join("U.heap")).unwrap() == source_u,
        "the restored U.heap differs from the source"
    );
    let cat2 = Catalog::open(&restored).unwrap();
    assert_eq!(cat2.scan("U").unwrap().count(), 500);
}

/// Increments taken before this fix hold only the pages whose LSN is above
/// the base. They still restore, and the restore now cuts each heap to the
/// length the increment recorded, so the dropped table's pages past the new
/// heap's end no longer come back.
#[test]
fn an_increment_without_unstamped_pages_still_restores_and_is_cut_to_length() {
    use powdb_backup::{ChangedFile, IncrementManifest};
    use powdb_storage::page::{page_lsn, PAGE_SIZE};

    let root = tmp_root();
    let src = root.join("src");
    let mut cat = Catalog::create(&src).unwrap();
    cat.create_table(schema_t()).unwrap();
    for i in 0..5000 {
        cat.insert("T", &vec![Value::Int(i)]).unwrap();
    }
    cat.sync_wal().unwrap();
    let base_dir = root.join("base");
    let base = powdb_backup::full_backup(&mut cat, &base_dir).unwrap();
    cat.drop_table("T").unwrap();
    cat.create_table(schema_t()).unwrap();
    for i in 100_000..100_010 {
        cat.insert("T", &vec![Value::Int(i)]).unwrap();
    }
    cat.sync_wal().unwrap();
    let live = ids(&cat);
    let inc_dir = root.join("inc");
    powdb_backup::incremental_backup(&mut cat, &base, &inc_dir).unwrap();
    let source_pages = std::fs::metadata(src.join("T.heap")).unwrap().len() / 4096;
    drop(cat);

    // Rewrite the increment the way an earlier version took it.
    let mut inc = IncrementManifest::read(&inc_dir).unwrap();
    for changed in &mut inc.changed {
        if let ChangedFile::Pages {
            page_indices,
            delta_file,
            delta_len,
            delta_blake3_hex,
            ..
        } = changed
        {
            let delta = std::fs::read(inc_dir.join(&*delta_file)).unwrap();
            let mut kept_indices = Vec::new();
            let mut kept = Vec::new();
            for record in delta.chunks(4 + PAGE_SIZE) {
                let index = u32::from_le_bytes(record[..4].try_into().unwrap());
                if page_lsn(&record[4..]) > base.source_lsn {
                    kept_indices.push(index);
                    kept.extend_from_slice(record);
                }
            }
            std::fs::write(inc_dir.join(&*delta_file), &kept).unwrap();
            *page_indices = kept_indices;
            *delta_len = kept.len() as u64;
            *delta_blake3_hex = blake3::hash(&kept).to_hex().to_string();
        }
    }
    inc.write(&inc_dir).unwrap();

    let restored = restore_one(&root, &base_dir, &inc_dir);
    let restored_pages = std::fs::metadata(restored.join("T.heap")).unwrap().len() / 4096;
    assert_eq!(restored_pages, source_pages);
    let cat2 = Catalog::open(&restored).unwrap();
    assert_eq!(ids(&cat2), live);
}
