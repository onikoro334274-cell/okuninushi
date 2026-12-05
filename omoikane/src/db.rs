//! The storage engine: an append-only, CRC-framed record log in a single
//! file, with the whole live data set mirrored in memory.
//!
//! File layout:
//! ```text
//!   [8-byte magic "OMOIKANE"]
//!   [record]*            record = [u32 payload_len][u32 crc32(payload)][payload]
//! ```
//! Record payloads start with a one-byte tag:
//!   1 = CreateTable { name, columns }
//!   2 = Insert      { table, rowid, values, attrs }
//!   3 = Update      { table, rowid, values, attrs }   (full-row replacement)
//!   4 = Delete      { table, rowid }                  (tombstone)
//!   5 = TableState  { table, next_rowid }             (written by compaction
//!                                                      so rowids are never
//!                                                      reused after the
//!                                                      highest row is deleted)
//!   6 = CreateIndex { table, column }                 (phase B)
//!   7 = DropIndex   { table, column }                 (phase B)
//!   8 = AddForeignKey { table, column, ref_table, ref_column } (phase B)
//!   9 = Patch       { table, rowid, [(col_idx, value)], Option<attrs> }
//!                                                     (phase B partial update)
//!  10 = Journal     { seq, ts_micros, table, rowid, op, before, after
//!                      [, flags] }   (phase C change journal; the
//!                      trailing flags byte is present in files
//!                      written since the performance phase — bit 0
//!                      marks a change made by an AI actor — and
//!                      defaults to 0 when absent)
//!  11 = BatchBegin  { batch_id }     (performance phase)
//!  12 = BatchCommit { batch_id }     (performance phase)
//!
//! Every mutation (tags 2/3/4/9) is written together with its Journal
//! record in a single append + fsync, so the journal can never diverge
//! from the data: either both records land or the torn tail is cut.
//!
//! A batch (see [`Db::batch`]) appends its records between a
//! BatchBegin and a BatchCommit record, again with a single fsync.
//! During replay, records inside a batch are buffered and applied
//! only when the matching BatchCommit is seen; an incomplete batch
//! (crash mid-commit) is discarded wholesale and the file is
//! truncated back to the BatchBegin, so a batch is atomic.
//!
//! The change journal is periodically *archived* out of the main
//! file into segment files next to it (`<file>.jrn-<seq>` for normal
//! entries, `<file>.jai-<seq>` for AI-actor entries; see
//! [`JournalConfig`]). Archival writes the segment files first
//! (fsync + rename) and only then rewrites the main file without
//! journal records, so a crash in between can only duplicate entries
//! (deduplicated by `seq` at open), never lose them. Segments whose
//! entries are all older than the configured retention are deleted
//! at open and after each archival.
//!
//! At open, records are replayed in order. The first record that is
//! truncated or fails its CRC check marks the end of the valid log: the
//! file is truncated there (crash recovery) and everything before it is
//! kept. Compaction archives the journal and rewrites the file with
//! only live data plus the schema extras (foreign keys, index
//! definitions), via a temp file + atomic rename.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::codec::{read_column, read_value, write_column, write_value, Reader, Writer};
use crate::crc::crc32;
use crate::error::{Error, Result};
use crate::json::{self, JsonValue};
use crate::query::{
    compile_condition, eval_compiled, order_cmp, run_query, CompiledCondition, Condition,
    Query, QueryRows, StatementResult,
};
use crate::ishikoridome;
use crate::sql::{self, SelectStmt, Statement};
use crate::value::{ColType, Column, Row, Value};

const MAGIC: &[u8; 8] = b"OMOIKANE";
/// Refuse to allocate for absurd record lengths seen during replay.
const MAX_RECORD_LEN: usize = 512 * 1024 * 1024;

const REC_CREATE_TABLE: u8 = 1;
const REC_INSERT: u8 = 2;
const REC_UPDATE: u8 = 3;
const REC_DELETE: u8 = 4;
const REC_TABLE_STATE: u8 = 5;
const REC_CREATE_INDEX: u8 = 6;
const REC_DROP_INDEX: u8 = 7;
const REC_ADD_FK: u8 = 8;
const REC_PATCH: u8 = 9;
const REC_JOURNAL: u8 = 10;
const REC_BATCH_BEGIN: u8 = 11;
const REC_BATCH_COMMIT: u8 = 12;

/// Magic of a journal segment file (see the module docs).
const SEGMENT_MAGIC: &[u8; 8] = b"OMOJRN01";
/// Journal flag bit: the change was made by an AI actor.
const JOURNAL_FLAG_AI: u8 = 1;

const OP_INSERT: u8 = 1;
const OP_UPDATE: u8 = 2;
const OP_DELETE: u8 = 3;

// ---- public auxiliary types ----

/// A declared foreign key: `table.column` must reference an existing
/// value of `ref_table.ref_column` (`ref_column` may be `"rowid"`).
/// Checked on insert/update of the child row, and deleting a still
/// referenced parent row is rejected (restrict semantics).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKey {
    pub column: String,
    pub ref_table: String,
    pub ref_column: String,
}

/// A partial update: replace only the listed columns, and optionally
/// replace the whole attrs document or merge a JSON object into it
/// (a merged key with JSON `null` removes that key). `attrs` and
/// `merge_attrs` are mutually exclusive.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Patch {
    pub set: Vec<(String, Value)>,
    pub attrs: Option<String>,
    pub merge_attrs: Option<String>,
}

impl Patch {
    pub fn new() -> Patch {
        Patch::default()
    }
    pub fn set(mut self, column: impl Into<String>, value: Value) -> Patch {
        self.set.push((column.into(), value));
        self
    }
    pub fn attrs(mut self, attrs: impl Into<String>) -> Patch {
        self.attrs = Some(attrs.into());
        self
    }
    pub fn merge_attrs(mut self, patch_json: impl Into<String>) -> Patch {
        self.merge_attrs = Some(patch_json.into());
        self
    }
}

/// The kind of change a journal entry describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalOp {
    Insert,
    Update,
    Delete,
}

/// One entry of the change journal: a single row mutation with the
/// row's state before and after (`before` is `None` for inserts,
/// `after` is `None` for deletes). Entries have a global, monotonically
/// increasing `seq` (starting at 1) and a wall-clock timestamp.
/// `ai` marks changes made by an AI actor (see
/// [`Db::set_journal_ai`]); entries written before the performance
/// phase have no marker and read back as `false`.
#[derive(Clone, Debug, PartialEq)]
pub struct JournalEntry {
    pub seq: u64,
    pub ts_micros: i64,
    pub table: String,
    pub rowid: u64,
    pub op: JournalOp,
    pub before: Option<Row>,
    pub after: Option<Row>,
    pub ai: bool,
}

/// How long archived journal entries are kept. The retention is
/// applied per journal segment: a segment file is deleted once
/// *every* entry in it is older than the retention of its class
/// (normal vs. AI-actor entries are configured separately).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retention {
    /// Keep entries for this many days (counted from each entry's
    /// timestamp). `Days(0)` expires everything already archived.
    Days(u32),
    /// Never delete archived entries.
    Forever,
}

/// Change-journal storage settings (see the module docs for the
/// segment/archive design).
#[derive(Clone, Debug)]
pub struct JournalConfig {
    /// Retention for entries not marked as AI-actor changes.
    /// Default: 90 days.
    pub normal_retention: Retention,
    /// Retention for entries marked as AI-actor changes.
    /// Default: 180 days.
    pub ai_retention: Retention,
    /// Approximate maximum size of one journal segment file, and the
    /// threshold of journal bytes resident in the main file that
    /// triggers an archival pass. Default: 16 MiB.
    pub segment_max_bytes: u64,
}

