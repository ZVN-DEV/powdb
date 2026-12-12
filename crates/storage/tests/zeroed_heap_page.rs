//! ENG-9355: a heap page that reads back as all zeros used to be accepted.
//!
//! The open-time page sweep treated a page with page type 0 as "allocated but
//! never written" and rewrote it as an empty page, and the read paths passed a
//! page with flags 0 as a legacy page without a checksum. A page of zeros is
//! both, so a lost write, a delayed-allocation hole or a storage fault that
//! zeroed a page made its rows vanish: the heap opened cleanly,
//! `verify_integrity` passed, and a point read of a row on that page returned
//! `Ok(None)`.
//!
//! The fix records in the heap superblock how many pages are known to have
//! reached disk (written, then fsynced). Below that count a page without a
//! page type, which is what a zero page is, cannot come from a crash, so it is
//! refused. At or past it a zero page is still the legitimate state a crash
//! leaves (a page allocated after the last fsync), and opening still succeeds
//! so WAL replay can put its rows back. Both halves are tested here, and so is
//! the one written page the rule must still accept below the count: a legacy
//! page without a checksum.

use powdb_storage::catalog::Catalog;
use powdb_storage::error::{StorageError, StorageErrorKind};
use powdb_storage::heap::HeapFile;
use powdb_storage::page::{OVERFLOW_CHAIN_END, PAGE_SIZE};
use powdb_storage::types::{ColumnDef, RowId, Schema, TypeId, Value};
use std::ops::ControlFlow;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

fn heap_rows(path: &Path, n: u32) -> Vec<RowId> {
    let mut heap = HeapFile::create(path).unwrap();
    let mut rids = Vec::new();
    for i in 0..n {
        let mut row = format!("row-{i:04}-").into_bytes();
        row.resize(300, b'x');
        rids.push(heap.insert(&row).unwrap());
    }
    heap.flush().unwrap();
    rids
}

fn zero_page(path: &Path, page_id: u32) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.write_all_at(&[0u8; PAGE_SIZE], page_id as u64 * PAGE_SIZE as u64)
        .unwrap();
    f.sync_all().unwrap();
}

fn kind(error: &std::io::Error) -> Option<StorageErrorKind> {
    StorageError::kind_of_io_error(error)
}

/// The reviewer's storage-level repro: a zeroed page with live rows used to
/// open, pass `verify_integrity`, and read as absent.
#[test]
fn zeroed_heap_page_below_the_written_count_is_refused_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("z.heap");
    let rids = heap_rows(&p, 200);
    let victim = rids[30];
    assert!(
        HeapFile::open(&p).unwrap().written_pages() > victim.page_id,
        "flush must record the page as written"
    );
    zero_page(&p, victim.page_id);

    let err = match HeapFile::open(&p) {
        Ok(heap) => panic!(
            "a zeroed page with live rows was accepted: verify_integrity {:?}, get {:?}",
            heap.verify_integrity(),
            heap.get(victim).map(|row| row.map(|bytes| bytes.len()))
        ),
        Err(err) => err,
    };
    assert_eq!(kind(&err), Some(StorageErrorKind::PageCorrupt), "{err}");
    assert!(err.to_string().contains("all zeros"), "{err}");

    let read_only = HeapFile::open_read_only(&p);
    assert!(
        read_only.is_err(),
        "a read-only open must refuse the same page"
    );
}

/// A page zeroed while the heap is open (storage fault under a running
/// server) is refused by the read paths and by `verify_integrity`, instead of
/// answering "no such row".
#[test]
fn zeroed_heap_page_under_an_open_heap_is_refused_by_reads() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("z.heap");
    let rids = heap_rows(&p, 200);
    let victim = rids[30];
    let heap = HeapFile::open(&p).unwrap();
    assert_eq!(heap.get(victim).unwrap().map(|row| row.len()), Some(300));

    zero_page(&p, victim.page_id);
    let err = heap.get(victim).unwrap_err();
    assert_eq!(kind(&err), Some(StorageErrorKind::PageCorrupt), "{err}");
    let err = heap.verify_integrity().unwrap_err();
    assert_eq!(err.kind(), StorageErrorKind::PageCorrupt, "{err}");
    let scanned: Result<Vec<_>, _> = heap.scan().collect();
    assert!(scanned.is_err(), "a scan must not skip the lost page");
}

