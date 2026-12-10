#!/usr/bin/env python3
"""Okuninushi crash / recovery checks.

Verifies, against the real server binary:

  - a SIGKILL in the middle of a write burst loses no acknowledged
    write and the server restarts cleanly on the same data directory
    (Omoikane log replay)
  - every issue listed after the crash can be opened (no partial,
    half-visible records)
  - writes work again after the restart
  - garbage appended to the database file (a torn tail at rest) is
    truncated on open and the data survives
  - data persists across clean restarts

Standard library only. Usage:

    cargo build --release
    python3 tests/recovery_check.py [--keep]

Exit code 0 = all checks passed. The temporary directory is removed
unless --keep is given. The project's real data/ directory is never
touched.
"""

from __future__ import annotations

import base64
import http.client
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINARY = os.path.join(ROOT, "target", "release",
                      "okuninushi.exe" if os.name == "nt" else "okuninushi")

ADMIN_PW = "admin-pass-123"

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


class Client:
    """Minimal cookie-keeping HTTP client (no redirect following)."""

    def __init__(self, port: int):
        self.port = port
        self.cookies: dict[str, str] = {}

    def request(self, method, path, body=None, headers=None, content_type=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        hdrs = dict(headers or {})
        if self.cookies:
            hdrs.setdefault(
                "Cookie", "; ".join(f"{k}={v}" for k, v in self.cookies.items())
            )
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
        return resp.status, dict((k.lower(), v) for k, v in resp.getheaders()), raw.decode(
            "utf-8", "replace"
        )

    def get(self, path, **kw):
        return self.request("GET", path, **kw)

    def post(self, path, body=None, **kw):
        return self.request("POST", path, body=body, **kw)

    def csrf(self) -> str:
        return self.cookies.get("okuninushi_csrf", "")

    def form(self, **fields) -> dict:
        fields.setdefault("csrf_token", self.csrf())
        return fields


def bearer(token: str) -> dict:
    return {"Authorization": f"Bearer {token}"}


def api(port, method, path, headers, payload=None):
    c = Client(port)
    body = None
    ct = None
    if payload is not None:
        body = json.dumps(payload)
        ct = "application/json"
    status, _, raw = c.request(method, path, body=body, headers=headers, content_type=ct)
    try:
        return status, json.loads(raw)
    except json.JSONDecodeError:
        return status, {}


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, env=None, check_rc=True):
    proc = subprocess.run(
        cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=120,
    )
    if check_rc and proc.returncode != 0:
        raise RuntimeError(f"command failed {cmd}: {proc.stderr.strip()[:400]}")
    return proc


def start_server(tmp, env, port, log_path=None):
    """Start `okuninushi serve`. The server logs every request to stdout;
    with the default PIPE nobody reads it, so a long test can fill the
    pipe and freeze the server inside a log write. Tests that move a lot
    of traffic pass `log_path` to log to a file instead."""
    env = dict(env)
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    out = open(log_path, "ab") if log_path else subprocess.PIPE
    server = subprocess.Popen(
        [BINARY, "serve"], cwd=tmp, env=env,
        stdout=out, stderr=subprocess.STDOUT, text=not log_path,
    )
    deadline = time.time() + 30
    while True:
        try:
            status, _, _ = Client(port).get("/login")
            if status == 200:
                return server
        except OSError:
            pass
        if server.poll() is not None:
            raise RuntimeError("server exited during startup")
        if time.time() > deadline:
            raise RuntimeError("server did not come up")
        time.sleep(0.2)


def stop_server(server, sig=signal.SIGTERM):
    if server is None or server.poll() is not None:
        return
    server.send_signal(sig)
    try:
        server.wait(timeout=10)
    except subprocess.TimeoutExpired:
        server.kill()
        server.wait(timeout=10)