impl Default for JournalConfig {
    fn default() -> JournalConfig {
        JournalConfig {
            normal_retention: Retention::Days(90),
            ai_retention: Retention::Days(180),
            segment_max_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Database open-time configuration. `Db::open` uses the defaults.
#[derive(Clone, Debug, Default)]
pub struct DbConfig {
    pub journal: JournalConfig,
}

/// One archived journal segment file, as reported by
/// [`Db::journal_info`].
#[derive(Clone, Debug)]
pub struct JournalSegmentInfo {
    /// True for the AI-actor series (`.jai-` files), false for the
    /// normal series (`.jrn-` files).
    pub ai: bool,
    pub first_seq: u64,
    pub last_seq: u64,
    pub path: PathBuf,
}

/// A snapshot of the change journal's storage state.
#[derive(Clone, Debug)]
pub struct JournalInfo {
    /// Entries currently retained (in memory).
    pub entries: usize,
    /// Journal bytes still resident in the main database file
    /// (not yet archived into segments).
    pub resident_bytes: u64,
    pub segments: Vec<JournalSegmentInfo>,
}

/// Metadata of one archived journal segment (in-memory mirror of a
/// segment file on disk).
#[derive(Clone, Debug)]
pub(crate) struct SegmentMeta {
    pub ai: bool,
    pub first_seq: u64,
    pub last_seq: u64,
    pub max_ts: i64,
    pub path: PathBuf,
}

// ---- in-memory state ----

#[derive(Clone)]
pub(crate) struct RowData {
    pub values: Vec<Value>,
    pub attrs: String,
}

/// An orderable key for secondary indexes. Values of one index are
/// homogeneous (the column type is fixed), so the variant order never
/// matters in practice; Floats use the standard ordered-bits mapping.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IndexKey {
    Bool(bool),
    Int(i64),
    Timestamp(i64),
    Float(u64),
    Text(String),
}

pub(crate) fn index_key_of(v: &Value) -> Option<IndexKey> {
    match v {
        Value::Bool(b) => Some(IndexKey::Bool(*b)),
        Value::Int(i) => Some(IndexKey::Int(*i)),
        Value::Timestamp(t) => Some(IndexKey::Timestamp(*t)),
        Value::Float(x) => {
            let bits = x.to_bits();
            let ordered = if bits & (1 << 63) != 0 {
                !bits
            } else {
                bits | (1 << 63)
            };
            Some(IndexKey::Float(ordered))
        }
        Value::Text(s) => Some(IndexKey::Text(s.clone())),
        Value::Null | Value::Json(_) | Value::Vector(_) => None,
    }
}

pub(crate) struct Table {
    pub columns: Vec<Column>,
    pub rows: BTreeMap<u64, RowData>,
    pub next_rowid: u64,
    /// Column names that carry a secondary index (definitions are
    /// persisted; contents are rebuilt at open and kept in sync).
    pub index_defs: BTreeSet<String>,
    /// Index contents by column name: key -> rowids.
    pub indexes: BTreeMap<String, BTreeMap<IndexKey, BTreeSet<u64>>>,
    pub fks: Vec<ForeignKey>,
    /// Full-text inverted index (derived data, built lazily on the
    /// first search of this table and kept in sync afterwards; never
    /// persisted — see `search.rs`).
    pub fts: Option<ishikoridome::FtsIndex>,
}

impl Table {
    fn new(columns: Vec<Column>) -> Table {
        Table {
            columns,
            rows: BTreeMap::new(),
            next_rowid: 1,
            index_defs: BTreeSet::new(),
            indexes: BTreeMap::new(),
            fks: Vec::new(),
            fts: None,
        }
    }

    pub(crate) fn col_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    fn index_add(&mut self, rowid: u64, data: &RowData) {
        for col in self.index_defs.iter() {
            let idx = match self.col_index(col) {
                Some(i) => i,
                None => continue,
            };
            if let Some(key) = index_key_of(&data.values[idx]) {
                self.indexes
                    .entry(col.clone())
                    .or_default()
                    .entry(key)
                    .or_default()
                    .insert(rowid);
            }
        }
    }

    fn index_remove(&mut self, rowid: u64, data: &RowData) {
        for col in self.index_defs.iter() {
            let idx = match self.col_index(col) {
                Some(i) => i,
                None => continue,
            };
            if let Some(key) = index_key_of(&data.values[idx]) {
                if let Some(map) = self.indexes.get_mut(col) {
                    if let Some(set) = map.get_mut(&key) {
                        set.remove(&rowid);
                        if set.is_empty() {
                            map.remove(&key);
                        }
                    }
                }
            }
        }
    }

    fn rebuild_indexes(&mut self) {
        self.indexes.clear();
        // Collect (definition, key, rowid) first and insert in a
        // second pass: borrowing the rows while mutating the index
        // map is impossible, but cloning every whole row (all
        // values + attrs) just for the few indexed columns was the
        // old workaround. Only the index keys themselves are copied
        // now — a Text key has to be owned by the map anyway.
        let defs: Vec<(String, usize)> = self
            .index_defs
            .iter()
            .filter_map(|col| self.col_index(col).map(|i| (col.clone(), i)))
            .collect();
        if defs.is_empty() {
            return;
        }
        let mut entries: Vec<(usize, IndexKey, u64)> = Vec::new();
        for (rowid, data) in self.rows.iter() {
            for (pos, (_, ci)) in defs.iter().enumerate() {
                if let Some(key) = index_key_of(&data.values[*ci]) {
                    entries.push((pos, key, *rowid));
                }
            }
        }
        for (pos, key, rowid) in entries {
            self.indexes
                .entry(defs[pos].0.clone())
                .or_default()
                .entry(key)
                .or_default()
                .insert(rowid);
        }
    }

    /// If the condition contains a comparison on an indexed column,
    /// return the candidate rowids for it (the caller still applies
    /// the full condition). Only a top-level comparison or a direct
    /// child of a top-level AND is considered.
    pub(crate) fn index_candidates(&self, cc: &CompiledCondition) -> Option<BTreeSet<u64>> {
        match cc {
            CompiledCondition::Cmp { .. } => self.candidates_for_cmp(cc),
            CompiledCondition::And(items) => {
                items.iter().find_map(|c| self.candidates_for_cmp(c))
            }
            _ => None,
        }
    }

    fn candidates_for_cmp(&self, cc: &CompiledCondition) -> Option<BTreeSet<u64>> {
        use crate::query::CmpOp;
        let (field, op, value) = match cc {
            CompiledCondition::Cmp { field, op, value } => (field, op, value),
            _ => return None,
        };
        let idx = match field {
            crate::query::FieldRef::Col(i) => *i,
            _ => return None,
        };
        let col_name = &self.columns[idx].name;
        if !self.index_defs.contains(col_name) {
            return None;
        }
        let key = index_key_of(value)?;
        let map = self.indexes.get(col_name)?;
        let mut out = BTreeSet::new();
        match op {
            CmpOp::Eq => {
                if let Some(set) = map.get(&key) {
                    out.extend(set.iter().copied());
                }
            }
            CmpOp::Lt => {
                for (_, set) in map.range(..key) {
                    out.extend(set.iter().copied());
                }
            }
            CmpOp::Le => {
                for (_, set) in map.range(..=key) {
                    out.extend(set.iter().copied());
                }
            }
            CmpOp::Gt => {
                for (_, set) in map.range((Bound::Excluded(key), Bound::Unbounded)) {
                    out.extend(set.iter().copied());
                }
            }
            CmpOp::Ge => {
                for (_, set) in map.range(key..) {
                    out.extend(set.iter().copied());
                }
            }
            CmpOp::Ne => return None,
        }
        Some(out)
    }
}

struct Inner {
    tables: BTreeMap<String, Table>,
    journal: Vec<JournalEntry>,
    next_seq: u64,
    file: File,
    /// Archived journal segments on disk (mirrors of segment files).
    journal_segments: Vec<SegmentMeta>,
    /// Framed bytes of journal records physically present in the main
    /// file (entries not yet archived, plus possible duplicates of
    /// already-archived entries after a crash mid-archival).
    journal_resident_bytes: u64,
    /// Actor marker applied to journal entries written from now on
    /// (see `Db::set_journal_ai`).
    journal_ai: bool,
    /// Next batch id (in-memory only; replay pairing of begin/commit
    /// records is structural, the id is informational).
    next_batch_id: u64,
}

/// An open Omoikane database. Cheap to share between threads (`Arc<Db>`);
/// reads run concurrently, writes are serialized by an internal lock.
pub struct Db {
    path: PathBuf,
    config: DbConfig,
    inner: RwLock<Inner>,
}

impl Db {
    /// Open (or create) the database file at `path` with the default
    /// configuration.
    ///
    /// An existing file is replayed; a torn/corrupt tail is truncated
    /// away and the intact prefix is recovered.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Db> {
        Db::open_with_config(path, DbConfig::default())
    }

    /// Open (or create) the database file at `path` with an explicit
    /// configuration (journal retention and segment sizing).
    ///
    /// Besides replaying the main file, this loads any journal
    /// segment files next to it (deduplicating entries by `seq`) and
    /// deletes segments that have fully expired under the configured
    /// retention.
    pub fn open_with_config<P: AsRef<Path>>(path: P, config: DbConfig) -> Result<Db> {
        let path = path.as_ref().to_path_buf();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)?;
        let file_len = file.metadata()?.len();

        let mut tables: BTreeMap<String, Table> = BTreeMap::new();
        let mut journal: Vec<JournalEntry> = Vec::new();
        let mut next_seq: u64 = 1;
        let mut resident_bytes: u64 = 0;
        if file_len == 0 {
            file.write_all(MAGIC)?;
            file.sync_all()?;
        } else {
            let valid_len = replay(
                &mut file,
                &mut tables,
                &mut journal,
                &mut next_seq,
                &mut resident_bytes,
            )?;
            if valid_len == 0 {
                // Only a partial header was present (crash during the
                // very first write): start over with a clean header.
                file.set_len(0)?;
                file.seek(SeekFrom::Start(0))?;
                file.write_all(MAGIC)?;
                file.sync_all()?;
                resident_bytes = 0;
            } else if valid_len < file_len {
                // Drop the torn tail so later appends start clean.
                file.set_len(valid_len)?;
            }
        }
        file.seek(SeekFrom::End(0))?;
        for t in tables.values_mut() {
            t.rebuild_indexes();
        }
        // Merge archived journal segments (they win over main-file
        // copies of the same seq: a crash mid-archival can leave an
        // entry in both places).
        let segments = load_segments(&path, &mut journal, &mut next_seq);
        let db = Db {
            path,
            config,
            inner: RwLock::new(Inner {
                tables,
                journal,
                next_seq,
                file,
                journal_segments: segments,
                journal_resident_bytes: resident_bytes,
                journal_ai: false,
                next_batch_id: 1,
            }),
        };
        // Retention applies from the moment the database is opened.
        {
            let mut inner = db.inner.write().unwrap();
            db.prune_journal(&mut inner);
        }
        Ok(db)
    }

    /// Create a new table. `columns` must be non-empty, with unique,
    /// non-empty names; `Vector` dimensions must be positive.
    pub fn create_table(&self, name: &str, columns: Vec<Column>) -> Result<()> {
        validate_schema(name, &columns)?;
        let mut inner = self.inner.write().unwrap();
        if inner.tables.contains_key(name) {
            return Err(Error::TableExists(name.to_string()));
        }
        let payload = encode_create_table(name, &columns);
        append_records(&mut inner.file, &[payload])?;
        inner.tables.insert(name.to_string(), Table::new(columns));
        Ok(())
    }

    /// Names of all tables, in sorted order.
    pub fn table_names(&self) -> Vec<String> {
        let inner = self.inner.read().unwrap();
        inner.tables.keys().cloned().collect()
    }

    /// The column definitions of a table, or `None` if it does not exist.
    pub fn schema(&self, table: &str) -> Option<Vec<Column>> {
        let inner = self.inner.read().unwrap();
        inner.tables.get(table).map(|t| t.columns.clone())
    }

    /// Insert a row and return its auto-assigned rowid.
    ///
    /// `values` must line up with the table's columns (count and type;
    /// `Value::Null` is accepted for any column). `attrs` is raw JSON
    /// text for the schema-less extension attributes (use `"{}"` for
    /// none). Declared foreign keys are validated.
    pub fn insert(&self, table: &str, values: Vec<Value>, attrs: &str) -> Result<u64> {
        let mut inner = self.inner.write().unwrap();
        let r = do_insert(&mut inner, &mut Sink::Direct, table, values, attrs);
        if r.is_ok() {
            self.maybe_archive(&mut inner);
        }
        r
    }

    /// Fetch one row by primary key. `Ok(None)` if the row is gone.
    pub fn get(&self, table: &str, rowid: u64) -> Result<Option<Row>> {
        let inner = self.inner.read().unwrap();
        let t = inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        Ok(t.rows.get(&rowid).map(|d| Row {
            rowid,
            values: d.values.clone(),
            attrs: d.attrs.clone(),
        }))
    }

    /// Replace a whole row (values and attrs). Returns `Ok(false)` if
    /// the row does not exist (nothing is written in that case).
    pub fn update(&self, table: &str, rowid: u64, values: Vec<Value>, attrs: &str) -> Result<bool> {
        let mut inner = self.inner.write().unwrap();
        let r = do_update_full(&mut inner, &mut Sink::Direct, table, rowid, values, attrs);
        if r.is_ok() {
            self.maybe_archive(&mut inner);
        }
        r
    }

    /// Apply a partial update: only the listed columns (and optionally
    /// the attrs) change; everything else keeps its current value.
    /// Returns `Ok(false)` if the row does not exist.
    pub fn update_partial(&self, table: &str, rowid: u64, patch: &Patch) -> Result<bool> {
        let mut inner = self.inner.write().unwrap();
        let r = do_patch(&mut inner, &mut Sink::Direct, table, rowid, patch);
        if r.is_ok() {
            self.maybe_archive(&mut inner);
        }
        r
    }

    /// Delete a row (appends a tombstone). Returns `Ok(false)` if the
    /// row does not exist. Deleting a row that is still referenced by
    /// a foreign key is rejected.
    pub fn delete(&self, table: &str, rowid: u64) -> Result<bool> {
        let mut inner = self.inner.write().unwrap();
        let r = do_delete(&mut inner, &mut Sink::Direct, table, rowid);
        if r.is_ok() {
            self.maybe_archive(&mut inner);
        }
        r
    }

    /// Run a group of row mutations as one atomic batch: all of the
    /// batch's records are appended together (between begin/commit
    /// records) with a single fsync, and replay applies them only if
    /// the commit record is present — a crash mid-commit discards the
    /// whole batch, so durability is unchanged while the fsync cost
    /// is paid once per logical operation instead of once per row.
    ///
    /// Inside the closure, mutations apply to the in-memory state
    /// immediately (reads through the [`Batch`] see them), and the
    /// journal entries are recorded as usual. If the closure returns
    /// an error, or the final append fails, every in-memory change is
    /// rolled back and nothing is written.
    ///
    /// Schema changes (create_table, indexes, foreign keys) are not
    /// part of the batch API; only row mutations are.
    pub fn batch<T>(&self, f: impl FnOnce(&mut Batch) -> Result<T>) -> Result<T> {
        let mut inner = self.inner.write().unwrap();
        let mut b = Batch::new(&mut inner);
        let r = f(&mut b);
        match r {
            Ok(v) => {
                b.commit()?;
                self.maybe_archive(&mut inner);
                Ok(v)
            }
            // Dropping `b` rolls the in-memory state back.
            Err(e) => Err(e),
        }
    }

    /// Mark subsequent journal entries as made by an AI actor (or
    /// clear the mark with `false`). The application sets this from
    /// the authenticated user of the request being served; the flag
    /// is read when each mutation's journal entry is created. The
    /// mark decides which retention/segment series an entry belongs
    /// to; it has no effect on the data itself.
    pub fn set_journal_ai(&self, ai: bool) {
        let mut inner = self.inner.write().unwrap();
        inner.journal_ai = ai;
    }

