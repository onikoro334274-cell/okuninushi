#!/usr/bin/env python3
"""SQLite benchmark driver, conditions matched to the Omoikane bench
(tests/bench-omoikane/src/main.rs):

- docs table: title/body/status/author/created + attrs JSON
- body = BODY template x3, rows with i % 100 == 0 get the rare keyword
- common query word appears in every row, rare word in 1% of rows
- query timings are medians of 5 runs; get is the average over 2,000
  random primary keys; FTS searches return at most 20 rows

Durability: PRAGMA journal_mode=WAL, PRAGMA synchronous=FULL
(fsync on every commit), matching Omoikane's default durability.

Usage:
  bench_sqlite.py single <dir> <n>     # per-row COMMIT inserts
  bench_sqlite.py suite  <dir> <n>     # batch build + reads + FTS
"""
import json
import os
import random
import sqlite3
import statistics
import sys
import time

BODY = (
    "これはパフォーマンス測定用の本文です。全文検索のテストデータを兼ねています。"
    "障害対応の手順と確認事項を記録し、担当者間で共有するための文章です。"
)

SCHEMA = """
CREATE TABLE docs (
  id INTEGER PRIMARY KEY,
  title TEXT,
  body TEXT,
  status INTEGER,
  author TEXT,
  created INTEGER,
  attrs TEXT
)
"""


def doc(i):
    body = BODY * 3
    if i % 100 == 0:
        body += "レアキーワードを含む特別な文書。"
    attrs = json.dumps({"priority": i % 4, "tag": f"t{i % 10}"})
    return (i + 1, f"チケット{i}の件", body, i % 5, f"user{i % 1000}",
            1_700_000_000 + i, attrs)


def connect(path):
    con = sqlite3.connect(path)
    con.execute("PRAGMA journal_mode=WAL")
    con.execute("PRAGMA synchronous=FULL")
    return con


def median_ms(fn, runs=5):
    times = []
    result = None
    for _ in range(runs):
        t = time.perf_counter()
        result = fn()
        times.append((time.perf_counter() - t) * 1000.0)
    return statistics.median(times), result


def mode_single(dirpath, n):
    os.makedirs(dirpath, exist_ok=True)
    path = os.path.join(dirpath, "single.db")
    for suffix in ("", "-wal", "-shm"):
        if os.path.exists(path + suffix):
            os.remove(path + suffix)
    con = connect(path)
    con.execute(SCHEMA)
    con.commit()
    # isolation_level=None => autocommit: every INSERT is its own
    # transaction + fsync, the SQLite equivalent of Omoikane's
    # single-row insert.
    con.isolation_level = None
    t = time.perf_counter()
    for i in range(n):
        con.execute(
            "INSERT INTO docs VALUES (?,?,?,?,?,?,?)", doc(i))
    secs = time.perf_counter() - t
    print(f"single_n={n}")
    print(f"single_sec={secs:.3f}")
    print(f"single_rows_per_sec={n / secs:.0f}")
    con.close()


def mode_suite(dirpath, n):
    os.makedirs(dirpath, exist_ok=True)
    path = os.path.join(dirpath, f"suite{n}.db")
    for suffix in ("", "-wal", "-shm"):
        if os.path.exists(path + suffix):
            os.remove(path + suffix)
    con = connect(path)
    con.execute(SCHEMA)
    # Batch insert: all rows in one transaction.
    t = time.perf_counter()
    con.executemany("INSERT INTO docs VALUES (?,?,?,?,?,?,?)",
                    (doc(i) for i in range(n)))
    con.commit()
    batch_secs = time.perf_counter() - t
    print(f"batch_n={n}")
    print(f"batch_sec={batch_secs:.3f}")
    print(f"batch_rows_per_sec={n / batch_secs:.0f}")

    # Point gets: 2,000 random primary keys, average per get.
    rng = random.Random(42)
    ids = [rng.randrange(1, n + 1) for _ in range(2000)]
    t = time.perf_counter()
    for rid in ids:
        con.execute("SELECT * FROM docs WHERE id=?", (rid,)).fetchone()
    get_us = (time.perf_counter() - t) / len(ids) * 1e6
    print(f"get_us_per_row={get_us:.2f}")

    # Full scan: read every row, median of 5.
    scan_ms, rows = median_ms(
        lambda: con.execute("SELECT * FROM docs").fetchall())
    print(f"scan_ms={scan_ms:.2f} scan_rows={len(rows)}")

    con.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    base = os.path.getsize(path)
    print(f"db_bytes_base={base} db_bytes_base_per_row={base / n:.0f}")

    # FTS5 with the trigram tokenizer (FTS5's Japanese-capable option;
    # the default unicode61 tokenizer cannot segment Japanese text).
    con.execute(
        "CREATE VIRTUAL TABLE docs_fts USING fts5(title, body, "
        "tokenize='trigram')")
    t = time.perf_counter()
    con.execute("INSERT INTO docs_fts(rowid, title, body) "
                "SELECT id, title, body FROM docs")
    con.commit()
    print(f"fts_build_sec={time.perf_counter() - t:.3f}")
    for label, q in (("common", "全文検索"), ("rare", "レアキーワード")):
        ms, rows = median_ms(lambda q=q: con.execute(
            "SELECT rowid FROM docs_fts WHERE docs_fts MATCH ? LIMIT 20",
            (f'"{q}"',)).fetchall())
        print(f"fts_{label}_ms={ms:.2f} fts_{label}_rows={len(rows)}")

    con.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    con.close()
    total = 0
    for suffix in ("", "-wal", "-shm"):
        if os.path.exists(path + suffix):
            total += os.path.getsize(path + suffix)
    print(f"db_bytes={total} db_bytes_per_row={total / n:.0f}")


if __name__ == "__main__":
    mode = sys.argv[1]
    if mode == "single":
        mode_single(sys.argv[2], int(sys.argv[3]))
    elif mode == "suite":
        mode_suite(sys.argv[2], int(sys.argv[3]))
    else:
        sys.exit(f"unknown mode {mode}")