def login_admin(port) -> Client:
    c = Client(port)
    c.get("/login")
    status, _, _ = c.post("/login", c.form(login="admin", password=ADMIN_PW))
    assert status == 303, f"admin login: {status}"
    return c


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-recovery-")
    port = free_port()
    base_env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    base_env["OKUNINUSHI_DATA_DIR"] = data_dir

    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=base_env)
        server = start_server(tmp, base_env, port)
        admin = login_admin(port)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="recovery checks"))
        assert status == 303, f"create project: {status}"
        status, _, body = admin.post("/settings/tokens", admin.form(name="rec"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no token issued"
        token = m.group(0)

        status, _ = api(port, "POST", "/api/v1/projects/demo/issues",
                        bearer(token), {"subject": "crash 前のチケット"})
        check("setup: seed issue created", status == 201, f"status={status}")

        # --- write burst, then SIGKILL mid-flight ----------------------
        stop_flag = threading.Event()
        acked: list[int] = []
        acked_lock = threading.Lock()

        def writer():
            n = 0
            while not stop_flag.is_set():
                n += 1
                try:
                    status, created = api(
                        port, "POST", "/api/v1/projects/demo/issues",
                        bearer(token), {"subject": f"burst-{n}"})
                    if status == 201:
                        with acked_lock:
                            acked.append(created["id"])
                except Exception:
                    # Connection errors are expected once the kill lands;
                    # only acknowledged (201) writes are asserted on.
                    pass
                time.sleep(0.01)

        thread = threading.Thread(target=writer, daemon=True)
        thread.start()
        # Wait until the burst is really flowing, then kill -9.
        deadline = time.time() + 20
        while time.time() < deadline:
            with acked_lock:
                if len(acked) >= 10:
                    break
            time.sleep(0.05)
        server.send_signal(signal.SIGKILL)
        server.wait(timeout=10)
        server = None
        stop_flag.set()
        thread.join(timeout=10)
        with acked_lock:
            acked_count = len(acked)
        check("setup: write burst was in flight when killed", acked_count >= 10,
              f"acked={acked_count}")

        # --- restart on the same data directory -------------------------
        server = start_server(tmp, base_env, port)
        check("server restarts on the same data dir after SIGKILL", True)
        admin = login_admin(port)
        check("login works after the crash", True)

        status, listing = api(port, "GET", "/api/v1/projects/demo/issues",
                              bearer(token))
        issues = listing.get("issues", [])
        check("no acknowledged write was lost",
              status == 200 and len(issues) >= acked_count + 1,
              f"listed={len(issues)} acked={acked_count}")
        broken = []
        for issue in issues:
            st, one = api(port, "GET", f"/api/v1/issues/{issue['id']}",
                          bearer(token))
            if st != 200 or not one.get("subject"):
                broken.append(issue["id"])
        check("every listed issue opens cleanly (no partial records)",
              not broken, f"broken={broken}")

        status, _ = api(port, "POST", "/api/v1/projects/demo/issues",
                        bearer(token), {"subject": "復旧後のチケット"})
        check("writes work after the crash", status == 201, f"status={status}")

        # --- torn tail at rest: garbage appended to the DB file ---------
        stop_server(server)
        server = None
        db_path = os.path.join(data_dir, "okuninushi.db")
        size_before = os.path.getsize(db_path)
        with open(db_path, "ab") as fh:
            fh.write(b"\xde\xad\xbe\xef torn tail garbage" * 8)
        server = start_server(tmp, base_env, port)
        check("server opens the DB with a garbage tail", True)
        check("garbage tail was truncated on open",
              os.path.getsize(db_path) == size_before,
              f"size={os.path.getsize(db_path)} expected={size_before}")
        status, listing = api(port, "GET", "/api/v1/projects/demo/issues",
                              bearer(token))
        subjects = [i.get("subject") for i in listing.get("issues", [])]
        check("data survives the garbage-tail recovery",
              "復旧後のチケット" in subjects and "crash 前のチケット" in subjects,
              f"subjects={subjects[:5]}")

        # --- one more clean restart: persistence -------------------------
        stop_server(server)
        server = start_server(tmp, base_env, port)
        status, listing = api(port, "GET", "/api/v1/projects/demo/issues",
                              bearer(token))
        subjects = [i.get("subject") for i in listing.get("issues", [])]
        check("data persists across a clean restart",
              "復旧後のチケット" in subjects, f"subjects={subjects[:5]}")

    finally:
        stop_server(server, signal.SIGKILL)
        if keep:
            print(f"kept test directory: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    if failed:
        for name, _, detail in failed:
            print(f"  FAILED: {name} {detail}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
