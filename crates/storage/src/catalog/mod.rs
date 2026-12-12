use crate::btree::{BTree, BoundedRangeEstimate, IndexStats};
use crate::error::StorageError;
use crate::heap::{DirtyPageBudget, HeapFile, RedoOutcome};
use crate::page::{UpdateFit, OVERFLOW_CHAIN_END, OVERFLOW_PAYLOAD_CAP};
use crate::row::{encode_row_v2_into, plan_spill, OverflowStub, MAX_VALUE_SIZE};
use crate::stored_json_path::{StoredJsonPathSegmentV1, StoredJsonPathV1};
use crate::table::{OnDiskSlot, Table};
use crate::types::*;
use crate::wal::{Wal, WalDurabilityTicket, WalRecord, WalRecordType, WalSyncMode};
use rustc_hash::FxHashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{debug, info, warn};

static NEXT_STRUCTURE_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_structure_generation() -> u64 {
    NEXT_STRUCTURE_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Reject an encoded row that exceeds the single-page capacity BEFORE it is
/// appended to the WAL. The heap performs the same check at its own insert/
/// update boundary, but the update paths log to the WAL first — a logged
/// record whose row the heap then rejects would poison the next replay.
fn check_encoded_row_size(encoded: &[u8]) -> io::Result<()> {
    if encoded.len() > crate::page::MAX_ROW_DATA_SIZE {
        return Err(crate::error::StorageError::RowTooLarge {
            size: encoded.len(),
            max: crate::page::MAX_ROW_DATA_SIZE,
        }
        .into());
    }
    Ok(())
}

/// Validate that a name (table or column) is safe for use in file paths and
/// follows the identifier convention: starts with a letter or underscore,
/// followed by letters, digits, or underscores.
fn validate_identifier(kind: &str, name: &str) -> io::Result<()> {
    if name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {kind} name: must not be empty"),
        ));
    }
    let mut chars = name.chars();
    // Infallible: we returned early if `name.is_empty()` above.
    let first = chars.next().expect("non-empty name");
    if !first.is_ascii_alphabetic() && first != '_' {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {kind} name '{name}': must start with a letter or underscore"),
        ));
    }
    for ch in chars {
        if !ch.is_ascii_alphanumeric() && ch != '_' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "invalid {kind} name '{name}': must contain only letters, digits, and underscores"
                ),
            ));
        }
    }
    Ok(())
}

/// Validate a table name for path safety.
fn validate_table_name(name: &str) -> io::Result<()> {
    validate_identifier("table", name)
}

/// Validate a column name for path safety.
fn validate_column_name(name: &str) -> io::Result<()> {
    validate_identifier("column", name)
}

/// Refuse a schema that cannot store any row: its encoding with every value
/// missing already exceeds a page. `alter_table_add_column` checks this
/// before it logs anything; without the check the backfill rewrite failed on
/// the first row after the record was already in the WAL. The PowQL executor
/// runs the same check with its own wording before it reaches the catalog.
fn refuse_schema_with_no_room_for_a_row(schema: &Schema) -> io::Result<()> {
    let empty_row = vec![Value::Empty; schema.columns.len()];
    let size = crate::row::try_encode_row(schema, &empty_row)?.len();
    if size <= crate::page::MAX_ROW_DATA_SIZE {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "cannot store any row of '{}': its {} columns need {size} bytes even with every \
             value missing, and a row must fit {} bytes",
            schema.table_name,
            schema.columns.len(),
            crate::page::MAX_ROW_DATA_SIZE
        ),
    ))
}

/// The file a column index of `table` lives in. Two (table, column) pairs can
/// name the same file (`a`.`b_c` and `a_b`.`c` are both `a_b_c.idx`), which
/// is why index creation refuses a name another table's index already holds
/// (ENG-9349). The naming itself is on-disk format and is unchanged.
pub(crate) fn column_index_file_name(table: &str, column: &str) -> String {
    format!("{table}_{column}.idx")
}

/// Whether two data-directory file names can name one file: they are equal,
/// or differ only in ASCII letter case, which is the same file on a
/// case-insensitive file system (the macOS and Windows default). Table and
/// column names are ASCII (`validate_identifier`), so ASCII folding is the
/// whole story. Creation refuses a table or index whose file name matches an
/// existing one this way on every platform, so a data directory written on
/// Linux still opens correctly on macOS (ENG-9351).
fn same_file_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The refusal for an index whose file another index already uses, exactly
/// or in another letter case. Public so the PowQL executor can refuse a
/// `type` declaration with the same words before it creates anything.
pub fn column_index_file_conflict_message(
    table: &str,
    column: &str,
    other_table: &str,
    other_column: &str,
) -> String {
    let file = column_index_file_name(table, column);
    let other_file = column_index_file_name(other_table, other_column);
    if file == other_file {
        format!(
            "cannot create an index on '{table}.{column}': its file '{file}' is already used \
             by the index on '{other_table}.{other_column}'. Index files are named \
             '<table>_<column>.idx', so these two names collide; use a table or column name \
             that does not produce the same file name"
        )
    } else {
        format!(
            "cannot create an index on '{table}.{column}': its file '{file}' is the same file \
             as '{other_file}', which the index on '{other_table}.{other_column}' uses, on a \
             case-insensitive file system (the macOS and Windows default). Index files are \
             named '<table>_<column>.idx', and names that differ only in letter case are \
             refused on every platform so a data directory stays portable; use a table or \
             column name that does not produce the same file name"
        )
    }
}

/// The refusal for a table whose heap file is the file of an existing table
/// on a case-insensitive file system: `T.heap` and `t.heap` are one file on
/// macOS and Windows, and creating `t` there truncated `T`'s heap (ENG-9351).
/// `kind` is the noun the caller's language uses, `table` or `type`.
pub fn table_file_conflict_message(kind: &str, table: &str, other_table: &str) -> String {
    format!(
        "cannot create {kind} '{table}': its file '{table}.heap' is the same file as \
         '{other_table}.heap', which {kind} '{other_table}' uses, on a case-insensitive file \
         system (the macOS and Windows default), where creating it would wipe out \
         '{other_table}'. Names that differ only in letter case are refused on every platform \
         so a data directory stays portable; choose a name that differs from '{other_table}' \
         by more than letter case"
    )
}

/// On-disk catalog file: lists every table's schema so we can reopen them
/// after a restart. Format is a small custom binary blob (no serde dep).
///
/// Mission 3: version 2 appends a per-table list of indexed column names
/// after the column list, so indexes can be rehydrated on `Catalog::open`.
/// Version 1 files still load cleanly — they're treated as having zero
/// indexed columns, and the next `create_index` (or implicit rebuild on
/// first open, depending on the caller) will populate the list.
const CATALOG_FILE: &str = crate::data_dir::CATALOG_FILE;
/// Re-export of [`crate::data_dir::CATALOG_LSN_FILE`], kept here because
/// `powdb-backup` has imported it from this module since v0.4.5.
pub const CATALOG_LSN_FILE: &str = crate::data_dir::CATALOG_LSN_FILE;
const CATALOG_MAGIC: &[u8; 4] = b"BCAT";
/// Version 4 appends a per-table column-defaults section after the indexed
/// column list; version 5 appends an auto-increment column section after that.
/// Older files load cleanly (no defaults / no auto columns).
pub const LEGACY_CATALOG_VERSION: u16 = 5;
/// Version 6 (activated lazily since v0.13.0) appends the expression-index
/// section plus a next-index-id header field. A database that declares an
/// expression index but no relationship link stays at exactly this version.
pub const EXPRESSION_INDEX_CATALOG_VERSION: u16 = 6;
/// Version 7 appends a relationship-link section after the table entries (and
/// after each table's expression indexes) and before the trailing CRC. It
/// activates lazily on the first `create_link`, mirroring how v6 activates on
/// the first expression index; a link-free database stays byte-for-byte a v6
/// (or older) file forever.
pub const CATALOG_VERSION: u16 = 7;

/// Persisted metadata for a JSON-path expression index. Expression index files
/// are addressed only by `index_id`; canonical expression text never reaches a
/// filesystem path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpressionIndexMeta {
    pub index_id: u64,
    pub unique: bool,
    pub canonical_version: u16,
    pub canonical_text: String,
    pub json_path: StoredJsonPathV1,
}

/// Cardinality of a relationship link: whether the target key is backed by a
/// unique index/constraint. The fact lives in the index metadata and nowhere
/// else, and [`Catalog::derive_link_kind`] is the only thing that reads it.
///
/// The engine keeps no cached copy of the answer. The `u8` written into
/// [`LinkDef::kind`] is an advisory record of what the derivation returned when
/// the link was declared: it stays in the v7 catalog format so old and new
/// files stay byte-compatible, it is never resynced, and nothing in the engine
/// may branch on it. See `docs/FORMAT.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// N:1 scalar hop — the target key is unique, so a hop resolves to at most
    /// one target row (`0` on disk).
    ToOne,
    /// 1:N nested block — the target key is non-unique, so a hop can fan out to
    /// many target rows (`1` on disk).
    ToMany,
}

impl LinkKind {
    fn to_u8(self) -> u8 {
        match self {
            LinkKind::ToOne => 0,
            LinkKind::ToMany => 1,
        }
    }

    fn from_u8(tag: u8) -> io::Result<Self> {
        match tag {
            0 => Ok(LinkKind::ToOne),
            1 => Ok(LinkKind::ToMany),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown link kind tag: {other}"),
            )),
        }
    }
}

/// Persisted relationship-link metadata. A link is a read-only naming layer over
/// columns that already exist: it names a traversal path (`owner.name -> target`)
/// resolved through `local_key = target_key`. Links add no storage and enforce no
/// referential integrity on write; dropping a referenced table or column is
/// refused while the link exists (the same discipline indexes use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkDef {
    /// Owner table the link is declared on. Registry key part 1.
    pub owner_type: String,
    /// Traversal name (`o.<name>...`). Unique per owner type. Registry key part 2.
    pub name: String,
    /// Target table the link resolves to. Must exist at declare time.
    pub target_type: String,
    /// Column on the owner supplying the join value.
    pub local_key: String,
    /// Column on the target matched against `local_key`.
    pub target_key: String,
    /// ADVISORY ONLY. Whatever [`Catalog::derive_link_kind`] returned at the
    /// moment the link was declared, kept so the v7 on-disk layout does not
    /// change. It is deliberately never refreshed, so it goes stale as soon as
    /// `alter <Target> add unique .<key>` runs after the link, and it is wrong
    /// in every database written by the declare-order-dependent versions.
    ///
    /// Never branch on this field. Every correctness decision (traversal gates,
    /// `describe`, `schema links`) must call [`Catalog::link_kind`] or
    /// [`Catalog::derive_link_kind`], which read index uniqueness live.
    pub kind: LinkKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexKeySource {
    Column {
        column: String,
    },
    Expression {
        index_id: u64,
        canonical_version: u16,
        canonical_text: String,
        json_path: StoredJsonPathV1,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexMetadata {
    pub unique: bool,
    pub source: IndexKeySource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexOrderDirection {
    Asc,
    Desc,
}

/// Expression-index artifacts live in a filename namespace disjoint from
/// legacy column indexes. Column indexes always end in `.idx`; expression
/// indexes always end in `.eidx`. Keeping the extension distinct prevents a
/// table/column underscore decomposition from ever aliasing an expression ID.
pub fn expression_index_file_name(table: &str, index_id: u64) -> String {
    format!("{table}_{index_id}.eidx")
}

/// Mission 2 (durability): the single shared WAL file lives under the catalog's
/// data directory with this name. One WAL covers every table in the catalog.
const WAL_FILE: &str = crate::data_dir::WAL_FILE;
const SYNC_STATE_DIR: &str = ".powdb-sync";
const SYNC_IDENTITY_FILE: &str = "identity.json";

/// WAL batch size: flush auto-triggers after this many records, in addition
/// to the explicit `wal.flush()` each top-level mutation does. Kept small so
/// the tests see a predictable amount of buffering.
const WAL_BATCH_SIZE: usize = 64;

/// Cushion added to the per-replay page ceiling, on top of one page per
/// record. Absorbs pages a crashed session allocated around the ones its
/// records account for (a heap superblock, a batched allocation) without
/// letting a crafted page id grow the file unboundedly.
const REPLAY_PAGE_SLACK: u64 = 64;

/// Refuse a WAL record whose target page lies beyond what the log could have
/// legitimately grown the heap to. Both `HeapFile::insert_at` and
/// `HeapFile::write_overflow_page` grow the file one page at a time up to the
/// id they are handed, so an unbounded id means the open hangs while it fills
/// the disk (a `u32::MAX` page id is 16 TiB).
fn check_replay_page(
    table: &str,
    what: &str,
    page_id: u32,
    ceiling: u64,
) -> Result<(), StorageError> {
    if u64::from(page_id) > ceiling {
        return Err(StorageError::WalReplay(format!(
            "table '{table}': {what} record targets page {page_id}, beyond the {ceiling}-page replay ceiling"
        )));
    }
    Ok(())
}

/// Name the table in a heap replay refusal. The heap knows the page and slot
/// that did not match the log, not which table it belongs to. Any other error
/// (an I/O failure, a corrupt page) passes through unchanged so its kind
/// survives.
fn with_replay_table(table: &str, error: io::Error) -> io::Error {
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<StorageError>())
    {
        Some(StorageError::WalReplay(message)) => {
            StorageError::WalReplay(format!("table '{table}': {message}")).into()
        }
        _ => error,
    }
}

/// A replay refusal for a row record: the page does not match the log.
fn replay_refusal(table: &str, rid: RowId, why: &str) -> io::Error {
    StorageError::WalReplay(format!(
        "table '{table}': replay: page {} slot {}: {why}; the heap does not match the write-ahead log",
        rid.page_id, rid.slot_index
    ))
    .into()
}

/// Where the last committed write of one row sits in the replayed log.
#[derive(Debug, Clone, Copy)]
struct LastWrites {
    /// Index of the last committed Update or Delete record naming the row.
    write: usize,
    /// Index of the last committed Delete record naming the row.
    delete: Option<usize>,
}

/// Where the last committed writes of each row sit in a replayed log.
///
/// A RowId names a row only within one instance and one layout of its table.
/// DROP TABLE followed by CREATE TABLE of the same name starts a new heap
/// whose slots reuse the old instance's RowIds, and an ALTER rewrite can move
/// rows to other slots. So rows are keyed by the table's *segment*: the
/// stretch of the log between two DDL records that name the table. A write in
/// one segment never explains a record in another.
struct LaterWrites {
    /// Segment of each Insert, Update and Delete record; `u32::MAX` for any
    /// other record.
    segment: Vec<u32>,
    last: FxHashMap<(u32, RowId), LastWrites>,
}

impl LaterWrites {
    /// The last committed writes of the row that record `index` names.
    fn of(&self, index: usize, rid: RowId) -> Option<LastWrites> {
        self.last.get(&(self.segment[index], rid)).copied()
    }
}

/// For each row a committed Update or Delete record names, where its last
/// such records sit in `records`.
///
/// A page can reach disk holding changes newer than its LSN: every writer
/// stamps now, but data directories written before this fix have such pages,
/// and so does a page replay itself held back (see `HeldPage`). Redoing an
/// older record onto that page can find its row deleted, its slot holding a
/// later version, or no room for an older and larger version. Each is
/// expected exactly when a later committed write of the same row is still to
/// come: that write sets the row's final state, so the older record has
/// nothing left to contribute. Without one, the page does not match the log.
fn committed_row_writes(records: &[WalRecord], committed: &[bool]) -> LaterWrites {
    // Segment ids, dense from 0. Table names borrow from the records, so
    // building this allocates per table and per DDL record, not per row.
    let mut generation: FxHashMap<&str, u32> = FxHashMap::default();
    let mut segments: FxHashMap<(&str, u32), u32> = FxHashMap::default();
    let mut segment = vec![u32::MAX; records.len()];
    let mut last: FxHashMap<(u32, RowId), LastWrites> = FxHashMap::default();
    for (index, rec) in records.iter().enumerate() {
        let is_delete = match rec.record_type {
            WalRecordType::DdlCreateTable
            | WalRecordType::DdlDropTable
            | WalRecordType::DdlAddColumn
            | WalRecordType::DdlDropColumn => {
                if let Some(name) = wal_record_table_name(rec) {
                    *generation.entry(name).or_insert(0) += 1;
                }
                continue;
            }
            WalRecordType::Insert => false,
            WalRecordType::Update => false,
            WalRecordType::Delete => true,
            _ => continue,
        };
        let Some((name, rid, _)) = decode_wal_payload_ref(&rec.data) else {
            continue;
        };
        let key = (name, generation.get(name).copied().unwrap_or(0));
        let next_id = segments.len() as u32;
        let id = *segments.entry(key).or_insert(next_id);
        segment[index] = id;
        if rec.record_type == WalRecordType::Insert || !committed[index] {
            continue;
        }
        let entry = last.entry((id, rid)).or_insert(LastWrites {
            write: index,
            delete: None,
        });
        entry.write = index;
        if is_delete {
            entry.delete = Some(index);
        }
    }
    LaterWrites { segment, last }
}

/// Which records of a replayed log replay passes over: records of a table
/// instance that does not survive to the end of the log, and DDL records the
/// catalog file and the heap already reflect. `None` when no record
/// qualifies, which is every log without DDL.
///
/// DDL does not checkpoint, so one log can hold the row records of a table,
/// `DdlDropTable`, `DdlCreateTable` of the same name and the row records of
/// the new instance. Both instances use the same heap file name and the same
/// RowIds, so replaying the first instance's records onto the second's heap
/// finds slots and pages it never had.
///
/// - A row, overflow or ALTER record for a table that a later `DdlDropTable`
///   in the log removes is moot: the drop discards that heap whatever it
///   holds. This holds for recovery and for an applied stream alike.
///
/// The other rules hold on recovery only (`catalog_is_current`). All three
/// rest on one precondition: every DDL statement whose record is followed by
/// another DDL record in the log finished, heap flush and catalog write
/// included. A DDL statement logs its record first, then changes the heap and
/// rewrites `catalog.bin`. When a step after the record fails, the statement
/// poisons the handle ([`Catalog::abandon_after_logged_ddl`]) and a poisoned
/// handle refuses DDL, so nothing more is logged before the next open settles
/// the statement from the log. A crash ends the log the same way. A refused
/// statement logs nothing: every DDL refusal, ALTER's included, comes before
/// its record is appended (ENG-9348). Only a log written by an earlier build
/// breaks the precondition. Such a build logged a required column before
/// `alter_table_add_column` refused it for a table that had rows, and left the
/// handle usable. It also kept the handle usable after an accepted ADD's
/// catalog save failed. A subsequent refusal then left *both* records absent
/// from the catalog. See `recover_required_add_prefix` for the earlier ADDs
/// and `refused_add_required_column` for the last.
///
/// - When the catalog names a table whose last create or drop record in the
///   log is a create, it already describes that last instance, and its heap
///   file is that instance's heap. The catalog also lists every index
///   created on the instance, which no log record carries. Its create and
///   drop records are moot as well, and its rows replay onto its own heap
///   like any other table's. Replaying them instead deleted that heap and its
///   index files and rebuilt the table from the create record alone, without
///   its indexes.
/// - Apart from that legacy exception, an ALTER record that a later ALTER
///   of the same table follows is moot: its heap rewrite and barrier stamp
///   are on disk and the catalog reflects it. The replay arms decide "already
///   applied" by whether the catalog has the column, which describes the
///   catalog's last schema, not the schema at this record. After `add x`,
///   `drop x`, `add x` in one log the catalog has `x` at the drop, so replay
///   rewrote a heap that was already in its final layout, twice, and the row
///   records after the last add then named RowIds those rewrites had moved.
///   The table's last ALTER keeps the column check: the catalog holds either
///   the schema before it or the schema after it, and the column tells the
///   two apart. When it holds the schema before it, the heap may already be
///   rewritten; `alter_rewrite_reached_disk` tells.
/// - A create record that is the last record naming its table, follows the
///   table's last drop, and whose table the catalog does not name is an
///   unfinished create: the statement logged it and then crashed or failed
///   before its catalog rewrite, which is its commit point. It was never
///   acknowledged. Replay rolls it back: the record is moot, and
///   [`MootRecords::unfinished_creates`] names it so the files it may have
///   written go too. Replaying it instead built the table from the record
///   alone, which carries no indexes, so `type X { unique id ... }` came back
///   as a table without its unique index (ENG-9346). The precondition says
///   nothing follows such a record; a log from a build that kept a handle
///   usable after a failed create can hold rows for the table after it, and
///   then the create replays as before so those rows keep their table.
fn moot_table_records(
    records: &[WalRecord],
    catalog_is_current: bool,
    catalog_tables: &FxHashMap<String, usize>,
) -> Option<MootRecords> {
    let mut last_drop: FxHashMap<&str, usize> = FxHashMap::default();
    let mut last_create: FxHashMap<&str, usize> = FxHashMap::default();
    let mut last_alter: FxHashMap<&str, usize> = FxHashMap::default();
    for (index, rec) in records.iter().enumerate() {
        let lasts = match rec.record_type {
            WalRecordType::DdlDropTable => &mut last_drop,
            WalRecordType::DdlCreateTable if catalog_is_current => &mut last_create,
            WalRecordType::DdlAddColumn | WalRecordType::DdlDropColumn if catalog_is_current => {
                &mut last_alter
            }
            _ => continue,
        };
        if let Some(name) = wal_record_table_name(rec) {
            lasts.insert(name, index);
        }
    }
    // A table's last create, when no drop follows it, is either in the
    // catalog already or an unfinished create (see above).
    last_create.retain(|name, created| last_drop.get(name).is_none_or(|dropped| dropped < created));
    let mut unfinished: FxHashMap<&str, usize> = last_create
        .iter()
        .filter(|(name, _)| !catalog_tables.contains_key(**name))
        .map(|(name, created)| (*name, *created))
        .collect();
    if let Some(first) = unfinished.values().min().copied() {
        for (index, rec) in records.iter().enumerate().skip(first + 1) {
            if let Some(name) = wal_record_table_name(rec) {
                if unfinished.get(name).is_some_and(|&created| created < index) {
                    unfinished.remove(name);
                }
            }
        }
    }
    // The tables the catalog already holds as their last created instance.
    last_create.retain(|name, _| catalog_tables.contains_key(*name));
    if last_drop.is_empty()
        && last_create.is_empty()
        && last_alter.is_empty()
        && unfinished.is_empty()
    {
        return None;
    }
    let mut moot = vec![false; records.len()];
    let mut alter_prefixes: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for (index, rec) in records.iter().enumerate() {
        let Some(name) = wal_record_table_name(rec) else {
            continue;
        };
        let dropped_later = last_drop.get(name).is_some_and(|&dropped| dropped > index);
        // Keep only the surviving instance's earlier ALTERs and intervening
        // row records, grouped by final ALTER. No per-ADD suffix scans.
        if let Some(&last) = last_alter
            .get(name)
            .filter(|&&last| !dropped_later && index < last)
        {
            match rec.record_type {
                WalRecordType::DdlAddColumn | WalRecordType::DdlDropColumn => {
                    alter_prefixes.entry(last).or_default().push(index);
                }
                WalRecordType::Insert | WalRecordType::Update | WalRecordType::Delete => {
                    if let Some(prefix) = alter_prefixes.get_mut(&last) {
                        prefix.push(index);
                    }
                }
                _ => {}
            }
        }
        moot[index] = match rec.record_type {
            WalRecordType::DdlCreateTable | WalRecordType::DdlDropTable => {
                last_create.contains_key(name) || unfinished.get(name) == Some(&index)
            }
            WalRecordType::DdlAddColumn | WalRecordType::DdlDropColumn => {
                dropped_later || last_alter.get(name).is_some_and(|&last| last > index)
            }
            _ => dropped_later,
        };
    }
    let mut unfinished_creates: Vec<usize> = unfinished.into_values().collect();
    unfinished_creates.sort_unstable();
    Some(MootRecords {
        moot,
        alter_prefixes,
        unfinished_creates,
    })
}

/// What [`moot_table_records`] decided for one replayed log.
struct MootRecords {
    /// Per record: replay passes over it.
    moot: Vec<bool>,
    /// Final ALTER index -> previous ALTERs and row writes of that instance.
    alter_prefixes: FxHashMap<usize, Vec<usize>>,
    /// The create records among them that replay rolls back, in log order.
    /// Each one's table is absent after replay, so the heap and index files
    /// its statement may have written before the crash are removed.
    unfinished_creates: Vec<usize>,
}

/// Whether an ALTER record that the catalog does not reflect yet already
/// rewrote the heap on disk.
///
/// The live statement writes every row into a new heap file, stamps every
/// page of it with the record's LSN, syncs it, renames it over the table's
/// heap file, and only then rewrites `catalog.bin` (ENG-9350). The rename is
/// atomic, so the table's heap file is either the old one, which nothing
/// stamps with that LSN, or the new one, every page of which carries it.
/// Records after the ALTER in the log carry higher LSNs, and a statement that
/// fails after its record poisons the handle, so no such record follows an
/// ALTER the catalog does not reflect. So every page at the barrier means the
/// new heap is in place and only the catalog write is missing: it failed, or
/// a crash came between the two. The rows are then already in the new
/// layout, and the replay arm only rebuilds the indexes for the new schema
/// instead of rewriting the rows a second time.
///
/// An `add column` on a table with no rows keeps its heap file and stamps it
/// in place. A crash partway through that stamp can leave some pages at the
/// barrier and some not, which is harmless: there is no row to decode either
/// way, and the replay arm rewrites nothing for a table with no rows.
///
/// A refused ALTER never reaches this: every refusal comes before the record
/// is logged (ENG-9348), so a refused statement leaves nothing to replay. A
/// log written by an earlier build can still hold one, and the replay arm
/// skips it before asking (see `refused_add_required_column`).
fn alter_rewrite_reached_disk(heap: &HeapFile, lsn: u64) -> bool {
    lsn > 0 && heap.all_pages_at_min_lsn(lsn)
}

/// v0.30 logged an ADD's position from the *in-memory* schema, even when it
/// then refused the ADD. Between two missing required ADDs, an advance of
/// one position means the first was accepted; an unchanged position means
/// refusal. Check the barrier and the intervening committed rows too: a
/// position alone is not proof (storage callers supply it themselves).
///
/// Only a suffix absent from the catalog can be pending. Stop at a reflected
/// ALTER; in particular, never resurrect an ADD superseded by a DROP. These
/// earlier records stay moot for physical redo: required ADDs never backfill
/// and the accepted ones already stamped the heap. The final ALTER still
/// goes through normal replay, with the correct input schema.
fn recover_required_add_prefix(
    tbl: &mut Table,
    records: &[WalRecord],
    committed: &[bool],
    prefix: &[usize],
    last: &WalRecord,
) -> io::Result<()> {
    use WalRecordType::{DdlAddColumn, DdlDropColumn, Insert, Update};
    let table = tbl.schema.table_name.clone();
    let invalid = |why: &str| {
        StorageError::WalReplay(format!(
            "table '{table}': cannot recover ALTER sequence ending at LSN {}: {why}",
            last.lsn
        ))
    };
    let mut names: rustc_hash::FxHashSet<_> =
        tbl.schema.columns.iter().map(|c| c.name.clone()).collect();
    let stamp = (tbl.heap.first_data_page() != 0).then(|| tbl.heap.page_lsn(0));
    let mut pending = Vec::new();
    let mut rewrites = 0;
    let mut anchor = None;
    let mut cancelled = false;
    let mut unmatched = false;
    let mut next_add_position = None;
    let mut seen = rustc_hash::FxHashSet::default();
    let mut surviving = tbl.schema.columns.iter().rev();
    let mut later_drops = 0usize;
    let earlier = prefix
        .iter()
        .enumerate()
        .rev()
        .map(|(i, &index)| (i, &records[index]));
    for (offset, rec) in std::iter::once((prefix.len(), last)).chain(earlier) {
        let (name, add) = match rec.record_type {
            DdlAddColumn => {
                let (_, col) = decode_ddl_alter_add_column(&rec.data)
                    .ok_or_else(|| invalid("malformed ADD"))?;
                (col.name.clone(), Some(col))
            }
            DdlDropColumn => {
                let (_, name) = decode_ddl_alter_drop_column(&rec.data)
                    .ok_or_else(|| invalid("malformed DROP"))?;
                (name, None)
            }
            _ => continue,
        };
        let reflected = names.contains(&name) == add.is_some();
        // Walk backwards across DDL only. A refused required ADD consumes
        // no ordinal; a subsequent ADD at that same position proves that
        // the first did not change the layout. A DROP breaks this evidence.
        let refused = add.as_ref().is_some_and(|col| {
            col.required && next_add_position == Some(col.position) && stamp != Some(rec.lsn)
        });
        next_add_position = add.as_ref().map(|col| col.position);
        // ADD appends, so the latest surviving ADD for each name must
        // describe the catalog suffix in reverse order. Later DROPs can
        // shift a column left but cannot reorder surviving columns. Check
        // every definition, not just the first apparent catalog match.
        let latest = anchor.is_none()
            || (!refused && anchor.as_ref() != Some(&name) && !seen.contains(&name));
        if let Some(col) = &add {
            if reflected && latest {
                let fits = surviving.next().is_some_and(|stored| {
                    stored.name == col.name
                        && stored.type_id == col.type_id
                        && stored.required == col.required
                        && col
                            .position
                            .checked_sub(stored.position)
                            .is_some_and(|shift| usize::from(shift) <= later_drops)
                });
                if !fits {
                    return Err(invalid("reused column disagrees with catalog definition").into());
                }
            }
        } else {
            later_drops += 1;
        }
        if let Some(anchor) = &anchor {
            // A matching catalog can predate both ADD x and DROP x.
            // If another column's final change is missing too, even a
            // stamped DROP does not settle its layout (ADD x, ADD y,
            // DROP x). Ignore paired changes such as ADD/DROP/re-ADD.
            if anchor == &name {
                cancelled |= !reflected;
            } else if !refused && seen.insert(name) {
                unmatched |= !reflected;
            }
            if cancelled && unmatched {
                return Err(invalid("a repeated column name masks another layout change").into());
            }
        } else if reflected {
            // A stale catalog can also match an unfinished DROP or a
            // refused re-ADD. Its heap must cover the apparent change.
            if stamp.is_some_and(|lsn| lsn < rec.lsn) {
                return Err(invalid("ALTER not covered by the heap barrier").into());
            }
            anchor = Some(name);
        } else if let Some(col) = add.filter(|col| col.required) {
            pending.push((offset, col));
        } else {
            rewrites += 1;
        }
    }
    if pending.len() + rewrites < 2 {
        return Ok(());
    }
    // The normal last-ALTER path can settle one incomplete heap rewrite,
    // but it cannot know the input layout of a chain of missing changes.
    if rewrites != 0 {
        return Err(invalid("unresolved layout change between ALTERs").into());
    }
    pending.reverse();
    let mut barrier = None;
    let mut changed = false;
    for pair in pending.windows(2) {
        let (start, col) = &pair[0];
        let (end, next) = &pair[1];
        let lsn = records[prefix[*start]].lsn;
        if usize::from(col.position) != tbl.schema.columns.len() || names.contains(&col.name) {
            return Err(invalid("inconsistent column position or name").into());
        }
        if usize::from(next.position) == tbl.schema.columns.len() + 1 {
            names.insert(col.name.clone());
            tbl.schema.columns.push(col.clone());
            changed = true;
            barrier = Some(lsn);
        } else if next.position != col.position || stamp == Some(lsn) {
            return Err(invalid("column positions disagree with the heap barrier").into());
        }
        for &index in &prefix[start + 1..*end] {
            let rec = &records[index];
            if !committed[index] || !matches!(rec.record_type, Insert | Update) {
                continue;
            }
            if changed {
                tbl.refresh_layout();
                changed = false;
            }
            let (_, _, bytes) = decode_wal_payload_ref(&rec.data)
                .ok_or_else(|| invalid("malformed intervening row"))?;
            if !tbl.row_layout().fits_encoded_row(bytes) {
                return Err(invalid("incompatible intervening row layout").into());
            }
        }
    }
    if names.contains(&pending[pending.len() - 1].1.name) {
        return Err(invalid("duplicate column after accepted ADD").into());
    }
    if barrier.is_some() && stamp != barrier && stamp != Some(last.lsn) {
        return Err(invalid("missing heap barrier for earlier ADD").into());
    }
    if changed {
        tbl.refresh_layout();
    }
    if barrier.is_some() && stamp == barrier {
        // A later refusal has no barrier of its own. Even if it ends the
        // log, check already-flushed rows before a typed index rebuild.
        // Scan once for the entire chain, never once per refused ADD.
        for row in tbl.heap.scan() {
            if !tbl.row_layout().fits_encoded_row(&row?.1) {
                return Err(invalid("incompatible flushed row layout").into());
            }
        }
    }
    Ok(())
}

/// Built only on the first required ADD missing from the local catalog.
/// Only the last ALTER of a surviving instance is not moot. Group its
/// successors in one pass rather than searching the rest of the log per ADD.
/// Borrow even the rows already on disk: redo skips them by page LSN, but
/// they are just as much evidence of the layout the writer was using.
fn required_add_successors<'a>(
    records: &'a [WalRecord],
    committed: &[bool],
    moot: Option<&MootRecords>,
) -> FxHashMap<&'a str, Vec<&'a WalRecord>> {
    let mut later = FxHashMap::default();
    for (index, rec) in records.iter().enumerate() {
        if moot.is_some_and(|m| m.moot[index]) {
            continue;
        }
        let Some(name) = wal_record_table_name(rec) else {
            continue;
        };
        if rec.record_type == WalRecordType::DdlAddColumn {
            later.insert(name, Vec::new());
        } else if committed[index] {
            if let Some(rows) = later.get_mut(name) {
                rows.push(rec);
            }
        }
    }
    later
}

/// v0.30.0 kept the handle usable both after refusing a required ADD on a
/// nonempty table and after accepting it on an empty table but failing to
/// save the catalog (ENG-9354). In both cases the column is absent on disk.
/// Only the latter writer could have produced rows in the extended layout.
/// Intersect the possibilities across committed writes and already-flushed
/// rows; never use a typed decoder to try out a possibly wrong schema.
fn refused_add_required_column(
    tbl: &Table,
    col: &ColumnDef,
    lsn: u64,
    has_rows: bool,
    later: &[&WalRecord],
) -> io::Result<bool> {
    if later.is_empty() {
        // Also the rule for an applied stream: its heap represents the
        // statement's input, not a possibly newer local crash image.
        return Ok(has_rows);
    }

    let table = &tbl.schema.table_name;
    let invalid = |why: &str| {
        StorageError::WalReplay(format!(
            "table '{table}': cannot recover add required '{}' at LSN {lsn}: {why}",
            col.name
        ))
    };
    let mut extended = tbl.schema.clone();
    extended.columns.push(col.clone());
    let extended_layout = crate::row::RowLayout::new(&extended);
    let mut fits_old = true;
    let mut fits_new = true;
    let mut inserted = rustc_hash::FxHashSet::default();
    for rec in later {
        use WalRecordType::{Delete, Insert, Update};
        if !matches!(rec.record_type, Insert | Update | Delete) {
            continue;
        }
        let (_, rid, bytes) = decode_wal_payload_ref(&rec.data)
            .ok_or_else(|| invalid("malformed later row record"))?;
        if rec.record_type == Insert {
            inserted.insert(rid);
        } else {
            // An accepted ADD started empty. An update or delete of an
            // earlier row proves refusal, even if the heap is now empty.
            fits_new &= inserted.contains(&rid);
        }
        if rec.record_type != Delete {
            fits_old &= tbl.row_layout().fits_encoded_row(bytes);
            fits_new &= extended_layout.fits_encoded_row(bytes);
        }
    }
    if has_rows {
        // A flushed row in the new layout must have a corresponding
        // post-ADD insert. Stop at the first pre-existing row: at most
        // one more live row than the log supplied inserts can be visited.
        for row in tbl.heap.scan() {
            let (rid, bytes) = row?;
            fits_old &= tbl.row_layout().fits_encoded_row(&bytes);
            if !inserted.contains(&rid) {
                fits_new = false;
                break;
            }
            fits_new &= extended_layout.fits_encoded_row(&bytes);
        }
    }

    // Data page LSNs advance on subsequent writes. Only the superblock
    // (absent on legacy heaps) can still identify the ADD's own stamp.
    let stamped = lsn != 0 && tbl.heap.first_data_page() != 0 && tbl.heap.page_lsn(0) == lsn;
    match (fits_old, fits_new) {
        (false, true) => Ok(false),
        (true, false) if !stamped => Ok(true),
        (true, true) if stamped => Ok(false),
        (true, true) if inserted.is_empty() => Ok(true),
        (true, true) => Err(invalid("later rows fit both layouts").into()),
        _ => Err(invalid("incompatible row layout or heap evidence").into()),
    }
}

/// A data page replay may not stamp past `cap` yet, because an Update record
/// at `cap + 1` is still waiting to be applied (see `DeferredUpdate`). If the
/// page reached disk carrying a later LSN and the process died, the next
/// recovery would skip that record and lose the update.
#[derive(Debug, Clone, Copy)]
struct HeldPage {
    cap: u64,
    /// The highest LSN replay applied to the page, stamped once released.
    seen: u64,
}

/// An Update record that is the last committed write of its row but did not
/// fit when replay reached it. That happens on a page that reached disk
/// holding newer, larger versions of other rows than the ones the record was
/// logged next to. Every later record of the page brings those rows back to
/// their logged versions, and the page held the final versions of all its
/// rows at runtime, so the update fits once the rest of the log is applied.
#[derive(Debug)]
struct DeferredUpdate {
    table: String,
    rid: RowId,
    bytes: Vec<u8>,
}

/// Stamp a page replay just applied a record to, unless it is held.
fn stamp_replayed_page(
    heap: &mut HeapFile,
    held: &mut FxHashMap<String, FxHashMap<u32, HeldPage>>,
    table: &str,
    page_id: u32,
    lsn: u64,
) -> io::Result<()> {
    if let Some(page) = held
        .get_mut(table)
        .and_then(|pages| pages.get_mut(&page_id))
    {
        page.seen = page.seen.max(lsn);
        return heap.set_page_lsn(page_id, lsn.min(page.cap));
    }
    heap.set_page_lsn(page_id, lsn)
}

type WalArchiveCallback<'a> = &'a mut dyn FnMut(&Path, &[WalRecord]) -> io::Result<()>;

/// A hook that publishes WAL records somewhere durable before the log that
/// holds them is truncated.
///
/// Owned and shareable, unlike `WalArchiveCallback`, which is borrowed for
/// the duration of one call. The automatic checkpoint runs long after the open
/// that installed the hook, so it needs one it can keep. See
/// [`Catalog::install_auto_wal_archive`].
pub type WalArchiveHook =
    std::sync::Arc<dyn Fn(&Path, &[WalRecord]) -> io::Result<()> + Send + Sync>;

/// The refusal for a statement naming a table this catalog does not have.
///
/// Carries [`StorageError::TableNotFound`] as the `io::Error`'s source so the
/// server classifies it as the caller's mistake (the same class the query
/// layer's own `TableNotFound` gets) instead of an internal fault, while
/// keeping `io::ErrorKind::NotFound` for the callers that match on it.
fn table_not_found(table: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        StorageError::TableNotFound {
            table: table.to_string(),
        },
    )
}

