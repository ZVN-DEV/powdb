pub const PAGE_SIZE: usize = 4096;
/// Page header layout (20 bytes):
///   [0..4]   page_id (u32)
///   `[4]`      page_type (u8)
///   `[5]`      flags (u8) — bit 0 (`FLAG_HAS_CHECKSUM`) marks a page written
///                         in the checksummed format. Pages written by older
///                         builds have this bit clear and are read without
///                         CRC verification (validate-if-present).
///   [6..8]   free_start (u16)
///   [8..16]  lsn (u64) — log sequence number of the last WAL record
///                         applied to this page. Used for idempotent
///                         WAL replay: records with LSN <= page LSN
///                         are skipped.
///   [16..20] crc32 (u32) — CRC32 (crc32fast) of the entire 4KB page with
///                          these 4 bytes treated as zero. Present only when
///                          `FLAG_HAS_CHECKSUM` is set. WS3.
pub const PAGE_HEADER_SIZE: usize = 20;
/// The pre-WS3 header size. Pages written by older builds packed row data
/// starting at byte 16 (no CRC field), so the lower bound for a valid slot
/// offset is 16, not 20 — otherwise backward-compat reads of legacy pages
/// would reject rows living in `[16..20]`. New pages reserve `[16..20]` for
/// the CRC and start data at `PAGE_HEADER_SIZE` (20).
const LEGACY_HEADER_SIZE: usize = 16;
const SLOT_COUNT_SIZE: usize = 2; // u16 at bottom of page
/// Bytes one slot-directory entry costs: a u16 offset plus a u16 length.
/// A row therefore consumes `row.len() + SLOT_ENTRY_SIZE` of a page.
pub const SLOT_ENTRY_SIZE: usize = 4;
const DELETED_MARKER: u16 = 0xFFFF;

/// Maximum encoded row size that can ever fit in a single page: a fresh
/// empty page minus the slot-count word and the row's own slot entry.
/// Anything larger must be rejected at the heap boundary as a clean
/// `StorageError::RowTooLarge` — with `panic = "abort"` in release builds,
/// a panicking insert path would otherwise kill the whole server process
/// (remote DoS via one oversized `insert`).
pub const MAX_ROW_DATA_SIZE: usize =
    PAGE_SIZE - PAGE_HEADER_SIZE - SLOT_COUNT_SIZE - SLOT_ENTRY_SIZE;

/// The most slot-directory entries a 4KB page can physically hold: the whole
/// page below the legacy header, minus the slot-count word, divided by the
/// entry size. A page written by this engine can never exceed it (every row
/// costs at least one entry plus its own bytes).
///
/// A corrupt or bit-rotted `slot_count` word can, though: it is two raw bytes
/// at the bottom of the page and is read before any bounds check. Clamping
/// every read of it to this ceiling is what keeps the slot-entry offset
/// computation (`PAGE_SIZE - SLOT_COUNT_SIZE - (i + 1) * SLOT_ENTRY_SIZE`)
/// from underflowing into a ~2^64 slice index, which in a release build with
/// `panic = "abort"` is a process kill rather than an error.
const MAX_SLOT_COUNT: u16 =
    ((PAGE_SIZE - LEGACY_HEADER_SIZE - SLOT_COUNT_SIZE) / SLOT_ENTRY_SIZE) as u16;

/// Overflow-page chunk header (door D3). An overflow page carries the
/// standard 20-byte page header (type=Overflow, checksum flag + LSN for
/// idempotent replay), then this 8-byte chunk header, then the payload:
///
/// ```text
/// offset size field
/// 20     4    next_page   u32   next chunk, OVERFLOW_CHAIN_END = end of chain
/// 24     2    chunk_len   u16
/// 26     2    reserved
/// 28     4068 payload
/// ```
const OVF_NEXT_OFFSET: usize = PAGE_HEADER_SIZE; // 20
const OVF_CHUNK_LEN_OFFSET: usize = PAGE_HEADER_SIZE + 4; // 24
/// Byte offset of the overflow payload region.
pub const OVF_PAYLOAD_OFFSET: usize = PAGE_HEADER_SIZE + 8; // 28
/// Maximum bytes of value payload a single overflow page holds.
pub const OVERFLOW_PAYLOAD_CAP: usize = PAGE_SIZE - OVF_PAYLOAD_OFFSET; // 4068
/// Sentinel `next_page` marking the last chunk of an overflow chain.
pub const OVERFLOW_CHAIN_END: u32 = u32::MAX;

/// Byte range holding the page CRC32 (WS3). Lives just after the legacy
/// 16-byte header so the slot directory at the bottom of the page is
/// untouched — old and new pages share the same slot/slot_count layout,
/// which keeps the mmap fast paths in heap.rs format-agnostic.
const CRC_OFFSET: usize = 16;
const CRC_SIZE: usize = 4;

/// `flags` bit 0: set when the page carries a CRC32 in `[CRC_OFFSET..]`.
/// Pre-WS3 files have this clear; their pages are read without verification.
const FLAG_HAS_CHECKSUM: u8 = 0b0000_0001;
const PAGE_VERSION_SHIFT: u8 = 4;
const PAGE_VERSION_MASK: u8 = 0b1111_0000;
pub const PAGE_FORMAT_VERSION: u8 = 1;

#[inline]
fn encode_page_version(version: u8) -> u8 {
    version << PAGE_VERSION_SHIFT
}

#[inline]
pub fn page_format_version_from_flags(flags: u8) -> crate::error::Result<u8> {
    let version = (flags & PAGE_VERSION_MASK) >> PAGE_VERSION_SHIFT;
    if version > PAGE_FORMAT_VERSION {
        return Err(crate::error::StorageError::PageCorrupt(format!(
            "unsupported page format version: {version}"
        )));
    }
    Ok(version)
}

/// Where an update's new bytes would land relative to the row's current slot.
/// Returned by [`Page::update_fit`] and [`crate::heap::HeapFile::update_fit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateFit {
    /// The row is live and the new bytes fit on its current page, so the row
    /// keeps its RowId.
    InPlace,
    /// The row is live but the new bytes do not fit, so the heap relocates it
    /// with delete + insert and hands back a different RowId.
    Relocates,
    /// No live row at that slot (out of range, or already deleted).
    Missing,
}

/// What [`Page::place_at_slot`] did with a row it was asked to put at one
/// exact slot index. WAL replay is the only caller that places rows this way,
/// and it has to be able to tell "already there" apart from "something else is
/// there": treating the second as the first silently dropped a committed row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotPlacement {
    /// The row now occupies the slot.
    Placed,
    /// The slot already held exactly these bytes. Nothing changed.
    AlreadyPresent,
    /// The slot already exists and holds different bytes, or is deleted.
    /// Nothing changed. For replay this means the page does not match the log.
    Conflict,
    /// The slot is free, but the row (plus any gap-bridging slot entries) does
    /// not fit the page's contiguous free space. Nothing changed. Compacting
    /// the page may make room.
    NoRoom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PageType {
    Data = 1,
    Index = 2,
    Overflow = 3,
    Wal = 4,
    Meta = 5,
}

impl PageType {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(PageType::Data),
            2 => Some(PageType::Index),
            3 => Some(PageType::Overflow),
            4 => Some(PageType::Wal),
            5 => Some(PageType::Meta),
            _ => None,
        }
    }
}

