//! ENG-9327: an index file has no fixed load-size cap.
//!
//! `BTree::load` used to refuse any file over 512 MiB while `save_to` wrote one
//! without complaint, so a table whose index outgrew the cap made the whole
//! database refuse to open. These cases build files one byte past that old cap
//! as sparse files (the large key payload is a hole, so they cost almost no
//! disk) and check both halves of the fix through the real load path:
//!
//! - a valid file past the old cap loads, and
//! - an oversize file PowDB did not write (garbage, or a valid file cut short)
//!   is refused with a checksum error before a buffer the size of the file is
//!   allocated.
//!
//! One synchronous test: the counting allocator tracks process-wide
//! allocations, so nothing else may run beside the tracked loads.
use powdb_storage::btree::BTree;
use powdb_storage::types::RowId;
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct CountingAllocator;
static TRACK: AtomicBool = AtomicBool::new(false);
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

fn allocated(bytes: usize) {
    if TRACK.load(Ordering::Relaxed) {
        ALLOCATED.fetch_add(bytes, Ordering::Relaxed);
    }
}

// SAFETY: forwarding preserves System's pointer/layout contract; counters never
// allocate. This binary has one synchronous test and tracks only BTree::load.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forward the caller's layout unchanged.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forward the original allocation pointer and layout.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: forward the allocation and requested size unchanged.
        let next = unsafe { System.realloc(ptr, layout, size) };
        if !next.is_null() {
            allocated(size);
        }
        next
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// One byte past the cap `BTree::load` enforced before ENG-9327.
const OLD_CAP_PLUS_ONE: u64 = 512 * 1024 * 1024 + 1;

/// Header (14) + leaf tag (1) + key count (4) + `Str` tag (1) + `Str` length (4).
const PREFIX_LEN: u64 = 24;
/// RID (6) + next-leaf flag (1).
const SUFFIX_LEN: u64 = 7;
const CRC_LEN: u64 = 4;

/// Write a valid v1 `BIDX` file of exactly `OLD_CAP_PLUS_ONE` bytes, encoded
/// as `BTree::save_to` encodes it: one leaf holding one `Str` key made of NUL
/// bytes. The key payload is never written, so it stays a hole in a sparse
/// file and reads back as zeros.
fn write_valid_oversize_index(path: &Path, rid: RowId) {
    let key_len = OLD_CAP_PLUS_ONE - PREFIX_LEN - SUFFIX_LEN - CRC_LEN;

    let mut prefix = b"BIDX".to_vec();
    prefix.extend_from_slice(&1u16.to_le_bytes()); // v1: unique column index
    prefix.extend_from_slice(&0u32.to_le_bytes()); // root
    prefix.extend_from_slice(&1u32.to_le_bytes()); // node count
    prefix.push(1); // leaf
    prefix.extend_from_slice(&1u32.to_le_bytes()); // key count
    prefix.push(4); // Str
    prefix.extend_from_slice(&u32::try_from(key_len).unwrap().to_le_bytes());
    assert_eq!(prefix.len() as u64, PREFIX_LEN);

    let mut suffix = rid.page_id.to_le_bytes().to_vec();
    suffix.extend_from_slice(&rid.slot_index.to_le_bytes());
    suffix.push(0); // no next leaf
    assert_eq!(suffix.len() as u64, SUFFIX_LEN);

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&prefix);
    let zeros = vec![0u8; 1 << 20];
    let mut left = key_len;
    while left > 0 {
        let n = left.min(zeros.len() as u64) as usize;
        hasher.update(&zeros[..n]);
        left -= n as u64;
    }
    hasher.update(&suffix);

    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(&prefix).unwrap();
    f.seek(SeekFrom::Current(i64::try_from(key_len).unwrap()))
        .unwrap();
    f.write_all(&suffix).unwrap();
    f.write_all(&hasher.finalize().to_le_bytes()).unwrap();
    f.sync_all().unwrap();
    assert_eq!(f.metadata().unwrap().len(), OLD_CAP_PLUS_ONE);
}

/// Load `path`, returning the error and the bytes allocated while loading.
fn load_tracked(path: &Path) -> (std::io::Error, usize) {
    ALLOCATED.store(0, Ordering::Relaxed);
    TRACK.store(true, Ordering::Relaxed);
    let result = BTree::load(path);
    TRACK.store(false, Ordering::Relaxed);
    let total = ALLOCATED.load(Ordering::Relaxed);
    (
        result.err().expect("loaded a file PowDB did not write"),
        total,
    )
}

#[test]
fn index_past_old_size_cap_reopens_and_oversize_garbage_is_refused_in_bounded_memory() {
    // Far below the ~512 MiB a full read would allocate, far above the
    // streaming checksum pass's fixed chunk.
    const BOUNDED: usize = 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();

    // Garbage: a plausible header, then a hole, with a zero checksum trailer.
    let garbage = dir.path().join("garbage.idx");
    {
        let mut f = std::fs::File::create(&garbage).unwrap();
        f.write_all(b"BIDX\x01\x00").unwrap();
        f.set_len(OLD_CAP_PLUS_ONE).unwrap();
    }
    let (error, total) = load_tracked(&garbage);
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
    assert!(
        error.to_string().contains("checksum mismatch"),
        "oversize garbage must fail its checksum, not a size cap: {error}"
    );
    assert!(total < BOUNDED, "refusing garbage allocated {total} bytes");
    std::fs::remove_file(&garbage).unwrap();

    // A valid index one byte past the old cap reopens.
    let path = dir.path().join("big.idx");
    let rid = RowId {
        page_id: 7,
        slot_index: 3,
    };
    write_valid_oversize_index(&path, rid);
    {
        let tree = BTree::load(&path).expect("valid index past the old 512 MiB cap must load");
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.format_version(), 1);
        assert_eq!(tree.raw_range_rids(None, None), vec![rid]);
    }

    // The same file cut short by one byte is refused, still without reading it
    // into memory.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(OLD_CAP_PLUS_ONE - 1)
        .unwrap();
    let (error, total) = load_tracked(&path);
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
    assert!(
        error.to_string().contains("checksum mismatch"),
        "truncated index must fail its checksum: {error}"
    );
    assert!(
        total < BOUNDED,
        "refusing a truncated file allocated {total} bytes"
    );
}