/// Name of the first heap or index file in `data_dir`, if there is one. Used
/// to tell a damaged database (table files, no catalog) apart from a fresh
/// directory (nothing at all).
fn first_table_file(data_dir: &Path) -> io::Result<Option<String>> {
    let entries = match fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut found: Option<String> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".heap") || name.ends_with(".idx") {
            // Deterministic across filesystems: report the first by name.
            if found.as_ref().is_none_or(|current| name < *current) {
                found = Some(name);
            }
        }
    }
    Ok(found)
}

fn read_durable_lsn(data_dir: &Path) -> io::Result<u64> {
    let path = data_dir.join(CATALOG_LSN_FILE);
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    if bytes.len() != 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "catalog LSN sidecar has invalid length",
        ));
    }
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&bytes);
    Ok(u64::from_le_bytes(buf))
}

fn write_durable_lsn(data_dir: &Path, lsn: u64) -> io::Result<()> {
    let path = data_dir.join(CATALOG_LSN_FILE);
    let tmp_path = data_dir.join(format!("{CATALOG_LSN_FILE}.tmp"));
    let mut file = fs::File::create(&tmp_path)?;
    file.write_all(&lsn.to_le_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, &path)?;
    sync_directory(data_dir)?;
    Ok(())
}

#[cfg(all(unix, not(miri)))]
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

/// Miri cannot open a directory, so under miri there is no directory fsync.
#[cfg(any(not(unix), miri))]
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    let _ = path;
    Ok(())
}

