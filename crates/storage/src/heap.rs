use crate::disk::{read_pages_verified, AlignedPageBuf, DiskManager};
use crate::error::StorageError;
use crate::page::{
    iter_page_slots, verify_page_layout_bytes, Page, PageType, SlotPlacement, UpdateFit,
    MAX_ROW_DATA_SIZE, PAGE_SIZE, SLOT_ENTRY_SIZE,
};
use crate::row::{row_is_v2, validate_row_format};
use crate::types::RowId;
use rustc_hash::FxHashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

pub const HEAP_MAGIC: &[u8; 5] = b"PHEAP";
/// The heap superblock version a fresh heap is created with. A database that
/// never spills a value stays at v2 forever and remains readable by pre-v0.11
/// binaries (door D4 / section 3.8).
pub const HEAP_FORMAT_VERSION: u16 = 2;
/// Superblock version once the heap has stored at least one overflow chain.
/// Bumped lazily on the FIRST chain write; old binaries refuse v3 outright
/// (correct: they would misread Overflow pages mid-scan).
pub const HEAP_FORMAT_VERSION_WITH_OVERFLOW: u16 = 3;
const HEAP_SUPERBLOCK_OFFSET: usize = crate::page::PAGE_HEADER_SIZE;
const HEAP_SUPERBLOCK_FIRST_DATA_PAGE: u32 = 1;
const HEAP_SUPERBLOCK_VERSION_OFFSET: usize = HEAP_SUPERBLOCK_OFFSET + HEAP_MAGIC.len();
/// Byte offset of the superblock's written-page count, right after the
/// `first_data_page` word (magic 5 + version 2 + flags 2 + page size 2 +
/// first data page 4). See [`HeapFile::written_pages`].
///
/// Builds before v0.31.0 never wrote these bytes, so they read as 0 there,
/// which this build treats as "no count recorded". Those builds also never
/// read them, so a heap carrying a count still opens on them unchanged.
const HEAP_SUPERBLOCK_WRITTEN_PAGES_OFFSET: usize = HEAP_SUPERBLOCK_VERSION_OFFSET + 2 + 2 + 2 + 4;

fn heap_superblock_page_versioned(version: u16) -> Page {
    let page = Page::new(0, PageType::Meta);
    let mut bytes = *page.as_bytes();
    let mut pos = HEAP_SUPERBLOCK_OFFSET;
    bytes[pos..pos + HEAP_MAGIC.len()].copy_from_slice(HEAP_MAGIC);
    pos += HEAP_MAGIC.len();
    bytes[pos..pos + 2].copy_from_slice(&version.to_le_bytes());
    pos += 2;
    bytes[pos..pos + 2].copy_from_slice(&0u16.to_le_bytes()); // flags
    pos += 2;
    bytes[pos..pos + 2].copy_from_slice(&(PAGE_SIZE as u16).to_le_bytes());
    pos += 2;
    bytes[pos..pos + 4].copy_from_slice(&HEAP_SUPERBLOCK_FIRST_DATA_PAGE.to_le_bytes());
    let mut page = Page::from_bytes(&bytes).expect("fresh heap superblock is a valid page");
    page.stamp_checksum();
    page
}

fn heap_superblock_page() -> Page {
    heap_superblock_page_versioned(HEAP_FORMAT_VERSION)
}

/// What page 0 of a heap file says about the file.
struct SuperblockInfo {
    /// 0 for a legacy pre-superblock (v1) heap.
    first_data_page: u32,
    version: u16,
    /// See [`HeapFile::written_pages`]. 0 when none was recorded.
    written_pages: u32,
}

/// Parse page 0. New code accepts versions 2 and 3; a `first_data_page` of 0
/// signals a legacy pre-superblock (v1) heap.
fn read_superblock(buf: &[u8; PAGE_SIZE]) -> io::Result<SuperblockInfo> {
    if buf[4] != PageType::Meta as u8 {
        Page::verify_bytes(buf).map_err(io::Error::from)?;
        // Legacy heap v1 (pre-v0.5.0 writers): no page-0 superblock, data
        // pages start at page 0. Superseded by the v2 superblock in v0.5.0;
        // removable since v0.9.0 per the docs/FORMAT.md support policy, kept
        // deliberately.
        return Ok(SuperblockInfo {
            first_data_page: 0,
            version: 1,
            written_pages: 0,
        });
    }
    let mut pos = HEAP_SUPERBLOCK_OFFSET;
    if &buf[pos..pos + HEAP_MAGIC.len()] != HEAP_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad heap superblock magic",
        ));
    }
    pos += HEAP_MAGIC.len();
    let version = u16::from_le_bytes(buf[pos..pos + 2].try_into().expect("2-byte heap version"));
    pos += 2;
    if version != HEAP_FORMAT_VERSION && version != HEAP_FORMAT_VERSION_WITH_OVERFLOW {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported heap format version: {version}"),
        ));
    }
    pos += 2; // flags
    let page_size = u16::from_le_bytes(buf[pos..pos + 2].try_into().expect("2-byte page size"));
    pos += 2;
    if page_size as usize != PAGE_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported heap page size: {page_size}"),
        ));
    }
    let first_data_page = u32::from_le_bytes(
        buf[pos..pos + 4]
            .try_into()
            .expect("4-byte first data page"),
    );
    let written_pages = superblock_written_pages(buf);
    if written_pages != 0 {
        // The count decides whether a page that reads back as zeros is a
        // lost write, so it is only trusted from a superblock whose own
        // checksum holds. Every build that records a count stamps the page.
        if !crate::page::page_was_written(buf) || !crate::page::page_bytes_have_checksum(buf) {
            return Err(StorageError::PageCorrupt(format!(
                "heap superblock records {written_pages} written pages but carries no checksum"
            ))
            .into());
        }
    }
    // A damaged count can itself read as zero. Verify any existing stamp
    // before treating this as a legacy heap without a recorded count.
    Page::verify_bytes(buf).map_err(io::Error::from)?;
    Ok(SuperblockInfo {
        first_data_page,
        version,
        written_pages,
    })
}

#[inline]
fn superblock_written_pages(buf: &[u8; PAGE_SIZE]) -> u32 {
    u32::from_le_bytes(
        buf[HEAP_SUPERBLOCK_WRITTEN_PAGES_OFFSET..HEAP_SUPERBLOCK_WRITTEN_PAGES_OFFSET + 4]
            .try_into()
            .expect("4-byte written page count"),
    )
}

/// Clear the written-page count (see [`HeapFile::written_pages`]) in a heap
/// superblock image, restamping its checksum. Returns whether `page0` changed:
/// it is left alone unless it is a superblock that records a count.
///
/// For a tool that assembles a heap file from pages of different moments,
/// which is what restoring an incremental backup chain does. The count only
/// describes the file that recorded it, and a superblock carried over from an
/// earlier snapshot can claim pages the assembled file lacks or holds from
/// another incarnation of the table. With no count the heap checks nothing
/// and opens as before v0.31.0; its next checkpoint records a fresh count.
pub fn clear_written_pages_in_superblock(page0: &mut [u8; PAGE_SIZE]) -> io::Result<bool> {
    if read_superblock(page0)?.written_pages == 0 {
        return Ok(false);
    }
    let mut cleared = *page0;
    cleared[HEAP_SUPERBLOCK_WRITTEN_PAGES_OFFSET..HEAP_SUPERBLOCK_WRITTEN_PAGES_OFFSET + 4]
        .copy_from_slice(&0u32.to_le_bytes());
    let mut page = Page::from_bytes(&cleared)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "corrupt heap superblock"))?;
    page.stamp_checksum();
    page0.copy_from_slice(page.as_bytes());
    Ok(true)
}

/// The refusal for a page below the heap's written-page count that does not
/// look like a page the write path produced. Kept out of line: no correct
/// heap ever reaches it.
#[cold]
#[inline(never)]
fn lost_page_error(page_id: u32, written_pages: u32, buf: &[u8]) -> StorageError {
    if buf.iter().all(|&b| b == 0) {
        StorageError::PageCorrupt(format!(
            "heap page {page_id} reads back as all zeros, but the heap recorded {written_pages} \
             written pages: a write to it was lost or the storage erased it"
        ))
    } else {
        StorageError::PageCorrupt(format!(
            "heap page {page_id} has page type 0, but the heap recorded {written_pages} written \
             pages: its header was lost or erased"
        ))
    }
}