    /// Whether the AI-actor journal mark is currently set.
    pub fn journal_ai(&self) -> bool {
        let inner = self.inner.read().unwrap();
        inner.journal_ai
    }

    /// All live rows of a table, in ascending rowid order.
    pub fn scan(&self, table: &str) -> Result<Vec<Row>> {
        let inner = self.inner.read().unwrap();
        let t = inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        Ok(t.rows
            .iter()
            .map(|(rowid, d)| Row {
                rowid: *rowid,
                values: d.values.clone(),
                attrs: d.attrs.clone(),
            })
            .collect())
    }

    /// Number of live rows in a table.
    pub fn row_count(&self, table: &str) -> Result<usize> {
        let inner = self.inner.read().unwrap();
        let t = inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        Ok(t.rows.len())
    }

    // ---- phase B: indexes and foreign keys ----

    /// Create a secondary index on a column. The definition is
    /// persisted in the log; contents live in memory and are rebuilt
    /// at open. Creating an existing index is a no-op. `rowid`,
    /// `attrs`, and `Json`/`Vector` columns cannot be indexed.
    pub fn create_index(&self, table: &str, column: &str) -> Result<()> {
        let mut inner = self.inner.write().unwrap();
        {
            let t = inner
                .tables
                .get(table)
                .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
            let idx = t
                .col_index(column)
                .ok_or_else(|| Error::Query(format!("unknown column: {column}")))?;
            match t.columns[idx].ty {
                ColType::Json | ColType::Vector(_) => {
                    return Err(Error::Query(format!(
                        "column {column} of type {} cannot be indexed",
                        t.columns[idx].ty.name()
                    )))
                }
                _ => {}
            }
            if t.index_defs.contains(column) {
                return Ok(());
            }
        }
        let payload = encode_def_record(REC_CREATE_INDEX, table, column);
        append_records(&mut inner.file, &[payload])?;
        let t = inner.tables.get_mut(table).unwrap();
        t.index_defs.insert(column.to_string());
        t.rebuild_indexes();
        Ok(())
    }

    /// Drop a secondary index. Returns `Ok(false)` if there was none.
    pub fn drop_index(&self, table: &str, column: &str) -> Result<bool> {
        let mut inner = self.inner.write().unwrap();
        {
            let t = inner
                .tables
                .get(table)
                .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
            if !t.index_defs.contains(column) {
                return Ok(false);
            }
        }
        let payload = encode_def_record(REC_DROP_INDEX, table, column);
        append_records(&mut inner.file, &[payload])?;
        let t = inner.tables.get_mut(table).unwrap();
        t.index_defs.remove(column);
        t.indexes.remove(column);
        Ok(true)
    }

    /// Column names carrying a secondary index on this table.
    pub fn indexes(&self, table: &str) -> Result<Vec<String>> {
        let inner = self.inner.read().unwrap();
        let t = inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        Ok(t.index_defs.iter().cloned().collect())
    }

    /// Declare a foreign key: values of `table.column` must exist in
    /// `ref_table.ref_column` (which may be `"rowid"`). Existing rows
    /// are validated immediately; the declaration is persisted.
    pub fn add_foreign_key(
        &self,
        table: &str,
        column: &str,
        ref_table: &str,
        ref_column: &str,
    ) -> Result<()> {
        let mut inner = self.inner.write().unwrap();
        {
            let t = inner
                .tables
                .get(table)
                .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
            if t.col_index(column).is_none() {
                return Err(Error::Query(format!("unknown column: {column}")));
            }
            if t.fks.iter().any(|fk| fk.column == column) {
                return Err(Error::Query(format!(
                    "a foreign key is already declared on {table}.{column}"
                )));
            }
            let rt = inner
                .tables
                .get(ref_table)
                .ok_or_else(|| Error::TableNotFound(ref_table.to_string()))?;
            if ref_column != "rowid" && rt.col_index(ref_column).is_none() {
                return Err(Error::Query(format!(
                    "unknown column: {ref_table}.{ref_column}"
                )));
            }
        }
        let fk = ForeignKey {
            column: column.to_string(),
            ref_table: ref_table.to_string(),
            ref_column: ref_column.to_string(),
        };
        // Validate existing rows before declaring.
        {
            let t = inner.tables.get(table).unwrap();
            let rows: Vec<RowData> = t.rows.values().cloned().collect();
            for data in &rows {
                check_one_fk(&inner.tables, table, &fk, data)?;
            }
        }
        let payload = encode_add_fk(table, &fk);
        append_records(&mut inner.file, &[payload])?;
        inner.tables.get_mut(table).unwrap().fks.push(fk);
        Ok(())
    }

    /// Foreign keys declared on a table.
    pub fn foreign_keys(&self, table: &str) -> Result<Vec<ForeignKey>> {
        let inner = self.inner.read().unwrap();
        let t = inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        Ok(t.fks.clone())
    }

    // ---- phase B: queries ----

    /// Run a structured single-table query (see [`Query`]).
    pub fn query(&self, q: &Query) -> Result<QueryRows> {
        let inner = self.inner.read().unwrap();
        run_query(&inner.tables, q)
    }

    /// Run a query given in JSON form (see [`Query::from_json`]).
    pub fn query_json(&self, text: &str) -> Result<QueryRows> {
        let q = Query::from_json(text)?;
        self.query(&q)
    }

    /// Parse and execute one SQL statement of the supported subset
    /// (see `sql.rs` for the grammar).
    pub fn execute_sql(&self, sql_text: &str) -> Result<StatementResult> {
        let stmt = sql::parse_statement(sql_text)?;
        match stmt {
            Statement::Select(sel) => {
                if sel.join.is_none() {
                    let q = Query {
                        table: sel.from.clone(),
                        select: expand_select_single(&sel),
                        condition: sel.condition.clone(),
                        order_by: sel.order_by.clone(),
                        limit: sel.limit,
                        offset: sel.offset,
                    };
                    Ok(StatementResult::Rows(self.query(&q)?))
                } else {
                    let inner = self.inner.read().unwrap();
                    Ok(StatementResult::Rows(exec_join(&inner.tables, &sel)?))
                }
            }
            Statement::Insert(ins) => {
                let mut inner = self.inner.write().unwrap();
                let r = run_staged(&mut inner, |inner, sink| exec_insert(inner, sink, &ins));
                if r.is_ok() {
                    self.maybe_archive(&mut inner);
                }
                r
            }
            Statement::Update(upd) => {
                let mut inner = self.inner.write().unwrap();
                let r = run_staged(&mut inner, |inner, sink| exec_update(inner, sink, &upd));
                if r.is_ok() {
                    self.maybe_archive(&mut inner);
                }
                r
            }
            Statement::Delete(del) => {
                let mut inner = self.inner.write().unwrap();
                let r = run_staged(&mut inner, |inner, sink| exec_delete(inner, sink, &del));
                if r.is_ok() {
                    self.maybe_archive(&mut inner);
                }
                r
            }
        }
    }

    // ---- phase C: search and journal ----

    /// Full-text search over a table's text (see `search.rs` for the
    /// bigram approach and scoring). Returns hits with score > 0,
    /// best first. The first search of a table builds its inverted
    /// index (derived data, kept in memory only), so this takes the
    /// write lock; later searches reuse the index.
    pub fn full_text_search(
        &self,
        table: &str,
        query: &str,
        limit: Option<usize>,
    ) -> Result<Vec<ishikoridome::SearchHit>> {
        let mut inner = self.inner.write().unwrap();
        ishikoridome::full_text_search(&mut inner.tables, table, query, limit)
    }

    /// Cosine-similarity search over a `Vector(n)` column.
    pub fn vector_search(
        &self,
        table: &str,
        column: &str,
        query: &[f32],
        top_k: usize,
    ) -> Result<Vec<ishikoridome::VectorHit>> {
        let inner = self.inner.read().unwrap();
        ishikoridome::vector_search(&inner.tables, table, column, query, top_k)
    }

    /// Journal entries with `seq > since_seq`, in ascending order
    /// (at most `limit` of them). Use `since_seq = 0` for everything.
    pub fn journal_since(&self, since_seq: u64, limit: Option<usize>) -> Vec<JournalEntry> {
        let inner = self.inner.read().unwrap();
        inner
            .journal
            .iter()
            .filter(|e| e.seq > since_seq)
            .take(limit.unwrap_or(usize::MAX))
            .cloned()
            .collect()
    }

    /// All journal entries for one row, in ascending `seq` order.
    pub fn journal_for(&self, table: &str, rowid: u64) -> Vec<JournalEntry> {
        let inner = self.inner.read().unwrap();
        inner
            .journal
            .iter()
            .filter(|e| e.table == table && e.rowid == rowid)
            .cloned()
            .collect()
    }

    /// The `seq` of the most recent journal entry (0 if none).
    pub fn latest_journal_seq(&self) -> u64 {
        let inner = self.inner.read().unwrap();
        inner.next_seq - 1
    }

    /// Rewrite the data file with only the live data (snapshot),
    /// dropping superseded row versions and tombstones. Schema extras
    /// (foreign keys, index definitions) are carried over. The change
    /// journal is *not* carried in the main file: resident entries
    /// are archived into segment files first (see
    /// [`Db::archive_journal`]), so compaction also performs an
    /// archival pass and a retention prune.
    pub fn compact(&self) -> Result<()> {
        let mut inner = self.inner.write().unwrap();
        self.archive_journal_inner(&mut inner)?;
        Ok(())
    }

    /// Archive every journal entry still resident in the main file
    /// into segment files, rewrite the main file without journal
    /// records, and delete segments that have fully expired under
    /// the configured retention. Runs automatically once the
    /// resident journal exceeds `segment_max_bytes`, and as part of
    /// [`Db::compact`]; exposed for manual/CLI use.
    pub fn archive_journal(&self) -> Result<()> {
        let mut inner = self.inner.write().unwrap();
        self.archive_journal_inner(&mut inner)
    }

    /// The change journal's storage state (entries retained,
    /// resident bytes, segment files).
    pub fn journal_info(&self) -> JournalInfo {
        let inner = self.inner.read().unwrap();
        JournalInfo {
            entries: inner.journal.len(),
            resident_bytes: inner.journal_resident_bytes,
            segments: inner
                .journal_segments
                .iter()
                .map(|m| JournalSegmentInfo {
                    ai: m.ai,
                    first_seq: m.first_seq,
                    last_seq: m.last_seq,
                    path: m.path.clone(),
                })
                .collect(),
        }
    }