#[cfg(test)]
thread_local! {
    static CATALOG_PERSIST_FAILPOINT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn take_catalog_persist_failpoint(stage: u8) -> bool {
    CATALOG_PERSIST_FAILPOINT.with(|failpoint| {
        if failpoint.get() == stage {
            failpoint.set(0);
            true
        } else {
            false
        }
    })
}

#[cfg(test)]
thread_local! {
    /// Test-only: the step at which `create_table_with_indexes` stops as a
    /// crash would. 1 is right after the create record, 2 after the heap
    /// file, 3 after the first index file, 4 after every index file and
    /// before the catalog rewrite. The statement poisons the handle,
    /// whose drop then writes nothing, so a reopen sees the directory exactly
    /// as that step left it.
    static CREATE_TABLE_CRASH_POINT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn take_create_table_crash_point(step: u8) -> bool {
    CREATE_TABLE_CRASH_POINT.with(|point| {
        if point.get() == step {
            point.set(0);
            true
        } else {
            false
        }
    })
}

enum CatalogPersistError {
    BeforeActivation(io::Error),
    AfterActivation(io::Error),
}

impl CatalogPersistError {
    fn into_io_error(self) -> io::Error {
        match self {
            Self::BeforeActivation(error) | Self::AfterActivation(error) => error,
        }
    }
}

fn max_record_lsn(records: &[WalRecord]) -> Option<u64> {
    records.iter().map(|record| record.lsn).max()
}

/// System catalog: registry of all tables.
///
/// Mission C Phase 18: tables live in a `Vec<Table>` addressed by a `slot`
/// index, with a parallel `FxHashMap<String, usize>` for name-based resolution.
/// DROP TABLE can move slots, so prepared fast paths pair a cached slot with the
/// O(1) structural generation below and fall back when any DDL invalidates it.
///
/// Earlier design (pre-Phase 18) held tables in a `FxHashMap<String, Table>`
/// directly. That meant the `insert_batch_1k` hot path paid an
/// `FxHash("User")` + bucket walk per row just to dispatch into the
/// table — about 20-40ns out of a 233ns budget.
/// Default WAL size that makes a finished statement checkpoint before the
/// next one starts: 64 MiB.
///
/// The WAL used to be truncated only on a clean close, so a process that
/// stayed up through a long write workload carried every record it had ever
/// written: tens of megabytes of disk after a few hundred thousand mutations,
/// and a replay of all of it if the process died. A bound turns both into a
/// constant. It is deliberately generous: the checkpoint flushes every dirty
/// heap page and index, so a small threshold would trade log size for
/// throughput. [`Catalog::set_wal_checkpoint_bytes`] changes it, and 0
/// restores the old grow-until-close behaviour.
pub const DEFAULT_WAL_CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;

pub struct Catalog {
    /// All tables, in insertion order. Indexed by `slot: usize`.
    tables: Vec<Table>,
    /// Name → slot index. Populated in sync with `tables` on every
    /// `create_table` / `open`.
    name_to_slot: FxHashMap<String, usize>,
    data_dir: PathBuf,
    /// Mission 2: shared write-ahead log owned by the catalog. Every
    /// mutation (insert/update/delete) records its intent here BEFORE
    /// touching the heap so a mid-write crash can be recovered from on the
    /// next open. Flushed to disk at the end of every top-level op.
    wal: Wal,
    /// Monotonic transaction-id counter. Autocommit statements may allocate
    /// multiple ids (one per row-level primitive), while explicit transactions
    /// reuse one id for the whole BEGIN..COMMIT scope.
    next_tx_id: u64,
    /// Active explicit transaction id, if any. Owned by the connection/session
    /// driving this catalog through `Engine`.
    active_tx_id: Option<u64>,
    /// Durable WAL byte offset captured at BEGIN. ROLLBACK truncates back to
    /// this boundary so auto-flushed uncommitted records cannot replay later.
    tx_start_len: Option<u64>,
    /// Autocommit row-mutation tx ids appended since the previous group commit.
    /// `commit_autocommit` writes commit markers for these ids before fsync.
    pending_autocommit_tx_ids: Vec<u64>,
    /// Has this catalog been cleanly checkpointed at least once since it
    /// was opened? Used by `Drop` to decide whether to treat its own flush
    /// as fatal (it isn't — we still try best-effort).
    checkpointed: bool,
    /// WAL size at which a completed statement triggers a checkpoint, or 0
    /// to leave the log to grow until close. See
    /// [`Self::set_wal_checkpoint_bytes`].
    wal_checkpoint_bytes: u64,
    /// Whether this catalog was opened through
    /// [`Catalog::open_with_wal_archive`], i.e. whether somebody is shipping
    /// this WAL somewhere. That hook is borrowed for the open and cannot be
    /// kept, so on its own this only says "do not truncate behind an archive
    /// stream you cannot publish to". See [`Self::checkpoint_if_wal_is_large`].
    wal_archive_hook_installed: bool,
    /// The hook the *automatic* checkpoint publishes through, when a caller has
    /// handed the catalog one it can keep. With this set the threshold
    /// checkpoint archives and then truncates, instead of having to leave the
    /// log alone. See [`Self::install_auto_wal_archive`].
    auto_wal_archive: Option<WalArchiveHook>,
    /// Catalog-level durable LSN. Heap page LSNs cover row mutations, but
    /// DDL-only changes can advance the WAL without touching a data page.
    durable_lsn: u64,
    /// Overflow-chain pages to return to their table's free list once the
    /// current EXPLICIT transaction commits (design 3.6 pending-free list).
    /// Populated only while `active_tx_id.is_some()`: a chain-replacing update
    /// or a delete inside a transaction cannot free its old chain immediately,
    /// because ROLLBACK resurrects the old row and its stub must still address a
    /// live chain. Autocommit mutations free immediately (no rollback window).
    /// Drained by `commit_transaction`; discarded (via reopen) by ROLLBACK.
    /// Entries are `(table_slot, chain_pages)`.
    pending_free_overflow: Vec<(usize, Vec<u32>)>,
    /// Catalog format currently active on disk. v6 activates lazily on the
    /// first successful expression-index metadata creation.
    active_catalog_version: u16,
    /// Global, durable, monotonically increasing expression-index identity.
    next_index_id: u64,
    /// Relationship-link registry, in declaration order (so serialization and
    /// the `links()` iterator are deterministic). Keyed logically by
    /// `(owner_type, name)`; uniqueness of that pair is enforced in
    /// `create_link`. Populated from disk on `open`. v7 activates on the first
    /// entry; a link-free catalog never writes the links section.
    links: Vec<LinkDef>,
    /// Process-local catalog structure identity. Any table/schema/default/
    /// auto/index DDL replaces this token, invalidating cached prepared
    /// metadata in O(1). Opening a replacement Catalog (including rollback)
    /// also receives a fresh token.
    structure_generation: u64,
    /// True when opened via [`Catalog::open_read_only`] for snapshot serving.
    /// The heap/index/WAL files are read-only handles, no LSN stamping or
    /// overflow sweep ran at open, and [`Drop`] skips the checkpoint (which would
    /// otherwise flush pages and truncate the WAL, mutating the directory).
    read_only: bool,
    /// Ceiling on unflushed heap pages, charged across every table here. An
    /// explicit transaction that exceeds it is refused rather than allowed to
    /// grow the per-table dirty buffers until the process is OOM-killed.
    dirty_budget: Arc<DirtyPageBudget>,
    /// True while a statement/transaction rollback memento is active inside
    /// every table heap.
    statement_snapshot_active: bool,
    /// Set after commit/rollback uncertainty. The owning engine must refuse
    /// later use; Drop must not checkpoint dirty state over the WAL.
    sync_poisoned: bool,
    /// Infallible legacy mode switches requested during an active transaction
    /// are applied only after commit/rollback, so rollback semantics stay tied
    /// to the mode that was active at BEGIN.
    pending_wal_sync_mode: Option<WalSyncMode>,
    /// Reusable row-encoding buffer for WAL-logged inserts/updates. Avoids
    /// allocating a fresh `Vec<u8>` on every mutation.
    wal_encode_scratch: Vec<u8>,
}

impl Catalog {
    /// Create a brand-new catalog. Wipes any existing catalog file in this directory.
    ///
    /// # Examples
    ///
    /// ```
    /// use powdb_storage::catalog::Catalog;
    /// use powdb_storage::types::{Schema, ColumnDef, TypeId};
    ///
    /// let dir = tempfile::tempdir().unwrap();
    /// let mut catalog = Catalog::create(dir.path()).unwrap();
    ///
    /// let schema = Schema {
    ///     table_name: "User".to_string(),
    ///     columns: vec![
    ///         ColumnDef { name: "name".to_string(), type_id: TypeId::Str, required: true, position: 0 },
    ///         ColumnDef { name: "age".to_string(), type_id: TypeId::Int, required: false, position: 1 },
    ///     ],
    /// };
    /// catalog.create_table(schema).unwrap();
    /// ```
    pub fn create(data_dir: &Path) -> io::Result<Self> {
        crate::create_data_dir_secure(data_dir)?;
        let wal_path = data_dir.join(WAL_FILE);
        let wal = Wal::create(&wal_path, WAL_BATCH_SIZE)?;
        let cat = Catalog {
            tables: Vec::new(),
            name_to_slot: FxHashMap::default(),
            data_dir: data_dir.to_path_buf(),
            wal,
            next_tx_id: 1,
            active_tx_id: None,
            tx_start_len: None,
            pending_autocommit_tx_ids: Vec::new(),
            pending_free_overflow: Vec::new(),
            checkpointed: false,
            wal_checkpoint_bytes: DEFAULT_WAL_CHECKPOINT_BYTES,
            wal_archive_hook_installed: false,
            auto_wal_archive: None,
            durable_lsn: 0,
            active_catalog_version: LEGACY_CATALOG_VERSION,
            next_index_id: 1,
            links: Vec::new(),
            structure_generation: next_structure_generation(),
            read_only: false,
            dirty_budget: Arc::new(DirtyPageBudget::default()),
            statement_snapshot_active: false,
            sync_poisoned: false,
            pending_wal_sync_mode: None,
            wal_encode_scratch: Vec::new(),
        };
        cat.persist()?;
        Ok(cat)
    }

    /// Open an existing catalog from disk, rehydrating every table. If no
    /// catalog file is present this returns NotFound — callers can fall back
    /// to `create` for a fresh data dir.
    ///
    /// Mission 2: after the per-table heap files are reopened, this replays
    /// any records left in the WAL from a previous (crashed) session. The
    /// WAL is then truncated once the replay lands cleanly on disk — that
    /// re-establishes the "empty WAL = last shutdown was clean" invariant.
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        Self::open_inner(data_dir, None)
    }

    /// Open an existing catalog and archive any replayed WAL records before
    /// recovery truncates the WAL. This is for sync-aware callers that must
    /// retain history needed by replicas.
    ///
    /// Replication boundary: this hook exists so `powdb-sync` can preserve WAL
    /// history before storage recovery truncates it. Ordinary embedded/server
    /// callers should use `open`; do not build application-level recovery flows
    /// directly on this hook.
    pub fn open_with_wal_archive<F>(data_dir: &Path, mut archive: F) -> io::Result<Self>
    where
        F: FnMut(&Path, &[WalRecord]) -> io::Result<()>,
    {
        let archive: WalArchiveCallback<'_> = &mut archive;
        let mut catalog = Self::open_inner(data_dir, Some(archive))?;
        // The hook is borrowed for the open, so it cannot be kept; what is
        // kept is the fact that this WAL is being archived, which is what the
        // automatic checkpoint has to respect.
        catalog.wal_archive_hook_installed = true;
        Ok(catalog)
    }

    fn open_inner(data_dir: &Path, archive: Option<WalArchiveCallback<'_>>) -> io::Result<Self> {
        let cat_path = data_dir.join(CATALOG_FILE);
        if !cat_path.exists() {
            // A directory with table files but no catalog is a damaged
            // database, not an empty one. Reported as NotFound it was
            // indistinguishable from a fresh directory, so callers created a
            // new catalog beside the surviving heaps and every table
            // disappeared. CatalogCorrupt keeps that fallback off.
            if let Some(orphan) = first_table_file(data_dir)? {
                return Err(StorageError::CatalogCorrupt(format!(
                    "{} is missing but table files are still here (for example {orphan}): refusing to open this directory as a new database",
                    cat_path.display()
                ))
                .into());
            }
            return Err(io::Error::new(io::ErrorKind::NotFound, "no catalog file"));
        }
        let catalog_file = read_catalog_file(&cat_path)?;
        let active_catalog_version = catalog_file.version;
        let next_index_id = catalog_file.next_index_id;
        let links = catalog_file.links;
        let entries = catalog_file.entries;
        let durable_lsn = read_durable_lsn(data_dir)?;
        let mut tables: Vec<Table> = Vec::with_capacity(entries.len());
        let mut name_to_slot =
            FxHashMap::with_capacity_and_hasher(entries.len(), Default::default());
        let dirty_budget = Arc::new(DirtyPageBudget::default());
        for CatalogEntry {
            schema,
            indexed_cols,
            expression_indexes: expression_metas,
            defaults,
            auto_cols,
        } in entries
        {
            let name = schema.table_name.clone();
            // Mission 3: rehydrate persisted indexes. `Table::open_with_indexes`
            // tries to `BTree::load` each named index file; if a file is
            // missing (e.g. first open after upgrade from catalog v1) it
            // falls back to rebuilding from the heap scan and saving to
            // disk so subsequent opens hit the fast path.
            let mut table =
                Table::open_with_indexes(schema, data_dir, &indexed_cols, &expression_metas)?;
            // A schema-change rewrite that crashed or failed before its rename
            // leaves its unfinished heap beside the table's. Recovery never
            // reads it (replay of the ALTER builds a new one), so it goes.
            let _ = fs::remove_file(data_dir.join(crate::table::rewrite_heap_file_name(&name)));
            table.heap.set_dirty_budget(Arc::clone(&dirty_budget));
            table.set_defaults(defaults);
            table.set_auto_cols(auto_cols);
            name_to_slot.insert(name.clone(), tables.len());
            tables.push(table);
        }
        // Since catalog v5 (the auto-increment section, which shipped well
        // after v0.5.0 gave heaps a superblock) `Table::create` always writes
        // page 0, so a catalogued table whose heap is zero bytes has been
        // truncated. It used to open as an empty table and answer every query
        // with no rows.
        if active_catalog_version >= LEGACY_CATALOG_VERSION {
            for table in &tables {
                if table.heap.num_pages() == 0 {
                    return Err(StorageError::CorruptData(format!(
                        "table '{}': heap file is empty, but this database always writes a heap superblock",
                        table.schema().table_name
                    ))
                    .into());
                }
            }
        }

        let wal_path = data_dir.join(WAL_FILE);
        // A WAL with no `PWAL` file header is read as a pre-v0.5.0 headerless
        // log whose records start at byte 0. On a directory no pre-v0.5.0
        // binary could have written, that header cannot legitimately be
        // missing: reading the file that way parses arbitrary bytes as records
        // and drops every un-checkpointed row without a word.
        let post_legacy = active_catalog_version > LEGACY_CATALOG_VERSION
            || tables.iter().any(|table| table.heap.format_version() > 1);
        if post_legacy && crate::wal::is_headerless_log(&wal_path)? {
            return Err(StorageError::WalReplay(format!(
                "{}: WAL file header is missing or not PWAL, and this directory is not a pre-v0.5.0 database",
                wal_path.display()
            ))
            .into());
        }
        let wal = Wal::open(&wal_path, WAL_BATCH_SIZE)?;
        let mut cat = Catalog {
            tables,
            name_to_slot,
            data_dir: data_dir.to_path_buf(),
            wal,
            next_tx_id: 1,
            active_tx_id: None,
            tx_start_len: None,
            pending_autocommit_tx_ids: Vec::new(),
            pending_free_overflow: Vec::new(),
            checkpointed: false,
            wal_checkpoint_bytes: DEFAULT_WAL_CHECKPOINT_BYTES,
            wal_archive_hook_installed: false,
            auto_wal_archive: None,
            durable_lsn,
            active_catalog_version,
            next_index_id,
            links,
            structure_generation: next_structure_generation(),
            read_only: false,
            dirty_budget,
            statement_snapshot_active: false,
            sync_poisoned: false,
            pending_wal_sync_mode: None,
            wal_encode_scratch: Vec::new(),
        };
        debug!(
            directory_catalog_version = active_catalog_version,
            writer = ?crate::format::current_format_versions(),
            "opened data directory"
        );
        cat.report_file_name_conflicts();
        if let Err(error) = cat.replay_wal(archive) {
            // A refused or failed replay must leave the directory exactly as
            // recoverable as it found it. Dropping `cat` normally would run
            // `Drop`'s checkpoint: flush the half-replayed heap and truncate
            // the log, so the next open would succeed without every record
            // after the one that failed. Pages replay already wrote carry the
            // LSNs it stamped, the same state a crash during recovery leaves.
            cat.abandon_untrusted_state();
            return Err(error);
        }
        // Restore WAL LSN monotonicity across the restart. Heap pages carry
        // LSNs stamped by replay (catalog.rs set_page_lsn) and by DDL
        // rewrites (stamp_all_pages_min_lsn), but `Wal::open` reset the
        // counter to 1. If the next write reused an LSN <= a stamped page
        // LSN, the following crash's replay would skip it as already-applied
        // — the data-loss bug behind the v0.4.x yanks. This runs on every
        // open (including the empty-WAL clean-shutdown path, where pages may
        // still carry LSNs from an earlier recovery). LSNs must be monotonic
        // across restarts.
        let max_page_lsn = cat
            .tables
            .iter()
            .map(|t| t.heap.max_page_lsn())
            .max()
            .unwrap_or(0);
        let max_known_lsn = max_page_lsn.max(cat.durable_lsn);
        cat.wal.set_next_lsn_at_least(max_known_lsn + 1);
        // Auto-sweep overflow orphans after recovery: a crash is exactly when
        // a chain page can end up flushed but referenced by no committed row
        // (its Insert was uncommitted, or its Delete committed). Reclaim them
        // now (design 3.6). Best-effort — a sweep failure must not block open.
        if let Err(e) = cat.sweep_all() {
            warn!(error = %e, "post-recovery overflow sweep failed (non-fatal)");
        }
        Ok(cat)
    }

    /// Open a catalog **read-only** for snapshot serving (tier 1 of the replica
    /// story). This is for a *quiescent* directory: a restored backup or a
    /// checkpointed replica, both guaranteed WAL-clean.
    ///
    /// Unlike [`Catalog::open`], this path:
    /// - opens every heap and index file read-only (no writable descriptor);
    /// - never calls `set_permissions` (it validates the directory instead);
    /// - **refuses** a non-empty WAL rather than replaying and truncating it ,
    ///   an unclean directory must be recovered by a read-write engine first;
    /// - stamps no page LSNs, sweeps no overflow orphans, and truncates nothing.
    ///
    /// The result never mutates the directory, so N read-only processes can serve
    /// the same snapshot concurrently.
    pub fn open_read_only(data_dir: &Path) -> io::Result<Self> {
        crate::validate_data_dir_read_only(data_dir)?;
        let cat_path = data_dir.join(CATALOG_FILE);
        if !cat_path.exists() {
            // A directory with table files but no catalog is a damaged
            // database, not an empty one. Reported as NotFound it was
            // indistinguishable from a fresh directory, so callers created a
            // new catalog beside the surviving heaps and every table
            // disappeared. CatalogCorrupt keeps that fallback off.
            if let Some(orphan) = first_table_file(data_dir)? {
                return Err(StorageError::CatalogCorrupt(format!(
                    "{} is missing but table files are still here (for example {orphan}): refusing to open this directory as a new database",
                    cat_path.display()
                ))
                .into());
            }
            return Err(io::Error::new(io::ErrorKind::NotFound, "no catalog file"));
        }

        // Refuse a non-empty WAL: the directory has un-checkpointed mutations
        // that only a read-write open may safely replay. Naming the remedy keeps
        // the operator from guessing.
        let wal_path = data_dir.join(WAL_FILE);
        if crate::wal::wal_has_committed_records(&wal_path)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cannot open read-only: the WAL is not empty (the directory has \
                 un-checkpointed writes). Open the directory once with a read-write \
                 engine to recover, or restore from a backup, then serve it read-only",
            ));
        }

        let catalog_file = read_catalog_file(&cat_path)?;
        let active_catalog_version = catalog_file.version;
        let next_index_id = catalog_file.next_index_id;
        let links = catalog_file.links;
        let entries = catalog_file.entries;
        let durable_lsn = read_durable_lsn(data_dir)?;
        let mut tables: Vec<Table> = Vec::with_capacity(entries.len());
        let mut name_to_slot =
            FxHashMap::with_capacity_and_hasher(entries.len(), Default::default());
        let dirty_budget = Arc::new(DirtyPageBudget::default());
        for CatalogEntry {
            schema,
            indexed_cols,
            expression_indexes: expression_metas,
            defaults,
            auto_cols,
        } in entries
        {
            let name = schema.table_name.clone();
            let mut table = Table::open_with_indexes_read_only(
                schema,
                data_dir,
                &indexed_cols,
                &expression_metas,
            )?;
            table.heap.set_dirty_budget(Arc::clone(&dirty_budget));
            table.set_defaults(defaults);
            table.set_auto_cols(auto_cols);
            name_to_slot.insert(name.clone(), tables.len());
            tables.push(table);
        }
        let wal = Wal::open_read_only(&wal_path, WAL_BATCH_SIZE)?;
        let cat = Catalog {
            tables,
            name_to_slot,
            data_dir: data_dir.to_path_buf(),
            wal,
            next_tx_id: 1,
            active_tx_id: None,
            tx_start_len: None,
            pending_autocommit_tx_ids: Vec::new(),
            pending_free_overflow: Vec::new(),
            checkpointed: false,
            wal_checkpoint_bytes: DEFAULT_WAL_CHECKPOINT_BYTES,
            wal_archive_hook_installed: false,
            auto_wal_archive: None,
            durable_lsn,
            active_catalog_version,
            next_index_id,
            links,
            structure_generation: next_structure_generation(),
            read_only: true,
            dirty_budget,
            statement_snapshot_active: false,
            sync_poisoned: false,
            pending_wal_sync_mode: None,
            wal_encode_scratch: Vec::new(),
        };
        cat.report_file_name_conflicts();
        Ok(cat)
    }

    /// Replay every record currently buffered in the WAL file onto the open
    /// tables. This is the recovery path: after a crash the heap files on
    /// disk may be missing mutations that were logged to the WAL but never
    /// written back to their pages. We re-apply every record unconditionally.
    ///
    /// **Idempotence:**
    /// - `Delete`: idempotent — `HeapFile::delete` on an already-deleted or
    ///   missing slot is a no-op.
    /// - `Update`: idempotent — re-applies the same new row bytes to the
    ///   same `RowId`, which either replaces the existing (already-updated)
    ///   row with itself or lands the update for the first time.
    /// - `Insert`: **NOT strictly idempotent**. `HeapFile::insert` allocates
    ///   a fresh `RowId` on every call, so a row that was already flushed
    ///   to disk will be re-inserted at a new location, producing a
    ///   duplicate. See the mission report for the full caveat.
    ///
    /// The practical consequences are:
    ///   1. On a "pure crash" (no heap pages ever flushed between open and
    ///      crash), replay cleanly restores every logged row.
    ///   2. On a crash where some heap pages were flushed by the hot-page
    ///      eviction logic, replay may restore those rows a second time.
    ///      A future mission can fix this with LSN-tagged pages.
    ///
    /// After a successful replay we truncate the WAL so the next shutdown
    /// (crash or otherwise) replays only the NEW records.
    fn replay_wal(&mut self, mut archive: Option<WalArchiveCallback<'_>>) -> io::Result<()> {
        let records = self.wal.read_all()?;
        if records.is_empty() {
            // A pending ALTER may have installed a heap with a different
            // layout. Nonempty replay rebuilds indexes after resolving DDL.
            for table in &mut self.tables {
                table.migrate_datetime_indexes(true)?;
            }
            return Ok(());
        }
        if archive.is_none() {
            self.ensure_plain_wal_truncate_allowed(&records)?;
        }
        // The process that wrote this log may have been killed before its
        // last records were fsynced; they can still be only in the OS page
        // cache. Replay writes files only those records explain (an ALTER
        // renames a rewritten heap over the table's heap before the catalog
        // write), so make the log durable first, or a power loss during
        // recovery could keep the new heap and lose the record (ENG-9353).
        self.wal.sync_log_before_replay()?;
        self.replay_records(&records, true)?;
        if let Some(archive) = archive.as_mut() {
            archive(&self.data_dir, &records)?;
        }
        self.wal.truncate()?;
        Ok(())
    }

    /// Apply an LSN-preserving WAL record stream without appending it to the
    /// local WAL. Sync callers must validate lineage and contiguity before
    /// calling this method.
    ///
    /// Replication boundary: this is a storage adapter for `powdb-sync`, not a
    /// general mutation API. Callers must reject unsupported record classes,
    /// hold their own replica progress state, and pass only contiguous,
    /// transaction-complete ranges or chunks.
    pub fn apply_wal_records(&mut self, records: &[WalRecord]) -> io::Result<()> {
        self.ensure_no_active_transaction_for_checkpoint()?;
        self.ensure_no_pending_wal_records()?;
        self.replay_records(records, false)
    }

    /// Sync callers use this before deciding an apply is a no-op. A replica with
    /// local WAL history is divergent until a higher layer explicitly repairs it.
    pub fn ensure_no_pending_wal_records(&self) -> io::Result<()> {
        if self.wal.has_pending() || !self.wal.read_all()?.is_empty() {
            return Err(io::Error::other(
                "cannot apply replicated WAL records while local WAL records are pending",
            ));
        }
        Ok(())
    }

    /// Apply the Update records replay deferred (see `DeferredUpdate`), in
    /// log order, then stamp the pages it held. `table` limits this to one
    /// table, ahead of a DDL record that rewrites it. Returns how many were
    /// applied. An update that still does not fit means the page does not
    /// match the log.
    fn settle_deferred_updates(
        &mut self,
        deferred: &mut Vec<DeferredUpdate>,
        held: &mut FxHashMap<String, FxHashMap<u32, HeldPage>>,
        table: Option<&str>,
    ) -> io::Result<usize> {
        let mut applied = 0usize;
        let mut kept = Vec::new();
        for update in deferred.drain(..) {
            if table.is_some_and(|name| name != update.table) {
                kept.push(update);
                continue;
            }
            let Some(slot) = self.name_to_slot.get(&update.table).copied() else {
                continue;
            };
            let outcome = self.tables[slot]
                .heap
                .redo_update(update.rid, &update.bytes)
                .map_err(|error| with_replay_table(&update.table, error))?;
            if outcome != RedoOutcome::Applied {
                return Err(replay_refusal(
                    &update.table,
                    update.rid,
                    "the last update of the row does not fit even after the rest of the log",
                ));
            }
            applied += 1;
        }
        *deferred = kept;
        let names: Vec<String> = match table {
            Some(name) => vec![name.to_string()],
            None => held.keys().cloned().collect(),
        };
        for name in names {
            let Some(pages) = held.remove(&name) else {
                continue;
            };
            let Some(slot) = self.name_to_slot.get(&name).copied() else {
                continue;
            };
            for (page_id, page) in pages {
                self.tables[slot].heap.set_page_lsn(page_id, page.seen)?;
            }
        }
        Ok(applied)
    }

    /// `catalog_is_current` is true on recovery of this directory's own log,
    /// whose catalog file every DDL statement rewrote after logging itself,
    /// and false for records applied from elsewhere. See
    /// `moot_table_records`.
    fn replay_records(
        &mut self,
        records: &[WalRecord],
        catalog_is_current: bool,
    ) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }

        info!(count = records.len(), "applying WAL records");

        // Per-page LSN redo (ARIES-style). A record is already durable iff
        // its *target page* carries an LSN >= the record's LSN. The previous
        // implementation used a single per-table max LSN, which is unsafe:
        // a low-LSN record on an unflushed page would be wrongly skipped
        // because some other, flushed page of the same table advertised a
        // higher LSN — silently dropping the record (one of the v0.4.x
        // data-loss bugs). Every record now carries its real RowId (inserts
        // included), so the target page is always known.
        let has_boundaries = records.iter().any(|rec| {
            matches!(
                rec.record_type,
                WalRecordType::Begin | WalRecordType::Commit | WalRecordType::Rollback
            )
        });
        let mut committed_row_records = vec![true; records.len()];
        if has_boundaries {
            committed_row_records.fill(false);
            let mut pending_tx_spans: Vec<(u64, Vec<usize>)> = Vec::new();
            for (index, rec) in records.iter().enumerate() {
                match rec.record_type {
                    WalRecordType::Insert
                    | WalRecordType::Update
                    | WalRecordType::Delete
                    | WalRecordType::OverflowWrite
                    | WalRecordType::OverflowFree
                        if rec.tx_id == 0 =>
                    {
                        committed_row_records[index] = true;
                    }
                    WalRecordType::Insert
                    | WalRecordType::Update
                    | WalRecordType::Delete
                    | WalRecordType::OverflowWrite
                    | WalRecordType::OverflowFree => {
                        if let Some((_, rows)) = pending_tx_spans
                            .iter_mut()
                            .rev()
                            .find(|(tx_id, _)| *tx_id == rec.tx_id)
                        {
                            rows.push(index);
                        } else {
                            pending_tx_spans.push((rec.tx_id, vec![index]));
                        }
                    }
                    WalRecordType::Begin if rec.tx_id != 0 => {
                        pending_tx_spans.push((rec.tx_id, Vec::new()));
                    }
                    WalRecordType::Commit if rec.tx_id != 0 => {
                        if let Some(span_index) = pending_tx_spans
                            .iter()
                            .rposition(|(tx_id, _)| *tx_id == rec.tx_id)
                        {
                            let (_, rows) = pending_tx_spans.remove(span_index);
                            for row_index in rows {
                                committed_row_records[row_index] = true;
                            }
                        }
                    }
                    WalRecordType::Rollback if rec.tx_id != 0 => {
                        if let Some(span_index) = pending_tx_spans
                            .iter()
                            .rposition(|(tx_id, _)| *tx_id == rec.tx_id)
                        {
                            pending_tx_spans.remove(span_index);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Upper bound on any page id a record may legitimately target. Each
        // record can account for at most one new page (a row fits on one data
        // page; every overflow chunk carries its own record), so a log of N
        // records cannot have grown a heap by more than N pages past its last
        // checkpoint. A page id beyond this came from a corrupt or crafted
        // record: `insert_at` and `write_overflow_page` grow the file one page
        // at a time up to the target, so a wild page id is a hang and a full
        // disk, not a wrong answer.
        let replay_page_ceiling = self
            .tables
            .iter()
            .map(|table| u64::from(table.heap.num_pages()))
            .max()
            .unwrap_or(0)
            + records.len() as u64
            + REPLAY_PAGE_SLACK;

        let mut replayed_inserts = 0usize;
        let mut replayed_updates = 0usize;
        let mut replayed_deletes = 0usize;
        let mut skipped = 0usize;
        let mut skipped_uncommitted = 0usize;
        let mut saw_ddl = false;
        // A record whose payload will not decode, or that names a table this
        // catalog does not have, is dropped. Both used to happen in silence,
        // which is the same shape as data loss: the row is simply not there
        // afterwards and nothing said so.
        let mut dropped = 0usize;
        let mut first_dropped: Option<(usize, &'static str)> = None;
        let mut note_dropped = |index: usize, why: &'static str| {
            dropped += 1;
            if first_dropped.is_none() {
                first_dropped = Some((index, why));
            }
        };
        // Built on first use only: where the last committed writes of each
        // row sit in this log. See `committed_row_writes`.
        let mut later_writes: Option<LaterWrites> = None;
        let mut superseded = 0usize;
        let mut deferred: Vec<DeferredUpdate> = Vec::new();
        let mut held: FxHashMap<String, FxHashMap<u32, HeldPage>> = FxHashMap::default();
        let moot = moot_table_records(records, catalog_is_current, &self.name_to_slot);
        if let Some(moot) = &moot {
            for (&last, prefix) in &moot.alter_prefixes {
                let rec = &records[last];
                // A missing CREATE as well as multiple ALTERs leaves no
                // catalog anchor. Do not let CREATE truncate the heap
                // before discovering that the intermediate layout is lost.
                let name = wal_record_table_name(rec).expect("grouped by table name");
                let slot = self.name_to_slot.get(name).ok_or_else(|| {
                    StorageError::WalReplay(format!(
                        "table '{name}': cannot recover ALTER sequence without a catalog schema"
                    ))
                })?;
                recover_required_add_prefix(
                    &mut self.tables[*slot],
                    records,
                    &committed_row_records,
                    prefix,
                    rec,
                )?;
            }
        }
        let mut add_successors = None;
        let mut skipped_moot = 0usize;
        // Files of tables a drop record removed. See the DdlDropTable arm.
        let mut unlink_after_persist: Vec<PathBuf> = Vec::new();
        for (index, rec) in records.iter().enumerate() {
            if moot.as_ref().is_some_and(|moot| moot.moot[index]) {
                saw_ddl |= matches!(
                    rec.record_type,
                    WalRecordType::DdlCreateTable
                        | WalRecordType::DdlDropTable
                        | WalRecordType::DdlAddColumn
                        | WalRecordType::DdlDropColumn
                );
                skipped_moot += 1;
                continue;
            }
            if has_boundaries
                && !committed_row_records[index]
                && matches!(
                    rec.record_type,
                    WalRecordType::Insert
                        | WalRecordType::Update
                        | WalRecordType::Delete
                        | WalRecordType::OverflowWrite
                        | WalRecordType::OverflowFree
                )
            {
                skipped_uncommitted += 1;
                continue;
            }
            match rec.record_type {
                WalRecordType::Insert => {
                    if let Some((table_name, rid, row_bytes)) = decode_wal_payload(&rec.data) {
                        if let Some(slot) = self.name_to_slot.get(&table_name).copied() {
                            check_replay_page(
                                &table_name,
                                "insert",
                                rid.page_id,
                                replay_page_ceiling,
                            )?;
                            let tbl = &mut self.tables[slot];
                            // Already persisted on its page? Skip — re-running
                            // the insert would allocate a fresh slot and
                            // duplicate the row.
                            if rec.lsn > 0 && tbl.heap.page_lsn(rid.page_id) >= rec.lsn {
                                skipped += 1;
                                continue;
                            }
                            // Not yet durable: place the row at its exact
                            // logged RowId so later Update/Delete records
                            // (which carry that RowId) stay correctly
                            // targeted. A plain re-`insert` would self-assign
                            // a fresh slot whose position can diverge from the
                            // original after a partial-flush crash.
                            //
                            // Every Insert stamps its page as soon as the row
                            // lands, so a page that already holds this slot
                            // normally carries this LSN and was skipped above.
                            // The exception is a page replay held below this
                            // LSN and that reached disk anyway: the slot is
                            // there, and a later write of the row (which
                            // replay will redo) explains whatever it holds.
                            // Anything else is a heap that does not match the
                            // log.
                            let why = match tbl
                                .heap
                                .redo_insert(rid, &row_bytes)
                                .map_err(|error| with_replay_table(&table_name, error))?
                            {
                                RedoOutcome::Applied => {
                                    stamp_replayed_page(
                                        &mut tbl.heap,
                                        &mut held,
                                        &table_name,
                                        rid.page_id,
                                        rec.lsn,
                                    )?;
                                    replayed_inserts += 1;
                                    continue;
                                }
                                RedoOutcome::NoRoom => {
                                    "the row does not fit on the page even after compaction"
                                }
                                outcome => {
                                    let writes = later_writes.get_or_insert_with(|| {
                                        committed_row_writes(records, &committed_row_records)
                                    });
                                    let later = writes.of(index, rid);
                                    let explained = if outcome == RedoOutcome::Deleted {
                                        later.and_then(|w| w.delete).is_some_and(|at| at > index)
                                    } else {
                                        later.is_some_and(|w| w.write > index)
                                    };
                                    if explained {
                                        superseded += 1;
                                        skipped += 1;
                                        continue;
                                    }
                                    if outcome == RedoOutcome::Deleted {
                                        "the slot is already deleted"
                                    } else {
                                        "the slot already holds a different row"
                                    }
                                }
                            };
                            return Err(replay_refusal(&table_name, rid, why));
                        } else {
                            note_dropped(index, "insert for a table this catalog does not have");
                        }
                    } else {
                        note_dropped(index, "insert payload did not decode");
                    }
                }
                WalRecordType::Update => {
                    if let Some((table_name, rid, row_bytes)) = decode_wal_payload(&rec.data) {
                        if let Some(slot) = self.name_to_slot.get(&table_name).copied() {
                            check_replay_page(
                                &table_name,
                                "update",
                                rid.page_id,
                                replay_page_ceiling,
                            )?;
                            let tbl = &mut self.tables[slot];
                            if rec.lsn > 0 && tbl.heap.page_lsn(rid.page_id) >= rec.lsn {
                                skipped += 1;
                                continue;
                            }
                            // An Update record is an update that kept its
                            // RowId at runtime (a relocating one is logged as
                            // a Delete plus an Insert), so it is redone in
                            // place or not at all. Relocating it here put the
                            // row in a slot a later Insert record needed, and
                            // that committed row was lost (ENG-9339).
                            let outcome = tbl
                                .heap
                                .redo_update(rid, &row_bytes)
                                .map_err(|error| with_replay_table(&table_name, error))?;
                            if outcome == RedoOutcome::Applied {
                                stamp_replayed_page(
                                    &mut tbl.heap,
                                    &mut held,
                                    &table_name,
                                    rid.page_id,
                                    rec.lsn,
                                )?;
                                replayed_updates += 1;
                                continue;
                            }
                            // The row is deleted, or this older version does
                            // not fit: the page reached disk holding changes
                            // newer than this record (see
                            // `committed_row_writes`).
                            let writes = later_writes.get_or_insert_with(|| {
                                committed_row_writes(records, &committed_row_records)
                            });
                            let later = writes.of(index, rid);
                            if outcome == RedoOutcome::Deleted {
                                if !later.and_then(|w| w.delete).is_some_and(|at| at > index) {
                                    return Err(replay_refusal(
                                        &table_name,
                                        rid,
                                        "an update names a deleted row and no later delete in the log explains it",
                                    ));
                                }
                                superseded += 1;
                                skipped += 1;
                                continue;
                            }
                            if later.is_some_and(|w| w.write > index) {
                                superseded += 1;
                                skipped += 1;
                                continue;
                            }
                            // The row's final version. It fits once the rest
                            // of the log has brought the page's other rows to
                            // their logged versions: apply it then, and keep
                            // the page's LSN below it until it is applied.
                            let page = held
                                .entry(table_name.clone())
                                .or_default()
                                .entry(rid.page_id)
                                .or_insert(HeldPage {
                                    cap: u64::MAX,
                                    seen: 0,
                                });
                            if rec.lsn > 0 {
                                page.cap = page.cap.min(rec.lsn - 1);
                                page.seen = page.seen.max(rec.lsn);
                            }
                            deferred.push(DeferredUpdate {
                                table: table_name,
                                rid,
                                bytes: row_bytes,
                            });
                        } else {
                            note_dropped(index, "update for a table this catalog does not have");
                        }
                    } else {
                        note_dropped(index, "update payload did not decode");
                    }
                }
                WalRecordType::Delete => {
                    if let Some((table_name, rid, _)) = decode_wal_payload(&rec.data) {
                        if let Some(slot) = self.name_to_slot.get(&table_name).copied() {
                            check_replay_page(
                                &table_name,
                                "delete",
                                rid.page_id,
                                replay_page_ceiling,
                            )?;
                            let tbl = &mut self.tables[slot];
                            if rec.lsn > 0 && tbl.heap.page_lsn(rid.page_id) >= rec.lsn {
                                skipped += 1;
                                continue;
                            }
                            // Redoing a delete of an already-deleted slot is
                            // a no-op; a failure is not. This used to discard
                            // every error, which left a committed delete
                            // undone with nothing said.
                            tbl.heap
                                .redo_delete(rid)
                                .map_err(|error| with_replay_table(&table_name, error))?;
                            stamp_replayed_page(
                                &mut tbl.heap,
                                &mut held,
                                &table_name,
                                rid.page_id,
                                rec.lsn,
                            )?;
                            replayed_deletes += 1;
                        } else {
                            note_dropped(index, "delete for a table this catalog does not have");
                        }
                    } else {
                        note_dropped(index, "delete payload did not decode");
                    }
                }
                WalRecordType::OverflowWrite => {
                    // Physical redo of one chain chunk. Applied by page id
                    // under the per-page LSN skip, so double replay is a
                    // no-op. Ordered before its Insert/Update in the log, so
                    // the stub the row carries always points at live pages.
                    if let Some((table_name, page_id, next_page, chunk)) =
                        decode_overflow_write_payload(&rec.data)
                    {
                        if let Some(slot) = self.name_to_slot.get(&table_name).copied() {
                            check_replay_page(
                                &table_name,
                                "overflow write",
                                page_id,
                                replay_page_ceiling,
                            )?;
                            let tbl = &mut self.tables[slot];
                            // An earlier OverflowFree may have released this
                            // page during replay. This record consumes it even
                            // if its bytes are already on disk; otherwise the
                            // next allocation can overwrite a live chain.
                            tbl.heap.reserve_overflow_page(page_id);
                            if rec.lsn > 0 && tbl.heap.overflow_page_lsn(page_id) >= rec.lsn {
                                skipped += 1;
                                continue;
                            }
                            tbl.heap
                                .write_overflow_page(page_id, next_page, &chunk, rec.lsn)?;
                        } else {
                            note_dropped(
                                index,
                                "overflow write for a table this catalog does not have",
                            );
                        }
                    } else {
                        note_dropped(index, "overflow write payload did not decode");
                    }
                }
                WalRecordType::OverflowFree => {
                    // Return a freed chain's pages to the in-memory free list.
                    // Only reached for committed records (uncommitted frees
                    // are skipped above), so a live row can never lose its
                    // chain to a rolled-back free. A page written after the
                    // free stays off the list: an ALTER rewrite between the
                    // two leaves a heap whose pages all carry its barrier LSN
                    // and whose chains are logged by no record, so the page
                    // id may name a live chain now (ENG-9350).
                    if let Some((table_name, pages)) = decode_overflow_free_payload(&rec.data) {
                        if let Some(slot) = self.name_to_slot.get(&table_name).copied() {
                            self.tables[slot]
                                .heap
                                .release_overflow_pages_freed_at(&pages, rec.lsn);
                        } else {
                            note_dropped(
                                index,
                                "overflow free for a table this catalog does not have",
                            );
                        }
                    } else {
                        note_dropped(index, "overflow free payload did not decode");
                    }
                }
                WalRecordType::Begin | WalRecordType::Commit | WalRecordType::Rollback => {
                    // Boundary records were consumed in the first pass.
                }
                WalRecordType::DdlCreateTable => {
                    saw_ddl = true;
                    if let Some((schema, defaults, auto_cols)) = decode_ddl_create_table(&rec.data)
                    {
                        if !self.name_to_slot.contains_key(&schema.table_name) {
                            // A create that fails here is not survivable: every
                            // later Insert for the table has nowhere to land and
                            // was dropped in silence.
                            let table_name = schema.table_name.clone();
                            let mut table =
                                Table::create(schema, &self.data_dir).map_err(|error| {
                                    StorageError::WalReplay(format!(
                                        "table '{table_name}': create table replay failed: {error}"
                                    ))
                                })?;
                            table.heap.set_dirty_budget(Arc::clone(&self.dirty_budget));
                            table.set_defaults(defaults);
                            table.set_auto_cols(auto_cols);
                            // The heap file is this table's now, whatever an
                            // earlier drop record in this log was going to
                            // unlink.
                            let heap_path = self.data_dir.join(format!("{table_name}.heap"));
                            unlink_after_persist.retain(|path| *path != heap_path);
                            let slot = self.tables.len();
                            self.tables.push(table);
                            self.name_to_slot.insert(table_name, slot);
                        }
                    } else {
                        note_dropped(index, "create table payload did not decode");
                    }
                }
                WalRecordType::DdlDropTable => {
                    saw_ddl = true;
                    if let Some((table_name, _)) = decode_ddl_table_name(&rec.data) {
                        // Nothing held for this table matters once it is gone.
                        deferred.retain(|update| update.table != table_name);
                        held.remove(&table_name);
                        if let Some(&slot) = self.name_to_slot.get(&table_name) {
                            // The files go only once the catalog without
                            // this table is on disk, as in `drop_table`.
                            // Unlinked now, a replay that fails or is killed
                            // later in the log leaves a catalog naming a heap
                            // that no longer exists, and every later open
                            // fails before it reaches the log.
                            unlink_after_persist
                                .push(self.data_dir.join(format!("{table_name}.heap")));
                            for col_name in self.tables[slot].indexed_column_names() {
                                unlink_after_persist.push(
                                    self.data_dir.join(format!("{table_name}_{col_name}.idx")),
                                );
                            }
                            for index_id in self.tables[slot].expression_index_ids() {
                                unlink_after_persist.push(
                                    self.data_dir
                                        .join(expression_index_file_name(&table_name, index_id)),
                                );
                            }
                            self.name_to_slot.remove(&table_name);
                            let last = self.tables.len() - 1;
                            if slot != last {
                                let moved_name = self.tables[last].schema.table_name.clone();
                                self.tables.swap(slot, last);
                                self.name_to_slot.insert(moved_name, slot);
                            }
                            self.tables.pop();
                        }
                    }
                }
                WalRecordType::DdlAddColumn => {
                    saw_ddl = true;
                    if let Some((table_name, col)) = decode_ddl_alter_add_column(&rec.data) {
                        // The rewrite below re-encodes every row and stamps
                        // every page: anything held for the table goes first.
                        replayed_updates += self.settle_deferred_updates(
                            &mut deferred,
                            &mut held,
                            Some(&table_name),
                        )?;
                        if let Some(&slot) = self.name_to_slot.get(&table_name) {
                            let tbl = &mut self.tables[slot];
                            if !tbl.schema.columns.iter().any(|c| c.name == col.name) {
                                let has_rows = tbl.heap.has_rows()?;
                                let later = if col.required && catalog_is_current {
                                    let by_table = add_successors.get_or_insert_with(|| {
                                        required_add_successors(
                                            records,
                                            &committed_row_records,
                                            moot.as_ref(),
                                        )
                                    });
                                    by_table
                                        .get(table_name.as_str())
                                        .map_or(&[][..], Vec::as_slice)
                                } else {
                                    &[]
                                };
                                if col.required
                                    && refused_add_required_column(
                                        tbl, &col, rec.lsn, has_rows, later,
                                    )?
                                {
                                    // No rewrite and no barrier stamp: the
                                    // statement changed nothing.
                                    warn!(
                                        table = %table_name,
                                        column = %col.name,
                                        lsn = rec.lsn,
                                        "WAL replay skipped a logged `add required` column that \
                                         its statement refused: a required column can only be \
                                         added to a table with no rows. Releases up to v0.30.0 \
                                         logged that ALTER before refusing it (ENG-9354)"
                                    );
                                    continue;
                                }
                                let old_schema = tbl.schema.clone();
                                let required = col.required;
                                tbl.schema.columns.push(col);
                                tbl.refresh_layout();
                                let data_dir = self.data_dir.clone();
                                // A required ADD never backfills. Any rows
                                // present are already in the new layout, even
                                // if another newly allocated page lacks the
                                // barrier. Replay rebuilds indexes at the end.
                                let applied = if !has_rows || required {
                                    Ok(())
                                } else if alter_rewrite_reached_disk(&tbl.heap, rec.lsn) {
                                    // The rewritten heap already replaced the old one.
                                    tbl.rebuild_indexes_for_new_schema(&data_dir)
                                } else {
                                    let fill = vec![Value::Empty; tbl.schema.columns.len()];
                                    tbl.rewrite_rows_for_schema_change(
                                        &old_schema,
                                        &fill,
                                        &data_dir,
                                        rec.lsn,
                                    )
                                };
                                applied.map_err(|error| {
                                    StorageError::WalReplay(format!(
                                        "table '{table_name}': add column rewrite failed: {error}"
                                    ))
                                })?;
                            }
                            // Stamp every page with the DDL's LSN so a
                            // subsequent restart's per-page check skips the
                            // pre-DDL Insert/Update/Delete records — they
                            // have already been folded into the new layout
                            // by the rewrite above. A rewritten heap already
                            // carries it on every page. See
                            // `stamp_all_pages_min_lsn` doc.
                            if rec.lsn > 0 {
                                tbl.heap.stamp_all_pages_min_lsn(rec.lsn).map_err(|error| {
                                    StorageError::WalReplay(format!(
                                        "table '{table_name}': add column LSN barrier failed: {error}"
                                    ))
                                })?;
                            }
                        }
                    }
                }
                WalRecordType::DdlDropColumn => {
                    saw_ddl = true;
                    if let Some((table_name, col_name)) = decode_ddl_alter_drop_column(&rec.data) {
                        // As for an added column.
                        replayed_updates += self.settle_deferred_updates(
                            &mut deferred,
                            &mut held,
                            Some(&table_name),
                        )?;
                        if let Some(&slot) = self.name_to_slot.get(&table_name) {
                            let mut removed_ids: Vec<u64> = Vec::new();
                            {
                                let tbl = &mut self.tables[slot];
                                if let Some(idx) =
                                    tbl.schema.columns.iter().position(|c| c.name == col_name)
                                {
                                    let old_schema = tbl.schema.clone();
                                    let rewritten = alter_rewrite_reached_disk(&tbl.heap, rec.lsn);
                                    tbl.schema.columns.remove(idx);
                                    for (i, c) in tbl.schema.columns.iter_mut().enumerate() {
                                        c.position = i as u16;
                                    }
                                    tbl.refresh_layout();
                                    // An expression index on the dropped column goes
                                    // before the rewrite, as in the live statement: the
                                    // index rebuild refuses an index whose root column
                                    // is gone. Its file is removed below.
                                    removed_ids
                                        .extend(tbl.remove_expression_indexes_for_root(&col_name));
                                    // Always rewrite, even with no rows: the rewrite is
                                    // also where every surviving index re-reads its
                                    // column position by name, and a drop shifts every
                                    // column after the dropped one. Same as the live
                                    // `alter_table_drop_column`. When the new heap
                                    // already replaced the old one, its rows are in the
                                    // new layout and only the indexes need the new
                                    // schema.
                                    let data_dir = self.data_dir.clone();
                                    let applied = if rewritten {
                                        tbl.rebuild_indexes_for_new_schema(&data_dir)
                                    } else {
                                        let fill = vec![Value::Empty; tbl.schema.columns.len()];
                                        tbl.rewrite_rows_for_schema_change(
                                            &old_schema,
                                            &fill,
                                            &data_dir,
                                            rec.lsn,
                                        )
                                    };
                                    applied.map_err(|error| {
                                        StorageError::WalReplay(format!(
                                            "table '{table_name}': drop column rewrite failed: {error}"
                                        ))
                                    })?;
                                }
                                if rec.lsn > 0 {
                                    tbl.heap.stamp_all_pages_min_lsn(rec.lsn).map_err(|error| {
                                        StorageError::WalReplay(format!(
                                            "table '{table_name}': drop column LSN barrier failed: {error}"
                                        ))
                                    })?;
                                }
                            }

                            removed_ids.extend(
                                self.tables[slot].remove_expression_indexes_for_root(&col_name),
                            );
                            // Not before the catalog without the index is on
                            // disk: a recovery that stops before then leaves a
                            // catalog that still lists the index, and the next
                            // open would rebuild a missing file from a heap
                            // already in the new layout, decoding it with the
                            // old schema.
                            for index_id in removed_ids {
                                unlink_after_persist.push(
                                    self.data_dir
                                        .join(expression_index_file_name(&table_name, index_id)),
                                );
                            }
                        }
                    }
                }
            }
        }
        let deferred_updates = deferred.len();
        replayed_updates += self.settle_deferred_updates(&mut deferred, &mut held, None)?;
        if let Some((index, why)) = first_dropped {
            warn!(
                dropped,
                first_record = index,
                first_reason = why,
                "WAL replay dropped records it could not apply"
            );
        }
        info!(
            inserts = replayed_inserts,
            updates = replayed_updates,
            deletes = replayed_deletes,
            skipped = skipped,
            superseded = superseded,
            deferred_updates = deferred_updates,
            skipped_uncommitted = skipped_uncommitted,
            skipped_moot = skipped_moot,
            dropped = dropped,
            "WAL record apply complete (commit-boundary + LSN idempotent)"
        );
        if saw_ddl {
            self.persist()?;
        }
        for path in unlink_after_persist {
            if path.exists() {
                let _ = fs::remove_file(path);
            }
        }
        if let Some(moot) = &moot {
            for &index in &moot.unfinished_creates {
                self.remove_unfinished_create_files(&records[index]);
            }
        }
        // Persist the replayed changes to disk before truncating the WAL,
        // otherwise a crash between here and the next checkpoint would lose
        // the replayed records. `flush_all_dirty` on every heap moves every
        // dirty page through the normal write path.
        //
        // Blocker B3: under the deferred-index-save model, the on-disk
        // `.idx` files may lag the heap because the pre-crash session
        // never got to its next `checkpoint`. Replay restored the
        // heap rows above, but the btrees that loaded from those
        // possibly-stale `.idx` files don't know about them. Rebuild
        // every secondary index from the post-replay heap so the
        // trees exactly match disk. The rebuild is O(heap) per
        // indexed column, which is fine on a crash-recovery path.
        for tbl in &mut self.tables {
            tbl.heap.flush_all_dirty()?;
            tbl.heap.flush()?;
            tbl.rebuild_indexes_from_heap()?;
            // Flush the rebuilt indexes now so a crash between here
            // and the next mutation still leaves `.idx` files matching
            // the heap. Without this, a second crash before any
            // insert could leave us back where we started.
            tbl.save_dirty_indexes()?;
        }
        if let Some(max_lsn) = max_record_lsn(records) {
            self.record_durable_lsn_at_least(max_lsn)?;
            self.wal.set_next_lsn_at_least(max_lsn.saturating_add(1));
        }
        Ok(())
    }

    /// Remove the files an unfinished create (see `moot_table_records`) may
    /// have written before the crash: its heap and an index file for any of
    /// its columns. Replay rolled the create back and the catalog on disk
    /// does not name the table, so nothing reads them, and a retried create
    /// would overwrite them anyway. A file whose name another table's heap or
    /// index file also has, exactly or in another letter case, stays: on a
    /// case-insensitive file system it is that table's file.
    fn remove_unfinished_create_files(&self, rec: &WalRecord) {
        let Some((schema, _, _)) = decode_ddl_create_table(&rec.data) else {
            return;
        };
        let table = &schema.table_name;
        warn!(
            table = %table,
            lsn = rec.lsn,
            "rolled back a create table that never reached its catalog write: the statement \
             was logged, then crashed or failed before it committed, and was never acknowledged"
        );
        let mut in_use: Vec<String> = Vec::new();
        for tbl in &self.tables {
            in_use.push(format!("{}.heap", tbl.schema.table_name));
            for col in tbl.indexed_column_names() {
                in_use.push(column_index_file_name(&tbl.schema.table_name, &col));
            }
        }
        let candidates = std::iter::once(format!("{table}.heap")).chain(
            schema
                .columns
                .iter()
                .map(|col| column_index_file_name(table, &col.name)),
        );
        for file in candidates {
            if in_use.iter().any(|used| same_file_name(used, &file)) {
                continue;
            }
            let path = self.data_dir.join(&file);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    warn!(path = %path.display(), error = %error, "failed to remove a file of a rolled-back create table");
                }
            }
        }
    }

    /// Hand the catalog a WAL archive hook it can keep, so the automatic
    /// checkpoint can publish the log before truncating it.
    ///
    /// [`Catalog::open_with_wal_archive`] only borrows its hook for the open,
    /// which is why a catalog that had one could not run it later and had to
    /// stop checkpointing altogether rather than destroy records nothing else
    /// held. A caller that keeps its hook alive registers it here and gets the
    /// threshold checkpoint back, archive first.
    ///
    /// Replication boundary: this is the same hook surface as
    /// [`Self::checkpoint_with_wal_archive`] and carries the same warning. It
    /// is for retained-history publication, not an ordinary checkpoint hook for
    /// application code.
    pub fn install_auto_wal_archive(&mut self, hook: WalArchiveHook) {
        self.auto_wal_archive = Some(hook);
    }

    /// Set the WAL size at which a finished statement checkpoints, in bytes.
    /// 0 disables the automatic checkpoint and leaves the log to grow until
    /// the catalog is closed. Defaults to [`DEFAULT_WAL_CHECKPOINT_BYTES`].
    pub fn set_wal_checkpoint_bytes(&mut self, bytes: u64) {
        self.wal_checkpoint_bytes = bytes;
    }

    /// The WAL size at which a finished statement checkpoints, in bytes.
    /// See [`Catalog::set_wal_checkpoint_bytes`].
    pub fn wal_checkpoint_bytes(&self) -> u64 {
        self.wal_checkpoint_bytes
    }

    /// Flush every dirty heap page and truncate the WAL. This is the
    /// "clean shutdown" point: after this returns, the on-disk heap files
    /// are fully consistent and the WAL is empty, so the next `open` will
    /// skip replay entirely.
    ///
    /// Safe to call multiple times. Safe to call on a catalog that has
    /// performed zero mutations since the last checkpoint (in which case
    /// the flushes are no-ops and the truncate is a bounded syscall).
    pub fn checkpoint(&mut self) -> io::Result<()> {
        self.ensure_no_active_transaction_for_checkpoint()?;
        self.ensure_plain_checkpoint_allowed_before_flush()?;
        self.flush_checkpoint_state()?;
        self.wal.flush()?;
        self.record_durable_lsn_at_least(self.wal.last_appended_lsn())?;
        self.wal.truncate()?;
        self.checkpointed = true;
        Ok(())
    }

    /// Flush every dirty heap page, archive retained WAL records, then
    /// truncate the WAL. Sync-aware callers use this to make archive-before-
    /// truncate explicit without making storage depend on the sync crate.
    ///
    /// Replication boundary: this hook is for retained-history publication.
    /// It should stay behind sync-aware lifecycle helpers rather than becoming
    /// an ordinary checkpoint surface for application code.
    pub fn checkpoint_with_wal_archive<F>(&mut self, mut archive: F) -> io::Result<()>
    where
        F: FnMut(&Path, &[WalRecord]) -> io::Result<()>,
    {
        self.ensure_no_active_transaction_for_checkpoint()?;
        self.commit_autocommit()?;
        let archive: WalArchiveCallback<'_> = &mut archive;
        self.checkpoint_archiving_committed_log(archive)
    }

    /// The archive-then-truncate half of [`Self::checkpoint_with_wal_archive`],
    /// for a caller whose commit has already been flushed.
    ///
    /// Split out because the automatic checkpoint runs *from inside*
    /// [`Self::commit_autocommit`]: routing it through the public entry point
    /// would call `commit_autocommit` again, which would call the automatic
    /// checkpoint again, and the recursion has no bound because nothing has
    /// been truncated yet.
    fn checkpoint_archiving_committed_log(
        &mut self,
        archive: WalArchiveCallback<'_>,
    ) -> io::Result<()> {
        self.flush_checkpoint_state()?;
        self.wal.flush()?;
        let records = self.wal.read_all()?;
        archive(&self.data_dir, &records)?;
        if let Some(max_lsn) = max_record_lsn(&records) {
            self.record_durable_lsn_at_least(max_lsn)?;
        } else {
            self.record_durable_lsn_at_least(self.wal.last_appended_lsn())?;
        }
        self.wal.truncate()?;
        self.checkpointed = true;
        Ok(())
    }

    fn ensure_no_active_transaction_for_checkpoint(&self) -> io::Result<()> {
        if self.active_tx_id.is_some() {
            return Err(io::Error::other(
                "cannot checkpoint while an explicit transaction is active",
            ));
        }
        Ok(())
    }

    /// Refuse DDL while an explicit transaction is active, and on a poisoned
    /// handle.
    ///
    /// DDL is not transactional here: `drop_table` unlinks the heap and
    /// rewrites the catalog immediately, and `alter_table_*` rewrites every
    /// row in place. ROLLBACK restores the catalog from disk, which by then
    /// already reflects the DDL, so a `begin / drop / rollback` sequence used
    /// to report success at every step and leave the table permanently gone.
    /// Refusing the statement is the correct fix; making DDL transactional is
    /// a separate, deliberately deferred decision.
    ///
    /// A poisoned handle may hold a DDL statement whose outcome only the next
    /// open settles. Replay relies on no DDL record following it in the log
    /// (see `moot_table_records`), so no DDL runs here until then.
    fn ensure_no_active_transaction_for_ddl(&self, verb: &'static str) -> io::Result<()> {
        if self.is_sync_poisoned() {
            return Err(io::Error::other(format!(
                "cannot run {verb}: this database handle is unusable after an earlier storage \
                 failure; reopen the database first"
            )));
        }
        if self.active_tx_id.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                StorageError::DdlInTransaction { verb },
            ));
        }
        Ok(())
    }

    /// Once a WAL barrier fails no destructor may write the pages it
    /// protected. A sync-managed directory may refuse a drop-time checkpoint
    /// before it reaches this barrier, so abandon at the point of failure.
    fn sync_before_data_flush(&mut self) -> io::Result<()> {
        if let Err(error) = self.wal.sync_before_heap_flush() {
            self.abandon_untrusted_state();
            return Err(error);
        }
        Ok(())
    }

    fn flush_checkpoint_state(&mut self) -> io::Result<()> {
        // WAL before data. Under group commit, and in `Normal` mode, the
        // records behind these dirty pages may still wait on a deferred
        // fsync. Settle them before any heap or index fsync below, or a power
        // loss in between keeps pages whose records it loses, and recovery
        // can neither redo nor undo that statement. `checkpoint` fsyncs the
        // log in `truncate` anyway, so this moves that fsync earlier.
        self.sync_before_data_flush()?;
        for tbl in &mut self.tables {
            tbl.heap.flush_all_dirty()?;
            tbl.heap.flush()?;
            // Blocker B3: the hot insert/update/delete paths no longer
            // fsync index files per row — they only mark the in-memory
            // btree dirty. Checkpoint is where those deferred saves
            // actually hit disk. Clean (non-dirty) indexes are free.
            tbl.save_dirty_indexes()?;
        }
        Ok(())
    }

    fn ensure_plain_checkpoint_allowed_before_flush(&self) -> io::Result<()> {
        if !self.sync_identity_file_exists() {
            return Ok(());
        }
        if self.wal.has_pending() {
            return Err(io::Error::other(
                "sync identity exists but checkpoint/recovery was called without a WAL archive hook; refusing to truncate retained history",
            ));
        }
        let records = self.wal.read_all()?;
        self.ensure_plain_wal_truncate_allowed(&records)
    }

    fn ensure_plain_wal_truncate_allowed(&self, records: &[WalRecord]) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        if self.sync_identity_file_exists() {
            return Err(io::Error::other(
                "sync identity exists but checkpoint/recovery was called without a WAL archive hook; refusing to truncate retained history",
            ));
        }
        Ok(())
    }

    fn sync_identity_file_exists(&self) -> bool {
        self.data_dir
            .join(SYNC_STATE_DIR)
            .join(SYNC_IDENTITY_FILE)
            .exists()
    }

    fn record_durable_lsn_at_least(&mut self, lsn: u64) -> io::Result<()> {
        if lsn <= self.durable_lsn {
            return Ok(());
        }
        self.durable_lsn = lsn;
        write_durable_lsn(&self.data_dir, lsn)
    }

    /// Allocate or return the transaction id for the current mutation.
    #[inline]
    /// Free (or defer freeing) the overflow-chain pages a mutation just
    /// orphaned. In autocommit there is no rollback window, so the pages return
    /// to the table's free list immediately and the next spill reuses them
    /// (bounding steady-state churn). Inside an explicit transaction the free is
    /// held on `pending_free_overflow` until COMMIT: a ROLLBACK reopens the
    /// catalog from disk, discarding this list, so the resurrected old row still
    /// points at a live chain. Reuse is crash-safe without an `OverflowFree`
    /// record because a later spill that overwrites a reused page logs its own
    /// per-page `OverflowWrite` (LSN-idempotent), and post-recovery `sweep`
    /// reclaims anything the in-memory list lost.
    fn free_overflow_chain(&mut self, slot: usize, pages: Vec<u32>) {
        if pages.is_empty() {
            return;
        }
        if self.active_tx_id.is_some() {
            self.pending_free_overflow.push((slot, pages));
        } else {
            self.tables[slot].release_overflow_pages(&pages);
        }
    }

    fn next_tx(&mut self) -> u64 {
        if let Some(id) = self.active_tx_id {
            return id;
        }
        let id = self.next_tx_id;
        self.next_tx_id = self.next_tx_id.wrapping_add(1);
        id
    }

    fn begin_rollback_memento_if_wal_off(&mut self) {
        self.statement_snapshot_active = self.wal.is_off();
    }

    fn ensure_table_rollback_memento(&mut self, slot: usize) {
        if self.statement_snapshot_active {
            self.tables[slot].begin_statement_snapshot();
        }
    }

    fn commit_rollback_memento(&mut self) {
        if !self.statement_snapshot_active {
            return;
        }
        for tbl in &mut self.tables {
            tbl.commit_statement_snapshot();
        }
        self.statement_snapshot_active = false;
    }

    fn rollback_rollback_memento(&mut self) -> io::Result<()> {
        if !self.statement_snapshot_active {
            return Ok(());
        }
        for tbl in &mut self.tables {
            tbl.rollback_statement_snapshot()?;
        }
        self.statement_snapshot_active = false;
        Ok(())
    }

    /// Begin an implicit statement transaction without separately syncing its
    /// BEGIN marker. The executor uses this after validation and
    /// before the first data mutation so a failed statement has a storage
    /// rollback boundary in every WAL mode, including `Off`.
    pub fn begin_statement_transaction(&mut self) -> io::Result<()> {
        if self.active_tx_id.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "transaction is already active",
            ));
        }
        // Only earlier committed statements own these pages. Relieve their
        // pressure before pinning the new statement, leaving room for Off-mode
        // before-images. Never truncate WAL here: sync readers may still need
        // its history, and explicit transactions must retain their size bound.
        let pressure_pages = (self.dirty_budget.limit_bytes() / crate::page::PAGE_SIZE / 2).max(1);
        if self.dirty_budget.charged_pages() >= pressure_pages {
            // `flush_checkpoint_state` settles the WAL before any page.
            self.flush_checkpoint_state()?;
        }
        let start_len = self.wal.synced_len()?;
        let id = self.next_tx_id;
        self.next_tx_id = self.next_tx_id.wrapping_add(1);
        self.active_tx_id = Some(id);
        self.wal.set_in_transaction(true);
        self.dirty_budget.set_rollback_pinned(true);
        self.tx_start_len = Some(start_len);
        self.pending_autocommit_tx_ids.clear();
        self.begin_rollback_memento_if_wal_off();
        // Recovery accepts boundary-free logs for legacy compatibility. Even
        // the first statement after a checkpoint must therefore carry BEGIN,
        // or a crash before COMMIT could replay its uncommitted row records.
        // Buffer it with the statement; unlike explicit BEGIN, do not fsync.
        if let Err(error) = self.wal.append(id, WalRecordType::Begin, &[]) {
            self.abandon_untrusted_state();
            return Err(error);
        }
        Ok(())
    }

    /// Begin a connection/session-scoped explicit transaction.
    pub fn begin_transaction(&mut self) -> io::Result<()> {
        if self.active_tx_id.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "explicit transaction is already active",
            ));
        }
        let start_len = self.wal.synced_len()?;
        let id = self.next_tx_id;
        self.next_tx_id = self.next_tx_id.wrapping_add(1);
        self.active_tx_id = Some(id);
        self.wal.set_in_transaction(true);
        // From here until COMMIT/ROLLBACK the dirty pages are the only copy of
        // the transaction's state, so they may not be spilled to disk to
        // relieve the budget. See `DirtyPageBudget`.
        self.dirty_budget.set_rollback_pinned(true);
        self.tx_start_len = Some(start_len);
        self.pending_autocommit_tx_ids.clear();
        self.begin_rollback_memento_if_wal_off();
        if !self.wal.is_off() {
            // Buffer BEGIN without issuing an upfront fsync: nothing in the
            // transaction is durable until COMMIT, and because `start_len`
            // already flushed prior pending bytes, BEGIN is guaranteed to
            // precede any transaction records that spill from `BufWriter`.
            if let Err(error) = self.wal.append(id, WalRecordType::Begin, &[]) {
                self.abandon_untrusted_state();
                return Err(error);
            }
        }
        Ok(())
    }

    /// Commit the active explicit transaction by appending a durable boundary
    /// marker after its row records.
    pub fn commit_transaction(&mut self) -> io::Result<()> {
        self.dirty_budget.set_rollback_pinned(false);
        if let Some(id) = self.active_tx_id.take() {
            if !self.wal.is_off() {
                if let Err(e) = self.wal.append(id, WalRecordType::Commit, &[]) {
                    self.wal.set_in_transaction(false);
                    return Err(e);
                }
                self.wal.set_in_transaction(false);
                self.wal.flush()?;
            } else {
                self.wal.set_in_transaction(false);
            }
        } else {
            self.wal.set_in_transaction(false);
        }
        self.tx_start_len = None;
        // The transaction committed: its rows are durable and can no longer be
        // resurrected by ROLLBACK, so the old chains they replaced/removed are
        // safe to reclaim. (Populated only while a tx was active.)
        for (slot, pages) in std::mem::take(&mut self.pending_free_overflow) {
            self.tables[slot].release_overflow_pages(&pages);
        }
        self.commit_rollback_memento();
        self.apply_pending_wal_sync_mode()?;
        Ok(())
    }

    /// Commit any autocommit row mutations accumulated by the current
    /// statement. Pure reads/DDL have no pending tx ids and fall through to a
    /// cheap WAL flush/no-op.
    pub fn commit_autocommit(&mut self) -> io::Result<()> {
        if !self.wal.is_off() && !self.pending_autocommit_tx_ids.is_empty() {
            self.pending_autocommit_tx_ids.sort_unstable();
            self.pending_autocommit_tx_ids.dedup();
            for id in self.pending_autocommit_tx_ids.drain(..) {
                self.wal.append(id, WalRecordType::Commit, &[])?;
            }
        }
        // The durability point: once this returns, the statement is committed
        // and replay brings it back after a crash.
        self.wal.flush()?;
        // Everything past that point is housekeeping, and its failure is not
        // the statement's failure. `checkpoint_if_wal_is_large` writes every
        // dirty heap page and index and truncates the log; on a filesystem
        // that has just filled, that fails while the commit above stands.
        // Returning it through this value told the caller the write had not
        // happened when it had, and a client that retried the "failed" insert
        // on a table with no unique constraint ended up with the row twice.
        // The WAL is intact either way, so the next commit or the close-time
        // checkpoint retries it.
        if let Err(error) = self.checkpoint_if_wal_is_large() {
            tracing::warn!(
                %error,
                "the automatic checkpoint after a commit failed; the commit itself is \
                 durable and the log will be checkpointed again on the next attempt"
            );
        }
        Ok(())
    }

    /// Checkpoint when the log has grown past the configured threshold.
    ///
    /// Called at the end of every statement that commits, which is the only
    /// point where the log is at a record boundary with nothing half-written.
    /// Skipped inside an explicit transaction (a checkpoint there would have
    /// to truncate records the transaction may still roll back) and skipped
    /// whenever the log is somebody's archive stream, where truncating without
    /// running the archive hook would discard records nothing else holds.
    /// Both of those are refusals in `checkpoint`, and an insert must not turn
    /// into an error just because the log happened to cross a size.
    ///
    /// Sync and archiving are two different reasons, not one, and they get two
    /// different answers.
    ///
    /// When PowDB's own sync is enabled the sync machinery owns checkpointing,
    /// and this must keep out of its way: that is the `sync_identity_file`
    /// condition, and it is a plain skip.
    ///
    /// An archive hook is the other thing. [`Catalog::open_with_wal_archive`]
    /// takes an *arbitrary* one, reached from `powdb-query`'s published
    /// `Engine::new_with_wal_archive`, and a WAL-shipping integration that
    /// passes one has no `.powdb-sync` directory, so truncating on the identity
    /// file alone destroyed records nothing else held, silently, with an intact
    /// heap to hide it. The answer is to *run the hook and then truncate*, not
    /// to stop checkpointing: both shipped binaries always pass a hook (a no-op
    /// unless sync is on), so skipping on its presence turned the threshold off
    /// for every real deployment and let the log grow without bound, which is
    /// the thing the threshold exists to prevent.
    ///
    /// A hook that was passed to the open but never registered with
    /// [`Self::install_auto_wal_archive`] cannot be run from here, and that is
    /// the one case that still skips: there is no way to publish the records a
    /// truncate would destroy.
    fn checkpoint_if_wal_is_large(&mut self) -> io::Result<()> {
        if self.wal_checkpoint_bytes == 0 || self.active_tx_id.is_some() {
            return Ok(());
        }
        if self.wal.synced_len()? < self.wal_checkpoint_bytes {
            return Ok(());
        }
        if self.sync_identity_file_exists() {
            return Ok(());
        }
        // The commit that called us has already flushed, so this goes to the
        // half of `checkpoint_with_wal_archive` that does not commit again.
        match self.auto_wal_archive.clone() {
            Some(hook) => {
                let mut publish = move |dir: &Path, records: &[WalRecord]| hook(dir, records);
                let archive: WalArchiveCallback<'_> = &mut publish;
                self.checkpoint_archiving_committed_log(archive)
            }
            None if self.wal_archive_hook_installed => Ok(()),
            None => self.checkpoint(),
        }
    }

    /// Append a mutation record to the WAL buffer. **Does not flush.**
    ///
    /// Mission B (post-review): per-row `wal.flush()` was a ~1ms fsync on
    /// every mutation, turning `update_by_filter` into a ~19s workload.
    /// The flush is now deferred to [`Self::sync_wal`], which the executor
    /// calls exactly once at the end of every mutating statement. This
    /// gives us statement-level group commit: N-row updates pay one fsync,
    /// not N.
    ///
    /// Durability contract: any path that observes `Ok(...)` back from
    /// the executor must have called `sync_wal` before returning that
    /// Ok. Replay is still correct because WAL records are appended in
    /// order and only records that reached `fdatasync`ed bytes are
    /// replayed.
    fn wal_log(
        &mut self,
        tx_id: u64,
        record_type: WalRecordType,
        table: &str,
        rid: RowId,
        row_bytes: &[u8],
    ) -> io::Result<()> {
        // Mission B (post-review, second pass): when the WAL is in Off
        // mode the `append` call below is a no-op, so building the
        // payload first wastes a `Vec` allocation + ~3 extends per
        // mutation. The catalog hot paths check `wal.is_off()` before
        // calling here, but this guard is the belt-and-braces version
        // for any internal caller that doesn't.
        if self.wal.is_off() {
            return Ok(());
        }
        self.wal.append_row_record(
            tx_id,
            record_type,
            table,
            rid.page_id,
            rid.slot_index,
            row_bytes,
        )?;
        if self.active_tx_id.is_none() {
            self.pending_autocommit_tx_ids.push(tx_id);
        }
        Ok(())
    }

    /// Flush any buffered WAL records to disk. Called by the executor
    /// at the end of every mutating statement so the group-commit
    /// window is exactly one statement.
    ///
    /// See `Self::wal_log` for the durability contract.
    #[inline]
    pub fn sync_wal(&mut self) -> io::Result<()> {
        self.wal.flush()
    }

    /// Set the WAL sync mode. Production code should leave this at the
    /// default ([`WalSyncMode::Full`]). Benchmarks set it to
    /// [`WalSyncMode::Off`] to compare apples-to-apples against
    /// `:memory:` SQLite (which has zero fsync cost).
    ///
    /// **Never** call this with `Off` in production — a machine crash
    /// can lose any record written since the last `sync_wal` returned.
    pub fn set_wal_sync_mode(&mut self, mode: WalSyncMode) {
        if self.active_tx_id.is_some() {
            self.pending_wal_sync_mode = Some(mode);
            return;
        }
        self.wal.set_sync_mode(mode);
    }

    fn apply_pending_wal_sync_mode(&mut self) -> io::Result<()> {
        let Some(mode) = self.pending_wal_sync_mode.take() else {
            return Ok(());
        };
        if let Some(ticket) = self.wal.take_durability_ticket() {
            ticket.wait()?;
        }
        self.wal.set_sync_mode(mode);
        Ok(())
    }

    /// Ceiling on unflushed heap pages held across every table, in bytes.
    /// Defaults to [`crate::heap::DEFAULT_DIRTY_PAGE_BUDGET`]. A transaction
    /// that would exceed it fails with `StorageError::TransactionTooLarge`
    /// instead of pinning memory until the process is OOM-killed.
    pub fn set_dirty_page_budget_bytes(&mut self, limit_bytes: usize) {
        self.dirty_budget.set_limit_bytes(limit_bytes);
    }

    pub fn dirty_page_budget_bytes(&self) -> usize {
        self.dirty_budget.limit_bytes()
    }

    /// Unflushed heap pages currently buffered across every table.
    pub fn dirty_pages_buffered(&self) -> usize {
        self.dirty_budget.charged_pages()
    }

    /// True while an explicit transaction is open on this catalog.
    pub fn has_active_transaction(&self) -> bool {
        self.active_tx_id.is_some()
    }

    /// True when the WAL is within `headroom_bytes` of triggering an automatic
    /// checkpoint or dirty heap pages are within `headroom_bytes` of the
    /// dirty-page eviction budget.
    pub fn is_near_checkpoint(&self, headroom_bytes: u64) -> bool {
        let wal_near = self.wal_checkpoint_bytes > 0
            && self.wal.known_synced_len().saturating_add(headroom_bytes)
                >= self.wal_checkpoint_bytes;
        let dirty_limit = self.dirty_budget.limit_bytes();
        let dirty_near = dirty_limit > 0
            && self
                .dirty_pages_buffered()
                .saturating_mul(crate::page::PAGE_SIZE)
                .saturating_add(headroom_bytes as usize)
                >= dirty_limit;
        wal_near || dirty_near
    }

    /// Defer Full-mode commit fsyncs (WAL group commit). While enabled, the
    /// commit paths register the WAL generation they need durable instead of
    /// fsyncing inline; the pending claim is retrieved with
    /// [`Self::take_wal_durability_ticket`] and the caller must wait on it
    /// before acknowledging the statement. This lets the fsync leave the
    /// engine's exclusive-lock hold so overlapping committers can share one
    /// fsync. `Normal`/`Off` modes are unaffected.
    pub fn set_wal_sync_deferred(&mut self, defer: bool) {
        self.wal.set_defer_sync(defer);
    }

    /// Take the durability claim registered by deferred commit flushes since
    /// the last take, if any. See [`Self::set_wal_sync_deferred`].
    pub fn take_wal_durability_ticket(&mut self) -> Option<WalDurabilityTicket> {
        self.wal.take_durability_ticket()
    }

    /// Number of fsyncs issued against the WAL (test/metrics hook).
    pub fn wal_fsync_count(&self) -> u64 {
        self.wal.fsync_count()
    }

    /// Testing-only: make this catalog's next WAL fsync fail.
    ///
    /// The hook is scoped to this WAL and self-disarms when it fires. It exists
    /// only behind `powdb-storage/testing` (or this crate's unit tests), so
    /// shipped builds have no fault-injection surface.
    #[cfg(any(test, feature = "testing"))]
    pub fn inject_next_fsync_failure_for_testing(&self) {
        self.wal.arm_fsync_failpoint();
    }

    /// Discard in-memory mutations made since the last `sync_wal()` and
    /// restore the catalog to its on-disk state. Used by ROLLBACK to
    /// undo an in-progress transaction's changes.
    ///
    /// This re-opens the catalog from the checkpoint file and replays
    /// only the durable (already flushed) WAL records. Any WAL records
    /// that were appended but not yet flushed are lost.
    ///
    /// **Critical**: before replacing `*self` we must discard every
    /// dirty in-memory page across all heaps. Otherwise the old
    /// `Catalog`'s `Drop` impl calls `checkpoint()` which flushes those
    /// dirty pages to disk — and the freshly-opened replacement catalog
    /// would then read the flushed (uncommitted) rows back, defeating
    /// the entire rollback.
    pub fn rollback_to_last_sync(&mut self) -> io::Result<()> {
        self.rollback_to_last_sync_inner(None)
    }

    /// Roll back the active transaction, then reopen/replay any remaining WAL
    /// through an archive hook before recovery truncates it. Sync-aware callers
    /// use this when committed pre-transaction records must remain available to
    /// replicas after rollback.
    pub fn rollback_to_last_sync_with_wal_archive<F>(&mut self, mut archive: F) -> io::Result<()>
    where
        F: FnMut(&Path, &[WalRecord]) -> io::Result<()>,
    {
        let archive: WalArchiveCallback<'_> = &mut archive;
        self.rollback_to_last_sync_inner(Some(archive))
    }

    fn rollback_to_last_sync_inner(
        &mut self,
        mut archive: Option<WalArchiveCallback<'_>>,
    ) -> io::Result<()> {
        if self.wal.is_off() {
            if let Err(error) = self.rollback_rollback_memento() {
                self.abandon_untrusted_state();
                return Err(error);
            }
            self.dirty_budget.set_rollback_pinned(false);
            self.pending_autocommit_tx_ids.clear();
            self.pending_free_overflow.clear();
            self.tx_start_len = None;
            self.active_tx_id = None;
            self.wal.set_in_transaction(false);
            if let Err(error) = self
                .wal
                .discard_pending()
                .and_then(|_| self.apply_pending_wal_sync_mode())
            {
                self.abandon_untrusted_state();
                return Err(error);
            }
            return Ok(());
        }
        let start_len = self.tx_start_len.unwrap_or(0);
        let prearchived = if let Some(archive) = archive.as_mut() {
            let records = self.wal.read_through_len(start_len)?;
            if !records.is_empty() {
                archive(&self.data_dir, &records)?;
            }
            true
        } else {
            false
        };

        let start_len = self.tx_start_len.take().unwrap_or(0);
        if let Some(id) = self.active_tx_id.take() {
            if !self.wal.is_off() {
                let _ = self.wal.append(id, WalRecordType::Rollback, &[]);
            }
        }
        self.wal.set_in_transaction(false);
        if let Err(error) = self.wal.discard_and_truncate_to(start_len) {
            self.abandon_untrusted_state();
            return Err(error);
        }

        // Step 1: throw away every uncommitted in-memory write so the
        // upcoming Drop of `*self` has nothing dirty to flush. This covers
        // both the heap pages AND the btree index mutations: the Drop below
        // runs `checkpoint()` (active_tx_id was already taken above), whose
        // `save_dirty_indexes` would otherwise flush the rolled-back index
        // writes to the `.idx` files — poisoning the unique index. The
        // freshly-opened replacement catalog reloads clean trees from the
        // untouched on-disk `.idx`, so discarding the dirty flags here is
        // what actually reverts the transaction's index writes.
        for tbl in &mut self.tables {
            tbl.heap.discard_dirty();
            tbl.discard_dirty_indexes();
        }
        // Step 2: discard WAL records appended since the last explicit
        // sync point. Large pending records can spill through BufWriter and
        // become file-visible before `sync_wal()`; truncating to the last
        // synced boundary prevents `open()` below from replaying rolled-back
        // transaction records.
        if let Err(error) = self.wal.discard_pending() {
            self.abandon_untrusted_state();
            return Err(error);
        }
        // Step 3: re-open the catalog from disk. The heap files on disk
        // still reflect the last checkpoint (pre-transaction state)
        // because we never flushed the transaction's dirty pages.
        let data_dir = self.data_dir.clone();
        let sync_mode = self.wal.sync_mode();
        let defer_sync = self.wal.defer_sync();
        let wal_checkpoint_bytes = self.wal_checkpoint_bytes;
        let wal_archive_hook_installed = self.wal_archive_hook_installed;
        let auto_wal_archive = self.auto_wal_archive.clone();
        let pending_wal_sync_mode = self.pending_wal_sync_mode;
        let mut restored = match if prearchived {
            let mut already_archived = |_dir: &Path, _records: &[WalRecord]| Ok(());
            let archive: WalArchiveCallback<'_> = &mut already_archived;
            Self::open_inner(&data_dir, Some(archive))
        } else {
            Self::open_inner(&data_dir, archive)
        } {
            Ok(restored) => restored,
            Err(error) => {
                self.abandon_untrusted_state();
                return Err(error);
            }
        };
        // Row-only rollback reopens the catalog to discard dirty heap/index
        // state, but it does not change prepared-query metadata. Preserve the
        // O(1) token in that common case so existing PreparedQuery handles keep
        // their fast path. Any schema/default/auto/index difference retains the
        // fresh token assigned by open_inner and invalidates cached metadata.
        if self.has_same_prepared_structure(&restored) {
            restored.structure_generation = self.structure_generation;
        }
        let dirty_budget_limit = self.dirty_budget.limit_bytes();
        // The replacement may already have logged post-recovery overflow
        // cleanup. Retire this handle without checkpointing: its Drop would
        // truncate that shared WAL underneath the replacement's writer,
        // leaving a stale file offset and corrupting the next append.
        self.abandon_untrusted_state();
        *self = restored;
        self.wal.set_sync_mode(sync_mode);
        self.wal.set_defer_sync(defer_sync);
        self.wal_checkpoint_bytes = wal_checkpoint_bytes;
        self.wal_archive_hook_installed = wal_archive_hook_installed;
        self.auto_wal_archive = auto_wal_archive;
        self.pending_wal_sync_mode = pending_wal_sync_mode;
        // The replacement catalog brought a fresh (unpinned, empty) budget;
        // carry the configured ceiling across, like the sync mode above.
        self.dirty_budget.set_limit_bytes(dirty_budget_limit);
        if let Err(error) = self.apply_pending_wal_sync_mode() {
            self.abandon_untrusted_state();
            return Err(error);
        }
        Ok(())
    }

    fn abandon_active_transaction_for_drop(&mut self) -> io::Result<()> {
        if self.wal.is_off() {
            self.rollback_rollback_memento()?;
            self.dirty_budget.set_rollback_pinned(false);
            self.pending_autocommit_tx_ids.clear();
            self.pending_free_overflow.clear();
            self.tx_start_len = None;
            self.active_tx_id = None;
            self.wal.set_in_transaction(false);
            self.wal.discard_pending()?;
            self.apply_pending_wal_sync_mode()?;
            return Ok(());
        }
        self.dirty_budget.set_rollback_pinned(false);
        for tbl in &mut self.tables {
            tbl.heap.discard_dirty();
        }
        self.commit_rollback_memento();
        self.pending_autocommit_tx_ids.clear();
        self.wal.set_in_transaction(false);
        let truncate_result = match self.tx_start_len.take() {
            Some(start_len) => self.wal.discard_and_truncate_to(start_len),
            None => self.wal.discard_pending(),
        };
        self.active_tx_id = None;
        truncate_result
    }

    /// Permanently poison this catalog handle after an uncertain durability or
    /// rollback outcome. Dirty heap/index state is discarded and future Drop
    /// skips checkpointing, but the WAL is left intact for reopen/recovery.
    pub fn abandon_untrusted_state(&mut self) {
        self.sync_poisoned = true;
        self.wal.set_in_transaction(false);
        self.dirty_budget.set_rollback_pinned(false);
        for tbl in &mut self.tables {
            tbl.heap.discard_dirty();
            tbl.discard_dirty_indexes();
            tbl.commit_statement_snapshot();
        }
        self.statement_snapshot_active = false;
        self.pending_autocommit_tx_ids.clear();
        self.pending_free_overflow.clear();
        self.active_tx_id = None;
        self.tx_start_len = None;
        self.pending_wal_sync_mode = None;
    }

    /// Poison this handle after a DDL statement failed once its record was
    /// handed to the log, and say so in the returned error.
    ///
    /// The statement's outcome is uncertain, like a commit whose fsync
    /// failed: the record may replay on the next open while `catalog.bin`
    /// and the heap files still describe the table as it was, or as the
    /// statement left it halfway. A write that landed after it would go to a
    /// table instance the catalog file does not describe, and recovery would
    /// bind it to whichever instance the catalog names. So the handle stops
    /// here, and the next open settles the statement from the log.
    fn abandon_after_logged_ddl(
        &mut self,
        verb: &'static str,
        table: &str,
        error: io::Error,
    ) -> io::Error {
        tracing::error!(
            %error,
            table,
            statement = verb,
            "DDL failed after its log record was written; its outcome is uncertain until the \
             database is reopened, so this handle refuses further statements"
        );
        self.abandon_untrusted_state();
        io::Error::new(
            error.kind(),
            format!(
                "{verb} on '{table}' failed after it was written to the log, so its outcome is \
                 uncertain ({error}). This database handle refuses further statements; reopen \
                 the database to settle the statement from the log"
            ),
        )
    }

    /// [`Self::abandon_after_logged_ddl`] when the statement logged a record
    /// (`logged`); the error unchanged when the WAL is off and there is no
    /// record to settle it from.
    fn fail_ddl(
        &mut self,
        logged: bool,
        verb: &'static str,
        table: &str,
        error: io::Error,
    ) -> io::Error {
        if logged {
            self.abandon_after_logged_ddl(verb, table, error)
        } else {
            error
        }
    }

    /// Append a DDL record and fsync the log through it, returning its LSN. A
    /// failure poisons the handle: an append or flush that fails may still
    /// have put the record in the file.
    ///
    /// The fsync happens here even when commit fsyncs are deferred (server
    /// group commit) or left to the `Normal` background flusher. An ALTER goes
    /// on to fsync a rewritten heap, stamped with this record's LSN, and
    /// rename it over the table's heap file before `catalog.bin` describes the
    /// new layout. With the fsync deferred to the end of the statement, a
    /// power loss between that rename and the catalog write could keep the
    /// new heap and lose the record, and recovery then read every row with
    /// the old schema, or refused to start (ENG-9353). The fsync also covers
    /// every earlier record, including commits still waiting on their own
    /// deferred fsync, whose rows the rewrite copies into the new heap.
    ///
    /// A create or drop table does not depend on it: its catalog write is its
    /// commit point either way. It does let recovery roll back a create whose
    /// files reached disk before a power loss (see `moot_table_records`), and
    /// DDL is rare enough that one fsync per statement costs nothing.
    fn log_ddl(
        &mut self,
        record_type: WalRecordType,
        payload: &[u8],
        verb: &'static str,
        table: &str,
    ) -> io::Result<u64> {
        let logged = self
            .wal
            .append(0, record_type, payload)
            .and_then(|()| self.wal.flush())
            .and_then(|()| self.wal.sync_before_heap_flush());
        match logged {
            Ok(()) => Ok(self.wal.last_appended_lsn()),
            Err(error) => Err(self.abandon_after_logged_ddl(verb, table, error)),
        }
    }

    /// Whether this handle has been poisoned after an uncertain sync/rollback
    /// boundary and must no longer be used.
    pub fn is_sync_poisoned(&self) -> bool {
        self.sync_poisoned || self.wal.is_sync_poisoned()
    }

    /// Returns a reference to the data directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Highest page LSN across all tables (0 if nothing has been written).
    /// This is the durability high-water mark — the LSN a backup taken now
    /// corresponds to, and the value `Catalog::open` uses to restore
    /// `next_lsn` after a reopen/restore.
    pub fn max_lsn(&self) -> u64 {
        let max_page_lsn = self
            .tables
            .iter()
            .map(|t| t.heap.max_page_lsn())
            .max()
            .unwrap_or(0);
        max_page_lsn
            .max(self.durable_lsn)
            .max(self.wal.last_appended_lsn())
    }

    pub fn create_table(&mut self, schema: Schema) -> io::Result<()> {
        self.create_table_full(schema, Vec::new(), Vec::new())
    }

    /// Create a table whose columns carry literal defaults. `defaults` is
    /// aligned to `schema.columns` by position (and may be shorter / empty for
    /// columns without a default).
    pub fn create_table_with_defaults(
        &mut self,
        schema: Schema,
        defaults: Vec<Option<Value>>,
    ) -> io::Result<()> {
        self.create_table_full(schema, defaults, Vec::new())
    }

    /// Create a table with per-column literal defaults and auto-increment
    /// flags. Both vecs are aligned to `schema.columns` by position (and may be
    /// empty). Defaults and auto flags are WAL-logged and persisted in the
    /// catalog so they survive a restart.
    pub fn create_table_full(
        &mut self,
        schema: Schema,
        defaults: Vec<Option<Value>>,
        auto_cols: Vec<bool>,
    ) -> io::Result<()> {
        self.create_table_with_indexes(schema, defaults, auto_cols, &[])
    }

    /// Create a table together with the column indexes declared with it, as
    /// one catalog change: `indexes` lists `(column, unique)` pairs, and a
    /// `type` with `unique` fields passes one unique index per field.
    ///
    /// The table and every index land in the same `catalog.bin` rewrite, so
    /// there is no point at which the table exists without them. Creating the
    /// table and then each index used to be one catalog write per object: a
    /// crash between them left the table without its unique index, and a
    /// client that retried the statement got "already exists" and carried on
    /// with no uniqueness (ENG-9346).
    ///
    /// Every refusal runs before the create record is logged, including a
    /// declared index whose file another index already uses, so a refused
    /// statement creates nothing. After the record is logged, the catalog
    /// rewrite is the statement's commit point. A crash or failure before it
    /// leaves the record as the last one naming the table, and recovery
    /// rolls such a create back instead of building the table from the
    /// record alone, which carries no indexes (see `moot_table_records`).
    pub fn create_table_with_indexes(
        &mut self,
        schema: Schema,
        defaults: Vec<Option<Value>>,
        auto_cols: Vec<bool>,
        indexes: &[(&str, bool)],
    ) -> io::Result<()> {
        self.ensure_no_active_transaction_for_ddl("create table")?;
        self.invalidate_structure();
        validate_table_name(&schema.table_name)?;
        for col in &schema.columns {
            validate_column_name(&col.name)?;
        }
        let name = schema.table_name.clone();
        if self.name_to_slot.contains_key(&name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("table '{name}' already exists"),
            ));
        }
        if let Some(other) = self.table_file_conflict(&name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                table_file_conflict_message("table", &name, other),
            ));
        }
        let mut declared: Vec<(&str, bool)> = Vec::with_capacity(indexes.len());
        for &(column, unique) in indexes {
            if schema.column_index(column).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "cannot create an index on '{name}.{column}': '{name}' has no column \
                         '{column}'"
                    ),
                ));
            }
            // A repeated column is a no-op, as `create_index_unique` treats
            // an index that already exists.
            if !declared.iter().any(|(other, _)| *other == column) {
                declared.push((column, unique));
            }
        }
        let columns: Vec<&str> = declared.iter().map(|(column, _)| *column).collect();
        if let Some(message) = self.declared_index_file_conflict(&name, &columns) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, message));
        }
        const VERB: &str = "create table";
        let logged = !self.wal.is_off();
        if logged {
            let payload = encode_ddl_create_table(&schema, &defaults, &auto_cols);
            self.log_ddl(WalRecordType::DdlCreateTable, &payload, VERB, &name)?;
        }
        #[cfg(test)]
        if take_create_table_crash_point(1) {
            let error = io::Error::other("injected crash after the create record");
            return Err(self.fail_ddl(logged, VERB, &name, error));
        }
        let mut table = match Table::create(schema, &self.data_dir) {
            Ok(table) => table,
            Err(error) => return Err(self.fail_ddl(logged, VERB, &name, error)),
        };
        #[cfg(test)]
        if take_create_table_crash_point(2) {
            let error = io::Error::other("injected crash after the heap file");
            return Err(self.fail_ddl(logged, VERB, &name, error));
        }
        table.heap.set_dirty_budget(Arc::clone(&self.dirty_budget));
        table.set_defaults(defaults);
        table.set_auto_cols(auto_cols);
        // The table is empty, so each build only writes an empty tree file.
        // Nothing points at those files until the catalog rewrite below.
        for (column, unique) in declared {
            if let Err(error) = table.create_index_with_unique(column, &self.data_dir, unique) {
                return Err(self.fail_ddl(logged, VERB, &name, error));
            }
            #[cfg(test)]
            if take_create_table_crash_point(3) {
                let error = io::Error::other("injected crash after an index file");
                return Err(self.fail_ddl(logged, VERB, &name, error));
            }
        }
        #[cfg(test)]
        if take_create_table_crash_point(4) {
            let error = io::Error::other("injected crash after every index file");
            return Err(self.fail_ddl(logged, VERB, &name, error));
        }
        let slot = self.tables.len();
        self.tables.push(table);
        self.name_to_slot.insert(name.clone(), slot);
        if let Err(error) = self.persist() {
            return Err(self.fail_ddl(logged, VERB, &name, error));
        }
        Ok(())
    }

    /// Per-column literal defaults for a table, aligned to its columns by
    /// position. `None` when the table is unknown; an empty slice when no
    /// column has a default.
    pub fn column_defaults(&self, table: &str) -> Option<&[Option<Value>]> {
        let slot = *self.name_to_slot.get(table)?;
        Some(self.tables[slot].defaults())
    }

    /// Which columns of a table are `auto`, aligned to its columns by position.
    /// `None` when the table is unknown; an empty slice when none are auto.
    pub fn auto_columns(&self, table: &str) -> Option<&[bool]> {
        let slot = *self.name_to_slot.get(table)?;
        Some(self.tables[slot].auto_cols())
    }

    /// Fill any omitted (`Empty`) auto column in `values` from the table's
    /// sequence and advance it. No-op when the table is unknown or has no auto
    /// columns. Fails closed if seeding the sequence requires a scan and that
    /// scan hits an unreadable page (a silently short seed would hand out
    /// colliding auto ids).
    pub fn assign_auto_columns(&mut self, table: &str, values: &mut [Value]) -> io::Result<()> {
        if let Some(&slot) = self.name_to_slot.get(table) {
            self.ensure_table_rollback_memento(slot);
            self.tables[slot].assign_auto(values)?;
        }
        Ok(())
    }

    /// Write the current set of schemas to disk atomically (write-then-rename).
    ///
    /// Mission 3: also writes the per-table list of indexed column names so
    /// `Catalog::open` can rehydrate b-tree indexes on restart.
    fn persist_at_activation_boundary(&self) -> Result<(), CatalogPersistError> {
        let cat_path = self.data_dir.join(CATALOG_FILE);
        let tmp_path = self.data_dir.join(format!("{CATALOG_FILE}.tmp"));
        let entries: Vec<CatalogEntryRef<'_>> = self
            .tables
            .iter()
            .map(|t| CatalogEntryRef {
                schema: &t.schema,
                indexed_cols: t.indexed_column_metas(),
                expression_indexes: t.expression_index_metas(),
                defaults: t.defaults(),
                auto_cols: t.auto_cols(),
            })
            .collect();
        write_catalog_file(
            &tmp_path,
            self.active_catalog_version,
            self.next_index_id,
            &entries,
            &self.links,
        )
        .map_err(CatalogPersistError::BeforeActivation)?;
        #[cfg(test)]
        if take_catalog_persist_failpoint(1) {
            return Err(CatalogPersistError::BeforeActivation(io::Error::other(
                "injected catalog failure before rename",
            )));
        }
        fs::rename(&tmp_path, &cat_path).map_err(CatalogPersistError::BeforeActivation)?;
        #[cfg(test)]
        let directory_sync = if take_catalog_persist_failpoint(2) {
            Err(io::Error::other(
                "injected catalog directory sync failure after rename",
            ))
        } else {
            sync_directory(&self.data_dir)
        };
        #[cfg(not(test))]
        let directory_sync = sync_directory(&self.data_dir);
        directory_sync.map_err(CatalogPersistError::AfterActivation)
    }

    fn persist(&self) -> io::Result<()> {
        self.persist_at_activation_boundary()
            .map_err(CatalogPersistError::into_io_error)
    }

    /// Resolve a table name to its current slot index. DROP TABLE uses
    /// swap-remove, so prepared-query fast paths pair this value with
    /// [`Self::structure_generation`] before every slot-indexed access.
    #[inline]
    pub fn table_slot(&self, name: &str) -> Option<usize> {
        self.name_to_slot.get(name).copied()
    }

    /// O(1) prepared-metadata validity token. It is process-local by design:
    /// prepared queries do not cross process boundaries, and a reopened or
    /// rollback-replaced Catalog must invalidate every cached slot/offset.
    #[inline]
    pub fn structure_generation(&self) -> u64 {
        self.structure_generation
    }

    #[inline]
    fn invalidate_structure(&mut self) {
        self.structure_generation = next_structure_generation();
    }

    fn has_same_prepared_structure(&self, other: &Self) -> bool {
        // Links are part of the structure prepared plans resolve against, even
        // though DDL inside a transaction is refused today and so no rollback
        // can currently change them.
        self.links == other.links
            && self.tables.len() == other.tables.len()
            && self.tables.iter().zip(&other.tables).all(|(left, right)| {
                let left_schema = &left.schema;
                let right_schema = &right.schema;
                left_schema.table_name == right_schema.table_name
                    && left_schema.columns.len() == right_schema.columns.len()
                    && left_schema.columns.iter().zip(&right_schema.columns).all(
                        |(left_col, right_col)| {
                            left_col.name == right_col.name
                                && left_col.type_id == right_col.type_id
                                && left_col.required == right_col.required
                                && left_col.position == right_col.position
                        },
                    )
                    && left.defaults() == right.defaults()
                    && left.auto_cols() == right.auto_cols()
                    && {
                        let left_indexes = left.indexed_column_metas();
                        let right_indexes = right.indexed_column_metas();
                        left_indexes.len() == right_indexes.len()
                            && left_indexes.iter().zip(&right_indexes).all(
                                |(left_index, right_index)| {
                                    left_index.name == right_index.name
                                        && left_index.unique == right_index.unique
                                },
                            )
                    }
                    && left.expression_index_metas() == right.expression_index_metas()
            })
    }

    /// O(1) slot-indexed table access. Panics on an out-of-range slot
    /// — callers must have obtained the slot via `table_slot()`.
    #[inline]
    pub fn table_by_slot(&self, slot: usize) -> &Table {
        &self.tables[slot]
    }

    /// Mutable counterpart to [`Self::table_by_slot`].
    #[inline]
    pub fn table_by_slot_mut(&mut self, slot: usize) -> &mut Table {
        &mut self.tables[slot]
    }

    pub fn get_table(&self, name: &str) -> Option<&Table> {
        let slot = *self.name_to_slot.get(name)?;
        Some(&self.tables[slot])
    }

    pub fn get_table_mut(&mut self, name: &str) -> Option<&mut Table> {
        let slot = *self.name_to_slot.get(name)?;
        Some(&mut self.tables[slot])
    }

    /// Whether `table` may hold v2 (spilled) rows (see
    /// [`Table::has_overflow_rows`]). Unknown table ⇒ false. The executor gates
    /// its v1-only raw-byte fast paths on this.
    #[inline]
    pub fn table_has_overflow(&self, table: &str) -> bool {
        self.get_table(table)
            .map(|t| t.has_overflow_rows())
            .unwrap_or(false)
    }

    /// Private helper: resolve a table name to `&Table`, or return an
    /// `io::Error` with the same "table '<name>' not found" message the
    /// older `get_mut().ok_or_else(...)` callers produced. Phase 18
    /// consolidates ~14 copies of that idiom into this one place.
    #[inline]
    fn by_name(&self, table: &str) -> io::Result<&Table> {
        let slot = *self
            .name_to_slot
            .get(table)
            .ok_or_else(|| table_not_found(table))?;
        Ok(&self.tables[slot])
    }

    /// Mutable counterpart to [`Self::by_name`].
    #[inline]
    fn by_name_mut(&mut self, table: &str) -> io::Result<&mut Table> {
        let slot = self.slot_of(table)?;
        Ok(&mut self.tables[slot])
    }

    /// Mark-and-sweep one table's overflow pages, returning the number of pages
    /// reclaimed (design 3.6, door D12). Reclaimed pages are logged as a single
    /// `OverflowFree` record so the reclamation is crash-safe, then returned to
    /// the free list for reuse. Intended to run under the table write lock.
    pub fn sweep(&mut self, table: &str) -> io::Result<usize> {
        let slot = self.slot_of(table)?;
        let reclaimed = self.tables[slot].sweep_overflow()?;
        if !reclaimed.is_empty() && !self.wal.is_off() {
            let payload = encode_overflow_free_payload(table, &reclaimed);
            self.wal.append(0, WalRecordType::OverflowFree, &payload)?;
            self.wal.flush()?;
        }
        Ok(reclaimed.len())
    }

    /// Sweep overflow pages across every table. Returns the total reclaimed.
    pub fn sweep_all(&mut self) -> io::Result<usize> {
        let names: Vec<String> = self
            .tables
            .iter()
            .map(|t| t.schema.table_name.clone())
            .collect();
        let mut total = 0;
        for name in names {
            total += self.sweep(&name)?;
        }
        Ok(total)
    }

    fn slot_of(&self, table: &str) -> io::Result<usize> {
        self.name_to_slot
            .get(table)
            .copied()
            .ok_or_else(|| table_not_found(table))
    }

    pub fn insert(&mut self, table: &str, values: &Row) -> io::Result<RowId> {
        let slot = self.slot_of(table)?;
        self.insert_by_slot(slot, values)
    }

    /// WAL-logged insert addressed by table slot index instead of name.
    /// Backs the executor's prepared-insert fast path, which resolves the
    /// slot at prepare time to skip the name→slot hash probe. Behaves exactly
    /// like [`Self::insert`] (logs the record with the real RowId, stamps the
    /// landing page's LSN).
    pub fn insert_by_slot(&mut self, slot: usize, values: &Row) -> io::Result<RowId> {
        self.ensure_table_rollback_memento(slot);
        if self.wal.is_off() {
            return self.tables[slot].insert(values);
        }
        let expr_keys = self.tables[slot].preflight_insert(values)?;
        let tx_id = self.next_tx();
        let autocommit = self.active_tx_id.is_none();
        let Catalog {
            tables,
            wal,
            wal_encode_scratch,
            ..
        } = self;
        let tbl = &mut tables[slot];
        // Spill-aware encode into the reusable scratch buffer (logs any
        // overflow chains under `tx_id`, before the Insert record).
        encode_row_with_spill_logged_into(tbl, wal, tx_id, values, wal_encode_scratch)?;
        // Insert first so the WAL record carries the real RowId (unique
        // preflight already succeeded above).
        let new_rid =
            tbl.insert_encoded_checked(values, wal_encode_scratch, expr_keys.as_deref())?;
        wal.append_row_record(
            tx_id,
            WalRecordType::Insert,
            &tbl.schema.table_name,
            new_rid.page_id,
            new_rid.slot_index,
            wal_encode_scratch,
        )?;
        if autocommit {
            self.pending_autocommit_tx_ids.push(tx_id);
        }
        let lsn = wal.last_appended_lsn();
        if lsn > 0 {
            tbl.heap.set_page_lsn(new_rid.page_id, lsn)?;
        }
        Ok(new_rid)
    }

    /// Bulk WAL-logged insert of multiple rows into one table. Resolves the
    /// table slot and rollback memento once, shares a single transaction id
    /// across the batch, reuses the catalog's scratch buffer for every row,
    /// and batch-inserts non-unique secondary indexes via sorted leaf merges
    /// when inserting at least 64 rows.
    pub fn insert_many(&mut self, table: &str, rows: &[Row]) -> io::Result<()> {
        let slot = self.slot_of(table)?;
        self.ensure_table_rollback_memento(slot);
        if rows.is_empty() {
            return Ok(());
        }
        if self.wal.is_off() {
            let tbl = &mut self.tables[slot];
            let batch_non_unique =
                rows.len() >= 64 && tbl.expression_indexes.is_empty() && tbl.has_non_unique_index();
            if !batch_non_unique {
                for values in rows {
                    tbl.insert(values)?;
                }
                return Ok(());
            }
            let mut rids = Vec::with_capacity(rows.len());
            let mut scratch = Vec::new();
            // Set when an overflow (spill) row ends the batched prefix.
            let mut switched_to_per_row = false;
            let loop_res: io::Result<()> = (|| {
                for values in rows {
                    let _ = tbl.preflight_insert(values)?;
                    if crate::row::v1_encoded_len(tbl.row_layout(), values)
                        > crate::page::MAX_ROW_DATA_SIZE
                    {
                        // Overflow spill row: the regular `insert` writes it
                        // with every index maintained. It and the rows after
                        // it go one by one, below.
                        tbl.insert(values)?;
                        switched_to_per_row = true;
                        return Ok(());
                    }
                    crate::row::encode_row_into_with_layout(
                        &tbl.schema,
                        tbl.row_layout(),
                        values,
                        &mut scratch,
                    );
                    let rid = tbl.insert_encoded_checked_unique_only(values, &scratch)?;
                    rids.push(rid);
                }
                Ok(())
            })();
            // The batched prefix is in the heap and its unique indexes either
            // way; add its deferred non-unique entries before anything else.
            let done = rids.len();
            tbl.maintain_non_unique_indexes_batch(&rows[..done], &rids);
            loop_res?;
            if switched_to_per_row {
                // Row `done` is the spill row, already inserted above.
                for values in &rows[done + 1..] {
                    tbl.insert(values)?;
                }
            }
            return Ok(());
        }
        let tx_id = self.next_tx();
        let autocommit = self.active_tx_id.is_none();
        let Catalog {
            tables,
            wal,
            wal_encode_scratch,
            ..
        } = self;
        let tbl = &mut tables[slot];
        let batch_non_unique =
            rows.len() >= 64 && tbl.expression_indexes.is_empty() && tbl.has_non_unique_index();
        let mut rids = batch_non_unique.then(|| Vec::with_capacity(rows.len()));
        // Amortize file extension on large loads. Small statements should
        // not pay to reserve (and trim) a mostly unused run of pages.
        if rows.len() >= 256 {
            tbl.heap.begin_insert_batch();
        }
        let loop_res: io::Result<()> = (|| {
            for values in rows {
                let expr_keys = tbl.preflight_insert(values)?;
                encode_row_with_spill_logged_into(tbl, wal, tx_id, values, wal_encode_scratch)?;
                let new_rid = if let Some(rids) = &mut rids {
                    let rid = tbl.insert_encoded_checked_unique_only(values, wal_encode_scratch)?;
                    rids.push(rid);
                    rid
                } else {
                    tbl.insert_encoded_checked(values, wal_encode_scratch, expr_keys.as_deref())?
                };
                wal.append_row_record(
                    tx_id,
                    WalRecordType::Insert,
                    &tbl.schema.table_name,
                    new_rid.page_id,
                    new_rid.slot_index,
                    wal_encode_scratch,
                )?;
                let lsn = wal.last_appended_lsn();
                if lsn > 0 {
                    tbl.heap.set_page_lsn(new_rid.page_id, lsn)?;
                }
            }
            Ok(())
        })();
        // End the reservation even on a late constraint or I/O error, but
        // retain the original error and maintain the inserted prefix below.
        let finish = tbl.heap.finish_insert_batch();
        if let Some(rids) = rids {
            // Always bring non-unique indexes up to date for every row already
            // inserted into the heap (even on mid-batch unique/I/O error).
            tbl.maintain_non_unique_indexes_batch(&rows[..rids.len()], &rids);
        }
        loop_res?;
        finish?;
        if autocommit {
            self.pending_autocommit_tx_ids.push(tx_id);
        }
        Ok(())
    }

    /// Read one row by [`RowId`].
    ///
    /// `Ok(None)` when no live row has that id, and also when `table` does not
    /// exist: a caller that needs to tell the two apart resolves the table
    /// first.
    pub fn get(&self, table: &str, rid: RowId) -> io::Result<Option<Row>> {
        match self.get_table(table) {
            Some(tbl) => tbl.get(rid),
            None => Ok(None),
        }
    }

    pub fn get_projected(
        &self,
        table: &str,
        rid: RowId,
        column_indices: &[usize],
    ) -> io::Result<Option<Vec<Value>>> {
        self.by_name(table)?.get_projected(rid, column_indices)
    }

    pub fn delete(&mut self, table: &str, rid: RowId) -> io::Result<()> {
        let slot = self.slot_of(table)?;
        self.ensure_table_rollback_memento(slot);
        // Capture the deleted row's overflow chain BEFORE the heap slot is
        // cleared, so it can be freed once safe (design 3.6). Empty for
        // inline-only tables (cheap `has_overflow_rows` check).
        let old_pages = self.tables[slot].overflow_chain_pages_at(rid)?;
        // Mission B (post-review, second pass): WAL Off → no payload
        // construction.
        if self.wal.is_off() {
            self.tables[slot].delete(rid)?;
            self.free_overflow_chain(slot, old_pages);
            return Ok(());
        }
        let tx_id = self.next_tx();
        // Delete records carry only the rid — no row payload.
        self.wal_log(tx_id, WalRecordType::Delete, table, rid, &[])?;
        let lsn = self.wal.last_appended_lsn();
        self.tables[slot].delete(rid)?;
        // Redoing a delete is idempotent, so the stamp is not what makes
        // recovery correct here: it is what lets the per-page guard skip a
        // record whose page already reached disk, instead of re-walking every
        // delete the WAL still holds on every single recovery.
        if lsn > 0 {
            self.tables[slot].heap.set_page_lsn(rid.page_id, lsn)?;
        }
        self.free_overflow_chain(slot, old_pages);
        Ok(())
    }

    /// Mission C Phase 12: bulk delete a list of rids, batching btree
    /// maintenance. See [`Table::delete_many`] for the full explanation
    /// and fall-through rules. Returns the number of rows removed.
    pub fn delete_many(&mut self, table: &str, rids: &[RowId]) -> io::Result<u64> {
        // Mission 2: log every rid as an individual Delete record. The
        // WAL flush is deferred to the executor's statement-end
        // `sync_wal` — see [`Self::wal_log`] for the group-commit rules.
        //
        // Mission B (post-review, second pass): in Off mode skip the
        // entire per-row payload loop — `wal.append` would no-op every
        // call but the `encode_wal_payload` Vec alloc would still run.
        let slot = self.slot_of(table)?;
        self.ensure_table_rollback_memento(slot);
        // Gather every deleted row's overflow chain up front (empty and cheap
        // for inline-only tables) so the pages can be freed once safe.
        let old_pages = self.collect_overflow_pages(slot, rids)?;
        if self.wal.is_off() {
            let count = self.tables[slot].delete_many(rids)?;
            self.free_overflow_chain(slot, old_pages);
            return Ok(count);
        }
        let tx_id = self.next_tx();
        for &rid in rids {
            self.wal.append_row_record(
                tx_id,
                WalRecordType::Delete,
                table,
                rid.page_id,
                rid.slot_index,
                &[],
            )?;
        }
        if self.active_tx_id.is_none() && !rids.is_empty() {
            self.pending_autocommit_tx_ids.push(tx_id);
        }
        let count = self.tables[slot].delete_many(rids)?;
        // Stamp every page this touched with the batch's last LSN, like
        // every other writer. These pages used to reach disk holding deletes
        // newer than their LSN, and replay then redid older records onto
        // them (ENG-9339).
        let mut pages: Vec<u32> = rids.iter().map(|rid| rid.page_id).collect();
        pages.sort_unstable();
        pages.dedup();
        let lsn = self.wal.last_appended_lsn();
        self.tables[slot].heap.stamp_written_pages(&pages, lsn)?;
        self.free_overflow_chain(slot, old_pages);
        Ok(count)
    }

    /// Collect all overflow-chain pages referenced by `rids` in one table.
    /// Returns empty for inline-only tables without touching any row.
    fn collect_overflow_pages(&self, slot: usize, rids: &[RowId]) -> io::Result<Vec<u32>> {
        if !self.tables[slot].has_overflow_rows() {
            return Ok(Vec::new());
        }
        let mut pages = Vec::new();
        for &rid in rids {
            pages.extend(self.tables[slot].overflow_chain_pages_at(rid)?);
        }
        Ok(pages)
    }

    /// Single-pass scan-and-delete driven by a raw-bytes predicate. See
    /// [`Table::scan_delete_matching`] and `HeapFile::scan_delete_matching`
    /// for the fusion rationale.
    ///
    /// Prefer [`Self::scan_delete_matching_logged`] from any
    /// caller that needs crash durability. This variant writes no WAL
    /// records, so a crash between the scan and the next checkpoint
    /// would lose the deletes. Kept here for internal paths (e.g.
    /// `drop_table`) where the whole heap is about to be removed anyway.
    pub fn scan_delete_matching<P>(&mut self, table: &str, pred: P) -> io::Result<u64>
    where
        P: FnMut(&[u8]) -> bool,
    {
        let slot = self.slot_of(table)?;
        self.ensure_table_rollback_memento(slot);
        self.tables[slot].scan_delete_matching(pred)
    }

    /// WAL-logged variant of [`Self::scan_delete_matching`].
    /// Every matched row emits one `WalRecordType::Delete` record in the
    /// same single-pass scan (via the table's `_with_hook` variant), so
    /// crash recovery sees every deletion. Used by the executor's
    /// `Delete(Filter(SeqScan))` and bare `Delete(SeqScan)` fast paths.
    ///
    /// Performance cost vs the non-logged primitive is one per-row WAL
    /// append into the in-memory buffer plus one `fsync` at the end —
    /// the heap scan itself still runs as a single pass with one
    /// `ensure_hot` per page.
    pub fn scan_delete_matching_logged<P>(&mut self, table: &str, pred: P) -> io::Result<u64>
    where
        P: FnMut(&[u8]) -> bool,
    {
        // Mission B (post-review, second pass): in Off mode the per-row
        // hook would build a Vec, do five extends, and then `append`
        // would no-op. Skip the WAL hook entirely and route through
        // the no-WAL primitive — same single-pass scan, zero per-row
        // payload work.
        if self.wal.is_off() {
            let slot = self.slot_of(table)?;
            self.ensure_table_rollback_memento(slot);
            return self.tables[slot].scan_delete_matching(pred);
        }
        // Resolve slot up front so we can split the borrow — the user
        // hook closes over `&mut self.wal`, which can't coexist with a
        // `by_name_mut` borrow of `self.tables`.
        let slot = *self
            .name_to_slot
            .get(table)
            .ok_or_else(|| table_not_found(table))?;
        self.ensure_table_rollback_memento(slot);
        let tx_id = self.next_tx();
        let autocommit = self.active_tx_id.is_none();
        // Split-borrow the catalog fields so the hook can write into
        // `wal` while the scan pins `tables[slot]` mutably.
        let Catalog { tables, wal, .. } = self;
        let tbl = &mut tables[slot];
        let mut wal_err: Option<io::Error> = None;
        // The pages this changes, to stamp once the scan is done (the
        // scan holds the heap, so the hook cannot).
        let mut touched: Vec<u32> = Vec::new();
        let count = tbl.scan_delete_matching_with_hook(pred, |rid, _row_bytes| {
            if touched.last() != Some(&rid.page_id) {
                touched.push(rid.page_id);
            }
            if wal_err.is_none() {
                if let Err(e) = wal.append_row_record(
                    tx_id,
                    WalRecordType::Delete,
                    table,
                    rid.page_id,
                    rid.slot_index,
                    &[],
                ) {
                    wal_err = Some(e);
                }
            }
        })?;
        if let Some(e) = wal_err {
            return Err(e);
        }
        // Stamp like every other writer: see `delete_many`.
        tbl.heap
            .stamp_written_pages(&touched, wal.last_appended_lsn())?;
        if autocommit && count > 0 {
            self.pending_autocommit_tx_ids.push(tx_id);
        }
        // Flush is deferred to the executor's statement-end `sync_wal`.
        Ok(count)
    }

    /// Single-pass fused scan + in-place patch with WAL logging.
    /// Evaluates `pred` on raw row bytes and applies `try_mutate` to each
    /// match on the same hot page — no second pass. Returns
    /// `(patched_count, fallback_rids)`.
    ///
    /// Perf sprint: update analogue of `scan_delete_matching_logged`.
    /// Eliminates the two-pass collect-then-patch pattern.
    pub fn scan_patch_matching_logged<P, M>(
        &mut self,
        table: &str,
        pred: P,
        try_mutate: M,
    ) -> io::Result<(u64, Vec<RowId>)>
    where
        P: FnMut(&[u8]) -> bool,
        M: FnMut(&mut [u8]) -> Option<u16>,
    {
        if self.wal.is_off() {
            let slot = self.slot_of(table)?;
            self.ensure_table_rollback_memento(slot);
            return self.tables[slot].scan_patch_matching_with_hook(pred, try_mutate, |_, _| {});
        }
        let slot = *self
            .name_to_slot
            .get(table)
            .ok_or_else(|| table_not_found(table))?;
        self.ensure_table_rollback_memento(slot);
        let tx_id = self.next_tx();
        let autocommit = self.active_tx_id.is_none();
        let Catalog { tables, wal, .. } = self;
        let tbl = &mut tables[slot];
        let mut wal_err: Option<io::Error> = None;
        // The pages this changes, to stamp once the scan is done (the
        // scan holds the heap, so the hook cannot).
        let mut touched: Vec<u32> = Vec::new();
        let result = tbl.scan_patch_matching_with_hook(pred, try_mutate, |rid, row_bytes| {
            if touched.last() != Some(&rid.page_id) {
                touched.push(rid.page_id);
            }
            if wal_err.is_none() {
                if let Err(e) = wal.append_row_record(
                    tx_id,
                    WalRecordType::Update,
                    table,
                    rid.page_id,
                    rid.slot_index,
                    row_bytes,
                ) {
                    wal_err = Some(e);
                }
            }
        })?;
        if let Some(e) = wal_err {
            return Err(e);
        }
        // Stamp like every other writer: see `delete_many`.
        tbl.heap
            .stamp_written_pages(&touched, wal.last_appended_lsn())?;
        if autocommit && result.0 > 0 {
            self.pending_autocommit_tx_ids.push(tx_id);
        }
        Ok(result)
    }

    pub fn update(&mut self, table: &str, rid: RowId, values: &Row) -> io::Result<RowId> {
        // Mission B (post-review, second pass): WAL Off → no payload
        // construction.
        if self.wal.is_off() {
            let slot = self.slot_of(table)?;
            self.ensure_table_rollback_memento(slot);
            let old_pages = self.tables[slot].overflow_chain_pages_at(rid)?;
            let new_rid = self.tables[slot].update(rid, values)?;
            self.free_overflow_chain(slot, old_pages);
            return Ok(new_rid);
        }
        let slot = self.slot_of(table)?;
        self.ensure_table_rollback_memento(slot);
        self.update_logged(slot, table, rid, values, None)
    }

    /// Shared WAL-logged body of [`Self::update`] and [`Self::update_hinted`].
    /// The two entry points differ only in the changed-column hint they pass
    /// through to the table, and the redo shape they have to log is decided
    /// identically, so the decision lives in one place.
    fn update_logged(
        &mut self,
        slot: usize,
        table: &str,
        rid: RowId,
        values: &Row,
        changed_col_indices: Option<&[usize]>,
    ) -> io::Result<RowId> {
        self.tables[slot].preflight_update_hinted(rid, values, changed_col_indices)?;
        let tx_id = self.next_tx();
        let autocommit = self.active_tx_id.is_none();
        // Capture the old row's overflow chain (empty for inline-only tables)
        // BEFORE the update replaces it, so it can be freed once safe (design
        // 3.6). A chain-replacing update always orphans the old chain.
        let old_pages = self.tables[slot].overflow_chain_pages_at(rid)?;
        let Catalog {
            tables,
            wal,
            wal_encode_scratch,
            pending_autocommit_tx_ids,
            ..
        } = self;
        let tbl = &mut tables[slot];
        // Spill-aware encode into the reusable scratch buffer: logs any
        // overflow chains under `tx_id` (before the row record).
        encode_row_with_spill_logged_into(tbl, wal, tx_id, values, wal_encode_scratch)?;
        // Reject oversized rows BEFORE appending any record: a logged mutation
        // the heap then rejects would poison the next replay. (A v2 stub row is
        // always small; only a non-spilled v1 row can trip this.)
        check_encoded_row_size(wal_encode_scratch)?;
        let fit = tbl.heap.update_fit(rid, wal_encode_scratch.len())?;
        if fit == UpdateFit::Relocates {
            wal.append_row_record(
                tx_id,
                WalRecordType::Delete,
                table,
                rid.page_id,
                rid.slot_index,
                &[],
            )?;
            let delete_lsn = wal.last_appended_lsn();
            let new_rid =
                tbl.update_encoded_checked(rid, values, wal_encode_scratch, changed_col_indices)?;
            wal.append_row_record(
                tx_id,
                WalRecordType::Insert,
                table,
                new_rid.page_id,
                new_rid.slot_index,
                wal_encode_scratch,
            )?;
            if autocommit {
                pending_autocommit_tx_ids.push(tx_id);
            }
            let insert_lsn = wal.last_appended_lsn();
            if delete_lsn > 0 {
                tbl.heap.set_page_lsn(rid.page_id, delete_lsn)?;
            }
            if insert_lsn > 0 {
                tbl.heap.set_page_lsn(new_rid.page_id, insert_lsn)?;
            }
            self.free_overflow_chain(slot, old_pages);
            return Ok(new_rid);
        }
        wal.append_row_record(
            tx_id,
            WalRecordType::Update,
            table,
            rid.page_id,
            rid.slot_index,
            wal_encode_scratch,
        )?;
        if autocommit {
            pending_autocommit_tx_ids.push(tx_id);
        }
        let lsn = wal.last_appended_lsn();
        let new_rid =
            tbl.update_encoded_checked(rid, values, wal_encode_scratch, changed_col_indices)?;
        if lsn > 0 {
            tbl.heap.set_page_lsn(new_rid.page_id, lsn)?;
        }
        self.free_overflow_chain(slot, old_pages);
        Ok(new_rid)
    }

    /// Mission C Phase 2: update with a hint about which columns actually
    /// changed. Lets [`Table::update_hinted`] skip the old-row read when
    /// the hint shows no indexed column is in the changed set.
    pub fn update_hinted(
        &mut self,
        table: &str,
        rid: RowId,
        values: &Row,
        changed_col_indices: Option<&[usize]>,
    ) -> io::Result<RowId> {
        // Mission B (post-review, second pass): WAL Off → no payload
        // construction. The `update_by_filter` powql bench drives this
        // path tens of thousands of times per iteration.
        if self.wal.is_off() {
            let slot = self.slot_of(table)?;
            self.ensure_table_rollback_memento(slot);
            let old_pages = self.tables[slot].overflow_chain_pages_at(rid)?;
            let new_rid = self.tables[slot].update_hinted(rid, values, changed_col_indices)?;
            self.free_overflow_chain(slot, old_pages);
            return Ok(new_rid);
        }
        let slot = self.slot_of(table)?;
        self.ensure_table_rollback_memento(slot);
        self.update_logged(slot, table, rid, values, changed_col_indices)
    }

    /// Mission C Phase 4: fast-path update that patches a row's raw bytes
    /// in place, skipping decode/encode. Caller guarantees the mutation
    /// preserves the row length and touches no indexed column. Returns
    /// `Ok(true)` if the patch landed, `Ok(false)` if the row is gone.
    ///
    /// This primitive does NOT log to the WAL. Executor
    /// callers must route through [`Self::update_row_bytes_logged`] (or
    /// [`Self::update_row_bytes_logged_by_slot`]) so crash recovery
    /// sees the patched bytes. This raw form is retained for replay
    /// itself and any future callers that can tolerate the non-durable
    /// contract.
    #[inline]
    pub fn with_row_bytes_mut<F>(&mut self, table: &str, rid: RowId, f: F) -> io::Result<bool>
    where
        F: FnOnce(&mut [u8]),
    {
        let slot = self.slot_of(table)?;
        self.ensure_table_rollback_memento(slot);
        self.tables[slot].with_row_bytes_mut(rid, f)
    }

    /// WAL-logged variant of [`Self::with_row_bytes_mut`].
    /// Applies `f` to the live row bytes on the hot page, then reads
    /// the mutated bytes back and emits a `WalRecordType::Update`
    /// record so replay will re-apply the same patch after a crash.
    ///
    /// Ordering: the hot-page mutation happens first (in-memory only,
    /// no disk I/O), then the WAL record is appended and flushed. A
    /// crash after the mutation but before the WAL flush loses the
    /// update, but the caller never saw success in that case, so the
    /// contract holds: any `Ok(true)` return is durable.
    ///
    /// No hot-page eviction can happen between steps because this
    /// method holds the catalog's `&mut self` exclusively.
    #[inline]
    pub fn update_row_bytes_logged<F>(&mut self, table: &str, rid: RowId, f: F) -> io::Result<bool>
    where
        F: FnOnce(&mut [u8]),
    {
        let slot = *self
            .name_to_slot
            .get(table)
            .ok_or_else(|| table_not_found(table))?;
        self.ensure_table_rollback_memento(slot);
        self.update_row_bytes_logged_by_slot(slot, rid, f)
    }

    /// Slot-indexed counterpart to [`Self::update_row_bytes_logged`].
    /// Used by prepared-query fast paths that already cached the table
    /// slot at prepare time and want to skip the name->slot probe on
    /// every execution.
    #[inline]
    pub fn update_row_bytes_logged_by_slot<F>(
        &mut self,
        slot: usize,
        rid: RowId,
        f: F,
    ) -> io::Result<bool>
    where
        F: FnOnce(&mut [u8]),
    {
        self.ensure_table_rollback_memento(slot);
        // Step 1: apply the mutation on the hot page. Failure here
        // (slot gone) short-circuits with Ok(false) — no WAL record.
        let tbl = &mut self.tables[slot];
        let ok = tbl.with_row_bytes_mut(rid, f)?;
        if !ok {
            return Ok(false);
        }
        // Mission B (post-review, second pass): in Off mode the per-row
        // get + clone + table-name clone + wal_log call are all wasted
        // — `wal.append` would no-op. Skip the snapshot path entirely.
        if self.wal.is_off() {
            return Ok(true);
        }
        // Step 2: borrow the now-mutated bytes directly off the pinned hot
        // page and stream straight into the WAL (zero Vec/String allocations).
        let tx_id = self.next_tx();
        let autocommit = self.active_tx_id.is_none();
        let Catalog {
            tables,
            wal,
            pending_autocommit_tx_ids,
            ..
        } = self;
        let tbl = &mut tables[slot];
        let table_name = &tbl.schema.table_name;
        let mut logged = false;
        let mut wal_err: Option<io::Error> = None;
        let found = tbl.heap.with_row_bytes(rid, |new_bytes| {
            match wal.append_row_record(
                tx_id,
                WalRecordType::Update,
                table_name,
                rid.page_id,
                rid.slot_index,
                new_bytes,
            ) {
                Ok(()) => logged = true,
                Err(e) => wal_err = Some(e),
            }
        })?;
        if let Some(e) = wal_err {
            return Err(e);
        }
        if found.is_none() || !logged {
            return Ok(false);
        }
        // Stamp like every other writer: see `delete_many`.
        tbl.heap
            .stamp_written_pages(&[rid.page_id], wal.last_appended_lsn())?;
        if autocommit {
            pending_autocommit_tx_ids.push(tx_id);
        }
        Ok(true)
    }

    /// Mission C Phase 10: var-column in-place update fast path. Patches
    /// a single variable-length column's bytes directly into the row's
    /// slot, shrinking the row if the new value is smaller. Returns
    /// `Ok(false)` if the new value would grow the row (caller must fall
    /// back to the full encode path) or the row is gone.
    ///
    /// Caller guarantees no indexed column is touched — indexes are NOT
    /// maintained by this primitive.
    ///
    /// Not WAL-logged. Executor callers should use
    /// [`Self::patch_var_col_logged`] instead.
    #[inline]
    pub fn patch_var_col_in_place(
        &mut self,
        table: &str,
        rid: RowId,
        col_idx: usize,
        new_value: Option<&[u8]>,
    ) -> io::Result<bool> {
        let slot = self.slot_of(table)?;
        self.ensure_table_rollback_memento(slot);
        self.tables[slot].patch_var_col_in_place(rid, col_idx, new_value)
    }

    /// WAL-logged variant of [`Self::patch_var_col_in_place`].
    /// Runs the in-place shrink on the hot page, then reads the mutated
    /// row bytes back and logs a `WalRecordType::Update` record. On a
    /// `false` return (grow-case bail) nothing is logged — the caller's
    /// fall-through to `update_hinted` handles the WAL itself.
    pub fn patch_var_col_logged(
        &mut self,
        table: &str,
        rid: RowId,
        col_idx: usize,
        new_value: Option<&[u8]>,
    ) -> io::Result<bool> {
        let slot = *self
            .name_to_slot
            .get(table)
            .ok_or_else(|| table_not_found(table))?;
        self.ensure_table_rollback_memento(slot);
        let tbl = &mut self.tables[slot];
        let ok = tbl.patch_var_col_in_place(rid, col_idx, new_value)?;
        if !ok {
            return Ok(false);
        }
        // Mission B (post-review, second pass): WAL Off → skip the
        // snapshot + clone + log entirely.
        if self.wal.is_off() {
            return Ok(true);
        }
        let tx_id = self.next_tx();
        let autocommit = self.active_tx_id.is_none();
        let Catalog {
            tables,
            wal,
            pending_autocommit_tx_ids,
            ..
        } = self;
        let tbl = &mut tables[slot];
        let table_name = &tbl.schema.table_name;
        let mut logged = false;
        let mut wal_err: Option<io::Error> = None;
        let found = tbl.heap.with_row_bytes(rid, |new_bytes| {
            match wal.append_row_record(
                tx_id,
                WalRecordType::Update,
                table_name,
                rid.page_id,
                rid.slot_index,
                new_bytes,
            ) {
                Ok(()) => logged = true,
                Err(e) => wal_err = Some(e),
            }
        })?;
        if let Some(e) = wal_err {
            return Err(e);
        }
        if found.is_none() || !logged {
            return Ok(false);
        }
        // Stamp like every other writer: see `delete_many`.
        tbl.heap
            .stamp_written_pages(&[rid.page_id], wal.last_appended_lsn())?;
        if autocommit {
            pending_autocommit_tx_ids.push(tx_id);
        }
        Ok(true)
    }

    /// Batch zero-decode update for a single non-indexed variable-length
    /// column across `rids` (used for growing fallback rows from
    /// `scan_patch_matching_logged`). Patches raw v0/v1 row bytes directly into
    /// the catalog's scratch buffer, handles both in-place and relocating heap
    /// updates with full WAL logging and index repointing, and returns
    /// `(updated_count, unhandled_rids)` for any v2 or oversized rows that must
    /// fall back to the full reassembling update path.
    pub fn patch_var_cols_growing_logged(
        &mut self,
        table: &str,
        rids: &[RowId],
        col_idx: usize,
        new_value: Option<&[u8]>,
    ) -> io::Result<(u64, Vec<RowId>)> {
        if rids.is_empty() {
            return Ok((0, Vec::new()));
        }
        let slot = self.slot_of(table)?;
        if self.tables[slot].has_indexed_col(col_idx)
            || !self.tables[slot].expression_indexes.is_empty()
        {
            return Ok((0, rids.to_vec()));
        }
        self.ensure_table_rollback_memento(slot);
        let wal_off = self.wal.is_off();
        let tx_id = if wal_off { 0 } else { self.next_tx() };
        let autocommit = self.active_tx_id.is_none();
        let Catalog {
            tables,
            wal,
            wal_encode_scratch,
            pending_autocommit_tx_ids,
            ..
        } = self;
        let tbl = &mut tables[slot];
        let mut updated = 0u64;
        let mut unhandled: Vec<RowId> = Vec::new();
        let batch_non_unique = rids.len() >= 64 && tbl.has_non_unique_index();
        let non_unique_count = if batch_non_unique {
            tbl.non_unique_index_count()
        } else {
            0
        };
        let mut reloc_old: Vec<Vec<Value>> = (0..non_unique_count)
            .map(|_| Vec::with_capacity(rids.len()))
            .collect();
        let mut reloc_new: Vec<Vec<(Value, RowId)>> = (0..non_unique_count)
            .map(|_| Vec::with_capacity(rids.len()))
            .collect();

        let loop_res: io::Result<()> = (|| {
            for &rid in rids {
                let patched =
                    tbl.patch_var_col_raw_into(rid, col_idx, new_value, wal_encode_scratch)?;
                match patched {
                    None => continue, // row disappeared
                    Some(None) => {
                        unhandled.push(rid);
                        continue;
                    }
                    Some(Some(())) => {}
                }

                if wal_off {
                    let new_rid = tbl.heap.update(rid, wal_encode_scratch)?;
                    if new_rid != rid {
                        if batch_non_unique {
                            tbl.repoint_unique_and_record_non_unique_from_raw(
                                rid,
                                new_rid,
                                wal_encode_scratch,
                                &mut reloc_old,
                                &mut reloc_new,
                            );
                        } else {
                            tbl.repoint_indexes_from_raw(rid, new_rid, wal_encode_scratch);
                        }
                    }
                    updated += 1;
                    continue;
                }

                let fit = tbl.heap.update_fit(rid, wal_encode_scratch.len())?;
                if fit == UpdateFit::Relocates {
                    wal.append_row_record(
                        tx_id,
                        WalRecordType::Delete,
                        table,
                        rid.page_id,
                        rid.slot_index,
                        &[],
                    )?;
                    let delete_lsn = wal.last_appended_lsn();
                    let new_rid = tbl.heap.update(rid, wal_encode_scratch)?;
                    if new_rid != rid {
                        if batch_non_unique {
                            tbl.repoint_unique_and_record_non_unique_from_raw(
                                rid,
                                new_rid,
                                wal_encode_scratch,
                                &mut reloc_old,
                                &mut reloc_new,
                            );
                        } else {
                            tbl.repoint_indexes_from_raw(rid, new_rid, wal_encode_scratch);
                        }
                    }
                    wal.append_row_record(
                        tx_id,
                        WalRecordType::Insert,
                        table,
                        new_rid.page_id,
                        new_rid.slot_index,
                        wal_encode_scratch,
                    )?;
                    let insert_lsn = wal.last_appended_lsn();
                    if delete_lsn > 0 {
                        tbl.heap.set_page_lsn(rid.page_id, delete_lsn)?;
                    }
                    if insert_lsn > 0 {
                        tbl.heap.set_page_lsn(new_rid.page_id, insert_lsn)?;
                    }
                } else {
                    wal.append_row_record(
                        tx_id,
                        WalRecordType::Update,
                        table,
                        rid.page_id,
                        rid.slot_index,
                        wal_encode_scratch,
                    )?;
                    let lsn = wal.last_appended_lsn();
                    let new_rid = tbl.heap.update(rid, wal_encode_scratch)?;
                    if new_rid != rid {
                        if batch_non_unique {
                            tbl.repoint_unique_and_record_non_unique_from_raw(
                                rid,
                                new_rid,
                                wal_encode_scratch,
                                &mut reloc_old,
                                &mut reloc_new,
                            );
                        } else {
                            tbl.repoint_indexes_from_raw(rid, new_rid, wal_encode_scratch);
                        }
                    }
                    if lsn > 0 {
                        tbl.heap.set_page_lsn(new_rid.page_id, lsn)?;
                    }
                }
                updated += 1;
            }
            Ok(())
        })();
        if batch_non_unique {
            tbl.apply_non_unique_relocations(reloc_old, reloc_new);
        }
        loop_res?;
        if !wal_off && autocommit && updated > 0 {
            pending_autocommit_tx_ids.push(tx_id);
        }
        Ok((updated, unhandled))
    }

    pub fn scan(
        &self,
        table: &str,
    ) -> io::Result<impl Iterator<Item = io::Result<(RowId, Row)>> + '_> {
        Ok(self.by_name(table)?.scan())
    }

    /// Zero-copy scan: passes raw row bytes to the callback without any
    /// per-row allocation. Used by the executor's fast paths.
    pub fn for_each_row_raw<F>(&self, table: &str, f: F) -> io::Result<()>
    where
        F: FnMut(RowId, &[u8]),
    {
        self.by_name(table)?.for_each_row_raw(f)
    }

    /// Zero-copy scan with early termination. The callback returns
    /// `ControlFlow::Break(())` to stop. Used by `Limit` fast paths so a
    /// `limit 100` query doesn't pay decode/predicate cost for every row
    /// in the table after the limit is reached.
    pub fn try_for_each_row_raw<F>(&self, table: &str, f: F) -> io::Result<()>
    where
        F: FnMut(RowId, &[u8]) -> std::ops::ControlFlow<()>,
    {
        self.by_name(table)?.try_for_each_row_raw(f)
    }

    /// Raw on-disk scan. v2 bytes stay v2 and the caller handles stubs.
    /// Delegates to [`Table::try_for_each_on_disk_row`]. No rehydrate, no skip.
    pub fn try_for_each_on_disk_row<F>(&self, table: &str, f: F) -> io::Result<()>
    where
        F: FnMut(RowId, OnDiskSlot<'_>) -> std::ops::ControlFlow<()>,
    {
        self.by_name(table)?.try_for_each_on_disk_row(f)
    }

    pub fn create_index(&mut self, table: &str, column: &str) -> io::Result<()> {
        self.create_index_unique(table, column, false)
    }

    /// Create an index with an explicit uniqueness flag. `unique = true`
    /// for primary-key-like columns where duplicate values should
    /// overwrite. `unique = false` for secondary indexes that allow
    /// duplicate column values (the default via `create_index`).
    pub fn create_index_unique(
        &mut self,
        table: &str,
        column: &str,
        unique: bool,
    ) -> io::Result<()> {
        self.ensure_no_active_transaction_for_ddl("create index")?;
        {
            let tbl = self.by_name(table)?;
            // An existing index is a no-op below, so only a new one can
            // claim a file.
            if tbl.schema.column_index(column).is_some() && !tbl.has_index(column) {
                self.refuse_column_index_file_conflict(table, column)?;
            }
        }
        self.invalidate_structure();
        // The index is built from the heap as it stands, which can hold other
        // connections' committed rows whose WAL fsync group commit has not
        // run yet. The index file and the catalog are fsynced below, so make
        // those records durable first, or a power loss can keep index keys
        // for rows the heap no longer has.
        self.sync_before_data_flush()?;
        let data_dir = self.data_dir.clone();
        self.by_name_mut(table)?
            .create_index_with_unique(column, &data_dir, unique)?;
        // Mission 3: persist the updated catalog so the indexed column
        // list survives a restart. `Table::create_index` already saved
        // the btree file itself.
        self.persist()
    }

    /// Drop the stored-column index on `table.column`, unique or not.
    ///
    /// The catalog file is the only record of which column indexes exist, so
    /// its atomic rewrite is the commit point, exactly as it is for
    /// [`Self::create_index_unique`]. No WAL record is needed: replay never
    /// builds a column index, it only maintains the ones the catalog lists.
    /// A crash before the rename reopens with the index intact; a crash after
    /// it reopens without the index, at worst leaving an orphan `.idx` file
    /// that nothing reads, no backup copies (snapshots are built from catalog
    /// metadata), and a later `create_index` on the same column overwrites.
    ///
    /// A unique index is also the column's uniqueness constraint, so dropping
    /// it lets later writes store duplicates. One unique index is refused
    /// instead: the one on a link's target key. Link cardinality is derived
    /// from it on every statement ([`Self::derive_link_kind`]), so dropping it
    /// would silently turn a to-one traversal into a to-many one and change
    /// the shape of results that read through the link.
    pub fn drop_index(&mut self, table: &str, column: &str) -> io::Result<()> {
        self.ensure_no_active_transaction_for_ddl("drop index")?;
        validate_table_name(table)?;
        let unique = self
            .by_name(table)?
            .is_index_unique(column)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("index on '{table}.{column}' does not exist"),
                )
            })?;
        if unique {
            if let Some(link) = self
                .links
                .iter()
                .find(|l| l.target_type == table && l.target_key == column)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "cannot drop index on '{table}.{column}': link '{}' on '{}' targets \
                         this unique key and reads it as a to-one relationship. Remove the \
                         link first with `drop link {}.{}`",
                        link.name, link.owner_type, link.owner_type, link.name
                    ),
                ));
            }
        }
        self.invalidate_structure();
        let (position, removed) = self
            .by_name_mut(table)?
            .take_index_for_column(column)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("index on '{table}.{column}' does not exist"),
                )
            })?;
        match self.persist_at_activation_boundary() {
            Ok(()) => {}
            Err(CatalogPersistError::BeforeActivation(error)) => {
                self.by_name_mut(table)?
                    .restore_index_for_column(position, removed);
                return Err(error);
            }
            Err(CatalogPersistError::AfterActivation(error)) => {
                warn!(
                    path = %self.data_dir.display(),
                    error = %error,
                    "column index drop committed but catalog directory sync failed"
                );
            }
        }
        let index_path = self.data_dir.join(format!("{table}_{column}.idx"));
        if let Err(error) = fs::remove_file(&index_path) {
            if error.kind() != io::ErrorKind::NotFound {
                warn!(path = %index_path.display(), error = %error, "failed to remove dropped column index file");
            }
        } else if let Err(error) = sync_directory(&self.data_dir) {
            warn!(path = %self.data_dir.display(), error = %error, "failed to sync column index deletion");
        }
        Ok(())
    }

    pub fn active_catalog_version(&self) -> u16 {
        self.active_catalog_version
    }

    pub fn next_index_id(&self) -> u64 {
        self.next_index_id
    }

    /// Return both legacy column-index and v6 expression-index identities.
    pub fn index_metadata(&self, table: &str) -> Option<Vec<IndexMetadata>> {
        let table_ref = self.get_table(table)?;
        let mut metadata = table_ref
            .indexed_column_metas()
            .into_iter()
            .map(|index| IndexMetadata {
                unique: index.unique,
                source: IndexKeySource::Column { column: index.name },
            })
            .collect::<Vec<_>>();
        metadata.extend(table_ref.expression_index_metas().into_iter().map(|index| {
            IndexMetadata {
                unique: index.unique,
                source: IndexKeySource::Expression {
                    index_id: index.index_id,
                    canonical_version: index.canonical_version,
                    canonical_text: index.canonical_text,
                    json_path: index.json_path,
                },
            }
        }));
        Some(metadata)
    }

    pub fn expression_index_metadata(&self, table: &str) -> Option<Vec<ExpressionIndexMeta>> {
        Some(self.get_table(table)?.expression_index_metas())
    }

    pub fn expression_index_btree(&self, table: &str, index_id: u64) -> Option<&BTree> {
        self.get_table(table)?.expression_index_btree(index_id)
    }

    /// Per-index statistics for a column index. O(1) read of the loaded tree's
    /// in-memory counters; `None` when the table or column index is absent. Used
    /// by the conjunction index chooser during plan lowering.
    pub fn index_stats(&self, table: &str, column: &str) -> Option<IndexStats> {
        Some(self.get_table(table)?.index(column)?.stats())
    }

    /// Per-index statistics for an expression index by id. O(1).
    pub fn expression_index_stats(&self, table: &str, index_id: u64) -> Option<IndexStats> {
        Some(
            self.get_table(table)?
                .expression_index_btree(index_id)?
                .stats(),
        )
    }

    /// Capped count of column-index entries equal to `key`, or `None` when
    /// `column` has no index. `O(min(count, cap))` allocation-free leaf walk used
    /// by the planner's skew guard to detect a hot literal without materialising
    /// its (possibly huge) RowId list. Routes to the raw-key counter for a unique
    /// index and the composite-prefix counter for a non-unique one.
    pub fn index_key_count_capped(
        &self,
        table: &str,
        column: &str,
        key: &Value,
        cap: usize,
    ) -> Option<usize> {
        let table = self.get_table(table)?;
        let entry = table.indexed_column(column)?;
        Some(if entry.unique {
            entry.btree.count_key_capped(key, cap)
        } else {
            entry
                .btree
                .count_prefix_capped(&entry.composite_value(table.schema(), key), cap)
        })
    }

    /// Capped count of expression-index entries equal to `key` (a raw-key tree
    /// whose duplicate keys repeat physically). `O(min(count, cap))`.
    pub fn expression_index_key_count_capped(
        &self,
        table: &str,
        index_id: u64,
        key: &Value,
        cap: usize,
    ) -> Option<usize> {
        Some(
            self.get_table(table)?
                .expression_index_btree(index_id)?
                .count_key_capped(key, cap),
        )
    }

    /// Bounded cardinality estimate for a column-index equality lookup.
    /// Walks at most a small constant number of leaves and falls back to
    /// O(log N) B-tree positional rank for hot keys.
    pub fn index_key_estimate_bounded(
        &self,
        table: &str,
        column: &str,
        key: &Value,
        walk_cap: usize,
    ) -> Option<BoundedRangeEstimate> {
        let table = self.get_table(table)?;
        let entry = table.indexed_column(column)?;
        Some(if entry.unique {
            entry.btree.estimate_raw_key(key, walk_cap)
        } else {
            entry
                .btree
                .estimate_prefix(&entry.composite_value(table.schema(), key), walk_cap)
        })
    }

    /// Bounded cardinality estimate for an expression-index equality lookup.
    pub fn expression_index_key_estimate_bounded(
        &self,
        table: &str,
        index_id: u64,
        key: &Value,
        walk_cap: usize,
    ) -> Option<BoundedRangeEstimate> {
        Some(
            self.get_table(table)?
                .expression_index_btree(index_id)?
                .estimate_raw_key(key, walk_cap),
        )
    }

    /// Bounded cardinality estimate for a column-index range scan where each
    /// bound carries `(value, inclusive)`.
    pub fn index_range_estimate_bounded(
        &self,
        table: &str,
        column: &str,
        start: Option<(&Value, bool)>,
        end: Option<(&Value, bool)>,
        walk_cap: usize,
    ) -> Option<BoundedRangeEstimate> {
        let table = self.get_table(table)?;
        let entry = table.indexed_column(column)?;
        let tree = &entry.btree;
        if entry.unique {
            let lo = match start {
                Some((v, true)) => std::ops::Bound::Included(v),
                Some((v, false)) => std::ops::Bound::Excluded(v),
                None => std::ops::Bound::Unbounded,
            };
            let hi = match end {
                Some((v, true)) => std::ops::Bound::Included(v),
                Some((v, false)) => std::ops::Bound::Excluded(v),
                None => std::ops::Bound::Unbounded,
            };
            Some(tree.estimate_raw_range(lo, hi, walk_cap))
        } else {
            let lower = start.map(|(v, inc)| (entry.composite_value(table.schema(), v), inc));
            let upper = end.map(|(v, inc)| (entry.composite_value(table.schema(), v), inc));
            Some(tree.estimate_composite_range(
                lower.as_ref().map(|(v, inc)| (v.as_ref(), *inc)),
                upper.as_ref().map(|(v, inc)| (v.as_ref(), *inc)),
                walk_cap,
            ))
        }
    }

    /// Bounded cardinality estimate for an expression-index range scan where
    /// each bound carries `(value, inclusive)`.
    pub fn expression_index_range_estimate_bounded(
        &self,
        table: &str,
        index_id: u64,
        start: Option<(&Value, bool)>,
        end: Option<(&Value, bool)>,
        walk_cap: usize,
    ) -> Option<BoundedRangeEstimate> {
        let tree = self.get_table(table)?.expression_index_btree(index_id)?;
        let lo = match start {
            Some((v, true)) => std::ops::Bound::Included(v),
            Some((v, false)) => std::ops::Bound::Excluded(v),
            None => std::ops::Bound::Unbounded,
        };
        let hi = match end {
            Some((v, true)) => std::ops::Bound::Included(v),
            Some((v, false)) => std::ops::Bound::Excluded(v),
            None => std::ops::Bound::Unbounded,
        };
        Some(tree.estimate_raw_range(lo, hi, walk_cap))
    }

    pub fn expression_index_btree_mut(&mut self, table: &str, index_id: u64) -> Option<&mut BTree> {
        self.get_table_mut(table)?
            .expression_index_btree_mut(index_id)
    }

    pub fn expression_index_lookup_all(
        &self,
        table: &str,
        index_id: u64,
        key: &Value,
    ) -> io::Result<Vec<RowId>> {
        let tree = self
            .by_name(table)?
            .expression_index_btree(index_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "expression index not found"))?;
        Ok(tree.lookup_all(key))
    }

    pub fn expression_index_range_rids(
        &self,
        table: &str,
        index_id: u64,
        start: Option<&Value>,
        end: Option<&Value>,
    ) -> io::Result<Vec<RowId>> {
        let tree = self
            .by_name(table)?
            .expression_index_btree(index_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "expression index not found"))?;
        Ok(tree.raw_range_rids(start, end))
    }

    pub fn expression_index_ordered_rids(
        &self,
        table: &str,
        index_id: u64,
    ) -> io::Result<Vec<RowId>> {
        let tree = self
            .by_name(table)?
            .expression_index_btree(index_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "expression index not found"))?;
        Ok(tree.ordered_rids_nulls_last())
    }

    pub fn expression_index_ordered_rids_bounded(
        &self,
        table: &str,
        index_id: u64,
        direction: IndexOrderDirection,
        offset: usize,
        limit: usize,
    ) -> io::Result<Vec<RowId>> {
        let tree = self
            .by_name(table)?
            .expression_index_btree(index_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "expression index not found"))?;
        Ok(tree.bounded_ordered_rids_nulls_last(
            direction == IndexOrderDirection::Desc,
            offset,
            limit,
        ))
    }

    pub fn drop_expression_index(&mut self, table: &str, index_id: u64) -> io::Result<()> {
        self.ensure_no_active_transaction_for_ddl("drop index")?;
        self.invalidate_structure();
        validate_table_name(table)?;
        let removed = self
            .by_name_mut(table)?
            .take_expression_index(index_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "expression index not found"))?;
        match self.persist_at_activation_boundary() {
            Ok(()) => {}
            Err(CatalogPersistError::BeforeActivation(error)) => {
                self.by_name_mut(table)?.restore_expression_index(removed);
                return Err(error);
            }
            Err(CatalogPersistError::AfterActivation(error)) => {
                warn!(
                    path = %self.data_dir.display(),
                    error = %error,
                    "expression index drop committed but catalog directory sync failed"
                );
            }
        }
        let index_path = self
            .data_dir
            .join(expression_index_file_name(table, index_id));
        if let Err(error) = fs::remove_file(&index_path) {
            if error.kind() != io::ErrorKind::NotFound {
                warn!(path = %index_path.display(), error = %error, "failed to remove dropped expression index file");
            }
        } else if let Err(error) = sync_directory(&self.data_dir) {
            warn!(path = %self.data_dir.display(), error = %error, "failed to sync expression index deletion");
        }
        Ok(())
    }

    /// Persist expression-index identity and create its backup-compatible
    /// `.eidx` file. The catalog stays at v5 until every validation and file
    /// creation step succeeds; the v6 catalog rename is the activation point.
    pub fn create_expression_index_metadata(
        &mut self,
        table: &str,
        canonical_version: u16,
        canonical_text: impl Into<String>,
        json_path: StoredJsonPathV1,
        unique: bool,
    ) -> io::Result<u64> {
        self.ensure_no_active_transaction_for_ddl("create index")?;
        self.invalidate_structure();
        validate_table_name(table)?;
        validate_column_name(&json_path.column)?;
        if canonical_version == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expression canonical version must be non-zero",
            ));
        }
        let canonical_text = canonical_text.into();
        if canonical_text.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expression canonical text must not be empty",
            ));
        }
        if canonical_version == 1 && canonical_text != json_path.canonical_text() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expression canonical text does not match its stored JSON path",
            ));
        }
        let table_ref = self.by_name(table)?;
        let root_index = table_ref
            .schema
            .column_index(&json_path.column)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "JSON root column not found"))?;
        if table_ref.schema.columns[root_index].type_id != TypeId::Json {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expression index root column must have type json",
            ));
        }
        if table_ref.expression_index_metas().iter().any(|index| {
            index.canonical_version == canonical_version && index.canonical_text == canonical_text
        }) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "expression index already exists",
            ));
        }

        let index_id = self.next_index_id;
        let next_index_id = index_id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("expression index id space exhausted"))?;
        let index_path = self
            .data_dir
            .join(expression_index_file_name(table, index_id));
        if index_path.exists() {
            // The allocator proves this ID is not referenced by the active
            // catalog. A file here can therefore only be an orphan from a
            // crash after the index-file fsync but before catalog activation.
            fs::remove_file(&index_path)?;
            sync_directory(&self.data_dir)?;
        }
        let meta = ExpressionIndexMeta {
            index_id,
            unique,
            canonical_version,
            canonical_text,
            json_path,
        };
        // Same WAL-before-index ordering as `create_index_unique`.
        self.sync_before_data_flush()?;
        self.by_name_mut(table)?
            .install_expression_index(meta, &index_path)?;
        if let Err(error) = sync_directory(&self.data_dir) {
            self.by_name_mut(table)?
                .remove_expression_index_by_id(index_id);
            let _ = fs::remove_file(&index_path);
            return Err(error);
        }

        let previous_version = self.active_catalog_version;
        let previous_next_id = self.next_index_id;
        // Activate exactly the format version this feature needs (v6). Using a
        // `max` (never a bare assign) keeps a database that already declared a
        // link at v7 from being silently downgraded when it later adds an
        // expression index.
        self.active_catalog_version = self
            .active_catalog_version
            .max(EXPRESSION_INDEX_CATALOG_VERSION);
        self.next_index_id = next_index_id;
        match self.persist_at_activation_boundary() {
            Ok(()) => {}
            Err(CatalogPersistError::BeforeActivation(error)) => {
                self.by_name_mut(table)?
                    .remove_expression_index_by_id(index_id);
                self.active_catalog_version = previous_version;
                self.next_index_id = previous_next_id;
                let _ = fs::remove_file(&index_path);
                let _ = sync_directory(&self.data_dir);
                return Err(error);
            }
            Err(CatalogPersistError::AfterActivation(error)) => {
                warn!(
                    path = %self.data_dir.display(),
                    error = %error,
                    "expression index creation committed but catalog directory sync failed"
                );
            }
        }
        Ok(index_id)
    }

    /// Declare a relationship link on `def.owner_type`. This is the first
    /// operation that activates catalog format v7; a database that never calls
    /// it stays at its current (v6-or-older) version.
    ///
    /// Validation (all at declare time): both `owner_type` and `target_type`
    /// must be existing tables, `local_key` must be a column on the owner,
    /// `target_key` a column on the target, and `name` must collide with neither
    /// a column on the owner nor an existing link on the same owner.
    ///
    /// Declaration order does not pin the cardinality, because the engine does
    /// not store the cardinality: every reader calls [`Self::link_kind`], which
    /// derives it from the target key's uniqueness at the moment of the read.
    /// `link` then `unique` and `unique` then `link` therefore reach the same
    /// schema with the same behaviour. The advisory [`LinkDef::kind`] byte is
    /// seeded here from the same derivation purely so the v7 on-disk layout
    /// keeps a value in that position; any `kind` supplied by the caller is
    /// ignored, and nothing reads the byte back.
    ///
    /// Activation is lazy and crash-safe, mirroring
    /// [`Self::create_expression_index_metadata`]: on any persist failure before
    /// the catalog rename, the in-memory registry and the format version both
    /// revert and no partial state remains.
    pub fn create_link(&mut self, def: LinkDef) -> io::Result<()> {
        self.ensure_no_active_transaction_for_ddl("create link")?;
        self.invalidate_structure();
        validate_table_name(&def.owner_type)?;
        validate_table_name(&def.target_type)?;
        validate_column_name(&def.name)?;
        validate_column_name(&def.local_key)?;
        validate_column_name(&def.target_key)?;

        // Owner table + local key must exist; the link name must not shadow a
        // column or an existing link on the owner.
        {
            let owner = self.by_name(&def.owner_type)?;
            if owner.schema.column_index(&def.local_key).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "link local key '{}' is not a column on owner type '{}'",
                        def.local_key, def.owner_type
                    ),
                ));
            }
            if owner.schema.column_index(&def.name).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "link name '{}' collides with a column on owner type '{}'",
                        def.name, def.owner_type
                    ),
                ));
            }
        }
        if self
            .links
            .iter()
            .any(|l| l.owner_type == def.owner_type && l.name == def.name)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "link '{}' already exists on owner type '{}'",
                    def.name, def.owner_type
                ),
            ));
        }

        // Target table + target key must exist.
        {
            let target = self.by_name(&def.target_type)?;
            if target.schema.column_index(&def.target_key).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "link target key '{}' is not a column on target type '{}'",
                        def.target_key, def.target_type
                    ),
                ));
            }
        }

        // Seed the advisory byte so the v7 layout keeps a value in that slot.
        // It is written once and never refreshed; readers derive instead, so
        // this value is a record of the past, not a decision about the future.
        let kind = self.derive_link_kind(&def.target_type, &def.target_key);
        let stored = LinkDef { kind, ..def };

        // Lazy activation + proven rollback pattern (see
        // create_expression_index_metadata). Register, bump the version, persist;
        // on a pre-rename failure, undo both.
        self.links.push(stored);
        let previous_version = self.active_catalog_version;
        self.active_catalog_version = self.active_catalog_version.max(CATALOG_VERSION);
        match self.persist_at_activation_boundary() {
            Ok(()) => {}
            Err(CatalogPersistError::BeforeActivation(error)) => {
                self.links.pop();
                self.active_catalog_version = previous_version;
                let _ = sync_directory(&self.data_dir);
                return Err(error);
            }
            Err(CatalogPersistError::AfterActivation(error)) => {
                warn!(
                    path = %self.data_dir.display(),
                    error = %error,
                    "link creation committed but catalog directory sync failed"
                );
            }
        }
        Ok(())
    }

    /// Cardinality of a link between `target_type.target_key` and its owners,
    /// computed from the catalog as it stands right now. A unique index on the
    /// target key means a hop matches at most one row (`ToOne`); anything else
    /// (a plain index, or no index at all) can fan out (`ToMany`).
    ///
    /// This is the only place the fact is computed, and there is no cached copy
    /// of the answer anywhere: [`LinkDef::kind`] is advisory and must not be
    /// consulted. Every cardinality decision in the engine ends up here, so a
    /// schema change is visible to the next statement with no repair pass, no
    /// re-declaration and no reopen.
    pub fn derive_link_kind(&self, target_type: &str, target_key: &str) -> LinkKind {
        if self.is_index_unique(target_type, target_key) == Some(true) {
            LinkKind::ToOne
        } else {
            LinkKind::ToMany
        }
    }

    /// Cardinality of the link registered under `(owner_type, name)`, derived
    /// from the catalog as it stands now. `None` when no such link exists.
    /// This is the accessor every correctness decision should use; reading
    /// [`LinkDef::kind`] instead is the bug this API exists to prevent.
    pub fn link_kind(&self, owner_type: &str, name: &str) -> Option<LinkKind> {
        let link = self.link(owner_type, name)?;
        Some(self.derive_link_kind(&link.target_type, &link.target_key))
    }

    /// Resolve a link by its `(owner_type, name)` registry key. The returned
    /// reference borrows the catalog immutably.
    pub fn link(&self, owner_type: &str, name: &str) -> Option<&LinkDef> {
        self.links
            .iter()
            .find(|l| l.owner_type == owner_type && l.name == name)
    }

    /// Iterate every declared link in declaration order.
    pub fn links(&self) -> impl Iterator<Item = &LinkDef> + '_ {
        self.links.iter()
    }

    /// Remove a link by its `(owner_type, name)` registry key. Metadata-only:
    /// it deletes no data and touches no secondary structures. Errors with
    /// `NotFound` if no such link exists. Does not downgrade the format version
    /// (consistent with every other drop path — the version floor only rises).
    pub fn drop_link(&mut self, owner_type: &str, name: &str) -> io::Result<()> {
        self.ensure_no_active_transaction_for_ddl("drop link")?;
        self.invalidate_structure();
        let idx = self
            .links
            .iter()
            .position(|l| l.owner_type == owner_type && l.name == name)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("link '{name}' not found on owner type '{owner_type}'"),
                )
            })?;
        let removed = self.links.remove(idx);
        if let Err(error) = self.persist() {
            // Restore the in-memory registry so it matches what is still on disk.
            self.links.insert(idx, removed);
            return Err(error);
        }
        Ok(())
    }

    /// First link that references `table` as either owner or target, if any.
    /// Used to guard `DROP TABLE` (a referenced table cannot be dropped while a
    /// link names it, the same discipline indexes use).
    fn link_referencing_table(&self, table: &str) -> Option<&LinkDef> {
        self.links
            .iter()
            .find(|l| l.owner_type == table || l.target_type == table)
    }

    /// First link that references `table.column` (owner local key or target
    /// key), if any. Used to guard `ALTER TABLE DROP COLUMN`.
    fn link_referencing_column(&self, table: &str, column: &str) -> Option<&LinkDef> {
        self.links.iter().find(|l| {
            (l.owner_type == table && l.local_key == column)
                || (l.target_type == table && l.target_key == column)
        })
    }

    /// Whether `table.column` has a UNIQUE index. Returns `Some(true)` for
    /// a unique index, `Some(false)` for a non-unique index, and `None`
    /// when the column is not indexed or the table is unknown.
    pub fn is_index_unique(&self, table: &str, column: &str) -> Option<bool> {
        self.get_table(table)?.is_index_unique(column)
    }

    /// Whether `table.column` has any index (unique or non-unique).
    pub fn has_index(&self, table: &str, column: &str) -> bool {
        self.get_table(table)
            .map(|t| t.has_index(column))
            .unwrap_or(false)
    }

    /// The existing table whose heap file a new table `table` would share
    /// on a case-insensitive file system: one whose name differs from
    /// `table` only in letter case. `None` when there is none, or when the
    /// only match is `table` itself (that is "already exists").
    pub fn table_file_conflict(&self, table: &str) -> Option<&str> {
        self.tables
            .iter()
            .map(|other| other.schema.table_name.as_str())
            .find(|other| *other != table && same_file_name(other, table))
    }

    /// The column index whose file an index on `table.column` would share,
    /// as `(table, column)`, or `None` when the file name is free. Column
    /// indexes live in `{table}_{column}.idx`, so `a`.`b_c` and `a_b`.`c`
    /// both map to `a_b_c.idx` (ENG-9349), and `T_a.idx` and `T_A.idx` are
    /// one file on a case-insensitive file system (ENG-9351), even for two
    /// columns of one table. Two indexes in one file overwrite each other's
    /// tree and a drop of either table deletes both. Callers that create
    /// several objects in one statement (a `type` with `unique` fields)
    /// check every index first, so the statement is refused before anything
    /// is created.
    pub fn column_index_file_conflict(
        &self,
        table: &str,
        column: &str,
    ) -> Option<(String, String)> {
        let file = column_index_file_name(table, column);
        self.tables.iter().find_map(|other| {
            let other_table = other.schema.table_name.as_str();
            other
                .indexed_column_names()
                .into_iter()
                .find(|other_col| {
                    // The index itself, which `create_index_unique` treats as
                    // a no-op, is not a conflict.
                    !(other_table == table && other_col == column)
                        && same_file_name(&column_index_file_name(other_table, other_col), &file)
                })
                .map(|other_col| (other_table.to_string(), other_col))
        })
    }

    /// The refusal for a new table `table` declared with column indexes on
    /// `columns`, or `None` when every index gets a file of its own: no
    /// existing index uses its file, and neither does an earlier one in
    /// `columns`. [`Self::create_table_with_indexes`] refuses with this
    /// message before it logs anything; the PowQL executor asks first so a
    /// `type` declaration is refused in its own error class.
    pub fn declared_index_file_conflict(&self, table: &str, columns: &[&str]) -> Option<String> {
        for (at, column) in columns.iter().enumerate() {
            if let Some((other_table, other_col)) = self.column_index_file_conflict(table, column) {
                return Some(column_index_file_conflict_message(
                    table,
                    column,
                    &other_table,
                    &other_col,
                ));
            }
            let file = column_index_file_name(table, column);
            if let Some(other) = columns[..at]
                .iter()
                .find(|other| same_file_name(&column_index_file_name(table, other), &file))
            {
                return Some(column_index_file_conflict_message(
                    table, column, table, other,
                ));
            }
        }
        None
    }

    /// Refuse an index on `table.column` whose file another table's index
    /// already uses. See [`Self::column_index_file_conflict`].
    fn refuse_column_index_file_conflict(&self, table: &str, column: &str) -> io::Result<()> {
        match self.column_index_file_conflict(table, column) {
            None => Ok(()),
            Some((other_table, other_col)) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                column_index_file_conflict_message(table, column, &other_table, &other_col),
            )),
        }
    }

    /// Log an error for every pair of tables, and every pair of column
    /// indexes, that share one file, exactly or in another letter case.
    /// Directories created before creation refused such a pair (ENG-9349,
    /// ENG-9351) can hold one; the open goes ahead, because refusing would
    /// strand data that is still readable, but the operator is told which
    /// two are involved so one can be dropped and re-created under a name
    /// that does not collide.
    fn report_file_name_conflicts(&self) {
        let mut heaps: FxHashMap<String, &str> = FxHashMap::default();
        for tbl in &self.tables {
            let name = tbl.schema.table_name.as_str();
            match heaps.get(&name.to_ascii_lowercase()) {
                Some(first) => {
                    tracing::error!(
                        first = %first,
                        second = %name,
                        "two tables share one heap file on a case-insensitive file system: \
                         {first}.heap and {name}.heap differ only in letter case, so on macOS \
                         and Windows both tables read and write one file. Export one table's \
                         rows, drop it, and re-create it under a name that differs by more \
                         than letter case"
                    );
                }
                None => {
                    heaps.insert(name.to_ascii_lowercase(), name);
                }
            }
        }
        let mut owners: FxHashMap<String, (String, String)> = FxHashMap::default();
        for tbl in &self.tables {
            for col in tbl.indexed_column_names() {
                let file = column_index_file_name(&tbl.schema.table_name, &col);
                match owners.get(&file.to_ascii_lowercase()) {
                    Some((first_table, first_col)) => {
                        tracing::error!(
                            file = %file,
                            first = %format!("{first_table}.{first_col}"),
                            second = %format!("{}.{col}", tbl.schema.table_name),
                            "two column indexes share one index file: the index on \
                             {first_table}.{first_col} and the index on {}.{col} both use \
                             {file} (names that differ only in letter case are one file on \
                             macOS and Windows), so each overwrites the other's tree, lookups on either \
                             can answer from the other table, and dropping either table \
                             deletes both. Drop both indexes, then re-create the one you \
                             need; creating the other is refused while the names collide",
                            tbl.schema.table_name
                        );
                    }
                    None => {
                        owners.insert(
                            file.to_ascii_lowercase(),
                            (tbl.schema.table_name.clone(), col),
                        );
                    }
                }
            }
        }
    }

    pub fn index_lookup(&self, table: &str, column: &str, key: &Value) -> io::Result<Option<Row>> {
        Ok(self
            .by_name(table)?
            .index_lookup(column, key)?
            .map(|(_, row)| row))
    }

    pub fn list_tables(&self) -> Vec<&str> {
        // Phase 18: iterate the Vec directly — schema.table_name is
        // the source of truth, and Vec order is insertion order (more
        // deterministic than the old FxHashMap keys).
        self.tables
            .iter()
            .map(|t| t.schema.table_name.as_str())
            .collect()
    }

    pub fn schema(&self, table: &str) -> Option<&Schema> {
        let slot = *self.name_to_slot.get(table)?;
        Some(&self.tables[slot].schema)
    }

    /// Drop a table: remove from the catalog and delete its data files.
    /// Returns `Err` if the table doesn't exist.
    pub fn drop_table(&mut self, name: &str) -> io::Result<()> {
        self.ensure_no_active_transaction_for_ddl("drop table")?;
        self.invalidate_structure();
        validate_table_name(name)?;
        let slot = *self
            .name_to_slot
            .get(name)
            .ok_or_else(|| table_not_found(name))?;
        // A live relationship link that names this table (as owner or target)
        // pins it in place, the same integrity discipline indexes use. The
        // link has to go first, and PowQL has no statement that removes one,
        // so the message names the surface that does rather than inventing a
        // `drop link` statement the parser would reject.
        if let Some(link) = self.link_referencing_table(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "cannot drop table '{name}': link '{}' on '{}' references it. \
                     Remove the link first with the embedded API \
                     `Catalog::drop_link(\"{}\", \"{}\")`; PowQL has no statement \
                     that removes a link",
                    link.name, link.owner_type, link.owner_type, link.name
                ),
            ));
        }
        const VERB: &str = "drop table";
        let logged = !self.wal.is_off();
        if logged {
            let payload = encode_ddl_drop_table(name);
            self.log_ddl(WalRecordType::DdlDropTable, &payload, VERB, name)?;
        }
        // Remove the data file.
        let table = &self.tables[slot];
        let heap_path = self
            .data_dir
            .join(format!("{}.heap", table.schema.table_name));
        // Mission 3: remove only the .idx files that actually exist
        // (i.e. the columns the table currently has indexed). The pre-
        // Mission-3 code iterated every schema column blindly — harmless
        // but noisy. Now that we persist a real list of indexed columns,
        // we can be precise.
        let mut doomed_paths: Vec<PathBuf> = table
            .indexed_column_names()
            .into_iter()
            .map(|col_name| self.data_dir.join(format!("{name}_{col_name}.idx")))
            .collect();
        doomed_paths.extend(table.expression_index_ids().into_iter().map(|index_id| {
            self.data_dir
                .join(expression_index_file_name(name, index_id))
        }));
        // Swap-remove from the Vec and fix up name_to_slot.
        self.name_to_slot.remove(name);
        let last = self.tables.len() - 1;
        if slot != last {
            let moved_name = self.tables[last].schema.table_name.clone();
            self.tables.swap(slot, last);
            self.name_to_slot.insert(moved_name, slot);
        }
        self.tables.pop();
        // The catalog goes first, and nothing is unlinked until it lands.
        // `Catalog::open` opens every heap the on-disk catalog names *before*
        // it replays the WAL, so a crash between an early unlink and this
        // persist would leave a catalog pointing at a heap that no longer
        // exists, an open that fails outright, with the `DdlDropTable` record
        // that would have finished the drop never even read. Unlinking after
        // the catalog is durable inverts the failure into a harmless orphan
        // file, which the next `drop_table` of the same name overwrites.
        if let Err(error) = self.persist() {
            return Err(self.fail_ddl(logged, VERB, name, error));
        }
        if heap_path.exists() {
            fs::remove_file(&heap_path)?;
        }
        for idx_path in doomed_paths {
            if idx_path.exists() {
                let _ = fs::remove_file(idx_path);
            }
        }
        Ok(())
    }

    /// Add a column to an existing table's schema and backfill all
    /// existing rows to match the new shape.
    ///
    /// Older versions of this method only mutated the in-memory schema
    /// and relied on a (false) claim that "the heap format already
    /// handles short rows gracefully". It doesn't: `decode_row` reads
    /// exactly `n_var + 1` variable-column offsets from the row bytes
    /// using the CURRENT schema. Any row encoded with the old schema's
    /// (smaller) offset table would walk off the end of its buffer and
    /// panic with "range end index X out of range for slice of length Y"
    /// — which is exactly what a bare `Type` scan triggered right after
    /// an ALTER ADD COLUMN.
    ///
    /// The fix: rewrite every existing row through
    /// `Table::rewrite_rows_for_schema_change` so the on-disk
    /// encoding matches the new schema layout. Existing rows get
    /// `Value::Empty` for the new column.
    ///
    /// If the new column is `required` we refuse to add it to a
    /// non-empty table — there is no default value to backfill with,
    /// and silently storing `Empty` in a required slot would just
    /// shift the invariant violation to the next query.
    pub fn alter_table_add_column(&mut self, table: &str, col: ColumnDef) -> io::Result<()> {
        self.ensure_no_active_transaction_for_ddl("alter table add column")?;
        self.invalidate_structure();
        let data_dir = self.data_dir.clone();
        // Every refusal comes before the DdlAddColumn record is logged. A
        // logged record is applied by the next replay (a crash, or the reopen
        // a statement rollback does) whether or not this call went on to
        // succeed, so refusing after the append left a "refused" column that
        // the next rollback added anyway, rewriting the heap under rows
        // written in the old layout (ENG-9348).
        validate_column_name(&col.name)?;
        // Peek at the heap to learn whether there are any existing rows at
        // all. An empty table is always safe to alter: no rewrite needed,
        // required columns are fine, etc.
        let has_rows = {
            let tbl = self.by_name(table)?;
            if tbl.schema.columns.iter().any(|c| c.name == col.name) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("column '{}' already exists in table '{table}'", col.name),
                ));
            }
            let mut widened = tbl.schema.clone();
            widened.columns.push(col.clone());
            refuse_schema_with_no_room_for_a_row(&widened)?;
            tbl.heap.has_rows()?
        };
        if has_rows && col.required {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "cannot add required column '{}' to non-empty table '{table}': \
                     no default value to backfill existing rows with",
                    col.name
                ),
            ));
        }

        const VERB: &str = "alter table add column";
        let logged = !self.wal.is_off();
        let barrier_lsn = if logged {
            let payload = encode_ddl_alter_add_column(table, &col);
            self.log_ddl(WalRecordType::DdlAddColumn, &payload, VERB, table)?
        } else {
            0
        };
        let tbl = self.by_name_mut(table)?;

        let old_schema = tbl.schema.clone();

        // Commit the new column into the schema and refresh the
        // cached layout so the rewrite below encodes with the new
        // shape.
        tbl.schema.columns.push(col);
        tbl.refresh_layout();

        // From here on a failure leaves the logged statement half applied.
        let applied = if has_rows {
            // Build the "fill" template: all Empty, matching the new
            // schema width. `rewrite_rows_for_schema_change` will
            // overwrite old-column slots from each live row and leave
            // the new slot as Empty. It builds the new heap in its own
            // file, stamped with the barrier LSN, and renames it over the
            // table's heap only once it is complete and synced (ENG-9350).
            let fill: Vec<Value> = vec![Value::Empty; tbl.schema.columns.len()];
            tbl.rewrite_rows_for_schema_change(&old_schema, &fill, &data_dir, barrier_lsn)
        } else if barrier_lsn > 0 {
            // No row changes layout, so the heap keeps its file. P0 fix
            // (v0.4.3): stamp every heap page with the DDL record's LSN so
            // any pre-DDL Insert/Update/Delete WAL record gets skipped on
            // replay. Without this barrier, a restart after `alter add
            // column` would replay pre-alter inserts (encoded in the OLD
            // layout) onto a heap that's already in the NEW layout,
            // producing a mixed-version heap that panics on the next
            // projection. Regression: see
            // `restart_after_alter_add_column_then_index`.
            tbl.heap
                .stamp_all_pages_min_lsn(barrier_lsn)
                .and_then(|()| tbl.heap.flush())
        } else {
            Ok(())
        };

        if let Err(error) = applied.and_then(|()| self.persist()) {
            return Err(self.fail_ddl(logged, VERB, table, error));
        }
        Ok(())
    }

    /// Remove a column from an existing table's schema and rewrite
    /// every live row to match the new shape.
    ///
    /// Older versions of this method only mutated the in-memory schema
    /// and claimed that "reads simply won't decode the dropped column".
    /// That was wrong in several ways:
    ///
    ///   1. The null bitmap is indexed by column position. Dropping a
    ///      column shifts every later column's bit left, but old rows
    ///      still have bits in the original positions — so `is_null`
    ///      checks silently lie for every column after the dropped one.
    ///   2. The bitmap's byte width (`ceil(n_cols/8)`) can shrink when
    ///      `n_cols` crosses an 8-boundary, shifting every subsequent
    ///      byte of the row against the decoder's cursor.
    ///   3. Fixed-region size and the variable-offset-table width both
    ///      depend on the column set, so dropping any fixed or variable
    ///      column slides every following byte.
    ///
    /// The fix mirrors `alter_table_add_column`: snapshot the old
    /// schema, mutate to the new schema, then rewrite every row
    /// through `Table::rewrite_rows_for_schema_change`. The rewrite runs
    /// even on an empty table, because it is also what moves every
    /// surviving index onto its column's new position.
    pub fn alter_table_drop_column(&mut self, table: &str, col_name: &str) -> io::Result<()> {
        self.ensure_no_active_transaction_for_ddl("alter table drop column")?;
        self.invalidate_structure();
        let data_dir = self.data_dir.clone();
        {
            let tbl = self.by_name_mut(table)?;
            tbl.schema
                .columns
                .iter()
                .position(|c| c.name == col_name)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("column '{col_name}' not found in table '{table}'"),
                    )
                })?;
        }
        // A live link that names this column (as owner local key or target key)
        // pins it in place. Same remedy wording as `drop_table`: name the API
        // that can actually remove a link instead of a PowQL statement that
        // does not exist.
        if let Some(link) = self.link_referencing_column(table, col_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "cannot drop column '{col_name}' from '{table}': link '{}' on '{}' \
                     references it. Remove the link first with the embedded API \
                     `Catalog::drop_link(\"{}\", \"{}\")`; PowQL has no statement \
                     that removes a link",
                    link.name, link.owner_type, link.owner_type, link.name
                ),
            ));
        }
        // Every refusal is above this line, and nothing in memory changes
        // until the record is logged (ENG-9348).
        const VERB: &str = "alter table drop column";
        let logged = !self.wal.is_off();
        let barrier_lsn = if logged {
            let payload = encode_ddl_alter_drop_column(table, col_name);
            self.log_ddl(WalRecordType::DdlDropColumn, &payload, VERB, table)?
        } else {
            0
        };
        let removed_expression_index_ids = self
            .by_name_mut(table)?
            .remove_expression_indexes_for_root(col_name);
        let had_plain_index = self.by_name_mut(table)?.remove_index_for_column(col_name);
        let tbl = self.by_name_mut(table)?;
        let idx = tbl
            .schema
            .columns
            .iter()
            .position(|c| c.name == col_name)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("column '{col_name}' not found in table '{table}'"),
                )
            })?;

        // Snapshot for decoding old rows.
        let old_schema = tbl.schema.clone();

        // Commit the schema change.
        tbl.schema.columns.remove(idx);
        for (i, col) in tbl.schema.columns.iter_mut().enumerate() {
            col.position = i as u16;
        }
        tbl.refresh_layout();

        // From here on a failure leaves the logged statement half applied.
        // Build a filler matching the new (smaller) shape. The rewrite path
        // overwrites each new-column slot from the matching old-column value
        // by name, so the filler only matters for brand-new columns — drop has
        // none, so `Empty` is a safe placeholder that never gets read.
        //
        // Run the rewrite even when the table has no rows. It is also where
        // every surviving index re-reads its column position by name, and a
        // drop shifts every column after the dropped one. Skipping it on an
        // empty table left those indexes on their old positions, so the next
        // insert indexed past the end of the row and aborted the process. On
        // an empty heap it rewrites nothing and rebuilds empty indexes.
        //
        // The rewrite stamps the new heap with the barrier LSN (the P0 fix in
        // `alter_table_add_column`) and makes it durable before it replaces
        // the old one (ENG-9350).
        let fill: Vec<Value> = vec![Value::Empty; tbl.schema.columns.len()];
        let applied =
            tbl.rewrite_rows_for_schema_change(&old_schema, &fill, &data_dir, barrier_lsn);

        if let Err(error) = applied.and_then(|()| self.persist()) {
            return Err(self.fail_ddl(logged, VERB, table, error));
        }
        for index_id in removed_expression_index_ids {
            let idx_path = self
                .data_dir
                .join(expression_index_file_name(table, index_id));
            let _ = fs::remove_file(idx_path);
        }
        // Same cleanup for a plain column index. Left behind, the file is not
        // just clutter: it is a tree keyed on a column the schema no longer
        // has, sitting under the exact name a future `{table}_{col}.idx` would
        // claim if the column were ever added back.
        if had_plain_index {
            let idx_path = self.data_dir.join(format!("{table}_{col_name}.idx"));
            let _ = fs::remove_file(idx_path);
        }
        Ok(())
    }
}

