use crate::page::{Page, PageType, PAGE_SIZE};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::MaybeUninit;
use std::path::Path;

/// 64-byte-aligned uninitialized 4KB page buffer for zero-memset positioned
/// reads (`pread(2)` directly into the caller's stack frame, avoiding both
/// pre-zeroing and returning a 4KB array by value) and SIMD-aligned CRC32
/// verification.
#[repr(align(64))]
pub(crate) struct AlignedPageBuf(pub(crate) [MaybeUninit<u8>; PAGE_SIZE]);

impl AlignedPageBuf {
    #[inline]
    pub(crate) const fn uninit() -> Self {
        Self([MaybeUninit::uninit(); PAGE_SIZE])
    }
}

// Positioned I/O helpers. Unix uses pread(2)/pwrite(2); Windows uses
// FileExt::seek_read/seek_write with explicit offsets. Both avoid mutating the
// shared file cursor, which is required for concurrent page reads.
#[cfg(unix)]
use std::os::unix::fs::FileExt as _;
#[cfg(windows)]
use std::os::windows::fs::FileExt as _;

#[cfg(unix)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = file.write_at(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write full page at offset",
            ));
        }
        offset += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write full page at offset",
            ));
        }
        offset += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "failed to read full page at offset",
            ));
        }
        offset += n as u64;
        let tmp = buf;
        buf = &mut tmp[n..];
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "failed to read full page at offset",
            ));
        }
        offset += n as u64;
        let tmp = buf;
        buf = &mut tmp[n..];
    }
    Ok(())
}

/// Page count of a data file, refusing a length that is not a whole number of
/// pages.
///
/// Writers extend a heap by whole pages, so a partial trailing
/// page is damage: a truncation, a torn extend, or a bad copy. The old
/// `len / PAGE_SIZE` rounded it away, which turned `truncate -s 100` on a heap
/// into a table that opened clean and answered zero rows.
fn whole_pages(path: &Path, file: &File) -> io::Result<u32> {
    let len = file.metadata()?.len();
    let remainder = len % PAGE_SIZE as u64;
    if remainder != 0 {
        return Err(crate::error::StorageError::CorruptData(format!(
            "{}: file length {len} is not a whole number of {PAGE_SIZE}-byte pages ({remainder} trailing bytes)",
            path.display()
        ))
        .into());
    }
    Ok((len / PAGE_SIZE as u64) as u32)
}

/// Manages page-level I/O to a single data file.
/// Each page is PAGE_SIZE bytes at offset = page_id * PAGE_SIZE.
pub struct DiskManager {
    file: File,
    num_pages: u32,
    /// Only during a bulk insert: exclusive end of the checksummed blank extent.
    /// Readers and row allocation see only the pages actually consumed.
    insert_extent_end: Option<u32>,
    /// True when the file was opened read-only (snapshot serving). Every write
    /// entry point refuses in this mode, so a stray mutation surfaces as a clean
    /// error instead of an OS-level EBADF on a read-only fd.
    read_only: bool,
}