    /// Write a self-contained single-file copy of the whole database
    /// (live data, schema extras and the *full* retained journal as
    /// ordinary journal records) to `dest`, via a temp file + fsync
    /// + atomic rename in the destination directory. The copy opens
    /// like any database file; its journal starts out resident and is
    /// archived later under the opener's configuration. Used by
    /// backup tooling, for which the segment files would otherwise
    /// have to travel alongside the main file.
    pub fn export_standalone<P: AsRef<Path>>(&self, dest: P) -> Result<()> {
        let inner = self.inner.read().unwrap();
        let dest = dest.as_ref();
        let mut tmp_os = dest.as_os_str().to_owned();
        tmp_os.push(format!(".tmp-{}", std::process::id()));
        let tmp_path = PathBuf::from(tmp_os);
        let result = (|| -> Result<()> {
            write_snapshot_file(&inner, &tmp_path, true)?;
            std::fs::rename(&tmp_path, dest)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        result?;
        if let Some(parent) = dest.parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    /// Archival trigger used after successful mutations: when the
    /// journal bytes resident in the main file exceed the configured
    /// segment size, archive them. Best-effort — the mutation itself
    /// has already been durably written, so an archival failure
    /// (e.g. a full disk) leaves the journal resident and the pass is
    /// retried after the next mutation; it never fails the caller.
    fn maybe_archive(&self, inner: &mut Inner) {
        if inner.journal_resident_bytes > self.config.journal.segment_max_bytes {
            let _ = self.archive_journal_inner(inner);
        }
    }

    /// The archival pass itself (write lock held): move resident
    /// journal entries into segment files, rewrite the main file
    /// without journal records, then prune expired segments.
    fn archive_journal_inner(&self, inner: &mut Inner) -> Result<()> {
        self.write_segments_for_resident(inner)?;
        if inner.journal_resident_bytes > 0 {
            self.rewrite_main_without_journal(inner)?;
        }
        self.prune_journal(inner);
        Ok(())
    }

    /// Write segment files for every journal entry not yet archived.
    /// Files are published (temp + fsync + rename + directory sync)
    /// before the main file is touched, so a crash can only leave
    /// duplicates, which the open path deduplicates by `seq`.
    fn write_segments_for_resident(&self, inner: &mut Inner) -> Result<()> {
        let resident: Vec<JournalEntry> = inner
            .journal
            .iter()
            .filter(|e| !entry_is_archived(inner, e))
            .cloned()
            .collect();
        if resident.is_empty() {
            return Ok(());
        }
        let max = self.config.journal.segment_max_bytes.max(1);
        for ai in [false, true] {
            let mut chunk: Vec<&JournalEntry> = Vec::new();
            let mut chunk_bytes: u64 = 0;
            let mut chunks: Vec<Vec<&JournalEntry>> = Vec::new();
            for e in resident.iter().filter(|e| e.ai == ai) {
                let size = 8 + encode_journal(e).len() as u64;
                if !chunk.is_empty() && chunk_bytes + size > max {
                    chunks.push(std::mem::take(&mut chunk));
                    chunk_bytes = 0;
                }
                chunk.push(e);
                chunk_bytes += size;
            }
            if !chunk.is_empty() {
                chunks.push(chunk);
            }
            for chunk in chunks {
                let first = chunk[0];
                let path = segment_path(&self.path, ai, first.seq);
                let mut tmp_os = path.clone().into_os_string();
                tmp_os.push(".tmp");
                let tmp_path = PathBuf::from(tmp_os);
                {
                    let mut tmp = File::create(&tmp_path)?;
                    tmp.write_all(SEGMENT_MAGIC)?;
                    for e in chunk.iter() {
                        write_frame(&mut tmp, &encode_journal(e))?;
                    }
                    tmp.sync_all()?;
                }
                std::fs::rename(&tmp_path, &path)?;
                inner.journal_segments.push(SegmentMeta {
                    ai,
                    first_seq: first.seq,
                    last_seq: chunk[chunk.len() - 1].seq,
                    max_ts: chunk.iter().map(|e| e.ts_micros).max().unwrap_or(0),
                    path,
                });
            }
        }
        if let Some(parent) = self.path.parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        inner.journal_segments.sort_by_key(|m| (m.ai, m.first_seq));
        Ok(())
    }

    /// Rewrite the main file as a live-data snapshot with no journal
    /// records (temp file + fsync + atomic rename), and reopen it
    /// for further appends.
    fn rewrite_main_without_journal(&self, inner: &mut Inner) -> Result<()> {
        let mut tmp_os = self.path.clone().into_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);
        write_snapshot_file(inner, &tmp_path, false)?;
        std::fs::rename(&tmp_path, &self.path)?;
        if let Some(parent) = self.path.parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)?;
        file.seek(SeekFrom::End(0))?;
        inner.file = file;
        inner.journal_resident_bytes = 0;
        Ok(())
    }

    /// Delete segment files whose entries are *all* older than the
    /// retention of their class, and drop their entries from memory.
    /// Segments still within retention, and the resident (not yet
    /// archived) tail, are never touched.
    fn prune_journal(&self, inner: &mut Inner) {
        if inner.journal_segments.is_empty() {
            return;
        }
        let now = now_micros();
        let cutoff = |r: Retention| -> Option<i64> {
            match r {
                Retention::Forever => None,
                Retention::Days(d) => Some(now - d as i64 * 86_400_000_000),
            }
        };
        let normal_cut = cutoff(self.config.journal.normal_retention);
        let ai_cut = cutoff(self.config.journal.ai_retention);
        let mut kept: Vec<SegmentMeta> = Vec::new();
        let mut dropped: Vec<(bool, u64, u64)> = Vec::new();
        for m in inner.journal_segments.drain(..) {
            let cut = if m.ai { ai_cut } else { normal_cut };
            let expired = matches!(cut, Some(c) if m.max_ts < c);
            if expired {
                let _ = std::fs::remove_file(&m.path);
                dropped.push((m.ai, m.first_seq, m.last_seq));
            } else {
                kept.push(m);
            }
        }
        inner.journal_segments = kept;
        if !dropped.is_empty() {
            inner.journal.retain(|e| {
                !dropped
                    .iter()
                    .any(|(ai, lo, hi)| e.ai == *ai && e.seq >= *lo && e.seq <= *hi)
            });
        }
    }
}

/// Whether a journal entry already lives in an archived segment.
fn entry_is_archived(inner: &Inner, e: &JournalEntry) -> bool {
    inner
        .journal_segments
        .iter()
        .any(|m| m.ai == e.ai && m.first_seq <= e.seq && e.seq <= m.last_seq)
}

/// The path of the journal segment file for the series `ai`
/// (`.jai-`) or normal (`.jrn-`) starting at `first_seq`.
fn segment_path(db_path: &Path, ai: bool, first_seq: u64) -> PathBuf {
    let mut os = db_path.as_os_str().to_owned();
    os.push(if ai {
        format!(".jai-{first_seq:020}")
    } else {
        format!(".jrn-{first_seq:020}")
    });
    PathBuf::from(os)
}

/// Discover and load the journal segment files next to `db_path`.
/// Their entries are merged into `journal` (segment copies win over
/// main-file copies of the same `seq`); returns the segment
/// metadata. Segment files that yield no valid entry (a torn write
/// from a crashed archival — their entries are still resident in the
/// main file in that case) are removed.
fn load_segments(
    db_path: &Path,
    journal: &mut Vec<JournalEntry>,
    next_seq: &mut u64,
) -> Vec<SegmentMeta> {
    use std::collections::BTreeMap;
    let mut by_seq: BTreeMap<u64, JournalEntry> = BTreeMap::new();
    for e in journal.drain(..) {
        by_seq.insert(e.seq, e);
    }
    let mut metas: Vec<SegmentMeta> = Vec::new();
    let (dir, base) = match (db_path.parent(), db_path.file_name()) {
        (Some(d), Some(f)) => (d.to_path_buf(), f.to_string_lossy().into_owned()),
        _ => (PathBuf::from("."), String::new()),
    };
    let prefixes = [
        (format!("{base}.jrn-"), false),
        (format!("{base}.jai-"), true),
    ];
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let mut files: Vec<(PathBuf, bool)> = Vec::new();
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            for (prefix, ai) in &prefixes {
                if name.starts_with(prefix.as_str()) && !name.ends_with(".tmp") {
                    files.push((entry.path(), *ai));
                }
            }
        }
        files.sort();
        for (path, ai) in files {
            let entries = read_segment_file(&path);
            if entries.is_empty() {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let meta = SegmentMeta {
                ai,
                first_seq: entries.first().unwrap().seq,
                last_seq: entries.last().unwrap().seq,
                max_ts: entries.iter().map(|e| e.ts_micros).max().unwrap_or(0),
                path,
            };
            for e in entries {
                if e.seq >= *next_seq {
                    *next_seq = e.seq + 1;
                }
                by_seq.insert(e.seq, e);
            }
            metas.push(meta);
        }
    }
    *journal = by_seq.into_values().collect();
    metas.sort_by_key(|m| (m.ai, m.first_seq));
    metas
}

/// Read the valid prefix of a journal segment file (framing and CRC
/// checks identical to the main log; a bad frame ends the segment —
/// segments are written in one go before being renamed into place,
/// so this only happens for a file torn by external damage).
fn read_segment_file(path: &Path) -> Vec<JournalEntry> {
    let mut out = Vec::new();
    let Ok(bytes) = std::fs::read(path) else {
        return out;
    };
    if bytes.len() < SEGMENT_MAGIC.len() || &bytes[..8] != SEGMENT_MAGIC {
        return out;
    }
    let mut pos = SEGMENT_MAGIC.len();
    while pos + 8 <= bytes.len() {
        let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
        if len > MAX_RECORD_LEN || pos + 8 + len > bytes.len() {
            break;
        }
        let payload = &bytes[pos + 8..pos + 8 + len];
        if crc32(payload) != crc {
            break;
        }
        let mut r = Reader::new(payload);
        let entry = (|| -> Result<JournalEntry> {
            if r.u8()? != REC_JOURNAL {
                return Err(Error::Corrupt("non-journal record in segment".into()));
            }
            read_journal_entry(&mut r)
        })();
        match entry {
            Ok(e) => out.push(e),
            Err(_) => break,
        }
        pos += 8 + len;
    }
    out
}

/// Write a full snapshot (schema, schema extras, live rows, and —
/// with `include_journal` — the full retained journal) to `target`,
/// fsynced before returning. The caller handles rename publication.
fn write_snapshot_file(inner: &Inner, target: &Path, include_journal: bool) -> Result<()> {
    let mut tmp = File::create(target)?;
    tmp.write_all(MAGIC)?;
    for (name, t) in inner.tables.iter() {
        write_frame(&mut tmp, &encode_create_table(name, &t.columns))?;
        write_frame(&mut tmp, &encode_table_state(name, t.next_rowid))?;
        for fk in t.fks.iter() {
            write_frame(&mut tmp, &encode_add_fk(name, fk))?;
        }
        for col in t.index_defs.iter() {
            write_frame(&mut tmp, &encode_def_record(REC_CREATE_INDEX, name, col))?;
        }
        for (rowid, d) in t.rows.iter() {
            write_frame(
                &mut tmp,
                &encode_upsert(REC_INSERT, name, *rowid, &d.values, &d.attrs),
            )?;
        }
    }
    if include_journal {
        for entry in inner.journal.iter() {
            write_frame(&mut tmp, &encode_journal(entry))?;
        }
    }
    tmp.sync_all()?;
    Ok(())
}

// ---- mutation internals (shared by the public API and SQL) ----

fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// Build the journal entry for a mutation (not yet registered in
/// memory). The AI-actor mark is taken from the database's current
/// actor context (`Db::set_journal_ai`).
fn make_journal_entry(
    inner: &Inner,
    table: &str,
    rowid: u64,
    op: JournalOp,
    before: Option<Row>,
    after: Option<Row>,
) -> JournalEntry {
    JournalEntry {
        seq: inner.next_seq,
        ts_micros: now_micros(),
        table: table.to_string(),
        rowid,
        op,
        before,
        after,
        ai: inner.journal_ai,
    }
}

fn row_of(rowid: u64, data: &RowData) -> Row {
    Row {
        rowid,
        values: data.values.clone(),
        attrs: data.attrs.clone(),
    }
}

// ---- write sink: immediate append vs. batch staging ----

/// Where a mutation's records go. `Direct` appends (and fsyncs)
/// immediately, exactly as mutations behaved before the batch API
/// existed. `Stage` collects the records — already framed into a
/// single buffer — plus an undo log for a [`Batch`]; the buffer is
/// appended, wrapped in begin/commit records, only when the batch
/// commits.
enum Sink<'a> {
    Direct,
    Stage {
        framed: &'a mut Vec<u8>,
        /// Framed bytes of the journal records inside `framed`,
        /// tracked incrementally for the resident-bytes accounting
        /// at commit time.
        journal_bytes: &'a mut u64,
        undo: &'a mut Vec<Undo>,
    },
}