/// A 4KB page with header, row data growing down, slot directory growing up.
///
/// Layout:
///   [0..4]         page_id (u32)
///   `[4]`            page_type (u8)
///   `[5]`            flags (u8)
///   [6..8]         free_start (u16)
///   [8..16]        lsn (u64)
///   [16..free_start] Row data (grows downward from header)
///   [free_start..dir_bottom] Free space
///   [dir_bottom..4094] Slot directory (grows upward): each entry is offset(u16) + length(u16)
///   [4094..4096]  slot_count(u16)
#[derive(Clone)]
pub struct Page {
    data: [u8; PAGE_SIZE],
}

impl Page {
    /// Create a fresh empty page in the checksummed (WS3) format.
    pub fn new(page_id: u32, page_type: PageType) -> Self {
        let mut data = [0u8; PAGE_SIZE];
        data[0..4].copy_from_slice(&page_id.to_le_bytes());
        data[4] = page_type as u8;
        // flags: checksum + page format version. Row data starts after the
        // full header (which includes the 4-byte CRC field). The CRC bytes
        // [16..20] are reserved and never hold row data on a checksummed page.
        data[5] = FLAG_HAS_CHECKSUM | encode_page_version(PAGE_FORMAT_VERSION);
        let free_start = PAGE_HEADER_SIZE as u16;
        data[6..8].copy_from_slice(&free_start.to_le_bytes());
        // slot_count = 0 (unchanged location: very bottom of page)
        data[PAGE_SIZE - 2..PAGE_SIZE].copy_from_slice(&0u16.to_le_bytes());
        Page { data }
    }