impl DiskManager {
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        Ok(DiskManager {
            file,
            num_pages: 0,
            insert_extent_end: None,
            read_only: false,
        })
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let num_pages = whole_pages(path, &file)?;
        Ok(DiskManager {
            file,
            num_pages,
            insert_extent_end: None,
            read_only: false,
        })
    }

    /// Open a data file **read-only** for snapshot serving. The file is opened
    /// with `.read(true)` only, so the OS refuses any write to the descriptor;
    /// the write entry points also refuse in software, so a logic error surfaces
    /// as a clear message instead of a raw `EBADF`.
    pub fn open_read_only(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).open(path)?;
        let num_pages = whole_pages(path, &file)?;
        Ok(DiskManager {
            file,
            num_pages,
            insert_extent_end: None,
            read_only: true,
        })
    }

    /// Whether this file was opened read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    #[cold]
    fn read_only_write_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot write: data file was opened read-only for snapshot serving",
        )
    }

    pub(crate) fn begin_insert_batch(&mut self) {
        debug_assert!(self.insert_extent_end.is_none());
        self.insert_extent_end = Some(self.num_pages);
    }

    /// Discard only unused blank pages, including on a failed insert.
    pub(crate) fn finish_insert_batch(&mut self) -> io::Result<()> {
        if self
            .insert_extent_end
            .take()
            .is_some_and(|end| end > self.num_pages)
        {
            self.truncate_pages(self.num_pages)?;
        }
        Ok(())
    }

    /// Allocate a new page and extend the file. Returns the new page_id.
    pub fn allocate_page(&mut self) -> io::Result<u32> {
        self.allocate_page_with(&[0u8; PAGE_SIZE])
    }

    /// Allocate a new page, extending the file with `image` as its first
    /// contents instead of zeros. Returns the new page_id, which is the page
    /// count before the call: a caller that needs the id inside `image` (a
    /// page header carries it) reads [`Self::num_pages`] first.
    pub fn allocate_page_with(&mut self, image: &[u8; PAGE_SIZE]) -> io::Result<u32> {
        if self.read_only {
            return Err(Self::read_only_write_error());
        }
        let id = self.num_pages;
        let next = id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("heap page id exhausted"))?;
        let offset = id as u64 * PAGE_SIZE as u64;
        self.write_extension(image, offset, write_all_at)?;
        self.num_pages = next;
        Ok(id)
    }

    /// num_pages advances only on success. A short write is invisible to
    /// statement rollback, so restore the old end here, including on retry.
    fn write_extension(
        &self,
        bytes: &[u8],
        offset: u64,
        write: impl FnOnce(&File, &[u8], u64) -> io::Result<()>,
    ) -> io::Result<()> {
        if let Err(error) = write(&self.file, bytes, offset) {
            self.file.set_len(offset)?;
            return Err(error);
        }
        Ok(())
    }

    /// Only identical-purpose blank data pages can reuse a reservation.
    /// A caller supplying its own image (e.g. an ALTER barrier) must write it.
    pub(crate) fn allocate_blank_data_page(&mut self) -> io::Result<u32> {
        let id = self.num_pages;
        let Some(end) = self.insert_extent_end else {
            let mut blank = Page::new(id, PageType::Data);
            blank.stamp_checksum();
            return self.allocate_page_with(blank.as_bytes());
        };
        if self.read_only {
            return Err(Self::read_only_write_error());
        }
        let next = id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("heap page id exhausted"))?;
        if id >= end {
            self.extend_insert_batch(write_all_at)?;
        }
        self.num_pages = next;
        Ok(id)
    }

    /// A crash before trimming must leave valid empty pages. Give each page
    /// its own id and checksum before issuing one write of up to 128 KiB.
    fn extend_insert_batch(
        &mut self,
        mut write: impl FnMut(&File, &[u8], u64) -> io::Result<()>,
    ) -> io::Result<()> {
        const PAGES: u32 = 32;
        let end = self.num_pages.saturating_add(PAGES);
        let offset = self.num_pages as u64 * PAGE_SIZE as u64;
        let mut images = Vec::with_capacity((end - self.num_pages) as usize * PAGE_SIZE);
        for page_id in self.num_pages..end {
            let mut blank = Page::new(page_id, PageType::Data);
            blank.stamp_checksum();
            images.extend_from_slice(blank.as_bytes());
        }
        if let Err(error) = write(&self.file, &images, offset) {
            // A failed truncate must propagate, never trigger a space retry.
            self.file.set_len(offset)?;
            match error.kind() {
                io::ErrorKind::StorageFull
                | io::ErrorKind::QuotaExceeded
                | io::ErrorKind::FileTooLarge => {
                    self.insert_extent_end = None;
                    return self.write_extension(&images[..PAGE_SIZE], offset, write);
                }
                _ => return Err(error),
            }
        }
        self.insert_extent_end = Some(end);
        Ok(())
    }

    pub fn write_page(&mut self, page_id: u32, data: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(Self::read_only_write_error());
        }
        debug_assert_eq!(data.len(), PAGE_SIZE);
        let offset = page_id as u64 * PAGE_SIZE as u64;
        // pwrite(2): atomic w.r.t. the kernel file offset, so this is safe
        // on a shared `&File` across threads.
        write_all_at(&self.file, data, offset)?;
        Ok(())
    }

    pub fn read_page(&self, page_id: u32) -> io::Result<[u8; PAGE_SIZE]> {
        let mut buf = [0u8; PAGE_SIZE];
        let offset = page_id as u64 * PAGE_SIZE as u64;
        // pread(2): atomic w.r.t. the kernel file offset per POSIX. Multiple
        // reader threads can call this concurrently through a shared `&self`
        // (and thus a shared `&File`) without interfering with each other.
        // This is the correctness foundation for `unsafe impl Sync for HeapFile`.
        read_exact_at(&self.file, &mut buf, offset)?;
        Ok(buf)
    }

    /// Read a single 4KB page into caller-owned uninitialized storage without
    /// pre-zeroing the buffer or copying a 4KB `[u8; PAGE_SIZE]` by value on
    /// return.
    ///
    /// On Unix (outside Miri) this issues `libc::pread` directly into the
    /// aligned `MaybeUninit` buffer, retrying on `EINTR` and looping on short
    /// reads, and returns `UnexpectedEof` if EOF is reached before `PAGE_SIZE`
    /// bytes are read. The returned `&mut [u8; PAGE_SIZE]` is only formed once
    /// all `PAGE_SIZE` bytes have been written by the kernel.
    #[inline]
    pub(crate) fn read_page_uninit<'a>(
        &self,
        page_id: u32,
        buf: &'a mut AlignedPageBuf,
    ) -> io::Result<&'a mut [u8; PAGE_SIZE]> {
        #[cfg(all(unix, not(miri)))]
        {
            use std::os::unix::io::AsRawFd;
            let fd = self.file.as_raw_fd();
            let offset = page_id as u64 * PAGE_SIZE as u64;
            let base = buf.0.as_mut_ptr() as *mut u8;
            if let Ok(off) = libc::off_t::try_from(offset) {
                // SAFETY: `fd` belongs to `&self.file` and stays open for the
                // duration of `&self`. `base` points to `PAGE_SIZE` writable
                // bytes within `buf.0`. `pread(2)` writes without reading
                // uninitialized bytes and does not touch the kernel file cursor.
                let n = unsafe { libc::pread(fd, base as *mut libc::c_void, PAGE_SIZE, off) };
                if n == PAGE_SIZE as isize {
                    // SAFETY: `pread` reported all `PAGE_SIZE` bytes written.
                    return Ok(unsafe { &mut *(base as *mut [u8; PAGE_SIZE]) });
                }
                return Self::read_page_uninit_slow(fd, buf, offset, n);
            }
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "page offset overflows off_t",
            ))
        }
        #[cfg(not(all(unix, not(miri))))]
        {
            for slot in buf.0.iter_mut() {
                slot.write(0);
            }
            // SAFETY: every byte in `buf.0` was initialized above.
            let slice = unsafe { &mut *(buf.0.as_mut_ptr() as *mut [u8; PAGE_SIZE]) };
            let offset = page_id as u64 * PAGE_SIZE as u64;
            read_exact_at(&self.file, slice, offset)?;
            Ok(slice)
        }
    }

    #[cfg(all(unix, not(miri)))]
    #[cold]
    #[inline(never)]
    fn read_page_uninit_slow(
        fd: std::os::unix::io::RawFd,
        buf: &mut AlignedPageBuf,
        mut offset: u64,
        first_n: isize,
    ) -> io::Result<&mut [u8; PAGE_SIZE]> {
        let base = buf.0.as_mut_ptr() as *mut u8;
        let mut done = if first_n > 0 {
            let n = first_n as usize;
            offset += n as u64;
            n
        } else if first_n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "failed to read full page at offset",
            ));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
            0
        };
        while done < PAGE_SIZE {
            let off = libc::off_t::try_from(offset).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "page offset overflows off_t")
            })?;
            // SAFETY: `base.add(done)` points to `PAGE_SIZE - done` writable
            // bytes within `buf.0`; `fd` stays open for the caller's `&self`.
            let n = unsafe {
                libc::pread(
                    fd,
                    base.add(done) as *mut libc::c_void,
                    PAGE_SIZE - done,
                    off,
                )
            };
            if n > 0 {
                done += n as usize;
                offset += n as u64;
            } else if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "failed to read full page at offset",
                ));
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
        }
        // SAFETY: the loop above only completes once `done == PAGE_SIZE`.
        Ok(unsafe { &mut *(base as *mut [u8; PAGE_SIZE]) })
    }

    /// Read `pages.len()` contiguous pages starting at `start_id` in one
    /// positioned read.
    ///
    /// The offset is `start_id * PAGE_SIZE`, the same formula as
    /// [`Self::read_page`]. The slots are contiguous `[u8; PAGE_SIZE]` values,
    /// so the read is one `pages.len() * PAGE_SIZE` byte buffer which is
    /// already split into pages. A short read is `UnexpectedEof`, from the
    /// same helper `read_page` uses.
    pub(crate) fn read_contiguous_into(
        &self,
        start_id: u32,
        pages: &mut [[u8; PAGE_SIZE]],
    ) -> io::Result<()> {
        let offset = start_id as u64 * PAGE_SIZE as u64;
        read_exact_at(&self.file, pages.as_flattened_mut(), offset)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if self.read_only {
            // Nothing was written, so there is nothing to sync. Returning Ok
            // keeps a defensive `flush` on a read-only handle a harmless no-op.
            return Ok(());
        }
        self.file.sync_data()
    }

    pub fn num_pages(&self) -> u32 {
        self.num_pages
    }

    /// Truncate the data file to exactly `pages` pages.
    pub fn truncate_pages(&mut self, pages: u32) -> io::Result<()> {
        if self.read_only {
            return Err(Self::read_only_write_error());
        }
        self.file.set_len(pages as u64 * PAGE_SIZE as u64)?;
        self.num_pages = pages;
        Ok(())
    }

    /// Borrow the underlying file (for mmap-based scans).
    pub fn file_ref(&self) -> &File {
        &self.file
    }
}

