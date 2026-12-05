//! Omoikane — a small self-made database for Okuninushi.
//!
//! - Log-structured storage: every change is appended to a single
//!   `.omoikane` file as a CRC32-protected record. Updates append a new
//!   version of the row, deletes append a tombstone.
//! - Tables have typed columns (`Int / Float / Text / Bool / Timestamp /
//!   Json / Vector(n)`) and every row additionally carries free-form
//!   JSON extension attributes ("relational, but NoSQL-like").
//! - Live data is mirrored in memory (`BTreeMap` per table) and rebuilt
//!   at startup by replaying the file. A snapshot/compaction pass
//!   rewrites only the live data (plus schema extras and the journal)
//!   into a fresh file.
//! - Crash recovery: a record whose CRC does not match, or a truncated
//!   tail record, is cut off at open time; all complete records before
//!   it are recovered.
//! - Concurrency: a single `RwLock` gives one writer + many readers.
//!
//! Query layer: a SQL subset (SELECT with WHERE / ORDER BY /
//! LIMIT / OFFSET and simple INNER JOINs, INSERT, UPDATE, DELETE), a
//! structured JSON query API, secondary indexes, foreign-key checks,
//! and partial updates.
//!
//! AI-facing features: full-text search (character-bigram
//! based, suitable for Japanese), cosine-similarity vector search,
//! and a change journal recording every mutation with before/after
//! row states.
//!
//! Durability and performance: atomic batch writes (`Db::batch` — one append
//! + fsync per logical operation, incomplete batches discarded at
//! replay), the change journal archived into per-class segment
//! files with configurable retention (`DbConfig`), and full-text
//! search backed by an in-memory bigram inverted index (derived
//! data, rebuilt lazily, never persisted).

mod codec;
mod crc;
mod db;
mod error;
mod json;
mod query;
mod ishikoridome;
mod sql;
mod value;

pub use crc::Crc32;
pub use db::{
    Batch, Db, DbConfig, ForeignKey, JournalConfig, JournalEntry, JournalInfo, JournalOp,
    JournalSegmentInfo, Patch, Retention,
};
pub use error::{Error, Result};
pub use query::{CmpOp, Condition, Query, QueryRow, QueryRows, StatementResult};
pub use ishikoridome::{SearchHit, VectorHit};
pub use value::{ColType, Column, Row, Value};
