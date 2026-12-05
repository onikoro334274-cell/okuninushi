//! Search and journal integration tests: full-text search (Japanese bigrams),
//! vector similarity search, and the change journal.

use std::fs;
use std::path::PathBuf;

use omoikane::{ColType, Column, Db, Error, JournalOp, Patch, Value};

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

#[test]
fn full_text_search_japanese() {
    let dir = TestDir::new("fts");
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table("tickets", vec![Column::new("title", ColType::Text)])
        .unwrap();
    db.insert(
        "tickets",
        vec![Value::Text("ログイン画面のバグを直す".into())],
        "{}",
    )
    .unwrap(); // 1
    db.insert(
        "tickets",
        vec![Value::Text("ログイン履歴の表示".into())],
        "{}",
    )
    .unwrap(); // 2
    db.insert(
        "tickets",
        vec![Value::Text("レポート作成機能".into())],
        "{\"note\":\"緊急対応\"}",
    )
    .unwrap(); // 3

    // Bigram match: both login rows hit, unrelated row does not.
    let hits = db.full_text_search("tickets", "ログイン", None).unwrap();
    let ids: Vec<u64> = hits.iter().map(|h| h.row.rowid).collect();
    assert_eq!(ids, vec![1, 2]);

    // Longer query: the exact-phrase row ranks first.
    let hits = db
        .full_text_search("tickets", "ログイン画面", None)
        .unwrap();
    assert_eq!(hits[0].row.rowid, 1);
    assert!(hits.iter().all(|h| h.score > 0.0));
    if hits.len() > 1 {
        assert!(hits[0].score > hits[1].score);
    }

    // attrs string values are searchable too.
    let hits = db.full_text_search("tickets", "緊急", None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.rowid, 3);

    // Single-character query falls back to substring matching.
    let hits = db.full_text_search("tickets", "画", None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].row.rowid, 1);

    // No overlap at all -> no hits. Limit is honored.
    assert!(db
        .full_text_search("tickets", "宇宙旅行", None)
        .unwrap()
        .is_empty());
    let hits = db.full_text_search("tickets", "ログイン", Some(1)).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(matches!(
        db.full_text_search("tickets", "  ", None),
        Err(Error::Query(_))
    ));
}

#[test]
fn vector_search_cosine() {
    let dir = TestDir::new("vec");
    let db = Db::open(dir.db_path()).unwrap();
    db.create_table(
        "docs",
        vec![
            Column::new("name", ColType::Text),
            Column::new("embedding", ColType::Vector(3)),
        ],
    )
    .unwrap();
    let rows: Vec<(&str, Value)> = vec![
        ("x", Value::Vector(vec![1.0, 0.0, 0.0])),
        ("near-x", Value::Vector(vec![0.9, 0.1, 0.0])),
        ("y", Value::Vector(vec![0.0, 1.0, 0.0])),
        ("neg-x", Value::Vector(vec![-1.0, 0.0, 0.0])),
        ("none", Value::Null),
    ];
    for (name, v) in rows {
        db.insert("docs", vec![Value::Text(name.into()), v], "{}")
            .unwrap();
    }

    let hits = db.vector_search("docs", "embedding", &[1.0, 0.0, 0.0], 2).unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].row.rowid, 1);
    assert!((hits[0].score - 1.0).abs() < 1e-6);
    assert_eq!(hits[1].row.rowid, 2);
    assert!(hits[1].score > 0.99 && hits[1].score < 1.0);

    // Full ranking: Null rows are skipped, opposite vector is last.
    let hits = db
        .vector_search("docs", "embedding", &[1.0, 0.0, 0.0], 10)
        .unwrap();
    let ids: Vec<u64> = hits.iter().map(|h| h.row.rowid).collect();
    assert_eq!(ids, vec![1, 2, 3, 4]);
    assert!((hits[3].score + 1.0).abs() < 1e-6);

    // Errors: dimension mismatch, non-vector column, zero query.
    assert!(matches!(
        db.vector_search("docs", "embedding", &[1.0, 0.0], 5),
        Err(Error::VectorDimMismatch { .. })
    ));
    assert!(matches!(
        db.vector_search("docs", "name", &[1.0, 0.0, 0.0], 5),
        Err(Error::Query(_))
    ));
    assert!(matches!(
        db.vector_search("docs", "embedding", &[0.0, 0.0, 0.0], 5),
        Err(Error::Query(_))
    ));
}

#[test]
fn journal_records_changes() {
    let dir = TestDir::new("journal");
    let path = dir.db_path();
    let db = Db::open(&path).unwrap();
    db.create_table(
        "t",
        vec![
            Column::new("title", ColType::Text),
            Column::new("status", ColType::Text),
        ],
    )
    .unwrap();
    assert_eq!(db.latest_journal_seq(), 0);
    assert!(db.journal_since(0, None).is_empty());

    db.insert(
        "t",
        vec![Value::Text("a".into()), Value::Text("open".into())],
        "{}",
    )
    .unwrap(); // seq 1
    db.update_partial(
        "t",
        1,
        &Patch::new().set("status", Value::Text("doing".into())),
    )
    .unwrap(); // seq 2
    db.execute_sql("UPDATE t SET title = 'b' WHERE rowid = 1").unwrap(); // seq 3
    db.delete("t", 1).unwrap(); // seq 4

    let all = db.journal_since(0, None);
    assert_eq!(all.len(), 4);
    assert_eq!(db.latest_journal_seq(), 4);

    assert_eq!(all[0].op, JournalOp::Insert);
    assert!(all[0].before.is_none());
    assert_eq!(all[0].after.as_ref().unwrap().values[0], Value::Text("a".into()));

    assert_eq!(all[1].op, JournalOp::Update);
    assert_eq!(
        all[1].before.as_ref().unwrap().values[1],
        Value::Text("open".into())
    );
    assert_eq!(
        all[1].after.as_ref().unwrap().values[1],
        Value::Text("doing".into())
    );
    // The patch touched only status; title is identical before/after.
    assert_eq!(
        all[1].before.as_ref().unwrap().values[0],
        all[1].after.as_ref().unwrap().values[0]
    );

    assert_eq!(all[2].op, JournalOp::Update);
    assert_eq!(all[3].op, JournalOp::Delete);
    assert!(all[3].after.is_none());
    assert!(all.iter().all(|e| e.ts_micros > 0));

    // since / limit / per-row views.
    let tail = db.journal_since(2, None);
    assert_eq!(
        tail.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![3, 4]
    );
    assert_eq!(db.journal_since(0, Some(2)).len(), 2);
    assert_eq!(db.journal_for("t", 1).len(), 4);
    assert!(db.journal_for("t", 999).is_empty());

    // The journal survives a reopen, and seq keeps increasing.
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.journal_since(0, None).len(), 4);
    db.insert(
        "t",
        vec![Value::Text("c".into()), Value::Text("open".into())],
        "{}",
    )
    .unwrap();
    assert_eq!(db.latest_journal_seq(), 5);

    // ... and a compaction: data and journal both intact afterwards.
    db.compact().unwrap();
    assert_eq!(db.journal_since(0, None).len(), 5);
    assert_eq!(db.row_count("t").unwrap(), 1);
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.journal_since(0, None).len(), 5);
    let last = db.journal_since(4, None);
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].op, JournalOp::Insert);
    assert_eq!(last[0].after.as_ref().unwrap().values[0], Value::Text("c".into()));
}
