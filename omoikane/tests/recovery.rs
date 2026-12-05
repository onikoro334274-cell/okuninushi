//! Recovery-focused tests: torn writes in the middle of a frame,
//! corruption in the middle of the log, degenerate files (empty,
//! partial header, foreign content). Complements phase_a.rs, which
//! covers trailing garbage and bad-CRC tails.

use std::fs::{self, OpenOptions};
use std::path::PathBuf;

use omoikane::{ColType, Column, Db, Value};

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> TestDir {
        let dir = std::env::temp_dir().join(format!("omoikane-rec-{}-{name}", std::process::id()));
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

fn cols() -> Vec<Column> {
    vec![
        Column::new("n", ColType::Int),
        Column::new("title", ColType::Text),
    ]
}

fn vals(n: i64) -> Vec<Value> {
    vec![Value::Int(n), Value::Text(format!("row-{n}"))]
}

fn seed(path: &PathBuf, rows: i64) {
    let db = Db::open(path).unwrap();
    db.create_table("t", cols()).unwrap();
    for i in 1..=rows {
        db.insert("t", vals(i), "{}").unwrap();
    }
}

/// The file is cut in the middle of the last append (a torn write,
/// e.g. power loss while appending). Reopening must keep the intact
/// prefix, drop the torn append, truncate the file to the last valid
/// end, and stay writable.
#[test]
fn torn_write_mid_frame_is_dropped() {
    let dir = TestDir::new("mid-frame");
    let path = dir.db_path();
    let len_after_two;
    {
        let db = Db::open(&path).unwrap();
        db.create_table("t", cols()).unwrap();
        db.insert("t", vals(1), "{}").unwrap();
        db.insert("t", vals(2), "{}").unwrap();
        len_after_two = fs::metadata(&path).unwrap().len();
        db.insert("t", vals(3), "{}").unwrap();
    }
    // Cut the file 5 bytes into the third insert's append: only a
    // partial frame header of that append survives.
    let f = OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(len_after_two + 5).unwrap();
    drop(f);

    let db = Db::open(&path).unwrap();
    assert_eq!(db.row_count("t").unwrap(), 2);
    assert_eq!(db.get("t", 1).unwrap().unwrap().values, vals(1));
    assert_eq!(db.get("t", 2).unwrap().unwrap().values, vals(2));
    assert!(db.get("t", 3).unwrap().is_none());
    // File was truncated back to the end of the second insert.
    assert_eq!(fs::metadata(&path).unwrap().len(), len_after_two);
    // Still writable, and the new row survives another reopen.
    db.insert("t", vals(99), "{}").unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.row_count("t").unwrap(), 3);
}

/// A bit flip inside an early record invalidates that record and
/// everything after it (the log is a chain: later records may depend
/// on earlier ones). Records before the corruption survive.
#[test]
fn mid_file_corruption_drops_the_tail() {
    let dir = TestDir::new("mid-file");
    let path = dir.db_path();
    seed(&path, 1);
    let len_after_first = fs::metadata(&path).unwrap().len();
    {
        let db = Db::open(&path).unwrap();
        db.insert("t", vals(2), "{}").unwrap();
        db.insert("t", vals(3), "{}").unwrap();
    }
    // Flip one byte inside record 2's payload (just past its header).
    let mut bytes = fs::read(&path).unwrap();
    let pos = len_after_first as usize + 8 + 2;
    bytes[pos] ^= 0xFF;
    fs::write(&path, &bytes).unwrap();

    let db = Db::open(&path).unwrap();
    assert_eq!(db.row_count("t").unwrap(), 1);
    assert_eq!(db.get("t", 1).unwrap().unwrap().values, vals(1));
    // The file was truncated back to the end of record 1.
    assert_eq!(fs::metadata(&path).unwrap().len(), len_after_first);
}

/// An empty file (crash right after creation) opens as a fresh DB.
#[test]
fn empty_file_opens_fresh() {
    let dir = TestDir::new("empty");
    let path = dir.db_path();
    fs::write(&path, b"").unwrap();
    let db = Db::open(&path).unwrap();
    db.create_table("t", cols()).unwrap();
    db.insert("t", vals(1), "{}").unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.row_count("t").unwrap(), 1);
}

/// A file holding only a partial magic header (crash during the very
/// first write) is reinitialized instead of failing.
#[test]
fn partial_header_opens_fresh() {
    let dir = TestDir::new("partial-header");
    let path = dir.db_path();
    fs::write(&path, b"OMO").unwrap();
    let db = Db::open(&path).unwrap();
    db.create_table("t", cols()).unwrap();
    db.insert("t", vals(7), "{}").unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.get("t", 1).unwrap().unwrap().values, vals(7));
}

/// A file that is not an Omoikane file at all is rejected with an error,
/// never silently overwritten.
#[test]
fn foreign_file_is_rejected() {
    let dir = TestDir::new("foreign");
    let path = dir.db_path();
    let original = b"this is definitely not an omoikane file........";
    fs::write(&path, original).unwrap();
    let err = match Db::open(&path) {
        Ok(_) => panic!("a foreign file must not open as an Omoikane database"),
        Err(e) => e,
    };
    assert!(format!("{err}").contains("bad magic"), "unexpected error: {err}");
    // The foreign content is left untouched.
    assert_eq!(fs::read(&path).unwrap(), original);
}
