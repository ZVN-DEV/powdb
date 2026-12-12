//! ENG-9355 through the engine: storage damage is an error, and a crash's
//! legitimate leftovers are not damage.
//!
//! - A table page that reads back as all zeros used to open cleanly and lose
//!   its rows without a word, point lookups through the unique index
//!   included. It is now refused at open.
//! - Pages allocated after the last checkpoint may still read as zeros (or be
//!   missing) after a crash. That directory must keep opening, with every
//!   acknowledged row back from the WAL.
//! - A stored row that does not fit its table's column layout used to panic
//!   the row decoder, which aborts a release build on every read of the
//!   table. It is now a `CorruptData` query error.

use powdb_query::executor::Engine;
use powdb_query::result::{QueryError, QueryResult};
use powdb_storage::error::StorageErrorKind;
use powdb_storage::page::{Page, PAGE_SIZE};
use powdb_storage::types::Value;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

fn heap_file(dir: &Path) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "heap"))
        .expect("heap file")
}

fn page_count(path: &Path) -> u32 {
    (std::fs::metadata(path).unwrap().len() / PAGE_SIZE as u64) as u32
}

/// The written-page count the heap superblock records (bytes 35..39 of page 0).
fn written_pages(path: &Path) -> u32 {
    let f = std::fs::File::open(path).unwrap();
    let mut bytes = [0u8; 4];
    f.read_exact_at(&mut bytes, 35).unwrap();
    u32::from_le_bytes(bytes)
}

fn zero_page(path: &Path, page_id: u32) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.write_all_at(&[0u8; PAGE_SIZE], page_id as u64 * PAGE_SIZE as u64)
        .unwrap();
    f.sync_all().unwrap();
}

fn count(engine: &mut Engine) -> i64 {
    match engine.execute_powql("count(T)").unwrap() {
        QueryResult::Scalar(Value::Int(n)) => n,
        other => panic!("unexpected count result {other:?}"),
    }
}

fn found(engine: &mut Engine, id: i64) -> bool {
    match engine
        .execute_powql(&format!("T filter .id = {id}"))
        .unwrap()
    {
        QueryResult::Rows { rows, .. } => rows.len() == 1,
        other => panic!("unexpected lookup result {other:?}"),
    }
}

fn insert_rows(engine: &mut Engine, ids: std::ops::Range<i64>) {
    let pad = "x".repeat(300);
    for id in ids {
        engine
            .execute_powql(&format!(r#"insert T {{ id := {id}, pad := "{pad}" }}"#))
            .unwrap();
    }
}

/// The reviewer's engine repro: 200 rows, one checkpointed page zeroed. The
/// reopen used to succeed with 188 rows and 12 silently missing ids.
#[test]
fn zeroed_table_page_is_refused_at_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut engine = Engine::new(dir.path()).unwrap();
        engine
            .execute_powql("type T { required unique id: int, pad: str }")
            .unwrap();
        insert_rows(&mut engine, 0..200);
        engine.catalog_mut().checkpoint().unwrap();
    }
    let heap = heap_file(dir.path());
    assert!(written_pages(&heap) > 3, "the checkpoint records page 3");
    zero_page(&heap, 3);

    let err = match Engine::new(dir.path()) {
        Ok(mut engine) => panic!(
            "a zeroed page with live rows was accepted: count(T) = {}",
            count(&mut engine)
        ),
        Err(err) => err,
    };
    assert!(err.to_string().contains("all zeros"), "{err}");
}

/// A crash after the checkpoint: every page allocated since then is lost
/// from disk (zeros, and the last one not even in the file). Those pages are
/// at or past the recorded count, so this is the state a power loss can
/// leave, and recovery must open it and replay every acknowledged row.
#[test]
fn pages_a_crash_left_unwritten_still_open_with_every_acknowledged_row() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut engine = Engine::new(dir.path()).unwrap();
        engine
            .execute_powql("type T { required unique id: int, pad: str }")
            .unwrap();
        insert_rows(&mut engine, 0..100);
        engine.catalog_mut().checkpoint().unwrap();
        insert_rows(&mut engine, 100..250);
        std::mem::forget(engine); // kill -9: no checkpoint, no clean close
    }
    let heap = heap_file(dir.path());
    let written = written_pages(&heap);
    let pages = page_count(&heap);
    assert!(written > 1, "the checkpoint must record its pages");
    assert!(
        pages > written + 2,
        "the post-checkpoint inserts must allocate pages ({pages} pages, {written} written)"
    );
    for page_id in written..pages {
        zero_page(&heap, page_id);
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&heap)
        .unwrap()
        .set_len((pages as u64 - 1) * PAGE_SIZE as u64)
        .unwrap();

    let mut engine = Engine::new(dir.path()).expect("a crash's unwritten pages must not refuse");
    assert_eq!(count(&mut engine), 250);
    for id in [0, 99, 100, 180, 249] {
        assert!(found(&mut engine, id), "acknowledged row {id} lost");
    }
}

/// Point a row's string offset past the end of the row and restamp the page,
/// so the page passes its checksum and only the row is wrong: the state a
/// catalog/heap layout disagreement leaves. Returns the damaged row's id.
fn damage_one_row(heap: &Path) -> i64 {
    let marker = b"note-0007-";
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(heap)
        .unwrap();
    for page_id in 1..page_count(heap) {
        let mut bytes = [0u8; PAGE_SIZE];
        f.read_exact_at(&mut bytes, page_id as u64 * PAGE_SIZE as u64)
            .unwrap();
        let Some(at) = bytes.windows(marker.len()).position(|w| w == marker) else {
            continue;
        };
        // `T { id: int, note: str, n: int }` stores the note right after its
        // two-entry offset table; the entry just before it is the note's end.
        bytes[at - 2..at].copy_from_slice(&0xfff0u16.to_le_bytes());
        let mut page = Page::from_bytes(&bytes).unwrap();
        page.stamp_checksum();
        f.write_all_at(page.as_bytes(), page_id as u64 * PAGE_SIZE as u64)
            .unwrap();
        f.sync_all().unwrap();
        return 7;
    }
    panic!("row 7 not found in the heap");
}

fn assert_corrupt(result: Result<QueryResult, QueryError>, query: &str) {
    match result {
        Err(QueryError::Storage {
            kind: StorageErrorKind::CorruptData,
            ..
        }) => {}
        other => panic!("{query}: expected a CorruptData error, got {other:?}"),
    }
}

#[test]
fn a_row_that_does_not_fit_its_layout_is_an_error_not_an_abort() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut engine = Engine::new(dir.path()).unwrap();
        engine
            .execute_powql("type T { required unique id: int, note: str, n: int }")
            .unwrap();
        for id in 0..20 {
            engine
                .execute_powql(&format!(
                    r#"insert T {{ id := {id}, note := "note-{id:04}-text", n := {} }}"#,
                    id * 10
                ))
                .unwrap();
        }
        engine.catalog_mut().checkpoint().unwrap();
    }
    let damaged = damage_one_row(&heap_file(dir.path()));

    let mut engine = Engine::new(dir.path()).expect("a damaged row does not stop the open");
    for query in [
        "T".to_string(),
        format!("T filter .id = {damaged}"),
        format!("T filter .id = {damaged} {{ .note }}"),
        "T order .note limit 3".to_string(),
        "T { .id, .note }".to_string(),
    ] {
        let result = engine.execute_powql(&query);
        assert_corrupt(result, &query);
    }
    // Rows the damage does not touch still read.
    assert!(found(&mut engine, 3));
    assert_eq!(count(&mut engine), 20);
}
