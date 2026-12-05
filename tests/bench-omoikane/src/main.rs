//! Omoikane micro-benchmark driver.
//!
//! Modes:
//!   insert <dbfile> <n>            fresh DB, insert n docs rows, report throughput
//!   full   <dir>    <scale>        full suite at the given row scale:
//!                                  insert / get / scan / query (index off & on) /
//!                                  partial update / full-text search / vector
//!                                  search / reopen (replay) time / compaction
//!
//! Every measurement is printed as one `key=value` line so the Python
//! orchestrator (tests/perf_check.py) can collect results. Data is
//! generated deterministically (a small LCG) so runs are comparable.

use omoikane::{CmpOp, ColType, Column, Condition, Db, Patch, Query, Value};
use std::path::{Path, PathBuf};
use std::time::Instant;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs[xs.len() / 2]
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// Total bytes of a database "family" in `dir`: the main file plus
/// its journal segment files (`<name>.jrn-*` / `<name>.jai-*`).
fn dir_total_for(dir: &Path, base: &str) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == base || name.starts_with(&format!("{base}.")) {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

const BODY: &str = "これはパフォーマンス測定用の本文です。全文検索のテストデータを兼ねています。\
                    障害対応の手順と確認事項を記録し、担当者間で共有するための文章です。";

fn docs_schema(db: &Db) {
    db.create_table(
        "docs",
        vec![
            Column::new("title", ColType::Text),
            Column::new("body", ColType::Text),
            Column::new("status", ColType::Int),
            Column::new("author", ColType::Text),
            Column::new("created", ColType::Int),
        ],
    )
    .unwrap();
}

fn doc_values(i: u64) -> (Vec<Value>, String) {
    let mut body = BODY.repeat(3);
    if i % 100 == 0 {
        body.push_str("レアキーワードを含む特別な文書。");
    }
    let values = vec![
        Value::Text(format!("チケット{}の件", i)),
        Value::Text(body),
        Value::Int((i % 5) as i64),
        Value::Text(format!("user{}", i % 1000)),
        Value::Int(1_700_000_000 + i as i64),
    ];
    let attrs = format!("{{\"priority\":{},\"tag\":\"t{}\"}}", i % 4, i % 10);
    (values, attrs)
}

fn insert_docs(db: &Db, n: u64) -> f64 {
    let t = Instant::now();
    for i in 0..n {
        let (v, a) = doc_values(i);
        db.insert("docs", v, &a).unwrap();
    }
    t.elapsed().as_secs_f64()
}

fn mode_insert(path: &Path, n: u64) {
    if path.exists() {
        std::fs::remove_file(path).unwrap();
    }
    let db = Db::open(path).unwrap();
    docs_schema(&db);
    let secs = insert_docs(&db, n);
    println!("insert_n={}", n);
    println!("insert_sec={:.3}", secs);
    println!("insert_rows_per_sec={:.0}", n as f64 / secs);
    println!("file_bytes={}", file_len(path));
}

fn timed_query(db: &Db, cond: Condition) -> (f64, usize) {
    let mut times = Vec::new();
    let mut count = 0;
    for _ in 0..5 {
        let t = Instant::now();
        let rows = db
            .query(&Query::new("docs").where_(cond.clone()))
            .unwrap();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        count = rows.rows.len();
    }
    (median(times), count)
}

/// Insert `n` docs rows through the batch API, `batch_size` rows per
/// batch (one fsync per batch). Reports rows/sec.
fn mode_batch(path: &Path, n: u64, batch_size: u64) {
    if path.exists() {
        std::fs::remove_file(path).unwrap();
    }
    let db = Db::open(path).unwrap();
    docs_schema(&db);
    let t = Instant::now();
    let mut i = 0u64;
    while i < n {
        let end = (i + batch_size).min(n);
        db.batch(|b| {
            for j in i..end {
                let (v, a) = doc_values(j);
                b.insert("docs", v, &a)?;
            }
            Ok(())
        })
        .unwrap();
        i = end;
    }
    let secs = t.elapsed().as_secs_f64();
    println!("batch_n={}", n);
    println!("batch_size={}", batch_size);
    println!("batch_sec={:.3}", secs);
    println!("batch_rows_per_sec={:.0}", n as f64 / secs);
    println!("file_bytes={}", file_len(path));
}

/// Open an existing docs DB in `dir` (loaded beforehand, e.g. via the
/// batch mode) and run the read-side measurements only: get / scan /
/// equality + range queries / FTS / reopen. If a vecs DB exists in the
/// same dir, vector search is measured too.
fn mode_open(dir: &Path) {
    let mut rng = Rng(0x5eed_1234_5678_9abc);
    let docs_path = dir.join("docs.omoikane");
    let db = Db::open(&docs_path).unwrap();
    let scale = db.row_count("docs").unwrap() as u64;
    println!("open_rows={}", scale);

    let t = Instant::now();
    let gets = 2000u64;
    for _ in 0..gets {
        let id = 1 + rng.below(scale);
        let row = db.get("docs", id).unwrap();
        assert!(row.is_some());
    }
    println!("get_avg_us={:.1}", t.elapsed().as_secs_f64() * 1e6 / gets as f64);

    let t = Instant::now();
    let rows = db.scan("docs").unwrap();
    println!("scan_ms={:.1}", t.elapsed().as_secs_f64() * 1000.0);
    drop(rows);

    let (ms, cnt) = timed_query(&db, Condition::cmp("status", CmpOp::Eq, Value::Int(3)));
    println!("query_status_noidx_ms={:.2}", ms);
    println!("query_status_hits={}", cnt);
    let base = 1_700_000_000i64;
    let (ms, cnt) = timed_query(
        &db,
        Condition::and(vec![
            Condition::cmp("created", CmpOp::Ge, Value::Int(base + (scale / 4) as i64)),
            Condition::cmp("created", CmpOp::Lt, Value::Int(base + (scale / 2) as i64)),
        ]),
    );
    println!("range_noidx_ms={:.2}", ms);
    println!("range_hits={}", cnt);

    for (label, q) in [("common", "全文検索"), ("rare", "レアキーワード")] {
        let mut times = Vec::new();
        let mut hits = 0;
        for _ in 0..5 {
            let t = Instant::now();
            let r = db.full_text_search("docs", q, Some(20)).unwrap();
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            hits = r.len();
        }
        println!("fts_{}_ms={:.2}", label, median(times));
        println!("fts_{}_hits={}", label, hits);
    }
    drop(db);

    let t = Instant::now();
    let db = Db::open(&docs_path).unwrap();
    println!("reopen_ms={:.1}", t.elapsed().as_secs_f64() * 1000.0);
    drop(db);

    let vec_path = dir.join("vecs.omoikane");
    if vec_path.exists() {
        let db = Db::open(&vec_path).unwrap();
        let mut vrng = Rng(0xabcd_ef01_2345_6789);
        let query: Vec<f32> = (0..128)
            .map(|_| (vrng.below(2000) as f32 / 1000.0) - 1.0)
            .collect();
        let mut times = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            let hits = db.vector_search("vecs", "embedding", &query, 10).unwrap();
            assert_eq!(hits.len(), 10);
            times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        println!("vec_search_ms={:.2}", median(times));
        drop(db);
    }
}

/// Batch-load `n` 128-dim vectors into vecs.omoikane in `dir`.
fn mode_loadvec(dir: &Path, n: u64) {
    std::fs::create_dir_all(dir).unwrap();
    let vec_path = dir.join("vecs.omoikane");
    if vec_path.exists() {
        std::fs::remove_file(&vec_path).unwrap();
    }
    let db = Db::open(&vec_path).unwrap();
    db.create_table(
        "vecs",
        vec![
            Column::new("embedding", ColType::Vector(128)),
            Column::new("label", ColType::Text),
        ],
    )
    .unwrap();
    let mut vrng = Rng(0xabcd_ef01_2345_6789);
    let t = Instant::now();
    let mut i = 0u64;
    while i < n {
        let end = (i + 1000).min(n);
        db.batch(|b| {
            for j in i..end {
                let v: Vec<f32> = (0..128)
                    .map(|_| (vrng.below(2000) as f32 / 1000.0) - 1.0)
                    .collect();
                b.insert(
                    "vecs",
                    vec![Value::Vector(v), Value::Text(format!("doc{}", j))],
                    "{}",
                )?;
            }
            Ok(())
        })
        .unwrap();
        i = end;
    }
    println!("vec_batchload_rows_per_sec={:.0}", n as f64 / t.elapsed().as_secs_f64());
}

fn mode_full(dir: &Path, scale: u64) {
    std::fs::create_dir_all(dir).unwrap();
    let mut rng = Rng(0x5eed_1234_5678_9abc);

    // ---------- docs table ----------
    let docs_path = dir.join("docs.omoikane");
    if docs_path.exists() {
        std::fs::remove_file(&docs_path).unwrap();
    }
    let db = Db::open(&docs_path).unwrap();
    docs_schema(&db);
    let secs = insert_docs(&db, scale);
    println!("docs_insert_rows_per_sec={:.0}", scale as f64 / secs);
    println!("docs_file_bytes={}", file_len(&docs_path));
    println!("docs_total_bytes={}", dir_total_for(dir, "docs.omoikane"));

    // get by rowid (random)
    let t = Instant::now();
    let gets = 2000u64;
    for _ in 0..gets {
        let id = 1 + rng.below(scale);
        let row = db.get("docs", id).unwrap();
        assert!(row.is_some());
    }
    let get_us = t.elapsed().as_secs_f64() * 1e6 / gets as f64;
    println!("get_avg_us={:.1}", get_us);

    // full scan
    let t = Instant::now();
    let rows = db.scan("docs").unwrap();
    println!("scan_ms={:.1}", t.elapsed().as_secs_f64() * 1000.0);
    println!("scan_rows={}", rows.len());
    drop(rows);

    // equality queries without index
    let (ms, cnt) = timed_query(
        &db,
        Condition::cmp("status", CmpOp::Eq, Value::Int(3)),
    );
    println!("query_status_noidx_ms={:.2}", ms);
    println!("query_status_hits={}", cnt);
    let (ms, cnt) = timed_query(
        &db,
        Condition::cmp("author", CmpOp::Eq, Value::Text("user42".to_string())),
    );
    println!("query_author_noidx_ms={:.2}", ms);
    println!("query_author_hits={}", cnt);

    // range query on `created` (no index): middle quarter of the range
    let base = 1_700_000_000i64;
    let (ms, cnt) = timed_query(
        &db,
        Condition::and(vec![
            Condition::cmp("created", CmpOp::Ge, Value::Int(base + (scale / 4) as i64)),
            Condition::cmp("created", CmpOp::Lt, Value::Int(base + (scale / 2) as i64)),
        ]),
    );
    println!("range_noidx_ms={:.2}", ms);
    println!("range_hits={}", cnt);

    // create indexes, then repeat
    let t = Instant::now();
    db.create_index("docs", "status").unwrap();
    db.create_index("docs", "author").unwrap();
    println!("create_index_ms={:.1}", t.elapsed().as_secs_f64() * 1000.0);
    let (ms, _) = timed_query(
        &db,
        Condition::cmp("status", CmpOp::Eq, Value::Int(3)),
    );
    println!("query_status_idx_ms={:.2}", ms);
    let (ms, _) = timed_query(
        &db,
        Condition::cmp("author", CmpOp::Eq, Value::Text("user42".to_string())),
    );
    println!("query_author_idx_ms={:.2}", ms);

    // partial updates (random rows)
    let patches = 2000u64;
    let t = Instant::now();
    for k in 0..patches {
        let id = 1 + rng.below(scale);
        db.update_partial(
            "docs",
            id,
            &Patch::new().set("status", Value::Int((k % 5) as i64)),
        )
        .unwrap();
    }
    let secs = t.elapsed().as_secs_f64();
    println!("patch_rows_per_sec={:.0}", patches as f64 / secs);

    // full-text search (bigram inverted index; the first call pays
    // the one-time index build and is reported separately)
    let t = Instant::now();
    let _ = db.full_text_search("docs", "全文検索", Some(20)).unwrap();
    println!("fts_first_ms={:.2}", t.elapsed().as_secs_f64() * 1000.0);
    for (label, q) in [("common", "全文検索"), ("rare", "レアキーワード")] {
        let mut times = Vec::new();
        let mut hits = 0;
        for _ in 0..5 {
            let t = Instant::now();
            let r = db.full_text_search("docs", q, Some(20)).unwrap();
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            hits = r.len();
        }
        println!("fts_{}_ms={:.2}", label, median(times));
        println!("fts_{}_hits={}", label, hits);
    }
    drop(db);

    // reopen (log replay) time on the working (uncompacted) file
    let t = Instant::now();
    let db = Db::open(&docs_path).unwrap();
    println!("reopen_ms={:.1}", t.elapsed().as_secs_f64() * 1000.0);
    println!("reopen_rows={}", db.row_count("docs").unwrap());

    // ---------- compaction (on the docs file itself) ----------
    // Rewrite a slice of rows so the log holds superseded versions,
    // then compact and compare file sizes.
    let rewrites = (scale / 10).clamp(2000, 10000);
    for k in 0..rewrites {
        let id = 1 + (k % scale);
        db.update_partial(
            "docs",
            id,
            &Patch::new().set("status", Value::Int(7)),
        )
        .unwrap();
    }
    println!("compact_rewrites={}", rewrites);
    let before = file_len(&docs_path);
    let t = Instant::now();
    db.compact().unwrap();
    println!("compact_before_bytes={}", before);
    println!("compact_after_bytes={}", file_len(&docs_path));
    println!(
        "compact_total_after_bytes={}",
        dir_total_for(dir, "docs.omoikane")
    );
    println!("compact_sec={:.3}", t.elapsed().as_secs_f64());
    println!("compact_rows={}", db.row_count("docs").unwrap());
    drop(db);

    // reopen after compaction (clean file: schema + live rows + journal)
    let t = Instant::now();
    let db = Db::open(&docs_path).unwrap();
    println!("reopen_compacted_ms={:.1}", t.elapsed().as_secs_f64() * 1000.0);
    drop(db);

    // ---------- vector table ----------
    let vec_path = dir.join("vecs.omoikane");
    if vec_path.exists() {
        std::fs::remove_file(&vec_path).unwrap();
    }
    let db = Db::open(&vec_path).unwrap();
    db.create_table(
        "vecs",
        vec![
            Column::new("embedding", ColType::Vector(128)),
            Column::new("label", ColType::Text),
        ],
    )
    .unwrap();
    let mut vrng = Rng(0xabcd_ef01_2345_6789);
    let t = Instant::now();
    for i in 0..scale {
        let v: Vec<f32> = (0..128)
            .map(|_| (vrng.below(2000) as f32 / 1000.0) - 1.0)
            .collect();
        db.insert(
            "vecs",
            vec![Value::Vector(v), Value::Text(format!("doc{}", i))],
            "{}",
        )
        .unwrap();
    }
    let secs = t.elapsed().as_secs_f64();
    println!("vec_insert_rows_per_sec={:.0}", scale as f64 / secs);
    println!("vec_file_bytes={}", file_len(&vec_path));
    let query: Vec<f32> = (0..128)
        .map(|_| (vrng.below(2000) as f32 / 1000.0) - 1.0)
        .collect();
    let mut times = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let hits = db.vector_search("vecs", "embedding", &query, 10).unwrap();
        assert_eq!(hits.len(), 10);
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!("vec_search_ms={:.2}", median(times));
    drop(db);
}

/// Deterministic full-text-search corpus + query battery whose
/// result dump (rowids and exact score bits, in order) must be
/// identical across Omoikane versions. Used to prove that search
/// optimizations and on-disk format changes do not alter results:
///   dumpnew <dbfile>   create the corpus with this binary, dump
///   dump    <dbfile>   open an existing corpus DB, dump
/// The dump covers: phrase vs. partial-bigram ranking, score ties
/// (rowid order), case-insensitive matching, single-character
/// queries and tokens, attrs/Json-column strings, a phrase split
/// across two fragments (no bonus), limits (none / 0 / 1 / 2), then
/// the same battery after mutations (incremental index upkeep) and
/// after a reopen (replay + index rebuild).
fn dump_corpus_rows(db: &Db) {
    db.create_table(
        "docs",
        vec![
            Column::new("title", ColType::Text),
            Column::new("body", ColType::Text),
            Column::new("meta", ColType::Json),
        ],
    )
    .unwrap();
    let t = |s: &str| Value::Text(s.to_string());
    let j = |s: &str| Value::Json(s.to_string());
    let rows: Vec<(Vec<Value>, &str)> = vec![
        // 1: full phrase in body
        (vec![t("検索の話"), t("全文検索の仕組みを説明します"), j("{}")], "{}"),
        // 2: bigrams present but phrase split across fragments
        (vec![t("全文"), t("検索とは別の話"), j("{}")], "{}"),
        // 3: identical searchable text to row 1 (score tie)
        (vec![t("検索の話"), t("全文検索の仕組みを説明します"), j("{}")], "{}"),
        // 4: partial overlap only (one bigram of the query)
        (vec![t("文具の話"), t("文房具と検索エンジン"), j("{}")], "{}"),
        // 5: match only inside attrs
        (vec![t("雑記"), t("特になし"), j("{}")], "{\"note\":\"全文検索メモ\"}"),
        // 6: match only inside the Json column (nested)
        (vec![t("雑記2"), t("特になし"), j("{\"tags\":[\"全文検索\",\"その他\"]}")], "{}"),
        // 7: ASCII case handling
        (vec![t("Rust Notes"), t("Learning RUST and rust"), j("{}")], "{}"),
        // 8: single-character fragment (single-char token)
        (vec![t("あ"), t(""), j("{}")], "{}"),
        // 9: bigram containing あ, plus an 'a' text
        (vec![t("あい"), t("apple Banana"), j("{}")], "{}"),
        // 10: empty searchable text
        (vec![t(""), t(""), j("{}")], "{}"),
        // 11: another full-phrase row, later rowid (tie with 1/3 at top score)
        (vec![t("別件"), t("全文検索の仕組みを説明します"), j("{}")], "{}"),
        // 12: query word with different surrounding text
        (vec![t("仕組み"), t("仕組みの話だけ"), j("{}")], "{}"),
    ];
    for (values, attrs) in rows {
        db.insert("docs", values, attrs).unwrap();
    }
}

fn dump_battery(db: &Db, phase: &str) {
    let queries = [
        "全文検索",
        "検索",
        "仕組み",
        "あ",
        "RUST",
        "rust",
        "a",
        "存在しない語",
        "メモ",
        "文",
    ];
    for q in queries {
        for limit in [None, Some(0), Some(1), Some(2)] {
            match db.full_text_search("docs", q, limit) {
                Ok(hits) => {
                    let parts: Vec<String> = hits
                        .iter()
                        .map(|h| format!("{}:{}", h.row.rowid, h.score.to_bits()))
                        .collect();
                    println!("{phase} q={q} limit={limit:?} -> [{}]", parts.join(","));
                }
                Err(e) => println!("{phase} q={q} limit={limit:?} -> ERR {e}"),
            }
        }
    }
}

fn mode_dump(path: &Path, create: bool) {
    if create {
        if path.exists() {
            std::fs::remove_file(path).unwrap();
        }
        let db = Db::open(path).unwrap();
        dump_corpus_rows(&db);
        dump_battery(&db, "fresh");
        // Mutations after the index exists (incremental upkeep).
        db.update(
            "docs",
            2,
            vec![
                Value::Text("差し替え".to_string()),
                Value::Text("全文検索に差し替え".to_string()),
                Value::Json("{}".to_string()),
            ],
            "{}",
        )
        .unwrap();
        db.update_partial(
            "docs",
            4,
            &Patch::new().set("body", Value::Text("全文検索を含む本文".to_string())),
        )
        .unwrap();
        db.delete("docs", 1).unwrap();
        db.insert(
            "docs",
            vec![
                Value::Text("新規".to_string()),
                Value::Text("全文検索の新規行".to_string()),
                Value::Json("{}".to_string()),
            ],
            "{}",
        )
        .unwrap();
        dump_battery(&db, "mutated");
        drop(db);
    }
    let db = Db::open(path).unwrap();
    dump_battery(&db, "reopened");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("insert") => {
            let path = PathBuf::from(&args[2]);
            let n: u64 = args[3].parse().unwrap();
            mode_insert(&path, n);
        }
        Some("full") => {
            let dir = PathBuf::from(&args[2]);
            let scale: u64 = args[3].parse().unwrap();
            mode_full(&dir, scale);
        }
        Some("batch") => {
            let path = PathBuf::from(&args[2]);
            let n: u64 = args[3].parse().unwrap();
            let batch_size: u64 = args[4].parse().unwrap();
            mode_batch(&path, n, batch_size);
        }
        Some("open") => {
            let dir = PathBuf::from(&args[2]);
            mode_open(&dir);
        }
        Some("loadvec") => {
            let dir = PathBuf::from(&args[2]);
            let n: u64 = args[3].parse().unwrap();
            mode_loadvec(&dir, n);
        }
        Some("dumpnew") => {
            let path = PathBuf::from(&args[2]);
            mode_dump(&path, true);
        }
        Some("dump") => {
            let path = PathBuf::from(&args[2]);
            mode_dump(&path, false);
        }
        _ => {
            eprintln!("usage: omoikane-bench insert <dbfile> <n> | full <dir> <scale> | batch <dbfile> <n> <batch_size> | open <dir> | loadvec <dir> <n> | dumpnew <dbfile> | dump <dbfile>");
            std::process::exit(2);
        }
    }
}
