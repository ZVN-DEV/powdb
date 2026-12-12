# PowDB on-disk format policy

PowDB v0.5.0 makes persisted formats explicit: every durable structure has a
magic/version boundary and unknown versions fail loudly before decode. Legacy
0.4.x data without a new marker is treated as version `0` only where a
compatibility reader exists.

## Current format versions

> **This table is machine-read.** `powdb-storage`'s
> `the_documented_format_versions_are_the_ones_this_build_writes` test parses it
> and requires every format constant the build writes to appear among the
> numbers in the **Current writer** column of its own row, matched by the row's
> first cell. It strips parenthesised asides before looking. So a format bump
> with a stale table fails the build, which is the point, but restructuring the
> table also fails it: renaming a row's first cell, or moving the numbers out of
> the third column, breaks the parse. Change the shape and the test with it.

| Structure | Magic | Current writer | Legacy accepted | Unknown behavior |
| --- | --- | ---: | ---: | --- |
| Catalog (`catalog.bin`) | `BCAT` | 5; 6 once the first expression index activates it (since v0.13.0); 7 once the first entity link is declared (since v0.19.0) | 1, 2, 3, 4 (and 5/6 where the newer format was never activated) | reject `unsupported catalog version` |
| Catalog LSN sidecar (`catalog.lsn`) | none (raw `u64` LE) | n/a | absent (durable LSN reads as 0) | n/a (value-only file) |
| B+tree index (`*.idx`) | `BIDX` | 1 (unique column indexes), 2 (expression indexes, since v0.13.0), 3 (non-unique column indexes, since v0.16.0) | 1, 2; a non-unique column index found below 3 is rebuilt from the heap on open | reject `unsupported btree version` |
| Heap file (`*.heap`) | `PHEAP` in page-0 superblock | 2; 3 once the first overflow chain is written (since v0.11.0) | 1 (no superblock, pre-v0.5.0) | reject `unsupported heap format version` |
| Heap page | flags high nibble | 1 | 0 | reject `unsupported page format version` |
| Row payload | `PROW` prefix | 1 (fully inline rows); 2 only for rows carrying a spilled value (since v0.11.0) | 0 (no prefix, pre-v0.5.0) | reject `unsupported row format version` |
| WAL (`wal.log`) | `PWAL` file header | 1 | 0 (records at byte 0, pre-v0.5.0) | reject `unsupported WAL format version` |
| Retained sync segment (experimental) | `PRUL` header + `RULF` footer | 1 | none | reject `unsupported retained segment format version` |

## Heap files

New heap files reserve page 0 for a `PageType::Meta` superblock. Data pages
start at page id 1. The superblock stores `PHEAP`, heap format version, flags,
page size, and the first data page id. Existing heap files whose page 0 is not a
meta superblock are opened as legacy heap v1.

Superblock layout, as byte offsets into page 0 (the 20-byte page header comes
first):

| Offset | Size | Field |
| ---: | ---: | --- |
| 20 | 5 | `PHEAP` |
| 25 | 2 | heap format version (`u16` LE) |
| 27 | 2 | flags (`u16` LE, 0) |
| 29 | 2 | page size (`u16` LE, 4096) |
| 31 | 4 | first data page (`u32` LE, 1) |
| 35 | 4 | written-page count (`u32` LE), since v0.31.0 |

The written-page count is the number of pages of the file known to be on disk:
every page below it was written and then fsynced. The heap raises it after the
fsync of a flush (a checkpoint, or a clean close), writing and fsyncing the
superblock again, and never lowers it. It is not raised while a statement that
can still roll back the file's length is open, on a read-only handle, or for a
legacy v1 heap.

Builds before v0.31.0 never wrote these 4 bytes, so they read as 0, which means
"no count recorded" and checks nothing. Those builds also never read them, so a
heap carrying a count opens on an older build unchanged (it simply goes
unchecked there). This is not a format version bump.

What the count decides:

- A heap file shorter than its count was truncated. It is refused with
  `CorruptData`: pages that were fsynced cannot disappear in a crash, and the
  write-ahead log that described them was emptied by the checkpoint that
  recorded the count.
- Below the count, a page whose page type byte is 0 (a page that reads back as
  all zeros) lost a write that had reached disk. It is refused with
  `PageCorrupt`, at open and on every cold read, and by `verify_integrity`.
- At or past the count, a page of zeros is still the state a crash leaves
  (a page allocated after the last fsync), and so is a file that ends early.
  The open sweep rewrites such a page as an empty data page, as it always has,
  and WAL replay puts back every committed row it held.