#[track_caller]
fn assert_lost_page<T>(result: std::io::Result<T>, page_id: u32) {
    let err = result
        .err()
        .expect("a durable page disappeared without an error");
    assert_eq!(kind(&err), Some(StorageErrorKind::PageCorrupt), "{err}");
    assert!(
        err.to_string().contains(&format!("heap page {page_id} ")),
        "{err}"
    );
}

fn zeroed_after_open(persistent: bool) -> (tempfile::TempDir, HeapFile, RowId) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("mapped.heap");
    let victim = heap_rows(&p, 60)[30];
    let mut heap = HeapFile::open(&p).unwrap();
    assert!(heap.first_data_page() < victim.page_id && victim.page_id < heap.written_pages());
    // Inject after open, before mapping: MAP_PRIVATE can retain the old
    // image if we overwrite the file after the mapping is established.
    zero_page(&p, victim.page_id);
    if persistent {
        heap.enable_mmap();
    }
    (dir, heap, victim)
}

#[test]
fn mapped_point_and_gather_reads_refuse_a_lost_page() {
    let (_dir, heap, victim) = zeroed_after_open(true);
    assert_lost_page(heap.get(victim), victim.page_id);
    assert_lost_page(heap.with_row_bytes_ref(victim, |_| Ok(())), victim.page_id);
    assert_lost_page(heap.get_many(&[victim, victim], 4), victim.page_id);
}

#[test]
fn mapped_promotion_never_caches_a_lost_page_as_empty() {
    let (_dir, mut heap, victim) = zeroed_after_open(true);
    assert_lost_page(heap.with_row_bytes(victim, |_| ()), victim.page_id);
    assert_lost_page(heap.get(victim), victim.page_id);
}

#[test]
fn mapped_mutation_scans_refuse_a_lost_page_even_without_matches() {
    let (_dir, mut heap, victim) = zeroed_after_open(true);
    assert_lost_page(
        heap.scan_delete_matching(|_| false, |_, _| {}),
        victim.page_id,
    );
    assert_lost_page(
        heap.scan_patch_matching(|_| false, |_| None, |_, _| {}),
        victim.page_id,
    );
}

fn check_mapped_scans(persistent: bool) {
    let (_dir, heap, victim) = zeroed_after_open(persistent);
    // An early break must not inspect the later, damaged page.
    heap.try_for_each_row(|_, _| ControlFlow::Break(()))
        .unwrap();
    assert_lost_page(
        heap.try_for_each_row(|_, _| ControlFlow::Continue(())),
        victim.page_id,
    );
    assert_lost_page(heap.for_each_row(|_, _| {}), victim.page_id);
}

#[test]
fn persistent_mapped_scans_refuse_a_lost_page() {
    check_mapped_scans(true);
}

#[test]
fn per_call_mapped_scans_refuse_a_lost_page() {
    check_mapped_scans(false);
}

#[test]
fn mapped_reads_accept_an_unwritten_tail_on_a_read_only_heap() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("tail.heap");
    let mut tail = heap_rows(&p, 1)[0];
    tail.page_id += 1;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(u64::from(tail.page_id + 1) * PAGE_SIZE as u64)
        .unwrap();
    // A read-only open leaves the newly allocated zero page untouched.
    let mut heap = HeapFile::open_read_only(&p).unwrap();
    assert_eq!(tail.page_id, heap.written_pages());
    for persistent in [false, true] {
        if persistent {
            heap.enable_mmap();
        }
        let mut seen = 0;
        heap.for_each_row(|_, _| seen += 1).unwrap();
        assert_eq!(seen, 1);
        assert_eq!(heap.get(tail).unwrap(), None);
    }
}

#[test]
fn a_lost_superblock_is_not_restamped_by_a_version_or_count_update() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("metadata.heap");
    heap_rows(&p, 1);
    let mut heap = HeapFile::open(&p).unwrap();
    let overflow = heap.allocate_overflow_page().unwrap();
    zero_page(&p, 0);
    heap.enable_mmap();
    let before = std::fs::read(&p).unwrap();
    assert_lost_page(
        heap.write_overflow_page(overflow, OVERFLOW_CHAIN_END, b"new", 1),
        0,
    );
    assert_lost_page(heap.flush(), 0);
    assert_lost_page(heap.for_each_row(|_, _| {}), 0);
    assert!(std::fs::read(&p).unwrap() == before);
}