/// One reversible in-memory change of a staged batch. Rolling back
/// applies these in reverse order.
enum Undo {
    Row {
        table: String,
        rowid: u64,
        /// The row's state before the operation (`None` = the row
        /// did not exist, i.e. the operation was an insert).
        before: Option<RowData>,
        /// The table's `next_rowid` before the operation.
        prev_next_rowid: u64,
    },
}

/// Encode one record directly into `buf`, framed: an 8-byte
/// header is reserved, the payload is encoded after it, and the
/// length + CRC are patched into the header. The payload never
/// exists as a separate Vec and is never copied — the bytes the
/// encoder writes are the bytes appended to the file.
fn encode_framed(buf: &mut Vec<u8>, encode: &dyn Fn(&mut Writer)) {
    let start = buf.len();
    buf.extend_from_slice(&[0u8; 8]);
    let mut w = Writer::wrap(std::mem::take(buf));
    encode(&mut w);
    *buf = w.into_vec();
    let len = buf.len() - start - 8;
    let crc = crc32(&buf[start + 8..]);
    buf[start..start + 4].copy_from_slice(&(len as u32).to_le_bytes());
    buf[start + 4..start + 8].copy_from_slice(&crc.to_le_bytes());
}

/// Emit a mutation's data record together with its journal record.
/// The caller supplies the data record as an encoder closure so
/// both records are encoded straight into the destination buffer
/// (see [`encode_framed`]). In `Direct` mode the pair is appended
/// and fsynced immediately; in `Stage` mode both records land in
/// the batch's single buffer and the undo information is recorded.
/// Memory is mutated by the caller *after* this returns, in both
/// modes.
fn emit(
    inner: &mut Inner,
    sink: &mut Sink,
    encode_data: &dyn Fn(&mut Writer),
    entry: &JournalEntry,
    undo: Option<Undo>,
) -> Result<()> {
    match sink {
        Sink::Direct => {
            let mut buf = Vec::new();
            encode_framed(&mut buf, encode_data);
            let data_len = buf.len();
            encode_framed(&mut buf, &|w: &mut Writer| encode_journal_into(w, entry));
            let journal_framed = (buf.len() - data_len) as u64;
            append_framed(&mut inner.file, &buf)?;
            inner.journal_resident_bytes += journal_framed;
            Ok(())
        }
        Sink::Stage {
            framed,
            journal_bytes,
            undo: log,
        } => {
            if let Some(u) = undo {
                log.push(u);
            }
            encode_framed(framed, encode_data);
            let before = framed.len();
            encode_framed(framed, &|w: &mut Writer| encode_journal_into(w, entry));
            **journal_bytes += (framed.len() - before) as u64;
            Ok(())
        }
    }
}

/// Restore one row to its pre-batch state (secondary indexes and the
/// full-text index included) and restore the table's `next_rowid`.
fn restore_row(inner: &mut Inner, table: &str, rowid: u64, before: Option<&RowData>, prev_next_rowid: u64) {
    let t = match inner.tables.get_mut(table) {
        Some(t) => t,
        None => return,
    };
    if let Some(cur) = t.rows.get(&rowid).cloned() {
        t.index_remove(rowid, &cur);
        ishikoridome::fts_remove(t, rowid, &cur);
    }
    match before {
        Some(b) => {
            t.index_add(rowid, b);
            ishikoridome::fts_add(t, rowid, b);
            t.rows.insert(rowid, b.clone());
        }
        None => {
            t.rows.remove(&rowid);
        }
    }
    t.next_rowid = prev_next_rowid;
}

/// Append the staged batch buffer wrapped in begin/commit records
/// with a single fsync, and account for the journal bytes that
/// thereby became resident in the main file. The three writes are
/// sequential appends to the same handle; a crash anywhere inside
/// leaves a batch without its commit record, which replay ignores
/// wholesale — the same guarantee the previous single-buffer write
/// provided.
fn commit_staged(inner: &mut Inner, staged: Vec<u8>, journal_bytes: u64) -> Result<()> {
    let id = inner.next_batch_id;
    inner.next_batch_id += 1;
    let mut head = Vec::with_capacity(24);
    frame_record(&mut head, &encode_batch_marker(REC_BATCH_BEGIN, id));
    let mut tail = Vec::with_capacity(24);
    frame_record(&mut tail, &encode_batch_marker(REC_BATCH_COMMIT, id));
    inner.file.write_all(&head)?;
    inner.file.write_all(&staged)?;
    inner.file.write_all(&tail)?;
    inner.file.sync_all()?;
    inner.journal_resident_bytes += journal_bytes;
    Ok(())
}

/// A batch of row mutations being assembled by [`Db::batch`].
/// Mutations apply to the in-memory state immediately (and are
/// visible through this batch's reads); the records reach the file
/// only at commit. Dropping the batch without committing rolls the
/// in-memory state back.
pub struct Batch<'a> {
    inner: &'a mut Inner,
    /// Staged records, already framed into a single buffer.
    staged: Vec<u8>,
    staged_journal_bytes: u64,
    undo: Vec<Undo>,
    journal_len: usize,
    saved_next_seq: u64,
    finished: bool,
}

