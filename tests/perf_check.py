#!/usr/bin/env python3
"""Okuninushi / Omoikane performance benchmarks (results land in docs/performance.md).

What is measured
----------------
Omoikane micro-benchmarks (Rust driver in tests/bench-omoikane):
  - insert / get / scan / partial-update throughput at 10k and 100k rows
  - equality-query latency with and without a secondary index
  - full-text search (bigram) and vector search latency vs. scale
  - change-journal overhead: the same insert benchmark is run against a
    measurement-only copy of the omoikane crate whose journal-record append
    is patched out (the real crate is never modified)
  - compaction time and file-size change after every row was rewritten
  - reopen (log replay) time

Okuninushi application benchmarks (this script, over real HTTP/git):
  - issue-creation throughput while seeding 300 issues through the API
  - page latency (median / p95) for the project top, issue list, kanban
    board, Gantt chart, issue detail, full-text search and login page
  - git clone / push timings (initial 60-commit push, fresh clone,
    small push, medium push)
  - 10-way concurrent issue-list requests (errors + mean latency)
  - ukihashi overhead: the same pages fetched through the self-made
    reverse proxy (HTTPS, self-signed cert) vs. direct HTTP
  - when the SQLite build from before the Omoikane migration is available, the whole app
    benchmark is repeated against it for an A/B comparison

Everything runs against throwaway directories under
target/bench-tmp/ (disk-backed, never the project's data/). Standard
library only.

Usage:
    cargo build --release
    python3 tests/perf_check.py [--keep] [--skip-app] [--skip-omoikane]
                                [--sqlite-bin PATH] [--scales 10000,100000]

Exit code 0 = the benchmarks ran (numbers are reported, not asserted).
"""

from __future__ import annotations

import argparse
import base64
import http.client
import json
import os
import re
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OKUNINUSHI_BIN = os.path.join(ROOT, "target", "release", "okuninushi")
PROXY_BIN = os.path.join(ROOT, "target", "release", "ukihashi")
BENCH_CRATE = os.path.join(ROOT, "tests", "bench-omoikane")
OMOIKANE_CRATE = os.path.join(ROOT, "omoikane")

ADMIN_PW = "admin-pass-123"
ISSUES = 300
WIKI_PAGES = 15


# ------------------------------------------------------------------ util

def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, cwd=None, env=None, timeout=1800):
    proc = subprocess.run(
        cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=timeout,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"command failed {cmd[:3]}...: {proc.stderr.strip()[:600]}")
    return proc


def median(xs):
    xs = sorted(xs)
    return xs[len(xs) // 2]


def p95(xs):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(len(xs) * 0.95))]


def stats_ms(times):
    return {
        "median_ms": round(median(times) * 1000, 2),
        "p95_ms": round(p95(times) * 1000, 2),
        "mean_ms": round(sum(times) / len(times) * 1000, 2),
        "min_ms": round(min(times) * 1000, 2),
    }


# ------------------------------------------------------------------ HTTP

class Client:
    """Minimal cookie-keeping HTTP client (same shape as security_check.py)."""

    def __init__(self, port):
        self.port = port
        self.cookies = {}

    def request(self, method, path, body=None, headers=None, content_type=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60)
        hdrs = dict(headers or {})
        if self.cookies:
            hdrs.setdefault(
                "Cookie", "; ".join(f"{k}={v}" for k, v in self.cookies.items()))
        data = body
        if isinstance(body, dict):
            data = urllib.parse.urlencode(body).encode()
            hdrs.setdefault("Content-Type", "application/x-www-form-urlencoded")
        elif isinstance(body, str):
            data = body.encode()
        if content_type:
            hdrs["Content-Type"] = content_type
        conn.request(method, path, body=data, headers=hdrs)
        resp = conn.getresponse()
        raw = resp.read()
        for name, value in resp.getheaders():
            if name.lower() == "set-cookie":
                pair = value.split(";", 1)[0]
                if "=" in pair:
                    k, v = pair.split("=", 1)
                    if v:
                        self.cookies[k.strip()] = v.strip()
                    else:
                        self.cookies.pop(k.strip(), None)
        conn.close()
        return resp.status, raw.decode("utf-8", "replace")

    def get(self, path, **kw):
        return self.request("GET", path, **kw)

    def post(self, path, body=None, **kw):
        return self.request("POST", path, body=body, **kw)

    def csrf(self):
        return self.cookies.get("okuninushi_csrf", "")

    def form(self, **fields):
        fields.setdefault("csrf_token", self.csrf())
        return fields

    def timed_get(self, path, reps=25, warmup=3):
        for _ in range(warmup):
            status, _ = self.get(path)
            assert status == 200, f"warmup GET {path}: {status}"
        times = []
        for _ in range(reps):
            t = time.perf_counter()
            status, _ = self.get(path)
            times.append(time.perf_counter() - t)
            assert status == 200, f"GET {path}: {status}"
        return stats_ms(times)


