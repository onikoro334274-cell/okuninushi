//! Storage integration tests: persistence, update/delete durability,
//! crash recovery from a torn tail, compaction integrity, validation,
//! and a light concurrency smoke test.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use omoikane::{ColType, Column, Db, Error, Value};

/// A unique temporary directory that cleans itself up on drop.
struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> TestDir {
        let dir = std::env::temp_dir().join(format!("omoikane-it-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }
    fn db_path(&self) -> PathBuf {
        self.0.join("test.omoikane")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample_columns() -> Vec<Column> {
    vec![
        Column::new("id_ext", ColType::Int),
        Column::new("score", ColType::Float),
        Column::new("title", ColType::Text),
        Column::new("done", ColType::Bool),
        Column::new("created", ColType::Timestamp),
        Column::new("meta", ColType::Json),
        Column::new("embedding", ColType::Vector(3)),
    ]
}

fn sample_values(n: i64) -> Vec<Value> {
    vec![
        Value::Int(n),
        Value::Float(n as f64 + 0.5),
        Value::Text(format!("title-{n}")),
        Value::Bool(n % 2 == 0),
        Value::Timestamp(1_700_000_000_000_000 + n),
        Value::Json(format!("{{\"n\":{n}}}")),
        Value::Vector(vec![n as f32, 0.25, -1.5]),
    ]
}

#[test]
fn persistence_roundtrip_all_types() {
    let dir = TestDir::new("roundtrip");
    let path = dir.db_path();
    {
        let db = Db::open(&path).unwrap();
        db.create_table("items", sample_columns()).unwrap();
        let id1 = db
            .insert("items", sample_values(1), "{\"tag\":\"a\"}")
            .unwrap();
        let id2 = db.insert("items", sample_values(2), "{}").unwrap();
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        // Null is accepted for any column.
        let mut with_null = sample_values(3);
        with_null[2] = Value::Null;
        let id3 = db.insert("items", with_null, "{}").unwrap();
        assert_eq!(id3, 3);
    }
    // Reopen: everything must come back exactly.
    let db = Db::open(&path).unwrap();
    assert_eq!(db.table_names(), vec!["items".to_string()]);
    assert_eq!(db.schema("items").unwrap(), sample_columns());
    let row = db.get("items", 1).unwrap().unwrap();
    assert_eq!(row.values, sample_values(1));
    assert_eq!(row.attrs, "{\"tag\":\"a\"}");
    let all = db.scan("items").unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[1].values, sample_values(2));
    assert_eq!(all[2].values[2], Value::Null);
    assert!(db.get("items", 999).unwrap().is_none());
}

#[test]
fn update_and_delete_survive_reopen() {
    let dir = TestDir::new("upd-del");
    let path = dir.db_path();
    {
        let db = Db::open(&path).unwrap();
        db.create_table("t", sample_columns()).unwrap();
        db.insert("t", sample_values(1), "{}").unwrap();
        db.insert("t", sample_values(2), "{}").unwrap();
        db.insert("t", sample_values(3), "{}").unwrap();
        assert!(db
            .update("t", 2, sample_values(20), "{\"edited\":true}")
            .unwrap());
        assert!(db.delete("t", 1).unwrap());
        // Updating/deleting a missing row reports false, writes nothing.
        assert!(!db.update("t", 42, sample_values(1), "{}").unwrap());
        assert!(!db.delete("t", 42).unwrap());
    }
    let db = Db::open(&path).unwrap();
    assert!(db.get("t", 1).unwrap().is_none());
    let row2 = db.get("t", 2).unwrap().unwrap();
    assert_eq!(row2.values, sample_values(20));
    assert_eq!(row2.attrs, "{\"edited\":true}");
    let ids: Vec<u64> = db.scan("t").unwrap().iter().map(|r| r.rowid).collect();
    assert_eq!(ids, vec![2, 3]);
}

#[test]
fn crash_recovery_from_trailing_garbage() {
    let dir = TestDir::new("crash-garbage");
    let path = dir.db_path();
    {
        let db = Db::open(&path).unwrap();
        db.create_table("t", sample_columns()).unwrap();
        db.insert("t", sample_values(1), "{}").unwrap();
        db.insert("t", sample_values(2), "{}").unwrap();
    }
    let good_len = fs::metadata(&path).unwrap().len();
    // Simulate a torn write: partial record header + junk bytes.
    {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&[0xDE, 0xAD, 0xBE]).unwrap();
        f.write_all(b"partial-junk").unwrap();
        f.sync_all().unwrap();
    }
    assert!(fs::metadata(&path).unwrap().len() > good_len);
    {
        let db = Db::open(&path).unwrap();
        // Intact records recovered; file truncated back to the good end.
        assert_eq!(db.row_count("t").unwrap(), 2);
        assert_eq!(db.get("t", 2).unwrap().unwrap().values, sample_values(2));
        assert_eq!(fs::metadata(&path).unwrap().len(), good_len);
        // And the DB is fully writable after recovery.
        let id = db.insert("t", sample_values(3), "{}").unwrap();
        assert_eq!(id, 3);
    }
    let db = Db::open(&path).unwrap();
    assert_eq!(db.row_count("t").unwrap(), 3);
}

#[test]
fn crash_recovery_from_bad_crc_record() {
    let dir = TestDir::new("crash-crc");
    let path = dir.db_path();
    {
        let db = Db::open(&path).unwrap();
        db.create_table("t", sample_columns()).unwrap();
        db.insert("t", sample_values(1), "{}").unwrap();
    }
    let good_len = fs::metadata(&path).unwrap().len();
    // Append a complete-looking frame whose CRC does not match.
    {
        let payload = b"\x02fake-record-payload";
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&(payload.len() as u32).to_le_bytes()).unwrap();
        f.write_all(&0x1234_5678u32.to_le_bytes()).unwrap(); // wrong CRC
        f.write_all(payload).unwrap();
        f.sync_all().unwrap();
    }
    let db = Db::open(&path).unwrap();
    assert_eq!(db.row_count("t").unwrap(), 1);
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len);
}

