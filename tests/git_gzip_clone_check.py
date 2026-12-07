#!/usr/bin/env python3
"""Okuninushi full-clone regression checks.

The bug: cloning a repository with ALL branches died about a
second after the upload-pack POST with "the remote end hung up
unexpectedly", while ls-remote, --single-branch and --depth 1 all
worked. Root cause: git's remote-curl sends large RPC requests
(the full clone's want list covers every ref) with
`Content-Encoding: gzip`, and the server pumped the compressed
bytes verbatim into `git upload-pack`, which aborted on the first
pkt-line ("fatal: protocol error: bad line length character").
The fix decodes gzip request bodies in the git transport.

Covers:
  * a repository with 150 branches pushed over HTTP
  * ls-remote, full clone (the regression), --single-branch and
    --depth 1 clones all succeeding
  * a hand-crafted upload-pack POST with a gzip-encoded body
    (and the same request uncompressed) answering 200

Standard library only. Usage:

    cargo build --release
    python3 tests/git_gzip_clone_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import gzip
import http.client
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import (  # noqa: E402
    ADMIN_PW,
    BINARY,
    Client,
    login_admin,
    start_server,
    stop_server,
)

RESULTS: list[tuple[str, bool, str]] = []
N_BRANCHES = 150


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


def run(cmd, cwd=None, env=None, expect_fail=False):
    proc = subprocess.run(
        cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=300,
    )
    if expect_fail:
        if proc.returncode == 0:
            raise RuntimeError(f"command unexpectedly succeeded {cmd}")
    elif proc.returncode != 0:
        raise RuntimeError(
            f"command failed {cmd}: {(proc.stderr or proc.stdout).strip()[:400]}")
    return proc


def pkt_line(payload: str) -> bytes:
    return f"{len(payload) + 4:04x}".encode() + payload.encode()


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-gzip52-")
    port = free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server = start_server(tmp, env, port)
        admin = login_admin(port)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="gzip clone checks"))
        assert status == 303, f"create project: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert status == 303, f"create repo: {status}"
        status, _, body = admin.post("/settings/tokens", admin.form(name="gzip52"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no token issued"
        token = m.group(0)
        url = f"http://admin:{token}@127.0.0.1:{port}/demo/app.git"

        work = os.path.join(tmp, "work")
        os.makedirs(work)
        run(["git", "clone", url, "seed"], cwd=work)
        seed = os.path.join(work, "seed")
        run(["git", "config", "user.email", "a@example.com"], cwd=seed)
        run(["git", "config", "user.name", "Admin"], cwd=seed)
        with open(os.path.join(seed, "README.md"), "w") as fh:
            fh.write("# app\n")
        run(["git", "add", "."], cwd=seed)
        run(["git", "commit", "-m", "initial"], cwd=seed)
        run(["git", "branch", "-M", "main"], cwd=seed)
        for i in range(N_BRANCHES):
            run(["git", "branch", f"b{i:03d}"], cwd=seed)
        run(["git", "push", "origin", "--all"], cwd=seed)
        head_sha = run(["git", "rev-parse", "main"], cwd=seed).stdout.strip()
        check(f"seed: pushed main + {N_BRANCHES} branches", len(head_sha) == 40)

        proc = run(["git", "ls-remote", url], cwd=work)
        refs = [ln for ln in proc.stdout.splitlines() if ln.strip()]
        check("ls-remote lists every ref", len(refs) == N_BRANCHES + 2,
              f"refs={len(refs)}")

        # The regression itself: a full clone (all branches).
        proc = run(["git", "clone", url, "full"], cwd=work, expect_fail=False)
        readme = os.path.join(work, "full", "README.md")
        branches = run(["git", "branch", "-a"], cwd=os.path.join(work, "full"))
        n_remote = len([ln for ln in branches.stdout.splitlines()
                        if "origin/b" in ln])
        check("FULL clone of a many-branch repo succeeds",
              os.path.exists(readme) and n_remote == N_BRANCHES,
              f"readme={os.path.exists(readme)} remote_branches={n_remote}")

        run(["git", "clone", "--single-branch", url, "single"], cwd=work)
        check("single-branch clone still works",
              os.path.exists(os.path.join(work, "single", "README.md")))
        run(["git", "clone", "--depth", "1", url, "shallow"], cwd=work)
        check("depth-1 clone still works",
              os.path.exists(os.path.join(work, "shallow", "README.md")))

        # Hand-crafted upload-pack POST, gzip-encoded and plain.
        want = (f"want {head_sha} multi_ack_detailed no-done side-band-64k "
                f"thin-pack ofs-delta agent=git/test\n")
        payload = pkt_line(want) + b"0000" + pkt_line("done\n")
        for label, body_bytes, headers in (
            ("gzip", gzip.compress(payload),
             {"Content-Encoding": "gzip"}),
            ("identity", payload, {}),
        ):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
            import base64
            auth = base64.b64encode(f"admin:{token}".encode()).decode()
            hdrs = {
                "Authorization": f"Basic {auth}",
                "Content-Type": "application/x-git-upload-pack-request",
            }
            hdrs.update(headers)
            conn.request("POST", "/demo/app.git/git-upload-pack",
                         body=body_bytes, headers=hdrs)
            resp = conn.getresponse()
            resp_body = resp.read()
            conn.close()
            check(f"upload-pack POST with {label} body answers 200",
                  resp.status == 200 and len(resp_body) > 0,
                  f"status={resp.status} bytes={len(resp_body)}")

        stop_server(server)
        server = None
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