def basic(login, secret):
    return {"Authorization": "Basic " + base64.b64encode(
        f"{login}:{secret}".encode()).decode()}


def git(args, cwd):
    return run(["git"] + args, cwd=cwd)


# ------------------------------------------------------------- Omoikane bench

def build_bench(scratch, name, omoikane_path):
    """Copy the bench crate, point it at the given omoikane crate, build it."""
    dst = os.path.join(scratch, name)
    shutil.copytree(BENCH_CRATE, dst)
    manifest = os.path.join(dst, "Cargo.toml")
    with open(manifest, encoding="utf-8") as fh:
        text = fh.read()
    text = text.replace('path = "../../omoikane"', f'path = "{omoikane_path}"')
    with open(manifest, "w", encoding="utf-8") as fh:
        fh.write(text)
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = os.path.join(scratch, f"target-{name}")
    run(["cargo", "build", "--release", "--manifest-path", manifest],
        env=env, timeout=1200)
    return os.path.join(scratch, f"target-{name}", "release", "omoikane-bench")


def parse_kv(out):
    res = {}
    for line in out.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            try:
                res[k.strip()] = float(v)
            except ValueError:
                res[k.strip()] = v
    return res


def bench_omoikane(scratch, scales):
    results = {}
    normal_bin = build_bench(scratch, "bench-normal", OMOIKANE_CRATE)

    # measurement-only no-journal variant: copy the crate and patch out
    # the journal-record append in the emit helper of db.rs (the single
    # place mutation records are written since the batch API landed;
    # the in-memory journal is still built, as with the earlier
    # four-site patch).
    nj_src = os.path.join(scratch, "omoikane-nojournal")
    os.makedirs(nj_src)
    shutil.copytree(os.path.join(OMOIKANE_CRATE, "src"),
                    os.path.join(nj_src, "src"))
    shutil.copy(os.path.join(OMOIKANE_CRATE, "Cargo.toml"),
                os.path.join(nj_src, "Cargo.toml"))
    db_rs = os.path.join(nj_src, "src", "db.rs")
    with open(db_rs, encoding="utf-8") as fh:
        text = fh.read()
    needles = [
        ("append_records(&mut inner.file, &[payload, jp])?;",
         "append_records(&mut inner.file, &[payload])?;"),
        ("payloads.push(encode_journal(entry));", ""),
    ]
    for needle, repl in needles:
        count = text.count(needle)
        assert count == 1, f"expected 1 journal append site {needle!r}, found {count}"
        text = text.replace(needle, repl)
    with open(db_rs, "w", encoding="utf-8") as fh:
        fh.write(text)
    nojournal_bin = build_bench(scratch, "bench-nojournal", nj_src)

    for scale in scales:
        out = run([normal_bin, "full",
                   os.path.join(scratch, f"omoikane-full-{scale}"), str(scale)],
                  timeout=3600).stdout
        results[f"omoikane_full_{scale}"] = parse_kv(out)
        # The journal on/off insert comparison is scale-independent
        # (writes are fsync-bound), so it only runs at the smaller
        # scales to keep the total runtime sane.
        if scale <= 10000:
            for label, b in (("journal", normal_bin),
                             ("nojournal", nojournal_bin)):
                out = run([b, "insert",
                           os.path.join(scratch, f"ins-{label}-{scale}.omoikane"),
                           str(scale)], timeout=3600).stdout
                results[f"omoikane_insert_{label}_{scale}"] = parse_kv(out)
    return results