/// The written-page rule for a page read at run time, after its own
/// verification passed: below the superblock's written-page count a page must
/// carry a page type (see `HeapFile::written_pages`). A page of zeros passes
/// [`Page::verify_bytes`], because it has no checksum flag and is read as a
/// legacy page, and that is how a lost write reads back.
#[inline(always)]
fn check_written(buf: &[u8], page_id: u32, written_pages: u32) -> crate::error::Result<()> {
    if page_id < written_pages && !crate::page::page_was_written(buf) {
        return Err(lost_page_error(page_id, written_pages, buf));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Page id whose next flush write must fail. There is no portable way to
    /// make a real `pwrite` return ENOSPC/EIO on demand, and a mid-flush write
    /// error is precisely the case [`HeapFile::flush_all_dirty`] has to survive
    /// without stranding the pages it has not written yet.
    static HEAP_WRITE_FAILPOINT: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn take_heap_write_failpoint(page_id: u32) -> bool {
    HEAP_WRITE_FAILPOINT.with(|failpoint| {
        if failpoint.get() == Some(page_id) {
            failpoint.set(None);
            true
        } else {
            false
        }
    })
}

/// `DiskManager::write_page` as the flush path calls it, with the test-only
/// failure injection point above. A free function so it can be called while a
/// page is borrowed out of `dirty_buffer`.
fn write_page_flushing(disk: &mut DiskManager, page_id: u32, data: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    if take_heap_write_failpoint(page_id) {
        return Err(io::Error::other(format!(
            "injected write failure on page {page_id}"
        )));
    }
    disk.write_page(page_id, data)
}

/// The error WAL replay returns when a heap page does not match the record
/// being redone onto it. Replay refuses instead of guessing: every guess it
/// used to make (report an occupied slot as already placed, relocate a row
/// into a slot of its own choosing) lost or duplicated committed rows.
fn replay_mismatch(rid: RowId, why: &str) -> io::Error {
    StorageError::WalReplay(format!(
        "replay: page {} slot {}: {why}; the heap does not match the write-ahead log",
        rid.page_id, rid.slot_index
    ))
    .into()
}

/// What a WAL replay primitive found at the RowId a record names
/// ([`HeapFile::redo_insert`], [`HeapFile::redo_update`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedoOutcome {
    /// The slot now holds the logged bytes.
    Applied,
    /// The slot already holds a different row. Insert only.
    Occupied,
    /// The slot exists and is deleted.
    Deleted,
    /// The bytes do not fit at that slot even after compaction. Nothing moved.
    NoRoom,
}

/// Default ceiling on unflushed heap pages held in memory: 256 MiB, charged
/// across every table in a catalog. Mirrors the per-query byte budget in
/// `powdb-query`'s `mem_budget`.
///
/// A default, not a hard ceiling: operators raise or lower it with
/// `POWDB_DIRTY_PAGE_BUDGET` (the server reads that env var and applies it via
/// [`crate::catalog::Catalog::set_dirty_page_budget_bytes`]), the same way
/// `POWDB_QUERY_MEMORY_LIMIT` overrides the per-query budget. A host with the
/// RAM for a larger bulk-load transaction can raise it; a memory-capped host
/// should lower it.
pub const DEFAULT_DIRTY_PAGE_BUDGET: usize = 256 * 1024 * 1024;

/// Shared accounting for dirty (mutated but not yet written) heap pages.
///
/// `dirty_buffer` is otherwise uncapped, and its only drains
/// ([`HeapFile::flush_all_dirty`], [`HeapFile::discard_dirty`]) may not run
/// mid-transaction: a large enough transaction pins unbounded memory, and
/// under `panic = "abort"` an allocation failure kills the whole process
/// rather than the statement. One budget is shared by every heap a catalog
/// owns so the cap covers the engine, not a single table.
///
/// Outside an explicit transaction an over-budget heap simply writes its
/// buffer out (which is what scans and checkpoints already do). Inside one it
/// cannot: ROLLBACK works by *discarding* the unflushed pages, so spilling
/// them would make the transaction unrollbackable. There the mutation is
/// refused with [`StorageError::TransactionTooLarge`].
pub struct DirtyPageBudget {
    pages: AtomicUsize,
    limit_bytes: AtomicUsize,
    rollback_pinned: AtomicBool,
}

impl Default for DirtyPageBudget {
    fn default() -> Self {
        Self::new(DEFAULT_DIRTY_PAGE_BUDGET)
    }
}

impl DirtyPageBudget {
    pub fn new(limit_bytes: usize) -> Self {
        DirtyPageBudget {
            pages: AtomicUsize::new(0),
            limit_bytes: AtomicUsize::new(limit_bytes),
            rollback_pinned: AtomicBool::new(false),
        }
    }

    pub fn limit_bytes(&self) -> usize {
        self.limit_bytes.load(Ordering::Relaxed)
    }

    pub fn set_limit_bytes(&self, limit_bytes: usize) {
        self.limit_bytes.store(limit_bytes, Ordering::Relaxed);
    }

    /// Pages currently buffered across every heap sharing this budget.
    pub fn charged_pages(&self) -> usize {
        self.pages.load(Ordering::Relaxed)
    }

    /// Set while an explicit transaction is open: the buffered pages are the
    /// only copy of the pre-COMMIT state, so they must not be spilled to disk.
    pub fn set_rollback_pinned(&self, pinned: bool) {
        self.rollback_pinned.store(pinned, Ordering::Relaxed);
    }

    pub fn is_rollback_pinned(&self) -> bool {
        self.rollback_pinned.load(Ordering::Relaxed)
    }

    /// Reserve room for one more buffered page. `false` means the budget is
    /// full; nothing is charged in that case.
    fn try_charge_page(&self) -> bool {
        let limit_pages = self.limit_bytes.load(Ordering::Relaxed) / PAGE_SIZE;
        if self.pages.fetch_add(1, Ordering::Relaxed) >= limit_pages {
            self.pages.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Charge `pages` without a limit check. Used only when an already
    /// populated heap joins a different budget.
    fn force_charge(&self, pages: usize) {
        self.pages.fetch_add(pages, Ordering::Relaxed);
    }

    /// Saturating on purpose: a wrapped counter would refuse every future
    /// page and turn this guard into the outage it exists to prevent.
    fn release(&self, pages: usize) {
        if pages == 0 {
            return;
        }
        let mut charged = self.pages.load(Ordering::Relaxed);
        loop {
            match self.pages.compare_exchange_weak(
                charged,
                charged.saturating_sub(pages),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => charged = actual,
            }
        }
    }
}

/// A disk read slower than this came from the device rather than the OS page
/// cache. [`HeapFile::visit_many`] then reads the rest of its batch with
/// reader threads.
///
/// A cached 4 KiB read takes about a microsecond; a device read takes tens of
/// microseconds on fast NVMe and far longer on network storage. A cached read
/// that is slow only because the thread was descheduled sends the batch down
/// the threaded path, which is still correct, just slower for that batch.
pub const COLD_PAGE_READ: std::time::Duration = std::time::Duration::from_micros(10);

/// The fewest disk pages a [`HeapFile::visit_many`] batch must need before it
/// may use reader threads at all. Below this, the batch is read serially.
pub const MIN_PARALLEL_PAGES: usize = 8;

/// The disk-bound rows of one [`HeapFile::visit_many`] batch, grouped by page.
///
/// `pages` keeps each distinct page id once, in first-request order. The rows
/// on `pages[g]` form a linked list through `requests`, starting at
/// `first[g]`.
#[derive(Default)]
struct DiskPageGroups {
    group_of: FxHashMap<u32, usize>,
    pages: Vec<u32>,
    first: Vec<usize>,
    requests: Vec<DiskRequest>,
}

struct DiskRequest {
    position: usize,
    slot: u16,
    next: usize,
}

impl DiskPageGroups {
    const END: usize = usize::MAX;

    fn push(&mut self, rid: RowId, position: usize) {
        let group = *self.group_of.entry(rid.page_id).or_insert_with(|| {
            self.pages.push(rid.page_id);
            self.first.push(Self::END);
            self.pages.len() - 1
        });
        self.requests.push(DiskRequest {
            position,
            slot: rid.slot_index,
            next: self.first[group],
        });
        self.first[group] = self.requests.len() - 1;
    }

    /// Hand every requested row on `page` (already CRC-checked) to `f`. The
    /// slot read matches `HeapFile::get`'s disk branch: the count check, the
    /// bounded slot read, then the row-header check.
    fn visit_page<F>(&self, group: usize, page: &[u8], f: &mut F) -> io::Result<()>
    where
        F: FnMut(usize, Option<&[u8]>) -> io::Result<()>,
    {
        let slot_count = crate::page::slot_count_from_page(page);
        let mut next = self.first[group];
        while next != Self::END {
            let request = &self.requests[next];
            let row = if request.slot >= slot_count {
                None
            } else {
                crate::page::slot_bytes_from_page(page, request.slot)
            };
            if let Some(row) = row {
                validate_row_format(row)?;
            }
            f(request.position, row)?;
            next = request.next;
        }
        Ok(())
    }
}

/// Test hooks for [`HeapFile::visit_many`]'s read strategy.
///
/// Built only for this crate's tests and the `testing` feature. Everywhere
/// else `page_reads_look_cold` is a constant `false` the optimizer removes.
pub mod testing {
    #[cfg(any(test, feature = "testing"))]
    thread_local! {
        static COLD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Make every disk read on this thread count as a device read, so a batch
    /// of [`super::MIN_PARALLEL_PAGES`] or more disk pages goes to the reader
    /// threads after its first page. Results must not change.
    #[cfg(any(test, feature = "testing"))]
    pub fn treat_page_reads_as_cold(cold: bool) {
        COLD.with(|flag| flag.set(cold));
    }

    #[cfg(any(test, feature = "testing"))]
    #[inline]
    pub(crate) fn page_reads_look_cold() -> bool {
        COLD.with(std::cell::Cell::get)
    }

    #[cfg(not(any(test, feature = "testing")))]
    #[inline(always)]
    pub(crate) fn page_reads_look_cold() -> bool {
        false
    }
}

/// A single dirty page pinned in memory for write-back coalescing.
///
/// Mission C Phase 1: the previous write path did `read_page + write_page`
/// for every insert/update/delete — two syscalls per row on `insert_batch_1k`
/// and two syscalls per row on `update_by_filter`. Keeping the last-touched
/// page live in memory collapses that to ~one read + one write per PAGE
/// instead of per ROW. For a 1000-row batch into ~40 pages, that's 2000
/// syscalls → 80 syscalls — 25x fewer trips to the OS.
struct HotPage {
    page_id: u32,
    page: Page,
    /// Set to true whenever `page` is mutated. The flush is skipped when
    /// `dirty == false` (e.g., we only read a page and never wrote).
    dirty: bool,
}

#[derive(Clone)]
pub(crate) struct HeapStatementSnapshot {
    original_num_pages: u32,
    before_pages: FxHashMap<u32, Box<Page>>,
    metadata: HeapStatementMetadataSnapshot,
    last_before_page: Option<u32>,
    last_metadata_page: Option<u32>,
}

#[derive(Clone)]
struct HeapStatementMetadataSnapshot {
    original_free_bytes_len: usize,
    original_bucket_of_page_len: usize,
    bucket_low_watermarks: [usize; FREE_BUCKETS],
    page_originals: FxHashMap<u32, (u16, u8)>,
    popped_bucket_originals: Vec<(u8, u32)>,
    original_overflow_len: usize,
    overflow_low_watermark: usize,
    popped_overflow_originals: Vec<u32>,
    overflow_full_original: Option<Vec<u32>>,
    heap_version: u16,
}

impl HeapStatementMetadataSnapshot {
    fn from_heap(heap: &HeapFile) -> Self {
        let mut bucket_low_watermarks = [0; FREE_BUCKETS];
        for (idx, bucket) in heap.free_buckets.iter().enumerate() {
            bucket_low_watermarks[idx] = bucket.len();
        }
        let overflow_len = heap.free_overflow_pages.len();
        HeapStatementMetadataSnapshot {
            original_free_bytes_len: heap.free_bytes.len(),
            original_bucket_of_page_len: heap.bucket_of_page.len(),
            bucket_low_watermarks,
            page_originals: FxHashMap::default(),
            popped_bucket_originals: Vec::new(),
            original_overflow_len: overflow_len,
            overflow_low_watermark: overflow_len,
            popped_overflow_originals: Vec::new(),
            overflow_full_original: None,
            heap_version: HEAP_FORMAT_VERSION,
        }
        .with_heap_version(heap.heap_version)
    }

    fn with_heap_version(mut self, heap_version: u16) -> Self {
        self.heap_version = heap_version;
        self
    }

    fn record_page_original(&mut self, page_id: u32, free: u16, bucket: u8) {
        if (page_id as usize) < self.original_free_bytes_len {
            self.page_originals.entry(page_id).or_insert((free, bucket));
        }
    }

    fn record_bucket_pop(&mut self, bucket: usize, new_len: usize, page_id: u32) {
        if new_len < self.bucket_low_watermarks[bucket] {
            self.bucket_low_watermarks[bucket] = new_len;
            self.popped_bucket_originals.push((bucket as u8, page_id));
        }
    }

    fn record_overflow_pop(&mut self, new_len: usize, page_id: u32) {
        if new_len < self.overflow_low_watermark {
            self.overflow_low_watermark = new_len;
            self.popped_overflow_originals.push(page_id);
        }
    }

    fn ensure_overflow_full_original(&mut self, current: &[u32]) {
        if self.overflow_full_original.is_some() {
            return;
        }
        let prefix_len = self.overflow_low_watermark.min(current.len());
        let mut original = Vec::with_capacity(self.original_overflow_len);
        original.extend_from_slice(&current[..prefix_len]);
        original.extend(self.popped_overflow_originals.iter().rev().copied());
        original.truncate(self.original_overflow_len);
        self.overflow_full_original = Some(original);
    }

    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.page_originals.capacity()
            + self.popped_bucket_originals.capacity()
            + self.popped_overflow_originals.capacity()
            + self
                .overflow_full_original
                .as_ref()
                .map_or(0, Vec::capacity)
    }
}

#[cfg(test)]
impl HeapStatementSnapshot {
    fn metadata_capacity(&self) -> usize {
        self.metadata.capacity()
    }
}

/// Width of one free-space bucket. Narrow enough that the bucket the insert
/// path picks wastes at most this much space per page, wide enough that the
/// whole list is a handful of buckets.
const FREE_BUCKET_BYTES: usize = 64;

/// Number of free-space buckets: one per [`FREE_BUCKET_BYTES`] of a page,
/// plus the top bucket for a completely empty one.
const FREE_BUCKETS: usize = PAGE_SIZE / FREE_BUCKET_BYTES + 1;

/// `bucket_of_page` entry for a page that is not on the free list.
const NO_BUCKET: u8 = u8::MAX;

/// A page with no more than this much reclaimable space is not worth
/// offering to the insert path.
const MIN_USEFUL_FREE: usize = 64;

fn empty_free_buckets() -> Vec<Vec<u32>> {
    (0..FREE_BUCKETS).map(|_| Vec::new()).collect()
}

/// Manages a collection of data pages for storing rows.
/// Tracks which pages have free space for fast insertion.
pub struct HeapFile {
    disk: DiskManager,
    first_data_page: u32,
    /// Reclaimable bytes per page, indexed by page id: what the page could
    /// give a new row once [`Page::compact`] has run, so it counts both the
    /// untouched tail and the space deleted rows left behind. Zero for the
    /// superblock, for overflow-chain pages, and for pages this heap has not
    /// looked at.
    free_bytes: Vec<u16>,
    /// Size-segregated free list over `free_bytes`. Bucket `b` holds pages
    /// that had at least `b * FREE_BUCKET_BYTES` reclaimable bytes when they
    /// were filed, so the first bucket above the one a row falls in is
    /// guaranteed to fit it and allocation never inspects a page that cannot
    /// take the row.
    ///
    /// A page's count changes without its old entries being removed, so
    /// entries go stale; `bucket_of_page` is the authority and a stale id is
    /// dropped when it surfaces. That lazy deletion is what keeps every
    /// update O(1). Before this, `insert` walked a single flat list of every
    /// page with 64 bytes free until one happened to fit, which for rows
    /// approaching a kilobyte meant reading the whole heap on every page
    /// boundary.
    free_buckets: Vec<Vec<u32>>,
    /// Which bucket each page is filed under, or [`NO_BUCKET`] when it is not
    /// on the free list at all.
    bucket_of_page: Vec<u8>,
    /// Test-only tally of how many candidate pages the free-space search
    /// looked at since the last [`Self::take_candidate_probes`]. Insert is
    /// meant to find a home in a bounded number of probes no matter how big
    /// the heap is, and this is what proves it.
    #[cfg(test)]
    candidate_probes: usize,
    /// Optional mmap for zero-syscall reads. Activated by `enable_mmap()`.
    ///
    /// # Safety invariant
    ///
    /// Valid only while the file size is stable. `disable_mmap()` must be
    /// called before any mutation that extends the file (e.g., `insert`
    /// allocating a new page). Without invalidation the pointer covers
    /// stale/incomplete data beyond the original mapped length.
    mmap_ptr: Option<(*const u8, usize)>,
    /// Mission C Phase 1: write-back cache for the most recently touched
    /// page. All insert/update/delete operations land here first and only
    /// hit disk when a different page is accessed, a scan runs, or the
    /// heap is dropped. Invariant: at most one dirty page lives in memory.
    hot_page: Option<HotPage>,
    /// Mission C Phase 9: deferred-write buffer for pages that were
    /// previously hot, got mutated, and have since been evicted from the
    /// `hot_page` slot. The previous design synchronously wrote the old
    /// hot page to disk on every page transition — for a scattered
    /// `delete_by_filter` that walks ~2000 pages, that's ~2000
    /// `write_page` syscalls on the critical path. Now the evicted dirty
    /// page gets parked here in memory, reclaimed on the next access to
    /// the same page, and only persisted via an explicit
    /// [`flush_all_dirty`] call (or `Drop`). Scan operations call
    /// `flush_all_dirty` first so their view is consistent with disk.
    dirty_buffer: FxHashMap<u32, Page>,
    /// Cap on how much `dirty_buffer` may hold, shared with every other heap
    /// in the same catalog. See [`DirtyPageBudget`].
    dirty_budget: Arc<DirtyPageBudget>,
    free_overflow_pages: Vec<u32>,
    heap_version: u16,
    statement_snapshot: Option<HeapStatementSnapshot>,
    /// How many pages of this file are known to have reached disk, as
    /// recorded in the superblock (ENG-9355).
    ///
    /// Every page below this count was written with a real page type and
    /// then fsynced, so none of them can legitimately read back as zeros: a
    /// crash cannot undo a write that was already durable. A page at or past
    /// it can (one allocated after the last fsync, whose blocks never reached
    /// disk), and WAL replay puts back any committed row it held. So a page
    /// below the count with page type 0 is a lost write or storage damage,
    /// and the heap refuses it with `PageCorrupt` instead of opening it as an
    /// empty page.
    ///
    /// The rule asks for a page type, not for a checksum. This build stamps
    /// every page it writes, but a page last written before checksums
    /// (v0.4.1) can still sit below a count in a restored directory: the
    /// open sweep stamps it without changing its LSN, so an incremental
    /// backup taken afterwards does not ship the stamped image. Such a page
    /// carries its type and stays readable under validate-if-present.
    ///
    /// Raised by [`Self::flush`] after its fsync, never lowered: the file
    /// only shrinks when a statement rolls back, and no count is recorded
    /// while one is open. 0 means no count was recorded (a heap written by a
    /// build before v0.31.0, or one never flushed), which checks nothing.
    written_pages: u32,
}

impl HeapFile {
    pub fn create(path: &Path) -> io::Result<Self> {
        let mut disk = DiskManager::create(path)?;
        let page_id = disk.allocate_page()?;
        debug_assert_eq!(page_id, 0);
        let superblock = heap_superblock_page();
        disk.write_page(0, superblock.as_bytes())?;
        disk.flush()?;
        Ok(HeapFile {
            disk,
            first_data_page: HEAP_SUPERBLOCK_FIRST_DATA_PAGE,
            free_bytes: Vec::new(),
            free_buckets: empty_free_buckets(),
            bucket_of_page: Vec::new(),
            #[cfg(test)]
            candidate_probes: 0,
            mmap_ptr: None,
            hot_page: None,
            dirty_buffer: FxHashMap::default(),
            dirty_budget: Arc::new(DirtyPageBudget::default()),
            free_overflow_pages: Vec::new(),
            heap_version: HEAP_FORMAT_VERSION,
            statement_snapshot: None,
            written_pages: 0,
        })
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_disk(path, DiskManager::open(path)?)
    }

    /// Reopen a heap file **read-only** for snapshot serving. The underlying
    /// [`DiskManager`] refuses every write, and the open-time free-space scan
    /// never reinitializes zero pages in place (that write path is skipped on a
    /// read-only handle), so opening never mutates the directory.
    pub fn open_read_only(path: &Path) -> io::Result<Self> {
        Self::open_disk(path, DiskManager::open_read_only(path)?)
    }

    fn open_disk(path: &Path, mut disk: DiskManager) -> io::Result<Self> {
        let read_only = disk.is_read_only();
        let num_pages = disk.num_pages();
        let SuperblockInfo {
            first_data_page,
            version: heap_version,
            written_pages,
        } = if num_pages == 0 {
            SuperblockInfo {
                first_data_page: 0,
                version: HEAP_FORMAT_VERSION,
                written_pages: 0,
            }
        } else {
            let page0 = disk.read_page(0)?;
            read_superblock(&page0)?
        };
        // Pages below the recorded count were fsynced, and so was the file
        // length that covers them. A shorter file lost pages that no crash
        // can take back and no replay can restore.
        if num_pages < written_pages {
            return Err(StorageError::CorruptData(format!(
                "{}: heap file has {num_pages} pages, but {written_pages} were recorded as written: \
                 the file was truncated",
                path.display()
            ))
            .into());
        }
        let mut free_space_by_page: Vec<(u32, usize)> = Vec::new();
        for i in first_data_page..num_pages {
            // A page inside the file that cannot be read is not an empty page.
            // Skipping it opened the heap without the rows it held.
            let buf = disk.read_page(i)?;
            // Below the recorded count every page was written and fsynced.
            // One that reads back without a page type (as zeros) lost that
            // write, and the rows it held are gone for good: the WAL that
            // logged them was truncated by the checkpoint that recorded the
            // count. Refuse it here, before the zero-page branch below would
            // rewrite it as an empty page and hide the loss (ENG-9355).
            if i < written_pages && !crate::page::page_was_written(&buf) {
                return Err(io::Error::from(lost_page_error(i, written_pages, &buf)));
            }
            // Overflow-chain pages are not data pages: they hold value
            // payload behind a chunk header, never a slot directory, so
            // they must never be offered to the row insert path nor
            // validated as rows. Their reuse is driven by the in-memory
            // free list (within a session) and by `sweep` (across
            // restarts), not by this open-time free-space scan.
            if buf[4] == PageType::Overflow as u8 {
                continue;
            }
            // Mission 2: a page whose `page_type` byte is 0 was
            // allocated but its first write never reached disk. Builds
            // before v0.31.0 allocated with an all-zero block, so a crash
            // anywhere between the allocation and the first flush of row
            // data left one; this build allocates with a blank stamped
            // page, so a crash has to lose that write as well (a page
            // allocated after the last fsync, on a filesystem that
            // exposes unwritten blocks as zeros). Either way it is
            // exactly the state a WAL-replay-driven recovery sees, and
            // replay restores any committed row the page held.
            // Reinitialize these pages in place as fresh empty
            // Data pages so the insert path can treat them as normal
            // free-space candidates. Without this, `Page::insert`
            // takes `free_start = 0` as the write offset and stomps
            // on the page header with row bytes.
            //
            // Only a page at or past the written-page count reaches here
            // (see the check above), so this never rewrites a page whose
            // write was already durable.
            if buf[4] == 0 {
                // A read-only handle must never write. A quiescent
                // (restored/checkpointed) directory has no half-allocated
                // zero pages: those only appear after a crash mid-allocate,
                // which read-only serving refuses to open via the WAL check ,
                // so skipping the reinit here loses no reachable rows.
                if read_only {
                    continue;
                }
                let mut fresh = Page::new(i, PageType::Data);
                // WS3: this is a direct write that bypasses the flush
                // path, so stamp the CRC here — otherwise the page's
                // checksum flag would be set with a zero CRC and the
                // next verified read would (correctly) reject it.
                fresh.stamp_checksum();
                disk.write_page(i, fresh.as_bytes())?;
                free_space_by_page.push((i, fresh.free_space()));
                continue;
            }
            // Verify the CRC here (validate-if-present) instead
            // of trusting the bytes. The open path runs before WAL replay,
            // so a corrupt page that slips through and later panics in a
            // release build (`panic = "abort"`) would abort again on every
            // supervisor restart: a permanent crash loop. A typed
            // `PageCorrupt` error, by contrast, is reportable and
            // recoverable from a backup.
            let mut page = Page::from_bytes_verified(&buf).map_err(io::Error::from)?;
            for (_slot, row) in iter_page_slots(&buf) {
                validate_row_format(row)?;
            }
            // A page written before checksums shipped carries no CRC, so
            // nothing would notice if its bytes rotted after this open and
            // the garbage would reach a decoder. Stamp it now, while its
            // rows have just been validated, so a live database never
            // keeps a page outside the CRC. A read-only handle must not
            // write, and the snapshot it serves is not mutated behind it.
            if !read_only && !page.has_checksum() {
                page.stamp_checksum();
                disk.write_page(i, page.as_bytes())?;
            }
            // Deleted rows count here as well as untouched tail space:
            // `insert` compacts a page it picks for the sake of the
            // former. Without that, a table that is deleted from and
            // reloaded grows forever.
            free_space_by_page.push((i, page.free_space() + page.dead_space()));
        }
        let mut heap = HeapFile {
            disk,
            first_data_page,
            free_bytes: vec![0; num_pages as usize],
            free_buckets: empty_free_buckets(),
            bucket_of_page: vec![NO_BUCKET; num_pages as usize],
            #[cfg(test)]
            candidate_probes: 0,
            mmap_ptr: None,
            hot_page: None,
            dirty_buffer: FxHashMap::default(),
            dirty_budget: Arc::new(DirtyPageBudget::default()),
            free_overflow_pages: Vec::new(),
            heap_version,
            statement_snapshot: None,
            written_pages,
        };
        for (page_id, free) in free_space_by_page {
            heap.note_free_bytes(page_id, free);
        }
        Ok(heap)
    }

    /// Join `budget`, the dirty-page cap shared by every heap in a catalog.
    /// Called right after the heap is created or opened.
    pub fn set_dirty_budget(&mut self, budget: Arc<DirtyPageBudget>) {
        let held = self.dirty_buffer.len();
        self.dirty_budget.release(held);
        budget.force_charge(held);
        self.dirty_budget = budget;
    }

    /// The dirty-page cap this heap is charged against, for a heap built to
    /// replace this one (see `Table::rewrite_rows_for_schema_change`).
    pub(crate) fn dirty_budget_handle(&self) -> Arc<DirtyPageBudget> {
        Arc::clone(&self.dirty_budget)
    }

    /// Pages this heap is currently holding unflushed (test/diagnostic hook).
    pub fn dirty_page_count(&self) -> usize {
        self.dirty_buffer.len()
    }

    #[cfg(test)]
    pub(crate) fn statement_snapshot_page_count(&self) -> Option<usize> {
        self.statement_snapshot
            .as_ref()
            .map(|snapshot| snapshot.before_pages.len())
    }

    #[cfg(test)]
    pub(crate) fn statement_snapshot_metadata_capacity(&self) -> Option<usize> {
        self.statement_snapshot
            .as_ref()
            .map(HeapStatementSnapshot::metadata_capacity)
    }

    #[cfg(test)]
    pub(crate) fn cached_statement_snapshot_metadata_capacity(&self) -> Option<usize> {
        None
    }

    #[cfg(test)]
    pub(crate) fn cached_statement_snapshot_before_page_capacity(&self) -> usize {
        0
    }

    pub fn format_version(&self) -> u16 {
        if self.first_data_page == 0 {
            1
        } else {
            self.heap_version
        }
    }

    pub fn first_data_page(&self) -> u32 {
        self.first_data_page
    }

    /// The bucket a page with `free` reclaimable bytes is filed under.
    #[inline]
    fn free_bucket(free: usize) -> usize {
        (free / FREE_BUCKET_BYTES).min(FREE_BUCKETS - 1)
    }

    /// Record that `page_id` can give a new row `free` bytes after
    /// compaction, and file it under the matching bucket. O(1): any earlier
    /// entry for the page is left where it is and skipped when it surfaces.
    fn note_free_bytes(&mut self, page_id: u32, free: usize) {
        self.remember_free_metadata_before_change(page_id);
        let idx = page_id as usize;
        if idx >= self.free_bytes.len() {
            self.free_bytes.resize(idx + 1, 0);
            self.bucket_of_page.resize(idx + 1, NO_BUCKET);
        }
        let free = free.min(u16::MAX as usize);
        self.free_bytes[idx] = free as u16;
        // A page with less than one worthwhile row's worth of space is not
        // filed at all: it would only ever be popped and put straight back.
        if free <= MIN_USEFUL_FREE {
            self.bucket_of_page[idx] = NO_BUCKET;
            return;
        }
        let bucket = Self::free_bucket(free);
        if self.bucket_of_page[idx] as usize != bucket {
            self.bucket_of_page[idx] = bucket as u8;
            self.free_buckets[bucket].push(page_id);
        }
    }

    /// Move the recorded reclaimable byte count for `page_id` by `delta`.
    /// Used by the mutation paths, which know exactly how many bytes they
    /// took or released without having to walk the slot directory.
    #[inline]
    fn adjust_free_bytes(&mut self, page_id: u32, delta: i32) {
        let current = i32::from(
            self.free_bytes
                .get(page_id as usize)
                .copied()
                .unwrap_or_default(),
        );
        let updated = (current + delta).clamp(0, i32::from(u16::MAX));
        self.note_free_bytes(page_id, updated as usize);
    }

    fn remember_free_metadata_before_change(&mut self, page_id: u32) {
        let Some(snapshot) = self.statement_snapshot.as_mut() else {
            return;
        };
        if snapshot.last_metadata_page == Some(page_id) {
            return;
        }
        let idx = page_id as usize;
        if idx < snapshot.metadata.original_free_bytes_len {
            let free = self.free_bytes.get(idx).copied().unwrap_or_default();
            let bucket = self.bucket_of_page.get(idx).copied().unwrap_or(NO_BUCKET);
            snapshot
                .metadata
                .record_page_original(page_id, free, bucket);
        }
        snapshot.last_metadata_page = Some(page_id);
    }

    /// Take a page the summary says is guaranteed to hold `need` bytes once
    /// compacted, removing it from the free list. Costs at most one look per
    /// bucket, so allocation does not get slower as the heap grows.
    fn take_free_page(&mut self, need: usize) -> Option<u32> {
        // Bucket `b` promises only `b * FREE_BUCKET_BYTES`, so the first
        // bucket that certainly fits `need` is the one above it.
        for bucket in Self::free_bucket(need) + 1..FREE_BUCKETS {
            while let Some(page_id) = self.free_buckets[bucket].pop() {
                if let Some(snapshot) = self.statement_snapshot.as_mut() {
                    snapshot.metadata.record_bucket_pop(
                        bucket,
                        self.free_buckets[bucket].len(),
                        page_id,
                    );
                }
                let idx = page_id as usize;
                if self.bucket_of_page.get(idx).copied() != Some(bucket as u8) {
                    continue;
                }
                self.remember_free_metadata_before_change(page_id);
                self.bucket_of_page[idx] = NO_BUCKET;
                return Some(page_id);
            }
        }
        None
    }

    /// Park the pinned hot page into the deferred-write buffer (or drop
    /// it if clean). Does not write to disk. Use [`flush_all_dirty`]
    /// to persist every buffered page.
    ///
    /// Mission C Phase 9: this was previously a write-through. Now the
    /// only callers that actually touch disk are `flush_all_dirty`,
    /// `enable_mmap`, `Drop`, and the over-budget relief path below.
    ///
    /// Parking is where `dirty_buffer` grows, so it is also where the shared
    /// [`DirtyPageBudget`] is charged. A full budget outside an explicit
    /// transaction is relieved by draining the buffer to disk; inside one the
    /// pages cannot be spilled without breaking ROLLBACK, so the mutation is
    /// refused with a typed error instead of growing until the process dies.
    fn park_hot_page(&mut self) -> io::Result<()> {
        if !self.hot_page.as_ref().is_some_and(|hot| hot.dirty) {
            self.hot_page = None;
            return Ok(());
        }
        if !self.dirty_budget.try_charge_page() {
            if self.dirty_budget.is_rollback_pinned() {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    StorageError::TransactionTooLarge {
                        pages: self.dirty_budget.charged_pages(),
                        limit_bytes: self.dirty_budget.limit_bytes(),
                    },
                ));
            }
            // Draining the whole buffer (rather than writing just this page)
            // keeps the relief an amortized batch eviction. The hot page is
            // written by the flush too, so it is clean afterwards and needs
            // no buffer slot.
            self.flush_all_dirty()?;
            self.hot_page = None;
            return Ok(());
        }
        if let Some(hot) = self.hot_page.take() {
            // `ensure_hot` uncharges whatever it pulls out of the buffer, so a
            // replacement here would mean the page was charged twice.
            if self.dirty_buffer.insert(hot.page_id, hot.page).is_some() {
                self.dirty_budget.release(1);
            }
        }
        Ok(())
    }

    /// Public API kept for compatibility: park the hot page AND flush
    /// every buffered dirty page to disk. Callers that need an on-disk
    /// consistent view (scans, mmap rebuilds) use this.
    pub fn flush_hot_page(&mut self) -> io::Result<()> {
        self.flush_all_dirty()
    }

    /// Write every buffered dirty page to disk, including the current
    /// hot page if dirty. Clears the buffer. Called by scans,
    /// `enable_mmap`, explicit flush requests, and `Drop`.
    ///
    /// A page leaves the buffer only once its own write has succeeded. An
    /// earlier version drained the whole buffer up front and then wrote the
    /// drained copies, so one ENOSPC/EIO partway through left every remaining
    /// page in neither memory nor on disk, and a later successful checkpoint
    /// would truncate the WAL and make that loss permanent. Keeping the
    /// unwritten pages buffered means the mutations are still there for the
    /// caller's retry, and still there for `Drop` and the next checkpoint.
    pub fn flush_all_dirty(&mut self) -> io::Result<()> {
        if let Some(hot) = self.hot_page.as_mut() {
            if hot.dirty {
                // WS3: stamp the CRC32 on the flush path (once per dirty
                // page), not per row, so the write-path regression stays
                // negligible.
                hot.page.stamp_checksum();
                write_page_flushing(&mut self.disk, hot.page_id, hot.page.as_bytes())?;
                hot.dirty = false;
            }
        }
        if !self.dirty_buffer.is_empty() {
            // Split the borrow so the write can take `&mut disk` while the
            // page it writes is still borrowed out of the buffer. Collecting
            // the ids (4 bytes each) is strictly cheaper than the drain this
            // replaced, which moved every 4KB page out of the map.
            let Self {
                disk,
                dirty_buffer,
                dirty_budget,
                ..
            } = self;
            let page_ids: Vec<u32> = dirty_buffer.keys().copied().collect();
            for page_id in page_ids {
                let Some(page) = dirty_buffer.get_mut(&page_id) else {
                    continue;
                };
                page.stamp_checksum();
                write_page_flushing(disk, page_id, page.as_bytes())?;
                dirty_buffer.remove(&page_id);
                dirty_budget.release(1);
            }
        }
        Ok(())
    }

    /// Make `page_id` the hot page. If a different page is currently hot,
    /// park it into the deferred-write buffer first. If `page_id` is
    /// already in the buffer, reclaim it instead of re-reading from disk.
    ///
    /// Mission C Phase 12: if `mmap_ptr` is set and covers the page, copy
    /// the bytes directly from the mapped region instead of issuing a
    /// `pread` syscall. On `delete_by_filter` this removes ~1.7ms of
    /// scattered syscall overhead (3000+ pages × ~500ns each).
    fn ensure_hot(&mut self, page_id: u32) -> io::Result<()> {
        if let Some(hot) = &self.hot_page {
            if hot.page_id == page_id {
                return Ok(());
            }
        }
        self.park_hot_page()?;

        // Mission C Phase 9: reclaim the page from the dirty buffer if
        // we've touched it before. This is the hot path for scattered
        // delete/update workloads — we re-visit the same pages via the
        // index lookups and don't want to re-read them from disk.
        if let Some(page) = self.dirty_buffer.remove(&page_id) {
            self.dirty_budget.release(1);
            self.hot_page = Some(HotPage {
                page_id,
                page,
                dirty: true,
            });
            return Ok(());
        }

        // Mission C Phase 12: zero-syscall read via mmap. The mmap was
        // created from a consistent on-disk snapshot after populate; as
        // long as the page hasn't been mutated since (i.e., not in hot/
        // dirty_buffer — already checked above), the bytes we see are
        // what `disk.read_page` would return without the syscall.
        if let Some((ptr, len)) = self.mmap_ptr {
            let offset = page_id as usize * PAGE_SIZE;
            if offset + PAGE_SIZE <= len {
                // SAFETY: `ptr` is a valid read-only mmap pointer covering
                // `len` bytes (set by `enable_mmap`). We verified
                // `offset + PAGE_SIZE <= len` above, so `ptr.add(offset)`
                // is within the mapped region and the resulting slice does
                // not exceed it.
                let page_bytes = unsafe { std::slice::from_raw_parts(ptr.add(offset), PAGE_SIZE) };
                if let Some(page) = Page::from_bytes(page_bytes) {
                    self.hot_page = Some(HotPage {
                        page_id,
                        page,
                        dirty: false,
                    });
                    return Ok(());
                }
            }
        }

        let buf = self.disk.read_page(page_id)?;
        // WS3: verify the page CRC32 on read (validate-if-present). A
        // checksum mismatch surfaces as `StorageError::PageCorrupt`, which
        // converts to an `io::Error` for this `io::Result` boundary.
        let page = Page::from_bytes_verified(&buf).map_err(io::Error::from)?;
        check_written(&buf, page_id, self.written_pages)?;
        self.hot_page = Some(HotPage {
            page_id,
            page,
            dirty: false,
        });
        Ok(())
    }

    /// Install a clean, already-verified on-disk page as the hot page without
    /// re-reading from disk. Parks any previous hot page first.
    fn install_clean_hot(&mut self, page_id: u32, buf: &[u8]) -> io::Result<()> {
        self.park_hot_page()?;
        let page = Page::from_bytes(buf)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid page bytes"))?;
        self.hot_page = Some(HotPage {
            page_id,
            page,
            dirty: false,
        });
        Ok(())
    }

    /// True when `page_id` currently lives in `hot_page` or `dirty_buffer`
    /// (so its authoritative bytes are in memory, not on disk/mmap).
    #[inline]
    fn is_page_in_memory(&self, page_id: u32) -> bool {
        self.hot_page
            .as_ref()
            .is_some_and(|hot| hot.page_id == page_id)
            || self.dirty_buffer.contains_key(&page_id)
    }

    /// Install a freshly-allocated page (no disk read) as the hot page.
    /// The previous hot page, if any, is parked into the dirty buffer.
    fn install_fresh_hot(&mut self, page_id: u32, page: Page) -> io::Result<()> {
        self.park_hot_page()?;
        self.hot_page = Some(HotPage {
            page_id,
            page,
            dirty: true,
        });
        Ok(())
    }

    /// Activate mmap for zero-syscall reads. Call after all inserts are done.
    /// The mmap covers the current file size; new inserts will invalidate it.
    ///
    /// Mission C Phase 1: the hot page must be flushed before mmapping so
    /// the mapping sees the last dirty page's contents.
    pub fn enable_mmap(&mut self) {
        if self.mmap_ptr.is_some() {
            return;
        }
        // Flush every dirty page (hot + buffered) so the mmap sees the
        // same bytes the reader would expect. We log a warning on failure
        // rather than propagating the error, because `enable_mmap` does
        // not return `Result` and we don't want to fail the bench harness.
        // The fallback is per-call mmap which is still correct (if slower).
        if let Err(e) = self.flush_all_dirty() {
            tracing::warn!(error = %e, "flush failed before mmap enable");
        }

        let num_pages = self.disk.num_pages();
        if num_pages == 0 {
            return;
        }
        let file_len = num_pages as usize * PAGE_SIZE;
        use std::os::unix::io::AsRawFd;
        let fd = self.disk.file_ref().as_raw_fd();
        // SAFETY: `fd` is a valid open file descriptor obtained from
        // `self.disk.file_ref()`. `file_len` is computed from
        // `num_pages * PAGE_SIZE` which matches the actual file size
        // (we flushed all dirty pages above). The mapping is read-only
        // (`PROT_READ`) and private (`MAP_PRIVATE`), so no writes can
        // occur through this pointer. The returned pointer is only
        // stored if mmap succeeded (not `MAP_FAILED`).
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                file_len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };
        if ptr != libc::MAP_FAILED {
            self.mmap_ptr = Some((ptr as *const u8, file_len));
        }
    }

    /// Tear down the persistent mmap, if active. Safe to call when no
    /// mapping exists (it's a no-op). Called on the file-growth path of
    /// `insert` (new-page allocation) so the mapping is invalidated before
    /// the file grows beyond the mapped length. WS1: it is deliberately
    /// *not* called on the hot-page insert fast path, which never grows
    /// the file.
    pub fn disable_mmap(&mut self) {
        if let Some((ptr, len)) = self.mmap_ptr.take() {
            // SAFETY: `ptr` and `len` were returned by a successful
            // `libc::mmap` call in `enable_mmap`. We only call `munmap`
            // once (the `take()` ensures the slot is cleared), so no
            // double-free is possible.
            unsafe {
                libc::munmap(ptr as *mut libc::c_void, len);
            }
        }
    }

    /// Reject rows that can never fit in a single page. This is the clean
    /// error boundary for user-supplied oversized values: every mutation
    /// entry point (`insert`, `update`) checks BEFORE touching any page so
    /// no partial state (e.g. the delete half of a delete+insert update)
    /// can land first. With `panic = "abort"` in release builds, the old
    /// `expect("row too large for empty page")` was a remote DoS.
    #[inline]
    fn check_row_size(row_data: &[u8]) -> io::Result<()> {
        if row_data.len() > MAX_ROW_DATA_SIZE {
            return Err(StorageError::RowTooLarge {
                size: row_data.len(),
                max: MAX_ROW_DATA_SIZE,
            }
            .into());
        }
        Ok(())
    }

    // ===================== Overflow chains (P-2) =====================

    /// Lazily bump the heap superblock from v2 to v3 on the first overflow
    /// chain write. A never-spilling database stays v2 and old-binary
    /// readable; once a chain exists, old binaries must refuse the file
    /// (they would misread Overflow pages), so the version advertises v3.
    /// v2 (since v0.5.0) and v3 (since v0.11.0) are both current writer
    /// versions per docs/FORMAT.md; neither is removal-eligible.
    fn ensure_heap_v3(&mut self) -> io::Result<()> {
        // Legacy pre-superblock heaps (first_data_page == 0) have no version
        // word to bump; already-v3 heaps are done.
        if self.first_data_page == 0 || self.heap_version >= HEAP_FORMAT_VERSION_WITH_OVERFLOW {
            return Ok(());
        }
        self.remember_page_before_statement_write(0)?;
        let mut buf = self.disk.read_page(0)?;
        Page::verify_bytes(&buf).map_err(io::Error::from)?;
        buf[HEAP_SUPERBLOCK_VERSION_OFFSET..HEAP_SUPERBLOCK_VERSION_OFFSET + 2]
            .copy_from_slice(&HEAP_FORMAT_VERSION_WITH_OVERFLOW.to_le_bytes());
        let mut page = Page::from_bytes(&buf)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "corrupt heap superblock"))?;
        page.stamp_checksum();
        self.disk.write_page(0, page.as_bytes())?;
        self.heap_version = HEAP_FORMAT_VERSION_WITH_OVERFLOW;
        Ok(())
    }

    /// Allocate an overflow-chain page: reuse a freed one if the in-memory
    /// free list has any, otherwise extend the file. Extending invalidates
    /// the persistent mmap (the file grows past the mapped snapshot), so it
    /// is torn down first — exactly as on the data-page allocation path.
    pub fn allocate_overflow_page(&mut self) -> io::Result<u32> {
        if let Some(pid) = self.free_overflow_pages.pop() {
            if let Some(snapshot) = self.statement_snapshot.as_mut() {
                snapshot
                    .metadata
                    .record_overflow_pop(self.free_overflow_pages.len(), pid);
            }
            return Ok(pid);
        }
        self.disable_mmap();
        self.allocate_blank_page()
    }

    /// Extend the file by one page whose first image is a blank, checksummed
    /// data page instead of zeros, and return its id.
    ///
    /// Every page the file grows by is meant to reach disk as a real page
    /// before [`Self::flush`] counts it in the superblock's written-page
    /// count (see [`Self::written_pages`]). A zero image did not: a page
    /// allocated and then left unwritten (its rows rolled back, a chain write
    /// that failed, a replay gap) sat on disk as zeros through the next
    /// fsync, and below the count a zero page means a lost write. The blank
    /// image costs one CRC per new page on top of the write the allocation
    /// already made, and carries no row, so it is safe to reach disk ahead of
    /// the WAL.
    fn allocate_blank_page(&mut self) -> io::Result<u32> {
        self.disk.allocate_blank_data_page()
    }

    /// Write one chunk of an overflow chain to `page_id` directly to disk
    /// (overflow pages bypass the data-page hot/dirty machinery). The page
    /// is stamped with `lsn` so WAL replay of the corresponding
    /// `OverflowWrite` record is idempotent under the per-page LSN skip, and
    /// with a CRC32 so the verified read path accepts it. Bumps the heap
    /// superblock to v3 on the first such write.
    pub fn write_overflow_page(
        &mut self,
        page_id: u32,
        next_page: u32,
        chunk: &[u8],
        lsn: u64,
    ) -> io::Result<()> {
        self.ensure_heap_v3()?;
        // A replay may target a page id past the current file end (the chain
        // page was allocated but never flushed before the crash). Grow the
        // file with blank pages up to it, mirroring `insert_at`: a page in
        // between that no later record writes stays a valid empty page.
        if page_id >= self.disk.num_pages() {
            self.disable_mmap();
            while self.disk.num_pages() <= page_id {
                self.allocate_blank_page()?;
            }
        }
        self.remember_page_before_statement_write(page_id)?;
        let mut page = Page::new_overflow(page_id);
        page.set_overflow_chunk(next_page, chunk);
        if lsn > 0 {
            page.set_lsn(lsn);
        }
        page.stamp_checksum();
        self.disk.write_page(page_id, page.as_bytes())
    }

    /// The current on-disk LSN of an overflow page (0 if past the file end or
    /// unstamped). Used by WAL replay to skip already-applied `OverflowWrite`
    /// records idempotently.
    pub fn overflow_page_lsn(&self, page_id: u32) -> u64 {
        if page_id < self.disk.num_pages() {
            if let Ok(buf) = self.disk.read_page(page_id) {
                return crate::page::page_lsn(&buf);
            }
        }
        0
    }

    /// Walk an overflow chain from `first_page`, collecting every page id in
    /// the chain (head-first order). Used to build `OverflowFree` payloads
    /// and to return a chain's pages to the free list. A cycle guard caps the
    /// walk at the current file length so a corrupt `next_page` can never
    /// loop forever.
    pub fn overflow_chain_pages(&self, first_page: u32) -> io::Result<Vec<u32>> {
        let mut pages = Vec::new();
        let mut pid = first_page;
        let max_steps = self.disk.num_pages() as usize + 1;
        while pid != crate::page::OVERFLOW_CHAIN_END && pages.len() < max_steps {
            if pid >= self.disk.num_pages() {
                break;
            }
            pages.push(pid);
            let buf = self.disk.read_page(pid)?;
            if buf[4] != PageType::Overflow as u8 {
                break;
            }
            pid = crate::page::overflow_next_from_bytes(&buf);
        }
        Ok(pages)
    }

    /// Reassemble the full out-of-line value a stub points at, verifying its
    /// length and whole-value CRC32 (typed `OverflowCorrupt` on mismatch —
    /// torn or cross-linked chain).
    pub fn read_overflow_value(
        &self,
        stub: &crate::row::OverflowStub,
    ) -> crate::error::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(stub.total_len as usize);
        let mut pid = stub.first_page;
        let max_steps = self.disk.num_pages() as usize + 1;
        let mut steps = 0usize;
        while pid != crate::page::OVERFLOW_CHAIN_END {
            if pid >= self.disk.num_pages() || steps > max_steps {
                return Err(StorageError::OverflowCorrupt(format!(
                    "overflow chain from page {} runs off the file at page {pid}",
                    stub.first_page
                )));
            }
            let buf = self.disk.read_page(pid).map_err(StorageError::Io)?;
            // Verify the page CRC so on-disk bit-rot in a chain page is caught.
            // The chunk is taken from `buf`, so the check must not copy a Page.
            Page::verify_bytes(&buf)?;
            check_written(&buf, pid, self.written_pages)?;
            if buf[4] != PageType::Overflow as u8 {
                return Err(StorageError::OverflowCorrupt(format!(
                    "overflow chain page {pid} is not an Overflow page"
                )));
            }
            out.extend_from_slice(crate::page::overflow_chunk_from_bytes(&buf));
            pid = crate::page::overflow_next_from_bytes(&buf);
            steps += 1;
            if out.len() as u64 > stub.total_len {
                break;
            }
        }
        if out.len() as u64 != stub.total_len {
            return Err(StorageError::OverflowCorrupt(format!(
                "overflow value length {} != stub total_len {}",
                out.len(),
                stub.total_len
            )));
        }
        let crc = crc32fast::hash(&out);
        if crc != stub.value_crc32 {
            return Err(StorageError::OverflowCorrupt(format!(
                "overflow value CRC32 mismatch: computed {crc:#010x}, stub {:#010x}",
                stub.value_crc32
            )));
        }
        Ok(out)
    }

    /// Return a set of overflow pages to the in-memory free list for reuse by
    /// the next chain allocation within this session.
    pub fn release_overflow_pages(&mut self, pages: &[u32]) {
        self.free_overflow_pages.extend_from_slice(pages);
    }

    /// Replay of an `OverflowFree` record logged at `lsn`: return to the free
    /// list only the pages that are still the overflow pages that record
    /// freed. A page whose LSN is at or past `lsn` was written after the free,
    /// so the record no longer describes it, and a page that is not an
    /// overflow page, or is past the end of the file, never was one of this
    /// heap's freed chain pages. Each such page is kept off the list. Returns
    /// how many pages were released.
    ///
    /// Releasing them anyway put live pages on the free list. An ALTER
    /// rewrite stamps every page of the heap it leaves with its barrier LSN,
    /// and its chains are not logged page by page, so a free logged before
    /// the ALTER named pages that now hold rewritten rows' values. Replay
    /// freed them, the post-recovery sweep keeps whatever is already on the
    /// list, and the next spill wrote over a live chain (ENG-9350). Leaving a
    /// genuinely free page off the list only leaks it until a sweep reclaims
    /// it: a sweep adds every overflow page no row references.
    pub(crate) fn release_overflow_pages_freed_at(&mut self, pages: &[u32], lsn: u64) -> usize {
        let mut released = 0usize;
        for &page_id in pages {
            if page_id < self.first_data_page || page_id >= self.disk.num_pages() {
                continue;
            }
            let Ok(buf) = self.disk.read_page(page_id) else {
                continue;
            };
            if buf[4] != PageType::Overflow as u8 {
                continue;
            }
            if lsn > 0 && crate::page::page_lsn(&buf) >= lsn {
                continue;
            }
            self.free_overflow_pages.push(page_id);
            released += 1;
        }
        released
    }

    /// Grow the file to `pages` pages with empty data pages that carry `lsn`,
    /// each written straight to disk with its checksum.
    ///
    /// A heap built to replace another one (see
    /// `Table::rewrite_rows_for_schema_change`) is padded to at least the
    /// page count of the heap it replaces. WAL records logged against the old
    /// heap name its page ids, and replay skips a record only when its page
    /// is at or past the record's LSN: a page past the end of the file reads
    /// as LSN 0, so a record naming it would be redone onto the new heap.
    /// A zero page would not do either: the next open rewrites a page whose
    /// type byte is 0 as a fresh page at LSN 0.
    pub(crate) fn pad_with_empty_data_pages(&mut self, pages: u32, lsn: u64) -> io::Result<()> {
        if self.disk.num_pages() >= pages {
            return Ok(());
        }
        self.disable_mmap();
        while self.disk.num_pages() < pages {
            // Allocate with the finished image in one write: a zero block
            // followed by a failed second write would leave a page that a
            // later recorded count presents as a lost write (ENG-9355).
            let page_id = self.disk.num_pages();
            let mut page = Page::new(page_id, PageType::Data);
            if lsn > 0 {
                page.set_lsn(lsn);
            }
            page.stamp_checksum();
            self.disk.allocate_page_with(page.as_bytes())?;
            self.note_free_bytes(page_id, page.free_space());
        }
        Ok(())
    }

    /// Replay must mirror allocation even when an LSN guard skips the write.
    pub(crate) fn reserve_overflow_page(&mut self, page_id: u32) {
        if let Some(snapshot) = self.statement_snapshot.as_mut() {
            snapshot
                .metadata
                .ensure_overflow_full_original(&self.free_overflow_pages);
        }
        self.free_overflow_pages.retain(|&free| free != page_id);
    }

    /// Snapshot of the current overflow free list (test/introspection).
    pub fn overflow_free_list_len(&self) -> usize {
        self.free_overflow_pages.len()
    }

    /// Read and reset the candidate-probe tally. Test-only.
    #[cfg(test)]
    fn take_candidate_probes(&mut self) -> usize {
        std::mem::replace(&mut self.candidate_probes, 0)
    }

    /// Total page count (including the superblock and any overflow pages).
    pub fn num_pages(&self) -> u32 {
        self.disk.num_pages()
    }

    pub(crate) fn begin_insert_batch(&mut self) {
        self.disk.begin_insert_batch();
    }

    pub(crate) fn finish_insert_batch(&mut self) -> io::Result<()> {
        self.disk.finish_insert_batch()
    }

    pub(crate) fn begin_statement_snapshot(&mut self) {
        if self.statement_snapshot.is_some() {
            return;
        }
        self.statement_snapshot = Some(HeapStatementSnapshot {
            original_num_pages: self.disk.num_pages(),
            before_pages: FxHashMap::default(),
            metadata: HeapStatementMetadataSnapshot::from_heap(self),
            last_before_page: None,
            last_metadata_page: None,
        });
    }

    pub(crate) fn commit_statement_snapshot(&mut self) {
        if let Some(snapshot) = self.statement_snapshot.take() {
            let charged_before_pages = snapshot.before_pages.len();
            drop(snapshot);
            self.dirty_budget.release(charged_before_pages);
        }
    }

    pub(crate) fn rollback_statement_snapshot(&mut self) -> io::Result<bool> {
        let Some(snapshot) = self.statement_snapshot.take() else {
            return Ok(false);
        };
        let charged_before_pages = snapshot.before_pages.len();
        let result = self.rollback_statement_snapshot_inner(snapshot);
        self.dirty_budget.release(charged_before_pages);
        result
    }

    fn rollback_statement_snapshot_inner(
        &mut self,
        snapshot: HeapStatementSnapshot,
    ) -> io::Result<bool> {
        let original_num_pages = snapshot.original_num_pages;
        let drop_hot = self.hot_page.as_ref().is_some_and(|hot| {
            hot.page_id >= original_num_pages || snapshot.before_pages.contains_key(&hot.page_id)
        });
        if drop_hot {
            self.hot_page = None;
        }
        let before_buffered = self.dirty_buffer.len();
        self.dirty_buffer.retain(|page_id, _| {
            *page_id < original_num_pages && !snapshot.before_pages.contains_key(page_id)
        });
        self.dirty_budget
            .release(before_buffered.saturating_sub(self.dirty_buffer.len()));
        self.disable_mmap();
        if self.disk.num_pages() > original_num_pages {
            self.disk.truncate_pages(original_num_pages)?;
        }
        for (page_id, page) in &snapshot.before_pages {
            if *page_id < original_num_pages {
                let mut page = (**page).clone();
                page.stamp_checksum();
                write_page_flushing(&mut self.disk, *page_id, page.as_bytes())?;
            }
        }
        self.restore_statement_metadata(&snapshot.metadata);
        Ok(true)
    }

    fn restore_statement_metadata(&mut self, metadata: &HeapStatementMetadataSnapshot) {
        self.free_bytes.truncate(metadata.original_free_bytes_len);
        self.bucket_of_page
            .truncate(metadata.original_bucket_of_page_len);
        for (&page_id, &(free, bucket)) in &metadata.page_originals {
            let idx = page_id as usize;
            if idx < self.free_bytes.len() {
                self.free_bytes[idx] = free;
            }
            if idx < self.bucket_of_page.len() {
                self.bucket_of_page[idx] = bucket;
            }
        }
        for bucket in 0..FREE_BUCKETS {
            self.free_buckets[bucket].truncate(metadata.bucket_low_watermarks[bucket]);
        }
        for &(bucket, page_id) in metadata.popped_bucket_originals.iter().rev() {
            self.free_buckets[bucket as usize].push(page_id);
        }
        if let Some(original) = &metadata.overflow_full_original {
            self.free_overflow_pages.clone_from(original);
        } else {
            self.free_overflow_pages
                .truncate(metadata.overflow_low_watermark);
            self.free_overflow_pages
                .extend(metadata.popped_overflow_originals.iter().rev().copied());
        }
        self.heap_version = metadata.heap_version;
    }

    fn remember_page_before_statement_write(&mut self, page_id: u32) -> io::Result<()> {
        let Some(snapshot) = self.statement_snapshot.as_mut() else {
            return Ok(());
        };
        if snapshot.last_before_page == Some(page_id) {
            return Ok(());
        }
        if page_id >= snapshot.original_num_pages || snapshot.before_pages.contains_key(&page_id) {
            snapshot.last_before_page = Some(page_id);
            return Ok(());
        }
        if !self.dirty_budget.try_charge_page() {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                StorageError::TransactionTooLarge {
                    pages: self.dirty_budget.charged_pages(),
                    limit_bytes: self.dirty_budget.limit_bytes(),
                },
            ));
        }
        let before = if let Some(hot) = self.hot_page.as_ref().filter(|hot| hot.page_id == page_id)
        {
            Ok(hot.page.clone())
        } else if let Some(page) = self.dirty_buffer.get(&page_id) {
            Ok(page.clone())
        } else {
            let buf = match self.disk.read_page(page_id) {
                Ok(buf) => buf,
                Err(error) => {
                    self.dirty_budget.release(1);
                    return Err(error);
                }
            };
            match Page::from_bytes_verified(&buf)
                .and_then(|page| check_written(&buf, page_id, self.written_pages).map(|()| page))
            {
                Ok(page) => Ok(page),
                Err(error) => {
                    self.dirty_budget.release(1);
                    Err(io::Error::from(error))
                }
            }
        }?;
        snapshot.before_pages.insert(page_id, Box::new(before));
        snapshot.last_before_page = Some(page_id);
        Ok(())
    }

    /// Sweep phase of overflow reclamation (design 3.6): reclaim every
    /// Overflow-typed page in `[first_data_page, watermark)` that is NOT in the
    /// `referenced` set and not already free, returning them to the in-memory
    /// free list. The watermark is the current file length, so this runs under
    /// the table write lock where no concurrent allocation can race it. Returns
    /// the reclaimed page ids (for the caller's `OverflowFree` WAL record).
    pub fn sweep_unreferenced_overflow(
        &mut self,
        referenced: &std::collections::HashSet<u32>,
    ) -> io::Result<Vec<u32>> {
        let already_free: std::collections::HashSet<u32> =
            self.free_overflow_pages.iter().copied().collect();
        let watermark = self.disk.num_pages();
        let mut reclaimed = Vec::new();
        for pid in self.first_data_page..watermark {
            if referenced.contains(&pid) || already_free.contains(&pid) {
                continue;
            }
            let buf = self.disk.read_page(pid)?;
            if buf[4] == PageType::Overflow as u8 {
                reclaimed.push(pid);
            }
        }
        self.free_overflow_pages.extend_from_slice(&reclaimed);
        Ok(reclaimed)
    }

    /// Split `value` into `OVERFLOW_PAYLOAD_CAP`-sized chunks. The plan is a
    /// list of chunk byte-ranges; the caller allocates a page per chunk and
    /// links them head-first.
    pub fn overflow_chunk_count(value_len: usize) -> usize {
        value_len.div_ceil(crate::page::OVERFLOW_PAYLOAD_CAP).max(1)
    }

    /// Insert encoded row data. Returns RowId.
    ///
    /// Mission C Phase 1: uses the hot-page write-back cache. The common
    /// case — repeated inserts into the currently-hot page — does zero
    /// disk syscalls; the page stays pinned until a different page is
    /// touched or an explicit flush runs.
    pub fn insert(&mut self, row_data: &[u8]) -> io::Result<RowId> {
        Self::check_row_size(row_data)?;
        // WS1 invariant: the persistent mmap covers a snapshot of the file
        // taken at `enable_mmap()` time (length = num_pages * PAGE_SIZE).
        // It only becomes unsafe — covering a stale/short region relative
        // to the live file — when the file actually *grows*, i.e. when we
        // allocate a brand-new page below. Writes into already-mapped pages
        // are safe to leave the mapping in place because:
        //   1. The mapping is `MAP_PRIVATE` + `PROT_READ` (never written
        //      through), so it cannot tear from our writes here.
        //   2. `get()` / `scan()` consult the dirty hot page and the
        //      dirty buffer *before* the mmap, so unflushed writes to a
        //      mapped page are always read from memory, not the snapshot.
        // Therefore we defer `disable_mmap()` to the new-page path only,
        // instead of paying a `munmap` syscall on every hot-page insert.

        // Hot-path: the pinned page already has room. This is the bench's
        // insert_batch_1k / insert_single loop. No file growth happens here,
        // so the mmap stays mapped.
        //
        // Only a data page may take the row. The hot slot can hold the
        // superblock or an overflow-chain page, and a row written into either
        // destroys it (ENG-9347: a superblock left hot by an ALTER made the
        // heap unopenable). Such a hot page is skipped, not evicted: the
        // free-space search below replaces it through `ensure_hot`.
        let hot_takes_rows = self.hot_page_takes_rows();
        if let Some(page_id) = self
            .hot_page
            .as_ref()
            .filter(|_| hot_takes_rows)
            .map(|hot| hot.page_id)
        {
            self.remember_page_before_statement_write(page_id)?;
        }
        if let Some(hot) = self.hot_page.as_mut().filter(|_| hot_takes_rows) {
            if let Some(slot) = hot.page.insert(row_data) {
                let page_id = hot.page_id;
                hot.dirty = true;
                // An insert consumes exactly the row plus its slot entry and
                // leaves no dead space behind, so the summary moves by a
                // known amount and never has to walk the slot directory.
                self.adjust_free_bytes(page_id, -((row_data.len() + SLOT_ENTRY_SIZE) as i32));
                return Ok(RowId {
                    page_id,
                    slot_index: slot,
                });
            }
            // Hot page is full — fall through to the free-space summary.
            // The flush happens inside `ensure_hot` when a different page
            // is loaded.
        }

        // Ask the summary for a page that fits, rather than trying every
        // page that has any space at all.
        let needed = row_data.len() + SLOT_ENTRY_SIZE;
        while let Some(page_id) = self.take_free_page(needed) {
            #[cfg(test)]
            {
                self.candidate_probes += 1;
            }
            self.ensure_hot(page_id)?;
            if !self.hot_page_takes_rows() {
                // The free list should only ever name data pages. If it names
                // the superblock or an overflow page, writing a row there
                // would destroy it, so drop the page from the list instead.
                tracing::warn!(
                    page_id,
                    "heap free list named a page that is not a data page; \
                     dropping it from the free list"
                );
                self.note_free_bytes(page_id, 0);
                continue;
            }
            self.remember_page_before_statement_write(page_id)?;
            // The summary counts space that deleted rows left behind, which
            // only exists as a contiguous run once the page is compacted.
            //
            // Compact only when the row is then certain to land here. A
            // compaction is a layout change the WAL never records: when the
            // row lands on this page, its Insert record is what makes replay
            // compact the same page (`insert_at`). When it does not, nothing
            // in the log mentions this page, so the live page and the page
            // replay rebuilds disagree about where the free space is. A later
            // growing update then fit in place live and was logged as an
            // in-place Update, replay found no room for it, relocated the row
            // into a slot a later Insert record needed, and that committed
            // row was lost (ENG-9339). Compaction reclaims exactly
            // `dead_space` bytes, so `free_space + dead_space` is what the
            // page will offer afterwards.
            let compacted = {
                let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
                let free = hot.page.free_space();
                if free >= needed {
                    Some(true)
                } else if free + hot.page.dead_space() < needed {
                    None
                } else {
                    let ran = hot.page.compact();
                    hot.dirty |= ran;
                    Some(ran)
                }
            };
            let Some(compacted) = compacted else {
                // Even fully compacted, this page cannot take the row. Leave
                // it untouched and file it below `needed` (see the overstated
                // case further down for why the cap is what ends the loop).
                let hot = self.hot_page.as_ref().expect("ensure_hot guarantees Some");
                let free =
                    (hot.page.free_space() + hot.page.dead_space()).min(needed.saturating_sub(1));
                self.note_free_bytes(page_id, free);
                continue;
            };
            if !compacted {
                // A live slot points outside the page, so its directory is
                // corrupt and the dead space it advertises can never be given
                // back. Re-filing the page at that number hands it straight
                // back: `note_free_bytes` re-pushes it into the bucket
                // `take_free_page` just popped it from, and the search spins
                // on it forever, inside the engine write lock, on a
                // `spawn_blocking` thread no query timeout can cancel. Drop it
                // from the free list instead. The rows it still holds stay
                // readable; it just stops being offered for new ones.
                tracing::warn!(
                    page_id,
                    "heap page cannot be compacted (a live slot points outside it); \
                     dropping it from the free list"
                );
                self.note_free_bytes(page_id, 0);
                continue;
            }
            let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
            if let Some(slot) = hot.page.insert(row_data) {
                hot.dirty = true;
                let free = hot.page.free_space();
                self.note_free_bytes(page_id, free);
                return Ok(RowId {
                    page_id,
                    slot_index: slot,
                });
            }
            // The summary overstated this page. Correct it from the page
            // itself, capped below what this search asks for: whatever the
            // page really holds it demonstrably could not take this row, and
            // filing it at or above `needed` would put it back in a bucket
            // `take_free_page(needed)` scans. The cap is what makes the loop
            // terminate rather than an argument about who overstated what.
            let free =
                (hot.page.free_space() + hot.page.dead_space()).min(needed.saturating_sub(1));
            self.note_free_bytes(page_id, free);
        }

        // Allocate a new page. This *grows the file*, so the persistent
        // mmap snapshot must be invalidated first: after `allocate_page`,
        // `num_pages` increases and the mapping would cover a stale/short
        // region relative to the new file length. This is the only place
        // an `insert` extends the file, so it is the only place a `munmap`
        // is required (WS1: not on every insert).
        self.disable_mmap();
        let page_id = self.allocate_blank_page()?;
        // The allocation extends the file with a blank page (the same single
        // write a zero-extend cost, plus one CRC). That image is immediately
        // shadowed by this dirty hot page and overwritten on the next flush.
        // If the hot page never reaches disk (a crash, a rollback that
        // discards it), the file keeps a valid empty page there rather than
        // zeros. WAL replay after a crash re-places any committed row.
        let mut page = Page::new(page_id, PageType::Data);
        // `check_row_size` at the top of `insert` guarantees this fits, but
        // keep a graceful error (never a panic) as defence in depth.
        let slot = page.insert(row_data).ok_or_else(|| {
            io::Error::from(StorageError::RowTooLarge {
                size: row_data.len(),
                max: MAX_ROW_DATA_SIZE,
            })
        })?;
        let free = page.free_space();
        self.note_free_bytes(page_id, free);
        self.install_fresh_hot(page_id, page)?;
        Ok(RowId {
            page_id,
            slot_index: slot,
        })
    }

    /// Place a row at an exact RowId. Used only by WAL replay so that a
    /// re-applied Insert lands at the *same* (page, slot) it occupied before
    /// the crash — keeping every later Update/Delete record (which carry that
    /// RowId) correctly targeted. The normal `insert` self-assigns the next
    /// free slot, which can diverge from the logged RowId after a
    /// partial-flush crash (different page packing) and silently orphan those
    /// later records — one of the v0.4.x data-loss bugs.
    ///
    /// Grows the file with valid empty pages (never zero pages) up to the
    /// target page, then delegates to `Page::place_at_slot`. Idempotent:
    /// re-placing a slot that already holds exactly `row_data` is a no-op.
    ///
    /// Fails closed when the slot already exists with different bytes or is
    /// deleted, when the target is an overflow page, and when the row does
    /// not fit even after compaction. Each of those means the page does not
    /// match the log, and reporting success there is how a committed row used
    /// to vanish during replay (ENG-9339).
    pub fn insert_at(&mut self, rid: RowId, row_data: &[u8]) -> io::Result<()> {
        match self.redo_insert(rid, row_data)? {
            RedoOutcome::Applied => Ok(()),
            RedoOutcome::Occupied => Err(replay_mismatch(
                rid,
                "the slot already holds a different row",
            )),
            RedoOutcome::Deleted => Err(replay_mismatch(rid, "the slot is already deleted")),
            RedoOutcome::NoRoom => Err(replay_mismatch(
                rid,
                "the row does not fit on the page even after compaction",
            )),
        }
    }

    /// [`Self::insert_at`] without the verdict: says what the slot held
    /// instead of failing, so WAL replay can check the rest of the log before
    /// it decides. A slot that already holds `row_data` counts as applied.
    pub(crate) fn redo_insert(&mut self, rid: RowId, row_data: &[u8]) -> io::Result<RedoOutcome> {
        // No row ever lives below the first data page: on a heap with a
        // superblock, page 0 is the superblock. A record that names it was
        // written by a build with ENG-9347 (a row inserted over the
        // superblock). Placing it would destroy the superblock, so refuse
        // and let the open fail loudly instead of making the heap unopenable.
        if rid.page_id < self.first_data_page {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "replay: insert at {rid:?} names the heap superblock (page {}), \
                     which never holds rows",
                    rid.page_id
                ),
            ));
        }
        // Grow the file so the target page exists. Initialise each new page
        // as a proper empty page so a later read sees a valid layout.
        if rid.page_id >= self.disk.num_pages() {
            self.disable_mmap();
            while self.disk.num_pages() <= rid.page_id {
                self.allocate_blank_page()?;
            }
        }
        self.ensure_hot(rid.page_id)?;
        self.remember_page_before_statement_write(rid.page_id)?;
        let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
        // A page that was allocated (file grown) but never flushed with real
        // data before the crash reads back as a zero page — a malformed
        // header with `free_start = 0`. Re-initialise it as a fresh empty
        // page so the row lands in a valid layout. (Valid pages, including a
        // persisted prefix on this page, have `free_start >= PAGE_HEADER_SIZE`
        // and are left untouched.)
        if hot.page.is_blank() {
            hot.page = Page::new(rid.page_id, PageType::Data);
        }
        if hot.page.is_overflow() {
            return Err(replay_mismatch(rid, "the target is an overflow page"));
        }
        let placement = hot.page.place_at_slot(rid.slot_index, row_data);
        if placement == SlotPlacement::Conflict {
            return Ok(if hot.page.get(rid.slot_index).is_some() {
                RedoOutcome::Occupied
            } else {
                RedoOutcome::Deleted
            });
        }
        if placement == SlotPlacement::NoRoom {
            // `Page::insert_at_slot` refuses on free space alone, however much
            // reclaimable space the page holds. [`HeapFile::insert`] compacts
            // in exactly this position, so a row can have been placed at
            // runtime purely because compaction reclaimed what deleted rows
            // left behind, and the RowId it chose is what the log records.
            // Replay reaches that Insert record through here and has to be
            // able to reproduce it: without this retry, a crash after an
            // ordinary insert into a page with reclaimable space left the data
            // directory unopenable. (A relocating update is logged as a Delete
            // plus an Insert, so it makes the page and then needs it.)
            //
            // Compacting here is safe for everything that replays after it.
            // `Page::compact` rewrites only the *offset* of a live slot entry,
            // leaves every tombstone entry exactly as it is, and never touches
            // `slot_count`, so slot indices are preserved and the later Update
            // and Delete records in the same replay stay targeted at the rows
            // they name.
            let mut placed = false;
            if hot.page.dead_space() > 0 && hot.page.compact() {
                // The page was rewritten whether or not the row now fits.
                hot.dirty = true;
                placed = hot.page.place_at_slot(rid.slot_index, row_data) == SlotPlacement::Placed;
            }
            if !placed {
                return Ok(RedoOutcome::NoRoom);
            }
        }
        hot.dirty = true;
        Ok(RedoOutcome::Applied)
    }

    /// Redo one logged in-place `Update` record at its exact RowId. WAL replay
    /// only.
    ///
    /// The log writes an Update record only for an update that kept its RowId
    /// at runtime: a relocating update is logged as a Delete plus an Insert
    /// (see `Catalog::update_logged`). So the redo has to keep the RowId too.
    /// [`Self::update`] cannot be used for it. When the new bytes do not fit
    /// the page's contiguous free space, `update` moves the row with delete +
    /// insert into a slot it picks itself, and a later Insert record in the
    /// same log may name that slot. That is how replay used to drop a
    /// committed row (ENG-9339).
    ///
    /// The page replay rebuilds can keep its free space in a different place
    /// than the page the record was logged against, because compaction is
    /// never logged. Compacting first reclaims every byte the live page could
    /// have used. If the row still does not fit, this returns
    /// [`RedoOutcome::NoRoom`] and changes nothing but the layout: it never
    /// moves the row.
    ///
    /// Returns [`RedoOutcome::Deleted`], changing nothing, when the slot
    /// exists but is deleted. Both are expected on a page that reached disk
    /// carrying changes logged after this record, and the caller decides from
    /// the rest of the log whether that is what happened. A slot that was
    /// never written, a missing page or an overflow page is an error.
    pub(crate) fn redo_update(&mut self, rid: RowId, row_data: &[u8]) -> io::Result<RedoOutcome> {
        Self::check_row_size(row_data)?;
        if rid.page_id >= self.disk.num_pages() {
            return Err(replay_mismatch(rid, "the page does not exist"));
        }
        self.ensure_hot(rid.page_id)?;
        self.remember_page_before_statement_write(rid.page_id)?;
        let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
        if hot.page.is_overflow() {
            return Err(replay_mismatch(rid, "the target is an overflow page"));
        }
        if rid.slot_index >= hot.page.slot_count() {
            return Err(replay_mismatch(rid, "the updated slot was never written"));
        }
        let Some(old_len) = hot.page.get(rid.slot_index).map(<[u8]>::len) else {
            return Ok(RedoOutcome::Deleted);
        };
        if hot.page.update_fit(rid.slot_index, row_data.len()) == UpdateFit::Relocates
            && hot.page.dead_space() > 0
            && hot.page.compact()
        {
            hot.dirty = true;
        }
        if !hot.page.update(rid.slot_index, row_data) {
            return Ok(RedoOutcome::NoRoom);
        }
        hot.dirty = true;
        // Same accounting as `update`: compaction moves bytes, it does not
        // change the page's reclaimable total, and the update moves it by the
        // difference between the two lengths.
        self.adjust_free_bytes(rid.page_id, old_len as i32 - row_data.len() as i32);
        Ok(RedoOutcome::Applied)
    }

    /// Redo one logged `Delete` record at its exact RowId. WAL replay only.
    ///
    /// A slot that is already deleted is a no-op: that is the state a page is
    /// in when it reached disk after the delete. A slot that was never
    /// written, a missing page or an overflow page is an error, where replay
    /// used to ignore every failure of the delete it was redoing.
    pub(crate) fn redo_delete(&mut self, rid: RowId) -> io::Result<()> {
        if rid.page_id >= self.disk.num_pages() {
            return Err(replay_mismatch(rid, "the page does not exist"));
        }
        self.ensure_hot(rid.page_id)?;
        let hot = self.hot_page.as_ref().expect("ensure_hot guarantees Some");
        if hot.page.is_overflow() {
            return Err(replay_mismatch(rid, "the target is an overflow page"));
        }
        if rid.slot_index >= hot.page.slot_count() {
            return Err(replay_mismatch(rid, "the deleted slot was never written"));
        }
        if hot.page.get(rid.slot_index).is_none() {
            return Ok(());
        }
        self.delete(rid)
    }

    /// Borrow a row's raw bytes for a single read without copying them into a
    /// temporary `Vec<u8>`. Mirrors [`Self::get`] exactly across `hot_page`,
    /// `dirty_buffer`, `mmap_ptr`, and CRC-verified disk reads.
    #[inline]
    pub fn with_row_bytes_ref<R, F>(&self, rid: RowId, f: F) -> io::Result<Option<R>>
    where
        F: FnOnce(&[u8]) -> io::Result<R>,
    {
        if let Some(hot) = &self.hot_page {
            if hot.page_id == rid.page_id {
                return hot.page.get(rid.slot_index).map(f).transpose();
            }
        }
        if !self.dirty_buffer.is_empty() {
            if let Some(page) = self.dirty_buffer.get(&rid.page_id) {
                return page.get(rid.slot_index).map(f).transpose();
            }
        }
        if let Some((ptr, len)) = self.mmap_ptr {
            let offset = rid.page_id as usize * PAGE_SIZE;
            if offset + PAGE_SIZE <= len {
                // SAFETY: same mmap read contract as `HeapFile::get`.
                let page_bytes = unsafe { std::slice::from_raw_parts(ptr.add(offset), PAGE_SIZE) };
                if rid.slot_index >= crate::page::slot_count_from_page(page_bytes) {
                    return Ok(None);
                }
                return crate::page::slot_bytes_from_page(page_bytes, rid.slot_index)
                    .map(f)
                    .transpose();
            }
        }
        if rid.page_id >= self.disk.num_pages() {
            return Ok(None);
        }
        let mut aligned = AlignedPageBuf::uninit();
        let buf = self.disk.read_page_uninit(rid.page_id, &mut aligned)?;
        Page::verify_bytes_mut(buf)?;
        check_written(buf, rid.page_id, self.written_pages)?;
        if rid.slot_index >= crate::page::slot_count_from_page(buf) {
            return Ok(None);
        }
        match crate::page::slot_bytes_from_page(buf, rid.slot_index) {
            Some(row) => {
                validate_row_format(row)?;
                f(row).map(Some)
            }
            None => Ok(None),
        }
    }

    /// Read row data by RowId.
    ///
    /// Mission F: `#[inline]` so the mmap-fast-path branch can fold into
    /// `Catalog::get → Table::get → HeapFile::get` callsites. The hot path
    /// is the mmap branch — inlining lets LTO collapse the whole chain.
    ///
    /// Mission C Phase 1: if the hot page holds `rid.page_id`, read from
    /// it directly. This is what keeps `update_by_pk` fast: the read for
    /// the old row lands on the hot page we're about to write back.
    ///
    /// `Ok(None)` means the slot is genuinely deleted or was never written.
    /// A failed read or a page that fails its CRC is an `Err`: mapping either
    /// to `None` made an indexed point lookup on a rotted page answer "no such
    /// row" with a success status.
    #[inline]
    pub fn get(&self, rid: RowId) -> io::Result<Option<Vec<u8>>> {
        // Mission C: dirty hot page takes precedence over both mmap and
        // disk — it holds writes that haven't landed yet.
        if let Some(hot) = &self.hot_page {
            if hot.page_id == rid.page_id {
                return Ok(hot.page.get(rid.slot_index).map(|d| d.to_vec()));
            }
        }

        // Mission C Phase 9: parked dirty page is also authoritative
        // over mmap/disk.
        if !self.dirty_buffer.is_empty() {
            if let Some(page) = self.dirty_buffer.get(&rid.page_id) {
                return Ok(page.get(rid.slot_index).map(|d| d.to_vec()));
            }
        }

        // Fast path: mmap — read directly from mapped memory
        if let Some((ptr, len)) = self.mmap_ptr {
            let offset = rid.page_id as usize * PAGE_SIZE;
            if offset + PAGE_SIZE <= len {
                // SAFETY: `ptr` points to a valid read-only mmap of `len`
                // bytes. We checked `offset + PAGE_SIZE <= len`, so the
                // slice is within bounds. The mmap is `MAP_PRIVATE` and
                // `PROT_READ`, and no concurrent writer can mutate the
                // underlying file region while the RwLock read guard is
                // held.
                let page_bytes = unsafe { std::slice::from_raw_parts(ptr.add(offset), PAGE_SIZE) };
                // Bounds check: validate slot_index against the page's
                // actual slot count to prevent OOB reads from stale/invalid
                // RowIds. `slot_count_from_page` clamps a corrupt count to
                // what the page can physically hold, and
                // `slot_bytes_from_page` refuses a slot entry whose
                // offset/length runs off the page, so neither a wild count
                // nor a wild entry can underflow into an out-of-range slice
                // (which in a release build with `panic = "abort"` would kill
                // the process). This path deliberately does NOT verify the
                // page CRC: that is the documented mmap performance tradeoff.
                if rid.slot_index >= crate::page::slot_count_from_page(page_bytes) {
                    return Ok(None);
                }
                return Ok(
                    crate::page::slot_bytes_from_page(page_bytes, rid.slot_index)
                        .map(|row| row.to_vec()),
                );
            }
        }

        if rid.page_id >= self.disk.num_pages() {
            // A rid past the end of the heap addresses a page that was never
            // written. Absent, not an I/O failure.
            return Ok(None);
        }
        let mut aligned = AlignedPageBuf::uninit();
        let buf = self.disk.read_page_uninit(rid.page_id, &mut aligned)?;
        // The disk point-lookup path consults the CRC (validate-if-present)
        // rather than trusting the bytes, so a corrupt page is refused
        // instead of yielding garbage or panicking. The row is copied out of
        // `buf`, so the check must not build a Page.
        Page::verify_bytes_mut(buf)?;
        check_written(buf, rid.page_id, self.written_pages)?;
        // The CRC only covers pages this build (or a recent one) wrote. A
        // legacy page has none, so the row header is the last thing standing
        // between rotted bytes and a decoder that trusts the version.
        // `slot_bytes_from_page` does not check the slot count itself.
        if rid.slot_index >= crate::page::slot_count_from_page(buf) {
            return Ok(None);
        }
        match crate::page::slot_bytes_from_page(buf, rid.slot_index) {
            Some(row) => {
                validate_row_format(row)?;
                Ok(Some(row.to_vec()))
            }
            None => Ok(None),
        }
    }

    /// Read many rows, preserving order and duplicate ids.
    ///
    /// The answer for each id is what [`Self::get`] returns for it. See
    /// [`Self::visit_many`] for how pages are read; this copies each row out.
    /// Overflow chains are not followed here. The caller decodes them, as
    /// [`crate::table::Table::get`] does.
    pub fn get_many(&self, rids: &[RowId], depth: usize) -> io::Result<Vec<Option<Vec<u8>>>> {
        let mut out: Vec<Option<Vec<u8>>> = vec![None; rids.len()];
        self.visit_many(rids, depth, |position, row| {
            out[position] = row.map(<[u8]>::to_vec);
            Ok(())
        })?;
        Ok(out)
    }

    /// Call `f(position, row)` once for every entry of `rids`, where
    /// `position` indexes `rids` and `row` is what [`Self::get`] returns for
    /// that id, borrowed instead of copied. Calls are not in request order.
    /// The first error, from a read or from `f`, stops the visit and is
    /// returned.
    ///
    /// A row on the hot page, in the dirty buffer, or inside the persistent
    /// mmap is read in place, exactly as [`Self::get`] reads it. Every other
    /// row needs its page from disk. Each distinct page is read once and
    /// checked with [`Page::verify_bytes`], however many requested rows it
    /// holds.
    ///
    /// Disk pages are read one at a time into a single reused buffer, so a
    /// batch the OS already caches costs one positioned read per page and no
    /// per-page allocation or thread. Only when one of those reads takes longer
    /// than [`COLD_PAGE_READ`] (the page came from the device, not from memory)
    /// does the rest of the batch go to [`read_pages_verified`] at `depth`, and
    /// only when the batch needs at least [`MIN_PARALLEL_PAGES`] disk pages.
    /// Overflow chains are not followed here.
    pub fn visit_many<F>(&self, rids: &[RowId], depth: usize, mut f: F) -> io::Result<()>
    where
        F: FnMut(usize, Option<&[u8]>) -> io::Result<()>,
    {
        let mut disk = DiskPageGroups::default();
        for (position, &rid) in rids.iter().enumerate() {
            // Same precedence as `get`: hot page, dirty buffer, mmap, disk.
            if let Some(hot) = &self.hot_page {
                if hot.page_id == rid.page_id {
                    f(position, hot.page.get(rid.slot_index))?;
                    continue;
                }
            }
            if !self.dirty_buffer.is_empty() {
                if let Some(page) = self.dirty_buffer.get(&rid.page_id) {
                    f(position, page.get(rid.slot_index))?;
                    continue;
                }
            }
            if let Some(page_bytes) = self.mapped_page(rid.page_id) {
                // `get`'s mmap branch: count check, bounded slot read, no CRC.
                let row = if rid.slot_index >= crate::page::slot_count_from_page(page_bytes) {
                    None
                } else {
                    crate::page::slot_bytes_from_page(page_bytes, rid.slot_index)
                };
                f(position, row)?;
                continue;
            }
            if rid.page_id >= self.disk.num_pages() {
                f(position, None)?;
                continue;
            }
            disk.push(rid, position);
        }
        if disk.pages.is_empty() {
            return Ok(());
        }

        let may_go_parallel = depth > 1 && disk.pages.len() >= MIN_PARALLEL_PAGES;
        let mut aligned = AlignedPageBuf::uninit();
        for group in 0..disk.pages.len() {
            let started = may_go_parallel.then(std::time::Instant::now);
            let page = self
                .disk
                .read_page_uninit(disk.pages[group], &mut aligned)?;
            let cold = started.is_some_and(|started| started.elapsed() > COLD_PAGE_READ)
                || (may_go_parallel && testing::page_reads_look_cold());
            Page::verify_bytes_mut(page)?;
            check_written(page, disk.pages[group], self.written_pages)?;
            disk.visit_page(group, page, &mut f)?;
            if cold {
                // The device is serving this batch. Read the rest together.
                let rest = group + 1;
                let fetched = read_pages_verified(&self.disk, &disk.pages[rest..], depth)?;
                for (offset, page) in fetched.iter().enumerate() {
                    check_written(page, disk.pages[rest + offset], self.written_pages)?;
                    disk.visit_page(rest + offset, page, &mut f)?;
                }
                return Ok(());
            }
        }
        Ok(())
    }

    /// The persistent mmap's view of `page_id`, if the mmap covers it.
    #[inline]
    fn mapped_page(&self, page_id: u32) -> Option<&[u8]> {
        let (ptr, len) = self.mmap_ptr?;
        let offset = page_id as usize * PAGE_SIZE;
        if offset + PAGE_SIZE > len {
            return None;
        }
        // SAFETY: same as `get`'s mmap branch. `ptr` points to a valid
        // read-only mmap of `len` bytes, the range was checked above, and no
        // writer can change the mapped region while `&self` is borrowed.
        Some(unsafe { std::slice::from_raw_parts(ptr.add(offset), PAGE_SIZE) })
    }

    /// Delete a row by marking its slot as deleted.
    ///
    /// Mission C Phase 1: land the change on the hot page so back-to-back
    /// deletes targeting the same page coalesce into one disk write.
    pub fn delete(&mut self, rid: RowId) -> io::Result<()> {
        self.ensure_hot(rid.page_id)?;
        self.remember_page_before_statement_write(rid.page_id)?;
        let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
        // The row's bytes stay where they are until the page is compacted,
        // so what the delete releases is exactly its length. The slot entry
        // itself stays as a tombstone and is not reclaimed.
        let released = hot.page.get(rid.slot_index).map_or(0, |row| row.len());
        hot.page.delete(rid.slot_index);
        hot.dirty = true;
        self.adjust_free_bytes(rid.page_id, released as i32);
        Ok(())
    }

    /// Delete a row while giving the caller access to the old bytes in a
    /// single `ensure_hot` pass. The closure runs against the live row
    /// bytes *before* the slot is marked deleted — callers use this to
    /// pull out index keys for secondary-index maintenance without
    /// paying for a second `ensure_hot` round-trip.
    ///
    /// Mission C Phase 12: `Table::delete_many` threads the index-key
    /// extraction through this primitive, so a bulk delete does one
    /// ensure_hot per row instead of two. For a 20K-row
    /// `delete_by_filter` that saves ~800μs of redundant hot-slot lookups.
    ///
    /// Returns `Ok(true)` if the slot was found and deleted, `Ok(false)`
    /// if the slot was already missing (caller should treat as a no-op).
    #[inline]
    pub fn delete_with_hook<F>(&mut self, rid: RowId, hook: F) -> io::Result<bool>
    where
        F: FnOnce(&[u8]),
    {
        self.ensure_hot(rid.page_id)?;
        self.remember_page_before_statement_write(rid.page_id)?;
        let released = {
            let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
            // Run the hook under a scoped immutable borrow of the page,
            // then drop that borrow before re-borrowing mutably for
            // `delete`.
            let released = if let Some(bytes) = hot.page.get(rid.slot_index) {
                hook(bytes);
                Some(bytes.len())
            } else {
                None
            };
            if released.is_some() {
                hot.page.delete(rid.slot_index);
                hot.dirty = true;
            }
            released
        };
        match released {
            Some(released) => {
                self.adjust_free_bytes(rid.page_id, released as i32);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Apply an in-place mutation to a row's raw bytes. The closure
    /// receives a `&mut [u8]` of exactly the current row size and MUST NOT
    /// change the slice length. Returns `Ok(true)` if the mutation was
    /// applied, `Ok(false)` if the row is deleted or gone.
    ///
    /// Mission C Phase 4: lets the executor's update-by-pk fast path
    /// patch a fixed-width column (e.g. `age := 42`) directly on the hot
    /// page without allocating a `Vec<Value>`, calling `decode_row`, or
    /// re-running `encode_row_into`. For a 6-column User row that was
    /// ~700ns of work per update; this primitive replaces it with a
    /// single in-memory copy plus a branch.
    #[inline]
    pub fn with_row_bytes_mut<F>(&mut self, rid: RowId, f: F) -> io::Result<bool>
    where
        F: FnOnce(&mut [u8]),
    {
        self.ensure_hot(rid.page_id)?;
        self.remember_page_before_statement_write(rid.page_id)?;
        let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
        if let Some(bytes) = hot.page.slot_bytes_mut(rid.slot_index) {
            // v0.11 overflow safety: byte-patch closures assume v1 layout math.
            // Refuse v2 rows so a caller can never corrupt a spilled row's
            // bytes through this primitive; the executor routes v2-capable
            // tables to the reassembling update path instead.
            if row_is_v2(bytes) {
                return Ok(false);
            }
            f(bytes);
            hot.dirty = true;
            return Ok(true);
        }
        Ok(false)
    }

    /// Apply an in-place mutation that may SHRINK a row. The closure
    /// receives `&mut [u8]` of the current row and returns `Some(new_len)`
    /// if the mutation succeeded (with `new_len <= current len`), or
    /// `None` to signal "doesn't fit in place, caller should fall back".
    /// On success the slot directory is updated so the row is now
    /// `new_len` bytes long.
    ///
    /// Mission C Phase 10: backs the var-column update fast path for
    /// `update_by_filter`. The closure uses
    /// [`crate::row::patch_var_column_in_place`] to rewrite the single
    /// changed var column in the row's raw bytes without invoking
    /// `decode_row` / `encode_row_into`.
    ///
    /// Returns `Ok(true)` if the patch landed, `Ok(false)` if the row is
    /// deleted/missing OR the closure returned `None`.
    #[inline]
    pub fn patch_row_shrink<F>(&mut self, rid: RowId, f: F) -> io::Result<bool>
    where
        F: FnOnce(&mut [u8]) -> Option<u16>,
    {
        self.ensure_hot(rid.page_id)?;
        self.remember_page_before_statement_write(rid.page_id)?;
        let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
        let Some(bytes) = hot.page.slot_bytes_mut(rid.slot_index) else {
            return Ok(false);
        };
        // v0.11 overflow safety: refuse v2 rows (defence in depth — the patch
        // closure's `patch_var_column_in_place` also refuses them). A v2 row
        // patched with v1 offset math would corrupt.
        if row_is_v2(bytes) {
            return Ok(false);
        }
        let old_len = bytes.len();
        let Some(new_len) = f(bytes) else {
            return Ok(false);
        };
        // Defence in depth: the helper's contract says new_len <= old_len,
        // but if a bug upstream lies to us we don't want to silently corrupt
        // the slot directory.
        if (new_len as usize) > old_len {
            return Ok(false);
        }
        if (new_len as usize) != old_len {
            hot.page.shrink_slot(rid.slot_index, new_len);
        }
        hot.dirty = true;
        Ok(true)
    }

    /// Apply a borrowed read to a row's raw bytes. Like
    /// `with_row_bytes_mut` but without the mutable-access path — the
    /// closure sees the row slice, runs, and returns. No `Vec<u8>` is
    /// allocated, so callers that only want to decode a few columns
    /// (e.g. the index-maintenance side of `Table::delete`) can skip the
    /// per-row clone that `HeapFile::get` would otherwise force.
    ///
    /// Mission C Phase 7: this is the read-side counterpart to the
    /// write-side primitive that backs the Mission C Phase 4 update fast
    /// path. Same rationale — avoid allocating a whole row buffer just
    /// to read a handful of bytes out of it.
    #[inline]
    pub fn with_row_bytes<R, F>(&mut self, rid: RowId, f: F) -> io::Result<Option<R>>
    where
        F: FnOnce(&[u8]) -> R,
    {
        self.ensure_hot(rid.page_id)?;
        let hot = self.hot_page.as_ref().expect("ensure_hot guarantees Some");
        if let Some(bytes) = hot.page.get(rid.slot_index) {
            return Ok(Some(f(bytes)));
        }
        Ok(None)
    }

    /// Single-pass scan-and-delete. Walks every page in order, running
    /// `pred` on each live row's raw bytes. When `pred` returns `true`,
    /// `hook` is called with the same bytes (caller uses this to extract
    /// index keys before the slot is cleared) and the slot is marked
    /// deleted in place. Returns the total number of rows removed.
    ///
    /// Mission C Phase 16: fuses `collect_rids_for_mutation` +
    /// `delete_many` into one traversal. The old path did two walks over
    /// the heap — first building a `Vec<RowId>` via `for_each_row` (reads
    /// from mmap), then visiting each rid via `delete_with_hook` which
    /// called `ensure_hot(rid.page_id)` per row. Even when the rids were
    /// already sorted by page_id, every page boundary cost a
    /// `park_hot_page` + `Page::from_bytes` (4KB memcpy from the dirty
    /// buffer or mmap). For a 100K-row `delete_by_filter` with ~20K
    /// matches spread across ~3000 pages, that was ~3000 redundant page
    /// installs worth ~500-800ns each — meaningful slice of a ~1.9ms
    /// query. This primitive does exactly one `ensure_hot` per page and
    /// mutates in place under the single pinned borrow.
    #[inline]
    pub fn scan_delete_matching<P, H>(&mut self, mut pred: P, mut hook: H) -> io::Result<u64>
    where
        P: FnMut(&[u8]) -> bool,
        H: FnMut(RowId, &[u8]),
    {
        const CHUNK_PAGES: usize = 64;
        let num_pages = self.disk.num_pages();
        let written_pages = self.written_pages;
        let start_page = self.first_data_page;
        if start_page >= num_pages {
            return Ok(0);
        }
        let mut count = 0u64;
        let mut chunk_buf: Vec<[u8; PAGE_SIZE]> = Vec::new();
        let mut page_id = start_page;

        while page_id < num_pages {
            // In-memory page (hot or parked dirty) — inspect via ensure_hot.
            if self.is_page_in_memory(page_id) {
                self.ensure_hot(page_id)?;
                count +=
                    self.delete_matching_on_hot_page(page_id, 0, true, &mut pred, &mut hook)?;
                page_id += 1;
                continue;
            }

            // Mmap fast path: scan the mapped page directly; install as hot
            // only if at least one row matches `pred`.
            if let Some((ptr, len)) = self.mmap_ptr {
                let offset = page_id as usize * PAGE_SIZE;
                if offset + PAGE_SIZE <= len {
                    // SAFETY: `offset + PAGE_SIZE <= len` is verified above and
                    // `mmap_ptr` is a valid read-only mapping for `len` bytes.
                    let page_bytes =
                        unsafe { std::slice::from_raw_parts(ptr.add(offset), PAGE_SIZE) };
                    if page_bytes[4] != crate::page::PageType::Overflow as u8 {
                        let slot_count = crate::page::slot_count_from_page(page_bytes);
                        let mut first_match = None;
                        for slot in 0..slot_count {
                            if let Some(bytes) = crate::page::slot_bytes_from_page(page_bytes, slot)
                            {
                                if pred(bytes) {
                                    first_match = Some(slot);
                                    break;
                                }
                            }
                        }
                        if let Some(first_slot) = first_match {
                            self.install_clean_hot(page_id, page_bytes)?;
                            count += self.delete_matching_on_hot_page(
                                page_id, first_slot, false, &mut pred, &mut hook,
                            )?;
                        }
                    }
                    page_id += 1;
                    continue;
                }
            }

            // Disk path: coalesce up to CHUNK_PAGES contiguous non-memory pages
            // into a single positioned read, verify each page CRC, and install
            // only pages with at least one matching row.
            let run_start = page_id;
            let max_end = num_pages.min(run_start + CHUNK_PAGES as u32);
            let mut run_end = run_start + 1;
            while run_end < max_end && !self.is_page_in_memory(run_end) {
                run_end += 1;
            }
            let run_len = (run_end - run_start) as usize;
            if chunk_buf.len() < run_len {
                chunk_buf.resize(run_len, [0u8; PAGE_SIZE]);
            }
            self.disk
                .read_contiguous_into(run_start, &mut chunk_buf[..run_len])?;

            for (i, buf) in chunk_buf.iter().enumerate().take(run_len) {
                let pid = run_start + i as u32;
                Page::verify_bytes(buf).map_err(io::Error::from)?;
                check_written(buf, pid, written_pages)?;
                if buf[4] == crate::page::PageType::Overflow as u8 {
                    continue;
                }
                let slot_count = crate::page::slot_count_from_page(buf);
                let mut first_match = None;
                for slot in 0..slot_count {
                    if let Some(bytes) = crate::page::slot_bytes_from_page(buf, slot) {
                        if pred(bytes) {
                            first_match = Some(slot);
                            break;
                        }
                    }
                }
                if let Some(first_slot) = first_match {
                    self.install_clean_hot(pid, buf)?;
                    count += self.delete_matching_on_hot_page(
                        pid, first_slot, false, &mut pred, &mut hook,
                    )?;
                }
            }
            page_id = run_end;
        }
        Ok(count)
    }

    /// Delete matching slots on the currently installed `hot_page` for `page_id`
    /// starting at `start_slot`. When `eval_first` is `false`, `start_slot` has
    /// already matched `pred` during the pre-scan.
    fn delete_matching_on_hot_page<P, H>(
        &mut self,
        page_id: u32,
        start_slot: u16,
        eval_first: bool,
        pred: &mut P,
        hook: &mut H,
    ) -> io::Result<u64>
    where
        P: FnMut(&[u8]) -> bool,
        H: FnMut(RowId, &[u8]),
    {
        if self
            .hot_page
            .as_ref()
            .expect("ensure_hot guarantees Some")
            .page
            .is_overflow()
        {
            return Ok(0);
        }
        let mut count = 0u64;
        let mut released = 0usize;
        let slot_count = self
            .hot_page
            .as_ref()
            .expect("ensure_hot guarantees Some")
            .page
            .slot_count();
        for slot in start_slot..slot_count {
            let matched_len = {
                let hot = self.hot_page.as_ref().expect("ensure_hot guarantees Some");
                match hot.page.get(slot) {
                    Some(bytes) if (!eval_first && slot == start_slot) || pred(bytes) => {
                        Some(bytes.len())
                    }
                    _ => None,
                }
            };
            if let Some(len) = matched_len {
                self.remember_page_before_statement_write(page_id)?;
                let rid = RowId {
                    page_id,
                    slot_index: slot,
                };
                {
                    let hot = self.hot_page.as_ref().expect("ensure_hot guarantees Some");
                    if let Some(bytes) = hot.page.get(slot) {
                        hook(rid, bytes);
                    }
                }
                let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
                hot.page.delete(slot);
                released += len;
                count += 1;
            }
        }
        if released > 0 {
            let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
            hot.dirty = true;
            self.adjust_free_bytes(page_id, released as i32);
        }
        Ok(count)
    }

    /// Single-pass scan that evaluates a predicate and applies an in-place
    /// mutation to every matching row. Returns `(patched_count, fallback_rids)`
    /// where `fallback_rids` contains rows that matched the predicate but
    /// where `try_mutate` returned `None` (e.g. a var-col patch that
    /// couldn't shrink in place).
    ///
    /// `try_mutate` receives the row's raw `&mut [u8]` and returns
    /// `Some(new_len)` on success (the slot is shrunk if `new_len < old_len`)
    /// or `None` to signal a fallback. For fixed-width patches that don't
    /// change row length, return `Some(bytes.len() as u16)`.
    ///
    /// The `hook` closure fires after every successful patch with the
    /// post-mutation bytes — used by the catalog layer for WAL logging.
    ///
    /// Perf sprint: mirrors `scan_delete_matching` but mutates instead of
    /// deleting. Eliminates the two-pass collect-RIDs-then-loop pattern
    /// that caused `update_by_filter` to pay one `ensure_hot` per matched
    /// row on the second pass.
    pub fn scan_patch_matching<P, M, H>(
        &mut self,
        mut pred: P,
        mut try_mutate: M,
        mut hook: H,
    ) -> io::Result<(u64, Vec<RowId>)>
    where
        P: FnMut(&[u8]) -> bool,
        M: FnMut(&mut [u8]) -> Option<u16>,
        H: FnMut(RowId, &[u8]),
    {
        const CHUNK_PAGES: usize = 64;
        let num_pages = self.disk.num_pages();
        let written_pages = self.written_pages;
        let start_page = self.first_data_page;
        if start_page >= num_pages {
            return Ok((0, Vec::new()));
        }
        let mut count = 0u64;
        let mut fallback: Vec<RowId> = Vec::new();
        let mut chunk_buf: Vec<[u8; PAGE_SIZE]> = Vec::new();
        let mut page_id = start_page;

        while page_id < num_pages {
            if self.is_page_in_memory(page_id) {
                self.ensure_hot(page_id)?;
                count += self.patch_matching_on_hot_page(
                    page_id,
                    0,
                    true,
                    &mut pred,
                    &mut try_mutate,
                    &mut hook,
                    &mut fallback,
                )?;
                page_id += 1;
                continue;
            }

            if let Some((ptr, len)) = self.mmap_ptr {
                let offset = page_id as usize * PAGE_SIZE;
                if offset + PAGE_SIZE <= len {
                    // SAFETY: `offset + PAGE_SIZE <= len` is verified above and
                    // `mmap_ptr` is a valid read-only mapping for `len` bytes.
                    let page_bytes =
                        unsafe { std::slice::from_raw_parts(ptr.add(offset), PAGE_SIZE) };
                    if page_bytes[4] != crate::page::PageType::Overflow as u8 {
                        let slot_count = crate::page::slot_count_from_page(page_bytes);
                        let mut first_match = None;
                        for slot in 0..slot_count {
                            if let Some(bytes) = crate::page::slot_bytes_from_page(page_bytes, slot)
                            {
                                if pred(bytes) {
                                    first_match = Some(slot);
                                    break;
                                }
                            }
                        }
                        if let Some(first_slot) = first_match {
                            self.install_clean_hot(page_id, page_bytes)?;
                            count += self.patch_matching_on_hot_page(
                                page_id,
                                first_slot,
                                false,
                                &mut pred,
                                &mut try_mutate,
                                &mut hook,
                                &mut fallback,
                            )?;
                        }
                    }
                    page_id += 1;
                    continue;
                }
            }

            let run_start = page_id;
            let max_end = num_pages.min(run_start + CHUNK_PAGES as u32);
            let mut run_end = run_start + 1;
            while run_end < max_end && !self.is_page_in_memory(run_end) {
                run_end += 1;
            }
            let run_len = (run_end - run_start) as usize;
            if chunk_buf.len() < run_len {
                chunk_buf.resize(run_len, [0u8; PAGE_SIZE]);
            }
            self.disk
                .read_contiguous_into(run_start, &mut chunk_buf[..run_len])?;

            for (i, buf) in chunk_buf.iter().enumerate().take(run_len) {
                let pid = run_start + i as u32;
                Page::verify_bytes(buf).map_err(io::Error::from)?;
                check_written(buf, pid, written_pages)?;
                if buf[4] == crate::page::PageType::Overflow as u8 {
                    continue;
                }
                let slot_count = crate::page::slot_count_from_page(buf);
                let mut first_match = None;
                for slot in 0..slot_count {
                    if let Some(bytes) = crate::page::slot_bytes_from_page(buf, slot) {
                        if pred(bytes) {
                            first_match = Some(slot);
                            break;
                        }
                    }
                }
                if let Some(first_slot) = first_match {
                    self.install_clean_hot(pid, buf)?;
                    count += self.patch_matching_on_hot_page(
                        pid,
                        first_slot,
                        false,
                        &mut pred,
                        &mut try_mutate,
                        &mut hook,
                        &mut fallback,
                    )?;
                }
            }
            page_id = run_end;
        }
        Ok((count, fallback))
    }

    #[allow(clippy::too_many_arguments)]
    fn patch_matching_on_hot_page<P, M, H>(
        &mut self,
        page_id: u32,
        start_slot: u16,
        eval_first: bool,
        pred: &mut P,
        try_mutate: &mut M,
        hook: &mut H,
        fallback: &mut Vec<RowId>,
    ) -> io::Result<u64>
    where
        P: FnMut(&[u8]) -> bool,
        M: FnMut(&mut [u8]) -> Option<u16>,
        H: FnMut(RowId, &[u8]),
    {
        // Skip overflow-chain pages (no slot directory to patch).
        if self
            .hot_page
            .as_ref()
            .expect("ensure_hot guarantees Some")
            .page
            .is_overflow()
        {
            return Ok(0);
        }
        let slot_count = self
            .hot_page
            .as_ref()
            .expect("ensure_hot guarantees Some")
            .page
            .slot_count();
        let mut count = 0u64;
        let mut any_mutated = false;
        for slot in start_slot..slot_count {
            let matches = if !eval_first && slot == start_slot {
                true
            } else {
                let hot = self.hot_page.as_ref().expect("ensure_hot guarantees Some");
                match hot.page.get(slot) {
                    Some(bytes) => pred(bytes),
                    None => false,
                }
            };
            if matches {
                let rid = RowId {
                    page_id,
                    slot_index: slot,
                };
                // v0.11 overflow safety: never byte-patch a v2 row here —
                // `try_mutate` closures assume v1 layout and would corrupt a
                // spilled row (and Path-1 fixed patches write unconditionally).
                // Route it to the fallback list so the caller re-applies the
                // mutation through the reassembling update path.
                if self
                    .hot_page
                    .as_ref()
                    .expect("ensure_hot guarantees Some")
                    .page
                    .get(slot)
                    .map(row_is_v2)
                    .unwrap_or(false)
                {
                    fallback.push(rid);
                    continue;
                }
                self.remember_page_before_statement_write(page_id)?;
                let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
                if let Some(bytes) = hot.page.slot_bytes_mut(slot) {
                    let old_len = bytes.len() as u16;
                    if let Some(new_len) = try_mutate(bytes) {
                        if new_len < old_len {
                            hot.page.shrink_slot(slot, new_len);
                        }
                        // Re-read the (possibly shrunk) bytes for the hook.
                        if let Some(final_bytes) = hot.page.get(slot) {
                            hook(rid, final_bytes);
                        }
                        any_mutated = true;
                        count += 1;
                    } else {
                        fallback.push(rid);
                    }
                }
            }
        }
        if any_mutated {
            let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
            hot.dirty = true;
        }
        Ok(count)
    }

    /// Where an update of `rid` to `row_len` bytes would land, without touching
    /// the row. [`Self::update`] resolves the same question through the same
    /// [`Page::update_fit`] call, so the two cannot disagree.
    ///
    /// The WAL path needs the answer *before* it appends a record: a relocating
    /// update is not idempotent (its redo is delete + insert, and the insert
    /// self-assigns a slot), so it has to be logged as the two physical steps
    /// the heap is about to take rather than as one Update record. See
    /// `Catalog::update_logged`.
    ///
    /// Loads the page into the hot slot, which is where [`Self::update`] wants
    /// it anyway: the probe costs no extra I/O on the update path.
    pub fn update_fit(&mut self, rid: RowId, row_len: usize) -> io::Result<UpdateFit> {
        self.ensure_hot(rid.page_id)?;
        let hot = self.hot_page.as_ref().expect("ensure_hot guarantees Some");
        Ok(hot.page.update_fit(rid.slot_index, row_len))
    }

    /// Update a row. Returns new RowId (may change if row moves).
    ///
    /// Mission C Phase 1: in-place updates land on the hot page directly.
    /// `update_by_filter` and `update_by_pk` both route here.
    pub fn update(&mut self, rid: RowId, row_data: &[u8]) -> io::Result<RowId> {
        // Reject oversized rows BEFORE the delete+insert fallback below can
        // delete the old row — otherwise a failed oversized update would
        // destroy the existing data.
        Self::check_row_size(row_data)?;
        self.ensure_hot(rid.page_id)?;
        self.remember_page_before_statement_write(rid.page_id)?;
        {
            let hot = self.hot_page.as_mut().expect("ensure_hot guarantees Some");
            let old_len = hot.page.get(rid.slot_index).map_or(0, |row| row.len());
            if hot.page.update(rid.slot_index, row_data) {
                hot.dirty = true;
                // Whether the new row overwrote the old bytes or was
                // appended at the end of the page, the reclaimable total
                // moves by the difference between the two lengths.
                let delta = old_len as i32 - row_data.len() as i32;
                self.adjust_free_bytes(rid.page_id, delta);
                return Ok(rid);
            }
        }
        // Doesn't fit in place — delete old, insert new. Both helpers also
        // go through the hot page, so the follow-up insert typically
        // lands on the same page and avoids another read.
        self.delete(rid)?;
        self.insert(row_data)
    }

    /// Scan all live rows across all pages.
    ///
    /// Mission C Phase 1: observes the pinned hot page so callers see
    /// unflushed writes. The iterator materialises the result list up front
    /// (same as before — the returned type was already an owned flat_map),
    /// so copying the hot page bytes into the result costs nothing extra.
    ///
    /// Fail-closed (scan-corruption fix): every clean page read off the disk
    /// is checked with [`Page::verify_bytes`] (the gate inside
    /// [`Page::from_bytes_verified`], which `ensure_hot` applies to point
    /// reads) and walked with [`iter_page_slots`], without copying the page.
    /// A page that cannot be read or fails verification surfaces as an `Err`
    /// item; it used to be silently mapped to zero rows, which turned
    /// mid-life corruption or an EIO into a plausible-but-partial result for
    /// index rebuilds, vacuum snapshots, and full-table queries. See
    /// `tests/scan_corruption.rs`.
    /// Whether the heap holds at least one live row. Fail-closed: an
    /// unreadable or unverifiable first page is an error, not "empty" —
    /// callers gate DDL decisions on this answer.
    pub fn has_rows(&self) -> io::Result<bool> {
        match self.scan().next() {
            Some(Err(e)) => Err(e),
            Some(Ok(_)) => Ok(true),
            None => Ok(false),
        }
    }

    pub fn scan(&self) -> impl Iterator<Item = io::Result<(RowId, Vec<u8>)>> + '_ {
        let written_pages = self.written_pages;
        let hot_view = self
            .hot_page
            .as_ref()
            .map(|hot| (hot.page_id, *hot.page.as_bytes()));
        (0..self.disk.num_pages()).flat_map(move |page_id| {
            // Mission C Phase 9: parked dirty pages override disk.
            if let Some(page) = self.dirty_buffer.get(&page_id) {
                let entries: Vec<io::Result<(RowId, Vec<u8>)>> = page
                    .iter()
                    .map(|(slot, data)| {
                        Ok((
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data.to_vec(),
                        ))
                    })
                    .collect();
                return entries.into_iter();
            }
            let entries: Vec<io::Result<(RowId, Vec<u8>)>> = match &hot_view {
                Some((hid, hbytes)) if *hid == page_id => iter_page_slots(hbytes.as_slice())
                    .map(|(slot, data)| {
                        Ok((
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data.to_vec(),
                        ))
                    })
                    .collect(),
                _ => match self.disk.read_page(page_id) {
                    Ok(buf) => match Page::verify_bytes(&buf)
                        .and_then(|()| check_written(&buf, page_id, written_pages))
                        .map_err(io::Error::from)
                    {
                        Ok(()) => iter_page_slots(&buf)
                            .map(|(slot, data)| {
                                Ok((
                                    RowId {
                                        page_id,
                                        slot_index: slot,
                                    },
                                    data.to_vec(),
                                ))
                            })
                            .collect(),
                        Err(e) => vec![Err(e)],
                    },
                    Err(e) => vec![Err(e)],
                },
            };
            entries.into_iter()
        })
    }

    /// Zero-copy scan with early termination. The callback returns
    /// `ControlFlow::Break(())` to stop iteration immediately.
    ///
    /// Mission D2: this is the load-bearing fix for `Project(Limit(...))`
    /// fast paths. Without it, `limit 100` on a 100K-row table still walked
    /// all 100K slots — the existing `done` flag in executor only short-
    /// circuited the *body* of the closure, not the iteration itself, so
    /// the inner loop kept paying decode_column / pred / call-frame cost
    /// for the trailing 99,900 rows.
    ///
    /// Mission D6: prefer the persistent mmap set by `enable_mmap()` instead
    /// of doing mmap+munmap on every call. The bench's per-query mmap pair
    /// was a syscall pair we paid on every read query.
    ///
    /// Fail-closed (scan-corruption fix): the per-page-read fallback
    /// propagates read errors, checks each page with [`Page::verify_bytes`]
    /// (the gate inside [`Page::from_bytes_verified`], which `ensure_hot`
    /// applies to point reads), and walks it with [`iter_page_slots`]
    /// without copying the page, instead of silently skipping a page it
    /// cannot read (see `tests/scan_corruption.rs`). The mmap paths carry a
    /// different, deliberate contract: every page was verified by
    /// `HeapFile::open`, an I/O error on a mapped page raises SIGBUS (loud,
    /// never a partial result), and re-verifying CRCs per scan would forfeit
    /// the zero-copy design, so mapped bytes are served as-is and post-open
    /// bit rot in a mapped page is bounded by the slot-arithmetic clamps.
    #[inline]
    pub fn try_for_each_row<F>(&self, mut f: F) -> io::Result<()>
    where
        F: FnMut(RowId, &[u8]) -> std::ops::ControlFlow<()>,
    {
        use std::ops::ControlFlow;

        let num_pages = self.disk.num_pages();
        if num_pages == 0 {
            return Ok(());
        }

        // Mission C Phase 1: if a hot page is pinned in memory, the scan
        // must observe its dirty contents — the mmap and the file both
        // still hold the stale version. We substitute the in-memory page
        // when the loop reaches its page_id.
        let hot_view: Option<(u32, &[u8; PAGE_SIZE])> = self
            .hot_page
            .as_ref()
            .map(|hot| (hot.page_id, hot.page.as_bytes()));

        // Fast path: persistent mmap activated by `enable_mmap()`. Zero
        // syscalls per query — we just slice the existing mapping.
        if let Some((ptr, len)) = self.mmap_ptr {
            // SAFETY: `ptr` is a valid read-only mmap pointer of `len`
            // bytes, established by `enable_mmap`. All dirty pages were
            // flushed before the mmap was created, and mutations
            // invalidate it via `disable_mmap`. The slice lifetime is
            // bounded by this method call.
            let mapped = unsafe { std::slice::from_raw_parts(ptr, len) };
            let pages_in_map = len / PAGE_SIZE;
            let limit = num_pages.min(pages_in_map as u32);
            'outer: for page_id in 0..limit {
                // Mission C Phase 9: dirty buffer > hot page > mmap.
                if let Some(page) = self.dirty_buffer.get(&page_id) {
                    for (slot, data) in iter_page_slots(page.as_bytes()) {
                        if let ControlFlow::Break(()) = f(
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data,
                        ) {
                            break 'outer;
                        }
                    }
                    continue;
                }
                let page_bytes: &[u8] = match hot_view {
                    Some((hid, hbytes)) if hid == page_id => hbytes.as_slice(),
                    _ => {
                        let offset = page_id as usize * PAGE_SIZE;
                        &mapped[offset..offset + PAGE_SIZE]
                    }
                };
                for (slot, data) in iter_page_slots(page_bytes) {
                    if let ControlFlow::Break(()) = f(
                        RowId {
                            page_id,
                            slot_index: slot,
                        },
                        data,
                    ) {
                        break 'outer;
                    }
                }
            }
            // The mmap may not have grown to cover pages allocated after
            // enable_mmap. If the hot page lives beyond that window, visit
            // it explicitly so inserts into fresh pages stay observable.
            if let Some((hid, hbytes)) = hot_view {
                if hid >= limit && hid < num_pages && !self.dirty_buffer.contains_key(&hid) {
                    for (slot, data) in iter_page_slots(hbytes) {
                        if let ControlFlow::Break(()) = f(
                            RowId {
                                page_id: hid,
                                slot_index: slot,
                            },
                            data,
                        ) {
                            return Ok(());
                        }
                    }
                }
            }
            // Visit any dirty-buffered pages that sit beyond the mmap
            // window (pages allocated after enable_mmap that we then
            // evicted from the hot slot).
            for page_id in limit..num_pages {
                if let Some(page) = self.dirty_buffer.get(&page_id) {
                    for (slot, data) in iter_page_slots(page.as_bytes()) {
                        if let ControlFlow::Break(()) = f(
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data,
                        ) {
                            return Ok(());
                        }
                    }
                }
            }
            return Ok(());
        }

        // No persistent mmap — try a per-call mmap as a one-shot best effort.
        use std::os::unix::io::AsRawFd;
        let fd = self.disk.file_ref().as_raw_fd();
        let file_len = (num_pages as usize) * PAGE_SIZE;
        // SAFETY: `fd` is a valid file descriptor from `self.disk`.
        // `file_len` matches the file's actual size (`num_pages *
        // PAGE_SIZE`). The mapping is read-only and private.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                file_len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };

        if ptr != libc::MAP_FAILED {
            // SAFETY: mmap succeeded — `ptr` is valid for `file_len`
            // bytes. The mapping is read-only (`PROT_READ`) and private.
            let mapped = unsafe { std::slice::from_raw_parts(ptr as *const u8, file_len) };
            'outer: for page_id in 0..num_pages {
                // Mission C Phase 9: dirty buffer has priority.
                if let Some(page) = self.dirty_buffer.get(&page_id) {
                    for (slot, data) in iter_page_slots(page.as_bytes()) {
                        if let ControlFlow::Break(()) = f(
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data,
                        ) {
                            break 'outer;
                        }
                    }
                    continue;
                }
                let page_bytes: &[u8] = match hot_view {
                    Some((hid, hbytes)) if hid == page_id => hbytes.as_slice(),
                    _ => {
                        let offset = page_id as usize * PAGE_SIZE;
                        &mapped[offset..offset + PAGE_SIZE]
                    }
                };
                for (slot, data) in iter_page_slots(page_bytes) {
                    if let ControlFlow::Break(()) = f(
                        RowId {
                            page_id,
                            slot_index: slot,
                        },
                        data,
                    ) {
                        break 'outer;
                    }
                }
            }
            // SAFETY: `ptr` and `file_len` came from the successful
            // `libc::mmap` call above. We unmap exactly once.
            unsafe {
                libc::munmap(ptr, file_len);
            }
        } else {
            // Fallback: per-page read.
            'outer: for page_id in 0..num_pages {
                if let Some(page) = self.dirty_buffer.get(&page_id) {
                    for (slot, data) in iter_page_slots(page.as_bytes()) {
                        if let ControlFlow::Break(()) = f(
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data,
                        ) {
                            break 'outer;
                        }
                    }
                    continue;
                }
                if let Some((hid, hbytes)) = hot_view {
                    if hid == page_id {
                        for (slot, data) in iter_page_slots(hbytes) {
                            if let ControlFlow::Break(()) = f(
                                RowId {
                                    page_id,
                                    slot_index: slot,
                                },
                                data,
                            ) {
                                break 'outer;
                            }
                        }
                        continue;
                    }
                }
                // Fail closed, matching `ensure_hot`: a page that cannot be
                // read or fails verification is an error, never a skip.
                let buf = self.disk.read_page(page_id)?;
                Page::verify_bytes(&buf).map_err(io::Error::from)?;
                check_written(&buf, page_id, self.written_pages)?;
                for (slot, data) in iter_page_slots(&buf) {
                    if let ControlFlow::Break(()) = f(
                        RowId {
                            page_id,
                            slot_index: slot,
                        },
                        data,
                    ) {
                        break 'outer;
                    }
                }
            }
        }
        Ok(())
    }

    /// Zero-copy scan: calls `f` for every live row without allocating a
    /// `Vec<u8>` per row. Uses the persistent mmap activated by
    /// `enable_mmap()` when available, otherwise falls back to a per-call
    /// mmap or page-by-page read. The page-by-page fallback checks each
    /// page with [`Page::verify_bytes`] and walks it with
    /// [`iter_page_slots`], without copying the page. A read or
    /// verification error is returned, never skipped.
    ///
    /// Mission D6: same persistent-mmap fix as `try_for_each_row`.
    ///
    /// Mission C Phase 1: same hot-page substitution as `try_for_each_row`.
    /// Scans of tables with unflushed writes see the latest bytes via the
    /// in-memory page rather than the stale disk page.
    #[inline]
    pub fn for_each_row<F>(&self, mut f: F) -> io::Result<()>
    where
        F: FnMut(RowId, &[u8]),
    {
        let num_pages = self.disk.num_pages();
        if num_pages == 0 {
            return Ok(());
        }

        let hot_view: Option<(u32, &[u8; PAGE_SIZE])> = self
            .hot_page
            .as_ref()
            .map(|hot| (hot.page_id, hot.page.as_bytes()));

        // Fast path: persistent mmap.
        if let Some((ptr, len)) = self.mmap_ptr {
            // SAFETY: `ptr` is a valid read-only mmap pointer of `len`
            // bytes, established by `enable_mmap`. See the SAFETY note
            // in `try_for_each_row` for the full argument.
            let mapped = unsafe { std::slice::from_raw_parts(ptr, len) };
            let pages_in_map = len / PAGE_SIZE;
            let limit = num_pages.min(pages_in_map as u32);
            for page_id in 0..limit {
                if let Some(page) = self.dirty_buffer.get(&page_id) {
                    for (slot, data) in iter_page_slots(page.as_bytes()) {
                        f(
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data,
                        );
                    }
                    continue;
                }
                let page_bytes: &[u8] = match hot_view {
                    Some((hid, hbytes)) if hid == page_id => hbytes.as_slice(),
                    _ => {
                        let offset = page_id as usize * PAGE_SIZE;
                        &mapped[offset..offset + PAGE_SIZE]
                    }
                };
                for (slot, data) in iter_page_slots(page_bytes) {
                    f(
                        RowId {
                            page_id,
                            slot_index: slot,
                        },
                        data,
                    );
                }
            }
            // Hot page allocated after enable_mmap — visit it explicitly.
            if let Some((hid, hbytes)) = hot_view {
                if hid >= limit && hid < num_pages && !self.dirty_buffer.contains_key(&hid) {
                    for (slot, data) in iter_page_slots(hbytes) {
                        f(
                            RowId {
                                page_id: hid,
                                slot_index: slot,
                            },
                            data,
                        );
                    }
                }
            }
            for page_id in limit..num_pages {
                if let Some(page) = self.dirty_buffer.get(&page_id) {
                    for (slot, data) in iter_page_slots(page.as_bytes()) {
                        f(
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data,
                        );
                    }
                }
            }
            return Ok(());
        }

        // No persistent mmap — try a per-call mmap as a one-shot best effort.
        use std::os::unix::io::AsRawFd;
        let fd = self.disk.file_ref().as_raw_fd();
        let file_len = (num_pages as usize) * PAGE_SIZE;
        // SAFETY: `fd` is a valid file descriptor. `file_len` matches
        // the actual file size. Mapping is read-only and private.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                file_len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };

        if ptr != libc::MAP_FAILED {
            // SAFETY: mmap succeeded — `ptr` is valid for `file_len` bytes.
            let mapped = unsafe { std::slice::from_raw_parts(ptr as *const u8, file_len) };
            for page_id in 0..num_pages {
                if let Some(page) = self.dirty_buffer.get(&page_id) {
                    for (slot, data) in iter_page_slots(page.as_bytes()) {
                        f(
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data,
                        );
                    }
                    continue;
                }
                let page_bytes: &[u8] = match hot_view {
                    Some((hid, hbytes)) if hid == page_id => hbytes.as_slice(),
                    _ => {
                        let offset = page_id as usize * PAGE_SIZE;
                        &mapped[offset..offset + PAGE_SIZE]
                    }
                };
                for (slot, data) in iter_page_slots(page_bytes) {
                    f(
                        RowId {
                            page_id,
                            slot_index: slot,
                        },
                        data,
                    );
                }
            }
            // SAFETY: `ptr` and `file_len` from the successful mmap above.
            unsafe {
                libc::munmap(ptr, file_len);
            }
        } else {
            // Fallback: per-page read
            for page_id in 0..num_pages {
                if let Some(page) = self.dirty_buffer.get(&page_id) {
                    for (slot, data) in iter_page_slots(page.as_bytes()) {
                        f(
                            RowId {
                                page_id,
                                slot_index: slot,
                            },
                            data,
                        );
                    }
                    continue;
                }
                if let Some((hid, hbytes)) = hot_view {
                    if hid == page_id {
                        for (slot, data) in iter_page_slots(hbytes) {
                            f(
                                RowId {
                                    page_id,
                                    slot_index: slot,
                                },
                                data,
                            );
                        }
                        continue;
                    }
                }
                // Fail closed, matching `ensure_hot`: a page that cannot
                // be read or fails verification is an error, never a skip.
                let buf = self.disk.read_page(page_id)?;
                Page::verify_bytes(&buf).map_err(io::Error::from)?;
                check_written(&buf, page_id, self.written_pages)?;
                for (slot, data) in iter_page_slots(&buf) {
                    f(
                        RowId {
                            page_id,
                            slot_index: slot,
                        },
                        data,
                    );
                }
            }
        }
        Ok(())
    }

    /// Return the maximum LSN across all pages in this heap file.
    /// Scans every page header (hot page, dirty buffer, and disk) to
    /// find the highest LSN. Used by WAL replay to determine which
    /// records have already been applied.
    pub fn max_page_lsn(&self) -> u64 {
        use crate::page::page_lsn;
        let mut max_lsn = 0u64;

        // Check hot page.
        if let Some(hot) = &self.hot_page {
            max_lsn = max_lsn.max(hot.page.lsn());
        }

        // Check dirty buffer.
        for page in self.dirty_buffer.values() {
            max_lsn = max_lsn.max(page.lsn());
        }

        // Check disk pages.
        for page_id in 0..self.disk.num_pages() {
            // Skip pages we already have in memory.
            if self.hot_page.as_ref().is_some_and(|h| h.page_id == page_id) {
                continue;
            }
            if self.dirty_buffer.contains_key(&page_id) {
                continue;
            }
            if let Ok(buf) = self.disk.read_page(page_id) {
                max_lsn = max_lsn.max(page_lsn(&buf));
            }
        }

        max_lsn
    }

    /// Read the LSN currently stamped on a single page, consulting the
    /// in-memory hot page and dirty buffer before falling back to the
    /// on-disk copy (mirrors [`Self::max_page_lsn`]'s precedence). Returns
    /// 0 for a page id past the end of the file or any page that has never
    /// been stamped. This is the per-page granularity WAL replay needs:
    /// a record is already durable iff its target page's LSN is >= the
    /// record's LSN. The table-wide max is too coarse — a low-LSN record on
    /// an unflushed page would be wrongly skipped because some *other*
    /// flushed page carries a higher LSN.
    pub fn page_lsn(&self, page_id: u32) -> u64 {
        use crate::page::page_lsn;
        if let Some(hot) = &self.hot_page {
            if hot.page_id == page_id {
                return hot.page.lsn();
            }
        }
        if let Some(page) = self.dirty_buffer.get(&page_id) {
            return page.lsn();
        }
        if page_id < self.disk.num_pages() {
            if let Ok(buf) = self.disk.read_page(page_id) {
                return page_lsn(&buf);
            }
        }
        0
    }

    /// Stamp every page (hot, dirty, on-disk) with at least `barrier_lsn`.
    /// Pages already at a higher LSN are left untouched (the inner
    /// [`Self::set_page_lsn`] enforces monotonicity).
    ///
    /// Used by schema-change paths: after `rewrite_rows_for_schema_change`
    /// writes every row in the new layout into a new heap, that heap's pages
    /// must advertise an LSN >= the DDL record's LSN so WAL replay knows the
    /// pre-DDL Insert/Update/Delete records have already been folded into
    /// the new on-disk layout and must be skipped (otherwise replay would
    /// re-inject rows in the OLD layout next to the rewritten rows and
    /// corrupt the heap). The rewrite stamps the new heap before it replaces
    /// the old one; an ALTER that rewrites no row stamps the table's heap in
    /// place.
    ///
    /// The stamped set is every page `0..num_pages`, superblock and overflow
    /// pages included, and [`Self::all_pages_at_min_lsn`] checks exactly that
    /// set. Each page is stamped where its authoritative copy lives (see
    /// [`Self::stamp_page_min_lsn_in_place`]) and never becomes the hot page.
    /// This used to go through [`Self::set_page_lsn`], which loads each page
    /// into the hot slot. On a heap that is only its superblock, page 0 was
    /// left hot, and the next insert took the hot page and wrote its row over
    /// the superblock: every later open failed with "bad heap superblock
    /// magic" (ENG-9347).
    pub fn stamp_all_pages_min_lsn(&mut self, barrier_lsn: u64) -> io::Result<()> {
        if barrier_lsn == 0 {
            return Ok(());
        }
        let n = self.disk.num_pages();
        for page_id in 0..n {
            self.stamp_page_min_lsn_in_place(page_id, barrier_lsn)?;
        }
        Ok(())
    }

    /// Raise one page's LSN to at least `lsn` without changing which page is
    /// hot. A page held in memory (the hot page or the dirty buffer) is
    /// stamped there and marked dirty, so its LSN reaches disk in the same
    /// write as its contents. A page that lives only on disk has no pending
    /// change, so it is read, stamped, and written straight back, the way
    /// [`Self::write_overflow_page`] and [`Self::ensure_heap_v3`] write
    /// non-data pages. Either way an on-disk page that carries the new LSN
    /// also carries every change made to it before the stamp, which is what
    /// [`Self::all_pages_at_min_lsn`] relies on.
    fn stamp_page_min_lsn_in_place(&mut self, page_id: u32, lsn: u64) -> io::Result<()> {
        if let Some(hot) = self.hot_page.as_ref().filter(|hot| hot.page_id == page_id) {
            if hot.page.lsn() >= lsn {
                return Ok(());
            }
            self.remember_page_before_statement_write(page_id)?;
            let hot = self.hot_page.as_mut().expect("hot page checked above");
            hot.page.set_lsn(lsn);
            hot.dirty = true;
            return Ok(());
        }
        if let Some(page) = self.dirty_buffer.get(&page_id) {
            if page.lsn() >= lsn {
                return Ok(());
            }
            self.remember_page_before_statement_write(page_id)?;
            self.dirty_buffer
                .get_mut(&page_id)
                .expect("dirty page checked above")
                .set_lsn(lsn);
            return Ok(());
        }
        let buf = self.disk.read_page(page_id)?;
        if crate::page::page_lsn(&buf) >= lsn {
            return Ok(());
        }
        let mut page = Page::from_bytes_verified(&buf).map_err(io::Error::from)?;
        check_written(&buf, page_id, self.written_pages)?;
        self.remember_page_before_statement_write(page_id)?;
        page.set_lsn(lsn);
        page.stamp_checksum();
        write_page_flushing(&mut self.disk, page_id, page.as_bytes())
    }

    /// True when the hot page may take a new row: it is a slotted data page.
    /// The hot slot can also hold the superblock or an overflow-chain page
    /// (anything [`Self::ensure_hot`] was asked to load, a bogus `RowId`
    /// from a caller included), and writing a row into either destroys it.
    #[inline]
    fn hot_page_takes_rows(&self) -> bool {
        self.hot_page
            .as_ref()
            .is_some_and(|hot| hot.page.page_type() == Some(PageType::Data))
    }

    /// The inverse of [`Self::stamp_all_pages_min_lsn`]: does every page
    /// already carry an LSN >= `barrier_lsn`? True means that barrier's stamp
    /// already ran and reached disk, so whatever heap rewrite it guards is
    /// already folded into these pages. Walks the same page range and reads the
    /// same header field the stamp writes, so the two cannot drift.
    pub fn all_pages_at_min_lsn(&self, barrier_lsn: u64) -> bool {
        if barrier_lsn == 0 {
            return false;
        }
        (0..self.disk.num_pages()).all(|page_id| self.page_lsn(page_id) >= barrier_lsn)
    }

    /// Raise the LSN of pages a statement has just written to at least `lsn`.
    /// Equivalent to [`Self::set_page_lsn`] on each page, but a page still in
    /// memory is stamped where it sits: the bulk paths that call this touch
    /// many pages, and `set_page_lsn` would swap each one through the hot
    /// slot.
    ///
    /// Every writer has to stamp. A page that reaches disk holding a change
    /// newer than its LSN makes replay redo older records onto newer rows,
    /// and that intermediate state may not fit the page (ENG-9339).
    pub(crate) fn stamp_written_pages(&mut self, pages: &[u32], lsn: u64) -> io::Result<()> {
        if lsn == 0 {
            return Ok(());
        }
        for &page_id in pages {
            if let Some(hot) = self.hot_page.as_mut() {
                if hot.page_id == page_id {
                    if hot.page.lsn() < lsn {
                        hot.page.set_lsn(lsn);
                        hot.dirty = true;
                    }
                    continue;
                }
            }
            if let Some(page) = self.dirty_buffer.get_mut(&page_id) {
                if page.lsn() < lsn {
                    page.set_lsn(lsn);
                }
                continue;
            }
            self.set_page_lsn(page_id, lsn)?;
        }
        Ok(())
    }

    /// Set the LSN on a specific page. Loads the page into the hot
    /// slot if needed, stamps the LSN, and marks it dirty.
    pub fn set_page_lsn(&mut self, page_id: u32, lsn: u64) -> io::Result<()> {
        self.ensure_hot(page_id)?;
        self.remember_page_before_statement_write(page_id)?;
        if let Some(hot) = self.hot_page.as_mut() {
            if hot.page.lsn() < lsn {
                hot.page.set_lsn(lsn);
                hot.dirty = true;
            }
        }
        Ok(())
    }

    /// Scan every page on disk and verify its CRC32 checksum, returning the
    /// first `PageCorrupt` error encountered (or `Ok(())` if all pages are
    /// intact / legacy-unstamped).
    ///
    /// # Why this exists (the honest checksum contract)
    ///
    /// PowDB's hot read paths — `ensure_hot`'s mmap branch and the zero-copy
    /// `try_for_each_row*` scan path — deliberately read page bytes through
    /// the mmap **without** per-read CRC verification. Verifying every page on
    /// every scan would re-hash 4KB per page on the critical path and erase
    /// the scan and aggregate wins that are PowDB's headline numbers. So the
    /// checksum guarantee is scoped, not universal:
    ///
    /// * The **write path** stamps a CRC on every flushed page
    ///   ([`Page::stamp_checksum`]).
    /// * **Cold reads** (the `disk.read_page` fallback in `Self::ensure_hot`)
    ///   verify via [`Page::from_bytes_verified`].
    /// * The **hot mmap read path** trades per-read verification for speed.
    ///   On-disk bit-rot in a page that is only ever read through the mmap
    ///   fast path is NOT caught implicitly.
    ///
    /// `verify_integrity()` closes that gap explicitly: call it at startup or
    /// on demand (e.g. a `CHECK TABLE`-style operation, or a periodic scrub)
    /// to detect silent corruption across the entire file regardless of which
    /// read path serves a page. It reads each page directly off disk via
    /// [`Page::from_bytes_verified`], so it is correct whether or not an mmap
    /// is active — it does not consult the mmap snapshot, the hot page, or the
    /// dirty buffer (those in-memory copies are trusted; corruption we care
    /// about here is on-disk bit-rot).
    pub fn verify_integrity(&self) -> crate::error::Result<()> {
        let num_pages = self.disk.num_pages();
        if num_pages < self.written_pages {
            return Err(StorageError::CorruptData(format!(
                "heap file has {num_pages} pages, but {} were recorded as written: the file was truncated",
                self.written_pages
            )));
        }
        for page_id in 0..num_pages {
            let buf = self.disk.read_page(page_id)?;
            // A lost write below the written-page count reads back as zeros,
            // which the layout check below would report only as an invalid
            // page type. Name it for what it is first.
            check_written(&buf, page_id, self.written_pages)?;
            // Returns PageCorrupt on a CRC mismatch for stamped pages;
            // legacy unstamped pages (flag clear) pass without verification.
            verify_page_layout_bytes(&buf)?;
            if buf[4] == PageType::Data as u8 {
                for (_, row) in iter_page_slots(&buf) {
                    validate_row_format(row)?;
                }
            }
        }
        Ok(())
    }

    /// Mission C Phase 1: flush the hot page (if dirty) before syncing the
    /// underlying file. A bare `disk.flush()` would otherwise miss the
    /// in-memory dirty buffer.
    ///
    /// Once the file is synced, every page it holds has reached disk with a
    /// page type: allocation writes a blank page (see
    /// [`Self::allocate_blank_page`]) and every later write is a whole page.
    /// So this then records the page count in the superblock and syncs again.
    /// See [`Self::written_pages`].
    pub fn flush(&mut self) -> io::Result<()> {
        self.flush_hot_page()?;
        self.disk.flush()?;
        self.record_written_pages()
    }

    /// How many pages the superblock records as written (ENG-9355): every
    /// page below this count reached disk with a page type and was fsynced,
    /// so it can never legitimately read back as zeros. 0 when no count was
    /// recorded. See the field of the same name.
    pub fn written_pages(&self) -> u32 {
        self.written_pages
    }

    /// Record the current page count as written, in the superblock, after a
    /// sync made every page durable. Called only from [`Self::flush`], right
    /// after its fsync.
    ///
    /// Two writes, in this order, make it crash-safe: the pages were synced
    /// first, then the count is written and synced on its own. A crash
    /// between the two leaves the old, smaller count, which is always safe
    /// to trust. Writing the count before the first sync would not be: the
    /// disk may persist it ahead of the pages it describes, and a crash would
    /// then present a legitimately unwritten page as a lost one.
    ///
    /// Skipped, leaving the old count in place, when it cannot be recorded
    /// safely:
    /// - nothing grew since the last count (the common case: no extra write),
    /// - a read-only handle, or a legacy heap with no superblock,
    /// - a statement is open: its rollback truncates the file back to where
    ///   the statement began, which must never cut below the count,
    /// - page 0 has an in-memory copy, which a later flush would write back
    ///   over this one.
    fn record_written_pages(&mut self) -> io::Result<()> {
        let pages = self.disk.num_pages();
        if pages <= self.written_pages
            || self.disk.is_read_only()
            || self.first_data_page == 0
            || self.statement_snapshot.is_some()
            || self.hot_page.as_ref().is_some_and(|hot| hot.page_id == 0)
            || self.dirty_buffer.contains_key(&0)
        {
            return Ok(());
        }
        let mut buf = self.disk.read_page(0)?;
        Page::verify_bytes(&buf).map_err(io::Error::from)?;
        if buf[4] != PageType::Meta as u8
            || &buf[HEAP_SUPERBLOCK_OFFSET..HEAP_SUPERBLOCK_OFFSET + HEAP_MAGIC.len()] != HEAP_MAGIC
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad heap superblock magic",
            ));
        }
        buf[HEAP_SUPERBLOCK_WRITTEN_PAGES_OFFSET..HEAP_SUPERBLOCK_WRITTEN_PAGES_OFFSET + 4]
            .copy_from_slice(&pages.to_le_bytes());
        let mut page = Page::from_bytes(&buf)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "corrupt heap superblock"))?;
        page.stamp_checksum();
        self.disk.write_page(0, page.as_bytes())?;
        self.disk.flush()?;
        self.written_pages = pages;
        Ok(())
    }

    /// Discard all in-memory dirty state (hot page + dirty buffer) WITHOUT
    /// writing anything to disk. Used by ROLLBACK to throw away uncommitted
    /// mutations so the subsequent `Drop` doesn't accidentally persist them.
    ///
    /// After this call the HeapFile is in a "cold" state: all reads will go
    /// through disk or mmap, and the next mutation will start fresh.
    pub fn discard_dirty(&mut self) {
        // Drop the hot page without parking it into the dirty buffer.
        self.hot_page = None;
        // Clear every buffered dirty page — they contain uncommitted writes.
        self.dirty_budget.release(self.dirty_buffer.len());
        self.dirty_buffer.clear();
        // Tear down the mmap so stale mappings don't confuse the next reader.
        self.disable_mmap();
    }
}