    /// Construct a page from raw bytes without CRC verification. Retained
    /// for callers on paths that have already validated (or intentionally
    /// skip) the checksum — e.g. WAL replay reconstructing pages, or the
    /// zero-copy mmap scan which slices `iter_page_slots` directly. Disk
    /// reads on the heap go through `from_bytes_verified` instead.
    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() != PAGE_SIZE {
            return None;
        }
        if page_format_version_from_flags(buf[5]).is_err() {
            return None;
        }
        let mut data = [0u8; PAGE_SIZE];
        data.copy_from_slice(buf);
        Some(Page { data })
    }

    /// Construct a page from raw bytes, verifying the CRC32 if the page was
    /// written in the checksummed format (validate-if-present). Pages from
    /// pre-WS3 files (flag clear) are accepted without verification so old
    /// data files still open. Returns `PageCorrupt` on a CRC mismatch.
    pub fn from_bytes_verified(buf: &[u8]) -> crate::error::Result<Self> {
        Self::verify_bytes(buf)?;
        let mut data = [0u8; PAGE_SIZE];
        data.copy_from_slice(buf);
        Ok(Page { data })
    }

    /// [`Self::from_bytes_verified`]'s gate, without the copy.
    ///
    /// Split out for the scan path, which reads mapped bytes zero-copy: making
    /// it verify through `from_bytes_verified` would have added a 4KB memcpy
    /// per page to buy a check that costs less than the copy does. Same
    /// refusals, same messages, no `Page`.
    ///
    /// Validate-if-present: a page written before checksums shipped carries no
    /// CRC and passes here, exactly as it does through `from_bytes_verified`.
    pub fn verify_bytes(buf: &[u8]) -> crate::error::Result<()> {
        if buf.len() != PAGE_SIZE {
            return Err(crate::error::StorageError::PageCorrupt(format!(
                "page buffer is {} bytes, expected {PAGE_SIZE}",
                buf.len()
            )));
        }
        page_format_version_from_flags(buf[5])?;
        // Validate-if-present: only pages stamped with FLAG_HAS_CHECKSUM
        // carry a CRC. Older pages are trusted (no checksum to check).
        if buf[5] & FLAG_HAS_CHECKSUM != 0 {
            let stored = u32::from_le_bytes(
                buf[CRC_OFFSET..CRC_OFFSET + CRC_SIZE]
                    .try_into()
                    .expect("4-byte CRC slice"),
            );
            let actual = checksum_with_crc_zeroed(buf);
            if stored != actual {
                let page_id = u32::from_le_bytes(buf[0..4].try_into().expect("4-byte page_id"));
                return Err(crate::error::StorageError::PageCorrupt(format!(
                    "page {page_id} CRC32 mismatch: stored {stored:#010x}, computed {actual:#010x}"
                )));
            }
        }
        Ok(())
    }

    /// [`Self::verify_bytes`] for a caller-owned mutable 4KB page buffer.
    ///
    /// Temporarily zeroes `[CRC_OFFSET..CRC_OFFSET + CRC_SIZE]` in place, runs
    /// a single `crc32fast::hash(buf)` call over the full 4096-byte page (so
    /// SIMD CRC32 processes one aligned 4KB slice with zero scalar head/tail
    /// splits), and restores the original CRC bytes before returning. Produces
    /// the exact same result and error text as [`Self::verify_bytes`].
    #[inline]
    pub fn verify_bytes_mut(buf: &mut [u8; PAGE_SIZE]) -> crate::error::Result<()> {
        page_format_version_from_flags(buf[5])?;
        if buf[5] & FLAG_HAS_CHECKSUM != 0 {
            let stored_bytes: [u8; CRC_SIZE] = buf[CRC_OFFSET..CRC_OFFSET + CRC_SIZE]
                .try_into()
                .expect("4-byte CRC slice");
            let stored = u32::from_le_bytes(stored_bytes);
            buf[CRC_OFFSET..CRC_OFFSET + CRC_SIZE].copy_from_slice(&[0u8; CRC_SIZE]);
            let actual = crc32fast::hash(buf);
            buf[CRC_OFFSET..CRC_OFFSET + CRC_SIZE].copy_from_slice(&stored_bytes);
            if stored != actual {
                let page_id = u32::from_le_bytes(buf[0..4].try_into().expect("4-byte page_id"));
                return Err(crate::error::StorageError::PageCorrupt(format!(
                    "page {page_id} CRC32 mismatch: stored {stored:#010x}, computed {actual:#010x}"
                )));
            }
        }
        Ok(())
    }

    /// Whether this page carries a CRC32. Pages written before checksums
    /// shipped do not, which is why [`Self::from_bytes_verified`] cannot
    /// refuse them outright.
    pub fn has_checksum(&self) -> bool {
        self.data[5] & FLAG_HAS_CHECKSUM != 0
    }

    /// Compute the page CRC32 and write it into the header. Must be called
    /// immediately before the page is written back to disk so the stored
    /// CRC matches the final byte image. Idempotent: zeroes the CRC field
    /// before hashing so re-stamping a page yields a stable value.
    ///
    /// WS3: stamping happens on the *flush* path (once per dirty page),
    /// not per row insert/update, to keep the write-path regression small.
    pub fn stamp_checksum(&mut self) {
        self.data[5] |= FLAG_HAS_CHECKSUM | encode_page_version(PAGE_FORMAT_VERSION);
        let crc = checksum_with_crc_zeroed(&self.data);
        self.data[CRC_OFFSET..CRC_OFFSET + CRC_SIZE].copy_from_slice(&crc.to_le_bytes());
    }

    pub fn as_bytes(&self) -> &[u8; PAGE_SIZE] {
        &self.data
    }

    pub fn page_id(&self) -> u32 {
        // Infallible: slice is exactly 4 bytes from a fixed-size array.
        u32::from_le_bytes(self.data[0..4].try_into().expect("page_id: 4-byte slice"))
    }

    /// Returns the page type, or `None` if the type byte is invalid
    /// (e.g. from a corrupted or uninitialized page).
    pub fn page_type(&self) -> Option<PageType> {
        PageType::from_u8(self.data[4])
    }

    /// Log sequence number of the most recent WAL record applied to this
    /// page. Zero on a freshly allocated page. Used by idempotent WAL
    /// replay to skip records that have already been applied.
    pub fn lsn(&self) -> u64 {
        // SAFETY: slice is exactly 8 bytes, try_into is infallible.
        u64::from_le_bytes(self.data[8..16].try_into().expect("8-byte slice"))
    }

    /// Update the page's LSN. Should be called after applying a WAL
    /// record so replay can skip it next time.
    pub fn set_lsn(&mut self, lsn: u64) {
        self.data[8..16].copy_from_slice(&lsn.to_le_bytes());
    }

    fn free_start(&self) -> u16 {
        // Infallible: slice is exactly 2 bytes from a fixed-size array.
        u16::from_le_bytes(
            self.data[6..8]
                .try_into()
                .expect("free_start: 2-byte slice"),
        )
    }

    fn set_free_start(&mut self, v: u16) {
        self.data[6..8].copy_from_slice(&v.to_le_bytes());
    }

    /// Number of slot-directory entries on this page, clamped to what the page
    /// can physically hold ([`MAX_SLOT_COUNT`]). The clamp is a no-op for every
    /// page this engine writes and turns a corrupt count into a bounded walk
    /// instead of an out-of-range slot-entry offset.
    pub fn slot_count(&self) -> u16 {
        // Infallible: slice is exactly 2 bytes from a fixed-size array.
        let raw = u16::from_le_bytes(
            self.data[PAGE_SIZE - 2..PAGE_SIZE]
                .try_into()
                .expect("slot_count: 2-byte slice"),
        );
        raw.min(MAX_SLOT_COUNT)
    }

    fn set_slot_count(&mut self, v: u16) {
        self.data[PAGE_SIZE - 2..PAGE_SIZE].copy_from_slice(&v.to_le_bytes());
    }

    /// Byte offset where slot entry `i` starts in the page.
    /// Slot directory grows upward from the bottom (before slot_count).
    fn slot_entry_offset(&self, i: u16) -> usize {
        let required = (i as usize + 1) * SLOT_ENTRY_SIZE + SLOT_COUNT_SIZE;
        assert!(
            required <= PAGE_SIZE,
            "slot index {i} exceeds page capacity (need {required} bytes, page is {PAGE_SIZE})"
        );
        PAGE_SIZE - SLOT_COUNT_SIZE - ((i as usize + 1) * SLOT_ENTRY_SIZE)
    }

    fn read_slot_entry(&self, i: u16) -> (u16, u16) {
        let off = self.slot_entry_offset(i);
        // Infallible: slices are exactly 2 bytes each from a fixed-size array.
        let offset = u16::from_le_bytes(
            self.data[off..off + 2]
                .try_into()
                .expect("slot offset: 2-byte slice"),
        );
        let length = u16::from_le_bytes(
            self.data[off + 2..off + 4]
                .try_into()
                .expect("slot length: 2-byte slice"),
        );
        (offset, length)
    }

    fn write_slot_entry(&mut self, i: u16, offset: u16, length: u16) {
        let off = self.slot_entry_offset(i);
        self.data[off..off + 2].copy_from_slice(&offset.to_le_bytes());
        self.data[off + 2..off + 4].copy_from_slice(&length.to_le_bytes());
    }

    /// Available free space for new data + a new slot entry.
    pub fn free_space(&self) -> usize {
        let data_end = self.free_start() as usize;
        let dir_start = if self.slot_count() == 0 {
            PAGE_SIZE - SLOT_COUNT_SIZE
        } else {
            self.slot_entry_offset(self.slot_count() - 1)
        };
        dir_start.saturating_sub(data_end)
    }

    /// Insert data into the page. Returns slot index, or None if not enough space.
    pub fn insert(&mut self, row_data: &[u8]) -> Option<u16> {
        let needed = row_data.len() + SLOT_ENTRY_SIZE;
        if needed > self.free_space() {
            return None;
        }
        let slot_idx = self.slot_count();
        let offset = self.free_start();

        // Write row data
        let start = offset as usize;
        let end = start + row_data.len();
        self.data[start..end].copy_from_slice(row_data);

        // Write slot entry
        self.write_slot_entry(slot_idx, offset, row_data.len() as u16);

        // Update header
        self.set_free_start(end as u16);
        self.set_slot_count(slot_idx + 1);

        Some(slot_idx)
    }

    /// True if this page's header is uninitialised — a zero page produced by
    /// `DiskManager::allocate_page`'s file extension that was never written
    /// with a valid layout (its `free_start` reads 0 instead of
    /// `PAGE_HEADER_SIZE`). WAL replay uses this to detect and re-initialise
    /// such a page before placing a row on it. A valid page — empty or with a
    /// persisted prefix — always has `free_start >= PAGE_HEADER_SIZE`.
    pub fn is_blank(&self) -> bool {
        (self.free_start() as usize) < PAGE_HEADER_SIZE
    }

    /// Place `row_data` so it occupies exactly slot index `slot`. Used only
    /// by WAL replay to reconstruct the original RowId layout deterministically
    /// (the normal `insert` self-assigns the next slot, which can diverge from
    /// the logged RowId after a partial-flush crash and orphan later
    /// Update/Delete records).
    ///
    /// Returns `true` only when the slot ends up holding exactly `row_data`:
    /// either it was placed, or the slot already held those same bytes. It
    /// returns `false` both when the row does not fit and when the slot
    /// already exists with different bytes or is deleted. Use
    /// `place_at_slot` to tell those apart.
    ///
    /// An existing slot used to answer `true` whatever it held. WAL replay
    /// then reported a committed row as placed when a different row was
    /// sitting in its slot, and the row was lost (ENG-9339).
    pub fn insert_at_slot(&mut self, slot: u16, row_data: &[u8]) -> bool {
        matches!(
            self.place_at_slot(slot, row_data),
            SlotPlacement::Placed | SlotPlacement::AlreadyPresent
        )
    }

    /// Place `row_data` at exactly slot index `slot`, and say what happened.
    ///
    /// - `slot < slot_count`: the slot already exists. If it holds exactly
    ///   `row_data` this is an idempotent no-op ([`SlotPlacement::AlreadyPresent`]).
    ///   Any other content, a tombstone included, is
    ///   [`SlotPlacement::Conflict`] and nothing changes: the page does not
    ///   match the record that is being replayed onto it.
    /// - `slot == slot_count`: append, identical to `insert`.
    /// - `slot > slot_count`: bridge the gap with tombstone (deleted) slot
    ///   entries so the directory indices line up, then append the row. Gaps
    ///   are not expected under prefix-persistence but are handled so a
    ///   surprising log can never silently shift RowIds.
    ///
    /// [`SlotPlacement::NoRoom`] if the row plus any required slot entries
    /// do not fit the contiguous free space.
    pub(crate) fn place_at_slot(&mut self, slot: u16, row_data: &[u8]) -> SlotPlacement {
        let sc = self.slot_count();
        if slot < sc {
            return if self.get(slot) == Some(row_data) {
                SlotPlacement::AlreadyPresent
            } else {
                SlotPlacement::Conflict
            };
        }
        // Slot entries needed: one tombstone per gap slot in [sc, slot), plus
        // the row's own entry at `slot`.
        let new_entries = (slot - sc) as usize + 1;
        let needed = row_data.len() + SLOT_ENTRY_SIZE * new_entries;
        if needed > self.free_space() {
            return SlotPlacement::NoRoom;
        }
        // Bridge the gap with tombstones (offset 0, length = DELETED_MARKER).
        while self.slot_count() < slot {
            let idx = self.slot_count();
            self.write_slot_entry(idx, 0, DELETED_MARKER);
            self.set_slot_count(idx + 1);
        }
        // Append the row at `slot` (== current slot_count).
        let idx = self.slot_count();
        let offset = self.free_start();
        let start = offset as usize;
        let end = start + row_data.len();
        self.data[start..end].copy_from_slice(row_data);
        self.write_slot_entry(idx, offset, row_data.len() as u16);
        self.set_free_start(end as u16);
        self.set_slot_count(idx + 1);
        SlotPlacement::Placed
    }

    /// Read data at slot index. Returns None if slot is deleted or out of range.
    pub fn get(&self, slot: u16) -> Option<&[u8]> {
        if slot >= self.slot_count() {
            return None;
        }
        let (offset, length) = self.read_slot_entry(slot);
        if length == DELETED_MARKER {
            return None;
        }
        let (start, end) = slot_data_range(offset, length)?;
        Some(&self.data[start..end])
    }

    /// Mutable view into an existing slot's raw bytes. The returned slice is
    /// exactly as long as the current row encoding — the caller MUST NOT
    /// resize it. Used by fixed-size column update fast paths that patch a
    /// field in place without re-encoding the whole row.
    ///
    /// The old update path went through decode_row +
    /// `Vec<Value>` allocation + encode_row_into + page.update, even when the
    /// change was a single 8-byte int. This primitive lets the executor skip
    /// all of that by writing the new bytes directly into the page.
    #[inline]
    pub fn slot_bytes_mut(&mut self, slot: u16) -> Option<&mut [u8]> {
        if slot >= self.slot_count() {
            return None;
        }
        let (offset, length) = self.read_slot_entry(slot);
        if length == DELETED_MARKER {
            return None;
        }
        let (start, end) = slot_data_range(offset, length)?;
        Some(&mut self.data[start..end])
    }

    /// Shrink an existing slot's recorded length. The caller has already
    /// written the new bytes into the first `new_len` bytes of the slot —
    /// this call only updates the slot-directory entry. Returns `false` if
    /// the slot is deleted, out of range, or `new_len` > current length
    /// (growth is not supported by this primitive).
    ///
    /// Mission C Phase 10: backs the var-column in-place update fast path.
    /// For `update { status := "senior" }` over a 50K-row filter, the old
    /// values cycle through "active"/"inactive"/"pending" (≥ 6 bytes) and
    /// the new value is 6 bytes — every row shrinks or matches, so we can
    /// patch the slot bytes directly and then truncate via this method
    /// instead of re-encoding the whole row.
    #[inline]
    pub fn shrink_slot(&mut self, slot: u16, new_len: u16) -> bool {
        if slot >= self.slot_count() {
            return false;
        }
        let (offset, old_length) = self.read_slot_entry(slot);
        if old_length == DELETED_MARKER {
            return false;
        }
        if new_len > old_length {
            return false;
        }
        self.write_slot_entry(slot, offset, new_len);
        true
    }

    /// Bytes in the data area that belong to deleted slots, or to rows an
    /// [`Self::update`] moved to the end of the page. [`Self::compact`]
    /// turns exactly this many bytes back into [`Self::free_space`].
    pub fn dead_space(&self) -> usize {
        let mut live = 0usize;
        for i in 0..self.slot_count() {
            let (_, length) = self.read_slot_entry(i);
            if length != DELETED_MARKER {
                live += length as usize;
            }
        }
        (self.free_start() as usize).saturating_sub(PAGE_HEADER_SIZE + live)
    }

    /// Slide every live row down to the front of the data area, reclaiming
    /// the bytes left behind by deletes and relocating updates.
    ///
    /// Slot indices are preserved, tombstones included, so every `RowId`
    /// already handed out stays valid. Rows are moved in offset order, which
    /// is not slot order once an update has relocated a row.
    ///
    /// Returns `false`, having changed nothing, when a live slot points
    /// outside the page: bit rot or a bad restore in the slot directory
    /// leaves no safe place to slide that row to. The dead space such a page
    /// reports is unreclaimable, and a caller that keeps offering the page for
    /// new rows on the strength of it never makes progress, so the answer has
    /// to reach the caller rather than being a silent early return.
    #[must_use]
    pub fn compact(&mut self) -> bool {
        let count = self.slot_count();
        let mut live: Vec<(u16, u16, u16)> = Vec::with_capacity(count as usize);
        for slot in 0..count {
            let (offset, length) = self.read_slot_entry(slot);
            if length == DELETED_MARKER {
                continue;
            }
            let start = offset as usize;
            let end = start + length as usize;
            if start < PAGE_HEADER_SIZE || end > PAGE_SIZE {
                return false;
            }
            live.push((offset, length, slot));
        }
        live.sort_unstable_by_key(|(offset, _, _)| *offset);
        let mut cursor = PAGE_HEADER_SIZE;
        for (offset, length, slot) in live {
            let start = offset as usize;
            if start != cursor {
                self.data
                    .copy_within(start..start + length as usize, cursor);
                self.write_slot_entry(slot, cursor as u16, length);
            }
            cursor += length as usize;
        }
        self.set_free_start(cursor as u16);
        true
    }

    /// Mark a slot as deleted. Does not reclaim space on its own; the space
    /// comes back when [`Self::compact`] runs.
    pub fn delete(&mut self, slot: u16) {
        if slot < self.slot_count() {
            let (offset, _) = self.read_slot_entry(slot);
            self.write_slot_entry(slot, offset, DELETED_MARKER);
        }
    }

    /// Where an update of `slot` to `row_len` bytes would land, decided without
    /// mutating anything. [`Self::update`] gates on this exact answer, so a
    /// caller that has to commit to a plan *before* the mutation (the WAL
    /// write-ahead path, which needs a different record shape for a relocating
    /// update than for an in-place one) cannot drift from what the mutation
    /// then does.
    pub fn update_fit(&self, slot: u16, row_len: usize) -> UpdateFit {
        if slot >= self.slot_count() {
            return UpdateFit::Missing;
        }
        let (_, old_length) = self.read_slot_entry(slot);
        if old_length == DELETED_MARKER {
            return UpdateFit::Missing;
        }
        if row_len <= old_length as usize || row_len <= self.free_space() {
            UpdateFit::InPlace
        } else {
            UpdateFit::Relocates
        }
    }

    /// Update data in a slot in place if it fits, otherwise append at free_start.
    pub fn update(&mut self, slot: u16, row_data: &[u8]) -> bool {
        if self.update_fit(slot, row_data.len()) != UpdateFit::InPlace {
            return false;
        }
        let (offset, old_length) = self.read_slot_entry(slot);
        if row_data.len() <= old_length as usize {
            let start = offset as usize;
            self.data[start..start + row_data.len()].copy_from_slice(row_data);
            self.write_slot_entry(slot, offset, row_data.len() as u16);
            true
        } else {
            // Need more space, append at free_start. `update_fit` above
            // already proved the row fits there.
            let new_offset = self.free_start();
            let start = new_offset as usize;
            self.data[start..start + row_data.len()].copy_from_slice(row_data);
            self.write_slot_entry(slot, new_offset, row_data.len() as u16);
            self.set_free_start((start + row_data.len()) as u16);
            true
        }
    }

    /// Iterate over all live (non-deleted) slots. Returns (slot_index, data).
    /// Overflow-chain pages have no slot directory (the bottom-of-page word is
    /// value payload, not a slot count), so they yield nothing here.
    pub fn iter(&self) -> impl Iterator<Item = (u16, &[u8])> {
        let count = if self.is_overflow() {
            0
        } else {
            self.slot_count()
        };
        (0..count).filter_map(move |i| self.get(i).map(|data| (i, data)))
    }

    /// Create a fresh overflow-chain page (door D3). The slot directory is
    /// unused on overflow pages; the chunk header + payload live in the
    /// region [20..4096].
    pub fn new_overflow(page_id: u32) -> Self {
        Page::new(page_id, PageType::Overflow)
    }

    /// True if this page is typed as an overflow-chain page.
    #[inline]
    pub fn is_overflow(&self) -> bool {
        self.data[4] == PageType::Overflow as u8
    }

    /// Write a single chunk into this overflow page: `next_page` links to the
    /// following chunk (`OVERFLOW_CHAIN_END` for the tail) and `chunk` is the
    /// payload (must be <= `OVERFLOW_PAYLOAD_CAP`).
    pub fn set_overflow_chunk(&mut self, next_page: u32, chunk: &[u8]) {
        debug_assert!(chunk.len() <= OVERFLOW_PAYLOAD_CAP);
        self.data[4] = PageType::Overflow as u8;
        self.data[OVF_NEXT_OFFSET..OVF_NEXT_OFFSET + 4].copy_from_slice(&next_page.to_le_bytes());
        self.data[OVF_CHUNK_LEN_OFFSET..OVF_CHUNK_LEN_OFFSET + 2]
            .copy_from_slice(&(chunk.len() as u16).to_le_bytes());
        // reserved u16 at [26..28] stays zeroed.
        let start = OVF_PAYLOAD_OFFSET;
        self.data[start..start + chunk.len()].copy_from_slice(chunk);
        // Zero any stale tail of the payload region so re-used pages carry no
        // ghost bytes past chunk_len.
        for b in &mut self.data[start + chunk.len()..PAGE_SIZE] {
            *b = 0;
        }
    }

    /// The next chunk's page id (`OVERFLOW_CHAIN_END` if this is the tail).
    #[inline]
    pub fn overflow_next(&self) -> u32 {
        overflow_next_from_bytes(&self.data)
    }

    /// This overflow page's payload slice (`chunk_len` bytes).
    #[inline]
    pub fn overflow_chunk(&self) -> &[u8] {
        overflow_chunk_from_bytes(&self.data)
    }
}

