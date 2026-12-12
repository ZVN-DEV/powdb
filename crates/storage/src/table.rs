use crate::btree::BTree;
use crate::catalog::{expression_index_file_name, ExpressionIndexMeta};
use crate::error::StorageError;
use crate::heap::HeapFile;
use crate::page::{OVERFLOW_CHAIN_END, OVERFLOW_PAYLOAD_CAP};
use crate::row::{
    decode_column, decode_row, encode_row_into_with_layout, encode_row_v2_into,
    patch_var_column_in_place, plan_spill, OverflowStub, RowLayout, MAX_VALUE_SIZE,
};
use crate::stored_json_path::StoredJsonPathSegmentV1;
use crate::types::*;
use std::io;
use std::path::Path;

/// The file a schema change builds a table's new heap in, beside
/// `{table}.heap`, before renaming it over that file (see
/// `Table::rewrite_rows_for_schema_change`). A copy still here was left by a
/// crash or a failure before the rename and holds nothing recovery needs.
pub(crate) fn rewrite_heap_file_name(table: &str) -> String {
    format!("{table}.heap.rewrite")
}

/// Where a test can stop a schema-change rewrite. See
/// [`fail_schema_rewrite_at`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum SchemaRewriteStage {
    /// After this many rows were written to the new heap, before it is
    /// padded, stamped and flushed.
    AfterRows(usize),
    /// After the new heap is complete and synced, before the rename.
    BeforeRename,
}

#[cfg(test)]
thread_local! {
    static SCHEMA_REWRITE_FAILPOINT: std::cell::Cell<Option<SchemaRewriteStage>> =
        const { std::cell::Cell::new(None) };
}

/// Make the next schema-change rewrite on this thread fail at `stage`, once.
#[cfg(test)]
pub(crate) fn fail_schema_rewrite_at(stage: Option<SchemaRewriteStage>) {
    SCHEMA_REWRITE_FAILPOINT.with(|failpoint| failpoint.set(stage));
}

#[cfg(test)]
fn schema_rewrite_failpoint(stage: SchemaRewriteStage) -> io::Result<()> {
    SCHEMA_REWRITE_FAILPOINT.with(|failpoint| {
        if failpoint.get() == Some(stage) {
            failpoint.set(None);
            Err(io::Error::other(format!(
                "injected schema rewrite failure at {stage:?}"
            )))
        } else {
            Ok(())
        }
    })
}

#[cfg(not(test))]
#[inline(always)]
fn schema_rewrite_failpoint(_stage: SchemaRewriteStage) -> io::Result<()> {
    Ok(())
}

/// Put the table's name and file into an error raised while opening its heap.
///
/// `HeapFile::open` verifies every page, and a rotted one comes back as
/// `page 7 CRC32 mismatch`: true, and useless to the operator it is addressed
/// to. The documented remedy is to restore from a backup, and that is a
/// per-table decision, so an operator whose database will not start has to be
/// told which of forty tables to restore and which file holds it.
///
/// The typed variant is *rebuilt* rather than wrapped in a fresh `io::Error`.
/// `StorageError::kind_of_io_error` recovers the variant from the error's
/// source and the server classifies the wire error from that, so a wrap that
/// only prefixed the text would quietly downgrade a `PageCorrupt` refusal to an
/// unclassified internal fault. The `io::ErrorKind` is preserved for the same
/// reason: callers above this one branch on it.
fn name_the_table(table: &str, heap_path: &Path, error: io::Error) -> io::Error {
    if error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<StorageError>())
        .is_none()
    {
        return error;
    }
    let io_kind = error.kind();
    let typed = *error
        .into_inner()
        .expect("checked above")
        .downcast::<StorageError>()
        .expect("checked above");
    let where_ = format!("table '{table}' ({})", heap_path.display());
    let described = match typed {
        StorageError::PageCorrupt(msg) => {
            StorageError::PageCorrupt(format!("{where_}: {msg}; restore this table from a backup"))
        }
        StorageError::CorruptData(msg) => {
            StorageError::CorruptData(format!("{where_}: {msg}; restore this table from a backup"))
        }
        StorageError::OverflowCorrupt(msg) => StorageError::OverflowCorrupt(format!(
            "{where_}: {msg}; restore this table from a backup"
        )),
        other => other,
    };
    io::Error::new(io_kind, described)
}

/// Per-indexed-column metadata owning the BTree inline.
///
/// Mission C Phase 15 introduced this struct as a cache of `col_idx`,
/// `col_name`, and `is_int` so the hot `Table::insert` path could skip
/// the schema column-name linear scan. Mission C Phase 17 folds the
/// BTree itself into this struct, retiring the parallel
/// `FxHashMap<String, BTree>` that the hot write paths were otherwise
/// forced to probe every single call. Everything the write paths need
/// is now in a single tight `Vec<IndexedCol>` — no hash, no string
/// compare, no out-of-line allocation.
pub(crate) struct IndexedCol {
    /// Schema column index of the indexed column.
    pub col_idx: usize,
    /// Column name — still needed to resolve name-based lookups from the
    /// executor (`tbl.index("id")`, etc.). Cost is only paid on the
    /// rarer name-keyed read paths.
    pub col_name: String,
    /// `true` when the column type is `TypeId::Int`. Lets `insert` /
    /// `delete` take the `insert_int` / `delete_int` fast paths without
    /// re-matching the schema every call.
    pub is_int: bool,
    /// `true` for primary key / explicitly unique indexes. `false` for
    /// secondary indexes on non-unique columns. Non-unique indexes use
    /// composite keys (column_value + RowId) so duplicate column values
    /// don't overwrite each other.
    pub unique: bool,
    /// The B+ tree. Lives inline alongside the metadata so the hot
    /// insert/delete/update loops can touch a single cache line per
    /// index entry instead of chasing a separate HashMap probe.
    pub btree: BTree,
}

impl IndexedCol {
    /// Composite keys include a type byte. Match the heap decoder even when
    /// the caller supplied epoch micros as an integer (including old defaults).
    /// Keep the common case borrowed, especially for strings and byte slices.
    pub(crate) fn composite_value<'a>(
        &self,
        schema: &Schema,
        value: &'a Value,
    ) -> std::borrow::Cow<'a, Value> {
        if let Value::Int(micros) = value {
            if !self.is_int && schema.columns[self.col_idx].type_id == TypeId::DateTime {
                return std::borrow::Cow::Owned(Value::DateTime(*micros));
            }
        }
        std::borrow::Cow::Borrowed(value)
    }
}

pub(crate) struct ExpressionIndexedPath {
    pub meta: ExpressionIndexMeta,
    pub root_col_idx: usize,
    pub btree: BTree,
}

/// One live heap slot, still in its on-disk encoding, plus a way to read a
/// spilled value without re-borrowing the table.
///
/// Valid only for the duration of one [`Table::try_for_each_on_disk_row`]
/// callback. v2 bytes stay v2.
pub struct OnDiskSlot<'a> {
    bytes: &'a [u8],
    heap: &'a HeapFile,
}

impl<'a> OnDiskSlot<'a> {
    /// Raw slot bytes. A v2 row is not rewritten into v1.
    #[inline]
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Reassemble one overflow chain. Verifies the page CRC, the chain
    /// length, and the value CRC32. A bad chain is [`StorageError`], not an
    /// empty value.
    #[inline]
    pub fn read_overflow(&self, stub: &OverflowStub) -> Result<Vec<u8>, StorageError> {
        self.heap.read_overflow_value(stub)
    }
}

/// A table combines a heap file, schema, and optional indexes.
///
/// Mission C Phase 17: indexes used to live in a `FxHashMap<String,
/// BTree>` alongside a parallel `Vec<IndexedCol>` of metadata. Every row
/// insert paid an FxHash of the index column name to look the btree back
/// out of the map. This phase collapses both data structures into a
/// single `Vec<IndexedCol>` where each entry owns its btree inline —
/// the hot write path walks one small vec and calls straight through to
/// `insert_int`.
///
/// Mission C Phase 2: holds `encode_scratch`, a reusable buffer for
/// [`crate::row::encode_row_into`]. Bench loops that push thousands of
/// rows through `insert`/`update` reuse the same allocation across calls,
/// cutting the allocator traffic to ~zero after the first row.
pub struct Table {
    pub(crate) schema: Schema,
    pub heap: HeapFile,
    /// Reusable scratch buffer for row encoding. Cleared on every call.
    encode_scratch: Vec<u8>,
    /// Per-indexed-column metadata, each entry owning its BTree inline.
    /// Public to the crate so the query executor's IndexScan fast paths
    /// can reach in via the `index()` / `index_mut()` helpers instead
    /// of probing a separate hash map.
    pub(crate) indexed_cols: Vec<IndexedCol>,
    pub(crate) expression_indexes: Vec<ExpressionIndexedPath>,
    /// Mission C Phase 7: cached row layout so `delete` can decode only
    /// the indexed columns out of the raw page bytes without running the
    /// full per-row offset calculation every call.
    row_layout: RowLayout,
    /// Per-column literal defaults, aligned to `schema.columns` by position.
    /// Empty means "no defaults" (the common case); otherwise `defaults[i]`
    /// is the default for column `i`, or `None` if that column has none.
    defaults: Vec<Option<Value>>,
    /// Which columns are `auto` (auto-incrementing), aligned to
    /// `schema.columns`. Empty means no auto columns (the common case).
    auto_cols: Vec<bool>,
    /// Next value to assign per auto column, aligned to `schema.columns`.
    /// Lazily computed from the persisted rows on first insert after open
    /// (so the sequence resumes above the highest existing id), guarded by
    /// `auto_next_ready`.
    auto_next: Vec<i64>,
    auto_next_ready: bool,
    statement_snapshot: Option<TableStatementSnapshot>,
}

#[derive(Clone)]
struct TableStatementSnapshot {
    auto_next: Vec<i64>,
    auto_next_ready: bool,
}

/// The refusal for a duplicate key in a unique column index.
///
/// Raised as a typed [`StorageError`] inside the `io::Error` so callers can
/// downcast it back to its variant (see `StorageError::kind_of_io_error`)
/// instead of recovering the kind by matching this message. The rendered text
/// is unchanged: it is on the server's egress allowlist and clients assert on
/// it.
fn unique_column_error(table: &str, column: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        StorageError::UniqueConstraintViolation {
            table: table.to_string(),
            column: column.to_string(),
        },
    )
}

/// The same refusal for a unique expression index. See
/// [`unique_column_error`].
fn expression_unique_error(table: &str, expression: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        StorageError::UniqueExpressionIndexViolation {
            table: table.to_string(),
            expression: expression.to_string(),
        },
    )
}

/// A v2 row as an equivalent v1 row, for the raw-byte visitors.
///
/// `Err` when a chain will not reassemble: that is corruption, and the scan
/// must fail rather than drop the row. `Ok(None)` when a value is too large
/// for the v1 encoding's u16 offsets: that row is valid but has no v1 form.
fn rehydrate_for_raw_visit(
    schema: &Schema,
    layout: &RowLayout,
    heap: &HeapFile,
    data: &[u8],
) -> io::Result<Option<Vec<u8>>> {
    let values = crate::row::decode_row_v2(schema, layout, data, |stub| {
        heap.read_overflow_value(stub).map_err(io::Error::from)
    })?;
    let mut v1 = Vec::new();
    Ok(
        crate::row::try_encode_row_into_with_layout(schema, layout, &values, &mut v1)
            .ok()
            .map(|()| v1),
    )
}

fn expression_key(meta: &ExpressionIndexMeta, root: &Value) -> io::Result<Value> {
    let Value::Json(document) = root else {
        if root.is_empty() {
            return Ok(Value::Empty);
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expression index root value is not JSON",
        ));
    };
    let mut node = document.as_ref();
    for segment in &meta.json_path.segments {
        let path_segment = match segment {
            StoredJsonPathSegmentV1::Key(key) => crate::pj1::PathSeg::Key(key),
            StoredJsonPathSegmentV1::Index(index) => crate::pj1::PathSeg::Index(*index),
        };
        let Some(next) = crate::pj1::pj1_get(node, &path_segment) else {
            return Ok(Value::Empty);
        };
        node = next;
    }
    match crate::pj1::pj1_scalar(node).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid PJ1 while extracting expression index key: {error}"),
        )
    })? {
        crate::pj1::Pj1Scalar::Null => Ok(Value::Empty),
        crate::pj1::Pj1Scalar::Bool(value) => Ok(Value::Bool(value)),
        crate::pj1::Pj1Scalar::Int(value) => Ok(Value::Int(value)),
        crate::pj1::Pj1Scalar::Float(value) => Ok(Value::Float(value)),
        crate::pj1::Pj1Scalar::Str(value) => Ok(Value::Str(value.to_owned())),
        crate::pj1::Pj1Scalar::NonScalar => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "expression index key must be scalar: {}",
                meta.canonical_text
            ),
        )),
    }
}

impl Table {
    pub fn create(schema: Schema, data_dir: &Path) -> io::Result<Self> {
        let heap_path = data_dir.join(format!("{}.heap", schema.table_name));
        let heap = HeapFile::create(&heap_path)?;
        let row_layout = RowLayout::new(&schema);
        Ok(Table {
            schema,
            heap,
            encode_scratch: Vec::new(),
            indexed_cols: Vec::new(),
            expression_indexes: Vec::new(),
            row_layout,
            defaults: Vec::new(),
            auto_cols: Vec::new(),
            auto_next: Vec::new(),
            auto_next_ready: false,
            statement_snapshot: None,
        })
    }

    /// Reopen an existing table from disk. Caller supplies the schema (loaded
    /// from the catalog file). No index columns are supplied, so no index is
    /// rehydrated or rebuilt here; prefer `open_with_indexes` when the
    /// catalog knows which columns are indexed.
    pub fn open(schema: Schema, data_dir: &Path) -> io::Result<Self> {
        Self::open_with_indexes(schema, data_dir, &[], &[])
    }

    /// Mission 3: reopen an existing table from disk, also rehydrating any
    /// persisted b-tree indexes.
    ///
    /// For each name in `indexed_col_names`:
    ///   - If the `{table}_{col}.idx` file exists at the current format,
    ///     load it via `BTree::load` — O(file size) memcpy+decode, no heap
    ///     scan.
    ///   - If the file is a pre-v3 non-unique index (unescaped composite
    ///     Str keys), it is never served: it is rebuilt from the heap in
    ///     the escaped format and, on a writable open, saved as v3.
    ///   - If the file is missing (e.g. first open after upgrading from
    ///     pre-Mission-3 catalogs), fall back to the create-time rebuild
    ///     path: scan the heap and insert every non-empty value. After the
    ///     rebuild, `save` the freshly built tree so subsequent opens hit
    ///     the fast path.
    pub(crate) fn open_with_indexes(
        schema: Schema,
        data_dir: &Path,
        indexed_col_metas: &[crate::catalog::IndexedColMeta],
        expression_index_metas: &[ExpressionIndexMeta],
    ) -> io::Result<Self> {
        Self::open_with_indexes_inner(
            schema,
            data_dir,
            indexed_col_metas,
            expression_index_metas,
            false,
        )
    }

    /// Read-only reopen for snapshot serving: the heap and every persisted index
    /// are opened without a writable handle. A missing index artifact is rebuilt
    /// **in memory** but never saved (a read-only directory must not be mutated),
    /// so index and expression-index reads work without touching disk.
    pub(crate) fn open_with_indexes_read_only(
        schema: Schema,
        data_dir: &Path,
        indexed_col_metas: &[crate::catalog::IndexedColMeta],
        expression_index_metas: &[ExpressionIndexMeta],
    ) -> io::Result<Self> {
        Self::open_with_indexes_inner(
            schema,
            data_dir,
            indexed_col_metas,
            expression_index_metas,
            true,
        )
    }