impl Drop for HeapFile {
    fn drop(&mut self) {
        // Mission C Phase 1 / Phase 9: persist the hot page AND every
        // parked dirty page before the file handle goes away. Without
        // this, the final write-back of a bench's last batch (and of
        // any deferred-flush mutations) would be lost on close.
        let _ = self.flush_all_dirty();
        self.disable_mmap();
    }
}

// SAFETY: The mmap pointer is read-only and the file is not modified
// while the map is active. The HeapFile is not Send/Sync anyway (it
// contains DiskManager with File), so this is fine for single-threaded use.
unsafe impl Send for HeapFile {}
// SAFETY: Blocker B1 fix. `HeapFile` lives behind `Arc<RwLock<Engine>>`,
// so the standard `&self`/`&mut self` discipline applies: many readers
// or one writer, never both. The interesting question is whether the
// `&self` read path is itself thread-safe across multiple reader threads.
//
// The disk fallback (`DiskManager::read_page` / `write_page`) now uses
// `FileExt::read_exact_at` / `write_all_at`, which map to pread(2) /
// pwrite(2). POSIX guarantees these are atomic with respect to the kernel
// file offset, so concurrent `&self` callers sharing a single `&File`
// cannot race on a seek cursor the way a `seek + read_exact` pair would.
// Byte-level corruption under concurrent reads — the old bug — is gone.
//
// The `mmap_ptr` field is a `*const u8` into a read-only mmap. Read-only
// `&[u8]` views derived via `std::slice::from_raw_parts` are fine to
// alias across threads: no `&mut` can coexist with the readers because
// the RwLock write guard excludes them. Writers still take the write
// guard for higher-level consistency (catalog/header mutation); this
// SAFETY note is strictly about the read path not corrupting bytes.
//
// WS4-mmap: the mmap/write torn-read window is closed by THREE
// independent mechanisms working together. A torn read would require all
// three to fail simultaneously:
//
//   1. RwLock exclusion (caller contract). Reads take `&self` (a read
//      guard); writes take `&mut self` (the exclusive write guard). A
//      reader can therefore never hold a raw mmap-derived `&[u8]` slice
//      while a writer is mid-`insert`/`munmap`. Every reader API
//      (`get`, `scan`, `try_for_each_row`, `for_each_row`) confines its
//      mmap-derived borrow to the body of the call — no slice escapes the
//      guard (`get`/`scan` copy out owned `Vec<u8>`; the `*_each_row`
//      variants pass `&[u8]` into a closure that runs synchronously).
//   2. Read ordering: hot page + dirty buffer BEFORE mmap. In-place
//      mutations (`update`, `with_row_bytes_mut`, `patch_row_shrink`)
//      land on the in-memory hot page, never through the read-only mmap.
//      Because `get`/`scan` consult the dirty hot page and dirty buffer
//      first, a reader observing a page under mutation reads the live
//      in-memory bytes, not the mmap's stale snapshot — so there is no
//      half-written page to tear on.
//   3. Munmap only on growth (WS1). `disable_mmap` (the only `munmap`)
//      fires solely on the new-page allocation path, which holds the
//      write guard. It never runs concurrently with a reader.
//
// The `heap_mmap_race` integration test exercises (1)+(2)+(3) under
// concurrent reader/writer threads sharing an `Arc<RwLock<HeapFile>>`,
// asserting every scanned row decodes to its expected invariant.
unsafe impl Sync for HeapFile {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row::{decode_row, encode_row};
    use crate::types::*;