impl<'a> Batch<'a> {
    fn new(inner: &'a mut Inner) -> Batch<'a> {
        Batch {
            journal_len: inner.journal.len(),
            saved_next_seq: inner.next_seq,
            inner,
            staged: Vec::new(),
            staged_journal_bytes: 0,
            undo: Vec::new(),
            finished: false,
        }
    }

    /// Insert a row (see [`Db::insert`]); the rowid is assigned from
    /// the staged state, so later operations in the same batch can
    /// reference it.
    pub fn insert(&mut self, table: &str, values: Vec<Value>, attrs: &str) -> Result<u64> {
        let mut sink = Sink::Stage {
            framed: &mut self.staged,
            journal_bytes: &mut self.staged_journal_bytes,
            undo: &mut self.undo,
        };
        do_insert(&mut *self.inner, &mut sink, table, values, attrs)
    }

    /// Replace a whole row (see [`Db::update`]).
    pub fn update(&mut self, table: &str, rowid: u64, values: Vec<Value>, attrs: &str) -> Result<bool> {
        let mut sink = Sink::Stage {
            framed: &mut self.staged,
            journal_bytes: &mut self.staged_journal_bytes,
            undo: &mut self.undo,
        };
        do_update_full(&mut *self.inner, &mut sink, table, rowid, values, attrs)
    }

    /// Apply a partial update (see [`Db::update_partial`]).
    pub fn update_partial(&mut self, table: &str, rowid: u64, patch: &Patch) -> Result<bool> {
        let mut sink = Sink::Stage {
            framed: &mut self.staged,
            journal_bytes: &mut self.staged_journal_bytes,
            undo: &mut self.undo,
        };
        do_patch(&mut *self.inner, &mut sink, table, rowid, patch)
    }

    /// Delete a row (see [`Db::delete`]).
    pub fn delete(&mut self, table: &str, rowid: u64) -> Result<bool> {
        let mut sink = Sink::Stage {
            framed: &mut self.staged,
            journal_bytes: &mut self.staged_journal_bytes,
            undo: &mut self.undo,
        };
        do_delete(&mut *self.inner, &mut sink, table, rowid)
    }

    /// Fetch one row, seeing the batch's staged changes.
    pub fn get(&self, table: &str, rowid: u64) -> Result<Option<Row>> {
        let t = self
            .inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        Ok(t.rows.get(&rowid).map(|d| row_of(rowid, d)))
    }

    /// All live rows of a table, seeing the batch's staged changes.
    pub fn scan(&self, table: &str) -> Result<Vec<Row>> {
        let t = self
            .inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        Ok(t.rows.iter().map(|(rowid, d)| row_of(*rowid, d)).collect())
    }

    fn rollback(&mut self) {
        let undo = std::mem::take(&mut self.undo);
        rollback_undo(self.inner, undo, self.journal_len, self.saved_next_seq);
        self.staged.clear();
    }

    fn commit(mut self) -> Result<()> {
        let staged = std::mem::take(&mut self.staged);
        match commit_staged(self.inner, staged, self.staged_journal_bytes) {
            Ok(()) => {
                self.finished = true;
                Ok(())
            }
            Err(e) => {
                self.rollback();
                self.finished = true;
                Err(e)
            }
        }
    }
}

impl<'a> Drop for Batch<'a> {
    fn drop(&mut self) {
        if !self.finished && !self.staged.is_empty() {
            self.rollback();
        }
    }
}

/// Apply a batch undo log in reverse order and rewind the journal
/// and the sequence counter to their pre-batch state.
fn rollback_undo(inner: &mut Inner, undo: Vec<Undo>, journal_len: usize, saved_next_seq: u64) {
    for u in undo.into_iter().rev() {
        match u {
            Undo::Row {
                table,
                rowid,
                before,
                prev_next_rowid,
            } => restore_row(inner, &table, rowid, before.as_ref(), prev_next_rowid),
        }
    }
    inner.journal.truncate(journal_len);
    inner.next_seq = saved_next_seq;
}

/// Run `f` with a staging sink; on success the staged records are
/// committed as one batch (single append + fsync), on failure every
/// in-memory change is rolled back and nothing is written. Used by
/// the SQL layer so multi-row statements are atomic, and by
/// [`Db::batch`] (through [`Batch`]).
fn run_staged<T>(
    inner: &mut Inner,
    f: impl FnOnce(&mut Inner, &mut Sink) -> Result<T>,
) -> Result<T> {
    let mut staged: Vec<u8> = Vec::new();
    let mut staged_journal_bytes: u64 = 0;
    let mut undo: Vec<Undo> = Vec::new();
    let journal_len = inner.journal.len();
    let saved_next_seq = inner.next_seq;
    let r = {
        let mut sink = Sink::Stage {
            framed: &mut staged,
            journal_bytes: &mut staged_journal_bytes,
            undo: &mut undo,
        };
        f(inner, &mut sink)
    };
    match r {
        Ok(v) => {
            if staged.is_empty() {
                return Ok(v);
            }
            match commit_staged(inner, staged, staged_journal_bytes) {
                Ok(()) => Ok(v),
                Err(e) => {
                    rollback_undo(inner, undo, journal_len, saved_next_seq);
                    Err(e)
                }
            }
        }
        Err(e) => {
            rollback_undo(inner, undo, journal_len, saved_next_seq);
            Err(e)
        }
    }
}

fn do_insert(inner: &mut Inner, sink: &mut Sink, table: &str, values: Vec<Value>, attrs: &str) -> Result<u64> {
    let rowid = {
        let t = inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        validate_values(t, &values)?;
        t.next_rowid
    };
    let data = RowData {
        values,
        attrs: attrs.to_string(),
    };
    check_row_fks(&inner.tables, table, &data)?;
    let entry = make_journal_entry(inner, table, rowid, JournalOp::Insert, None, Some(row_of(rowid, &data)));
    emit(
        inner,
        sink,
        &|w: &mut Writer| encode_upsert_into(w, REC_INSERT, table, rowid, &data.values, &data.attrs),
        &entry,
        Some(Undo::Row {
            table: table.to_string(),
            rowid,
            before: None,
            prev_next_rowid: rowid,
        }),
    )?;
    let t = inner.tables.get_mut(table).unwrap();
    t.index_add(rowid, &data);
    ishikoridome::fts_add(t, rowid, &data);
    t.rows.insert(rowid, data);
    t.next_rowid = rowid + 1;
    inner.journal.push(entry);
    inner.next_seq += 1;
    Ok(rowid)
}

fn do_update_full(
    inner: &mut Inner,
    sink: &mut Sink,
    table: &str,
    rowid: u64,
    values: Vec<Value>,
    attrs: &str,
) -> Result<bool> {
    let (before, prev_next_rowid) = {
        let t = inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        match t.rows.get(&rowid) {
            Some(d) => {
                validate_values(t, &values)?;
                (d.clone(), t.next_rowid)
            }
            None => return Ok(false),
        }
    };
    let data = RowData {
        values,
        attrs: attrs.to_string(),
    };
    check_row_fks(&inner.tables, table, &data)?;
    let entry = make_journal_entry(
        inner,
        table,
        rowid,
        JournalOp::Update,
        Some(row_of(rowid, &before)),
        Some(row_of(rowid, &data)),
    );
    emit(
        inner,
        sink,
        &|w: &mut Writer| encode_upsert_into(w, REC_UPDATE, table, rowid, &data.values, &data.attrs),
        &entry,
        Some(Undo::Row {
            table: table.to_string(),
            rowid,
            before: Some(before.clone()),
            prev_next_rowid,
        }),
    )?;
    let t = inner.tables.get_mut(table).unwrap();
    t.index_remove(rowid, &before);
    ishikoridome::fts_remove(t, rowid, &before);
    t.index_add(rowid, &data);
    ishikoridome::fts_add(t, rowid, &data);
    t.rows.insert(rowid, data);
    inner.journal.push(entry);
    inner.next_seq += 1;
    Ok(true)
}

fn do_patch(inner: &mut Inner, sink: &mut Sink, table: &str, rowid: u64, patch: &Patch) -> Result<bool> {
    if patch.attrs.is_some() && patch.merge_attrs.is_some() {
        return Err(Error::Query(
            "patch cannot set both attrs and merge_attrs".into(),
        ));
    }
    let (before, sets, new_attrs) = {
        let t = inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        let current = match t.rows.get(&rowid) {
            Some(d) => d.clone(),
            None => return Ok(false),
        };
        let mut sets: Vec<(usize, Value)> = Vec::new();
        for (name, value) in patch.set.iter() {
            let idx = t
                .col_index(name)
                .ok_or_else(|| Error::Query(format!("unknown column: {name}")))?;
            validate_one(&t.columns[idx], value)?;
            sets.push((idx, value.clone()));
        }
        let new_attrs = if let Some(a) = &patch.attrs {
            a.clone()
        } else if let Some(m) = &patch.merge_attrs {
            json::merge_objects(&current.attrs, m)?
        } else {
            current.attrs.clone()
        };
        (current, sets, new_attrs)
    };
    let mut data = before.clone();
    for (idx, v) in sets.iter() {
        data.values[*idx] = v.clone();
    }
    data.attrs = new_attrs;
    check_row_fks(&inner.tables, table, &data)?;
    let attrs_changed = data.attrs != before.attrs;
    let entry = make_journal_entry(
        inner,
        table,
        rowid,
        JournalOp::Update,
        Some(row_of(rowid, &before)),
        Some(row_of(rowid, &data)),
    );
    let patch_attrs = attrs_changed.then(|| data.attrs.as_str());
    let prev_next_rowid = inner.tables.get(table).map(|t| t.next_rowid).unwrap_or(0);
    emit(
        inner,
        sink,
        &|w: &mut Writer| encode_patch_into(w, table, rowid, &sets, patch_attrs),
        &entry,
        Some(Undo::Row {
            table: table.to_string(),
            rowid,
            before: Some(before.clone()),
            prev_next_rowid,
        }),
    )?;
    let t = inner.tables.get_mut(table).unwrap();
    t.index_remove(rowid, &before);
    ishikoridome::fts_remove(t, rowid, &before);
    t.index_add(rowid, &data);
    ishikoridome::fts_add(t, rowid, &data);
    t.rows.insert(rowid, data);
    inner.journal.push(entry);
    inner.next_seq += 1;
    Ok(true)
}

fn do_delete(inner: &mut Inner, sink: &mut Sink, table: &str, rowid: u64) -> Result<bool> {
    let (before, prev_next_rowid) = {
        let t = inner
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
        match t.rows.get(&rowid) {
            Some(d) => (d.clone(), t.next_rowid),
            None => return Ok(false),
        }
    };
    check_no_references(&inner.tables, table, rowid, &before)?;
    let entry = make_journal_entry(
        inner,
        table,
        rowid,
        JournalOp::Delete,
        Some(row_of(rowid, &before)),
        None,
    );
    emit(
        inner,
        sink,
        &|w: &mut Writer| encode_delete_into(w, table, rowid),
        &entry,
        Some(Undo::Row {
            table: table.to_string(),
            rowid,
            before: Some(before.clone()),
            prev_next_rowid,
        }),
    )?;
    let t = inner.tables.get_mut(table).unwrap();
    t.index_remove(rowid, &before);
    ishikoridome::fts_remove(t, rowid, &before);
    t.rows.remove(&rowid);
    inner.journal.push(entry);
    inner.next_seq += 1;
    Ok(true)
}

// ---- foreign key checks ----

/// Validate `data` (a row of `table`) against all FKs of `table`.
fn check_row_fks(tables: &BTreeMap<String, Table>, table: &str, data: &RowData) -> Result<()> {
    let t = match tables.get(table) {
        Some(t) => t,
        None => return Ok(()),
    };
    for fk in t.fks.iter() {
        check_one_fk(tables, table, fk, data)?;
    }
    Ok(())
}

/// Validate one row of `owner` against a single foreign key.
fn check_one_fk(
    tables: &BTreeMap<String, Table>,
    owner: &str,
    fk: &ForeignKey,
    data: &RowData,
) -> Result<()> {
    let t = match tables.get(owner) {
        Some(t) => t,
        None => return Ok(()),
    };
    let idx = match t.col_index(&fk.column) {
        Some(i) => i,
        None => return Ok(()),
    };
    let v = &data.values[idx];
    if *v == Value::Null {
        return Ok(()); // a NULL reference is allowed
    }
    let rt = tables
        .get(&fk.ref_table)
        .ok_or_else(|| Error::TableNotFound(fk.ref_table.clone()))?;
    let found = if fk.ref_column == "rowid" {
        matches!(v, Value::Int(i) if *i >= 0 && rt.rows.contains_key(&(*i as u64)))
    } else {
        let ridx = rt
            .col_index(&fk.ref_column)
            .ok_or_else(|| Error::Query(format!("unknown column: {}", fk.ref_column)))?;
        rt.rows
            .values()
            .any(|d| crate::query::values_equal(&d.values[ridx], v))
    };
    if found {
        Ok(())
    } else {
        Err(Error::ForeignKeyViolation(format!(
            "{owner}.{} references a missing row of {}({})",
            fk.column, fk.ref_table, fk.ref_column
        )))
    }
}

/// Reject deleting `table`'s row while any declared FK still points
/// at it (restrict semantics).
fn check_no_references(
    tables: &BTreeMap<String, Table>,
    table: &str,
    rowid: u64,
    data: &RowData,
) -> Result<()> {
    for (child_name, child) in tables.iter() {
        for fk in child.fks.iter() {
            if fk.ref_table != table {
                continue;
            }
            let key = if fk.ref_column == "rowid" {
                Value::Int(rowid as i64)
            } else {
                let parent = tables.get(table).unwrap();
                let ridx = match parent.col_index(&fk.ref_column) {
                    Some(i) => i,
                    None => continue,
                };
                data.values[ridx].clone()
            };
            if key == Value::Null {
                continue;
            }
            let cidx = match child.col_index(&fk.column) {
                Some(i) => i,
                None => continue,
            };
            let referenced = child
                .rows
                .values()
                .any(|d| crate::query::values_equal(&d.values[cidx], &key));
            if referenced {
                return Err(Error::ForeignKeyViolation(format!(
                    "{table} row {rowid} is still referenced by {child_name}.{}",
                    fk.column
                )));
            }
        }
    }
    Ok(())
}

// ---- SQL execution ----

/// Expand a single-table select list: `*` (or a list containing only
/// expansions) becomes `None` (all columns).
fn expand_select_single(sel: &SelectStmt) -> Option<Vec<String>> {
    if sel.select.iter().any(|s| s == "*") {
        return None;
    }
    let mut out = Vec::new();
    for s in sel.select.iter() {
        if let Some(prefix) = s.strip_suffix(".*") {
            if prefix == sel.from {
                return None; // "<table>.*" on the only table = all columns
            }
            out.push(s.clone());
        } else {
            out.push(s.clone());
        }
    }
    Some(out)
}

/// Execute an INNER JOIN select by nested loop over both tables.
/// Field references in the select list, ON, WHERE and ORDER BY are
/// looked up in a combined map keyed by `<table>.<column>`,
/// `<table>.rowid`, `<table>.attrs`, plus unqualified column names
/// that are unique to one side.
fn exec_join(tables: &BTreeMap<String, Table>, sel: &SelectStmt) -> Result<QueryRows> {
    use crate::query::QueryRow;
    let join = sel.join.as_ref().unwrap();
    let lt = tables
        .get(&sel.from)
        .ok_or_else(|| Error::TableNotFound(sel.from.clone()))?;
    let rt = tables
        .get(&join.table)
        .ok_or_else(|| Error::TableNotFound(join.table.clone()))?;

    // The key set of the combined map, for validating field names.
    let mut key_set: HashSet<String> = HashSet::new();
    for (tname, t) in [(&sel.from, lt), (&join.table, rt)] {
        key_set.insert(format!("{tname}.rowid"));
        key_set.insert(format!("{tname}.attrs"));
        for c in t.columns.iter() {
            key_set.insert(format!("{tname}.{}", c.name));
        }
    }
    for c in lt.columns.iter() {
        if rt.col_index(&c.name).is_none() {
            key_set.insert(c.name.clone());
        }
    }
    for c in rt.columns.iter() {
        if lt.col_index(&c.name).is_none() {
            key_set.insert(c.name.clone());
        }
    }

    // Expand the select list to concrete field names.
    let mut fields: Vec<String> = Vec::new();
    for item in sel.select.iter() {
        if item == "*" {
            for c in lt.columns.iter() {
                fields.push(format!("{}.{}", sel.from, c.name));
            }
            for c in rt.columns.iter() {
                fields.push(format!("{}.{}", join.table, c.name));
            }
        } else if let Some(prefix) = item.strip_suffix(".*") {
            let t = if prefix == sel.from {
                lt
            } else if prefix == join.table {
                rt
            } else {
                return Err(Error::Query(format!("unknown table in select: {prefix}")));
            };
            for c in t.columns.iter() {
                fields.push(format!("{prefix}.{}", c.name));
            }
        } else {
            fields.push(item.clone());
        }
    }
    for f in fields.iter() {
        if !key_set.contains(f) {
            return Err(Error::Query(format!("unknown field: {f}")));
        }
    }
    if !key_set.contains(&join.left_field) || !key_set.contains(&join.right_field) {
        return Err(Error::Query(
            "JOIN ON references an unknown field (use <table>.<column>)".into(),
        ));
    }
    if let Some(cond) = &sel.condition {
        let mut names = Vec::new();
        collect_condition_fields(cond, &mut names);
        for n in names {
            if !key_set.contains(&n) {
                return Err(Error::Query(format!("unknown field: {n}")));
            }
        }
    }
    for (f, _) in sel.order_by.iter() {
        if !key_set.contains(f) {
            return Err(Error::Query(format!("unknown field: {f}")));
        }
    }

    let mut joined: Vec<BTreeMap<String, Value>> = Vec::new();
    for (lrid, ldata) in lt.rows.iter() {
        for (rrid, rdata) in rt.rows.iter() {
            let mut map = BTreeMap::new();
            fill_join_map(&mut map, &sel.from, lt, *lrid, ldata, rt);
            fill_join_map(&mut map, &join.table, rt, *rrid, rdata, lt);
            let lv = &map[&join.left_field];
            let rv = &map[&join.right_field];
            if *lv != Value::Null && crate::query::values_equal(lv, rv) {
                joined.push(map);
            }
        }
    }
    if let Some(cond) = &sel.condition {
        let mut kept = Vec::new();
        for map in joined {
            if eval_on_map(cond, &map)? {
                kept.push(map);
            }
        }
        joined = kept;
    }
    if !sel.order_by.is_empty() {
        joined.sort_by(|a, b| {
            for (f, desc) in sel.order_by.iter() {
                let ord = order_cmp(&a[f], &b[f]);
                let ord = if *desc { ord.reverse() } else { ord };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        });
    }
    let rows = joined
        .into_iter()
        .skip(sel.offset)
        .take(sel.limit.unwrap_or(usize::MAX))
        .map(|map| QueryRow {
            rowid: None,
            values: fields.iter().map(|f| map[f].clone()).collect(),
        })
        .collect();
    Ok(QueryRows {
        columns: fields,
        rows,
    })
}

fn fill_join_map(
    map: &mut BTreeMap<String, Value>,
    tname: &str,
    t: &Table,
    rowid: u64,
    data: &RowData,
    other: &Table,
) {
    map.insert(format!("{tname}.rowid"), Value::Int(rowid as i64));
    map.insert(format!("{tname}.attrs"), Value::Json(data.attrs.clone()));
    for (i, c) in t.columns.iter().enumerate() {
        map.insert(format!("{tname}.{}", c.name), data.values[i].clone());
        if other.col_index(&c.name).is_none() {
            map.insert(c.name.clone(), data.values[i].clone());
        }
    }
}

fn collect_condition_fields(cond: &Condition, out: &mut Vec<String>) {
    match cond {
        Condition::And(items) | Condition::Or(items) => {
            for i in items {
                collect_condition_fields(i, out);
            }
        }
        Condition::Not(inner) => collect_condition_fields(inner, out),
        Condition::Cmp { field, .. }
        | Condition::IsNull { field, .. }
        | Condition::Like { field, .. } => out.push(field.clone()),
    }
}

/// Evaluate a condition against a joined row's field map.
fn eval_on_map(cond: &Condition, map: &BTreeMap<String, Value>) -> Result<bool> {
    use crate::query::CmpOp;
    Ok(match cond {
        Condition::And(items) => {
            let mut ok = true;
            for i in items {
                ok = ok && eval_on_map(i, map)?;
            }
            ok
        }
        Condition::Or(items) => {
            let mut ok = false;
            for i in items {
                ok = ok || eval_on_map(i, map)?;
            }
            ok
        }
        Condition::Not(inner) => !eval_on_map(inner, map)?,
        Condition::Cmp { field, op, value } => {
            let v = map
                .get(field)
                .ok_or_else(|| Error::Query(format!("unknown field: {field}")))?;
            if *v == Value::Null || *value == Value::Null {
                false
            } else {
                match op {
                    CmpOp::Eq => crate::query::values_equal(v, value),
                    CmpOp::Ne => !crate::query::values_equal(v, value),
                    CmpOp::Lt => {
                        crate::query::cmp_value(v, value) == Some(std::cmp::Ordering::Less)
                    }
                    CmpOp::Le => matches!(
                        crate::query::cmp_value(v, value),
                        Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                    ),
                    CmpOp::Gt => {
                        crate::query::cmp_value(v, value) == Some(std::cmp::Ordering::Greater)
                    }
                    CmpOp::Ge => matches!(
                        crate::query::cmp_value(v, value),
                        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
                    ),
                }
            }
        }
        Condition::IsNull { field, negated } => {
            let v = map
                .get(field)
                .ok_or_else(|| Error::Query(format!("unknown field: {field}")))?;
            (*v == Value::Null) != *negated
        }
        Condition::Like {
            field,
            pattern,
            negated,
        } => {
            let v = map
                .get(field)
                .ok_or_else(|| Error::Query(format!("unknown field: {field}")))?;
            let matched = match v {
                Value::Text(s) => crate::query::like_match(pattern, s),
                _ => false,
            };
            matched != *negated
        }
    })
}

fn exec_insert(inner: &mut Inner, sink: &mut Sink, ins: &sql::InsertStmt) -> Result<StatementResult> {
    let mut rowids = Vec::new();
    for tuple in ins.rows.iter() {
        let (values, attrs) = {
            let t = inner
                .tables
                .get(&ins.table)
                .ok_or_else(|| Error::TableNotFound(ins.table.clone()))?;
            match &ins.columns {
                None => {
                    if tuple.len() != t.columns.len() {
                        return Err(Error::ColumnCountMismatch {
                            expected: t.columns.len(),
                            got: tuple.len(),
                        });
                    }
                    (tuple.clone(), "{}".to_string())
                }
                Some(cols) => {
                    if tuple.len() != cols.len() {
                        return Err(Error::ColumnCountMismatch {
                            expected: cols.len(),
                            got: tuple.len(),
                        });
                    }
                    let mut values = vec![Value::Null; t.columns.len()];
                    let mut attrs = "{}".to_string();
                    for (name, v) in cols.iter().zip(tuple.iter()) {
                        if name == "attrs" {
                            attrs = match v {
                                Value::Text(s) | Value::Json(s) => s.clone(),
                                _ => {
                                    return Err(Error::Query(
                                        "attrs must be given as a JSON string".into(),
                                    ))
                                }
                            };
                        } else {
                            let idx = t.col_index(name).ok_or_else(|| {
                                Error::Query(format!("unknown column: {name}"))
                            })?;
                            values[idx] = v.clone();
                        }
                    }
                    (values, attrs)
                }
            }
        };
        rowids.push(do_insert(inner, sink, &ins.table, values, &attrs)?);
    }
    Ok(StatementResult::Inserted(rowids))
}

fn exec_update(inner: &mut Inner, sink: &mut Sink, upd: &sql::UpdateStmt) -> Result<StatementResult> {
    // Resolve target rows first, then patch each.
    let rowids: Vec<u64> = {
        let t = inner
            .tables
            .get(&upd.table)
            .ok_or_else(|| Error::TableNotFound(upd.table.clone()))?;
        let compiled = match &upd.condition {
            Some(c) => Some(compile_condition(&upd.table, t, c)?),
            None => None,
        };
        t.rows
            .iter()
            .filter(|(rowid, data)| match &compiled {
                Some(cc) => eval_compiled(**rowid, data, cc),
                None => true,
            })
            .map(|(rowid, _)| *rowid)
            .collect()
    };
    // Translate assignments into a Patch once (shared by all rows).
    let mut patch = Patch::new();
    for (field, value) in upd.assignments.iter() {
        if field == "attrs" {
            match value {
                Value::Text(s) | Value::Json(s) => patch.attrs = Some(s.clone()),
                _ => return Err(Error::Query("attrs must be a JSON string".into())),
            }
        } else if let Some(key) = field.strip_prefix("attrs.") {
            if key.contains('.') {
                return Err(Error::Query(
                    "SQL SET supports only one attrs key level (attrs.<key>)".into(),
                ));
            }
            let mut obj = json_pair(key, value);
            // Merge with any attrs.<key> assignments already collected.
            if let Some(prev) = patch.merge_attrs.take() {
                obj = json::merge_objects(&prev, &obj)?;
            }
            patch.merge_attrs = Some(obj);
        } else {
            patch.set.push((field.clone(), value.clone()));
        }
    }
    let mut affected = 0;
    for rowid in rowids {
        if do_patch(inner, sink, &upd.table, rowid, &patch)? {
            affected += 1;
        }
    }
    Ok(StatementResult::Affected(affected))
}

fn json_pair(key: &str, value: &Value) -> String {
    let v = match value {
        Value::Null => JsonValue::Null,
        Value::Bool(b) => JsonValue::Bool(*b),
        Value::Int(i) => JsonValue::Num(*i as f64),
        Value::Float(x) => JsonValue::Num(*x),
        Value::Text(s) => JsonValue::Str(s.clone()),
        Value::Timestamp(t) => JsonValue::Num(*t as f64),
        Value::Json(s) => JsonValue::parse(s).unwrap_or_else(|_| JsonValue::Str(s.clone())),
        Value::Vector(v) => {
            JsonValue::Array(v.iter().map(|x| JsonValue::Num(*x as f64)).collect())
        }
    };
    JsonValue::Object(vec![(key.to_string(), v)]).to_json()
}

fn exec_delete(inner: &mut Inner, sink: &mut Sink, del: &sql::DeleteStmt) -> Result<StatementResult> {
    let rowids: Vec<u64> = {
        let t = inner
            .tables
            .get(&del.table)
            .ok_or_else(|| Error::TableNotFound(del.table.clone()))?;
        let compiled = match &del.condition {
            Some(c) => Some(compile_condition(&del.table, t, c)?),
            None => None,
        };
        t.rows
            .iter()
            .filter(|(rowid, data)| match &compiled {
                Some(cc) => eval_compiled(**rowid, data, cc),
                None => true,
            })
            .map(|(rowid, _)| *rowid)
            .collect()
    };
    let mut affected = 0;
    for rowid in rowids {
        if do_delete(inner, sink, &del.table, rowid)? {
            affected += 1;
        }
    }
    Ok(StatementResult::Affected(affected))
}

// ---- validation ----

fn validate_schema(name: &str, columns: &[Column]) -> Result<()> {
    if name.is_empty() {
        return Err(Error::InvalidSchema("table name is empty".into()));
    }
    if columns.is_empty() {
        return Err(Error::InvalidSchema("table has no columns".into()));
    }
    let mut seen = HashSet::new();
    for c in columns {
        if c.name.is_empty() {
            return Err(Error::InvalidSchema("column name is empty".into()));
        }
        if !seen.insert(&c.name) {
            return Err(Error::InvalidSchema(format!(
                "duplicate column name: {}",
                c.name
            )));
        }
        if let ColType::Vector(0) = c.ty {
            return Err(Error::InvalidSchema(format!(
                "vector column {} has dimension 0",
                c.name
            )));
        }
    }
    Ok(())
}

fn validate_one(col: &Column, v: &Value) -> Result<()> {
    let ok = match (&col.ty, v) {
        (_, Value::Null) => true,
        (ColType::Int, Value::Int(_)) => true,
        (ColType::Float, Value::Float(_)) => true,
        (ColType::Text, Value::Text(_)) => true,
        (ColType::Bool, Value::Bool(_)) => true,
        (ColType::Timestamp, Value::Timestamp(_)) => true,
        (ColType::Json, Value::Json(_)) => true,
        (ColType::Vector(dim), Value::Vector(vec)) => {
            if vec.len() as u64 != *dim as u64 {
                return Err(Error::VectorDimMismatch {
                    column: col.name.clone(),
                    expected: *dim,
                    got: vec.len(),
                });
            }
            true
        }
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(Error::TypeMismatch {
            column: col.name.clone(),
            expected: col.ty.name(),
            got: v.type_name().to_string(),
        })
    }
}

fn validate_values(t: &Table, values: &[Value]) -> Result<()> {
    if values.len() != t.columns.len() {
        return Err(Error::ColumnCountMismatch {
            expected: t.columns.len(),
            got: values.len(),
        });
    }
    for (col, v) in t.columns.iter().zip(values.iter()) {
        validate_one(col, v)?;
    }
    Ok(())
}

// ---- record encoding ----

fn encode_create_table(name: &str, columns: &[Column]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(REC_CREATE_TABLE);
    w.string(name);
    w.u32(columns.len() as u32);
    for c in columns {
        write_column(&mut w, c);
    }
    w.into_vec()
}

fn encode_upsert(tag: u8, table: &str, rowid: u64, values: &[Value], attrs: &str) -> Vec<u8> {
    let mut w = Writer::new();
    encode_upsert_into(&mut w, tag, table, rowid, values, attrs);
    w.into_vec()
}

fn encode_upsert_into(
    w: &mut Writer,
    tag: u8,
    table: &str,
    rowid: u64,
    values: &[Value],
    attrs: &str,
) {
    w.u8(tag);
    w.string(table);
    w.u64(rowid);
    w.u32(values.len() as u32);
    for v in values {
        write_value(w, v);
    }
    w.string(attrs);
}

fn encode_delete_into(w: &mut Writer, table: &str, rowid: u64) {
    w.u8(REC_DELETE);
    w.string(table);
    w.u64(rowid);
}

fn encode_table_state(table: &str, next_rowid: u64) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(REC_TABLE_STATE);
    w.string(table);
    w.u64(next_rowid);
    w.into_vec()
}

fn encode_def_record(tag: u8, table: &str, column: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(tag);
    w.string(table);
    w.string(column);
    w.into_vec()
}

fn encode_add_fk(table: &str, fk: &ForeignKey) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(REC_ADD_FK);
    w.string(table);
    w.string(&fk.column);
    w.string(&fk.ref_table);
    w.string(&fk.ref_column);
    w.into_vec()
}

