//! Batch / journal-retention integration tests: atomic batch writes
//! (including replay of complete / incomplete batches), SQL
//! multi-row atomicity, journal segment archival + retention, the
//! AI-actor journal mark, the inverted-index full-text search, and
//! standalone export.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use omoikane::{
    ColType, Column, Crc32, Db, DbConfig, JournalConfig, JournalOp, Retention, Value,
};

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> TestDir {
        let dir = std::env::temp_dir().join(format!("omoikane-perf-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }
    fn db_path(&self) -> PathBuf {
        self.0.join("test.omoikane")
    }
    /// Names of files in the test directory (sorted).
    fn file_names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn text_col() -> Vec<Column> {
    vec![Column::new("v", ColType::Text)]
}

fn tiny_segments(normal: Retention, ai: Retention) -> DbConfig {
    DbConfig {
        journal: JournalConfig {
            normal_retention: normal,
            ai_retention: ai,
            // One byte: every mutation leaves more journal than the
            // threshold, so archival runs after (nearly) every write.
            segment_max_bytes: 1,
        },
    }
}

// ---------------------------------------------------------------- batch

#[test]
fn batch_commits_atomically_and_journals() {
    let dir = TestDir::new("batch-commit");
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table("t", text_col()).unwrap();
    let (a, b) = db
        .batch(|bt| {
            let a = bt.insert("t", vec![Value::Text("one".into())], "{}")?;
            let b = bt.insert("t", vec![Value::Text("two".into())], "{}")?;
            // The batch sees its own staged writes.
            assert_eq!(bt.scan("t").unwrap().len(), 2);
            Ok((a, b))
        })
        .unwrap();
    assert_eq!(db.row_count("t").unwrap(), 2);
    assert!(db.get("t", a).unwrap().is_some());
    assert!(db.get("t", b).unwrap().is_some());
    // Both mutations were journaled.
    let entries = db.journal_since(0, None);
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| e.op == JournalOp::Insert));
    // And the batch survives a reopen (begin/commit replayed).
    drop(db);
    let db = Db::open(dir.db_path()).unwrap();
    assert_eq!(db.row_count("t").unwrap(), 2);
    assert_eq!(db.journal_since(0, None).len(), 2);
}

#[test]
fn batch_rolls_back_on_error() {
    let dir = TestDir::new("batch-rollback");
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table("t", text_col()).unwrap();
    let keep = db.insert("t", vec![Value::Text("keep".into())], "{}").unwrap();
    let journal_before = db.journal_since(0, None).len();
    let r: Result<(), omoikane::Error> = db.batch(|bt| {
        bt.insert("t", vec![Value::Text("temp".into())], "{}")?;
        bt.delete("t", keep)?;
        Err(omoikane::Error::Query("simulated failure".into()))
    });
    assert!(r.is_err());
    // Nothing of the batch is visible; the pre-existing row is back.
    assert_eq!(db.row_count("t").unwrap(), 1);
    assert!(db.get("t", keep).unwrap().is_some());
    assert_eq!(db.journal_since(0, None).len(), journal_before);
    // The rowid counter was rolled back too: the next insert reuses
    // the id the rolled-back insert had taken.
    let next = db.insert("t", vec![Value::Text("next".into())], "{}").unwrap();
    assert_eq!(next, keep + 1);
}

#[test]
fn batch_fk_child_can_reference_staged_parent() {
    let dir = TestDir::new("batch-fk");
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table("parent", text_col()).unwrap();
    db.create_table(
        "child",
        vec![
            Column::new("parent_id", ColType::Int),
            Column::new("v", ColType::Text),
        ],
    )
    .unwrap();
    db.add_foreign_key("child", "parent_id", "parent", "rowid")
        .unwrap();
    db.batch(|bt| {
        let p = bt.insert("parent", vec![Value::Text("p".into())], "{}")?;
        bt.insert(
            "child",
            vec![Value::Int(p as i64), Value::Text("c".into())],
            "{}",
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(db.row_count("child").unwrap(), 1);
}

// ---- raw frame crafting for replay-level batch tests ----

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut h = Crc32::new();
    h.update(payload);
    let mut out = Vec::new();
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&h.finish().to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn push_string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// An Insert record payload for table `t` (single Int column "n").
fn insert_payload(rowid: u64, v: i64) -> Vec<u8> {
    let mut p = vec![2u8]; // REC_INSERT
    push_string(&mut p, "t");
    p.extend_from_slice(&rowid.to_le_bytes());
    p.extend_from_slice(&1u32.to_le_bytes());
    p.push(1u8); // value tag: Int
    p.extend_from_slice(&v.to_le_bytes());
    push_string(&mut p, "{}");
    p
}

fn marker_payload(tag: u8, id: u64) -> Vec<u8> {
    let mut p = vec![tag];
    p.extend_from_slice(&id.to_le_bytes());
    p
}

fn append_bytes(path: &PathBuf, bytes: &[u8]) {
    let mut f = fs::OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(bytes).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn incomplete_batch_is_discarded_at_replay() {
    let dir = TestDir::new("batch-torn");
    let path = dir.db_path();
    {
        let db = Db::open(&path).unwrap();
        db.create_table("t", vec![Column::new("n", ColType::Int)])
            .unwrap();
        db.insert("t", vec![Value::Int(1)], "{}").unwrap();
    }
    let committed_len = fs::metadata(&path).unwrap().len();
    // Append a batch begin + an insert, but no commit (crash
    // mid-commit): the insert must not appear, and the file must be
    // truncated back to the committed prefix.
    let mut tail = frame(&marker_payload(11, 7));
    tail.extend_from_slice(&frame(&insert_payload(99, 42)));
    append_bytes(&path, &tail);
    {
        let db = Db::open(&path).unwrap();
        assert_eq!(db.row_count("t").unwrap(), 1);
        assert!(db.get("t", 99).unwrap().is_none());
    }
    assert_eq!(fs::metadata(&path).unwrap().len(), committed_len);
    // A complete batch with a matching commit id *is* applied.
    let mut tail = frame(&marker_payload(11, 8));
    tail.extend_from_slice(&frame(&insert_payload(99, 42)));
    tail.extend_from_slice(&frame(&marker_payload(12, 8)));
    append_bytes(&path, &tail);
    {
        let db = Db::open(&path).unwrap();
        assert_eq!(db.row_count("t").unwrap(), 2);
        assert!(db.get("t", 99).unwrap().is_some());
    }
    // A commit with a mismatched id discards the batch as well.
    let mut tail = frame(&marker_payload(11, 9));
    tail.extend_from_slice(&frame(&insert_payload(100, 43)));
    tail.extend_from_slice(&frame(&marker_payload(12, 10)));
    append_bytes(&path, &tail);
    {
        let db = Db::open(&path).unwrap();
        assert!(db.get("t", 100).unwrap().is_none());
    }
}

#[test]
fn sql_multi_row_insert_is_atomic() {
    let dir = TestDir::new("sql-atomic");
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table("t", vec![Column::new("n", ColType::Int)])
        .unwrap();
    // The second tuple fails type checking; the first must not land.
    let r = db.execute_sql("INSERT INTO t VALUES (1), ('x')");
    assert!(r.is_err());
    assert_eq!(db.row_count("t").unwrap(), 0);
    db.execute_sql("INSERT INTO t VALUES (1), (2)").unwrap();
    assert_eq!(db.row_count("t").unwrap(), 2);
}

// ---------------------------------------------------------------- journal

#[test]
fn journal_archives_to_segments_and_survives_reopen() {
    let dir = TestDir::new("journal-archive");
    let cfg = tiny_segments(Retention::Forever, Retention::Forever);
    let path = dir.db_path();
    {
        let db = Db::open_with_config(&path, cfg.clone()).unwrap();
        db.create_table("t", text_col()).unwrap();
        for i in 0..5 {
            db.insert("t", vec![Value::Text(format!("row {i}"))], "{}")
                .unwrap();
        }
        let info = db.journal_info();
        assert!(!info.segments.is_empty(), "expected archived segments");
        assert_eq!(info.resident_bytes, 0);
        assert_eq!(info.entries, 5);
    }
    let names = dir.file_names();
    assert!(
        names.iter().any(|n| n.contains(".jrn-")),
        "expected a .jrn- segment file, got {names:?}"
    );
    // Reopen: the journal is loaded back from the segments.
    let db = Db::open_with_config(&path, cfg).unwrap();
    assert_eq!(db.journal_since(0, None).len(), 5);
    assert_eq!(db.row_count("t").unwrap(), 5);
}

#[test]
fn journal_retention_prunes_expired_segments() {
    let dir = TestDir::new("journal-retention");
    // Normal entries expire immediately (0 days); AI entries are
    // kept forever.
    let cfg = tiny_segments(Retention::Days(0), Retention::Forever);
    let path = dir.db_path();
    {
        let db = Db::open_with_config(&path, cfg.clone()).unwrap();
        db.create_table("t", text_col()).unwrap();
        db.insert("t", vec![Value::Text("normal".into())], "{}")
            .unwrap();
        db.set_journal_ai(true);
        db.insert("t", vec![Value::Text("ai".into())], "{}").unwrap();
        db.set_journal_ai(false);
        // Note: with a 0-day retention the normal segment is pruned
        // as soon as it is archived, so only the end state (after a
        // reopen) is asserted here.
    }
    // Reopen: the normal segment is pruned (file and entries), the
    // AI segment is retained.
    let db = Db::open_with_config(&path, cfg).unwrap();
    let entries = db.journal_since(0, None);
    assert_eq!(entries.len(), 1);
    assert!(entries[0].ai);
    let names = dir.file_names();
    assert!(names.iter().any(|n| n.contains(".jai-")), "got {names:?}");
    assert!(!names.iter().any(|n| n.contains(".jrn-")), "got {names:?}");
}

#[test]
fn journal_ai_mark_follows_actor_context() {
    let dir = TestDir::new("journal-ai");
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table("t", text_col()).unwrap();
    db.insert("t", vec![Value::Text("human".into())], "{}").unwrap();
    db.set_journal_ai(true);
    db.insert("t", vec![Value::Text("agent".into())], "{}").unwrap();
    db.batch(|bt| {
        bt.insert("t", vec![Value::Text("agent2".into())], "{}")?;
        Ok(())
    })
    .unwrap();
    db.set_journal_ai(false);
    let flags: Vec<bool> = db.journal_since(0, None).iter().map(|e| e.ai).collect();
    assert_eq!(flags, vec![false, true, true]);
}

#[test]
fn compact_archives_journal_out_of_main_file() {
    let dir = TestDir::new("journal-compact");
    let path = dir.db_path();
    let db = Db::open(&path).unwrap();
    db.create_table("t", text_col()).unwrap();
    for i in 0..3 {
        db.insert("t", vec![Value::Text(format!("x{i}"))], "{}")
            .unwrap();
    }
    assert!(db.journal_info().resident_bytes > 0);
    db.compact().unwrap();
    let info = db.journal_info();
    assert_eq!(info.resident_bytes, 0);
    assert_eq!(info.entries, 3);
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.journal_since(0, None).len(), 3);
    assert_eq!(db.row_count("t").unwrap(), 3);
}

#[test]
fn export_standalone_carries_data_and_journal() {
    let dir = TestDir::new("export");
    let cfg = tiny_segments(Retention::Forever, Retention::Forever);
    let db = Db::open_with_config(dir.db_path(), cfg).unwrap();
    db.create_table("t", text_col()).unwrap();
    db.insert("t", vec![Value::Text("one".into())], "{}").unwrap();
    db.insert("t", vec![Value::Text("two".into())], "{}").unwrap();
    // Journal is in segments at this point; the export must still
    // carry it in the single output file.
    assert!(!db.journal_info().segments.is_empty());
    let out = dir.0.join("copy.omoikane");
    db.export_standalone(&out).unwrap();
    drop(db);
    let copy = Db::open(&out).unwrap();
    assert_eq!(copy.row_count("t").unwrap(), 2);
    assert_eq!(copy.journal_since(0, None).len(), 2);
}

// ---------------------------------------------------------------- search

#[test]
fn fts_index_normalizes_and_stays_in_sync() {
    let dir = TestDir::new("fts-index");
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table("docs", text_col()).unwrap();
    let a = db
        .insert("docs", vec![Value::Text("Rust Programming Guide".into())], "{}")
        .unwrap();
    let b = db
        .insert("docs", vec![Value::Text("rust systems notes".into())], "{}")
        .unwrap();
    db.insert("docs", vec![Value::Text("検索エンジンの設計".into())], "{}")
        .unwrap();
    // Case-insensitive through the shared normalization.
    let hits = db.full_text_search("docs", "RUST", None).unwrap();
    let ids: Vec<u64> = hits.iter().map(|h| h.row.rowid).collect();
    assert_eq!(ids, vec![a, b]);
    // Single-character query degrades to a substring search.
    let hits = db.full_text_search("docs", "検", None).unwrap();
    assert_eq!(hits.len(), 1);
    // Update: the old text stops hitting, the new text hits (the
    // index is maintained on the mutation paths).
    db.update(
        "docs",
        a,
        vec![Value::Text("Go Programming Guide".into())],
        "{}",
    )
    .unwrap();
    let hits = db.full_text_search("docs", "rust", None).unwrap();
    let ids: Vec<u64> = hits.iter().map(|h| h.row.rowid).collect();
    assert_eq!(ids, vec![b]);
    let hits = db.full_text_search("docs", "go", None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.rowid, a);
    // Delete: no more hits.
    db.delete("docs", b).unwrap();
    let hits = db.full_text_search("docs", "rust", None).unwrap();
    assert!(hits.is_empty());
    // Search after reopen rebuilds the index from live rows.
    drop(db);
    let db = Db::open(dir.db_path()).unwrap();
    let hits = db.full_text_search("docs", "go", None).unwrap();
    assert_eq!(hits.len(), 1);
}