#[test]
fn overflow_metadata_walks_refuse_a_lost_chain_page() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("chain.heap");
    let mut heap = HeapFile::create(&p).unwrap();
    let overflow = heap.allocate_overflow_page().unwrap();
    heap.write_overflow_page(overflow, OVERFLOW_CHAIN_END, b"value", 1)
        .unwrap();
    heap.flush().unwrap();
    zero_page(&p, overflow);
    assert_lost_page(heap.overflow_chain_pages(overflow), overflow);
    assert_lost_page(
        heap.sweep_unreferenced_overflow(&Default::default()),
        overflow,
    );
}

/// The rule asks for a page type, not a checksum. A page last written before
/// checksums (v0.4.1) can sit below a recorded count in a restored directory:
/// the open sweep stamps it in place without changing its LSN, so an
/// incremental backup taken later does not ship the stamped image, and the
/// restore pairs the old image with the newer superblock. That page holds its
/// rows and must keep reading under validate-if-present.
#[test]
fn legacy_unchecksummed_page_below_the_written_count_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("l.heap");
    let rids = heap_rows(&p, 40);
    let victim = rids[5];
    assert!(HeapFile::open(&p).unwrap().written_pages() > victim.page_id);

    // Clear the checksum flag: the page as a pre-v0.4.1 build wrote it.
    let flag_at = victim.page_id as u64 * PAGE_SIZE as u64 + 5;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&p)
        .unwrap();
    let mut flags = [0u8; 1];
    f.read_exact_at(&mut flags, flag_at).unwrap();
    f.write_all_at(&[flags[0] & !1], flag_at).unwrap();
    f.sync_all().unwrap();

    let mut read_only = HeapFile::open_read_only(&p).expect("a legacy page below the count opens");
    let row = read_only.get(victim).unwrap().expect("its row reads back");
    assert!(row.starts_with(b"row-0005-"));
    read_only.enable_mmap();
    assert_eq!(read_only.get(victim).unwrap(), Some(row));
    drop(read_only);
    let heap = HeapFile::open(&p).expect("a writable open accepts it too");
    assert!(heap.get(victim).unwrap().is_some());
}

/// The file length that covers the written pages was fsynced with them, so a
/// heap that is shorter than its count lost whole pages.
#[test]
fn heap_truncated_below_the_written_count_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("z.heap");
    heap_rows(&p, 200);
    let written = HeapFile::open(&p).unwrap().written_pages();
    let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    f.set_len((written as u64 - 2) * PAGE_SIZE as u64).unwrap();
    drop(f);

    let err = HeapFile::open(&p)
        .err()
        .expect("truncated heap must not open");
    assert_eq!(kind(&err), Some(StorageErrorKind::CorruptData), "{err}");
    assert!(err.to_string().contains("truncated"), "{err}");
}

/// A restore that assembles a heap from pages of different snapshots clears
/// the count it cannot vouch for (the incremental chain restore does, when
/// page 0 did not ship). The cleared superblock still verifies, the heap
/// opens unchecked, and its next flush records a fresh count.
#[test]
fn a_cleared_count_lets_an_assembled_heap_open_and_records_again() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("r.heap");
    heap_rows(&p, 100);
    let written = HeapFile::open(&p).unwrap().written_pages();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(3 * PAGE_SIZE as u64)
        .unwrap();
    assert!(written > 3);
    assert!(
        HeapFile::open(&p).is_err(),
        "a short file under a count is refused"
    );

    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&p)
        .unwrap();
    let mut page0 = [0u8; PAGE_SIZE];
    f.read_exact_at(&mut page0, 0).unwrap();
    // The incremental restore helper must not turn a damaged image into a
    // valid one by clearing the count and recomputing its checksum.
    let mut damaged = page0;
    damaged[35] ^= 1;
    let original = damaged;
    let err = powdb_storage::heap::clear_written_pages_in_superblock(&mut damaged).unwrap_err();
    assert_eq!(kind(&err), Some(StorageErrorKind::PageCorrupt));
    assert_eq!(damaged, original);
    assert!(powdb_storage::heap::clear_written_pages_in_superblock(&mut page0).unwrap());
    assert!(
        !powdb_storage::heap::clear_written_pages_in_superblock(&mut page0).unwrap(),
        "clearing twice changes nothing"
    );
    f.write_all_at(&page0, 0).unwrap();
    f.sync_all().unwrap();

    let mut heap = HeapFile::open(&p).expect("the cleared superblock verifies and opens");
    assert_eq!(heap.written_pages(), 0);
    heap.insert(b"after the restore").unwrap();
    heap.flush().unwrap();
    assert_eq!(heap.written_pages(), heap.num_pages());

    // A data page is never mistaken for a superblock.
    let mut data_page = [0u8; PAGE_SIZE];
    f.read_exact_at(&mut data_page, PAGE_SIZE as u64).unwrap();
    let before = data_page;
    assert!(!powdb_storage::heap::clear_written_pages_in_superblock(&mut data_page).unwrap());
    assert_eq!(data_page, before);
}