fn encode_patch_into(
    w: &mut Writer,
    table: &str,
    rowid: u64,
    sets: &[(usize, Value)],
    attrs: Option<&str>,
) {
    w.u8(REC_PATCH);
    w.string(table);
    w.u64(rowid);
    w.u32(sets.len() as u32);
    for (idx, v) in sets {
        w.u32(*idx as u32);
        write_value(w, v);
    }
    match attrs {
        Some(a) => {
            w.u8(1);
            w.string(a);
        }
        None => w.u8(0),
    }
}

fn encode_journal(e: &JournalEntry) -> Vec<u8> {
    let mut w = Writer::new();
    encode_journal_into(&mut w, e);
    w.into_vec()
}

fn encode_journal_into(w: &mut Writer, e: &JournalEntry) {
    w.u8(REC_JOURNAL);
    w.u64(e.seq);
    w.i64(e.ts_micros);
    w.string(&e.table);
    w.u64(e.rowid);
    w.u8(match e.op {
        JournalOp::Insert => OP_INSERT,
        JournalOp::Update => OP_UPDATE,
        JournalOp::Delete => OP_DELETE,
    });
    write_opt_row(w, e.before.as_ref());
    write_opt_row(w, e.after.as_ref());
    // Trailing flags byte (performance phase). Readers that predate
    // it stop after the rows; newer readers treat a missing byte as 0.
    w.u8(if e.ai { JOURNAL_FLAG_AI } else { 0 });
}