/// Read an overflow page's `next_page` link from a raw page-sized slice
/// (mmap / replay buffer), without constructing a `Page`.
#[inline]
pub fn overflow_next_from_bytes(page_bytes: &[u8]) -> u32 {
    u32::from_le_bytes(
        page_bytes[OVF_NEXT_OFFSET..OVF_NEXT_OFFSET + 4]
            .try_into()
            .expect("4-byte next_page"),
    )
}

/// Read an overflow page's payload slice from a raw page-sized slice. The
/// returned length is clamped to `OVERFLOW_PAYLOAD_CAP` so a corrupt
/// `chunk_len` can never produce an out-of-bounds slice.
#[inline]
pub fn overflow_chunk_from_bytes(page_bytes: &[u8]) -> &[u8] {
    let chunk_len = u16::from_le_bytes(
        page_bytes[OVF_CHUNK_LEN_OFFSET..OVF_CHUNK_LEN_OFFSET + 2]
            .try_into()
            .expect("2-byte chunk_len"),
    ) as usize;
    let len = chunk_len.min(OVERFLOW_PAYLOAD_CAP);
    &page_bytes[OVF_PAYLOAD_OFFSET..OVF_PAYLOAD_OFFSET + len]
}

/// Iterate live slots directly from a page-sized byte slice without copying.
/// Used by mmap-based scans to avoid the 4KB memcpy in `Page::from_bytes`.
///
/// Mission F: `#[inline]` so the slot-walking closure can fold into the
/// `for_each_row` mmap loop in heap.rs. With LTO this becomes a tight loop
/// over `entry_off` with no function call per slot.
/// Read the LSN from a page-sized byte slice without constructing a `Page`.
/// Used by WAL replay to check whether a record has already been applied.
/// CRC32 (crc32fast) over a full 4KB page image, treating the 4-byte CRC
/// field as zero. Used both to stamp a page on write-back and to verify it
/// on read — the "with CRC zeroed" convention means the same input bytes
/// produce the same hash regardless of any stale CRC already present.
#[inline]
fn checksum_with_crc_zeroed(page_bytes: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    // Hash everything before the CRC field, four zero bytes in its place,
    // then everything after — no allocation, no full-page copy.
    hasher.update(&page_bytes[..CRC_OFFSET]);
    hasher.update(&[0u8; CRC_SIZE]);
    hasher.update(&page_bytes[CRC_OFFSET + CRC_SIZE..]);
    hasher.finalize()
}