The rule asks for a page type, not for a checksum, so a legacy page written
before page checksums still opens below the count (see "Page checksums").

The count describes the file that recorded it. Restoring an incremental backup
chain assembles a heap from pages of different snapshots, and an increment
taken before v0.31.0 may not ship page 0, so the restored superblock can come
from an earlier snapshot (even of a dropped table's longer heap). When page 0
did not ship, the restore clears the count; the heap opens unchecked and
records a fresh count at its first checkpoint.

Since v0.31.0 a new heap page is allocated as a blank, stamped data page rather
than a block of zeros, so a page that is allocated and then never filled (a
rolled-back statement, a gap WAL replay grows the file through) is a valid
empty page on disk, not a zero page.

### Schema-change rewrite file (`{table}.heap.rewrite`)

`alter <T> add column` and `drop column` build the table's new heap in a
transient file beside it, `{table}.heap.rewrite`, in the ordinary heap format.
The ALTER's WAL record is fsynced before the file is created. The statement
fsyncs the new heap once it is complete, renames it over `{table}.heap`, and
fsyncs the directory, so the table's heap file is always either the old heap or
the new one, after a crash or a power loss alike. `catalog.bin` is rewritten
after the rename.

The file exists only while an ALTER runs, or after a crash or failure stopped
one before its rename. Nothing reads it: recovery replays the ALTER from the WAL
and builds a fresh one. A read-write open removes it for every table the catalog
names; a read-only open leaves the directory untouched. PowDB's own backups never
copy it, because they take a table's file names from the catalog. A
filesystem-level copy of a live data directory made during an ALTER can hold
one. It is safe to delete, and the next read-write open deletes it anyway.

## Page checksums

Every page flushed by the write path carries a CRC32 stamped into its header
(the checksum flag in the high nibble alongside the page format version). Cold
reads verify it; the hot mmap scan path deliberately does not, because
re-hashing 4KB per page on the critical path would erase the scan wins.

Since v0.20.0 the heap open scan verifies every page it reads instead of
skipping unreadable ones, so a corrupt page makes the database refuse to open
with a typed `PageCorrupt` error. That check runs before WAL replay: the
previous behavior deferred the failure to the first read that touched the page,
and a corrupt page that later panicked under `panic = "abort"` put a supervised
server into a permanent restart loop. There is no salvage or skip-corrupt-pages
mode; recover by restoring a backup. `HeapFile::verify_integrity()` scans a whole
file on demand for a scrub that does not depend on which read path serves a page.

Verification is validate-if-present: a page whose checksum flag is clear is
read as a legacy page written before checksums (v0.4.1) and is not checked. A
writable open stamps such a page. A block of zeros also has the flag clear, so
on its own this rule read a zeroed page as an empty legacy page. Since v0.31.0
the heap's written-page count closes that gap (see "Heap files"): below the
count, a page without a page type is refused.

The count does not refuse a legacy page that carries its page type. A restored
directory can hold one below its count: the open sweep stamps a legacy page in
place without changing its LSN, so an incremental backup taken after that does
not ship the stamped image, and the restore pairs the older image with the
newer superblock.

## Rows

New row bytes are `PROW` + `u16 version` + the legacy compact row body. The body
still begins with its `u16` body length, followed by the null bitmap, fixed
region, variable-offset table, and variable data. This keeps legacy row decoding
available while giving new rows a front-door version guard.

Since v0.31.0 a row whose bytes do not fit its table's column layout (an offset
or a field outside the row) is a `CorruptData` error from every decoder, and so
from the query that read it. Before, the decoder sliced out of bounds, which
under the release profile's `panic = "abort"` killed the process on each read.

## WAL

New WAL files start with `PWAL`, `u16 version`, and `u16 flags`; records begin at
byte 8. Legacy WAL files without the magic continue to replay from byte 0. A bad
or future `PWAL` version is rejected instead of being interpreted as a record.

## Catalog LSN sidecar

Since v0.8.0 the data directory holds a `catalog.lsn` sidecar next to
`catalog.bin`: an 8-byte little-endian `u64` recording the durable page-LSN
high-water mark, written via a temp-file-and-rename. It carries no magic or
version — it is a value-only file. A database written before v0.8.0 has no
sidecar; its durable LSN reads as `0`, and the file is created on the next
durable write, so older databases and backups open unchanged.

## Entity link cardinality byte (catalog v7)

The catalog v7 links section stores one `u8` per link for its cardinality
(`0` to-one, `1` to-many). **Since v0.22.0 that byte is advisory and the engine
never reads it back.**