#[test]
fn compaction_preserves_live_data() {
    let dir = TestDir::new("compact");
    let path = dir.db_path();
    let db = Db::open(&path).unwrap();
    db.create_table("t", sample_columns()).unwrap();
    for n in 1..=30 {
        db.insert("t", sample_values(n), "{}").unwrap();
    }
    // Churn: several full-row updates per row, then delete a third.
    for round in 0..4 {
        for n in 1..=30 {
            db.update("t", n as u64, sample_values(100 + round), "{}")
                .unwrap();
        }
    }
    for n in (1..=30).step_by(3) {
        db.delete("t", n as u64).unwrap();
    }
    let before = db.scan("t").unwrap();
    let size_before = fs::metadata(&path).unwrap().len();
    db.compact().unwrap();
    let size_after = fs::metadata(&path).unwrap().len();
    assert!(
        size_after < size_before,
        "compaction should shrink the file ({size_after} !< {size_before})"
    );
    assert_eq!(db.scan("t").unwrap(), before);
    drop(db);
    // And after a reopen the compacted state is identical.
    let db = Db::open(&path).unwrap();
    assert_eq!(db.scan("t").unwrap(), before);
    assert_eq!(db.row_count("t").unwrap(), 20);
}

#[test]
fn rowid_not_reused_after_delete_compact_reopen() {
    let dir = TestDir::new("rowid");
    let path = dir.db_path();
    {
        let db = Db::open(&path).unwrap();
        db.create_table("t", sample_columns()).unwrap();
        assert_eq!(db.insert("t", sample_values(1), "{}").unwrap(), 1);
        assert_eq!(db.insert("t", sample_values(2), "{}").unwrap(), 2);
        assert_eq!(db.insert("t", sample_values(3), "{}").unwrap(), 3);
        assert!(db.delete("t", 3).unwrap());
        db.compact().unwrap();
    }
    let db = Db::open(&path).unwrap();
    // The TableState record written by compaction carries next_rowid=4.
    assert_eq!(db.insert("t", sample_values(4), "{}").unwrap(), 4);
}

#[test]
fn validation_errors() {
    let dir = TestDir::new("validate");
    let path = dir.db_path();
    let db = Db::open(&path).unwrap();
    db.create_table("t", sample_columns()).unwrap();

    // Duplicate table.
    assert!(matches!(
        db.create_table("t", sample_columns()),
        Err(Error::TableExists(_))
    ));
    // Unknown table.
    assert!(matches!(
        db.insert("nope", sample_values(1), "{}"),
        Err(Error::TableNotFound(_))
    ));
    assert!(matches!(db.get("nope", 1), Err(Error::TableNotFound(_))));
    assert!(matches!(db.scan("nope"), Err(Error::TableNotFound(_))));

    // Wrong number of values.
    assert!(matches!(
        db.insert("t", vec![Value::Int(1)], "{}"),
        Err(Error::ColumnCountMismatch {
            expected: 7,
            got: 1
        })
    ));

    // Wrong type for a column.
    let mut bad_type = sample_values(1);
    bad_type[0] = Value::Text("not an int".into());
    assert!(matches!(
        db.insert("t", bad_type, "{}"),
        Err(Error::TypeMismatch { .. })
    ));

    // Vector with the wrong dimension.
    let mut bad_vec = sample_values(1);
    bad_vec[6] = Value::Vector(vec![1.0, 2.0]);
    assert!(matches!(
        db.insert("t", bad_vec, "{}"),
        Err(Error::VectorDimMismatch {
            expected: 3,
            got: 2,
            ..
        })
    ));

    // Bad schemas.
    assert!(matches!(
        db.create_table("empty", vec![]),
        Err(Error::InvalidSchema(_))
    ));
    assert!(matches!(
        db.create_table(
            "dup",
            vec![
                Column::new("a", ColType::Int),
                Column::new("a", ColType::Text)
            ]
        ),
        Err(Error::InvalidSchema(_))
    ));
    assert!(matches!(
        db.create_table("zerovec", vec![Column::new("v", ColType::Vector(0))]),
        Err(Error::InvalidSchema(_))
    ));

    // Failed inserts must not consume rowids.
    assert_eq!(db.insert("t", sample_values(9), "{}").unwrap(), 1);
}

#[test]
fn concurrent_readers_and_single_writer() {
    let dir = TestDir::new("concurrent");
    let path = dir.db_path();
    let db = Arc::new(Db::open(&path).unwrap());
    db.create_table("t", sample_columns()).unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let db = Arc::clone(&db);
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            for n in 1..=50 {
                db.insert("t", sample_values(n), "{}").unwrap();
            }
            done.store(true, Ordering::SeqCst);
        })
    };
    let mut readers = Vec::new();
    for _ in 0..4 {
        let db = Arc::clone(&db);
        let done = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                let rows = db.scan("t").unwrap();
                assert!(rows.len() <= 50);
                let _ = db.get("t", 1).unwrap();
            }
        }));
    }
    writer.join().unwrap();
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(db.row_count("t").unwrap(), 50);
}