/// Byte range of a slot's row data, or `None` when the recorded
/// offset/length pair cannot describe a region inside the page.
///
/// `offset` and `length` are raw u16s read from the slot directory, so a
/// corrupt entry can describe a range ending at ~131k against a 4096-byte
/// page. Slicing that panics, and with `panic = "abort"` in release builds a
/// panic on a read path is a process kill. The lower bound is the *legacy*
/// header size so pre-WS3 pages (row data from byte 16) still read.
#[inline]
fn slot_data_range(offset: u16, length: u16) -> Option<(usize, usize)> {
    let start = offset as usize;
    let end = start.checked_add(length as usize)?;
    if start < LEGACY_HEADER_SIZE || end > PAGE_SIZE {
        return None;
    }
    Some((start, end))
}

/// Byte offset of slot-directory entry `i`, or `None` if the entry would sit
/// outside the page. Mirrors `Page::slot_entry_offset` for the raw-slice
/// (mmap / zero-copy) paths, minus the panic.
#[inline]
pub fn slot_entry_offset_checked(i: u16) -> Option<usize> {
    let from_bottom = (i as usize).checked_add(1)?.checked_mul(SLOT_ENTRY_SIZE)?;
    let entry_off = PAGE_SIZE
        .checked_sub(SLOT_COUNT_SIZE)?
        .checked_sub(from_bottom)?;
    if entry_off < LEGACY_HEADER_SIZE {
        return None;
    }
    Some(entry_off)
}

/// Read slot entry `i` (offset, length) from a raw page-sized slice, or
/// `None` if the entry lies outside the page.
#[inline]
pub fn read_slot_entry_from_bytes(page_bytes: &[u8], i: u16) -> Option<(u16, u16)> {
    let entry_off = slot_entry_offset_checked(i)?;
    // Infallible: `slot_entry_offset_checked` guarantees 4 bytes remain.
    let offset = u16::from_le_bytes(
        page_bytes[entry_off..entry_off + 2]
            .try_into()
            .expect("slot offset: 2-byte slice"),
    );
    let length = u16::from_le_bytes(
        page_bytes[entry_off + 2..entry_off + 4]
            .try_into()
            .expect("slot length: 2-byte slice"),
    );
    Some((offset, length))
}

/// Row bytes for slot `i` in a raw page-sized slice, or `None` if the slot is
/// deleted, out of range, or describes a region outside the page.
#[inline]
pub fn slot_bytes_from_page(page_bytes: &[u8], i: u16) -> Option<&[u8]> {
    let (offset, length) = read_slot_entry_from_bytes(page_bytes, i)?;
    if length == DELETED_MARKER {
        return None;
    }
    let (start, end) = slot_data_range(offset, length)?;
    Some(&page_bytes[start..end])
}