/// Decode one journal entry (the record tag is already consumed).
/// The trailing flags byte is optional so payloads written before
/// the performance phase still decode (as `ai = false`).
fn read_journal_entry(r: &mut Reader) -> Result<JournalEntry> {
    let seq = r.u64()?;
    let ts_micros = r.i64()?;
    let table = r.string()?;
    let rowid = r.u64()?;
    let op = match r.u8()? {
        OP_INSERT => JournalOp::Insert,
        OP_UPDATE => JournalOp::Update,
        OP_DELETE => JournalOp::Delete,
        other => return Err(Error::Corrupt(format!("unknown journal op {other}"))),
    };
    let before = read_opt_row(r, rowid)?;
    let after = read_opt_row(r, rowid)?;
    let flags = if r.remaining() > 0 { r.u8()? } else { 0 };
    Ok(JournalEntry {
        seq,
        ts_micros,
        table,
        rowid,
        op,
        before,
        after,
        ai: flags & JOURNAL_FLAG_AI != 0,
    })
}

fn encode_batch_marker(tag: u8, batch_id: u64) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(tag);
    w.u64(batch_id);
    w.into_vec()
}

fn write_opt_row(w: &mut Writer, row: Option<&Row>) {
    match row {
        None => w.u8(0),
        Some(r) => {
            w.u8(1);
            w.u32(r.values.len() as u32);
            for v in r.values.iter() {
                write_value(w, v);
            }
            w.string(&r.attrs);
        }
    }
}

fn read_opt_row(r: &mut Reader, rowid: u64) -> Result<Option<Row>> {
    if r.u8()? == 0 {
        return Ok(None);
    }
    let n = r.u32()? as usize;
    let mut values = Vec::with_capacity(n);
    for _ in 0..n {
        values.push(read_value(r)?);
    }
    let attrs = r.string()?;
    Ok(Some(Row {
        rowid,
        values,
        attrs,
    }))
}

// ---- file framing ----

fn write_frame(w: &mut impl Write, payload: &[u8]) -> Result<()> {
    let mut frame = Vec::with_capacity(8 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&crc32(payload).to_le_bytes());
    frame.extend_from_slice(payload);
    w.write_all(&frame)?;
    Ok(())
}

/// Append one framed record (length + CRC + payload) to `buf`.
/// The bytes produced are exactly the on-disk framing used since
/// the first format version; only the assembly changed.
fn frame_record(buf: &mut Vec<u8>, payload: &[u8]) {
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(&crc32(payload).to_le_bytes());
    buf.extend_from_slice(payload);
}

/// Write already-framed bytes to the file and fsync once before
/// returning, so a confirmed write survives a crash (at the cost of
/// one sync per mutation — acceptable at Okuninushi's scale, and
/// the property the recovery story rests on).
fn append_framed(file: &mut File, bytes: &[u8]) -> Result<()> {
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Append one or more records and fsync once before returning.
/// Mutations pass their data record and their journal record
/// together so the two are atomic.
fn append_records(file: &mut File, payloads: &[Vec<u8>]) -> Result<()> {
    let mut buf = Vec::new();
    for p in payloads {
        frame_record(&mut buf, p);
    }
    append_framed(file, &buf)
}

// ---- replay / recovery ----

/// Replay all valid records; returns the length of the valid
/// (committed) prefix of the file (header included), or 0 if even
/// the header is incomplete. A bad magic is a hard error (not our
/// file). Records inside a batch are applied only when its commit
/// record is reached; an incomplete batch is excluded from the valid
/// prefix, so the caller truncates it away wholesale.
fn replay(
    file: &mut File,
    tables: &mut BTreeMap<String, Table>,
    journal: &mut Vec<JournalEntry>,
    next_seq: &mut u64,
    resident_bytes: &mut u64,
) -> Result<u64> {
    let file_len = file.metadata()?.len();
    if file_len < MAGIC.len() as u64 {
        return Ok(0);
    }
    // Read the whole file in one go and parse frames from the
    // slice (the same approach segment files already used). The
    // per-record read_exact loop this replaces issued two reads
    // and one allocation per record — at 100k rows, ~400k reads
    // dominated the replay time. Validity semantics are unchanged:
    // the first incomplete or CRC-failing frame ends the prefix.
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = vec![0u8; file_len as usize];
    file.read_exact(&mut bytes)?;
    if &bytes[..MAGIC.len()] != MAGIC {
        return Err(Error::Corrupt(
            "bad magic: not an Omoikane file (or unsupported format version)".into(),
        ));
    }
    let mut valid = MAGIC.len() as u64;
    let mut offset = MAGIC.len();
    // Records of an in-progress batch, buffered until its commit.
    let mut batch: Option<(u64, Vec<&[u8]>)> = None;
    while offset + 8 <= bytes.len() {
        let rec_len = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let expected_crc = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());
        // A length that cannot fit in the remaining file is corruption,
        // not an allocation request.
        if rec_len > MAX_RECORD_LEN || offset + 8 + rec_len > bytes.len() {
            break;
        }
        let payload = &bytes[offset + 8..offset + 8 + rec_len];
        if crc32(payload) != expected_crc {
            break;
        }
        offset += 8 + rec_len;
        let tag = payload.first().copied().unwrap_or(0);
        match tag {
            REC_BATCH_BEGIN => {
                if batch.is_some() {
                    break; // nested begin: corruption
                }
                let mut r = Reader::new(payload);
                let _ = r.u8();
                match r.u64() {
                    Ok(id) => batch = Some((id, Vec::new())),
                    Err(_) => break,
                }
            }
            REC_BATCH_COMMIT => {
                let mut r = Reader::new(payload);
                let _ = r.u8();
                let id = match r.u64() {
                    Ok(v) => v,
                    Err(_) => break,
                };
                match batch.take() {
                    Some((begin_id, records)) if begin_id == id => {
                        let mut ok = true;
                        for p in &records {
                            if apply_record(tables, journal, next_seq, resident_bytes, p)
                                .is_err()
                            {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            break;
                        }
                        valid = offset as u64;
                    }
                    // Commit without a matching begin: corruption.
                    _ => break,
                }
            }
            _ => {
                if let Some((_, records)) = &mut batch {
                    records.push(payload);
                } else if apply_record(tables, journal, next_seq, resident_bytes, payload)
                    .is_err()
                {
                    break;
                } else {
                    valid = offset as u64;
                }
            }
        }
    }
    Ok(valid)
}

fn apply_record(
    tables: &mut BTreeMap<String, Table>,
    journal: &mut Vec<JournalEntry>,
    next_seq: &mut u64,
    resident_bytes: &mut u64,
    payload: &[u8],
) -> Result<()> {
    let mut r = Reader::new(payload);
    match r.u8()? {
        REC_CREATE_TABLE => {
            let name = r.string()?;
            let n = r.u32()? as usize;
            let mut columns = Vec::with_capacity(n);
            for _ in 0..n {
                columns.push(read_column(&mut r)?);
            }
            tables.entry(name).or_insert_with(|| Table::new(columns));
        }
        REC_INSERT | REC_UPDATE => {
            let name = r.string()?;
            let rowid = r.u64()?;
            let n = r.u32()? as usize;
            let mut values = Vec::with_capacity(n);
            for _ in 0..n {
                values.push(read_value(&mut r)?);
            }
            let attrs = r.string()?;
            if let Some(t) = tables.get_mut(&name) {
                t.rows.insert(rowid, RowData { values, attrs });
                if rowid >= t.next_rowid {
                    t.next_rowid = rowid + 1;
                }
            }
        }
        REC_DELETE => {
            let name = r.string()?;
            let rowid = r.u64()?;
            if let Some(t) = tables.get_mut(&name) {
                t.rows.remove(&rowid);
            }
        }
        REC_TABLE_STATE => {
            let name = r.string()?;
            let next = r.u64()?;
            if let Some(t) = tables.get_mut(&name) {
                if next > t.next_rowid {
                    t.next_rowid = next;
                }
            }
        }
        REC_CREATE_INDEX => {
            let name = r.string()?;
            let column = r.string()?;
            if let Some(t) = tables.get_mut(&name) {
                if t.col_index(&column).is_some() {
                    t.index_defs.insert(column);
                }
            }
        }
        REC_DROP_INDEX => {
            let name = r.string()?;
            let column = r.string()?;
            if let Some(t) = tables.get_mut(&name) {
                t.index_defs.remove(&column);
            }
        }
        REC_ADD_FK => {
            let name = r.string()?;
            let fk = ForeignKey {
                column: r.string()?,
                ref_table: r.string()?,
                ref_column: r.string()?,
            };
            if let Some(t) = tables.get_mut(&name) {
                if !t.fks.iter().any(|f| f.column == fk.column) {
                    t.fks.push(fk);
                }
            }
        }
        REC_PATCH => {
            let name = r.string()?;
            let rowid = r.u64()?;
            let n = r.u32()? as usize;
            let mut sets = Vec::with_capacity(n);
            for _ in 0..n {
                let idx = r.u32()? as usize;
                let v = read_value(&mut r)?;
                sets.push((idx, v));
            }
            let attrs = if r.u8()? == 1 {
                Some(r.string()?)
            } else {
                None
            };
            if let Some(t) = tables.get_mut(&name) {
                if let Some(data) = t.rows.get_mut(&rowid) {
                    for (idx, v) in sets {
                        if idx < data.values.len() {
                            data.values[idx] = v;
                        }
                    }
                    if let Some(a) = attrs {
                        data.attrs = a;
                    }
                }
            }
        }
        REC_JOURNAL => {
            let entry = read_journal_entry(&mut r)?;
            let seq = entry.seq;
            journal.push(entry);
            *resident_bytes += 8 + payload.len() as u64;
            if seq >= *next_seq {
                *next_seq = seq + 1;
            }
        }
        other => return Err(Error::Corrupt(format!("unknown record tag {other}"))),
    }
    Ok(())
}