/// Read and verify every requested page, preserving request order and duplicates.
///
/// `depth` must be nonzero. Depth one is a serial loop; higher depths split
/// the request into at most `depth` slices, read by the calling thread plus up
/// to `depth - 1` scoped threads sharing the positioned-I/O disk handle. If the
/// OS refuses a thread, the calling thread reads the slices nobody took. Each
/// thread groups its slice into maximal runs of ids where each id is exactly
/// one greater than the previous. A longer run is one positioned read of
/// `run_len * PAGE_SIZE` bytes; a single page stays [`DiskManager::read_page`].
/// A gap, a duplicate, or a decreasing id is not coalesced. This is opt-in and
/// does not change [`DiskManager::read_page`] or heap point reads. Checksums
/// follow [`Page::verify_bytes`]'s validate-if-present policy: the check does
/// not copy the page. Any read, verification, or worker error fails the whole
/// batch. No partial output is returned. Callers must keep the underlying file
/// quiescent if they need the batch to represent one consistent snapshot.
pub fn read_pages_verified(
    disk: &DiskManager,
    page_ids: &[u32],
    depth: usize,
) -> io::Result<Vec<[u8; PAGE_SIZE]>> {
    read_pages_in_chunks(page_ids, depth, &|ids, output| {
        verify_contiguous_runs(disk, ids, output)
    })
}