Cardinality is not a stored property: it is a consequence of whether the link's
target key carries a unique index, and that can change after the link is
declared (`alter <Target> add unique .<key>`). Every surface that reports or
enforces cardinality (link traversal, `describe`, `schema links`, `explain`)
derives it from the current catalog at the moment of the read. Earlier versions
derived it once at declare time and stored the answer, so `link` before
`unique` froze a link as to-many permanently.

Consequences for on-disk data:

- The byte is still written, at its existing offset, with the value the
  derivation returned at declare time. The v7 layout is unchanged and files
  written by v0.19.0 through v0.21.x remain byte-compatible in both directions.
- The byte is **not** kept in step with later DDL, and nothing repairs it on
  open. A database whose link was declared before the unique index carries a
  byte that disagrees with the schema, and that is expected and harmless.
- Do not use it as a source of truth in a tool that reads `catalog.bin`
  directly. Derive cardinality the way the engine does: a link is to-one if and
  only if its target key has a unique index in the same catalog.

## Retained sync segment (experimental)

The experimental embedded-sync substrate (v0.8.0, `powdb-sync`, opt-in via
`sync-enable`) writes retained replication-unit log segments guarded by a `PRUL` header
(magic + `u16` format version, currently `1`) and a trailing `RULF` footer.
An unrecognized magic or a future version is rejected rather than decoded.
This format is not part of the stable data directory and is only present when
embedded sync is enabled.

## Compatibility rule

Readers may accept older versions only through an explicit compatibility branch.
They must never silently reinterpret a recognized magic with an unknown version.
Any new durable structure must add its magic/version constants and tests before
it is used by production code.

### Datetime index compatibility (unreleased)

Earlier writers could put integer and datetime tags in the same non-unique
timestamp index. The **heap** still contains the correct microseconds. On
open, PowDB detects the legacy integer prefix and rebuilds that index from
live rows, removing stale entries as well as correcting sort order. A writable
open saves the rebuilt index; a read-only open rebuilds in memory without
changing the snapshot. Allow for one table scan per affected index on upgrade.
The BIDX version and row encoding are unchanged.

## Format version support policy

What the current release (v0.30.0) supports:

- **Reads:** every on-disk version listed in the table above, which is every
  version any released PowDB has ever written. No released data directory is
  currently unreadable by the current release.
- **Writes:** always the current version for anything newly written. Some
  version bumps are activated lazily so that untouched databases stay openable
  by older binaries: catalog v6 on the first expression index (v0.13.0),
  catalog v7 on the first entity link (v0.19.0), heap v3 and row v2 on the
  first overflow spill (v0.11.0), and the b+tree v3 rebuild of pre-v3
  non-unique column indexes on first writable open (v0.16.0). A database that
  never declares an entity link stays at its current catalog version and opens
  unchanged on an older binary.

The commitment:

1. Every release reads every version a previous release could write, through
   an explicit compatibility branch, until that branch is retired under the
   deprecation mechanism below.
2. Writers always emit the current version (lazily-activated versions count as
   current once triggered); no release writes a superseded version.
3. Unknown or future versions always fail loudly with an
   `unsupported ... version` error, never a silent misread.

Deprecation mechanism. A legacy read branch may be removed only when all of
the following hold:

- At least **4 minor versions** have shipped since the last release whose
  writer could produce that version (the superseding release). Example: a
  format superseded in v0.16.0 keeps its read branch through at least v0.19.x
  and becomes *eligible* for removal in v0.20.0. Eligible is not scheduled: the
  pre-v3 index rebuild reached that point in v0.20.0 and stayed. See Current
  status below.
- A **stepping-stone release** exists that migrates the structure to a current
  version automatically (rewrite-on-open, lazy bump on first touch, or index
  rebuild-on-open), or, failing that, a documented offline migration exists
  (back up with the old release, restore with the new one).
- The release that removes the branch **names the stepping-stone in its
  release notes** ("data directories written before vX must first be opened by
  a release in the vX..vY range"), and after removal the version is rejected
  loudly, never misread.

Index files (`BIDX`) are a special case: an index is always rebuildable from
the heap, so a superseded index version may be served by automatic
rebuild-on-open instead of a byte-level compatibility read (this is how pre-v3
non-unique column indexes are handled since v0.16.0). The rebuild path itself
follows the same 4-minor-version retention rule before any removal.

Current status: nothing is scheduled for removal. The oldest branches (heap
v1, row v0, WAL v0, catalog v1-v4, all superseded by v0.7.0 or earlier) have
long passed the 4-minor-version floor but stay in place because they are small
and tested; any future removal will follow the mechanism above and be called
out in the changelog one release in advance.