    fn user_schema() -> Schema {
        Schema {
            table_name: "users".into(),
            columns: vec![
                ColumnDef {
                    name: "name".into(),
                    type_id: TypeId::Str,
                    required: true,
                    position: 0,
                },
                ColumnDef {
                    name: "age".into(),
                    type_id: TypeId::Int,
                    required: false,
                    position: 1,
                },
            ],
        }
    }

    fn temp_heap(name: &str) -> (HeapFile, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("powdb_heap_{name}_{}", std::process::id()));
        let heap = HeapFile::create(&path).unwrap();
        (heap, path)
    }

    fn hot_page_id(heap: &HeapFile) -> Option<u32> {
        heap.hot_page.as_ref().map(|hot| hot.page_id)
    }

    /// A real encoded row: reopen validates every slot's row format.
    fn user_row(name: &str, age: i64) -> Vec<u8> {
        encode_row(&user_schema(), &[Value::Str(name.into()), Value::Int(age)])
    }

    /// ENG-9347: an ALTER on a never-written table stamps a heap that is only
    /// its superblock. The stamp used to leave page 0 hot, and the next insert
    /// wrote its row over the superblock.
    #[test]
    fn stamp_on_a_superblock_only_heap_keeps_the_superblock_out_of_the_insert_path() {
        let (mut heap, path) = temp_heap("eng9347_stamp_empty");
        assert_eq!(
            heap.disk.num_pages(),
            1,
            "a new heap is only its superblock"
        );
        heap.stamp_all_pages_min_lsn(7).unwrap();
        assert_eq!(
            hot_page_id(&heap),
            None,
            "stamping must not load a hot page"
        );
        assert!(heap.all_pages_at_min_lsn(7));
        assert_eq!(
            heap.page_lsn(0),
            7,
            "the superblock is part of the stamped set"
        );

        let first = user_row("first row", 1);
        let rid = heap.insert(&first).unwrap();
        assert!(rid.page_id >= 1, "row landed on the superblock: {rid:?}");
        heap.flush().unwrap();
        drop(heap);

        let heap = HeapFile::open(&path).expect("reopen after the stamp and an insert");
        assert_eq!(heap.get(rid).unwrap().as_deref(), Some(&first[..]));
        assert_eq!(heap.page_lsn(0), 7, "the superblock's stamp reached disk");
        let _ = std::fs::remove_file(&path);
    }

    /// The stamped set is unchanged by the ENG-9347 fix: every page, with the
    /// in-memory ones stamped in memory and left dirty, the on-disk ones
    /// stamped on disk, and the hot page left exactly where it was.
    #[test]
    fn stamp_covers_every_page_and_leaves_the_hot_page_alone() {
        let (mut heap, path) = temp_heap("eng9347_stamp_full");
        let row = user_row(&"r".repeat(600), 2);
        let mut rids = Vec::new();
        for _ in 0..20 {
            rids.push(heap.insert(&row).unwrap());
        }
        heap.flush().unwrap();
        // One more insert leaves the last data page dirty in memory, then a
        // touch of the first data page makes that one hot, while the
        // superblock and the pages between live only on disk.
        rids.push(heap.insert(&row).unwrap());
        heap.set_page_lsn(rids[0].page_id, 1).unwrap();
        let hot_before = hot_page_id(&heap);
        assert_eq!(hot_before, Some(rids[0].page_id));
        assert_eq!(
            heap.dirty_page_count(),
            1,
            "the last data page is parked dirty"
        );
        let n = heap.disk.num_pages();
        assert!(n >= 4, "want several data pages, got {n}");

        assert!(!heap.all_pages_at_min_lsn(11));
        heap.stamp_all_pages_min_lsn(11).unwrap();
        assert_eq!(hot_page_id(&heap), hot_before, "the hot page must not move");
        assert!(heap.all_pages_at_min_lsn(11));
        for page_id in 0..n {
            assert!(heap.page_lsn(page_id) >= 11, "page {page_id} not stamped");
        }
        // A lower barrier never lowers a stamp.
        heap.stamp_all_pages_min_lsn(3).unwrap();
        assert!(heap.all_pages_at_min_lsn(11));

        heap.flush().unwrap();
        drop(heap);
        let heap = HeapFile::open(&path).unwrap();
        assert!(heap.all_pages_at_min_lsn(11), "every stamp reached disk");
        for rid in &rids {
            assert_eq!(heap.get(*rid).unwrap().as_deref(), Some(&row[..]));
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Whatever makes the superblock hot (here a replay-style `set_page_lsn`,
    /// equally a point read or delete with a bogus RowId), an insert must
    /// never take it.
    #[test]
    fn insert_never_takes_a_hot_superblock() {
        let (mut heap, path) = temp_heap("eng9347_hot_superblock");
        heap.set_page_lsn(0, 5).unwrap();
        assert_eq!(
            hot_page_id(&heap),
            Some(0),
            "precondition: superblock is hot"
        );
        let one = user_row("row", 1);
        let rid = heap.insert(&one).unwrap();
        assert!(rid.page_id >= 1, "row landed on the superblock: {rid:?}");
        // A delete through a bogus RowId on page 0 loads it hot too.
        heap.delete(RowId {
            page_id: 0,
            slot_index: 0,
        })
        .unwrap();
        assert_eq!(hot_page_id(&heap), Some(0));
        let two = user_row("row two", 2);
        let rid2 = heap.insert(&two).unwrap();
        assert!(rid2.page_id >= 1, "row landed on the superblock: {rid2:?}");
        heap.flush().unwrap();
        drop(heap);
        let heap = HeapFile::open(&path).expect("superblock intact");
        assert_eq!(heap.get(rid).unwrap().as_deref(), Some(&one[..]));
        assert_eq!(heap.get(rid2).unwrap().as_deref(), Some(&two[..]));
        let _ = std::fs::remove_file(&path);
    }

    /// The same hazard for an overflow-chain page: a row written into a hot
    /// overflow page overwrites the chunk header and payload.
    #[test]
    fn insert_never_takes_a_hot_overflow_page() {
        let (mut heap, path) = temp_heap("eng9347_hot_overflow");
        heap.insert(&user_row("seed", 0)).unwrap();
        let chunk = vec![0xAB; 100];
        let pid = heap.allocate_overflow_page().unwrap();
        heap.write_overflow_page(pid, crate::page::OVERFLOW_CHAIN_END, &chunk, 9)
            .unwrap();
        heap.set_page_lsn(pid, 10).unwrap();
        assert_eq!(
            hot_page_id(&heap),
            Some(pid),
            "precondition: overflow page is hot"
        );
        let one = user_row("row", 1);
        let rid = heap.insert(&one).unwrap();
        assert_ne!(rid.page_id, pid, "row landed on the overflow page");
        heap.flush().unwrap();
        let stub = crate::row::OverflowStub {
            total_len: chunk.len() as u64,
            first_page: pid,
            value_crc32: crc32fast::hash(&chunk),
            flags: 0,
            stub_version: 0,
        };
        assert_eq!(heap.read_overflow_value(&stub).unwrap(), chunk);
        assert_eq!(heap.get(rid).unwrap().as_deref(), Some(&one[..]));
        let _ = std::fs::remove_file(&path);
    }

    /// Replay must refuse an Insert record that names the superblock (one a
    /// build with ENG-9347 could have logged) instead of writing over it.
    #[test]
    fn insert_at_refuses_the_superblock() {
        let (mut heap, path) = temp_heap("eng9347_insert_at_superblock");
        let err = heap
            .insert_at(
                RowId {
                    page_id: 0,
                    slot_index: 0,
                },
                &user_row("row", 1),
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        heap.flush().unwrap();
        drop(heap);
        HeapFile::open(&path).expect("superblock intact");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn get_many_matches_point_reads_for_order_duplicates_and_holes() {
        let (mut heap, path) = temp_heap("get_many_match");
        let schema = user_schema();
        let mut rids = Vec::new();
        for i in 0..40 {
            let row = encode_row(&schema, &[Value::Str(format!("{:080}", i)), Value::Int(i)]);
            rids.push(heap.insert(&row).unwrap());
        }
        heap.delete(rids[2]).unwrap();
        let query = vec![rids[7], rids[2], rids[7], rids[0], rids[39]];
        for depth in [1_usize, 16] {
            let many = heap.get_many(&query, depth).unwrap();
            assert_eq!(many.len(), query.len());
            for (rid, got) in query.iter().zip(many) {
                assert_eq!(got, heap.get(*rid).unwrap());
            }
        }
        assert!(heap.get_many(&[], 16).unwrap().is_empty());
        drop(heap);
        let _ = std::fs::remove_file(path);
    }

    /// Cold `get_many` matches `get` across more than one data page,
    /// including a deleted slot and a slot index past the directory.
    #[test]
    fn get_many_matches_get_on_a_cold_multipage_heap() {
        let (mut heap, path) = temp_heap("get_many_multipage");
        let schema = user_schema();
        let mut rids = Vec::new();
        let mut i = 0i64;
        while heap.num_pages() < 3 {
            let row = encode_row(
                &schema,
                &[Value::Str(format!("user_{i:04}")), Value::Int(i)],
            );
            rids.push(heap.insert(&row).unwrap());
            i += 1;
            assert!(i < 10_000, "rows never spanned a second data page");
        }
        assert!(rids.len() > 2, "a data page holds more than one row");
        let deleted = rids[1];
        heap.delete(deleted).unwrap();
        let live_early = rids[0];
        let live_late = *rids.last().unwrap();
        assert_ne!(
            live_early.page_id, live_late.page_id,
            "the heap must cover two data pages"
        );
        let oversized = RowId {
            page_id: live_late.page_id,
            slot_index: u16::MAX,
        };
        heap.flush_all_dirty().unwrap();
        drop(heap);

        let heap = HeapFile::open(&path).unwrap();
        assert!(heap.num_pages() >= 3);
        let query = vec![live_late, deleted, live_early, oversized, live_late];
        for depth in [1_usize, 16] {
            let many = heap.get_many(&query, depth).unwrap();
            assert_eq!(many.len(), query.len());
            for (rid, got) in query.iter().zip(many) {
                assert_eq!(
                    got,
                    heap.get(*rid).unwrap(),
                    "mismatch at {rid:?} depth {depth}"
                );
            }
        }
        assert!(heap.get(deleted).unwrap().is_none());
        assert!(heap.get(oversized).unwrap().is_none());
        assert!(heap.get(live_early).unwrap().is_some());
        assert!(heap.get(live_late).unwrap().is_some());
        drop(heap);
        let _ = std::fs::remove_file(path);
    }

    /// A flushed heap spanning `pages` data pages, reopened so every row is
    /// on disk. Returns the rids in insert order; `rids[3]` is deleted.
    fn flushed_multipage_heap(
        name: &str,
        pages: u32,
    ) -> (HeapFile, std::path::PathBuf, Vec<RowId>) {
        let (mut heap, path) = temp_heap(name);
        let schema = user_schema();
        let mut rids = Vec::new();
        let mut i = 0i64;
        while heap.num_pages() < pages {
            let row = encode_row(
                &schema,
                &[Value::Str(format!("user_{i:04}_{:060}", i)), Value::Int(i)],
            );
            rids.push(heap.insert(&row).unwrap());
            i += 1;
            assert!(i < 100_000, "rows never filled {pages} pages");
        }
        heap.delete(rids[3]).unwrap();
        heap.flush_all_dirty().unwrap();
        drop(heap);
        (HeapFile::open(&path).unwrap(), path, rids)
    }

    /// Every disk page out of order, plus duplicates, a deleted row, a slot
    /// past the directory and a page past the end of the file.
    fn wide_query(heap: &HeapFile, rids: &[RowId]) -> Vec<RowId> {
        let mut query: Vec<RowId> = rids.iter().rev().step_by(3).copied().collect();
        query.extend([rids[3], rids[0], rids[0]]);
        query.push(RowId {
            page_id: rids[5].page_id,
            slot_index: u16::MAX,
        });
        query.push(RowId {
            page_id: u32::MAX - 1,
            slot_index: 0,
        });
        let disk_pages: std::collections::BTreeSet<u32> = query
            .iter()
            .filter(|rid| rid.page_id < heap.num_pages())
            .map(|rid| rid.page_id)
            .collect();
        assert!(
            disk_pages.len() >= MIN_PARALLEL_PAGES,
            "the batch must be wide enough for reader threads, got {} pages",
            disk_pages.len()
        );
        query
    }

    /// The serial read (pages the OS caches), the cold read (the rest of the
    /// batch on reader threads) and the mmap all give `get`'s answers.
    #[test]
    fn get_many_matches_get_when_serial_cold_or_mapped() {
        let (mut heap, path, rids) = flushed_multipage_heap("get_many_paths", 12);
        let query = wide_query(&heap, &rids);
        let expected: Vec<_> = query.iter().map(|rid| heap.get(*rid).unwrap()).collect();
        assert!(expected.iter().any(Option::is_none) && expected.iter().any(Option::is_some));
        for cold in [false, true] {
            testing::treat_page_reads_as_cold(cold);
            for depth in [1, 4, 16] {
                let got = heap.get_many(&query, depth);
                testing::treat_page_reads_as_cold(false);
                assert_eq!(got.unwrap(), expected, "cold {cold} depth {depth}");
                testing::treat_page_reads_as_cold(cold);
            }
        }
        testing::treat_page_reads_as_cold(false);
        heap.enable_mmap();
        assert!(heap.mapped_page(rids[0].page_id).is_some());
        assert_eq!(heap.get_many(&query, 16).unwrap(), expected, "mapped");
        let mut visits = vec![0_u32; query.len()];
        heap.visit_many(&query, 16, |position, _| {
            visits[position] += 1;
            Ok(())
        })
        .unwrap();
        assert!(visits.iter().all(|&n| n == 1), "one call per request");
        drop(heap);
        let _ = std::fs::remove_file(path);
    }

    /// A page that fails its CRC fails the batch whether it is read on the
    /// calling thread or by a reader thread, and an error from the visitor
    /// stops the visit.
    #[test]
    fn get_many_refuses_a_corrupt_page_serial_or_cold() {
        let (mut heap, path, rids) = flushed_multipage_heap("get_many_corrupt", 12);
        let query = wide_query(&heap, &rids);
        // The batch reads `query[0]`'s page first. Corrupt a later one so the
        // cold path meets it on a reader thread.
        let victim = rids[1].page_id;
        assert_ne!(victim, query[0].page_id);
        let mut bytes = heap.disk.read_page(victim).unwrap();
        bytes[200] ^= 0x40;
        heap.disk.write_page(victim, &bytes).unwrap();
        for cold in [false, true] {
            testing::treat_page_reads_as_cold(cold);
            let got = heap.get_many(&query, 16);
            testing::treat_page_reads_as_cold(false);
            let error = got.expect_err("a corrupt page must fail the batch");
            assert!(error.to_string().contains("CRC32"), "cold {cold}: {error}");
        }
        let last = *rids.last().unwrap();
        assert_ne!(last.page_id, victim);
        let mut calls = 0;
        let error = heap
            .visit_many(&[last, last], 1, |_, _| {
                calls += 1;
                Err(io::Error::other("stop"))
            })
            .expect_err("the visitor's error is returned");
        assert_eq!((calls, error.to_string().as_str()), (1, "stop"));
        drop(heap);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn statement_snapshot_metadata_work_is_bounded_by_touched_pages() {
        fn snapshot_capacity_after_first_write(rows: usize, name: &str) -> usize {
            let (mut heap, path) = temp_heap(name);
            let schema = user_schema();
            let payload = "x".repeat(240);
            for i in 0..rows {
                let row = vec![
                    Value::Str(format!("{payload}_{i:06}")),
                    Value::Int(i as i64),
                ];
                heap.insert(&encode_row(&schema, &row)).unwrap();
            }
            heap.flush_all_dirty().unwrap();

            heap.begin_statement_snapshot();
            let row = vec![Value::Str("one changed row".into()), Value::Int(1)];
            heap.insert(&encode_row(&schema, &row)).unwrap();
            let capacity = heap
                .statement_snapshot_metadata_capacity()
                .expect("active snapshot records metadata work");
            heap.rollback_statement_snapshot().unwrap();
            drop(heap);
            std::fs::remove_file(&path).ok();
            capacity
        }

        let small = snapshot_capacity_after_first_write(32, "snapshot_small");
        let large = snapshot_capacity_after_first_write(8_000, "snapshot_large");
        assert!(
            large <= small + 128,
            "one-row snapshot metadata should stay bounded; small={small}, large={large}"
        );
    }

    /// ENG-9355: a statement's rollback truncates the file back to where the
    /// statement began, so a flush inside the statement must not record the
    /// pages it allocated as written. Recording them left a heap shorter
    /// than its own written-page count, which the next open refuses.
    #[test]
    fn flush_inside_a_statement_does_not_count_pages_its_rollback_removes() {
        let (mut heap, path) = temp_heap("written_pages_statement_rollback");
        let schema = user_schema();
        let pad = "p".repeat(300);
        for i in 0..20 {
            let row = vec![Value::Str(format!("{pad}{i}")), Value::Int(i)];
            heap.insert(&encode_row(&schema, &row)).unwrap();
        }
        heap.flush().unwrap();
        let before = heap.num_pages();
        assert_eq!(heap.written_pages(), before);

        heap.begin_statement_snapshot();
        for i in 20..400 {
            let row = vec![Value::Str(format!("{pad}{i}")), Value::Int(i)];
            heap.insert(&encode_row(&schema, &row)).unwrap();
        }
        assert!(heap.num_pages() > before + 10);
        heap.flush().unwrap();
        assert_eq!(heap.written_pages(), before, "no count inside a statement");
        heap.rollback_statement_snapshot().unwrap();
        assert_eq!(heap.num_pages(), before);
        drop(heap);

        let mut heap = HeapFile::open(&path).expect("the rollback kept the count valid");
        assert_eq!(heap.written_pages(), before);
        let row = vec![Value::Str("after".into()), Value::Int(1)];
        heap.insert(&encode_row(&schema, &row)).unwrap();
        heap.flush().unwrap();
        assert_eq!(heap.written_pages(), heap.num_pages());
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn zero_match_scan_patch_does_not_capture_pages() {
        let (mut heap, path) = temp_heap("zero_match_scan_patch_snapshot");
        let schema = user_schema();
        for i in 0..1_000 {
            let row = vec![Value::Str(format!("user_{i:06}")), Value::Int(i as i64)];
            heap.insert(&encode_row(&schema, &row)).unwrap();
        }
        heap.flush_all_dirty().unwrap();

        heap.begin_statement_snapshot();
        let (patched, fallback) = heap
            .scan_patch_matching(
                |_| false,
                |bytes| Some(bytes.len() as u16),
                |_rid, _bytes| {},
            )
            .unwrap();
        assert_eq!(patched, 0);
        assert!(fallback.is_empty());
        assert_eq!(
            heap.statement_snapshot_page_count(),
            Some(0),
            "a filtered update with no matches must not copy or charge table pages"
        );
        heap.rollback_statement_snapshot().unwrap();
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn sparse_snapshot_restores_popped_bucket_state_exactly() {
        let (mut heap, path) = temp_heap("bucket_snapshot_restore");
        let bucket = HeapFile::free_bucket(512);
        heap.free_bytes.resize(4, 0);
        heap.bucket_of_page.resize(4, NO_BUCKET);
        heap.free_bytes[1] = 512;
        heap.bucket_of_page[1] = bucket as u8;
        heap.free_bytes[2] = 512;
        heap.bucket_of_page[2] = bucket as u8;
        heap.free_buckets[bucket].push(1);
        heap.free_buckets[bucket].push(2);

        let original_buckets = heap.free_buckets.clone();
        let original_free = heap.free_bytes.clone();
        let original_bucket_of_page = heap.bucket_of_page.clone();

        heap.begin_statement_snapshot();
        assert_eq!(heap.take_free_page(256), Some(2));
        heap.note_free_bytes(2, 0);
        heap.note_free_bytes(3, 512);
        assert_ne!(heap.free_buckets, original_buckets);

        heap.rollback_statement_snapshot().unwrap();
        assert_eq!(heap.free_buckets, original_buckets);
        assert_eq!(heap.free_bytes, original_free);
        assert_eq!(heap.bucket_of_page, original_bucket_of_page);

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn sparse_snapshot_bucket_undo_stays_bounded_under_mixed_churn() {
        let (mut heap, path) = temp_heap("bucket_snapshot_mixed_churn");
        let low_bucket = HeapFile::free_bucket(512);
        let high_bucket = HeapFile::free_bucket(2_048);
        heap.free_bytes.resize(16, 0);
        heap.bucket_of_page.resize(16, NO_BUCKET);
        // Page 4 is deliberately stale: it is present in `free_buckets`, but
        // `bucket_of_page` says it is not currently filed there. Rollback must
        // restore stale original entries too, because the stack is part of the
        // allocator state.
        for (page_id, bucket, free, filed) in [
            (1, low_bucket, 512, true),
            (2, low_bucket, 512, true),
            (3, high_bucket, 2_048, true),
            (4, low_bucket, 512, false),
        ] {
            heap.free_bytes[page_id] = free;
            heap.bucket_of_page[page_id] = if filed { bucket as u8 } else { NO_BUCKET };
            heap.free_buckets[bucket].push(page_id as u32);
        }
        let original_buckets = heap.free_buckets.clone();
        let original_free = heap.free_bytes.clone();
        let original_bucket_of_page = heap.bucket_of_page.clone();

        heap.begin_statement_snapshot();
        for i in 0..100 {
            let new_page = 32 + (i % 4);
            heap.note_free_bytes(new_page as u32, 2_048);
            assert_eq!(heap.take_free_page(1_024), Some(new_page as u32));
            heap.note_free_bytes(new_page as u32, 0);
        }
        assert_eq!(heap.take_free_page(256), Some(2));
        assert_eq!(heap.take_free_page(256), Some(1));
        assert_eq!(heap.take_free_page(1_024), Some(3));
        {
            let snapshot = heap.statement_snapshot.as_ref().unwrap();
            assert!(
                snapshot.metadata.page_originals.len() <= 3,
                "metadata originals must dedupe touched original pages, got {:?}",
                snapshot.metadata.page_originals
            );
            assert_eq!(
                snapshot.metadata.popped_bucket_originals.len(),
                4,
                "only original popped entries, including stale originals, belong in the undo log"
            );
        }

        heap.rollback_statement_snapshot().unwrap();
        assert_eq!(heap.free_buckets, original_buckets);
        assert_eq!(heap.free_bytes, original_free);
        assert_eq!(heap.bucket_of_page, original_bucket_of_page);

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn overflow_reserve_during_snapshot_restores_original_freelist() {
        let (mut heap, path) = temp_heap("overflow_reserve_snapshot");
        heap.free_overflow_pages = vec![2, 3, 4];
        heap.begin_statement_snapshot();
        assert_eq!(heap.allocate_overflow_page().unwrap(), 4);
        heap.release_overflow_pages(&[9]);
        heap.reserve_overflow_page(3);
        assert_eq!(heap.free_overflow_pages, vec![2, 9]);

        heap.rollback_statement_snapshot().unwrap();
        assert_eq!(heap.free_overflow_pages, vec![2, 3, 4]);

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn overflow_undo_stays_bounded_under_alloc_release_reserve_churn() {
        let (mut heap, path) = temp_heap("overflow_snapshot_mixed_churn");
        heap.free_overflow_pages = vec![10, 11, 12, 13];
        let original = heap.free_overflow_pages.clone();

        heap.begin_statement_snapshot();
        for i in 0..100 {
            heap.release_overflow_pages(&[100 + i]);
            assert_eq!(heap.allocate_overflow_page().unwrap(), 100 + i);
        }
        assert_eq!(heap.allocate_overflow_page().unwrap(), 13);
        assert_eq!(heap.allocate_overflow_page().unwrap(), 12);
        heap.release_overflow_pages(&[200, 201]);
        heap.reserve_overflow_page(11);
        {
            let snapshot = heap.statement_snapshot.as_ref().unwrap();
            assert_eq!(
                snapshot.metadata.popped_overflow_originals.len(),
                2,
                "transaction-only alloc/release churn must not grow the original-pop log"
            );
            assert!(
                snapshot.metadata.overflow_full_original.is_some(),
                "reserve during an active snapshot should take the bounded fallback"
            );
        }

        heap.rollback_statement_snapshot().unwrap();
        assert_eq!(heap.free_overflow_pages, original);

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn failed_rollback_write_releases_before_page_charge() {
        let (mut heap, path) = temp_heap("rollback_write_failure_releases");
        let budget = Arc::new(DirtyPageBudget::default());
        heap.set_dirty_budget(Arc::clone(&budget));
        let schema = user_schema();
        let rid = heap
            .insert(&encode_row(
                &schema,
                &[Value::Str("before".into()), Value::Int(1)],
            ))
            .unwrap();
        heap.flush_all_dirty().unwrap();
        assert_eq!(budget.charged_pages(), 0);

        heap.begin_statement_snapshot();
        heap.update(
            rid,
            &encode_row(&schema, &[Value::Str("after".into()), Value::Int(2)]),
        )
        .unwrap();
        assert_eq!(heap.statement_snapshot_page_count(), Some(1));
        assert!(budget.charged_pages() >= 1);

        HEAP_WRITE_FAILPOINT.with(|failpoint| failpoint.set(Some(rid.page_id)));
        let err = heap
            .rollback_statement_snapshot()
            .expect_err("injected rollback write failure must surface");
        assert!(err.to_string().contains("injected write failure"));
        assert_eq!(
            budget.charged_pages(),
            heap.dirty_page_count(),
            "failed rollback must release before-image charges exactly once"
        );

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn failed_before_page_crc_capture_releases_charge_without_entry() {
        let (mut heap, path) = temp_heap("before_capture_crc_failure");
        let budget = Arc::new(DirtyPageBudget::default());
        heap.set_dirty_budget(Arc::clone(&budget));
        let schema = user_schema();
        let rid = heap
            .insert(&encode_row(
                &schema,
                &[Value::Str("before".into()), Value::Int(1)],
            ))
            .unwrap();
        heap.flush_all_dirty().unwrap();
        let mut bytes = heap.disk.read_page(rid.page_id).unwrap();
        bytes[crate::page::PAGE_HEADER_SIZE + 8] ^= 0x80;
        heap.disk.write_page(rid.page_id, &bytes).unwrap();
        heap.hot_page = None;

        heap.begin_statement_snapshot();
        let err = heap
            .remember_page_before_statement_write(rid.page_id)
            .expect_err("stale CRC must refuse the before-image capture");
        assert!(
            err.to_string().contains("CRC32 mismatch") || err.to_string().contains("corrupt"),
            "expected a page-corruption error, got {err}"
        );
        assert_eq!(budget.charged_pages(), 0);
        assert_eq!(heap.statement_snapshot_page_count(), Some(0));
        heap.commit_statement_snapshot();

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn selective_scan_patch_and_delete_capture_only_touched_pages_under_small_budget() {
        let (mut heap, path) = temp_heap("selective_scan_snapshot_budget");
        let schema = user_schema();
        for i in 0..1_000 {
            let row = vec![Value::Str(format!("user_{i:06}")), Value::Int(i as i64)];
            heap.insert(&encode_row(&schema, &row)).unwrap();
        }
        let overflow_page = heap.allocate_overflow_page().unwrap();
        heap.write_overflow_page(
            overflow_page,
            crate::page::OVERFLOW_CHAIN_END,
            b"skip-me",
            0,
        )
        .unwrap();
        heap.flush_all_dirty().unwrap();
        let budget = Arc::new(DirtyPageBudget::new(2 * PAGE_SIZE));
        budget.set_rollback_pinned(true);
        heap.set_dirty_budget(Arc::clone(&budget));

        heap.begin_statement_snapshot();
        let (patched, fallback) = heap
            .scan_patch_matching(
                |bytes| decode_row(&schema, bytes).unwrap()[1] == Value::Int(0),
                |bytes| Some(bytes.len() as u16),
                |_rid, _bytes| {},
            )
            .unwrap();
        assert_eq!(patched, 1);
        assert!(fallback.is_empty());
        assert_eq!(
            heap.statement_snapshot_page_count(),
            Some(1),
            "one-page filtered patch must not capture the whole heap"
        );
        assert!(
            budget.charged_pages() <= 2,
            "one before image plus one dirty page should fit under the small budget"
        );
        heap.rollback_statement_snapshot().unwrap();
        assert_eq!(budget.charged_pages(), 0);

        heap.begin_statement_snapshot();
        let deleted = heap
            .scan_delete_matching(
                |bytes| decode_row(&schema, bytes).unwrap()[1] == Value::Int(1),
                |_rid, _bytes| {},
            )
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(
            heap.statement_snapshot_page_count(),
            Some(1),
            "one-page filtered delete must not capture metadata or overflow pages"
        );
        heap.rollback_statement_snapshot().unwrap();
        assert_eq!(budget.charged_pages(), 0);

        heap.begin_statement_snapshot();
        let deleted = heap
            .scan_delete_matching(|_| false, |_rid, _bytes| {})
            .unwrap();
        assert_eq!(deleted, 0);
        assert_eq!(
            heap.statement_snapshot_page_count(),
            Some(0),
            "zero-match delete must not capture data, meta, or overflow pages"
        );
        heap.rollback_statement_snapshot().unwrap();
        budget.set_rollback_pinned(false);

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_insert_and_get() {
        let (mut heap, path) = temp_heap("basic");
        let schema = user_schema();
        let row = vec![Value::Str("Alice".into()), Value::Int(30)];
        let encoded = encode_row(&schema, &row);
        let rid = heap.insert(&encoded).unwrap();
        let data = heap.get(rid).unwrap().expect("row present");
        let decoded = decode_row(&schema, &data).unwrap();
        assert_eq!(decoded[0], Value::Str("Alice".into()));
        assert_eq!(decoded[1], Value::Int(30));
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_scan_all_rows() {
        let (mut heap, path) = temp_heap("scan");
        let schema = user_schema();
        for i in 0..100 {
            let row = vec![Value::Str(format!("user_{i}")), Value::Int(i)];
            heap.insert(&encode_row(&schema, &row)).unwrap();
        }
        let all: Vec<_> = heap.scan().map(|r| r.unwrap()).collect();
        assert_eq!(all.len(), 100);
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_delete_row() {
        let (mut heap, path) = temp_heap("del");
        let schema = user_schema();
        let r1 = heap
            .insert(&encode_row(
                &schema,
                &[Value::Str("A".into()), Value::Int(1)],
            ))
            .unwrap();
        let r2 = heap
            .insert(&encode_row(
                &schema,
                &[Value::Str("B".into()), Value::Int(2)],
            ))
            .unwrap();
        heap.delete(r1).unwrap();
        assert!(heap.get(r1).unwrap().is_none());
        assert!(heap.get(r2).unwrap().is_some());
        assert_eq!(
            heap.scan()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            1
        );
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_update_row() {
        let (mut heap, path) = temp_heap("upd");
        let schema = user_schema();
        let row = vec![Value::Str("Alice".into()), Value::Int(30)];
        let rid = heap.insert(&encode_row(&schema, &row)).unwrap();
        let new_row = vec![Value::Str("Alice".into()), Value::Int(31)];
        let new_rid = heap.update(rid, &encode_row(&schema, &new_row)).unwrap();
        let decoded =
            decode_row(&schema, &heap.get(new_rid).unwrap().expect("row present")).unwrap();
        assert_eq!(decoded[1], Value::Int(31));
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_scan_delete_matching_basic() {
        let (mut heap, path) = temp_heap("sdm_basic");
        let schema = user_schema();
        // Insert enough rows to span multiple pages so the per-page
        // ensure_hot loop is actually exercised.
        let mut inserted = Vec::new();
        for i in 0..500 {
            let row = vec![Value::Str(format!("user_{i:04}")), Value::Int(i)];
            inserted.push(heap.insert(&encode_row(&schema, &row)).unwrap());
        }

        // Delete every row whose age is even via raw-bytes predicate.
        // The age column is at schema position 1 (after the name str).
        let layout = crate::row::RowLayout::new(&schema);
        let mut deleted_keys: Vec<i64> = Vec::new();
        let count = heap
            .scan_delete_matching(
                |data| match crate::row::decode_column(&schema, &layout, data, 1).unwrap() {
                    Value::Int(i) => i % 2 == 0,
                    _ => false,
                },
                |_rid, data| {
                    if let Value::Int(i) =
                        crate::row::decode_column(&schema, &layout, data, 1).unwrap()
                    {
                        deleted_keys.push(i);
                    }
                },
            )
            .unwrap();

        assert_eq!(count, 250); // half the rows
        assert_eq!(deleted_keys.len(), 250);
        deleted_keys.sort_unstable();
        let expected: Vec<i64> = (0..500).step_by(2).collect();
        assert_eq!(deleted_keys, expected);
        // Remaining rows should all be odd.
        let remaining: Vec<_> = heap.scan().map(|r| r.unwrap()).collect();
        assert_eq!(remaining.len(), 250);
        for (_, data) in &remaining {
            let row = decode_row(&schema, data).unwrap();
            if let Value::Int(i) = &row[1] {
                assert_eq!(i % 2, 1);
            }
        }
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_scan_delete_matching_all_or_none() {
        let (mut heap, path) = temp_heap("sdm_edge");
        let schema = user_schema();
        for i in 0..50 {
            let row = vec![Value::Str(format!("u{i}")), Value::Int(i)];
            heap.insert(&encode_row(&schema, &row)).unwrap();
        }
        // Predicate never matches — zero deletions, scan count unchanged.
        let c = heap.scan_delete_matching(|_| false, |_rid, _| {}).unwrap();
        assert_eq!(c, 0);
        assert_eq!(
            heap.scan()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            50
        );

        // Predicate always matches — everything gone.
        let c = heap.scan_delete_matching(|_| true, |_rid, _| {}).unwrap();
        assert_eq!(c, 50);
        assert_eq!(
            heap.scan()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            0
        );
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_inserts_with_mmap_enabled_all_readable() {
        // Regression test for WS1: `insert` previously called
        // `disable_mmap()` unconditionally on every row, even on the
        // hot-page fast path where the file never grows. The fix only
        // tears down the mmap when a new page is actually allocated. This
        // test guards the correctness invariant: with mmap enabled,
        // interleaving reads and writes across page boundaries must never
        // observe stale/short mappings.
        let (mut heap, path) = temp_heap("mmap_inserts");
        let schema = user_schema();

        // Seed a few pages, then enable the persistent mmap so the file is
        // mapped at a known length.
        let mut rids = Vec::new();
        for i in 0..200 {
            let row = vec![Value::Str(format!("seed_{i:04}")), Value::Int(i)];
            rids.push((i, heap.insert(&encode_row(&schema, &row)).unwrap()));
        }
        heap.enable_mmap();

        // Now insert many more rows *with the mmap active*. These will grow
        // the file past the mapped length, which must invalidate the mmap
        // exactly when (and only when) a new page is allocated.
        for i in 200..2000 {
            let row = vec![Value::Str(format!("seed_{i:04}")), Value::Int(i)];
            rids.push((i, heap.insert(&encode_row(&schema, &row)).unwrap()));
        }

        // Every row — both pre- and post-mmap — must be readable with the
        // correct contents.
        for (i, rid) in &rids {
            let data = heap
                .get(*rid)
                .unwrap()
                .unwrap_or_else(|| panic!("row {i} missing"));
            let decoded = decode_row(&schema, &data).unwrap();
            assert_eq!(decoded[0], Value::Str(format!("seed_{i:04}")));
            assert_eq!(decoded[1], Value::Int(*i));
        }

        // A full scan must also see exactly the rows we inserted.
        assert_eq!(
            heap.scan()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            2000
        );

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_oversized_insert_returns_error_and_heap_survives() {
        let (mut heap, path) = temp_heap("oversized_insert");
        let schema = user_schema();

        // A row larger than any empty page can hold must be a clean error,
        // not a panic (panic = "abort" kills the whole server process).
        let big = vec![0xABu8; PAGE_SIZE];
        let err = heap.insert(&big).unwrap_err();
        assert!(
            err.to_string().contains("row too large"),
            "unexpected error: {err}"
        );

        // The heap must remain fully usable afterwards.
        let rid = heap
            .insert(&encode_row(
                &schema,
                &[Value::Str("ok".into()), Value::Int(1)],
            ))
            .unwrap();
        assert!(heap.get(rid).unwrap().is_some());
        assert_eq!(
            heap.scan()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            1
        );
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_insert_at_max_row_size_succeeds() {
        use crate::page::MAX_ROW_DATA_SIZE;
        let (mut heap, path) = temp_heap("max_row");
        // Exactly the max must still fit on a fresh page.
        let exact = vec![0x42u8; MAX_ROW_DATA_SIZE];
        let rid = heap.insert(&exact).unwrap();
        assert_eq!(
            heap.get(rid).unwrap().expect("row present").len(),
            MAX_ROW_DATA_SIZE
        );
        // One byte more must be rejected.
        let over = vec![0x42u8; MAX_ROW_DATA_SIZE + 1];
        let err = heap.insert(&over).unwrap_err();
        assert!(
            err.to_string().contains("row too large"),
            "unexpected error: {err}"
        );
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_oversized_update_returns_error_and_row_intact() {
        let (mut heap, path) = temp_heap("oversized_update");
        let schema = user_schema();
        let rid = heap
            .insert(&encode_row(
                &schema,
                &[Value::Str("Alice".into()), Value::Int(30)],
            ))
            .unwrap();
        let old_bytes = heap.get(rid).unwrap();

        // Updating to an oversized row must fail cleanly WITHOUT deleting
        // the old row (the delete+insert fallback must not fire).
        let big = vec![0xCDu8; PAGE_SIZE];
        let err = heap.update(rid, &big).unwrap_err();
        assert!(
            err.to_string().contains("row too large"),
            "unexpected error: {err}"
        );
        assert_eq!(heap.get(rid).unwrap(), old_bytes, "old row must survive");
        assert_eq!(
            heap.scan()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            1
        );
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    fn write_chain(heap: &mut HeapFile, value: &[u8]) -> crate::row::OverflowStub {
        use crate::page::{OVERFLOW_CHAIN_END, OVERFLOW_PAYLOAD_CAP};
        let n = value.len().div_ceil(OVERFLOW_PAYLOAD_CAP).max(1);
        let mut pages = Vec::new();
        for _ in 0..n {
            pages.push(heap.allocate_overflow_page().unwrap());
        }
        for i in 0..n {
            let start = i * OVERFLOW_PAYLOAD_CAP;
            let end = (start + OVERFLOW_PAYLOAD_CAP).min(value.len());
            let next = if i + 1 < n {
                pages[i + 1]
            } else {
                OVERFLOW_CHAIN_END
            };
            heap.write_overflow_page(pages[i], next, &value[start..end], 0)
                .unwrap();
        }
        crate::row::OverflowStub::new(value.len() as u64, pages[0], crc32fast::hash(value))
    }

    #[test]
    fn test_overflow_chain_roundtrip_and_v3_bump() {
        let (mut heap, path) = temp_heap("ovf_chain");
        assert_eq!(heap.format_version(), HEAP_FORMAT_VERSION); // v2 before any chain
        let value = vec![0x7Eu8; 10_000]; // spans 3 chunks
        let stub = write_chain(&mut heap, &value);
        assert_eq!(
            heap.format_version(),
            HEAP_FORMAT_VERSION_WITH_OVERFLOW,
            "first chain write must lazily bump the heap to v3"
        );
        let got = heap.read_overflow_value(&stub).unwrap();
        assert_eq!(got, value);
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_overflow_crc_and_length_faults_are_typed_errors() {
        let (mut heap, path) = temp_heap("ovf_crc");
        let value = b"the whole out-of-line value".to_vec();
        let mut stub = write_chain(&mut heap, &value);
        // Correct stub reads clean.
        assert_eq!(heap.read_overflow_value(&stub).unwrap(), value);
        // Wrong CRC -> typed OverflowCorrupt.
        stub.value_crc32 ^= 0xFFFF_FFFF;
        assert!(matches!(
            heap.read_overflow_value(&stub),
            Err(crate::error::StorageError::OverflowCorrupt(_))
        ));
        // Wrong length -> typed OverflowCorrupt.
        let mut bad_len = crate::row::OverflowStub::new(
            value.len() as u64 + 100,
            stub.first_page,
            crc32fast::hash(&value),
        );
        bad_len.value_crc32 = crc32fast::hash(&value);
        assert!(matches!(
            heap.read_overflow_value(&bad_len),
            Err(crate::error::StorageError::OverflowCorrupt(_))
        ));
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_overflow_free_list_reuse() {
        let (mut heap, path) = temp_heap("ovf_reuse");
        let stub = write_chain(&mut heap, &vec![1u8; 9000]); // 3 pages
        let pages = heap.overflow_chain_pages(stub.first_page).unwrap();
        assert_eq!(pages.len(), 3);
        // Free the chain; the next allocations must reuse those exact pages.
        heap.release_overflow_pages(&pages);
        assert_eq!(heap.overflow_free_list_len(), 3);
        let reused: Vec<u32> = (0..3)
            .map(|_| heap.allocate_overflow_page().unwrap())
            .collect();
        // Pop order is LIFO, so reused is the freed set reversed — but as a set
        // they must be exactly the freed pages (no file growth).
        let mut a = reused.clone();
        a.sort_unstable();
        let mut b = pages.clone();
        b.sort_unstable();
        assert_eq!(
            a, b,
            "freed chain pages must be reused, not newly allocated"
        );
        assert_eq!(heap.overflow_free_list_len(), 0);
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_multi_page_span() {
        let (mut heap, path) = temp_heap("multipage");
        let schema = user_schema();
        // Insert enough rows to span multiple pages
        for i in 0..500 {
            let row = vec![Value::Str(format!("user_{i:04}")), Value::Int(i)];
            heap.insert(&encode_row(&schema, &row)).unwrap();
        }
        assert_eq!(
            heap.scan()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            500
        );
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    /// How many [`snug_row`] rows a data page holds.
    const SNUG_ROWS_PER_PAGE: usize = 5;

    /// A row sized so that exactly [`SNUG_ROWS_PER_PAGE`] fit on a page,
    /// leaving several hundred bytes free: enough to keep the page on the
    /// free-space list, never enough for one more row. A heap built from
    /// these is the worst case for a first-fit search, because every
    /// candidate it looks at is a miss.
    fn snug_row() -> Vec<u8> {
        let schema = user_schema();
        let usable = PAGE_SIZE - crate::page::PAGE_HEADER_SIZE - 2;
        for text in 600..900 {
            let row = encode_row(&schema, &[Value::Str("x".repeat(text)), Value::Int(1)]);
            if usable / (row.len() + 4) == SNUG_ROWS_PER_PAGE {
                return row;
            }
        }
        panic!("no row size packs {SNUG_ROWS_PER_PAGE} rows to a page");
    }

    /// Fill `heap` to exactly `pages` full data pages, then return the probe
    /// count of one more insert: the one that has to look past every page
    /// already on the free-space list.
    fn probes_for_one_more_insert(heap: &mut HeapFile, row: &[u8], pages: usize) -> usize {
        for _ in 0..pages * SNUG_ROWS_PER_PAGE {
            heap.insert(row).unwrap();
        }
        assert_eq!(
            heap.num_pages() as usize,
            pages + 1,
            "snug_row no longer packs {SNUG_ROWS_PER_PAGE} rows to a page"
        );
        heap.take_candidate_probes();
        heap.insert(row).unwrap();
        heap.take_candidate_probes()
    }

    /// WAL replay places a row only through [`HeapFile::insert_at`], at the
    /// exact `RowId` the log records, and the log records whatever
    /// [`HeapFile::insert`] chose. So every `RowId` `insert` can produce,
    /// `insert_at` has to be able to reproduce.
    ///
    /// It could not. `insert` compacts a page when the row does not fit its
    /// untouched tail but does fit the space deleted rows left behind;
    /// `insert_at` went straight to `Page::insert_at_slot`, which refuses on
    /// free space alone. A row placed at runtime purely because the page was
    /// compacted therefore wrote an Insert record replay could not apply, the
    /// replay returned an error, and the data directory failed to open. A
    /// crash after an ordinary insert into a page with reclaimable space lost
    /// the whole database.
    #[test]
    fn every_row_id_insert_produces_can_be_replayed_by_insert_at() {
        /// One record's worth of the log this test replays, in the two shapes
        /// `Catalog::replay_wal` actually applies to a heap.
        enum Logged {
            Insert(RowId, Vec<u8>),
            Delete(RowId),
        }

        let (mut live, live_path) = temp_heap("replayable_live");
        let (mut replay, replay_path) = temp_heap("replayable_replay");
        let schema = user_schema();
        let small = |i: i64| encode_row(&schema, &[Value::Str("s".repeat(20)), Value::Int(i)]);
        let big = encode_row(&schema, &[Value::Str("b".repeat(400)), Value::Int(999)]);

        let mut log: Vec<Logged> = Vec::new();
        // Fill data page 1, taking the row that spills onto page 2 with us:
        // replay has to place that one too.
        let mut on_page_one: Vec<RowId> = Vec::new();
        loop {
            let row = small(on_page_one.len() as i64);
            let rid = live.insert(&row).unwrap();
            log.push(Logged::Insert(rid, row));
            if rid.page_id != 1 {
                break;
            }
            on_page_one.push(rid);
        }
        assert!(
            on_page_one.len() > 20,
            "page 1 must hold enough rows to delete 20 of them"
        );
        // Reclaimable space, in the shape a relocating update leaves behind:
        // `update_logged` writes a Delete plus an Insert for exactly this.
        for rid in on_page_one.iter().take(20) {
            live.delete(*rid).unwrap();
            log.push(Logged::Delete(*rid));
        }

        // The state that makes this test mean anything: the next row fits
        // only once the deleted space is reclaimed.
        let needed = big.len() + SLOT_ENTRY_SIZE;
        live.ensure_hot(1).unwrap();
        {
            let hot = live.hot_page.as_ref().expect("ensure_hot guarantees Some");
            assert!(
                hot.page.free_space() < needed,
                "precondition: the row must not fit in the untouched tail"
            );
            assert!(
                hot.page.free_space() + hot.page.dead_space() >= needed,
                "precondition: it must fit once the deleted space is reclaimed"
            );
        }

        let grown = live.insert(&big).unwrap();
        assert_eq!(grown.page_id, 1, "the row must land on the compacted page");
        log.push(Logged::Insert(grown, big.clone()));

        // Replay into a fresh heap exactly as `Catalog::replay_wal` does:
        // Insert records through `insert_at`, Delete records through `delete`.
        for record in &log {
            match record {
                Logged::Insert(rid, row) => replay.insert_at(*rid, row).unwrap_or_else(|e| {
                    panic!("insert_at cannot reproduce a RowId that insert produced: {e}")
                }),
                Logged::Delete(rid) => replay.delete(*rid).unwrap(),
            }
        }

        // Not merely "replay returned Ok": the replayed heap must hold the
        // same bytes at the same RowIds as the heap the log came from.
        let mut compared = 0;
        for record in &log {
            if let Logged::Insert(rid, _) = record {
                assert_eq!(
                    replay.get(*rid).unwrap(),
                    live.get(*rid).unwrap(),
                    "replayed row differs at {rid:?}"
                );
                compared += 1;
            }
        }
        assert!(compared > 20, "the comparison must cover the whole log");
        assert_eq!(
            replay.get(grown).unwrap(),
            Some(big),
            "the row that needed compaction must survive replay intact"
        );

        drop(live);
        drop(replay);
        std::fs::remove_file(&live_path).ok();
        std::fs::remove_file(&replay_path).ok();
    }

    /// A page whose slot directory points outside the page cannot be
    /// compacted, and the free-space summary still credits it with dead space
    /// it will never give back. Re-filing it at that number puts it straight
    /// back into the bucket the allocator took it from, so `insert` used to
    /// spin on it forever while holding the engine write lock.
    #[test]
    fn insert_does_not_spin_on_a_page_that_cannot_be_compacted() {
        use crate::page::slot_entry_offset_checked;
        use std::sync::mpsc;
        use std::time::Duration;

        let (mut heap, path) = temp_heap("uncompactable");
        let schema = user_schema();
        let mk = |i: i64| encode_row(&schema, &[Value::Str("x".repeat(180)), Value::Int(i)]);

        // Fill data page 1, then step back off the page it spilled onto.
        let mut on_page_one: Vec<RowId> = Vec::new();
        loop {
            let rid = heap.insert(&mk(on_page_one.len() as i64)).unwrap();
            if rid.page_id != 1 {
                heap.delete(rid).unwrap();
                break;
            }
            on_page_one.push(rid);
        }
        assert!(on_page_one.len() > 4, "page 1 must hold several rows");
        // Dead space for the allocator to offer, and a live slot to corrupt.
        for rid in on_page_one.iter().take(3) {
            heap.delete(*rid).unwrap();
        }
        let victim = *on_page_one.last().expect("page 1 holds rows");
        drop(heap);

        // Point the victim's row off the end of the page. `Page::compact`
        // refuses such a page and `iter_page_slots` skips the slot, so the
        // heap still opens and every other row stays readable.
        {
            let mut disk = DiskManager::open(&path).unwrap();
            let mut bytes = disk.read_page(1).unwrap();
            let entry =
                slot_entry_offset_checked(victim.slot_index).expect("slot entry is in range");
            // Only the offset moves: the page keeps reporting the same live
            // bytes, the same free space and the same dead space, so the
            // allocator still offers it exactly as it did before.
            bytes[entry..entry + 2].copy_from_slice(&((PAGE_SIZE - 1) as u16).to_le_bytes());
            let mut page = Page::from_bytes(&bytes).expect("page 1 decodes");
            page.stamp_checksum();
            disk.write_page(1, page.as_bytes()).unwrap();
            disk.flush().unwrap();
        }

        let row = mk(9_999);
        let needed = row.len() + SLOT_ENTRY_SIZE;
        {
            let disk = DiskManager::open(&path).unwrap();
            let mut page = Page::from_bytes(&disk.read_page(1).unwrap()).unwrap();
            assert!(
                page.free_space() < needed,
                "the row must not fit in the untouched tail, or nothing compacts"
            );
            assert!(
                page.free_space() + page.dead_space() >= needed,
                "the summary must still offer this page for the row"
            );
            assert!(!page.compact(), "the corrupted page must refuse to compact");
        }

        // The insert runs on its own thread: before the fix it never returns,
        // and a test that hangs says nothing useful.
        let (tx, rx) = mpsc::channel();
        let thread_path = path.clone();
        std::thread::spawn(move || {
            let mut heap = HeapFile::open(&thread_path).unwrap();
            let placed = heap
                .insert(&row)
                .map(|rid| rid.page_id)
                .map_err(|e| e.to_string());
            let summary = heap.free_bytes.get(1).copied();
            let bucket = heap.bucket_of_page.get(1).copied();
            let _ = tx.send((placed, summary, bucket));
        });

        let (placed, summary, bucket) = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("insert never returned: the free-space search spun on the uncompactable page");
        assert_ne!(
            placed.expect("the row must still be stored"),
            1,
            "the uncompactable page must not be used"
        );
        assert_eq!(
            summary,
            Some(0),
            "the uncompactable page must be credited with no reclaimable space"
        );
        assert_eq!(
            bucket,
            Some(NO_BUCKET),
            "and it must be off the free list entirely"
        );

        std::fs::remove_file(&path).ok();
    }

    /// Fill data page 1 with ~200-byte rows and return the RowIds that landed
    /// there. The row that spilled onto page 2 stays where it is.
    fn fill_page_one(heap: &mut HeapFile, log: &mut Vec<(RowId, Option<Vec<u8>>)>) -> Vec<RowId> {
        let schema = user_schema();
        let mut on_page_one = Vec::new();
        loop {
            let i = on_page_one.len() as i64;
            let row = encode_row(&schema, &[Value::Str("x".repeat(180)), Value::Int(i)]);
            let rid = heap.insert(&row).unwrap();
            log.push((rid, Some(row)));
            if rid.page_id != 1 {
                return on_page_one;
            }
            on_page_one.push(rid);
        }
    }

    /// ENG-9339, at its source. `insert` used to compact any candidate page
    /// with dead space, even when the row did not fit it afterwards and went
    /// somewhere else. Nothing in the log records that compaction, so the page
    /// replay rebuilds and the live page then disagreed about where the free
    /// space was. A page that cannot take the row must be left exactly as it
    /// was.
    #[test]
    fn insert_does_not_compact_a_page_the_row_cannot_use() {
        let (mut heap, path) = temp_heap("no_useless_compaction");
        let mut log = Vec::new();
        let on_page_one = fill_page_one(&mut heap, &mut log);
        for rid in on_page_one.iter().take(2) {
            heap.delete(*rid).unwrap();
        }
        let big = encode_row(
            &user_schema(),
            &[Value::Str("b".repeat(1500)), Value::Int(-1)],
        );
        let needed = big.len() + SLOT_ENTRY_SIZE;
        heap.ensure_hot(1).unwrap();
        let page_before = {
            let hot = heap.hot_page.as_ref().expect("ensure_hot guarantees Some");
            assert!(
                hot.page.dead_space() > 0,
                "precondition: page 1 has dead space"
            );
            assert!(
                hot.page.free_space() + hot.page.dead_space() < needed,
                "precondition: the row cannot fit page 1 even compacted"
            );
            hot.page.as_bytes().to_vec()
        };
        // The summary can overstate a page (replay never updates it, for
        // one), which is exactly when `insert` probes a page it cannot use.
        // Page 2 leaves the list so page 1 is the only candidate.
        heap.note_free_bytes(1, PAGE_SIZE - 64);
        heap.note_free_bytes(2, 0);
        heap.take_candidate_probes();

        let placed = heap.insert(&big).unwrap();
        assert_eq!(
            heap.take_candidate_probes(),
            1,
            "precondition: insert probed page 1"
        );
        assert_eq!(placed.page_id, 3, "the row goes to a new page");
        heap.ensure_hot(1).unwrap();
        let hot = heap.hot_page.as_ref().expect("ensure_hot guarantees Some");
        assert_eq!(
            hot.page.as_bytes().to_vec(),
            page_before,
            "a page the row did not land on must not be compacted"
        );
        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    /// ENG-9339, at replay. A data directory written before the fix can hold
    /// a log whose page was compacted live without a record, followed by an
    /// in-place growing Update that fit only because of that compaction, and
    /// an Insert into the next slot. Replay starts from the uncompacted page.
    /// The old redo (`update`) relocated the row into the next slot, the
    /// Insert then found its slot taken and was skipped as "already present",
    /// and the committed row was gone. `redo_update` keeps the RowId.
    #[test]
    fn redo_update_keeps_the_row_id_when_live_compacted_the_page_without_a_record() {
        enum Logged {
            Insert(RowId, Vec<u8>),
            Delete(RowId),
            Update(RowId, Vec<u8>),
        }
        let (mut live, live_path) = temp_heap("redo_update_live");
        let (mut replay, replay_path) = temp_heap("redo_update_replay");
        let schema = user_schema();
        let mut inserted = Vec::new();
        let on_page_one = fill_page_one(&mut live, &mut inserted);
        let mut log: Vec<Logged> = inserted
            .into_iter()
            .map(|(rid, row)| Logged::Insert(rid, row.expect("inserted rows carry bytes")))
            .collect();
        for rid in on_page_one.iter().take(3) {
            live.delete(*rid).unwrap();
            log.push(Logged::Delete(*rid));
        }
        // What the pre-fix `insert` did on a probe that then put its row
        // elsewhere: compact page 1 and log nothing.
        live.ensure_hot(1).unwrap();
        {
            let hot = live.hot_page.as_mut().expect("ensure_hot guarantees Some");
            assert!(hot.page.compact());
            hot.dirty = true;
        }
        let target = on_page_one[5];
        let grown = encode_row(&schema, &[Value::Str("g".repeat(400)), Value::Int(5)]);
        assert_eq!(
            live.update_fit(target, grown.len()).unwrap(),
            UpdateFit::InPlace,
            "precondition: in place live, thanks to the compaction"
        );
        assert_eq!(live.update(target, &grown).unwrap(), target);
        log.push(Logged::Update(target, grown.clone()));
        let next_row = encode_row(&schema, &[Value::Str("n".repeat(10)), Value::Int(77)]);
        let next = live.insert(&next_row).unwrap();
        assert_eq!(
            next.page_id, 1,
            "precondition: the next row lands on page 1"
        );
        log.push(Logged::Insert(next, next_row.clone()));

        for record in &log {
            match record {
                Logged::Insert(rid, row) => replay.insert_at(*rid, row).unwrap(),
                Logged::Delete(rid) => replay.redo_delete(*rid).unwrap(),
                Logged::Update(rid, row) => {
                    assert_eq!(
                        replay.update_fit(*rid, row.len()).unwrap(),
                        UpdateFit::Relocates,
                        "precondition: the replayed page was never compacted"
                    );
                    assert_eq!(replay.redo_update(*rid, row).unwrap(), RedoOutcome::Applied);
                }
            }
        }
        for record in &log {
            if let Logged::Insert(rid, _) | Logged::Update(rid, _) = record {
                assert_eq!(
                    replay.get(*rid).unwrap(),
                    live.get(*rid).unwrap(),
                    "replayed row differs at {rid:?}"
                );
            }
        }
        assert_eq!(replay.get(target).unwrap(), Some(grown));
        assert_eq!(replay.get(next).unwrap(), Some(next_row));
        drop(live);
        drop(replay);
        std::fs::remove_file(&live_path).ok();
        std::fs::remove_file(&replay_path).ok();
    }

    /// Replay never reports a row as placed, updated or deleted when the
    /// page does not match the record. Each of these used to succeed quietly.
    #[test]
    fn replay_primitives_fail_closed_on_a_page_that_does_not_match_the_log() {
        let (mut heap, path) = temp_heap("replay_fail_closed");
        let schema = user_schema();
        let row = |i: i64| encode_row(&schema, &[Value::Str("r".repeat(20)), Value::Int(i)]);
        let kept = heap.insert(&row(1)).unwrap();
        let gone = heap.insert(&row(2)).unwrap();
        heap.delete(gone).unwrap();
        // Fill most of the page so a large version of `kept` cannot fit.
        let filler = encode_row(&schema, &[Value::Str("f".repeat(100)), Value::Int(0)]);
        for _ in 0..20 {
            let rid = heap.insert(&filler).unwrap();
            assert_eq!(rid.page_id, kept.page_id, "precondition: one page");
        }
        let never = RowId {
            page_id: kept.page_id,
            slot_index: 40,
        };
        let message = |error: io::Error| error.to_string();

        // insert_at: same bytes is an idempotent redo, anything else refuses.
        heap.insert_at(kept, &row(1)).unwrap();
        let taken = message(heap.insert_at(kept, &row(9)).unwrap_err());
        assert!(taken.contains("already holds a different row"), "{taken}");
        let deleted = message(heap.insert_at(gone, &row(2)).unwrap_err());
        assert!(deleted.contains("already deleted"), "{deleted}");
        assert_eq!(heap.get(kept).unwrap(), Some(row(1)), "nothing changed");
        assert_eq!(heap.get(gone).unwrap(), None, "nothing changed");

        // redo_update: a deleted row is reported, never resurrected; a row
        // that does not fit is reported, never moved; a slot that was never
        // written refuses.
        assert_eq!(
            heap.redo_update(gone, &row(2)).unwrap(),
            RedoOutcome::Deleted
        );
        let huge = encode_row(&schema, &[Value::Str("h".repeat(3000)), Value::Int(1)]);
        let before = heap.get(kept).unwrap();
        assert_eq!(heap.redo_update(kept, &huge).unwrap(), RedoOutcome::NoRoom);
        assert_eq!(heap.get(kept).unwrap(), before, "the row stays where it is");
        assert_eq!(heap.get(gone).unwrap(), None);
        let unwritten = message(heap.redo_update(never, &row(3)).unwrap_err());
        assert!(unwritten.contains("never written"), "{unwritten}");
        let no_page = RowId {
            page_id: 500,
            slot_index: 0,
        };
        let missing = message(heap.redo_update(no_page, &row(3)).unwrap_err());
        assert!(missing.contains("does not exist"), "{missing}");

        // redo_delete: an already-deleted slot is a no-op, a slot that was
        // never written refuses.
        heap.redo_delete(gone).unwrap();
        let unwritten = message(heap.redo_delete(never).unwrap_err());
        assert!(unwritten.contains("never written"), "{unwritten}");
        heap.redo_delete(kept).unwrap();
        assert_eq!(heap.get(kept).unwrap(), None);

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn insert_does_not_walk_the_whole_heap_to_place_a_row() {
        let row = snug_row();
        let (mut small, small_path) = temp_heap("probe_small");
        let small_probes = probes_for_one_more_insert(&mut small, &row, 20);
        drop(small);
        std::fs::remove_file(&small_path).ok();

        let (mut large, large_path) = temp_heap("probe_large");
        let large_probes = probes_for_one_more_insert(&mut large, &row, 200);
        drop(large);
        std::fs::remove_file(&large_path).ok();

        assert!(
            large_probes <= small_probes + 8,
            "insert cost grows with heap size: {small_probes} probes at 20 pages, \
             {large_probes} probes at 200 pages"
        );
    }

    #[test]
    fn deleting_every_row_frees_the_space_for_the_next_load() {
        let (mut heap, path) = temp_heap("delete_reuse");
        let schema = user_schema();
        let rows: Vec<Vec<u8>> = (0..2000)
            .map(|i| {
                encode_row(
                    &schema,
                    &[Value::Str(format!("user_{i:04}")), Value::Int(i)],
                )
            })
            .collect();
        for row in &rows {
            heap.insert(row).unwrap();
        }
        let after_first_load = heap.num_pages();

        let rids: Vec<RowId> = heap
            .scan()
            .collect::<io::Result<Vec<_>>>()
            .unwrap()
            .into_iter()
            .map(|(rid, _)| rid)
            .collect();
        assert_eq!(rids.len(), rows.len());
        for rid in rids {
            heap.delete(rid).unwrap();
        }
        for row in &rows {
            heap.insert(row).unwrap();
        }
        let after_second_load = heap.num_pages();

        drop(heap);
        std::fs::remove_file(&path).ok();
        assert!(
            after_second_load <= after_first_load + 2,
            "reinserting into an emptied heap grew it from {after_first_load} \
             to {after_second_load} pages"
        );
    }

    /// Fill `heap` until the shared budget refuses another buffered page,
    /// returning the error. `None` means the budget never tripped.
    fn fill_until_budget_trips(heap: &mut HeapFile, rows: usize) -> Option<io::Error> {
        let schema = user_schema();
        for i in 0..rows {
            let row = vec![Value::Str(format!("user_{i:06}")), Value::Int(i as i64)];
            if let Err(e) = heap.insert(&encode_row(&schema, &row)) {
                return Some(e);
            }
        }
        None
    }

    #[test]
    fn dirty_budget_release_saturates_and_can_be_reused() {
        let budget = DirtyPageBudget::new(8 * PAGE_SIZE);
        budget.force_charge(3);
        budget.release(0);
        assert_eq!(budget.charged_pages(), 3);
        budget.release(2);
        assert_eq!(budget.charged_pages(), 1);
        budget.release(usize::MAX);
        assert_eq!(budget.charged_pages(), 0);
        assert!(budget.try_charge_page());
        budget.release(1);
        assert_eq!(budget.charged_pages(), 0);
    }

    #[test]
    fn dirty_budget_release_preserves_concurrent_charges() {
        let budget = DirtyPageBudget::new(8 * PAGE_SIZE);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let budget = &budget;
                scope.spawn(move || {
                    for _ in 0..10_000 {
                        assert!(budget.try_charge_page());
                        std::thread::yield_now();
                        budget.release(1);
                    }
                });
            }
        });
        assert_eq!(budget.charged_pages(), 0);
    }

    #[test]
    fn pinned_budget_refuses_growth_with_a_typed_error() {
        let (mut heap, path) = temp_heap("dirty_budget_pinned");
        let budget = Arc::new(DirtyPageBudget::new(8 * PAGE_SIZE));
        budget.set_rollback_pinned(true);
        heap.set_dirty_budget(Arc::clone(&budget));

        let err = fill_until_budget_trips(&mut heap, 100_000)
            .expect("an 8-page budget must refuse an unbounded pinned transaction");
        assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
        let typed = err
            .get_ref()
            .and_then(|source| source.downcast_ref::<StorageError>());
        assert!(
            matches!(typed, Some(StorageError::TransactionTooLarge { .. })),
            "expected a typed TransactionTooLarge, got: {err}"
        );
        assert!(
            err.to_string().starts_with("cannot "),
            "message must survive server-side sanitization: {err}"
        );
        // The refusal is a bound, not a leak: nothing grew past the budget.
        assert!(budget.charged_pages() <= 8);

        // Releasing the pin (as ROLLBACK does) makes the heap usable again.
        heap.discard_dirty();
        budget.set_rollback_pinned(false);
        assert_eq!(budget.charged_pages(), 0);
        assert!(fill_until_budget_trips(&mut heap, 2_000).is_none());

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn unpinned_budget_spills_instead_of_failing() {
        let (mut heap, path) = temp_heap("dirty_budget_unpinned");
        let budget = Arc::new(DirtyPageBudget::new(8 * PAGE_SIZE));
        heap.set_dirty_budget(Arc::clone(&budget));

        // No explicit transaction pins the buffer, so an over-budget heap
        // writes its pages out rather than refusing the insert. Autocommit
        // statements and WAL replay both depend on this.
        assert!(fill_until_budget_trips(&mut heap, 5_000).is_none());
        assert!(budget.charged_pages() <= 8);
        assert_eq!(
            heap.scan()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            5_000
        );

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    /// A4: a write error partway through a flush must not consume the pages it
    /// never wrote. They stay buffered (and charged), so the retry that a
    /// checkpoint or `Drop` performs still has every mutation to write.
    #[test]
    fn failed_flush_keeps_the_unwritten_pages_buffered() {
        let (mut heap, path) = temp_heap("flush_write_error");
        let budget = Arc::new(DirtyPageBudget::default());
        heap.set_dirty_budget(Arc::clone(&budget));
        let schema = user_schema();

        // Enough rows to fill several pages, so a failure on one page leaves
        // others behind it in the buffer.
        for i in 0..2_000 {
            let row = vec![Value::Str(format!("user_{i:06}")), Value::Int(i as i64)];
            heap.insert(&encode_row(&schema, &row)).unwrap();
        }
        let buffered_before = heap.dirty_page_count();
        assert!(
            buffered_before > 2,
            "test needs several buffered pages, got {buffered_before}"
        );
        // Pick a page from the middle of the buffer so the flush has both
        // written pages behind it and unwritten pages ahead of it.
        let doomed = *heap
            .dirty_buffer
            .keys()
            .nth(buffered_before / 2)
            .expect("buffer has that many pages");

        HEAP_WRITE_FAILPOINT.with(|failpoint| failpoint.set(Some(doomed)));
        let err = heap
            .flush_all_dirty()
            .expect_err("the injected write failure must surface");
        assert!(err.to_string().contains("injected write failure"));

        // The failing page and everything after it are still in memory, and
        // still charged: losing the charge would let the buffer grow past the
        // budget by exactly the pages a failing disk keeps rejecting.
        assert!(
            heap.dirty_buffer.contains_key(&doomed),
            "the page whose write failed must stay buffered"
        );
        assert_eq!(budget.charged_pages(), heap.dirty_page_count());

        // The retry (what checkpoint and Drop do) writes everything, and every
        // row survives a reopen.
        heap.flush_all_dirty().unwrap();
        assert_eq!(heap.dirty_page_count(), 0);
        assert_eq!(budget.charged_pages(), 0);
        heap.flush().unwrap();
        drop(heap);

        let reopened = HeapFile::open(&path).unwrap();
        assert_eq!(
            reopened
                .scan()
                .collect::<std::io::Result<Vec<_>>>()
                .unwrap()
                .len(),
            2_000
        );
        drop(reopened);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn budget_accounting_returns_to_zero_after_flush() {
        let (mut heap, path) = temp_heap("dirty_budget_accounting");
        let budget = Arc::new(DirtyPageBudget::default());
        heap.set_dirty_budget(Arc::clone(&budget));

        assert!(fill_until_budget_trips(&mut heap, 2_000).is_none());
        assert!(budget.charged_pages() > 0, "inserts must charge the budget");
        assert_eq!(budget.charged_pages(), heap.dirty_page_count());

        heap.flush_all_dirty().unwrap();
        assert_eq!(budget.charged_pages(), 0);

        drop(heap);
        std::fs::remove_file(&path).ok();
    }

    /// Not a gate: a measurement, and the number the decision to verify page
    /// CRCs on the scan path rests on.
    ///
    /// ```text
    /// cargo test -p powdb-storage --lib mmap_scan_verification_cost \
    ///     -- --ignored --nocapture
    /// ```
    ///
    /// It walks the same mapped pages twice, once the way the scan path walks
    /// them and once with [`Page::verify_bytes`] in front, and interleaves the
    /// two so a machine that speeds up or slows down mid-run cannot favour
    /// either. Both loops consume the row bytes the same way, so the only
    /// difference between them is the CRC.
    #[test]
    #[ignore = "timing measurement, not a correctness gate"]
    fn mmap_scan_verification_cost() {
        use std::os::unix::io::AsRawFd;
        use std::time::Instant;

        let (mut heap, path) = temp_heap("verify_cost");
        let schema = user_schema();
        // ~120 bytes a row, so roughly 30 rows to a 4KB page.
        for i in 0..60_000i64 {
            let row = vec![
                Value::Str(format!("row_{i:08}_{}", "x".repeat(96))),
                Value::Int(i),
            ];
            heap.insert(&encode_row(&schema, &row)).unwrap();
        }
        heap.flush().unwrap();
        drop(heap);

        let heap = HeapFile::open(&path).unwrap();
        let num_pages = heap.disk.num_pages();
        let file_len = num_pages as usize * PAGE_SIZE;
        let fd = heap.disk.file_ref().as_raw_fd();
        // SAFETY: `fd` is a live descriptor for a file of at least `file_len`
        // bytes (`num_pages` pages), mapped read-only and private. The mapping
        // is unmapped below and never outlives `heap`.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                file_len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap failed");
        // SAFETY: the mmap above succeeded and covers `file_len` bytes.
        let mapped = unsafe { std::slice::from_raw_parts(ptr as *const u8, file_len) };

        // What a compiled predicate costs the memory system: one byte read per
        // cache line of the row. A callback that only sums `data.len()` reads
        // the slot directory and never the row, which makes the baseline about
        // twenty times faster than any real scan and the CRC look proportionally
        // worse than it is.
        #[inline]
        fn touch_row(data: &[u8]) -> usize {
            let mut acc = 0usize;
            let mut i = 0usize;
            while i < data.len() {
                acc += data[i] as usize;
                i += 64;
            }
            acc
        }

        let walk = |verify: bool| -> (u64, usize) {
            let mut sink = 0usize;
            let start = Instant::now();
            for page_id in 0..num_pages {
                let offset = page_id as usize * PAGE_SIZE;
                let page_bytes = &mapped[offset..offset + PAGE_SIZE];
                if verify {
                    crate::page::Page::verify_bytes(page_bytes).unwrap();
                }
                for (_slot, data) in iter_page_slots(page_bytes) {
                    sink += touch_row(data);
                }
            }
            (start.elapsed().as_nanos() as u64, sink)
        };

        // The production entry point, for scale: this is what a full-table
        // scan actually pays per page today, callback included.
        let production_scan = || -> u64 {
            let mut sink = 0usize;
            let start = Instant::now();
            heap.for_each_row(|_rid, data| sink += touch_row(data))
                .unwrap();
            let elapsed = start.elapsed().as_nanos() as u64;
            assert!(sink > 0, "the callback must actually read the rows");
            elapsed
        };

        // One warm pass of each so the page cache and the branch predictors
        // are in the same state for every measured pass.
        let (_, bytes_plain) = walk(false);
        let (_, bytes_verified) = walk(true);
        assert_eq!(
            bytes_plain, bytes_verified,
            "the two loops must read the same rows, or they are not comparable"
        );

        const PASSES: usize = 21;
        let mut plain = Vec::with_capacity(PASSES);
        let mut verified = Vec::with_capacity(PASSES);
        for _ in 0..PASSES {
            plain.push(walk(false).0);
            verified.push(walk(true).0);
        }
        plain.sort_unstable();
        verified.sort_unstable();
        let median_plain = plain[PASSES / 2];
        let median_verified = verified[PASSES / 2];

        let per_page_plain = median_plain as f64 / f64::from(num_pages);
        let per_page_verified = median_verified as f64 / f64::from(num_pages);
        println!("pages: {num_pages}, row bytes per pass: {bytes_plain}");
        println!(
            "scan without verification: {median_plain} ns median, {per_page_plain:.1} ns/page"
        );
        println!(
            "scan with    verification: {median_verified} ns median, {per_page_verified:.1} ns/page"
        );
        println!(
            "marginal cost of verifying: {:.1} ns/page, {:+.1}%",
            per_page_verified - per_page_plain,
            (median_verified as f64 / median_plain as f64 - 1.0) * 100.0
        );
        println!("plain    passes (ns): {plain:?}");
        println!("verified passes (ns): {verified:?}");

        let mut production = Vec::with_capacity(PASSES);
        for _ in 0..PASSES {
            production.push(production_scan());
        }
        production.sort_unstable();
        let median_production = production[PASSES / 2];
        let per_page_production = median_production as f64 / f64::from(num_pages);
        println!(
            "HeapFile::for_each_row as shipped: {median_production} ns median, \
             {per_page_production:.1} ns/page"
        );
        println!(
            "verification against that baseline: {:+.1}%",
            (per_page_verified - per_page_plain) / per_page_production * 100.0
        );

        // SAFETY: `ptr` and `file_len` come from the successful mmap above.
        unsafe {
            libc::munmap(ptr, file_len);
        }
        drop(heap);
        std::fs::remove_file(&path).ok();
    }
}