impl Drop for Catalog {
    fn drop(&mut self) {
        // A read-only snapshot handle never wrote anything and holds read-only
        // file descriptors; checkpointing would try to flush pages and truncate
        // the WAL, mutating a directory that must stay byte-identical.
        if self.read_only {
            return;
        }
        if self.sync_poisoned {
            return;
        }
        if self.active_tx_id.is_some() {
            let was_off = self.wal.is_off();
            if let Err(e) = self.abandon_active_transaction_for_drop() {
                warn!(error = %e, "catalog drop active transaction cleanup failed");
                return;
            }
            if !was_off {
                return;
            }
        }
        // Mission 2: best-effort clean shutdown. `checkpoint` flushes
        // every heap and truncates the WAL, which is what
        // [`Catalog::open`] relies on to know that no replay is needed.
        //
        // We swallow errors here because Rust's `Drop` can't propagate
        // them and panicking during unwind is always a bigger problem
        // than a failed flush. The worst case on a failed drop-time
        // checkpoint is that the next open sees a non-empty WAL and
        // replays it (potentially producing duplicates — see the
        // [`Self::replay_wal`] caveat). That's strictly better than
        // losing committed writes.
        if let Err(e) = self.checkpoint() {
            warn!(error = %e, "catalog drop checkpoint failed");
        }
    }
}

// ─── WAL payload codec ─────────────────────────────────────────────────────
//
// Per-record payload layout (little-endian):
//
//   table_name_len : u32
//   table_name     : utf-8 bytes
//   page_id        : u32   (for insert: 0, ignored on replay)
//   slot_index     : u16   (for insert: 0, ignored on replay)
//   row_len        : u32
//   row_bytes      : raw encoded row (length = row_len)
//
// Lives next to `Catalog` because this is the only code that produces or
// consumes these records — the `Wal` itself is payload-agnostic.

mod ddl_payload;
mod file;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod alter_crash_tests;
#[cfg(test)]
mod refused_alter_replay_tests;
mod wal_payload;

use ddl_payload::*;
use file::*;
use wal_payload::*;

// Crate-visible items defined in the child files keep their
// `crate::catalog::` path through explicit re-exports (a private glob
// does not re-export). The `pub(super)` helpers stay private to this tree.
pub(crate) use ddl_payload::IndexedColMeta;

pub use file::read_active_catalog_version;