// The reader seam lets tests count actual calls, including repeated ids, without
// adding counters or branches to DiskManager's one-page path. It stays one call
// per id. Coalescing lives in `verify_contiguous_runs`, not here.
#[cfg(test)]
fn read_pages_with(
    page_ids: &[u32],
    depth: usize,
    read: &(impl Fn(u32) -> io::Result<[u8; PAGE_SIZE]> + Sync),
) -> io::Result<Vec<[u8; PAGE_SIZE]>> {
    read_pages_in_chunks(page_ids, depth, &|ids, output| {
        for (&page_id, slot) in ids.iter().zip(output) {
            *slot = read(page_id)?;
        }
        Ok(())
    })
}

fn read_pages_in_chunks(
    page_ids: &[u32],
    depth: usize,
    fill: &(impl Fn(&[u32], &mut [[u8; PAGE_SIZE]]) -> io::Result<()> + Sync),
) -> io::Result<Vec<[u8; PAGE_SIZE]>> {
    if depth == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "page read depth must be nonzero",
        ));
    }
    if page_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut pages = vec![[0; PAGE_SIZE]; page_ids.len()];
    if depth == 1 {
        fill(page_ids, &mut pages)?;
        return Ok(pages);
    }
    let chunk_size = page_ids.len().div_ceil(depth.min(page_ids.len()));
    // Chunks sit in a shared queue rather than being handed to a thread at
    // spawn time. `Scope::spawn` panics when the OS refuses a thread, and the
    // release profile aborts on panic, so a refused spawn would kill the
    // process in the middle of a read query. Here a refused spawn only stops
    // spawning: the calling thread drains every chunk no worker took.
    let mut queue: Vec<(&[u32], &mut [[u8; PAGE_SIZE]])> = page_ids
        .chunks(chunk_size)
        .zip(pages.chunks_mut(chunk_size))
        .collect();
    queue.reverse();
    let workers = queue.len() - 1;
    let queue = std::sync::Mutex::new(queue);
    let drain = || -> io::Result<()> {
        loop {
            let next = queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop();
            let Some((ids, output)) = next else {
                return Ok(());
            };
            if let Err(error) = fill(ids, output) {
                // The batch has failed. Leave nothing for the others to read.
                queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                return Err(error);
            }
        }
    };
    std::thread::scope(|scope| {
        let mut joins = Vec::with_capacity(workers);
        for _ in 0..workers {
            match spawn_page_reader(scope, drain) {
                Ok(join) => joins.push(join),
                Err(_) => break,
            }
        }
        let mut result = drain();
        // Join every worker even on error so no unjoined panic escapes scope.
        for join in joins {
            let worker = join
                .join()
                .map_err(|_| io::Error::other("page reader thread panicked"))
                .and_then(|result| result);
            if result.is_ok() {
                result = worker;
            }
        }
        result
    })?;
    Ok(pages)
}