    fn open_with_indexes_inner(
        schema: Schema,
        data_dir: &Path,
        indexed_col_metas: &[crate::catalog::IndexedColMeta],
        expression_index_metas: &[ExpressionIndexMeta],
        read_only: bool,
    ) -> io::Result<Self> {
        let heap_path = data_dir.join(format!("{}.heap", schema.table_name));
        let opened = if read_only {
            HeapFile::open_read_only(&heap_path)
        } else {
            HeapFile::open(&heap_path)
        };
        let heap = opened.map_err(|e| name_the_table(&schema.table_name, &heap_path, e))?;
        let row_layout = RowLayout::new(&schema);
        let mut table = Table {
            schema,
            heap,
            encode_scratch: Vec::new(),
            indexed_cols: Vec::new(),
            expression_indexes: Vec::new(),
            row_layout,
            defaults: Vec::new(),
            auto_cols: Vec::new(),
            auto_next: Vec::new(),
            auto_next_ready: false,
            statement_snapshot: None,
        };

        for meta in indexed_col_metas {
            let col_name = &meta.name;
            let unique = meta.unique;
            let col_idx = match table.schema.column_index(col_name) {
                Some(i) => i,
                // Schema drift: the catalog lists an index on a column that
                // no longer exists. Silently drop the index rather than
                // failing the whole open — matches the `drop column`
                // rewrite path, which already blows away indexes.
                None => continue,
            };
            let is_int = table.schema.columns[col_idx].type_id == TypeId::Int;
            let idx_path = data_dir.join(format!("{}_{}.idx", table.schema.table_name, col_name));

            // Rebuild this column index from the heap. Reassemble via
            // `table.scan()` so a spilled (v2) indexed column contributes its
            // true key -- a v1-only `decode_row` would read it as `Empty` and
            // build a btree missing that row's key (P2). Non-unique indexes are
            // created at v3 (NUL-escaped composite Str keys); unique indexes
            // stay v1.
            let build_from_heap = |path: &std::path::Path| -> io::Result<BTree> {
                let mut bt = if unique {
                    BTree::create(path)?
                } else {
                    BTree::create_non_unique(path)?
                };
                for item in table.scan() {
                    let (rid, row) = item?;
                    if !row[col_idx].is_empty() {
                        if unique {
                            bt.insert(row[col_idx].clone(), rid);
                        } else {
                            bt.insert_non_unique(row[col_idx].clone(), rid);
                        }
                    }
                }
                // Read-only serving must not persist the rebuilt tree; it lives
                // only for this handle's lifetime.
                if !read_only {
                    bt.save()?;
                }
                Ok(bt)
            };

            let btree = if idx_path.exists() {
                let loaded = BTree::load(&idx_path)?;
                if !unique && loaded.format_version() < crate::btree::BTREE_VERSION {
                    // Migration: an old-format (v1/v2) non-unique column index
                    // encodes composite Str keys without NUL escaping, so its
                    // lookups can return wrong rows for embedded-NUL values.
                    // Never serve it -- rebuild from the heap in the v3 escaped
                    // format and save (the same machinery crash recovery uses).
                    // A read-only open cannot persist the rebuild, so it pays
                    // this scan on every open of an old-format directory; do
                    // one writable open (or re-backup from an upgraded
                    // primary) to persist v3.
                    tracing::info!(
                        index = %idx_path.display(),
                        read_only,
                        "rebuilding pre-v3 non-unique index in NUL-safe format"
                    );
                    build_from_heap(&idx_path)?
                } else {
                    // v3 non-unique (or any unique) index: serve as loaded.
                    // Load counts distinct keys in Raw mode; a non-unique column
                    // index stores composite keys, so switch it to count
                    // distinct by value prefix.
                    let mut loaded = loaded;
                    if !unique {
                        loaded.mark_composite();
                    }
                    loaded
                }
            } else {
                build_from_heap(&idx_path)?
            };

            table.indexed_cols.push(IndexedCol {
                col_idx,
                col_name: col_name.clone(),
                is_int,
                unique,
                btree,
            });
        }

        for meta in expression_index_metas {
            let root_col_idx = table
                .schema
                .column_index(&meta.json_path.column)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expression index root column is absent",
                    )
                })?;
            let idx_path = data_dir.join(expression_index_file_name(
                &table.schema.table_name,
                meta.index_id,
            ));
            if idx_path.exists() {
                let btree = BTree::load(&idx_path)?;
                // Expression indexes need the v2 `empty_rids` side list. They
                // store raw (never composite Str) keys, so the v3 NUL-escaping
                // does not apply and pre-existing v2 files load unchanged.
                if btree.format_version() < crate::btree::EXPRESSION_BTREE_VERSION {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expression index requires BIDX v2 (empty_rids side list)",
                    ));
                }
                table.expression_indexes.push(ExpressionIndexedPath {
                    meta: meta.clone(),
                    root_col_idx,
                    btree,
                });
            } else {
                // Expression indexes were not released before the dedicated
                // `.eidx` namespace. Rebuild any missing artifact from the
                // heap instead of probing or deleting an ambiguous legacy
                // `.idx` pathname that may belong to a live column index. In
                // read-only mode the rebuilt tree is kept in memory only.
                table.build_expression_index(meta.clone(), &idx_path, !read_only)?;
            }
        }

        if read_only {
            table.migrate_datetime_indexes(false)?;
        }
        Ok(table)
    }

    /// ENG-9337: stale integer keys can point at reused slots. Rebuild from
    /// live data only once the heap and catalog are known to agree.
    pub(crate) fn migrate_datetime_indexes(&mut self, persist: bool) -> io::Result<()> {
        for entry in &mut self.indexed_cols {
            if entry.unique
                || self.schema.columns[entry.col_idx].type_id != TypeId::DateTime
                || !entry.btree.has_legacy_datetime_keys()
            {
                continue;
            }
            let mut fresh = BTree::create_non_unique(entry.btree.file_path())?;
            for row in self.heap.scan() {
                let (rid, bytes) = row?;
                // Fixed-width timestamps never require overflow assembly.
                let value = decode_column(&self.schema, &self.row_layout, &bytes, entry.col_idx)?;
                if !value.is_empty() {
                    fresh.insert_non_unique(value, rid);
                }
            }
            if persist {
                fresh.save()?;
            }
            entry.btree = fresh;
        }
        Ok(())
    }

    /// Mission 3: catalog uses this to snapshot the list of columns that
    /// currently have an index, so it can be persisted in `catalog.bin`.
    pub(crate) fn indexed_column_names(&self) -> Vec<String> {
        self.indexed_cols
            .iter()
            .map(|c| c.col_name.clone())
            .collect()
    }

    /// Snapshot index metadata (name + uniqueness) for catalog persistence.
    pub(crate) fn indexed_column_metas(&self) -> Vec<crate::catalog::IndexedColMeta> {
        self.indexed_cols
            .iter()
            .map(|c| crate::catalog::IndexedColMeta {
                name: c.col_name.clone(),
                unique: c.unique,
            })
            .collect()
    }

    pub(crate) fn expression_index_metas(&self) -> Vec<ExpressionIndexMeta> {
        self.expression_indexes
            .iter()
            .map(|index| index.meta.clone())
            .collect()
    }

    pub(crate) fn expression_index_btree(&self, index_id: u64) -> Option<&BTree> {
        self.expression_indexes
            .iter()
            .find(|index| index.meta.index_id == index_id)
            .map(|index| &index.btree)
    }

    pub(crate) fn expression_index_btree_mut(&mut self, index_id: u64) -> Option<&mut BTree> {
        self.expression_indexes
            .iter_mut()
            .find(|index| index.meta.index_id == index_id)
            .map(|index| &mut index.btree)
    }

    /// Forget the plain b-tree index on `col_name`, if there is one.
    ///
    /// Returns `true` when an entry was actually removed, so the caller knows
    /// whether there is a `{table}_{col}.idx` file left to delete. Called
    /// unconditionally on a column drop rather than relying on the rewrite
    /// path, because the rewrite only runs when the table has rows: an empty
    /// table would otherwise keep an index entry naming a column that no longer
    /// exists until the next reopen rebuilt the list from the schema.
    pub(crate) fn remove_index_for_column(&mut self, col_name: &str) -> bool {
        let previous_len = self.indexed_cols.len();
        self.indexed_cols.retain(|c| c.col_name != col_name);
        self.indexed_cols.len() != previous_len
    }

    /// Detach the stored-column index on `col_name`, keeping its position so a
    /// failed catalog persist can put it back exactly where it was.
    pub(crate) fn take_index_for_column(&mut self, col_name: &str) -> Option<(usize, IndexedCol)> {
        let position = self
            .indexed_cols
            .iter()
            .position(|c| c.col_name == col_name)?;
        Some((position, self.indexed_cols.remove(position)))
    }

    /// Undo [`Self::take_index_for_column`].
    pub(crate) fn restore_index_for_column(&mut self, position: usize, index: IndexedCol) {
        let position = position.min(self.indexed_cols.len());
        self.indexed_cols.insert(position, index);
    }

    pub(crate) fn remove_expression_indexes_for_root(&mut self, root: &str) -> Vec<u64> {
        let mut removed = Vec::new();
        self.expression_indexes.retain(|index| {
            if index.meta.json_path.column == root {
                removed.push(index.meta.index_id);
                false
            } else {
                true
            }
        });
        removed
    }

    pub(crate) fn remove_expression_index_by_id(&mut self, index_id: u64) -> bool {
        let previous_len = self.expression_indexes.len();
        self.expression_indexes
            .retain(|index| index.meta.index_id != index_id);
        self.expression_indexes.len() != previous_len
    }

    pub(crate) fn take_expression_index(&mut self, index_id: u64) -> Option<ExpressionIndexedPath> {
        let position = self
            .expression_indexes
            .iter()
            .position(|index| index.meta.index_id == index_id)?;
        Some(self.expression_indexes.remove(position))
    }

    pub(crate) fn restore_expression_index(&mut self, index: ExpressionIndexedPath) {
        self.expression_indexes.push(index);
    }

    pub(crate) fn expression_index_ids(&self) -> Vec<u64> {
        self.expression_indexes
            .iter()
            .map(|index| index.meta.index_id)
            .collect()
    }

    pub(crate) fn install_expression_index(
        &mut self,
        meta: ExpressionIndexMeta,
        path: &Path,
    ) -> io::Result<()> {
        self.build_expression_index(meta, path, true)
    }

    /// Build an expression index from a heap scan. When `save` is false the tree
    /// is registered in memory but never written to disk: the read-only
    /// snapshot-serving path, which must not mutate the directory.
    fn build_expression_index(
        &mut self,
        meta: ExpressionIndexMeta,
        path: &Path,
        save: bool,
    ) -> io::Result<()> {
        let root_col_idx = self
            .schema
            .column_index(&meta.json_path.column)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "JSON root column not found"))?;
        let mut btree = BTree::create_v2(path)?;
        let rids = self
            .heap
            .scan()
            .map(|item| item.map(|(rid, _)| rid))
            .collect::<io::Result<Vec<_>>>()?;
        for rid in rids {
            let root = self
                .get_projected(rid, &[root_col_idx])?
                .and_then(|mut values| values.pop())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "row disappeared while building expression index",
                    )
                })?;
            let key = expression_key(&meta, &root)?;
            if key.is_empty() {
                btree.insert_empty(rid);
            } else if meta.unique {
                if btree.lookup(&key).is_some() {
                    return Err(expression_unique_error(
                        &self.schema.table_name,
                        &meta.canonical_text,
                    ));
                }
                btree.insert(key, rid);
            } else {
                btree.insert_duplicate(key, rid);
            }
        }
        if save {
            btree.save()?;
        }
        self.expression_indexes.push(ExpressionIndexedPath {
            meta,
            root_col_idx,
            btree,
        });
        Ok(())
    }

    pub(crate) fn preflight_insert(&self, values: &Row) -> io::Result<Option<Vec<Value>>> {
        for entry in &self.indexed_cols {
            if !entry.unique {
                continue;
            }
            let val = &values[entry.col_idx];
            if val.is_empty() {
                continue;
            }
            let exists = if entry.is_int {
                if let Value::Int(i) = val {
                    entry.btree.lookup_int(*i).is_some()
                } else {
                    entry.btree.lookup(val).is_some()
                }
            } else {
                entry.btree.lookup(val).is_some()
            };
            if exists {
                return Err(unique_column_error(
                    &self.schema.table_name,
                    &entry.col_name,
                ));
            }
        }
        // Keep the overwhelmingly common column-only table on the legacy
        // insert shape. In particular, avoid constructing an expression-key
        // result and entering a second maintenance loop for every row when no
        // expression index exists.
        if self.expression_indexes.is_empty() {
            return Ok(None);
        }
        let keys = self.expression_keys(values)?;
        for (index, key) in self.expression_indexes.iter().zip(&keys) {
            if index.meta.unique && !key.is_empty() && index.btree.lookup(key).is_some() {
                return Err(expression_unique_error(
                    &self.schema.table_name,
                    &index.meta.canonical_text,
                ));
            }
        }
        Ok(Some(keys))
    }

    pub(crate) fn preflight_update_hinted(
        &self,
        rid: RowId,
        values: &Row,
        changed_col_indices: Option<&[usize]>,
    ) -> io::Result<()> {
        let checks_unique_col = self.indexed_cols.iter().any(|index| {
            index.unique
                && changed_col_indices.is_none_or(|changed| changed.contains(&index.col_idx))
        });
        let checks_unique_expr = self.expression_indexes.iter().any(|index| {
            index.meta.unique
                && changed_col_indices.is_none_or(|changed| changed.contains(&index.root_col_idx))
        });
        if !checks_unique_col && !checks_unique_expr {
            return Ok(());
        }

        let old_row = if checks_unique_col {
            self.get(rid)?
        } else {
            None
        };
        if checks_unique_col {
            for entry in self.indexed_cols.iter().filter(|index| {
                index.unique
                    && changed_col_indices.is_none_or(|changed| changed.contains(&index.col_idx))
            }) {
                let new_value = &values[entry.col_idx];
                if new_value.is_empty()
                    || old_row
                        .as_ref()
                        .is_some_and(|old| old[entry.col_idx] == *new_value)
                {
                    continue;
                }
                if entry
                    .btree
                    .lookup(new_value)
                    .is_some_and(|existing| existing != rid)
                {
                    return Err(unique_column_error(
                        &self.schema.table_name,
                        &entry.col_name,
                    ));
                }
            }
        }

        if checks_unique_expr {
            let new_keys = self.expression_keys(values)?;
            let old_keys = self.expression_keys_at(rid)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "row not found for index update")
            })?;
            for ((index, old_key), new_key) in
                self.expression_indexes.iter().zip(old_keys).zip(new_keys)
            {
                if !index.meta.unique || new_key.is_empty() || old_key == new_key {
                    continue;
                }
                if index
                    .btree
                    .lookup(&new_key)
                    .is_some_and(|existing| existing != rid)
                {
                    return Err(expression_unique_error(
                        &self.schema.table_name,
                        &index.meta.canonical_text,
                    ));
                }
            }
        }
        Ok(())
    }

    fn expression_keys(&self, values: &Row) -> io::Result<Vec<Value>> {
        self.expression_indexes
            .iter()
            .map(|index| expression_key(&index.meta, &values[index.root_col_idx]))
            .collect()
    }

    fn expression_keys_at(&self, rid: RowId) -> io::Result<Option<Vec<Value>>> {
        if self.expression_indexes.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let roots = self
            .expression_indexes
            .iter()
            .map(|index| index.root_col_idx)
            .collect::<Vec<_>>();
        let Some(root_values) = self.get_projected(rid, &roots)? else {
            return Ok(None);
        };
        self.expression_indexes
            .iter()
            .zip(root_values)
            .map(|(index, root)| expression_key(&index.meta, &root))
            .collect::<io::Result<Vec<_>>>()
            .map(Some)
    }

    fn maintain_expression_indexes_on_insert(&mut self, keys: &[Value], rid: RowId) {
        for (index, key) in self.expression_indexes.iter_mut().zip(keys) {
            if key.is_empty() {
                index.btree.insert_empty(rid);
            } else if index.meta.unique {
                index.btree.insert(key.clone(), rid);
            } else {
                index.btree.insert_duplicate(key.clone(), rid);
            }
        }
    }

    /// Install the per-column defaults (called at create time and on reopen
    /// from the persisted catalog). Aligned to `schema.columns` by position.
    pub(crate) fn set_defaults(&mut self, defaults: Vec<Option<Value>>) {
        self.defaults = defaults;
    }

    /// Per-column defaults, aligned to `schema.columns` by position. Empty when
    /// no column has a default.
    pub(crate) fn defaults(&self) -> &[Option<Value>] {
        &self.defaults
    }

    /// Install which columns are `auto` (called at create time and on reopen
    /// from the persisted catalog), aligned to `schema.columns` by position.
    pub(crate) fn set_auto_cols(&mut self, auto_cols: Vec<bool>) {
        self.auto_cols = auto_cols;
        // Force the counters to be recomputed from the current rows on next use.
        self.auto_next_ready = false;
    }

    pub(crate) fn begin_statement_snapshot(&mut self) {
        if self.statement_snapshot.is_none() {
            self.statement_snapshot = Some(TableStatementSnapshot {
                auto_next: self.auto_next.clone(),
                auto_next_ready: self.auto_next_ready,
            });
        }
        self.heap.begin_statement_snapshot();
    }

    pub(crate) fn commit_statement_snapshot(&mut self) {
        self.statement_snapshot = None;
        self.heap.commit_statement_snapshot();
    }

    pub(crate) fn rollback_statement_snapshot(&mut self) -> io::Result<bool> {
        if let Some(snapshot) = self.statement_snapshot.take() {
            self.auto_next = snapshot.auto_next;
            self.auto_next_ready = snapshot.auto_next_ready;
        }
        let heap_changed = self.heap.rollback_statement_snapshot()?;
        if heap_changed {
            self.rebuild_indexes_from_heap()?;
        }
        Ok(heap_changed)
    }

    #[cfg(test)]
    pub(crate) fn statement_snapshot_page_count(&self) -> Option<usize> {
        self.heap.statement_snapshot_page_count()
    }

    #[cfg(test)]
    pub(crate) fn statement_snapshot_metadata_capacity(&self) -> Option<usize> {
        self.heap.statement_snapshot_metadata_capacity()
    }

    #[cfg(test)]
    pub(crate) fn cached_statement_snapshot_metadata_capacity(&self) -> Option<usize> {
        self.heap.cached_statement_snapshot_metadata_capacity()
    }

    #[cfg(test)]
    pub(crate) fn cached_statement_snapshot_before_page_capacity(&self) -> usize {
        self.heap.cached_statement_snapshot_before_page_capacity()
    }

    /// Whether this table has any `auto` column.
    pub(crate) fn has_auto(&self) -> bool {
        self.auto_cols.iter().any(|&a| a)
    }

    /// Which columns are `auto`, aligned to `schema.columns`. Empty when none.
    pub(crate) fn auto_cols(&self) -> &[bool] {
        &self.auto_cols
    }

    /// Fill any omitted (`Empty`) `auto` column in `values` from the per-table
    /// sequence and advance it. An explicitly-provided value is left as-is but
    /// still pushes the sequence past it, so later auto ids never collide with
    /// an id the caller chose. No-op when the table has no auto columns.
    pub(crate) fn assign_auto(&mut self, values: &mut [Value]) -> io::Result<()> {
        if !self.has_auto() {
            return Ok(());
        }
        if !self.auto_next_ready {
            self.init_auto_next()?;
        }
        for (i, &is_auto) in self.auto_cols.iter().enumerate() {
            if !is_auto || i >= values.len() {
                continue;
            }
            match values[i] {
                Value::Empty => {
                    values[i] = Value::Int(self.auto_next[i]);
                    self.auto_next[i] += 1;
                }
                Value::Int(v) if v >= self.auto_next[i] => {
                    self.auto_next[i] = v + 1;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Seed each auto column's next value to one past the highest value already
    /// stored, so the sequence resumes correctly after a restart (committed
    /// rows are already replayed from the WAL by the time inserts run). An
    /// empty column starts at 1.
    fn init_auto_next(&mut self) -> io::Result<()> {
        let n = self.schema.columns.len();
        let mut next = vec![1i64; n];
        let auto_idxs: Vec<usize> = self
            .auto_cols
            .iter()
            .enumerate()
            .filter_map(|(i, &a)| if a { Some(i) } else { None })
            .collect();
        if !auto_idxs.is_empty() {
            // Fail closed: seeding from a silently short scan would hand out
            // auto ids that collide with existing rows.
            for item in self.heap.scan() {
                let (_rid, row) = item?;
                let decoded = crate::row::decode_row(&self.schema, &row)?;
                for &i in &auto_idxs {
                    if let Some(Value::Int(v)) = decoded.get(i) {
                        if *v >= next[i] {
                            next[i] = *v + 1;
                        }
                    }
                }
            }
        }
        self.auto_next = next;
        self.auto_next_ready = true;
        Ok(())
    }

    /// Recalculate the cached row layout from the current schema. Must be
    /// called after any schema mutation (add/drop column).
    pub(crate) fn refresh_layout(&mut self) {
        self.row_layout = RowLayout::new(&self.schema);
    }

    /// Return the table schema without exposing structural mutation.
    /// Schema changes are catalog-owned so prepared-query metadata is
    /// invalidated whenever column layout or table identity changes.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// Rewrite every live heap row to match a new schema shape.
    ///
    /// This is the backfill path for `ALTER TABLE ADD COLUMN` and `DROP
    /// COLUMN`. Before this existed, the catalog happily swapped the schema in
    /// memory and left old rows on disk with the OLD variable-column offset
    /// table layout. Any subsequent `decode_row` then panicked with
    /// `range end index X out of range` because the decoder reads
    /// `n_var + 1` offsets using the NEW schema.
    ///
    /// The caller passes in the pre-mutation schema so rows can be
    /// decoded correctly; `self.schema` must already hold the NEW
    /// schema when this is invoked. `fill_values` must have
    /// `new_schema.columns.len()` entries and supplies the values for
    /// columns that did not exist in the old schema (use
    /// `Value::Empty` for optional adds).
    ///
    /// # Crash safety (ENG-9350)
    ///
    /// The rows are never written back into the table's own heap file. They
    /// go into a new heap file beside it ([`rewrite_heap_file_name`]), which
    /// is padded, stamped with `barrier_lsn`, flushed and synced, and then
    /// renamed over `{table}.heap`. The rename is the commit point: on disk
    /// the table is either the old file, untouched, or the new one, complete,
    /// every page of it at `barrier_lsn`. Rewriting in place had three ways to
    /// leave rows in two layouts that recovery could not tell apart:
    ///
    /// - each row's old overflow chain was freed right after the row, and a
    ///   later row's new chain could take those pages. Chain pages go straight
    ///   to disk while rewritten data pages wait in the dirty buffer, so a
    ///   crash left old rows on disk pointing at another value's bytes;
    /// - the dirty-page budget could spill rewritten pages mid-rewrite,
    ///   without the barrier stamp;
    /// - a crash during the final flush left some pages written and some not.
    ///
    /// A failure before the rename removes the new file and leaves this table
    /// on its old heap and its dirty pages, so a failed replay of the ALTER
    /// leaves the directory exactly as recoverable as it found it.
    ///
    /// Every row gets a new `RowId`, so secondary indexes are rebuilt from the
    /// new heap at the end. Rewriting in place could already move rows.
    ///
    /// With a WAL (`barrier_lsn > 0`) the new heap is padded with empty pages
    /// to at least the old heap's page count, so every page id a WAL record
    /// logged before the ALTER names exists in it and carries the barrier LSN:
    /// replay skips those records instead of redoing old-layout rows onto it
    /// (see [`HeapFile::pad_with_empty_data_pages`]).
    ///
    /// Not on any hot path. ALTER is a rare administrative op, so this
    /// intentionally prefers simplicity (collect snapshot, write a new heap,
    /// rebuild indexes) over any of the fast-path tricks used by
    /// insert/update/delete.
    pub(crate) fn rewrite_rows_for_schema_change(
        &mut self,
        old_schema: &Schema,
        fill_values: &[Value],
        data_dir: &Path,
        barrier_lsn: u64,
    ) -> io::Result<()> {
        debug_assert_eq!(fill_values.len(), self.schema.columns.len());

        // Snapshot every live row up front. The scan sees the hot page and the
        // dirty buffer, so committed rows not yet on disk are included.
        let snapshot: Vec<(RowId, Vec<u8>)> = self.heap.scan().collect::<io::Result<_>>()?;

        // Map from old column index → new column index, or `None` if
        // the old column was dropped by the schema change. The caller
        // is expected to keep surviving columns in their original
        // positions. We look up by name so ADD and DROP can share the
        // same path: ADD has every old column present in the new
        // schema; DROP has exactly one missing.
        let old_to_new: Vec<Option<usize>> = old_schema
            .columns
            .iter()
            .map(|c| self.schema.column_index(&c.name))
            .collect();

        // Phase 1 (reads of the old heap only): reassemble each old row to its
        // logical values, mapping columns into the new shape. A v2 (spilled)
        // old row MUST be reassembled via `decode_row_v2` -- a v1-only
        // `decode_row` reads its spilled columns as `Empty` and the ALTER
        // would silently drop the out-of-line value (P1). We use the OLD
        // schema's layout because `self.row_layout` already reflects the NEW
        // schema. Nothing is written anywhere until every row has decoded.
        let old_layout = RowLayout::new(old_schema);
        let mut rewritten: Vec<Vec<Value>> = Vec::with_capacity(snapshot.len());
        for (_rid, old_bytes) in &snapshot {
            let old_row = if crate::row::row_is_v2(old_bytes) {
                crate::row::decode_row_v2(old_schema, &old_layout, old_bytes, |stub| {
                    self.heap.read_overflow_value(stub).map_err(io::Error::from)
                })?
            } else {
                decode_row(old_schema, old_bytes)?
            };
            // Start from the caller-supplied defaults for the new shape, then
            // overwrite with whatever the old row had. Dropped columns are
            // skipped (their value has nowhere to go in the new row).
            let mut new_row: Vec<Value> = fill_values.to_vec();
            for (old_idx, val) in old_row.into_iter().enumerate() {
                if let Some(new_idx) = old_to_new[old_idx] {
                    new_row[new_idx] = val;
                }
            }
            rewritten.push(new_row);
        }
        drop(snapshot);

        self.swap_in_rewritten_heap(rewritten, data_dir, barrier_lsn)?;
        self.rebuild_indexes_for_new_schema(data_dir)
    }

    /// Write `rows` into a new heap file, make it durable, and rename it over
    /// this table's heap file. See [`Self::rewrite_rows_for_schema_change`].
    ///
    /// On an error before the rename, the new file is removed and `self.heap`
    /// is the old heap again, dirty pages and all. Once the rename has
    /// happened, `self.heap` is the new heap even if the directory sync after
    /// it fails: the file at the table's path is the new one either way.
    fn swap_in_rewritten_heap(
        &mut self,
        rows: Vec<Vec<Value>>,
        data_dir: &Path,
        barrier_lsn: u64,
    ) -> io::Result<()> {
        let table = self.schema.table_name.clone();
        let heap_path = data_dir.join(format!("{table}.heap"));
        let new_path = data_dir.join(rewrite_heap_file_name(&table));
        let old_pages = self.heap.num_pages();

        // `create` truncates a file a crashed rewrite left behind.
        let mut new_heap = HeapFile::create(&new_path)?;
        new_heap.set_dirty_budget(self.heap.dirty_budget_handle());
        // The row encoders spill through `self.heap`, so the new heap takes
        // its place while it is filled.
        let mut old_heap = std::mem::replace(&mut self.heap, new_heap);
        let filled = self
            .fill_rewritten_heap(rows, old_pages, barrier_lsn)
            .and_then(|()| {
                schema_rewrite_failpoint(SchemaRewriteStage::BeforeRename)?;
                // Nothing maps the old file once it is replaced.
                old_heap.disable_mmap();
                std::fs::rename(&new_path, &heap_path)
            });
        if let Err(error) = filled {
            let mut abandoned = std::mem::replace(&mut self.heap, old_heap);
            abandoned.discard_dirty();
            drop(abandoned);
            let _ = std::fs::remove_file(&new_path);
            return Err(error);
        }
        // The old file is unlinked; its unflushed pages are folded into the
        // rows above and must not be written anywhere.
        old_heap.discard_dirty();
        drop(old_heap);
        crate::catalog::sync_directory(data_dir)
    }

    /// Insert `rows` into `self.heap` (the new heap), pad it to `min_pages`,
    /// stamp every page with `barrier_lsn`, and flush and sync it.
    fn fill_rewritten_heap(
        &mut self,
        rows: Vec<Vec<Value>>,
        min_pages: u32,
        barrier_lsn: u64,
    ) -> io::Result<()> {
        for (written, new_row) in rows.into_iter().enumerate() {
            // A row whose surviving values still exceed the inline cap
            // re-spills through `encode_row_spilling`, writing a fresh chain in
            // the new heap, so a large value survives ALTER.
            if crate::row::v1_encoded_len(&self.row_layout, &new_row)
                <= crate::page::MAX_ROW_DATA_SIZE
            {
                encode_row_into_with_layout(
                    &self.schema,
                    &self.row_layout,
                    &new_row,
                    &mut self.encode_scratch,
                );
                let encoded = std::mem::take(&mut self.encode_scratch);
                let inserted = self.heap.insert(&encoded);
                self.encode_scratch = encoded;
                inserted?;
            } else {
                let encoded = self.encode_row_spilling(&new_row)?;
                self.heap.insert(&encoded)?;
            }
            schema_rewrite_failpoint(SchemaRewriteStage::AfterRows(written + 1))?;
        }
        if barrier_lsn > 0 {
            self.heap
                .pad_with_empty_data_pages(min_pages, barrier_lsn)?;
            self.heap.stamp_all_pages_min_lsn(barrier_lsn)?;
        }
        self.heap.flush()
    }

    /// Rebuild every secondary index after a schema change, resolving each
    /// index's column by name in the new schema. Indexes on a column the new
    /// schema no longer has are dropped from the table.
    ///
    /// [`Self::rewrite_rows_for_schema_change`] ends here. WAL replay calls it
    /// alone for an ALTER whose new heap already reached disk, because that
    /// heap's rows are already in the new layout.
    pub(crate) fn rebuild_indexes_for_new_schema(&mut self, data_dir: &Path) -> io::Result<()> {
        // Rebuild every secondary index from the rewritten heap. The
        // in-memory btree is the source of truth for reads, and its
        // RowId pointers are stale after the heap rewrite.
        if !self.indexed_cols.is_empty() {
            // Preserve per-index metadata (col_idx, col_name, is_int)
            // via fresh BTree instances. The old btrees are dropped
            // when `indexed_cols` is reassigned.
            //
            // Resolve each index's column position from the *new* schema by
            // name rather than trusting the `col_idx` it carried in. A drop
            // makes both of the cached values wrong at once: the dropped
            // column's own entry now names a column that is gone, and every
            // index sitting after it has shifted one slot left. Reusing the old
            // number indexed past the end of the rewritten row and aborted the
            // process (`panic = "abort"`) before the catalog was persisted,
            // while the DdlDropColumn WAL record was already durable — so every
            // later open replayed it and aborted in the same place. Name
            // resolution is what the expression-index arm below already does.
            let existing: Vec<(usize, String, bool, bool)> = self
                .indexed_cols
                .iter()
                .filter_map(|c| {
                    let col_idx = self.schema.column_index(&c.col_name)?;
                    Some((col_idx, c.col_name.clone(), c.is_int, c.unique))
                })
                .collect();

            // Drain the old entries first so the borrow of
            // `self.indexed_cols` is clear before we start scanning.
            self.indexed_cols.clear();

            // Snapshot the rewritten heap once. The rewrite above may have
            // re-spilled a surviving large indexed value, so rows can be v2 and
            // must be reassembled (`self.scan()`) -- a v1-only `decode_row`
            // would read a spilled indexed column as `Empty` and build a btree
            // missing that key (P2).
            let rebuilt_rows: Vec<(RowId, Vec<Value>)> = self.scan().collect::<io::Result<_>>()?;
            for (col_idx, col_name, is_int, unique) in existing {
                // Mission 3: write the freshly rebuilt index back to its
                // canonical `{table}_{col}.idx` file so a subsequent
                // restart loads the up-to-date tree instead of the stale
                // pre-rewrite version (whose RowIds may now point at
                // moved rows).
                let idx_path =
                    data_dir.join(format!("{}_{}.idx", self.schema.table_name, col_name));
                let mut btree = if unique {
                    crate::btree::BTree::create(&idx_path)?
                } else {
                    // Match the other rebuild sites: non-unique trees start at
                    // v3 so an all-empty column cannot persist a v1 file that
                    // the next open would needlessly re-migrate.
                    crate::btree::BTree::create_non_unique(&idx_path)?
                };
                for (rid, row) in &rebuilt_rows {
                    let (rid, v) = (*rid, &row[col_idx]);
                    if v.is_empty() {
                        continue;
                    }
                    if unique {
                        if is_int {
                            if let Value::Int(i) = v {
                                btree.insert_int(*i, rid);
                                continue;
                            }
                        }
                        btree.insert(v.clone(), rid);
                    } else {
                        btree.insert_non_unique(v.clone(), rid);
                    }
                }
                btree.save()?;
                self.indexed_cols.push(IndexedCol {
                    col_idx,
                    col_name,
                    is_int,
                    unique,
                    btree,
                });
            }
        }

        if !self.expression_indexes.is_empty() {
            for index in &mut self.expression_indexes {
                index.root_col_idx = self
                    .schema
                    .column_index(&index.meta.json_path.column)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "expression index root disappeared during schema rewrite",
                        )
                    })?;
            }
            self.rebuild_indexes_from_heap()?;
        }

        Ok(())
    }

    /// Look up an index by column name. Returns `None` if no index on
    /// this column. Used by the read-side executor paths (IndexScan,
    /// Project(IndexScan), etc.) that still need name-based resolution;
    /// the write-side hot paths iterate `indexed_cols` directly.
    #[inline]
    pub fn index(&self, col_name: &str) -> Option<&BTree> {
        self.indexed_column(col_name).map(|c| &c.btree)
    }

    pub(crate) fn indexed_column(&self, name: &str) -> Option<&IndexedCol> {
        self.indexed_cols.iter().find(|col| col.col_name == name)
    }

    /// Mutable counterpart to [`Self::index`].
    #[inline]
    pub fn index_mut(&mut self, col_name: &str) -> Option<&mut BTree> {
        self.indexed_cols
            .iter_mut()
            .find(|c| c.col_name == col_name)
            .map(|c| &mut c.btree)
    }

    /// `true` if this table has an index on the named column.
    #[inline]
    pub fn has_index(&self, col_name: &str) -> bool {
        self.indexed_cols.iter().any(|c| c.col_name == col_name)
    }

    /// `true` if this table has no secondary indexes at all.
    #[inline]
    pub fn indexes_is_empty(&self) -> bool {
        self.indexed_cols.is_empty() && self.expression_indexes.is_empty()
    }

    /// Mission C Phase 15: the hot insert path used to do two wasted
    /// things per secondary index, on every row:
    ///   1. `for (col_name, btree) in &mut self.indexes` walked an
    ///      FxHashMap by iterator (cheap but not free), and
    ///   2. `self.schema.column_index(col_name)` walked `schema.columns`
    ///      doing an O(n_cols) strcmp linear search to translate the
    ///      column name back into its schema position.
    ///
    /// For the `insert_batch_1k` bench (1K rows, User table, one index on
    /// `id`) that came out to ~6 strcmps * 1000 rows = 6K wasted
    /// comparisons per iteration, plus the HashMap iter overhead. We now
    /// iterate the precomputed `indexed_cols` slice directly, which hands
    /// us `(col_idx, col_name, is_int)` per entry, and route int keys
    /// straight through `BTree::insert_int` to skip the generic
    /// `Value::Ord` dispatch on every binary-search comparison.
    pub fn insert(&mut self, values: &Row) -> io::Result<RowId> {
        let expression_keys = self.preflight_insert(values)?;
        // Common case: the row fits inline (v1) — encode straight into scratch,
        // byte-identical to pre-v0.11. Size it first WITHOUT encoding so a huge
        // value (which the debug v1 encoder would panic on) routes to spill.
        if crate::row::v1_encoded_len(&self.row_layout, values) <= crate::page::MAX_ROW_DATA_SIZE {
            encode_row_into_with_layout(
                &self.schema,
                &self.row_layout,
                values,
                &mut self.encode_scratch,
            );
            let rid = self.heap.insert(&self.encode_scratch)?;
            self.maintain_indexes_on_insert(values, rid);
            if let Some(expression_keys) = expression_keys.as_deref() {
                self.maintain_expression_indexes_on_insert(expression_keys, rid);
            }
            return Ok(rid);
        }
        // Otherwise spill the largest var values out of line and store a v2
        // stub row. This self-contained path (no WAL) backs the WAL-off and
        // direct-`Table` callers; the WAL path in `Catalog` writes the same
        // chains but logs each chunk for crash recovery.
        let encoded = self.encode_row_spilling(values)?;
        let rid = self.heap.insert(&encoded)?;
        self.maintain_indexes_on_insert(values, rid);
        if let Some(expression_keys) = expression_keys.as_deref() {
            self.maintain_expression_indexes_on_insert(expression_keys, rid);
        }
        Ok(rid)
    }

    /// Mark-and-sweep this table's overflow pages (design 3.6). Reclaims every
    /// Overflow-typed page not referenced by a live row's stub — i.e. orphans
    /// left by crashed transactions or by delete/chain-replacing updates whose
    /// pages were never returned to the free list. Returns the reclaimed page
    /// ids; the caller (catalog) logs them as one `OverflowFree` record.
    ///
    /// Runs against an on-disk-consistent view (flushes dirty pages first) and
    /// reads only version words, bitmaps, and stubs — never a full decode.
    pub(crate) fn sweep_overflow(&mut self) -> io::Result<Vec<u32>> {
        self.heap.flush_all_dirty()?;
        // Mark: collect every referenced chain head from live v2 rows, then
        // walk each chain into the referenced set. Stubs are gathered first so
        // the row scan's `&heap` borrow is released before the chain walks.
        let schema = &self.schema;
        let layout = &self.row_layout;
        let mut heads: Vec<u32> = Vec::new();
        // A row whose stub cannot be read stops the sweep: carrying on would
        // free the chain that row still points at.
        let mut stub_err: Option<crate::row::RowLayoutMismatch> = None;
        self.heap.for_each_row(|_rid, bytes| {
            if stub_err.is_none() && crate::row::row_is_v2(bytes) {
                if let Err(e) = crate::row::for_each_stub(schema, layout, bytes, |_col, stub| {
                    heads.push(stub.first_page);
                }) {
                    stub_err = Some(e);
                }
            }
        })?;
        if let Some(e) = stub_err {
            return Err(e.into());
        }
        let mut referenced: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for head in heads {
            for pid in self.heap.overflow_chain_pages(head)? {
                referenced.insert(pid);
            }
        }
        // Sweep: reclaim unreferenced overflow pages below the watermark.
        self.heap.sweep_unreferenced_overflow(&referenced)
    }

    /// Collect every overflow-chain page id referenced by the row at `rid`, or
    /// an empty vec when the table has never spilled, the row is gone, or the
    /// row is inline (v1). Used by the catalog to free a row's old chain when an
    /// update replaces/removes its spilled value or the row is deleted (design
    /// 3.6), so steady-state churn reclaims pages instead of leaking them.
    ///
    /// Does not touch the free list itself: the caller decides when it is safe
    /// to release (immediately for autocommit, at commit for an explicit tx).
    pub(crate) fn overflow_chain_pages_at(&self, rid: RowId) -> io::Result<Vec<u32>> {
        if !self.has_overflow_rows() {
            return Ok(Vec::new());
        }
        let data = match self.heap.get(rid)? {
            Some(d) => d,
            None => return Ok(Vec::new()),
        };
        if !crate::row::row_is_v2(&data) {
            return Ok(Vec::new());
        }
        let mut heads: Vec<u32> = Vec::new();
        crate::row::for_each_stub(&self.schema, &self.row_layout, &data, |_col, stub| {
            heads.push(stub.first_page);
        })?;
        let mut pages = Vec::new();
        for head in heads {
            pages.extend(self.heap.overflow_chain_pages(head)?);
        }
        Ok(pages)
    }

    /// Return a set of overflow-chain pages to this table's in-memory free list
    /// for reuse by the next spill. The catalog calls this once it is safe to
    /// reclaim (see [`Self::overflow_chain_pages_at`]).
    pub(crate) fn release_overflow_pages(&mut self, pages: &[u32]) {
        self.heap.release_overflow_pages(pages);
    }

    /// Build the v2 stub-row encoding for `values`, writing each spilled
    /// value's overflow chain directly to the heap (no WAL — the WAL path
    /// lives in `Catalog`). Enforces `MAX_VALUE_SIZE` per value.
    fn encode_row_spilling(&mut self, values: &Row) -> io::Result<Vec<u8>> {
        let v1_len = crate::row::v1_encoded_len(&self.row_layout, values);
        let is_indexed = self.indexed_col_mask();
        let chosen = plan_spill(&self.row_layout, values, v1_len, &is_indexed);
        let n_var = self.row_layout.n_var();
        let mut spilled: Vec<Option<OverflowStub>> = vec![None; n_var];
        for col_idx in chosen {
            let var_idx = self
                .row_layout
                .var_index(col_idx)
                .expect("plan_spill only returns var columns");
            let bytes: Vec<u8> = match &values[col_idx] {
                Value::Str(s) => s.as_bytes().to_vec(),
                Value::Bytes(b) => b.to_vec(),
                Value::Json(b) => b.to_vec(),
                _ => continue,
            };
            if bytes.len() > MAX_VALUE_SIZE {
                return Err(StorageError::ValueTooLarge {
                    size: bytes.len(),
                    max: MAX_VALUE_SIZE,
                }
                .into());
            }
            spilled[var_idx] = Some(self.write_value_chain(&bytes)?);
        }
        let mut out = Vec::new();
        encode_row_v2_into(&self.schema, &self.row_layout, values, &spilled, &mut out);
        Ok(out)
    }

    /// Allocate and write an overflow chain for `value` directly to the heap
    /// (LSN 0, no WAL). Head-first, singly linked. Returns the stub.
    fn write_value_chain(&mut self, value: &[u8]) -> io::Result<OverflowStub> {
        let n = value.len().div_ceil(OVERFLOW_PAYLOAD_CAP).max(1);
        let mut pages = Vec::with_capacity(n);
        for _ in 0..n {
            pages.push(self.heap.allocate_overflow_page()?);
        }
        for i in 0..n {
            let start = i * OVERFLOW_PAYLOAD_CAP;
            let end = (start + OVERFLOW_PAYLOAD_CAP).min(value.len());
            let next = if i + 1 < n {
                pages[i + 1]
            } else {
                OVERFLOW_CHAIN_END
            };
            self.heap
                .write_overflow_page(pages[i], next, &value[start..end], 0)?;
        }
        Ok(OverflowStub::new(
            value.len() as u64,
            pages[0],
            crc32fast::hash(value),
        ))
    }

    /// Insert a row whose bytes were encoded by the caller and whose unique
    /// constraints were already verified via [`Self::preflight_insert`].
    pub(crate) fn insert_encoded_checked(
        &mut self,
        values: &Row,
        encoded: &[u8],
        expression_keys: Option<&[Value]>,
    ) -> io::Result<RowId> {
        let rid = self.heap.insert(encoded)?;
        self.maintain_indexes_on_insert(values, rid);
        if let Some(expression_keys) = expression_keys {
            self.maintain_expression_indexes_on_insert(expression_keys, rid);
        }
        Ok(rid)
    }

    /// True if this table has at least one non-unique column index.
    #[inline]
    pub(crate) fn has_non_unique_index(&self) -> bool {
        self.indexed_cols.iter().any(|c| !c.unique)
    }

    /// Number of non-unique column indexes on this table.
    #[inline]
    pub(crate) fn non_unique_index_count(&self) -> usize {
        self.indexed_cols.iter().filter(|c| !c.unique).count()
    }

    /// Insert a row's already-encoded bytes and update ONLY its unique column
    /// indexes, deferring non-unique index updates to
    /// [`Self::maintain_non_unique_indexes_batch`].
    pub(crate) fn insert_encoded_checked_unique_only(
        &mut self,
        values: &Row,
        encoded: &[u8],
    ) -> io::Result<RowId> {
        let rid = self.heap.insert(encoded)?;
        for entry in &mut self.indexed_cols {
            if !entry.unique {
                continue;
            }
            let val = &values[entry.col_idx];
            if val.is_empty() {
                continue;
            }
            if entry.is_int {
                if let Value::Int(i) = val {
                    entry.btree.insert_int(*i, rid);
                    continue;
                }
            }
            entry.btree.insert(val.clone(), rid);
        }
        Ok(rid)
    }

    /// Batch-insert `(values[col_idx], rid)` into every non-unique column
    /// index using [`BTree::insert_many_sorted`].
    pub(crate) fn maintain_non_unique_indexes_batch(&mut self, rows: &[Row], rids: &[RowId]) {
        debug_assert_eq!(rows.len(), rids.len());
        if rids.is_empty() {
            return;
        }
        for entry in &mut self.indexed_cols {
            if entry.unique {
                continue;
            }
            let mut batch: Vec<(Value, RowId)> = Vec::with_capacity(rids.len());
            for (row, &rid) in rows.iter().zip(rids) {
                let val = &row[entry.col_idx];
                if !val.is_empty() {
                    let key = entry.composite_value(&self.schema, val);
                    batch.push((BTree::make_composite_key(&key, rid), rid));
                }
            }
            entry.btree.insert_many_sorted(batch);
        }
    }

    /// Insert the row's indexed columns into every b-tree from the logical
    /// values. Blocker B3: marks trees dirty in memory; the save is deferred
    /// to the next checkpoint.
    fn maintain_indexes_on_insert(&mut self, values: &Row, rid: RowId) {
        if self.indexed_cols.is_empty() {
            return;
        }
        for entry in &mut self.indexed_cols {
            let val = &values[entry.col_idx];
            if val.is_empty() {
                continue;
            }
            if entry.unique {
                if entry.is_int {
                    if let Value::Int(i) = val {
                        entry.btree.insert_int(*i, rid);
                        continue;
                    }
                }
                entry.btree.insert(val.clone(), rid);
            } else {
                let key = entry.composite_value(&self.schema, val);
                entry.btree.insert_non_unique_ref(&key, rid);
            }
        }
    }

    /// Blocker B3: flush every dirty btree index to disk. Wired into
    /// [`crate::catalog::Catalog::checkpoint`] and its `Drop` impl so
    /// we get one fsync + rename per dirty index per checkpoint, not
    /// one per inserted row. Clean trees (no mutations since last
    /// save) are free — `BTree::save_if_dirty` early-returns.
    pub(crate) fn save_dirty_indexes(&mut self) -> io::Result<()> {
        for entry in self.indexed_cols.iter_mut() {
            entry.btree.save_if_dirty()?;
        }
        for entry in self.expression_indexes.iter_mut() {
            entry.btree.save_if_dirty()?;
        }
        Ok(())
    }

    /// Discard uncommitted, in-memory index mutations so they never reach
    /// disk. Called by ROLLBACK on the catalog it is about to drop: without
    /// this, the drop-time checkpoint's `save_dirty_indexes` would flush the
    /// rolled-back index writes to the `.idx` files, poisoning the unique
    /// index (see `Catalog::rollback_to_last_sync_inner`). Mirrors
    /// `Heap::discard_dirty` for the heap side.
    pub(crate) fn discard_dirty_indexes(&mut self) {
        for entry in self.indexed_cols.iter_mut() {
            entry.btree.discard_dirty();
        }
        for entry in self.expression_indexes.iter_mut() {
            entry.btree.discard_dirty();
        }
    }

    /// Blocker B3: rebuild every secondary index from the heap.
    ///
    /// Used by the crash-recovery path in `Catalog::open`: after WAL
    /// replay lands rows back in the heap, the on-disk `.idx` files
    /// may lag (or lead) the heap because the prior session deferred
    /// btree saves until checkpoint. Replaying is cheap — we walk the
    /// heap once per index — and produces a tree that exactly matches
    /// the current heap state, which is the invariant subsequent
    /// inserts assume.
    ///
    /// After this call, every indexed tree is marked dirty so the
    /// next `Catalog::checkpoint` persists the recovered state.
    pub(crate) fn rebuild_indexes_from_heap(&mut self) -> io::Result<()> {
        if self.indexed_cols.is_empty() && self.expression_indexes.is_empty() {
            return Ok(());
        }

        // Snapshot raw rows once so the reassembly below can take a second
        // shared borrow of the heap (read_overflow_value) without conflicting
        // with a live scan iterator. Rebuild is a cold recovery path, so the
        // owned snapshot is fine.
        let raw_rows: Vec<(RowId, Vec<u8>)> = self.heap.scan().collect::<io::Result<_>>()?;
        let schema = &self.schema;
        let layout = &self.row_layout;
        let heap = &self.heap;
        for entry in self.indexed_cols.iter_mut() {
            // Non-unique indexes rebuild at v3 (NUL-escaped composite Str keys);
            // unique indexes stay v1.
            let mut fresh = if entry.unique {
                BTree::create(entry.btree.file_path())?
            } else {
                BTree::create_non_unique(entry.btree.file_path())?
            };
            for (rid, raw) in &raw_rows {
                let (rid, raw) = (*rid, raw.as_slice());
                // v2 rows must be reassembled so a spilled indexed column
                // produces its true key, not Empty (P2: create-index /
                // rebuild-after-spill must not build a btree of missing keys).
                let owned;
                let v: &Value = if crate::row::row_is_v2(raw) {
                    // A chain that will not reassemble fails the whole
                    // rebuild. Skipping the row instead built a column index
                    // that was silently missing it, so every keyed access
                    // reported the row as absent while a scan still found it.
                    let row = crate::row::decode_row_v2(schema, layout, raw, |stub| {
                        heap.read_overflow_value(stub).map_err(io::Error::from)
                    })?;
                    owned = row[entry.col_idx].clone();
                    &owned
                } else {
                    owned = decode_column(schema, layout, raw, entry.col_idx)?;
                    &owned
                };
                if v.is_empty() {
                    continue;
                }
                if entry.unique {
                    if entry.is_int {
                        if let Value::Int(i) = v {
                            fresh.insert_int(*i, rid);
                            continue;
                        }
                    }
                    fresh.insert(v.clone(), rid);
                } else {
                    fresh.insert_non_unique(v.clone(), rid);
                }
            }
            // Force-mark dirty so the next checkpoint flushes the
            // freshly rebuilt tree, even if no further mutations
            // happen before shutdown.
            fresh.mark_dirty();
            entry.btree = fresh;
        }
        for entry in self.expression_indexes.iter_mut() {
            let mut fresh = BTree::create_v2(entry.btree.file_path())?;
            for (rid, raw) in &raw_rows {
                let row = if crate::row::row_is_v2(raw) {
                    crate::row::decode_row_v2(schema, layout, raw, |stub| {
                        heap.read_overflow_value(stub).map_err(io::Error::from)
                    })?
                } else {
                    decode_row(schema, raw)?
                };
                let key = expression_key(&entry.meta, &row[entry.root_col_idx])?;
                if key.is_empty() {
                    fresh.insert_empty(*rid);
                } else if entry.meta.unique {
                    if fresh.lookup(&key).is_some() {
                        return Err(expression_unique_error(
                            &self.schema.table_name,
                            &entry.meta.canonical_text,
                        ));
                    }
                    fresh.insert(key, *rid);
                } else {
                    fresh.insert_duplicate(key, *rid);
                }
            }
            fresh.mark_dirty();
            entry.btree = fresh;
        }
        Ok(())
    }

    /// Read one row by RowId.
    ///
    /// `Ok(None)` means the row is deleted or was never there. A read
    /// failure, a page that fails its CRC, and an overflow chain that will
    /// not reassemble are all errors: mapping them to `None` turned a corrupt
    /// row into "no such row" with a success status.
    #[inline]
    pub fn get(&self, rid: RowId) -> io::Result<Option<Row>> {
        self.heap.with_row_bytes_ref(rid, |data| {
            if data.len() >= crate::row::ROW_PREFIX_SIZE && &data[0..4] == crate::row::ROW_MAGIC {
                if u16::from_le_bytes([data[4], data[5]]) == crate::row::ROW_FORMAT_VERSION_V2 {
                    // v2 row: reassemble each spilled column from its overflow chain.
                    crate::row::decode_row_v2(&self.schema, &self.row_layout, data, |stub| {
                        self.heap.read_overflow_value(stub).map_err(io::Error::from)
                    })
                } else {
                    Ok(crate::row::decode_inline_body_with_layout(
                        &self.row_layout,
                        &data[crate::row::ROW_PREFIX_SIZE..],
                    )?)
                }
            } else {
                Ok(crate::row::decode_inline_body_with_layout(
                    &self.row_layout,
                    data,
                )?)
            }
        })
    }

    /// Read many rows in request order: the same answers as [`Self::get`] for
    /// each id. Each distinct disk page is read once (see
    /// [`HeapFile::visit_many`]), and rows are decoded straight from the page
    /// bytes. A v2 row still reassembles each overflow chain, one chain at a
    /// time.
    pub fn get_many(&self, rids: &[RowId], depth: usize) -> io::Result<Vec<Option<Row>>> {
        let mut rows: Vec<Option<Row>> = std::iter::repeat_with(|| None).take(rids.len()).collect();
        self.heap.visit_many(rids, depth, |position, data| {
            let Some(data) = data else {
                return Ok(());
            };
            rows[position] = Some(
                if data.len() >= crate::row::ROW_PREFIX_SIZE && &data[0..4] == crate::row::ROW_MAGIC
                {
                    if u16::from_le_bytes([data[4], data[5]]) == crate::row::ROW_FORMAT_VERSION_V2 {
                        crate::row::decode_row_v2(&self.schema, &self.row_layout, data, |stub| {
                            self.heap.read_overflow_value(stub).map_err(io::Error::from)
                        })?
                    } else {
                        crate::row::decode_inline_body_with_layout(
                            &self.row_layout,
                            &data[crate::row::ROW_PREFIX_SIZE..],
                        )?
                    }
                } else {
                    crate::row::decode_inline_body_with_layout(&self.row_layout, data)?
                },
            );
            Ok(())
        })?;
        Ok(rows)
    }

    /// Reject a projected index the caller cannot name, before any heap I/O.
    fn ensure_projected_column_indexes(&self, column_indices: &[usize]) -> io::Result<()> {
        for &column_index in column_indices {
            if column_index >= self.schema.columns.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "projected column index {column_index} out of range for {} columns",
                        self.schema.columns.len()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Decode `column_indices` from one row body.
    ///
    /// Duplicate indexes clone the value already decoded. A spilled column
    /// is read from its overflow chain only when this request names it.
    /// `get_projected` and `get_many_projected` both go through here, including
    /// the UTF-8 check on a spilled string.
    fn projected_values_from_body(
        schema: &Schema,
        layout: &RowLayout,
        heap: &HeapFile,
        data: &[u8],
        column_indices: &[usize],
    ) -> io::Result<Vec<Value>> {
        let mut values: Vec<Value> = Vec::with_capacity(column_indices.len());
        for (request_position, &column_index) in column_indices.iter().enumerate() {
            if let Some(previous_position) = column_indices[..request_position]
                .iter()
                .position(|&previous| previous == column_index)
            {
                values.push(values[previous_position].clone());
                continue;
            }

            let value =
                if let Some(stub) = crate::row::raw_stub(schema, layout, data, column_index)? {
                    let bytes = heap.read_overflow_value(&stub).map_err(io::Error::from)?;
                    match schema.columns[column_index].type_id {
                        TypeId::Str => Value::Str(String::from_utf8(bytes).map_err(|error| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("invalid UTF-8 in projected string column: {error}"),
                            )
                        })?),
                        TypeId::Bytes => Value::Bytes(bytes),
                        TypeId::Json => Value::Json(bytes.into()),
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "fixed-width column has an overflow stub",
                            ));
                        }
                    }
                } else {
                    decode_column(schema, layout, data, column_index)?
                };
            values.push(value);
        }
        Ok(values)
    }

    /// Read only the requested logical columns from one row.
    ///
    /// Output order exactly follows `column_indices`, including duplicates.
    /// Inline values are decoded directly from the row body. For a v2 row,
    /// an overflow chain is fetched and verified only when its column was
    /// requested; an unselected spilled value is never touched.
    #[inline]
    pub fn get_projected(
        &self,
        rid: RowId,
        column_indices: &[usize],
    ) -> io::Result<Option<Vec<Value>>> {
        self.ensure_projected_column_indexes(column_indices)?;
        self.heap.with_row_bytes_ref(rid, |data| {
            Self::projected_values_from_body(
                &self.schema,
                &self.row_layout,
                &self.heap,
                data,
                column_indices,
            )
        })
    }

    /// Read only the requested logical columns from many rows.
    ///
    /// Row bodies come from one [`HeapFile::visit_many`] at `depth`. Output
    /// order matches `rids`, and a missing row is `None`. Each present body
    /// is decoded the same way as [`Self::get_projected`], so an overflow
    /// chain is followed only for a requested column. A chain error is
    /// returned. An out-of-range column index is rejected before any I/O.
    /// [`Self::get_many`] still reassembles every chain.
    pub fn get_many_projected(
        &self,
        rids: &[RowId],
        column_indices: &[usize],
        depth: usize,
    ) -> io::Result<Vec<Option<Vec<Value>>>> {
        self.ensure_projected_column_indexes(column_indices)?;
        let mut rows: Vec<Option<Vec<Value>>> =
            std::iter::repeat_with(|| None).take(rids.len()).collect();
        self.heap.visit_many(rids, depth, |position, data| {
            let Some(data) = data else {
                return Ok(());
            };
            rows[position] = Some(Self::projected_values_from_body(
                &self.schema,
                &self.row_layout,
                &self.heap,
                data,
                column_indices,
            )?);
            Ok(())
        })?;
        Ok(rows)
    }

    /// Delete a row. Mission C Phase 7: if the table has indexes, we used to
    /// call `decode_row` here — allocating `Row` + every column's `Value`
    /// just to read the two or three columns that actually feed the index.
    /// Now we borrow the raw page bytes once and call `decode_column` for
    /// exactly the indexed columns, skipping the rest of the row entirely.
    ///
    /// Mission C Phase 11: the Phase 7 version still allocated a
    /// `Vec<(usize, Value)>` per row so the btree mutations could happen
    /// after the hot-page borrow closed. That's 3300 heap allocations per
    /// 100K-row `delete_by_filter` iteration — gone in Phase 11 via
    /// struct-field borrow splitting, so the btree lives alongside the
    /// page borrow inside the closure.
    pub fn delete(&mut self, rid: RowId) -> io::Result<()> {
        if self.indexed_cols.is_empty() && self.expression_indexes.is_empty() {
            return self.heap.delete(rid);
        }
        let expression_keys = self.expression_keys_at(rid)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "row not found for index deletion")
        })?;

        // Split the borrow so `indexed_cols` (mutable — the btree lives
        // inside each entry now) can be captured by the closure alongside
        // `heap` (also mutable). Rust's disjoint-field borrowing lets
        // this compile without cloning anything.
        let Table {
            heap,
            schema,
            row_layout: layout,
            indexed_cols,
            ..
        } = self;

        // A spilled indexed column holds only a stub inline, so its key must be
        // reassembled from the overflow chain — a v1-only `decode_column`
        // yields `Empty` and leaves the btree entry dangling (P2). Collect such
        // columns under the pinned borrow, reassemble after it closes. The v1
        // fast path is unchanged (no v2 row ⇒ `raw_stub` is always None ⇒ no
        // allocation, no deferral).
        let mut deferred: Vec<(usize, crate::row::OverflowStub)> = Vec::new();
        //
        // A row whose bytes do not fit the layout fails the delete before the
        // heap slot is touched; the statement's rollback restores any index
        // key this loop already removed.
        heap.with_row_bytes(rid, |data| -> Result<(), crate::row::RowLayoutMismatch> {
            for (slot, entry) in indexed_cols.iter_mut().enumerate() {
                if let Some(stub) = crate::row::raw_stub(schema, layout, data, entry.col_idx)? {
                    deferred.push((slot, stub));
                    continue;
                }
                let val = decode_column(schema, layout, data, entry.col_idx)?;
                if val.is_empty() {
                    continue;
                }
                if entry.unique {
                    // Unique index: key is the column value directly.
                    match &val {
                        Value::Int(i) => {
                            entry.btree.delete_int(*i);
                        }
                        _ => {
                            entry.btree.delete(&val);
                        }
                    }
                } else {
                    // Non-unique index: key is composite (col_val, rid).
                    entry.btree.delete_non_unique(&val, rid);
                }
            }
            Ok(())
        })?
        .transpose()?;

        // Reassemble + delete keys for any spilled indexed columns (rare:
        // `plan_spill` keeps indexed columns inline, so this only fires for
        // legacy rows or a column indexed AFTER its values spilled). The chain
        // pages are still intact here — `heap.delete` below only clears the
        // stub row's slot, never the overflow chain.
        for (slot, stub) in deferred {
            let bytes = heap.read_overflow_value(&stub).map_err(io::Error::from)?;
            let entry = &mut indexed_cols[slot];
            let val = match schema.columns[entry.col_idx].type_id {
                TypeId::Str => Value::Str(String::from_utf8_lossy(&bytes).into_owned()),
                TypeId::Bytes => Value::Bytes(bytes),
                TypeId::Json => Value::Json(bytes.into()),
                _ => continue,
            };
            if entry.unique {
                entry.btree.delete(&val);
            } else {
                entry.btree.delete_non_unique(&val, rid);
            }
        }

        for (index, key) in self.expression_indexes.iter_mut().zip(&expression_keys) {
            if key.is_empty() {
                index.btree.delete_empty(rid);
            } else {
                index.btree.delete_pair(key, rid);
            }
        }

        self.heap.delete(rid)?;
        // Blocker B3: btree mutations above marked the indexes dirty.
        // The actual persist happens at the next `Catalog::checkpoint`
        // (or `Drop`), batching many deletes into one fsync per index.
        Ok(())
    }

    /// Mission C Phase 12: bulk delete a list of rids, batching the
    /// secondary-index maintenance.
    ///
    /// For a 100K-row `delete_by_filter` that removes ~20% of the rows,
    /// the per-row `Table::delete` path pays ~4ms of pure `Vec::remove`
    /// memmove inside the btree: every call shifts up to 4KB of leaf
    /// entries. This helper collects the indexed-column keys first,
    /// deletes the heap slots one by one (hot-page writes), then compacts
    /// each btree in a single pass via [`BTree::delete_many_int`].
    ///
    /// Restrictions / fall-through:
    /// - If the table has no indexes, this is equivalent to looping over
    ///   `heap.delete`.
    /// - If any indexed column is not `TypeId::Int`, this falls back to
    ///   the per-row `delete` path. The int-only constraint matches the
    ///   only btree batch primitive we have (`delete_many_int`) and
    ///   covers the overwhelmingly common case (primary keys,
    ///   `created_at`, foreign keys).
    ///
    /// Returns the number of rows removed.
    pub fn delete_many(&mut self, rids: &[RowId]) -> io::Result<u64> {
        if rids.is_empty() {
            return Ok(0);
        }
        if !self.expression_indexes.is_empty() {
            let mut count = 0;
            for &rid in rids {
                self.delete(rid)?;
                count += 1;
            }
            return Ok(count);
        }
        if self.indexed_cols.is_empty() {
            for &rid in rids {
                self.heap.delete(rid)?;
            }
            return Ok(rids.len() as u64);
        }

        // Batch-compact every index independently: unique int indexes use
        // `delete_many_int`, while unique non-int and non-unique composite
        // indexes use `delete_many_sorted`.
        let Table {
            heap,
            schema,
            row_layout: layout,
            indexed_cols,
            ..
        } = self;

        enum IndexDeleteBatch {
            UniqueInt(Vec<i64>),
            SortedKeys(Vec<Value>),
        }

        let mut batches: Vec<IndexDeleteBatch> = indexed_cols
            .iter()
            .map(|entry| {
                if entry.is_int && entry.unique {
                    IndexDeleteBatch::UniqueInt(Vec::with_capacity(rids.len()))
                } else {
                    IndexDeleteBatch::SortedKeys(Vec::with_capacity(rids.len()))
                }
            })
            .collect();
        let mut deferred: Vec<(usize, crate::row::OverflowStub, RowId)> = Vec::new();
        // A row whose bytes do not fit the layout still goes (the heap hook
        // cannot veto the delete); the error is returned once every other
        // row's keys are out of the indexes, so the statement fails and
        // rolls back instead of panicking.
        let mut decode_err: Option<crate::row::RowLayoutMismatch> = None;

        let mut count = 0u64;
        for &rid in rids {
            let found = heap.delete_with_hook(rid, |data| {
                let mut collect = || -> Result<(), crate::row::RowLayoutMismatch> {
                    for (slot_i, entry) in indexed_cols.iter().enumerate() {
                        if let Some(stub) =
                            crate::row::raw_stub(schema, layout, data, entry.col_idx)?
                        {
                            deferred.push((slot_i, stub, rid));
                            continue;
                        }
                        let v = decode_column(schema, layout, data, entry.col_idx)?;
                        if v.is_empty() {
                            continue;
                        }
                        match &mut batches[slot_i] {
                            IndexDeleteBatch::UniqueInt(keys) => {
                                if let Value::Int(i) = v {
                                    keys.push(i);
                                }
                            }
                            IndexDeleteBatch::SortedKeys(keys) => {
                                if entry.unique {
                                    keys.push(v);
                                } else {
                                    keys.push(BTree::make_composite_key(&v, rid));
                                }
                            }
                        }
                    }
                    Ok(())
                };
                if let Err(e) = collect() {
                    decode_err.get_or_insert(e);
                }
            })?;
            if found {
                count += 1;
            }
        }

        for (slot_i, stub, rid) in deferred {
            let bytes = heap.read_overflow_value(&stub).map_err(io::Error::from)?;
            let entry = &indexed_cols[slot_i];
            let v = match schema.columns[entry.col_idx].type_id {
                TypeId::Str => Value::Str(String::from_utf8_lossy(&bytes).into_owned()),
                TypeId::Bytes => Value::Bytes(bytes),
                TypeId::Json => Value::Json(bytes.into()),
                _ => continue,
            };
            if let IndexDeleteBatch::SortedKeys(keys) = &mut batches[slot_i] {
                if entry.unique {
                    keys.push(v);
                } else {
                    keys.push(BTree::make_composite_key(&v, rid));
                }
            }
        }

        const BATCH_DELETE_THRESHOLD: usize = 16;
        for (slot_i, entry) in indexed_cols.iter_mut().enumerate() {
            match &mut batches[slot_i] {
                IndexDeleteBatch::UniqueInt(keys) => {
                    if keys.len() <= BATCH_DELETE_THRESHOLD {
                        for &k in keys.iter() {
                            entry.btree.delete_int(k);
                        }
                    } else {
                        keys.sort_unstable();
                        entry.btree.delete_many_int(keys);
                    }
                }
                IndexDeleteBatch::SortedKeys(keys) => {
                    if keys.len() <= BATCH_DELETE_THRESHOLD {
                        for k in keys.iter() {
                            entry.btree.delete(k);
                        }
                    } else {
                        keys.sort_unstable();
                        entry.btree.delete_many_sorted(keys);
                    }
                }
            }
        }

        if let Some(e) = decode_err {
            return Err(e.into());
        }
        Ok(count)
    }

    /// Single-pass scan-and-delete driven by a raw-bytes predicate. Walks
    /// the heap once, marks matching rows deleted in place, and updates
    /// any int-keyed secondary indexes in a single batched
    /// `delete_many_int` per index at the end. Non-int secondary indexes
    /// fall back to per-key `btree.delete`, but still ride the same
    /// single heap pass.
    ///
    /// Mission C Phase 16: this is the Table-level hook for
    /// [`HeapFile::scan_delete_matching`]. See that method for the
    /// fusion rationale. The executor's `Delete` fast path routes
    /// `Filter(SeqScan)` / `SeqScan`-shaped delete plans here when the
    /// predicate compiles.
    pub fn scan_delete_matching<P>(&mut self, pred: P) -> io::Result<u64>
    where
        P: FnMut(&[u8]) -> bool,
    {
        self.scan_delete_matching_with_hook(pred, |_, _| {})
    }

    /// Variant of [`Self::scan_delete_matching`] that lets the caller
    /// observe every matched row just before it's marked deleted. Used
    /// by [`crate::catalog::Catalog::scan_delete_matching_logged`] to
    /// emit one WAL `Delete` record per victim in the same single-pass
    /// scan — no second walk over the heap, no per-row `ensure_hot`
    /// round-trip.
    ///
    /// The user hook runs inside the heap's pinned hot-page borrow, so
    /// it must not call back into the catalog / table / heap. The WAL
    /// append path only writes into an in-memory buffer and is safe.
    pub fn scan_delete_matching_with_hook<P, H>(
        &mut self,
        mut pred: P,
        mut user_hook: H,
    ) -> io::Result<u64>
    where
        P: FnMut(&[u8]) -> bool,
        H: FnMut(RowId, &[u8]),
    {
        if !self.expression_indexes.is_empty() {
            let mut victims = Vec::new();
            for item in self.heap.scan() {
                let (rid, bytes) = item?;
                if pred(&bytes) {
                    victims.push((rid, bytes));
                }
            }
            let count = victims.len() as u64;
            for (rid, bytes) in victims {
                user_hook(rid, &bytes);
                self.delete(rid)?;
            }
            return Ok(count);
        }
        if self.indexed_cols.is_empty() {
            return self.heap.scan_delete_matching(pred, |rid, bytes| {
                user_hook(rid, bytes);
            });
        }

        // Split the borrow so the hook closure can capture schema /
        // layout / indexed_cols (immutably for reads) while `heap` is
        // mutably borrowed by `scan_delete_matching`. After the scan
        // completes, the closure is dropped, freeing the shared borrow
        // of `indexed_cols` so we can flip to `iter_mut()` for the
        // batch btree compaction.
        let Table {
            heap,
            schema,
            row_layout: layout,
            indexed_cols,
            ..
        } = self;

        enum IndexDeleteBatch {
            UniqueInt(Vec<i64>),
            SortedKeys(Vec<Value>),
        }

        let mut batches: Vec<IndexDeleteBatch> = indexed_cols
            .iter()
            .map(|entry| {
                if entry.is_int && entry.unique {
                    IndexDeleteBatch::UniqueInt(Vec::with_capacity(1024))
                } else {
                    IndexDeleteBatch::SortedKeys(Vec::with_capacity(1024))
                }
            })
            .collect();
        // Spilled indexed columns (v2 rows) can't be decoded inline — collect
        // their stubs and reassemble after the scan releases the heap borrow
        // (P2: a v1-only decode_column would yield Empty ⇒ dangling entry).
        let mut deferred: Vec<(usize, crate::row::OverflowStub, RowId)> = Vec::new();

        // See `delete_many`: a row that will not decode is still deleted and
        // still reaches `user_hook` (so the WAL matches the heap), and the
        // error is returned after the scan.
        let mut decode_err: Option<crate::row::RowLayoutMismatch> = None;
        let count = heap.scan_delete_matching(pred, |rid, data| {
            let mut collect = || -> Result<(), crate::row::RowLayoutMismatch> {
                for (slot_i, entry) in indexed_cols.iter().enumerate() {
                    if let Some(stub) = crate::row::raw_stub(schema, layout, data, entry.col_idx)? {
                        deferred.push((slot_i, stub, rid));
                        continue;
                    }
                    let v = decode_column(schema, layout, data, entry.col_idx)?;
                    if v.is_empty() {
                        continue;
                    }
                    match &mut batches[slot_i] {
                        IndexDeleteBatch::UniqueInt(keys) => {
                            if let Value::Int(i) = v {
                                keys.push(i);
                            }
                        }
                        IndexDeleteBatch::SortedKeys(keys) => {
                            if entry.unique {
                                keys.push(v);
                            } else {
                                keys.push(BTree::make_composite_key(&v, rid));
                            }
                        }
                    }
                }
                Ok(())
            };
            if let Err(e) = collect() {
                decode_err.get_or_insert(e);
            }
            user_hook(rid, data);
        })?;

        // Reassemble spilled indexed keys now that the scan's heap borrow is
        // released (the deleted rows' overflow chains are still intact — the
        // scan clears slots only, not chains).
        for (slot_i, stub, rid) in deferred {
            let bytes = heap.read_overflow_value(&stub).map_err(io::Error::from)?;
            let entry = &indexed_cols[slot_i];
            let v = match schema.columns[entry.col_idx].type_id {
                TypeId::Str => Value::Str(String::from_utf8_lossy(&bytes).into_owned()),
                TypeId::Bytes => Value::Bytes(bytes),
                TypeId::Json => Value::Json(bytes.into()),
                _ => continue,
            };
            if let IndexDeleteBatch::SortedKeys(keys) = &mut batches[slot_i] {
                if entry.unique {
                    keys.push(v);
                } else {
                    keys.push(BTree::make_composite_key(&v, rid));
                }
            }
        }

        const BATCH_DELETE_THRESHOLD: usize = 16;
        for (slot_i, entry) in indexed_cols.iter_mut().enumerate() {
            match &mut batches[slot_i] {
                IndexDeleteBatch::UniqueInt(keys) => {
                    if keys.len() <= BATCH_DELETE_THRESHOLD {
                        for &k in keys.iter() {
                            entry.btree.delete_int(k);
                        }
                    } else {
                        keys.sort_unstable();
                        entry.btree.delete_many_int(keys);
                    }
                }
                IndexDeleteBatch::SortedKeys(keys) => {
                    if keys.len() <= BATCH_DELETE_THRESHOLD {
                        for k in keys.iter() {
                            entry.btree.delete(k);
                        }
                    } else {
                        keys.sort_unstable();
                        entry.btree.delete_many_sorted(keys);
                    }
                }
            }
        }
        if let Some(e) = decode_err {
            return Err(e.into());
        }
        Ok(count)
    }

    /// Single-pass fused scan + in-place patch. Evaluates `pred` on raw
    /// row bytes and applies `try_mutate` to each match on the same hot
    /// page — no second pass. Returns `(patched_count, fallback_rids)`.
    ///
    /// The `hook` closure fires after each successful patch with the
    /// post-mutation bytes, used for WAL logging.
    ///
    /// Perf sprint: this is the update analogue of
    /// `scan_delete_matching_with_hook`. Eliminates the two-pass
    /// collect-then-patch pattern that doubled `ensure_hot` calls for
    /// `update_by_filter`.
    pub fn scan_patch_matching_with_hook<P, M, H>(
        &mut self,
        pred: P,
        try_mutate: M,
        hook: H,
    ) -> io::Result<(u64, Vec<RowId>)>
    where
        P: FnMut(&[u8]) -> bool,
        M: FnMut(&mut [u8]) -> Option<u16>,
        H: FnMut(RowId, &[u8]),
    {
        // No index maintenance needed — callers guarantee the patched
        // columns are not indexed (same constraint as the per-rid
        // `with_row_bytes_mut` / `patch_var_col_in_place` fast paths).
        self.heap.scan_patch_matching(pred, try_mutate, hook)
    }

    /// Update a row in place when possible. Falls back to delete+insert only
    /// if the new encoding doesn't fit in the current slot.
    ///
    /// Mission D5: the previous implementation always did `delete + insert`,
    /// which:
    ///   1. read+wrote the page twice (once to clear the slot, once to fill it
    ///      again — usually on a different page),
    ///   2. did an O(N) scan over `pages_with_space` for every insert,
    ///   3. mutated every index even when the indexed column hadn't changed.
    ///
    /// On `update_by_filter` (50K matching rows, status-only update, no
    /// index on status) that turned ~1ms of work into 30 seconds — a
    /// catastrophic O(N²)-ish gap vs SQLite (6.7ms total). The fix is to
    /// (a) prefer `heap.update` which tries in-place first and (b) only
    /// touch indexes whose value actually changed.
    pub fn update(&mut self, rid: RowId, values: &Row) -> io::Result<RowId> {
        self.update_hinted(rid, values, None)
    }

    /// Same as `update`, but the caller can supply the set of column
    /// indices that actually changed. If supplied, the old-row read is
    /// skipped entirely when none of the changed columns is indexed.
    ///
    /// Mission C Phase 2: `update_by_filter` hits this path ~50K times with
    /// a single-column assignment (status) on a table whose only index is
    /// on `id`. The old code called `self.get(rid)` unconditionally — a
    /// heap read + full decode every time — even though the result was
    /// always thrown away for non-indexed updates. Skipping that read is
    /// worth ~300ns/row, or ~15ms on a 50K-row update_by_filter.
    pub fn update_hinted(
        &mut self,
        rid: RowId,
        values: &Row,
        changed_col_indices: Option<&[usize]>,
    ) -> io::Result<RowId> {
        self.preflight_update_hinted(rid, values, changed_col_indices)?;
        // Size the new row first: if it exceeds the inline cap, an overflow
        // transition takes delete+insert of a v2 stub row (self-contained,
        // no WAL — the WAL path lives in `Catalog::update`). In-place patch
        // fast paths stay v1/inline-only (they never reach here for big rows).
        if crate::row::v1_encoded_len(&self.row_layout, values) > crate::page::MAX_ROW_DATA_SIZE {
            let encoded = self.encode_row_spilling(values)?;
            return self.apply_update(rid, values, &encoded, changed_col_indices);
        }
        encode_row_into_with_layout(
            &self.schema,
            &self.row_layout,
            values,
            &mut self.encode_scratch,
        );
        // Move the scratch out so `apply_update` can borrow `self` mutably for
        // the heap update without aliasing the scratch buffer.
        let encoded = std::mem::take(&mut self.encode_scratch);
        let result = self.apply_update(rid, values, &encoded, changed_col_indices);
        self.encode_scratch = encoded;
        result
    }

    /// Update a row with caller-supplied pre-encoded bytes whose unique
    /// constraints have already been checked via [`Self::preflight_update_hinted`].
    /// Index maintenance uses the logical `values`.
    pub(crate) fn update_encoded_checked(
        &mut self,
        rid: RowId,
        values: &Row,
        encoded: &[u8],
        changed_col_indices: Option<&[usize]>,
    ) -> io::Result<RowId> {
        self.apply_update(rid, values, encoded, changed_col_indices)
    }

    /// Repoint every column index entry for an inline (v1/v0) row that
    /// relocated from `old_rid` to `new_rid` without changing any indexed
    /// column, decoding only the indexed columns from `raw_row_bytes`.
    pub(crate) fn repoint_indexes_from_raw(
        &mut self,
        old_rid: RowId,
        new_rid: RowId,
        raw_row_bytes: &[u8],
    ) {
        if old_rid == new_rid || self.indexed_cols.is_empty() {
            return;
        }
        debug_assert!(self.expression_indexes.is_empty());
        let schema = &self.schema;
        let layout = &self.row_layout;
        for entry in self.indexed_cols.iter_mut() {
            // `patch_var_col_raw_into` proved every indexed column decodes
            // from these bytes before the row moved.
            let Ok(val) = decode_column(schema, layout, raw_row_bytes, entry.col_idx) else {
                continue;
            };
            if val.is_empty() {
                continue;
            }
            if entry.unique {
                if entry.is_int {
                    if let Value::Int(i) = val {
                        entry.btree.insert_int(i, new_rid);
                        continue;
                    }
                }
                entry.btree.insert(val, new_rid);
            } else {
                entry.btree.delete_non_unique(&val, old_rid);
                entry.btree.insert_non_unique_ref(&val, new_rid);
            }
        }
    }

    /// Repoint unique column indexes immediately in-place and append
    /// `(old_composite_key)` / `(new_composite_key, new_rid)` entries for each
    /// non-unique column index so they can be batch-applied with
    /// [`Self::apply_non_unique_relocations`].
    pub(crate) fn repoint_unique_and_record_non_unique_from_raw(
        &mut self,
        old_rid: RowId,
        new_rid: RowId,
        raw_row_bytes: &[u8],
        reloc_old: &mut [Vec<Value>],
        reloc_new: &mut [Vec<(Value, RowId)>],
    ) {
        if old_rid == new_rid || self.indexed_cols.is_empty() {
            return;
        }
        debug_assert!(self.expression_indexes.is_empty());
        let schema = &self.schema;
        let layout = &self.row_layout;
        let mut non_unique_slot = 0usize;
        for entry in self.indexed_cols.iter_mut() {
            // Proved decodable by `patch_var_col_raw_into`, as above.
            let Ok(val) = decode_column(schema, layout, raw_row_bytes, entry.col_idx) else {
                if !entry.unique {
                    non_unique_slot += 1;
                }
                continue;
            };
            if entry.unique {
                if val.is_empty() {
                    continue;
                }
                if entry.is_int {
                    if let Value::Int(i) = val {
                        entry.btree.insert_int(i, new_rid);
                        continue;
                    }
                }
                entry.btree.insert(val, new_rid);
            } else {
                if !val.is_empty() {
                    reloc_old[non_unique_slot].push(BTree::make_composite_key(&val, old_rid));
                    reloc_new[non_unique_slot]
                        .push((BTree::make_composite_key(&val, new_rid), new_rid));
                }
                non_unique_slot += 1;
            }
        }
    }

    /// Apply batched non-unique index relocations recorded by
    /// [`Self::repoint_unique_and_record_non_unique_from_raw`].
    pub(crate) fn apply_non_unique_relocations(
        &mut self,
        reloc_old: Vec<Vec<Value>>,
        reloc_new: Vec<Vec<(Value, RowId)>>,
    ) {
        let mut old_iter = reloc_old.into_iter();
        let mut new_iter = reloc_new.into_iter();
        for entry in self.indexed_cols.iter_mut() {
            if entry.unique {
                continue;
            }
            if let Some(mut old_keys) = old_iter.next() {
                if !old_keys.is_empty() {
                    old_keys.sort_unstable();
                    entry.btree.delete_many_sorted(&old_keys);
                }
            }
            if let Some(new_entries) = new_iter.next() {
                if !new_entries.is_empty() {
                    entry.btree.insert_many_sorted(new_entries);
                }
            }
        }
    }

    /// Shared core of the update paths: assumes unique pre-check already ran,
    /// performs the heap update with the already-encoded bytes, and updates
    /// secondary indexes from the logical `values`.
    fn apply_update(
        &mut self,
        rid: RowId,
        values: &Row,
        encoded: &[u8],
        changed_col_indices: Option<&[usize]>,
    ) -> io::Result<RowId> {
        let old_expression_keys = self.expression_keys_at(rid)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "row not found for index update")
        })?;
        let new_expression_keys = self.expression_keys(values)?;
        let touches_index = if self.indexed_cols.is_empty() {
            false
        } else if let Some(changed) = changed_col_indices {
            self.indexed_cols
                .iter()
                .any(|c| changed.contains(&c.col_idx))
        } else {
            // No hint — fall back to the safe path that reads the old row.
            true
        };

        let old_row = if touches_index { self.get(rid)? } else { None };

        let new_rid = self.heap.update(rid, encoded)?;

        // P0 (overflow relocation): a spill/unspill (or any grow) update turns
        // into heap delete+insert and hands back a NEW rid. When no indexed
        // column changed, `touches_index` is false and the block below is
        // skipped -- but every index entry still points at the OLD rid, so a
        // relocated row vanishes from all keyed access (point lookup, filtered
        // update/delete) and only an unfiltered scan finds it. Repoint every
        // index from `rid` -> `new_rid` using the (unchanged) current values,
        // which for an unchanged column equal the old key. The `touches_index`
        // path already handles relocation via its `new_rid == rid` guards.
        if !touches_index && new_rid != rid && !self.indexed_cols.is_empty() {
            for entry in self.indexed_cols.iter_mut() {
                let val = &values[entry.col_idx];
                if val.is_empty() {
                    continue;
                }
                if entry.unique {
                    // Unique key value did not change: `insert` overwrites the
                    // stored RowId in place in a single tree descent.
                    if entry.is_int {
                        if let Value::Int(i) = val {
                            entry.btree.insert_int(*i, new_rid);
                            continue;
                        }
                    }
                    entry.btree.insert(val.clone(), new_rid);
                } else {
                    let key = entry.composite_value(&self.schema, val);
                    entry.btree.delete_non_unique(&key, rid);
                    entry.btree.insert_non_unique_ref(&key, new_rid);
                }
            }
        }

        if touches_index {
            // Mission C Phase 17: walk the Vec<IndexedCol> directly.
            // `col_idx` is already precomputed on each entry, so we
            // don't even re-probe schema.column_index here.
            for entry in self.indexed_cols.iter_mut() {
                let new_val = &values[entry.col_idx];
                let old_val_opt = old_row.as_ref().map(|r| &r[entry.col_idx]);

                if entry.unique {
                    if let Some(old_val) = old_val_opt {
                        if old_val == new_val && new_rid == rid {
                            continue;
                        }
                        if old_val == new_val && !new_val.is_empty() {
                            if entry.is_int {
                                if let Value::Int(i) = new_val {
                                    entry.btree.insert_int(*i, new_rid);
                                    continue;
                                }
                            }
                            entry.btree.insert(new_val.clone(), new_rid);
                            continue;
                        }
                        if !old_val.is_empty() {
                            if entry.is_int {
                                if let Value::Int(i) = old_val {
                                    entry.btree.delete_int(*i);
                                } else {
                                    entry.btree.delete(old_val);
                                }
                            } else {
                                entry.btree.delete(old_val);
                            }
                        }
                    }
                    if !new_val.is_empty() {
                        if entry.is_int {
                            if let Value::Int(i) = new_val {
                                entry.btree.insert_int(*i, new_rid);
                                continue;
                            }
                        }
                        entry.btree.insert(new_val.clone(), new_rid);
                    }
                } else {
                    // Non-unique: delete old composite, insert new composite.
                    let new_val = entry.composite_value(&self.schema, new_val);
                    if let Some(old_val) = old_val_opt {
                        if old_val == new_val.as_ref() && new_rid == rid {
                            continue;
                        }
                        if !old_val.is_empty() {
                            entry.btree.delete_non_unique(old_val, rid);
                        }
                    }
                    if !new_val.is_empty() {
                        entry.btree.insert_non_unique_ref(&new_val, new_rid);
                    }
                }
            }
        }
        for ((index, old_key), new_key) in self
            .expression_indexes
            .iter_mut()
            .zip(old_expression_keys)
            .zip(new_expression_keys)
        {
            if old_key == new_key && rid == new_rid {
                continue;
            }
            if old_key.is_empty() {
                index.btree.delete_empty(rid);
            } else {
                index.btree.delete_pair(&old_key, rid);
            }
            if new_key.is_empty() {
                index.btree.insert_empty(new_rid);
            } else if index.meta.unique {
                index.btree.insert(new_key, new_rid);
            } else {
                index.btree.insert_duplicate(new_key, new_rid);
            }
        }
        // Blocker B3: any mutated btree is now dirty; checkpoint will
        // persist it. No per-row fsync on this hot path.
        Ok(new_rid)
    }

    /// Patch a row's raw bytes in place. Caller guarantees the mutation
    /// does not change the row's total length and does not touch any
    /// indexed column — indexes are NOT updated by this path.
    ///
    /// Mission C Phase 4: see `HeapFile::with_row_bytes_mut`. This is the
    /// primitive that backs the executor's single-column fixed-width
    /// update fast path.
    #[inline]
    pub fn with_row_bytes_mut<F>(&mut self, rid: RowId, f: F) -> io::Result<bool>
    where
        F: FnOnce(&mut [u8]),
    {
        self.heap.with_row_bytes_mut(rid, f)
    }

    /// Patch a single var-length column in place, shrinking the row when
    /// the new value is smaller than the old one. Returns `Ok(true)` on
    /// success, `Ok(false)` when the new value would grow the row or the
    /// slot is gone (caller should fall back to the full update path).
    ///
    /// The caller is responsible for ensuring no indexed column is
    /// touched by this patch — indexes are NOT maintained here.
    ///
    /// Mission C Phase 10: backs the executor's `update_by_filter` fast
    /// path for var-length single-column assignments.
    #[inline]
    pub fn patch_var_col_in_place(
        &mut self,
        rid: RowId,
        col_idx: usize,
        new_value: Option<&[u8]>,
    ) -> io::Result<bool> {
        if self.has_indexed_col(col_idx) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot byte-patch an indexed column",
            ));
        }
        let layout = &self.row_layout;
        self.heap.patch_row_shrink(rid, |bytes| {
            patch_var_column_in_place(bytes, layout, col_idx, new_value)
        })
    }

    /// Patch a single var-length column from `rid`'s raw bytes into `out`
    /// without decoding the row. Returns `Ok(None)` if the row is missing,
    /// `Ok(Some(None))` if the row is v2 or exceeds inline bounds, or
    /// `Ok(Some(Some(())))` when `out` holds the patched row bytes.
    #[inline]
    pub(crate) fn patch_var_col_raw_into(
        &mut self,
        rid: RowId,
        col_idx: usize,
        new_value: Option<&[u8]>,
        out: &mut Vec<u8>,
    ) -> io::Result<Option<Option<()>>> {
        let Table {
            heap,
            schema,
            row_layout: layout,
            indexed_cols,
            ..
        } = self;
        let patched = heap.with_row_bytes(rid, |old_bytes| {
            crate::row::patch_var_column_into(old_bytes, layout, col_idx, new_value, out)
        })?;
        // The caller repoints every column index from `out` if the row
        // relocates, and that repoint cannot fail. Prove here that each
        // indexed column decodes, so a row that does not fit its layout
        // fails the update instead.
        if let Some(Some(())) = patched {
            for entry in indexed_cols.iter() {
                decode_column(schema, layout, out, entry.col_idx)?;
            }
        }
        Ok(patched)
    }

    /// Cached row layout for this table. Used by the executor to plan
    /// the byte-patch fast paths without re-walking the schema.
    #[inline]
    pub fn row_layout(&self) -> &RowLayout {
        &self.row_layout
    }

    /// Mission C Phase 15: does the given schema column index have an
    /// index attached? Used by the executor's update fast-path planner
    /// to decide whether a byte-patch update is safe (no index to
    /// maintain). Linear scan over `indexed_cols` — typically 1–3
    /// entries, so cheaper than a HashMap lookup by name.
    #[inline]
    pub fn has_indexed_col(&self, col_idx: usize) -> bool {
        self.indexed_cols.iter().any(|c| c.col_idx == col_idx)
            || self
                .expression_indexes
                .iter()
                .any(|index| index.root_col_idx == col_idx)
    }

    /// A `is_indexed[col_idx]` mask over all schema columns, for
    /// [`crate::row::plan_spill`] so indexed columns are kept inline (see the
    /// P2 dangling-index-entry fix). Cheap: one bool vec, a handful of index
    /// entries walked.
    pub(crate) fn indexed_col_mask(&self) -> Vec<bool> {
        let mut mask = vec![false; self.schema.columns.len()];
        for entry in &self.indexed_cols {
            if entry.col_idx < mask.len() {
                mask[entry.col_idx] = true;
            }
        }
        mask
    }

    /// Heap on-disk format version. `>= HEAP_FORMAT_VERSION_WITH_OVERFLOW` (3)
    /// means the table has used overflow pages at least once, so it may hold
    /// v2 (spilled) rows. The executor uses this to route such tables away from
    /// the v1-only raw-byte fast paths (which cannot correctly read or patch a
    /// v2 row) and onto the reassembling decode paths.
    #[inline]
    pub fn format_version(&self) -> u16 {
        self.heap.format_version()
    }

    /// Whether this table may hold v2 (spilled) rows: true once its heap has
    /// ever written an overflow chain. The executor gates the v1-only raw-byte
    /// read/patch fast paths on this — a spilled table takes the reassembling
    /// decode paths instead (correct for values of any size, including the
    /// `>= 64KB` values that cannot be re-inlined into a u16 v1 row).
    #[inline]
    pub fn has_overflow_rows(&self) -> bool {
        self.heap.format_version() >= crate::heap::HEAP_FORMAT_VERSION_WITH_OVERFLOW
    }

    /// Every live row, fully decoded, in heap order.
    ///
    /// A v2 row reassembles each overflow chain. A chain that will not
    /// reassemble is an `Err` item, the same error [`Self::get`] returns for
    /// that row. It used to become a row of `Empty` cells, so a full scan
    /// returned wrong values (a `sum` that skipped the row) with no error.
    pub fn scan(&self) -> impl Iterator<Item = io::Result<(RowId, Row)>> + '_ {
        self.heap.scan().map(|item| {
            let (rid, data) = item?;
            let row = if crate::row::row_is_v2(&data) {
                self.decode_spilled_row(&data)?
            } else {
                crate::row::decode_inline_row_with_layout(&self.schema, &self.row_layout, &data)?
            };
            Ok((rid, row))
        })
    }

    /// Decode a v2 row, reassembling every overflow chain. A chain that will
    /// not reassemble is the error. Kept out of line so the scan's per-row
    /// closure stays as small as the inline-row path needs.
    #[inline(never)]
    fn decode_spilled_row(&self, data: &[u8]) -> io::Result<Row> {
        crate::row::decode_row_v2(&self.schema, &self.row_layout, data, |stub| {
            self.heap.read_overflow_value(stub).map_err(io::Error::from)
        })
    }

    /// Zero-copy scan that passes raw row bytes to the callback. v1/v0 rows
    /// are handed through untouched (zero copy). A v2 row is reassembled into
    /// an equivalent v1 (fully inline) row first — its spilled columns are
    /// fetched from the overflow chains — so every downstream consumer
    /// (`decode_row`, `decode_column`, compiled predicates) sees a v1 layout
    /// and needs no v2 awareness. Only the rare v2 rows pay the reassembly;
    /// v1 rows stay on the mmap zero-copy path.
    ///
    /// A row whose chain will not reassemble fails the scan with that chain's
    /// error, after the walk finishes; it used to be skipped silently. A row
    /// holding a value too large for the v1 encoding (>= 64KB) is still
    /// skipped: the executor routes overflow tables to the decoded paths, so
    /// the raw visitors never see one there.
    pub fn for_each_row_raw<F>(&self, mut f: F) -> io::Result<()>
    where
        F: FnMut(RowId, &[u8]),
    {
        let schema = &self.schema;
        let layout = &self.row_layout;
        let heap = &self.heap;
        let mut chain_error: Option<io::Error> = None;
        heap.for_each_row(|rid, data| {
            if crate::row::row_is_v2(data) {
                if chain_error.is_some() {
                    return;
                }
                match rehydrate_for_raw_visit(schema, layout, heap, data) {
                    Ok(Some(v1)) => f(rid, &v1),
                    Ok(None) => {}
                    Err(error) => chain_error = Some(error),
                }
            } else {
                f(rid, data);
            }
        })?;
        match chain_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Zero-copy scan with early termination. The callback returns
    /// `ControlFlow::Break(())` to stop. Used by `Limit` fast paths. v2 rows
    /// are reassembled to v1 first (see [`Self::for_each_row_raw`]).
    pub fn try_for_each_row_raw<F>(&self, mut f: F) -> io::Result<()>
    where
        F: FnMut(RowId, &[u8]) -> std::ops::ControlFlow<()>,
    {
        use std::ops::ControlFlow;
        let schema = &self.schema;
        let layout = &self.row_layout;
        let heap = &self.heap;
        let mut chain_error: Option<io::Error> = None;
        heap.try_for_each_row(|rid, data| {
            if crate::row::row_is_v2(data) {
                match rehydrate_for_raw_visit(schema, layout, heap, data) {
                    Ok(Some(v1)) => f(rid, &v1),
                    Ok(None) => ControlFlow::Continue(()),
                    Err(error) => {
                        chain_error = Some(error);
                        ControlFlow::Break(())
                    }
                }
            } else {
                f(rid, data)
            }
        })?;
        match chain_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Walk every live slot's raw on-disk bytes, with early termination.
    ///
    /// Unlike [`Self::try_for_each_row_raw`], this does not rehydrate a v2 row
    /// and does not skip one. v2 bytes stay v2. A spilled column is an
    /// [`OverflowStub`] inside those bytes ([`crate::row::raw_stub`]); the
    /// caller fetches it with [`OnDiskSlot::read_overflow`], which borrows the
    /// heap for the duration of the callback. Fixed columns and inline var
    /// columns have no stub.
    pub fn try_for_each_on_disk_row<F>(&self, mut f: F) -> io::Result<()>
    where
        F: FnMut(RowId, OnDiskSlot<'_>) -> std::ops::ControlFlow<()>,
    {
        let heap = &self.heap;
        heap.try_for_each_row(|rid, data| f(rid, OnDiskSlot { bytes: data, heap }))
    }

    /// Point lookup through the index on `col_name`.
    ///
    /// `Ok(None)` when the column has no index or no row carries `key`. On a
    /// non-unique index this is the first match; [`Self::index_lookup_all`]
    /// returns every matching [`RowId`].
    pub fn index_lookup(&self, col_name: &str, key: &Value) -> io::Result<Option<(RowId, Row)>> {
        let Some(entry) = self.indexed_cols.iter().find(|c| c.col_name == col_name) else {
            return Ok(None);
        };
        let rid = if entry.unique {
            if entry.is_int {
                if let Value::Int(i) = key {
                    entry.btree.lookup_int(*i)
                } else {
                    entry.btree.lookup(key)
                }
            } else {
                entry.btree.lookup(key)
            }
        } else {
            // Non-unique: return the first match (for backwards compat).
            entry
                .btree
                .lookup_prefix(&entry.composite_value(&self.schema, key))
                .first()
                .copied()
        };
        let Some(rid) = rid else {
            return Ok(None);
        };
        Ok(self.get(rid)?.map(|row| (rid, row)))
    }

    /// Look up ALL matching rows for a column value. For unique indexes
    /// this returns 0 or 1 results. For non-unique indexes this returns
    /// all rows whose indexed column equals `key`.
    pub fn index_lookup_all(&self, col_name: &str, key: &Value) -> Vec<RowId> {
        let entry = match self.indexed_cols.iter().find(|c| c.col_name == col_name) {
            Some(e) => e,
            None => return Vec::new(),
        };
        if entry.unique {
            let rid = if entry.is_int {
                if let Value::Int(i) = key {
                    entry.btree.lookup_int(*i)
                } else {
                    entry.btree.lookup(key)
                }
            } else {
                entry.btree.lookup(key)
            };
            match rid {
                Some(rid) => vec![rid],
                None => Vec::new(),
            }
        } else {
            entry
                .btree
                .lookup_prefix(&entry.composite_value(&self.schema, key))
        }
    }

    /// Resolve an indexed column's slot inside `indexed_cols` along with its
    /// `(unique, is_int)` metadata for generation-guarded O(1) point reads.
    pub fn indexed_col_slot(&self, col_name: &str) -> Option<(usize, bool, bool)> {
        self.indexed_cols
            .iter()
            .enumerate()
            .find(|(_, c)| c.col_name == col_name)
            .map(|(slot, c)| (slot, c.unique, c.is_int))
    }

    /// Generation-guarded O(1) unique integer point lookup by pre-resolved
    /// `indexed_cols` slot.
    #[inline]
    pub fn index_lookup_unique_int_by_slot(&self, slot: usize, key: i64) -> Option<RowId> {
        self.indexed_cols
            .get(slot)
            .and_then(|entry| entry.btree.lookup_int(key))
    }

    /// Generation-guarded O(1) unique point lookup by pre-resolved slot.
    #[inline]
    pub fn index_lookup_unique_by_slot(&self, slot: usize, key: &Value) -> Option<RowId> {
        let entry = self.indexed_cols.get(slot)?;
        if entry.is_int {
            if let Value::Int(i) = key {
                return entry.btree.lookup_int(*i);
            }
        }
        entry.btree.lookup(key)
    }

    /// Generation-guarded O(1) multi-row lookup by pre-resolved slot.
    #[inline]
    pub fn index_lookup_all_by_slot(&self, slot: usize, key: &Value) -> Vec<RowId> {
        let Some(entry) = self.indexed_cols.get(slot) else {
            return Vec::new();
        };
        if entry.unique {
            match self.index_lookup_unique_by_slot(slot, key) {
                Some(rid) => vec![rid],
                None => Vec::new(),
            }
        } else {
            entry
                .btree
                .lookup_prefix(&entry.composite_value(&self.schema, key))
        }
    }

    /// Bounded skew check for a non-unique indexed column slot: returns `true`
    /// when `key` is estimated to match more than half of the indexed rows.
    #[inline]
    pub fn index_is_hot_by_slot(&self, slot: usize, key: &Value) -> bool {
        let Some(entry) = self.indexed_cols.get(slot) else {
            return false;
        };
        if entry.unique || key.is_empty() {
            return false;
        }
        let stats = entry.btree.stats();
        let est = entry.btree.estimate_prefix(
            &entry.composite_value(&self.schema, key),
            crate::btree::DEFAULT_ESTIMATE_WALK_CAP,
        );
        est.estimated_rows > stats.total_entries / 2
    }

    /// Check if an index on the given column is unique.
    pub fn is_index_unique(&self, col_name: &str) -> Option<bool> {
        self.indexed_cols
            .iter()
            .find(|c| c.col_name == col_name)
            .map(|c| c.unique)
    }

    /// Create a non-unique secondary index on a column. Duplicate column
    /// values are supported via composite keys (column_value, RowId).
    pub fn create_index(&mut self, col_name: &str, data_dir: &Path) -> io::Result<()> {
        self.create_index_with_unique(col_name, data_dir, false)
    }

    /// Create an index on a column with an explicit uniqueness flag.
    /// `unique = true` creates a traditional unique index where duplicate
    /// key inserts overwrite (suitable for primary keys). `unique = false`
    /// creates a non-unique secondary index using composite keys.
    pub fn create_index_with_unique(
        &mut self,
        col_name: &str,
        data_dir: &Path,
        unique: bool,
    ) -> io::Result<()> {
        let col_idx = self
            .schema
            .column_index(col_name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "column not found"))?;

        // Mission C Phase 17: if this column already has an index,
        // no-op (matches the prior map.insert semantics of silently
        // replacing a duplicate, minus the wasted work).
        if self.indexed_cols.iter().any(|c| c.col_idx == col_idx) {
            return Ok(());
        }

        let idx_path = data_dir.join(format!("{}_{}.idx", self.schema.table_name, col_name));
        // Non-unique indexes use v3 NUL-escaped composite Str keys even when the
        // table is empty; unique indexes stay v1.
        let mut btree = if unique {
            BTree::create(&idx_path)?
        } else {
            BTree::create_non_unique(&idx_path)?
        };

        // Build index from existing data.
        for item in self.scan() {
            let (rid, row) = item?;
            if !row[col_idx].is_empty() {
                if unique {
                    btree.insert(row[col_idx].clone(), rid);
                } else {
                    btree.insert_non_unique(row[col_idx].clone(), rid);
                }
            }
        }

        // Mission 3: persist the freshly-built index so it survives a
        // restart. `BTree::create` stashed the path inside the tree, so
        // `save()` writes to the right place. Subsequent inserts / updates
        // / deletes will re-save after each mutation (see `save_if_touched`).
        btree.save()?;

        // Mission C Phase 17: store the btree inline alongside the
        // cached col_idx / col_name / is_int metadata — single tight
        // entry per index, walked directly by the hot write paths.
        let is_int = self.schema.columns[col_idx].type_id == TypeId::Int;
        self.indexed_cols.push(IndexedCol {
            col_idx,
            col_name: col_name.to_string(),
            is_int,
            unique,
            btree,
        });
        Ok(())
    }
}

#[cfg(test)]
mod projected_tests {
    use super::*;

    fn projected_table() -> (tempfile::TempDir, Table, RowId, Vec<Value>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let schema = Schema {
            table_name: "Projected".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    type_id: TypeId::Int,
                    required: true,
                    position: 0,
                },
                ColumnDef {
                    name: "document".into(),
                    type_id: TypeId::Json,
                    required: true,
                    position: 1,
                },
                ColumnDef {
                    name: "payload".into(),
                    type_id: TypeId::Bytes,
                    required: true,
                    position: 2,
                },
            ],
        };
        let mut table = Table::create(schema, dir.path()).expect("create table");
        let json_text = format!(r#"{{"payload":"{}"}}"#, "j".repeat(9_000));
        let json = crate::pj1::parse_json_text(&json_text).expect("valid JSON");
        let row = vec![
            Value::Int(7),
            Value::Json(json.into_boxed_slice()),
            Value::Bytes(vec![0xA5; 9_000]),
        ];
        let rid = table.insert(&row).expect("insert spilled row");
        let raw = table.heap.get(rid).expect("read row").expect("raw row");
        assert!(crate::row::row_is_v2(&raw));
        assert!(
            crate::row::raw_stub(&table.schema, table.row_layout(), &raw, 1)
                .unwrap()
                .is_some()
        );
        assert!(
            crate::row::raw_stub(&table.schema, table.row_layout(), &raw, 2)
                .unwrap()
                .is_some()
        );
        (dir, table, rid, row)
    }

    #[test]
    fn projected_read_preserves_order_duplicates_and_spilled_values() {
        let (_dir, table, rid, row) = projected_table();
        let projected = table
            .get_projected(rid, &[2, 0, 1, 2])
            .expect("projected read")
            .expect("row exists");
        assert_eq!(
            projected,
            vec![
                row[2].clone(),
                row[0].clone(),
                row[1].clone(),
                row[2].clone()
            ]
        );
        assert_eq!(
            table.get_projected(rid, &[]).expect("empty projection"),
            Some(Vec::new())
        );
        assert_eq!(
            table
                .get_projected(
                    RowId {
                        page_id: u32::MAX,
                        slot_index: u16::MAX,
                    },
                    &[0],
                )
                .expect("missing RID"),
            None
        );
        assert!(table.get_projected(rid, &[3]).is_err());
    }

    #[test]
    fn try_for_each_on_disk_row_keeps_spilled_stubs() {
        let (_dir, table, rid, row) = projected_table();
        let Value::Bytes(payload) = &row[2] else {
            panic!("payload column is bytes");
        };
        let schema = table.schema().clone();
        let layout = RowLayout::new(&schema);
        let mut saw = false;
        table
            .try_for_each_on_disk_row(|got, slot| {
                if got == rid {
                    saw = true;
                    let bytes = slot.bytes();
                    assert!(crate::row::row_is_v2(bytes));
                    assert!(
                        bytes.len() < payload.len(),
                        "v2 slot must stay a stub, not a rehydrated row"
                    );
                    let stub = crate::row::raw_stub(&schema, &layout, bytes, 2)
                        .unwrap()
                        .expect("payload stub");
                    let fetched = slot.read_overflow(&stub).expect("chain");
                    assert_eq!(fetched, *payload);
                }
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
        assert!(saw, "the spilled row must be visited, not skipped");
    }

    #[test]
    fn projected_read_ignores_unselected_corrupt_spill() {
        let (_dir, mut table, rid, row) = projected_table();
        let raw = table.heap.get(rid).expect("read row").expect("raw row");
        let document_stub = crate::row::raw_stub(&table.schema, table.row_layout(), &raw, 1)
            .unwrap()
            .expect("document stub");
        table
            .heap
            .write_overflow_page(document_stub.first_page, OVERFLOW_CHAIN_END, b"corrupt", 0)
            .expect("corrupt selected chain deterministically");

        let healthy_projection = table
            .get_projected(rid, &[0, 2])
            .expect("unselected corruption must be untouched")
            .expect("row exists");
        assert_eq!(healthy_projection, vec![row[0].clone(), row[2].clone()]);

        let error = table
            .get_projected(rid, &[1])
            .expect_err("selected corrupt chain must fail");
        assert!(error.to_string().contains("overflow value length"));
    }

    fn inline_projected_row(id: i64, payload: &[u8]) -> Vec<Value> {
        let json = crate::pj1::parse_json_text(r#"{"ok":true}"#).expect("valid JSON");
        vec![
            Value::Int(id),
            Value::Json(json.into_boxed_slice()),
            Value::Bytes(payload.to_vec()),
        ]
    }

    #[test]
    fn get_many_projected_keeps_order_and_skips_unselected_spills() {
        let (_dir, mut table, spilled_rid, spilled_row) = projected_table();
        let short_row = inline_projected_row(3, b"ok");
        let other_row = inline_projected_row(9, b"zz");
        let short_rid = table.insert(&short_row).expect("short row");
        let other_rid = table.insert(&other_row).expect("other row");
        let missing = RowId {
            page_id: u32::MAX,
            slot_index: u16::MAX,
        };
        let short_raw = table
            .heap
            .get(short_rid)
            .expect("short row bytes")
            .expect("short row present");
        assert!(
            crate::row::raw_stub(&table.schema, table.row_layout(), &short_raw, 2)
                .unwrap()
                .is_none(),
            "the short payload must stay inline"
        );

        let rids = [other_rid, spilled_rid, missing, short_rid];
        let ids = table
            .get_many_projected(&rids, &[0], 16)
            .expect("id projection");
        assert_eq!(
            ids,
            vec![
                Some(vec![other_row[0].clone()]),
                Some(vec![spilled_row[0].clone()]),
                None,
                Some(vec![short_row[0].clone()]),
            ]
        );

        let payloads = table
            .get_many_projected(&[spilled_rid, short_rid], &[2], 16)
            .expect("payload projection");
        assert_eq!(
            payloads,
            vec![
                Some(vec![spilled_row[2].clone()]),
                Some(vec![short_row[2].clone()]),
            ]
        );

        let duplicate_columns = [2, 0, 1, 2];
        assert_eq!(
            table
                .get_many_projected(&[spilled_rid, missing, short_rid], &duplicate_columns, 16)
                .expect("duplicate columns"),
            vec![
                table
                    .get_projected(spilled_rid, &duplicate_columns)
                    .expect("projected spilled"),
                None,
                table
                    .get_projected(short_rid, &duplicate_columns)
                    .expect("projected short"),
            ]
        );
        assert!(table.get_many_projected(&[missing], &[3], 16).is_err());

        let raw = table
            .heap
            .get(spilled_rid)
            .expect("read row")
            .expect("raw row");
        let payload_stub = crate::row::raw_stub(&table.schema, table.row_layout(), &raw, 2)
            .unwrap()
            .expect("payload stub");
        table
            .heap
            .write_overflow_page(payload_stub.first_page, OVERFLOW_CHAIN_END, b"corrupt", 0)
            .expect("corrupt unselected chain");

        assert_eq!(
            table
                .get_many_projected(&rids, &[0], 16)
                .expect("unselected corruption must be unread"),
            ids
        );
        let error = table
            .get_many_projected(&[short_rid, spilled_rid], &[2], 16)
            .expect_err("selected corrupt chain must fail the batch");
        assert!(error.to_string().contains("overflow value length"));
        assert!(
            table.get_many(&[spilled_rid], 16).is_err(),
            "full-row get_many still reassembles every chain"
        );
    }
}

#[cfg(test)]
mod nul_migration_tests {
    use super::*;
    use crate::btree::{BTREE_VERSION, LEGACY_BTREE_VERSION};
    use crate::catalog::IndexedColMeta;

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
                    name: "name".into(),
                    type_id: TypeId::Str,
                    required: false,
                    position: 1,
                },
            ],
        }
    }

    fn row(id: i64, name: &str) -> Row {
        vec![Value::Int(id), Value::Str(name.into())]
    }

    /// Write an OLD-format (v1, unescaped bare-0x00 terminator) non-unique
    /// composite index file matching the given (value, rid) pairs. This is the
    /// pre-v0.16 on-disk shape that the migration path must never serve.
    fn write_old_format_index(path: &std::path::Path, pairs: &[(&str, RowId)]) {
        let mut bt = BTree::create(path).unwrap(); // v1, Raw
        let str_tag = Value::Str(String::new()).type_id() as u8;
        for (val, rid) in pairs {
            let mut buf = Vec::new();
            buf.push(str_tag);
            buf.extend_from_slice(val.as_bytes());
            buf.push(0); // OLD single bare terminator (the buggy encoding)
            let rid_bits = ((rid.page_id as u64) << 16) | rid.slot_index as u64;
            buf.extend_from_slice(&rid_bits.to_be_bytes());
            bt.insert(Value::Bytes(buf), *rid);
        }
        // Never touched insert_non_unique, so it stays v1.
        assert_eq!(bt.format_version(), LEGACY_BTREE_VERSION);
        bt.save_to(path).unwrap();
    }

    #[test]
    fn old_nonunique_index_rebuilt_to_v3_and_serves_correct_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut table = Table::create(schema(), dir.path()).unwrap();
        let r1 = table.insert(&row(1, "A")).unwrap();
        let r2 = table.insert(&row(2, "A\0")).unwrap();
        let r3 = table.insert(&row(3, "A")).unwrap();
        let r4 = table.insert(&row(4, "B")).unwrap();
        drop(table);

        let idx_path = dir.path().join("T_name.idx");
        write_old_format_index(&idx_path, &[("A", r1), ("A\0", r2), ("A", r3), ("B", r4)]);

        // The old file genuinely exhibits the bug it is meant to reproduce:
        // "A" over-matches the "A\0" row.
        {
            let mut old = BTree::load(&idx_path).unwrap();
            old.mark_composite();
            assert!(
                old.lookup_prefix(&Value::Str("A".into())).contains(&r2),
                "old-format file must exhibit the wrong-rows bug"
            );
        }

        // Reopen with the catalog claiming a non-unique index on "name".
        let metas = vec![IndexedColMeta {
            name: "name".into(),
            unique: false,
        }];
        let reopened = Table::open_with_indexes(schema(), dir.path(), &metas, &[]).unwrap();
        let idx = reopened.index("name").expect("index present");
        assert_eq!(
            idx.format_version(),
            BTREE_VERSION,
            "old non-unique index rebuilt to v3 on open"
        );

        let mut a = idx.lookup_prefix(&Value::Str("A".into()));
        a.sort_by_key(|r| (r.page_id, r.slot_index));
        let mut want = vec![r1, r3];
        want.sort_by_key(|r| (r.page_id, r.slot_index));
        assert_eq!(a, want, "\"A\" serves only its own rows after rebuild");
        assert_eq!(idx.lookup_prefix(&Value::Str("A\0".into())), vec![r2]);
        assert_eq!(idx.lookup_prefix(&Value::Str("B".into())), vec![r4]);

        // The rebuild was persisted (writable open), so the on-disk file is v3.
        assert_eq!(
            BTree::load(&idx_path).unwrap().format_version(),
            BTREE_VERSION,
            "rebuilt v3 index saved back to disk"
        );
    }

    #[test]
    fn old_unique_index_loads_without_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let mut table = Table::create(schema(), dir.path()).unwrap();
        table.insert(&row(1, "A")).unwrap();
        table.insert(&row(2, "B")).unwrap();
        // A real v1 unique index (unique indexes never used composite Str keys).
        table
            .create_index_with_unique("name", dir.path(), true)
            .unwrap();
        drop(table);

        let idx_path = dir.path().join("T_name.idx");
        assert_eq!(
            BTree::load(&idx_path).unwrap().format_version(),
            LEGACY_BTREE_VERSION,
            "unique index is v1 on disk"
        );

        let metas = vec![IndexedColMeta {
            name: "name".into(),
            unique: true,
        }];
        let reopened = Table::open_with_indexes(schema(), dir.path(), &metas, &[]).unwrap();
        let idx = reopened.index("name").expect("index present");
        assert_eq!(
            idx.format_version(),
            LEGACY_BTREE_VERSION,
            "unique index must NOT be rebuilt or version-bumped on open"
        );
        assert!(
            idx.lookup(&Value::Str("A".into())).is_some(),
            "unique index still serves its keys"
        );
        // File on disk still v1: untouched.
        assert_eq!(
            BTree::load(&idx_path).unwrap().format_version(),
            LEGACY_BTREE_VERSION,
            "unique index file unchanged on disk"
        );
    }
}