#[test]
fn zeroed_written_count_does_not_disable_superblock_verification() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("damaged.heap");
    let victim = heap_rows(&p, 30)[0];
    let file = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    file.write_all_at(&[0; 4], 35).unwrap();
    zero_page(&p, victim.page_id);
    let before = std::fs::read(&p).unwrap();
    for open in [HeapFile::open_read_only, HeapFile::open] {
        let err = open(&p)
            .err()
            .expect("stale CRC must fail before page repair");
        assert_eq!(kind(&err), Some(StorageErrorKind::PageCorrupt));
        assert!(std::fs::read(&p).unwrap() == before);
    }
}

/// A heap written before the count existed carries 0 there. It opens exactly
/// as before, zero page included, and starts recording at its first flush.
#[test]
fn heap_without_a_recorded_count_opens_unchanged_and_starts_recording() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("z.heap");
    let rids = heap_rows(&p, 200);
    // Rewrite the superblock as a pre-v0.31.0 build left it: no count. The
    // count sits right after the first-data-page word, at byte 35.
    {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&p)
            .unwrap();
        let mut page0 = [0u8; PAGE_SIZE];
        f.read_exact_at(&mut page0, 0).unwrap();
        page0[35..39].copy_from_slice(&0u32.to_le_bytes());
        let mut page = powdb_storage::page::Page::from_bytes(&page0).unwrap();
        page.stamp_checksum();
        f.write_all_at(page.as_bytes(), 0).unwrap();
    }
    // Pre-v0.31.0 directories can hold zero pages left by a crash; they open
    // as empty pages, as they always did.
    zero_page(&p, rids[30].page_id);
    let mut heap = HeapFile::open(&p).unwrap();
    assert_eq!(heap.written_pages(), 0);
    assert_eq!(heap.get(rids[30]).unwrap(), None);
    heap.flush().unwrap();
    let pages = heap.num_pages();
    assert_eq!(heap.written_pages(), pages);
    drop(heap);
    assert_eq!(HeapFile::open(&p).unwrap().written_pages(), pages);
}

fn schema() -> Schema {
    Schema {
        table_name: "T".into(),
        columns: vec![
            ColumnDef {
                name: "id".into(),
                type_id: TypeId::Int,
                required: true,
                position: 0,
            },
            ColumnDef {
                name: "pad".into(),
                type_id: TypeId::Str,
                required: true,
                position: 1,
            },
        ],
    }
}

fn row(i: i64) -> Vec<Value> {
    vec![Value::Int(i), Value::Str("x".repeat(300))]
}

fn heap_file(dir: &Path) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "heap"))
        .expect("heap file")
}