#[cfg(test)]
thread_local! {
    /// Test-only: make [`spawn_page_reader`] report the OS refusing a thread.
    static REFUSE_PAGE_READER_SPAWNS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Start one batch reader thread. An `Err` means the OS refused the thread.
fn spawn_page_reader<'scope, F>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    work: F,
) -> io::Result<std::thread::ScopedJoinHandle<'scope, io::Result<()>>>
where
    F: FnOnce() -> io::Result<()> + Send + 'scope,
{
    #[cfg(test)]
    if REFUSE_PAGE_READER_SPAWNS.with(std::cell::Cell::get) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "injected thread spawn refusal",
        ));
    }
    std::thread::Builder::new()
        .name("powdb-page-read".into())
        .spawn_scoped(scope, work)
}

// Maximal runs: each id is exactly one greater than the previous. A gap, a
// duplicate, or a decrease starts a new run. `checked_add` refuses a wrap
// from `u32::MAX` to 0, which is not contiguous on disk.
fn verify_contiguous_runs(
    disk: &DiskManager,
    ids: &[u32],
    output: &mut [[u8; PAGE_SIZE]],
) -> io::Result<()> {
    debug_assert_eq!(ids.len(), output.len());
    let mut filled = 0;
    for run in ids.chunk_by(|prev, next| prev.checked_add(1) == Some(*next)) {
        debug_assert!(!run.is_empty());
        let start_id = run[0];
        let slots = &mut output[filled..filled + run.len()];
        filled += run.len();
        if run.len() == 1 {
            let bytes = disk.read_page(start_id)?;
            Page::verify_bytes(&bytes).map_err(io::Error::from)?;
            slots[0] = bytes;
        } else {
            disk.read_contiguous_into(start_id, slots)?;
            for page in slots.iter() {
                Page::verify_bytes(page).map_err(io::Error::from)?;
            }
        }
    }
    debug_assert_eq!(filled, ids.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::{Page, PageType};
    use std::path::PathBuf;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("powdb_test_{name}_{}", std::process::id()))
    }

    fn batch_fixture() -> (tempfile::TempDir, DiskManager) {
        let dir = tempfile::tempdir().unwrap();
        let mut disk = DiskManager::create(&dir.path().join("batch.heap")).unwrap();
        for _ in 0..9 {
            let id = disk.allocate_page().unwrap();
            let mut page = Page::new(id, PageType::Data);
            page.insert(&id.to_le_bytes()).unwrap();
            page.stamp_checksum();
            disk.write_page(id, page.as_bytes()).unwrap();
        }
        (dir, disk)
    }

    #[test]
    fn batch_preserves_serial_order_at_depth_one_and_four() {
        let (_dir, disk) = batch_fixture();
        let ids = [8, 0, 5, 2, 1, 7, 3, 6, 4, 0, 8];
        let expected: Vec<_> = ids.iter().map(|&id| disk.read_page(id).unwrap()).collect();
        for depth in [1, 4, 100] {
            assert_eq!(read_pages_verified(&disk, &ids, depth).unwrap(), expected);
            assert!(read_pages_verified(&disk, &[], depth).unwrap().is_empty());
        }
        assert_eq!(
            read_pages_verified(&disk, &ids, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn batch_contiguous_and_gapped_match_serial_reads() {
        let (_dir, disk) = batch_fixture();
        let contiguous = [0, 1, 2, 3, 4, 5, 6, 7, 8];
        // Gap before 4, duplicate 5, then a decreasing id. None of those join.
        let gapped = [0, 1, 2, 4, 5, 5, 8, 3];
        for ids in [&contiguous[..], &gapped[..]] {
            let expected: Vec<_> = ids.iter().map(|&id| disk.read_page(id).unwrap()).collect();
            for depth in [1, 4] {
                assert_eq!(read_pages_verified(&disk, ids, depth).unwrap(), expected);
            }
        }
    }

    #[test]
    fn batch_refuses_corrupt_or_missing_pages() {
        let (_dir, mut disk) = batch_fixture();
        let mut bytes = disk.read_page(2).unwrap();
        bytes[100] ^= 1;
        disk.write_page(2, &bytes).unwrap();
        for depth in [1, 4] {
            assert!(read_pages_verified(&disk, &[0, 2, 1], depth).is_err());
            // Page 2 sits in the middle of one contiguous run, not a one-page read.
            assert!(read_pages_verified(&disk, &[0, 1, 2, 3], depth).is_err());
            assert_eq!(
                read_pages_verified(&disk, &[0, 99, 1], depth)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
    }

    /// A refused thread spawn must not panic (the release profile aborts on
    /// panic). The calling thread reads every slice instead.
    #[test]
    fn batch_completes_on_the_calling_thread_when_spawns_are_refused() {
        let (_dir, mut disk) = batch_fixture();
        let ids = [8, 0, 5, 2, 1, 7, 3, 6, 4, 0, 8];
        let expected: Vec<_> = ids.iter().map(|&id| disk.read_page(id).unwrap()).collect();
        REFUSE_PAGE_READER_SPAWNS.with(|refuse| refuse.set(true));
        let healthy = read_pages_verified(&disk, &ids, 4);
        let mut bytes = disk.read_page(5).unwrap();
        bytes[100] ^= 1;
        disk.write_page(5, &bytes).unwrap();
        let corrupt = read_pages_verified(&disk, &ids, 16);
        REFUSE_PAGE_READER_SPAWNS.with(|refuse| refuse.set(false));
        assert_eq!(healthy.unwrap(), expected);
        assert!(corrupt.is_err(), "a corrupt page still fails the batch");
    }

    #[test]
    fn batch_reads_duplicate_ids_for_every_request() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_dir, disk) = batch_fixture();
        let ids = [2, 2, 0, 2, 0, 2, 0];
        for depth in [1, 4] {
            let calls: [_; 9] = std::array::from_fn(|_| AtomicUsize::new(0));
            let pages = read_pages_with(&ids, depth, &|id| {
                calls[id as usize].fetch_add(1, Ordering::Relaxed);
                let bytes = disk.read_page(id)?;
                Page::from_bytes_verified(&bytes).map_err(io::Error::from)?;
                Ok(bytes)
            })
            .unwrap();
            assert_eq!(pages.len(), ids.len());
            assert_eq!(calls[2].load(Ordering::Relaxed), 4);
            assert_eq!(calls[0].load(Ordering::Relaxed), 3);
        }
    }

    #[test]
    fn test_create_and_read_page() {
        let path = temp_path("disk_basic");
        let mut dm = DiskManager::create(&path).unwrap();
        let page_id = dm.allocate_page().unwrap();
        assert_eq!(page_id, 0);

        let mut page = Page::new(page_id, PageType::Data);
        page.insert(b"hello disk");
        dm.write_page(page_id, page.as_bytes()).unwrap();

        let buf = dm.read_page(page_id).unwrap();
        let loaded = Page::from_bytes(&buf).unwrap();
        assert_eq!(loaded.get(0).unwrap(), b"hello disk");

        drop(dm);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn insert_extents_only_publish_used_pages_and_trim_the_tail() {
        let (dir, mut disk) = batch_fixture();
        let path = dir.path().join("batch.heap");
        let start = disk.num_pages();
        disk.begin_insert_batch();
        assert_eq!(disk.allocate_blank_data_page().unwrap(), start);
        assert_eq!(disk.num_pages(), start + 1);
        let reserved = std::fs::metadata(&path).unwrap().len();
        assert!(reserved > u64::from(start + 1) * PAGE_SIZE as u64);
        assert_eq!(disk.allocate_blank_data_page().unwrap(), start + 1);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), reserved);
        // Model a crash before trim: even unused physical pages must be
        // recognizable as written, empty data pages, not erased pages.
        let physical = DiskManager::open(&path).unwrap();
        for id in start..physical.num_pages() {
            let bytes = physical.read_page(id).unwrap();
            Page::verify_bytes(&bytes).unwrap();
            let mut expected = Page::new(id, PageType::Data);
            expected.stamp_checksum();
            assert_eq!(&bytes, expected.as_bytes());
        }
        drop(physical);
        disk.finish_insert_batch().unwrap();
        assert_eq!(DiskManager::open(&path).unwrap().num_pages(), start + 2);
        // A following ordinary insert must not inherit the reservation.
        assert_eq!(disk.allocate_page().unwrap(), start + 2);
        assert_eq!(DiskManager::open(&path).unwrap().num_pages(), start + 3);
    }

    #[test]
    fn partial_insert_extent_is_unwound_and_only_space_errors_retry() {
        use io::ErrorKind;
        for (kind, fail_retry) in [
            (ErrorKind::StorageFull, false),
            (ErrorKind::StorageFull, true),
            (ErrorKind::Other, false),
        ] {
            let (dir, mut disk) = batch_fixture();
            let start = disk.num_pages();
            let last = disk.read_page(start - 1).unwrap();
            disk.begin_insert_batch();
            let result = disk.extend_insert_batch(|file, bytes, offset| {
                if bytes.len() == PAGE_SIZE {
                    assert_eq!(kind, ErrorKind::StorageFull);
                    if !fail_retry {
                        return write_all_at(file, bytes, offset);
                    }
                    write_all_at(file, &bytes[..17], offset)?;
                    return Err(io::Error::from(kind));
                }
                write_all_at(file, &bytes[..PAGE_SIZE + 1], offset)?;
                Err(io::Error::from(kind))
            });
            let expected = if kind == ErrorKind::StorageFull && !fail_retry {
                result.unwrap();
                assert!(disk.insert_extent_end.is_none());
                // After falling back to ordinary growth, even a later
                // partial single-page write must leave a whole-page file.
                let next = u64::from(start + 1) * PAGE_SIZE as u64;
                disk.write_extension(&[0; PAGE_SIZE], next, |file, bytes, offset| {
                    write_all_at(file, &bytes[..17], offset)?;
                    Err(io::Error::from(ErrorKind::StorageFull))
                })
                .unwrap_err();
                start + 1
            } else {
                assert_eq!(result.unwrap_err().kind(), kind);
                start
            };
            let disk = DiskManager::open(&dir.path().join("batch.heap")).unwrap();
            assert_eq!(disk.num_pages(), expected);
            assert_eq!(disk.read_page(start - 1).unwrap(), last);
        }
    }

    #[test]
    fn test_allocate_multiple_pages() {
        let path = temp_path("disk_multi");
        let mut dm = DiskManager::create(&path).unwrap();
        let p0 = dm.allocate_page().unwrap();
        let p1 = dm.allocate_page().unwrap();
        let p2 = dm.allocate_page().unwrap();
        assert_eq!(p0, 0);
        assert_eq!(p1, 1);
        assert_eq!(p2, 2);
        assert_eq!(dm.num_pages(), 3);

        drop(dm);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_reopen_file() {
        let path = temp_path("disk_reopen");
        {
            let mut dm = DiskManager::create(&path).unwrap();
            let id = dm.allocate_page().unwrap();
            let mut page = Page::new(id, PageType::Data);
            page.insert(b"persistent");
            dm.write_page(id, page.as_bytes()).unwrap();
            dm.flush().unwrap();
        }
        {
            let dm = DiskManager::open(&path).unwrap();
            assert_eq!(dm.num_pages(), 1);
            let buf = dm.read_page(0).unwrap();
            let page = Page::from_bytes(&buf).unwrap();
            assert_eq!(page.get(0).unwrap(), b"persistent");
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_read_page_uninit_matches_read_page_and_eof() {
        let path = temp_path("disk_uninit");
        let mut dm = DiskManager::create(&path).unwrap();
        let p0 = dm.allocate_page().unwrap();
        let mut page = Page::new(p0, PageType::Data);
        page.insert(b"uninit-read-test");
        page.stamp_checksum();
        dm.write_page(p0, page.as_bytes()).unwrap();

        let expected = dm.read_page(p0).unwrap();
        let mut aligned = AlignedPageBuf::uninit();
        let actual = dm.read_page_uninit(p0, &mut aligned).unwrap();
        assert_eq!(*actual, expected);

        let eof_err = dm.read_page_uninit(99, &mut aligned).unwrap_err();
        assert_eq!(eof_err.kind(), io::ErrorKind::UnexpectedEof);

        drop(dm);
        std::fs::remove_file(&path).ok();
    }
}