/// Slot count of a raw page-sized slice, clamped to what the page can
/// physically hold (the crate-private `MAX_SLOT_COUNT`).
#[inline]
pub fn slot_count_from_page(page_bytes: &[u8]) -> u16 {
    // SAFETY: slice is exactly 2 bytes, try_into is infallible.
    let raw = u16::from_le_bytes(
        page_bytes[PAGE_SIZE - 2..PAGE_SIZE]
            .try_into()
            .expect("slot_count: 2-byte slice"),
    );
    raw.min(MAX_SLOT_COUNT)
}

/// Verify the structural invariants of a raw page image that are deliberately
/// skipped by the hot scan helpers. In particular, a corrupt data page can
/// keep a valid CRC while pointing a live slot outside the row region; the
/// scan iterator skips that slot for safety, but offline verification must
/// fail closed instead of treating the skipped row as absence.
pub fn verify_page_layout_bytes(page_bytes: &[u8]) -> crate::error::Result<()> {
    Page::verify_bytes(page_bytes)?;
    let page_type = PageType::from_u8(page_bytes[4]).ok_or_else(|| {
        crate::error::StorageError::PageCorrupt(format!("invalid page type byte {}", page_bytes[4]))
    })?;
    if page_type != PageType::Data {
        return Ok(());
    }

    let header_lower = if page_bytes[5] & FLAG_HAS_CHECKSUM != 0 {
        PAGE_HEADER_SIZE
    } else {
        LEGACY_HEADER_SIZE
    };
    let free_start = u16::from_le_bytes(
        page_bytes[6..8]
            .try_into()
            .expect("free_start: 2-byte slice"),
    ) as usize;
    if !(header_lower..=PAGE_SIZE - SLOT_COUNT_SIZE).contains(&free_start) {
        return Err(crate::error::StorageError::PageCorrupt(format!(
            "data page free_start {free_start} outside valid range {header_lower}..={}",
            PAGE_SIZE - SLOT_COUNT_SIZE
        )));
    }

    let raw_slot_count = u16::from_le_bytes(
        page_bytes[PAGE_SIZE - 2..PAGE_SIZE]
            .try_into()
            .expect("slot_count: 2-byte slice"),
    );
    if raw_slot_count > MAX_SLOT_COUNT {
        return Err(crate::error::StorageError::PageCorrupt(format!(
            "data page slot_count {raw_slot_count} exceeds maximum {MAX_SLOT_COUNT}"
        )));
    }
    let dir_start = PAGE_SIZE - SLOT_COUNT_SIZE - (raw_slot_count as usize * SLOT_ENTRY_SIZE);
    if dir_start < header_lower || free_start > dir_start {
        return Err(crate::error::StorageError::PageCorrupt(format!(
            "data page row region/free space overlaps slot directory: free_start {free_start}, dir_start {dir_start}"
        )));
    }

    let mut live_ranges: Vec<(usize, usize, u16)> = Vec::new();
    for slot in 0..raw_slot_count {
        let (offset, length) = read_slot_entry_from_bytes(page_bytes, slot).ok_or_else(|| {
            crate::error::StorageError::PageCorrupt(format!(
                "slot {slot} directory entry lies outside page"
            ))
        })?;
        if length == DELETED_MARKER {
            continue;
        }
        let (start, end) = slot_data_range(offset, length).ok_or_else(|| {
            crate::error::StorageError::PageCorrupt(format!(
                "slot {slot} points outside page: offset {offset}, length {length}"
            ))
        })?;
        if start < header_lower || end > free_start {
            return Err(crate::error::StorageError::PageCorrupt(format!(
                "slot {slot} points outside live row region: {start}..{end}, valid {header_lower}..{free_start}"
            )));
        }
        live_ranges.push((start, end, slot));
    }
    live_ranges.sort_by_key(|(start, _, _)| *start);
    for pair in live_ranges.windows(2) {
        let (_, prev_end, prev_slot) = pair[0];
        let (next_start, _, next_slot) = pair[1];
        if prev_end > next_start {
            return Err(crate::error::StorageError::PageCorrupt(format!(
                "live slots {prev_slot} and {next_slot} overlap in data page"
            )));
        }
    }
    Ok(())
}

#[inline]
pub fn page_lsn(page_bytes: &[u8]) -> u64 {
    u64::from_le_bytes(
        page_bytes[8..16]
            .try_into()
            .expect("page_lsn: 8-byte slice"),
    )
}

/// Whether raw page bytes carry a page type, that is, whether any build ever
/// wrote a page here. Every write path, legacy ones included, sets the type
/// byte; a page that was allocated but never written, or one whose block
/// reads back as zeros, has type 0.
///
/// The heap uses this below its recorded count of written pages (see
/// `HeapFile`'s superblock): there every page was written and fsynced, so a
/// page without a type lost that write rather than never had one.
#[inline]
pub fn page_was_written(page_bytes: &[u8]) -> bool {
    page_bytes[4] != 0
}

/// Whether a page's checksum flag is set (see [`Page::has_checksum`]), read
/// straight from its bytes.
#[inline]
pub fn page_bytes_have_checksum(page_bytes: &[u8]) -> bool {
    page_bytes[5] & FLAG_HAS_CHECKSUM != 0
}