# --------------------------------------------------------------- app bench

def start_server(binary, appdir):
    data_dir = os.path.join(appdir, "data")
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = data_dir
    run([binary, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
    port = free_port()
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    server = subprocess.Popen(
        [binary, "serve"], cwd=appdir, env=env,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    deadline = time.time() + 30
    while True:
        try:
            status, _ = Client(port).get("/login")
            if status == 200:
                break
        except OSError:
            pass
        if time.time() > deadline:
            server.terminate()
            raise RuntimeError(f"server did not come up for {binary}")
        time.sleep(0.2)
    return server, port


def seed_and_measure(binary, label, scratch, with_proxy):
    appdir = os.path.join(scratch, f"app-{label}")
    os.makedirs(appdir)
    server, port = start_server(binary, appdir)
    res = {"label": label}
    try:
        admin = Client(port)
        admin.get("/login")
        status, _ = admin.post("/login", admin.form(
            login="admin", password=ADMIN_PW))
        assert status == 303, f"login: {status}"
        status, _ = admin.post("/projects", admin.form(
            key="perf", name="Perf", description="performance benchmark"))
        assert status == 303, f"create project: {status}"
        status, _ = admin.post("/perf/repos", admin.form(name="demo"))
        assert status == 303, f"create repo: {status}"
        status, body = admin.post("/settings/tokens", admin.form(name="perf"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert status == 200 and m, "token issue failed"
        token = m.group(0)

        # --- write path: create ISSUES issues through the API ----------
        api_client = Client(port)
        t = time.perf_counter()
        for i in range(ISSUES):
            status, _ = api_client.request(
                "POST", "/api/v1/projects/perf/issues",
                body=json.dumps({
                    "subject": f"テストチケット {i} 障害対応の確認",
                    "description": "パフォーマンス測定用のチケットです。"
                                   "全文検索の対象テキストを含みます。",
                }),
                headers=basic("admin", ADMIN_PW),
                content_type="application/json")
            assert status == 201, f"issue {i}: {status}"
        secs = time.perf_counter() - t
        res["issue_create_per_sec"] = round(ISSUES / secs, 1)
        res["issue_create_total_sec"] = round(secs, 2)

        for i in range(WIKI_PAGES):
            status, _ = admin.post("/perf/wiki", admin.form(
                title=f"PerfPage{i}",
                body="パフォーマンス測定用のWikiページです。テスト本文。",
                comment=""))
            assert status == 303, f"wiki {i}: {status}"

        # --- git operations ---------------------------------------------
        work = os.path.join(appdir, "work")
        os.makedirs(work)
        clone_url = f"http://admin:{token}@127.0.0.1:{port}/perf/demo.git"
        git(["clone", clone_url, "seed"], cwd=work)
        seed = os.path.join(work, "seed")
        git(["config", "user.email", "a@example.com"], cwd=seed)
        git(["config", "user.name", "Admin"], cwd=seed)
        git(["branch", "-M", "main"], cwd=seed)
        blob = (b"0123456789abcdef" * 6250)  # 100_000 bytes
        with open(os.path.join(seed, "log.txt"), "w") as fh:
            fh.write("start\n")
        for i in range(60):
            with open(os.path.join(seed, "log.txt"), "a") as fh:
                fh.write(f"line {i}\n")
            if i % 10 == 9:
                with open(os.path.join(seed, f"data-{i}.bin"), "wb") as fh:
                    fh.write(bytes([i % 251]) + blob[1:])
            git(["add", "."], cwd=seed)
            git(["commit", "-q", "-m", f"commit {i}"], cwd=seed)
        t = time.perf_counter()
        git(["push", "-q", "origin", "main"], cwd=seed)
        res["git_initial_push_sec"] = round(time.perf_counter() - t, 3)

        t = time.perf_counter()
        git(["clone", "-q", clone_url, "clone2"], cwd=work)
        res["git_clone_sec"] = round(time.perf_counter() - t, 3)
        clone2 = os.path.join(work, "clone2")
        git(["config", "user.email", "a@example.com"], cwd=clone2)
        git(["config", "user.name", "Admin"], cwd=clone2)

        with open(os.path.join(clone2, "log.txt"), "a") as fh:
            fh.write("small change\n")
        git(["add", "."], cwd=clone2)
        git(["commit", "-q", "-m", "small"], cwd=clone2)
        t = time.perf_counter()
        git(["push", "-q", "origin", "main"], cwd=clone2)
        res["git_push_small_sec"] = round(time.perf_counter() - t, 3)

        for i in range(10):
            with open(os.path.join(clone2, f"med-{i}.bin"), "wb") as fh:
                fh.write(bytes([200 - i]) + blob[1:])
            git(["add", "."], cwd=clone2)
            git(["commit", "-q", "-m", f"medium {i}"], cwd=clone2)
        t = time.perf_counter()
        git(["push", "-q", "origin", "main"], cwd=clone2)
        res["git_push_medium_sec"] = round(time.perf_counter() - t, 3)

        # --- page latency -------------------------------------------------
        pages = {
            "project_top": "/perf",
            "issue_list": "/perf/issues",
            "kanban": "/perf/board",
            "gantt": "/perf/gantt",
            "issue_detail": "/perf/issues/1",
            "search": "/perf/search?q=" + urllib.parse.quote("テスト"),
        }
        for name, path in pages.items():
            res[f"page_{name}"] = admin.timed_get(path)
        anon = Client(port)
        res["page_login"] = anon.timed_get("/login")

        # --- concurrency: 10 workers x 10 requests ------------------------
        cookie = "; ".join(f"{k}={v}" for k, v in admin.cookies.items())
        errors = []
        lat = []
        lock = threading.Lock()

        def worker():
            for _ in range(10):
                try:
                    conn = http.client.HTTPConnection(
                        "127.0.0.1", port, timeout=60)
                    t0 = time.perf_counter()
                    conn.request("GET", "/perf/issues",
                                 headers={"Cookie": cookie})
                    resp = conn.getresponse()
                    resp.read()
                    dt = time.perf_counter() - t0
                    conn.close()
                    with lock:
                        lat.append(dt)
                        if resp.status != 200:
                            errors.append(resp.status)
                except Exception as e:  # noqa: BLE001
                    with lock:
                        errors.append(repr(e))

        threads = [threading.Thread(target=worker) for _ in range(10)]
        t = time.perf_counter()
        for th in threads:
            th.start()
        for th in threads:
            th.join()
        wall = time.perf_counter() - t
        res["concurrency"] = {
            "requests": len(lat),
            "errors": len(errors),
            "wall_sec": round(wall, 2),
            "mean_ms": round(sum(lat) / len(lat) * 1000, 2) if lat else None,
            "p95_ms": round(p95(lat) * 1000, 2) if lat else None,
        }

        # --- ukihashi overhead (HTTPS) vs direct ---------------------------
        if with_proxy:
            res["proxy"] = measure_proxy(port, admin)
    finally:
        server.terminate()
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            server.kill()
    return res


def measure_proxy(app_port, admin):
    pport = free_port()
    certdir = tempfile.mkdtemp(prefix="okuninushi-perf-cert-")
    cert = os.path.join(certdir, "cert.pem")
    key = os.path.join(certdir, "key.pem")
    run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
         "-keyout", key, "-out", cert, "-days", "1", "-subj", "/CN=localhost"])
    proxy = subprocess.Popen(
        [PROXY_BIN, "--listen", f"127.0.0.1:{pport}",
         "--cert", cert, "--key", key, "--backend", f"127.0.0.1:{app_port}"],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    ctx = ssl._create_unverified_context()
    cookie = "; ".join(f"{k}={v}" for k, v in admin.cookies.items())
    try:
        deadline = time.time() + 20
        while True:
            try:
                conn = http.client.HTTPSConnection(
                    "127.0.0.1", pport, timeout=10, context=ctx)
                conn.request("GET", "/login")
                resp = conn.getresponse()
                resp.read()
                conn.close()
                if resp.status == 200:
                    break
            except OSError:
                pass
            if time.time() > deadline:
                raise RuntimeError("proxy did not come up")
            time.sleep(0.2)

        def timed_https(path, reps=25):
            times = []
            for i in range(reps + 3):
                conn = http.client.HTTPSConnection(
                    "127.0.0.1", pport, timeout=30, context=ctx)
                t0 = time.perf_counter()
                conn.request("GET", path, headers={"Cookie": cookie})
                resp = conn.getresponse()
                resp.read()
                dt = time.perf_counter() - t0
                conn.close()
                assert resp.status == 200, f"proxy GET {path}: {resp.status}"
                if i >= 3:
                    times.append(dt)
            return stats_ms(times)

        def timed_https_keepalive(path, reps=25):
            # Same measurement over ONE persistent client connection:
            # the client-side TLS handshake is amortized, so what is
            # left is the proxy's per-request relay cost — the number
            # the backend connection pool is meant to shrink.
            conn = http.client.HTTPSConnection(
                "127.0.0.1", pport, timeout=30, context=ctx)
            times = []
            try:
                for i in range(reps + 3):
                    t0 = time.perf_counter()
                    conn.request("GET", path, headers={"Cookie": cookie})
                    resp = conn.getresponse()
                    resp.read()
                    dt = time.perf_counter() - t0
                    assert resp.status == 200, f"proxy GET {path}: {resp.status}"
                    if i >= 3:
                        times.append(dt)
            finally:
                conn.close()
            return stats_ms(times)

        return {
            "project_top": timed_https("/perf"),
            "issue_list": timed_https("/perf/issues"),
            "project_top_keepalive": timed_https_keepalive("/perf"),
            "issue_list_keepalive": timed_https_keepalive("/perf/issues"),
        }
    finally:
        proxy.terminate()
        try:
            proxy.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proxy.kill()
        shutil.rmtree(certdir, ignore_errors=True)


# ------------------------------------------------------------------- main

def find_sqlite_bin(explicit):
    candidates = [
        explicit,
        os.path.join(ROOT, "target", "bench-tmp", "okuninushi-sqlite"),
        "/tmp/phase-d/okuninushi-sqlite",
    ]
    for c in candidates:
        if c and os.path.isfile(c) and os.access(c, os.X_OK):
            return c
    return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--skip-app", action="store_true")
    ap.add_argument("--skip-omoikane", action="store_true")
    ap.add_argument("--sqlite-bin", default=None)
    ap.add_argument("--scales", default="10000,100000")
    args = ap.parse_args()
    scales = [int(s) for s in args.scales.split(",") if s]

    scratch = os.path.join(
        ROOT, "target", "bench-tmp", f"run-{os.getpid()}")
    os.makedirs(scratch, exist_ok=True)
    results = {"environment": {
        "cpu_count": os.cpu_count(),
        "python": sys.version.split()[0],
    }}
    try:
        if not args.skip_omoikane:
            print("== Omoikane micro-benchmarks ==", flush=True)
            results.update(bench_omoikane(scratch, scales))
        if not args.skip_app:
            print("== Okuninushi app benchmark (Omoikane build) ==", flush=True)
            results["app_omoikane"] = seed_and_measure(
                OKUNINUSHI_BIN, "omoikane", scratch, with_proxy=True)
            sqlite_bin = find_sqlite_bin(args.sqlite_bin)
            if sqlite_bin:
                print("== Okuninushi app benchmark (SQLite build) ==", flush=True)
                results["app_sqlite"] = seed_and_measure(
                    sqlite_bin, "sqlite", scratch, with_proxy=False)
                results["app_sqlite"]["binary"] = sqlite_bin
            else:
                results["app_sqlite"] = None
                print("SQLite-era binary not found; skipping A/B comparison")
    finally:
        out = os.path.join(scratch, "results.json")
        with open(out, "w", encoding="utf-8") as fh:
            json.dump(results, fh, ensure_ascii=False, indent=1)
        print(json.dumps(results, ensure_ascii=False, indent=1))
        if args.keep:
            print(f"kept scratch directory: {scratch}")
        else:
            shutil.rmtree(scratch, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