fn ids(cat: &Catalog) -> Vec<i64> {
    let mut ids: Vec<i64> = cat
        .scan("T")
        .unwrap()
        .map(|item| match item.unwrap().1[0] {
            Value::Int(i) => i,
            ref other => panic!("unexpected id {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// The catalog-level repro: checkpoint, close, zero a page. The directory used
/// to reopen with 12 of 200 rows silently gone.
#[test]
fn catalog_refuses_a_zeroed_page_that_was_checkpointed() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema()).unwrap();
        for i in 0..200 {
            cat.insert("T", &row(i)).unwrap();
        }
        cat.checkpoint().unwrap();
    }
    zero_page(&heap_file(dir.path()), 3);
    let err = Catalog::open(dir.path())
        .err()
        .expect("a checkpointed page that reads back as zeros must be refused");
    assert_eq!(kind(&err), Some(StorageErrorKind::PageCorrupt), "{err}");
    assert!(err.to_string().contains("heap page 3"), "{err}");
}

/// The state a crash legitimately leaves: pages allocated after the last
/// checkpoint whose writes never reached disk (zeros, or missing from the end
/// of the file). The WAL still holds their committed rows, so the directory
/// must open and replay must restore every row.
#[test]
fn pages_allocated_after_the_last_checkpoint_may_read_as_zeros_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let written;
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema()).unwrap();
        for i in 0..50 {
            cat.insert("T", &row(i)).unwrap();
        }
        cat.checkpoint().unwrap();
        written = cat.get_table("T").unwrap().heap.written_pages();
        assert!(written > 1, "the checkpoint must record its pages");
        for i in 50..250 {
            cat.insert("T", &row(i)).unwrap();
        }
        cat.sync_wal().unwrap();
        // Hard crash: no Drop, no checkpoint.
        std::mem::forget(cat);
    }
    let heap = heap_file(dir.path());
    let len = std::fs::metadata(&heap).unwrap().len();
    let pages = (len / PAGE_SIZE as u64) as u32;
    assert!(
        pages > written + 2,
        "the post-checkpoint rows must have grown the file"
    );
    // Every page past the count lost its write, and the last one never made
    // it into the file length either.
    for page_id in written..pages {
        zero_page(&heap, page_id);
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&heap)
        .unwrap()
        .set_len((pages as u64 - 1) * PAGE_SIZE as u64)
        .unwrap();

    let cat = Catalog::open(dir.path()).expect("a legitimate crash state must open");
    assert_eq!(ids(&cat), (0..250).collect::<Vec<_>>());
    cat.get_table("T").unwrap().heap.verify_integrity().unwrap();
}

/// A rolled-back transaction leaves the pages it allocated on disk without
/// ever writing its rows there. Those pages must not read as lost writes
/// once a later checkpoint counts them.
#[test]
fn pages_a_rolled_back_transaction_allocated_are_not_lost_writes() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema()).unwrap();
        for i in 0..20 {
            cat.insert("T", &row(i)).unwrap();
        }
        cat.checkpoint().unwrap();
        cat.begin_transaction().unwrap();
        for i in 20..220 {
            cat.insert("T", &row(i)).unwrap();
        }
        cat.rollback_to_last_sync().unwrap();
        for i in 220..230 {
            cat.insert("T", &row(i)).unwrap();
        }
        cat.checkpoint().unwrap();
    }
    let cat = Catalog::open(dir.path()).expect("rolled-back pages are not lost writes");
    let mut expected: Vec<i64> = (0..20).collect();
    expected.extend(220..230);
    assert_eq!(ids(&cat), expected);
    cat.get_table("T").unwrap().heap.verify_integrity().unwrap();
}

/// WAL replay grows the file up to the highest page a record names. A page in
/// between that no record names (here: free pages a rolled-back transaction
/// left past the checkpoint, below the overflow pages a later spill
/// allocated) used to be grown as zeros, and replay's closing flush then
/// counted it as written. The next open would have read it as a lost write.
#[test]
fn pages_replay_grows_the_file_through_are_not_lost_writes() {
    let dir = tempfile::tempdir().unwrap();
    let written;
    {
        let mut cat = Catalog::create(dir.path()).unwrap();
        cat.create_table(schema()).unwrap();
        for i in 0..20 {
            cat.insert("T", &row(i)).unwrap();
        }
        cat.checkpoint().unwrap();
        written = cat.get_table("T").unwrap().heap.written_pages();
        cat.begin_transaction().unwrap();
        for i in 20..220 {
            cat.insert("T", &row(i)).unwrap();
        }
        cat.rollback_to_last_sync().unwrap();
        // A spilled value: its overflow pages extend the file past the free
        // pages the rollback left, and its records name only those pages.
        cat.insert("T", &vec![Value::Int(1000), Value::Str("y".repeat(20_000))])
            .unwrap();
        cat.sync_wal().unwrap();
        std::mem::forget(cat);
    }
    // The crash lost every heap write since the checkpoint, file length too.
    std::fs::OpenOptions::new()
        .write(true)
        .open(heap_file(dir.path()))
        .unwrap()
        .set_len(written as u64 * PAGE_SIZE as u64)
        .unwrap();
    let mut expected: Vec<i64> = (0..20).collect();
    expected.push(1000);
    {
        let cat = Catalog::open(dir.path()).expect("replay after a crash");
        assert_eq!(ids(&cat), expected);
        assert!(cat.get_table("T").unwrap().heap.written_pages() > written + 2);
    }
    let cat = Catalog::open(dir.path()).expect("pages replay grew through are not lost writes");
    assert_eq!(ids(&cat), expected);
    cat.get_table("T").unwrap().heap.verify_integrity().unwrap();
}