#[inline]
pub fn iter_page_slots(page_bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    // Overflow-chain pages carry value payload where a data page keeps its
    // slot directory + slot_count word; they must never be walked as rows.
    // Treating them as zero-slot pages makes every heap scan path skip them
    // with a single branch (the scan iterators all funnel through here).
    let slot_count = if page_bytes[4] == PageType::Overflow as u8 {
        0
    } else {
        // Clamped: a corrupt bottom-of-page count must not drive the
        // slot-entry offset below the header (and, unclamped, into an
        // underflowed ~2^64 slice index).
        slot_count_from_page(page_bytes)
    };
    (0..slot_count).filter_map(move |i| slot_bytes_from_page(page_bytes, i).map(|row| (i, row)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_count_is_clamped_to_what_the_page_can_hold() {
        let mut page = Page::new(1, PageType::Data);
        page.insert(b"row").unwrap();
        // Forge a wild bottom-of-page slot count, as bit-rot would.
        page.data[PAGE_SIZE - 2..PAGE_SIZE].copy_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(page.slot_count(), MAX_SLOT_COUNT);
        // Walking every slot must terminate without an out-of-range index.
        let walked = page.iter().count();
        assert!(walked <= MAX_SLOT_COUNT as usize);
    }

    #[test]
    fn get_rejects_a_slot_entry_pointing_outside_the_page() {
        let mut page = Page::new(1, PageType::Data);
        let slot = page.insert(b"row").unwrap();
        // offset + length = 131_068, far past the 4096-byte page.
        page.write_slot_entry(slot, u16::MAX - 1, u16::MAX - 1);
        assert_eq!(page.get(slot), None);
        assert!(page.slot_bytes_mut(slot).is_none());
    }

    #[test]
    fn iter_page_slots_survives_a_wild_slot_count() {
        let mut page = Page::new(1, PageType::Data);
        page.insert(b"row").unwrap();
        page.stamp_checksum();
        let mut bytes = *page.as_bytes();
        bytes[PAGE_SIZE - 2..PAGE_SIZE].copy_from_slice(&u16::MAX.to_le_bytes());
        // Every entry past the real one is garbage, but the walk must be
        // bounded and must never index outside the page.
        let rows: Vec<_> = iter_page_slots(&bytes).collect();
        assert!(rows.len() <= MAX_SLOT_COUNT as usize);
        assert!(rows.iter().all(|(_, row)| row.len() <= PAGE_SIZE));
    }

    #[test]
    fn slot_entry_offset_checked_rejects_indices_past_the_directory() {
        assert!(slot_entry_offset_checked(0).is_some());
        assert!(slot_entry_offset_checked(MAX_SLOT_COUNT - 1).is_some());
        assert!(slot_entry_offset_checked(u16::MAX).is_none());
    }

    #[test]
    fn test_new_page() {
        let page = Page::new(0, PageType::Data);
        assert_eq!(page.page_id(), 0);
        assert_eq!(page.page_type(), Some(PageType::Data));
        assert_eq!(page.slot_count(), 0);
        assert_eq!(page.lsn(), 0);
        assert_eq!(
            page.free_space(),
            PAGE_SIZE - PAGE_HEADER_SIZE - SLOT_COUNT_SIZE
        );
    }

    #[test]
    fn test_insert_and_read_slot() {
        let mut page = Page::new(1, PageType::Data);
        let data = b"hello world";
        let slot = page.insert(data).expect("insert should succeed");
        assert_eq!(slot, 0);
        assert_eq!(page.slot_count(), 1);
        assert_eq!(page.get(0).unwrap(), data);
    }

    #[test]
    fn test_multiple_inserts() {
        let mut page = Page::new(1, PageType::Data);
        let s0 = page.insert(b"first").unwrap();
        let s1 = page.insert(b"second").unwrap();
        let s2 = page.insert(b"third").unwrap();
        assert_eq!(s0, 0);
        assert_eq!(s1, 1);
        assert_eq!(s2, 2);
        assert_eq!(page.get(0).unwrap(), b"first");
        assert_eq!(page.get(1).unwrap(), b"second");
        assert_eq!(page.get(2).unwrap(), b"third");
    }

    #[test]
    fn test_page_full() {
        let mut page = Page::new(1, PageType::Data);
        let big = vec![0u8; PAGE_SIZE];
        assert!(page.insert(&big).is_none());
    }

    #[test]
    fn test_delete_slot() {
        let mut page = Page::new(1, PageType::Data);
        page.insert(b"keep");
        page.insert(b"delete me");
        page.insert(b"keep too");
        page.delete(1);
        assert!(page.get(1).is_none());
        assert_eq!(page.get(0).unwrap(), b"keep");
        assert_eq!(page.get(2).unwrap(), b"keep too");
    }

    #[test]
    fn test_page_serialization_roundtrip() {
        let mut page = Page::new(42, PageType::Data);
        page.insert(b"hello");
        page.insert(b"world");
        let buf = page.as_bytes();
        assert_eq!(buf.len(), PAGE_SIZE);
        let page2 = Page::from_bytes(buf).unwrap();
        assert_eq!(page2.page_id(), 42);
        assert_eq!(page2.slot_count(), 2);
        assert_eq!(page2.get(0).unwrap(), b"hello");
        assert_eq!(page2.get(1).unwrap(), b"world");
    }

    #[test]
    fn test_update_in_place() {
        let mut page = Page::new(1, PageType::Data);
        page.insert(b"hello world!!");
        assert!(page.update(0, b"hi world")); // smaller — fits in place
        assert_eq!(page.get(0).unwrap(), b"hi world");
    }

    #[test]
    fn test_update_larger_appends() {
        let mut page = Page::new(1, PageType::Data);
        page.insert(b"hi");
        let free_before = page.free_space();
        assert!(page.update(0, b"hello world much longer")); // larger — appends
        assert_eq!(page.get(0).unwrap(), b"hello world much longer");
        assert!(page.free_space() < free_before);
    }

    #[test]
    fn test_shrink_slot() {
        let mut page = Page::new(1, PageType::Data);
        page.insert(b"hello world!!").unwrap();
        assert!(page.shrink_slot(0, 5));
        assert_eq!(page.get(0).unwrap(), b"hello");
        // Growing is rejected.
        assert!(!page.shrink_slot(0, 100));
        // Deleted slot is rejected.
        page.delete(0);
        assert!(!page.shrink_slot(0, 1));
    }

    #[test]
    fn test_iter_skips_deleted() {
        let mut page = Page::new(1, PageType::Data);
        page.insert(b"a");
        page.insert(b"b");
        page.insert(b"c");
        page.delete(1);
        let live: Vec<_> = page.iter().collect();
        assert_eq!(live.len(), 2);
        assert_eq!(live[0], (0, &b"a"[..]));
        assert_eq!(live[1], (2, &b"c"[..]));
    }

    #[test]
    fn test_checksum_roundtrip_and_corruption_detected() {
        // WS3 Test 1: stamp a page, flip a byte in the data region, and
        // assert verification fails with PageCorrupt.
        let mut page = Page::new(7, PageType::Data);
        page.insert(b"the quick brown fox").unwrap();
        page.insert(b"jumps over the lazy dog").unwrap();
        page.stamp_checksum();

        // A clean round-trip verifies fine.
        let bytes = *page.as_bytes();
        assert!(
            Page::from_bytes_verified(&bytes).is_ok(),
            "freshly stamped page must verify"
        );

        // Flip a byte inside the row-data region (well clear of the CRC
        // field and the slot directory) — verification must reject it.
        let mut corrupted = bytes;
        corrupted[PAGE_HEADER_SIZE + 3] ^= 0xFF;
        match Page::from_bytes_verified(&corrupted) {
            Err(crate::error::StorageError::PageCorrupt(_)) => {}
            Err(other) => panic!("expected PageCorrupt on flipped data byte, got {other:?}"),
            Ok(_) => panic!("expected PageCorrupt on flipped data byte, got Ok"),
        }
    }

    #[test]
    fn test_legacy_page_without_checksum_still_reads() {
        // WS3 Test 2: a page in the pre-checksum format (flag clear, no
        // CRC stored) must still open without error — validate-if-present.
        let mut page = Page::new(9, PageType::Data);
        page.insert(b"legacy row").unwrap();
        // Simulate the old on-disk format: clear the checksum flag and zero
        // the CRC field so it looks exactly like a page written by a
        // pre-WS3 build.
        let mut bytes = *page.as_bytes();
        bytes[5] &= !FLAG_HAS_CHECKSUM;
        bytes[CRC_OFFSET..CRC_OFFSET + CRC_SIZE].copy_from_slice(&[0u8; CRC_SIZE]);

        let reopened =
            Page::from_bytes_verified(&bytes).expect("legacy page must read without verification");
        assert_eq!(reopened.page_id(), 9);
        assert_eq!(reopened.get(0).unwrap(), b"legacy row");
    }

    /// ENG-9339: WAL replay places rows through `place_at_slot`, and a slot
    /// that already existed used to count as placed whatever it held. A
    /// committed row whose slot another row had taken was reported as
    /// replayed and silently dropped.
    #[test]
    fn place_at_slot_refuses_a_slot_holding_different_bytes_or_a_tombstone() {
        let mut page = Page::new(1, PageType::Data);
        let kept = page.insert(b"committed row").expect("fits");
        let gone = page.insert(b"deleted row").expect("fits");
        page.delete(gone);

        assert_eq!(
            page.place_at_slot(kept, b"committed row"),
            SlotPlacement::AlreadyPresent,
            "the same bytes in the same slot is an idempotent redo"
        );
        assert_eq!(
            page.place_at_slot(kept, b"another row!!"),
            SlotPlacement::Conflict,
            "different bytes in the slot must not count as placed"
        );
        assert_eq!(
            page.place_at_slot(gone, b"deleted row"),
            SlotPlacement::Conflict,
            "a tombstone must not count as placed"
        );
        assert_eq!(
            page.get(kept),
            Some(&b"committed row"[..]),
            "nothing changed"
        );
        assert_eq!(page.get(gone), None, "nothing changed");
        assert!(!page.insert_at_slot(kept, b"another row!!"));
        assert!(!page.insert_at_slot(gone, b"deleted row"));
        assert!(page.insert_at_slot(kept, b"committed row"));

        let next = page.slot_count();
        assert_eq!(page.place_at_slot(next, b"new row"), SlotPlacement::Placed);
        assert_eq!(page.get(next), Some(&b"new row"[..]));
        let too_big = vec![7u8; page.free_space()];
        assert_eq!(
            page.place_at_slot(next + 1, &too_big),
            SlotPlacement::NoRoom,
            "the slot entry does not fit beside a row that fills the free space"
        );
    }

    #[test]
    fn compact_reports_that_it_ran_and_reclaims_the_dead_space() {
        let mut page = Page::new(1, PageType::Data);
        let first = page.insert(b"first row").expect("fits");
        page.insert(b"second row").expect("fits");
        page.delete(first);
        assert!(page.dead_space() > 0, "the delete must leave dead space");

        assert!(page.compact(), "an intact page compacts");
        assert_eq!(page.dead_space(), 0, "compaction reclaims the dead space");
    }

    #[test]
    fn compact_refuses_a_page_whose_live_slot_points_outside_it() {
        let mut page = Page::new(1, PageType::Data);
        let first = page.insert(b"first row").expect("fits");
        let second = page.insert(b"second row").expect("fits");
        page.delete(first);
        let dead_before = page.dead_space();
        assert!(dead_before > 0, "the delete must leave dead space");

        // A row that runs off the end of the page: bit rot in the slot
        // directory, or a legacy (pre-checksum) page out of a bad restore.
        // Only the offset moves, so the page still reports the same live
        // bytes and the same unreclaimable dead space.
        let (_, length) = page.read_slot_entry(second);
        page.write_slot_entry(second, (PAGE_SIZE - 1) as u16, length);
        let before = *page.as_bytes();

        assert!(
            !page.compact(),
            "a page with a live slot outside it cannot be compacted"
        );
        assert_eq!(
            page.as_bytes(),
            &before,
            "a refused compaction must leave the page byte-for-byte alone"
        );
        assert_eq!(
            page.dead_space(),
            dead_before,
            "and the dead space it cannot reclaim is still there"
        );
    }

    #[test]
    fn test_stamp_checksum_is_idempotent() {
        // Re-stamping a page (e.g. flushed, mutated, flushed again) must
        // produce a self-consistent CRC each time, since the field is
        // zeroed before hashing.
        let mut page = Page::new(3, PageType::Data);
        page.insert(b"row").unwrap();
        page.stamp_checksum();
        let first = *page.as_bytes();
        page.stamp_checksum();
        let second = *page.as_bytes();
        assert_eq!(
            first, second,
            "re-stamping an unchanged page must be stable"
        );
        assert!(Page::from_bytes_verified(&second).is_ok());
    }

    #[test]
    fn test_overflow_page_chunk_roundtrip() {
        let mut page = Page::new_overflow(5);
        assert!(page.is_overflow());
        assert_eq!(page.page_type(), Some(PageType::Overflow));
        let chunk = vec![0xABu8; OVERFLOW_PAYLOAD_CAP];
        page.set_overflow_chunk(9, &chunk);
        assert_eq!(page.overflow_next(), 9);
        assert_eq!(page.overflow_chunk(), &chunk[..]);

        // A tail chunk marks OVERFLOW_CHAIN_END and a short payload.
        let mut tail = Page::new_overflow(9);
        tail.set_overflow_chunk(OVERFLOW_CHAIN_END, b"hello");
        assert_eq!(tail.overflow_next(), OVERFLOW_CHAIN_END);
        assert_eq!(tail.overflow_chunk(), b"hello");

        // Raw readers over the serialized bytes agree.
        let bytes = *tail.as_bytes();
        assert_eq!(overflow_next_from_bytes(&bytes), OVERFLOW_CHAIN_END);
        assert_eq!(overflow_chunk_from_bytes(&bytes), b"hello");
    }

    #[test]
    fn test_overflow_chunk_survives_checksum_and_reload() {
        let mut page = Page::new_overflow(3);
        page.set_overflow_chunk(4, b"chained-value-bytes");
        page.stamp_checksum();
        let bytes = *page.as_bytes();
        let reloaded = Page::from_bytes_verified(&bytes).unwrap();
        assert!(reloaded.is_overflow());
        assert_eq!(reloaded.overflow_next(), 4);
        assert_eq!(reloaded.overflow_chunk(), b"chained-value-bytes");
    }

    #[test]
    fn test_overflow_chunk_rewrite_clears_stale_tail() {
        let mut page = Page::new_overflow(1);
        page.set_overflow_chunk(OVERFLOW_CHAIN_END, &vec![1u8; OVERFLOW_PAYLOAD_CAP]);
        // Reuse the page for a shorter chunk — no ghost bytes past chunk_len.
        page.set_overflow_chunk(OVERFLOW_CHAIN_END, b"short");
        assert_eq!(page.overflow_chunk(), b"short");
    }

    #[test]
    fn test_fill_page_to_capacity() {
        let mut page = Page::new(0, PageType::Data);
        let mut count = 0u16;
        // Insert 10-byte rows until full
        while page.insert(&[0u8; 10]).is_some() {
            count += 1;
        }
        // 4096 - 16 (header) - 2 (slot_count) = 4078 usable
        // Each row: 10 data + 4 slot entry = 14 bytes
        // 4078 / 14 = 291 rows
        assert!(
            count > 280 && count <= 292,
            "expected ~291 rows, got {count}"
        );
        assert_eq!(page.slot_count(), count);
    }

    #[test]
    fn test_verify_bytes_mut_matches_verify_bytes() {
        // 1. Valid checksummed page: passes and leaves buffer untouched.
        let mut page = Page::new(7, PageType::Data);
        page.insert(b"hello verify_bytes_mut").unwrap();
        page.stamp_checksum();
        let original = *page.as_bytes();
        let mut copy = original;
        assert_eq!(
            Page::verify_bytes_mut(&mut copy).ok(),
            Page::verify_bytes(&original).ok()
        );
        assert_eq!(copy, original, "verify_bytes_mut must restore CRC bytes");

        // 2. Corrupted byte: exact same PageCorrupt error and buffer restored.
        let mut bad = original;
        bad[42] ^= 0x55;
        let expected_err = Page::verify_bytes(&bad).unwrap_err().to_string();
        let mut bad_mut = bad;
        let actual_err = Page::verify_bytes_mut(&mut bad_mut)
            .unwrap_err()
            .to_string();
        assert_eq!(actual_err, expected_err);
        assert_eq!(bad_mut, bad);

        // 3. Legacy unstamped page: accepted without modification.
        let mut legacy = bad;
        legacy[5] &= !FLAG_HAS_CHECKSUM;
        let legacy_orig = legacy;
        assert!(Page::verify_bytes(&legacy_orig).is_ok());
        assert!(Page::verify_bytes_mut(&mut legacy).is_ok());
        assert_eq!(legacy, legacy_orig);

        // 4. Unsupported page format version: exact same error.
        let mut future = original;
        future[5] = FLAG_HAS_CHECKSUM | encode_page_version(PAGE_FORMAT_VERSION + 1);
        let expected_ver_err = Page::verify_bytes(&future).unwrap_err().to_string();
        let mut future_mut = future;
        let actual_ver_err = Page::verify_bytes_mut(&mut future_mut)
            .unwrap_err()
            .to_string();
        assert_eq!(actual_ver_err, expected_ver_err);
    }
}
