#!/usr/bin/env python3
"""Okuninushi backup / restore checks.

Okuninushi's backup unit is the whole data directory (Omoikane file + bare
repositories + wiki attachments). This suite seeds a server, stops it,
copies the data directory to a fresh location, starts a second server
on the copy, and verifies the restored instance is fully usable:
login, project/issue views, search, and a git clone of the restored
repository.

Standard library only. Usage:

    cargo build --release
    python3 tests/backup_check.py [--keep]

Exit code 0 = all checks passed. The temporary directory is removed
unless --keep is given. The project's real data/ directory is never
touched.
"""

from __future__ import annotations

import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.parse

# Reuse the client/server plumbing from the recovery suite.
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import (  # noqa: E402
    ADMIN_PW,
    BINARY,
    Client,
    login_admin,
    start_server,
    stop_server,
)

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, cwd=None, env=None, check_rc=True):
    proc = subprocess.run(
        cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=120,
    )
    if check_rc and proc.returncode != 0:
        raise RuntimeError(f"command failed {cmd}: {proc.stderr.strip()[:400]}")
    return proc


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-backup-")
    port_a = free_port()
    port_b = free_port()
    data_a = os.path.join(tmp, "data-a")
    data_b = os.path.join(tmp, "data-b")

    env_a = dict(os.environ)
    env_a["OKUNINUSHI_DATA_DIR"] = data_a
    env_b = dict(os.environ)
    env_b["OKUNINUSHI_DATA_DIR"] = data_b

    server = None
    try:
        # --- seed instance A ---------------------------------------------
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env_a)
        server = start_server(tmp, env_a, port_a)
        admin = login_admin(port_a)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="backup checks"))
        assert status == 303, f"create project: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert status == 303, f"create repo: {status}"
        status, _, _ = admin.post("/demo/issues", admin.form(
            tracker_id="1", subject="バックアップ対象のチケット",
            description="復元後に見えること"))
        assert status == 303, f"create issue: {status}"
        status, _, _ = admin.post("/demo/wiki", admin.form(
            title="復元メモ", body="リストア確認用の本文です。", comment=""))
        assert status == 303, f"create wiki: {status}"
        status, _, body = admin.post("/settings/tokens", admin.form(name="bk"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no token issued"
        token = m.group(0)

        work = os.path.join(tmp, "work")
        os.makedirs(work)
        url = f"http://admin:{token}@127.0.0.1:{port_a}/demo/app.git"
        run(["git", "clone", url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        run(["git", "config", "user.email", "a@example.com"], cwd=clone)
        run(["git", "config", "user.name", "Admin"], cwd=clone)
        with open(os.path.join(clone, "README.md"), "w") as fh:
            fh.write("# app\n")
        run(["git", "add", "."], cwd=clone)
        run(["git", "commit", "-m", "initial commit"], cwd=clone)
        run(["git", "branch", "-M", "main"], cwd=clone)
        run(["git", "push", "origin", "main"], cwd=clone)
        check("setup: instance A seeded (project/issue/wiki/repo)", True)

        # --- the backup itself: copy the data directory -------------------
        stop_server(server)
        server = None
        shutil.copytree(data_a, data_b)
        check("data directory copied", os.path.exists(os.path.join(data_b, "okuninushi.db")))

        # --- instance B on the restored copy -------------------------------
        server = start_server(tmp, env_b, port_b)
        admin_b = login_admin(port_b)
        check("login works on the restored instance", True)

        status, _, body = admin_b.get("/demo")
        check("project page renders on the restored instance",
              status == 200 and "Demo" in body, f"status={status}")
        status, _, body = admin_b.get("/demo/issues/1")
        check("issue is visible on the restored instance",
              status == 200 and "バックアップ対象のチケット" in body)
        status, _, body = admin_b.get("/demo/wiki/" + urllib.parse.quote("復元メモ"))
        check("wiki page is visible on the restored instance",
              status == 200 and "リストア確認用の本文です" in body)
        q = urllib.parse.quote("リストア確認用")
        status, _, body = admin_b.get(f"/demo/search?q={q}")
        check("search works on the restored instance",
              status == 200 and "復元メモ" in body)

        url_b = f"http://admin:{token}@127.0.0.1:{port_b}/demo/app.git"
        run(["git", "clone", url_b, "clone-b"], cwd=work)
        readme = os.path.join(work, "clone-b", "README.md")
        ok = os.path.exists(readme) and open(readme).read() == "# app\n"
        check("git clone works against the restored repository", ok)

        # The restored instance is writable, not a read-only snapshot.
        status, _, _ = admin_b.post("/demo/issues", admin_b.form(
            tracker_id="1", subject="復元後の新規チケット", description=""))
        check("restored instance accepts new writes", status == 303,
              f"status={status}")

    finally:
        stop_server(server)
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
