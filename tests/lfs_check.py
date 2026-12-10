#!/usr/bin/env python3
"""Okuninushi Git LFS server checks (Batch API + basic transfer).

Boots the release binary against a throwaway data directory (small
LFS limits set through the environment) and talks to the LFS endpoints
with raw HTTP:

  * batch: upload / download answers, absolute hrefs, "already stored"
    objects get no actions, per-object errors (bad oid, bad size,
    too large, quota), top-level errors (bad JSON, deep JSON, bad
    operation, unsupported transfer)
  * upload -> verify -> download round trip, byte for byte
  * permissions: no credentials 401 (with LFS-Authenticate), outsider
    404, viewer / read-only token upload 403 but download 200, a CI
    runner token may download and never upload
  * a SHA-256 mismatch is refused (422), the object is not stored and
    no temporary file is left in the store
  * limits: Content-Length over the per-object limit is refused (413)
    before the body is sent; an over-limit chunked body is refused
    mid-stream; the repository quota is enforced (507)
  * an object stored in one repository cannot be fetched through
    another repository

Standard library only. Usage:

    cargo build --release
    python3 tests/lfs_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import base64
import glob
import hashlib
import http.client
import json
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
    login_admin,
    start_server,
    stop_server,
)

RESULTS: list[tuple[str, bool, str]] = []
MAX_OBJECT = 100_000
MAX_REPO = 150_000
LFS = "application/vnd.git-lfs+json"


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


def run(cmd, env=None, cwd=None):
    proc = subprocess.run(cmd, env=env, cwd=cwd, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True, timeout=120)
    if proc.returncode != 0:
        raise RuntimeError(f"command failed {cmd}: {(proc.stderr or proc.stdout).strip()[:300]}")
    return proc


def basic(login: str, secret: str) -> dict:
    return {"Authorization": "Basic " + base64.b64encode(f"{login}:{secret}".encode()).decode()}


def sha(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


class Lfs:
    def __init__(self, port: int, project="demo", repo="app"):
        self.port = port
        self.base = f"/{project}/{repo}.git/info/lfs"

    def req(self, method, path, headers=None, body=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        try:
            conn.request(method, path, body=body, headers=headers or {})
            r = conn.getresponse()
            data = r.read()
            return r.status, dict((k.lower(), v) for k, v in r.getheaders()), data
        finally:
            conn.close()

    def batch(self, auth, op, objs, extra=None, raw=None):
        payload = {"operation": op, "transfers": ["basic"], "objects": objs}
        payload.update(extra or {})
        body = raw if raw is not None else json.dumps(payload).encode()
        h = {"Content-Type": LFS, "Accept": LFS}
        h.update(auth or {})
        st, hd, data = self.req("POST", self.base + "/objects/batch", h, body)
        try:
            return st, hd, json.loads(data)
        except ValueError:
            return st, hd, {}

    def put(self, auth, href_path, data, extra_headers=None):
        h = {"Content-Type": "application/octet-stream"}
        h.update(auth or {})
        h.update(extra_headers or {})
        return self.req("PUT", href_path, h, data)

    def get(self, auth, path):
        return self.req("GET", path, dict(auth or {}))


def path_of(href: str) -> str:
    return re.sub(r"^https?://[^/]+", "", href)


def raw_put_headers_only(port, path, auth, length):
    """Send only the headers of a PUT announcing `length` bytes and read
    the answer (the server must decide before reading the body)."""
    s = socket.create_connection(("127.0.0.1", port), timeout=15)
    try:
        h = f"PUT {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {length}\r\n"
        for k, v in auth.items():
            h += f"{k}: {v}\r\n"
        h += "\r\n"
        s.sendall(h.encode())
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = s.recv(4096)
            if not chunk:
                break
            buf += chunk
        m = re.match(rb"HTTP/1\.1 (\d+)", buf)
        return int(m.group(1)) if m else 0
    finally:
        s.close()


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-lfs-")
    port = free_port()
    env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    env["OKUNINUSHI_DATA_DIR"] = data_dir
    env["OKUNINUSHI_LFS_MAX_OBJECT_BYTES"] = str(MAX_OBJECT)
    env["OKUNINUSHI_LFS_MAX_REPO_BYTES"] = str(MAX_REPO)
    server = None
    log = os.path.join(tmp, "server.log")
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        viewer_tok = re.search(r"okuninushi_[0-9a-f]{64}",
                               run([BINARY, "create-ai-user", "viewer1", "Viewer"], env=env).stdout).group(0)
        outsider_tok = re.search(r"okuninushi_[0-9a-f]{64}",
                                 run([BINARY, "create-ai-user", "outsider", "Outsider"], env=env).stdout).group(0)
        runner_out = run([BINARY, "create-runner", "r1"], env=env).stdout
        runner_tok = re.search(r"okuninushi-ci_[0-9a-f]+", runner_out)
        server = start_server(tmp, env, port, log_path=log)
        admin = login_admin(port)
        st, _, _ = admin.post("/projects", admin.form(key="demo", name="Demo", description="lfs"))
        assert st == 303, f"project {st}"
        st, _, _ = admin.post("/demo/members", admin.form(login="viewer1", role="viewer"))
        assert st == 303, f"member: {st}"
        for name in ("app", "other"):
            st, _, _ = admin.post("/demo/repos", admin.form(name=name))
            assert st == 303, f"repo {name}: {st}"

        def mint(name, scope):
            st, _, body = admin.post("/settings/tokens", admin.form(name=name, scope=scope))
            m = re.search(r"okuninushi_[0-9a-f]{64}", body)
            assert st == 200 and m, f"mint {name}: {st}"
            return m.group(0)

        full = basic("admin", mint("full", "full"))
        readtok = basic("admin", mint("ro", "read"))
        viewer = basic("viewer1", viewer_tok)
        outsider = basic("outsider", outsider_tok)
        lfs = Lfs(port)
        other = Lfs(port, repo="other")
        check("setup: users, tokens and repositories exist", True)

        blob = os.urandom(40_000)
        oid = sha(blob)

        # ---- batch (upload) ----
        st, hd, js = lfs.batch(full, "upload", [{"oid": oid, "size": len(blob)}])
        obj = (js.get("objects") or [{}])[0]
        acts = obj.get("actions", {})
        up_href = acts.get("upload", {}).get("href", "")
        ver_href = acts.get("verify", {}).get("href", "")
        check("batch upload: 200, LFS media type, transfer basic",
              st == 200 and hd.get("content-type", "").startswith(LFS) and js.get("transfer") == "basic",
              f"st={st} ct={hd.get('content-type')} js={js}")
        check("batch upload: absolute upload and verify hrefs on this host",
              up_href.startswith(f"http://127.0.0.1:{port}/demo/app.git/info/lfs/objects/{oid}")
              and ver_href == f"http://127.0.0.1:{port}/demo/app.git/info/lfs/verify",
              f"{up_href} {ver_href}")

        # ---- upload -> verify -> download ----
        st, _, _ = lfs.put(full, path_of(up_href), blob)
        check("PUT upload answers 200", st == 200, f"st={st}")
        st, _, _ = lfs.req("POST", path_of(ver_href), {**full, "Content-Type": LFS},
                           json.dumps({"oid": oid, "size": len(blob)}).encode())
        check("verify answers 200 for the stored object", st == 200, f"st={st}")
        st, _, _ = lfs.req("POST", path_of(ver_href), {**full, "Content-Type": LFS},
                           json.dumps({"oid": oid, "size": len(blob) + 1}).encode())
        check("verify with a wrong size is refused", st == 422, f"st={st}")
        st, _, _ = lfs.req("POST", path_of(ver_href), {**full, "Content-Type": LFS},
                           json.dumps({"oid": sha(b"nope"), "size": 4}).encode())
        check("verify of an unknown object answers 404", st == 404, f"st={st}")
        st, _, js = lfs.batch(full, "upload", [{"oid": oid, "size": len(blob)}])
        check("batch upload of a stored object carries no actions",
              st == 200 and "actions" not in js["objects"][0] and "error" not in js["objects"][0], f"{js}")
        st, _, js = lfs.batch(full, "download", [{"oid": oid, "size": len(blob)}])
        dl_href = js["objects"][0].get("actions", {}).get("download", {}).get("href", "")
        check("batch download of a stored object offers a download href", bool(dl_href), f"{js}")
        st, hd, data = lfs.get(full, path_of(dl_href))
        check("GET returns the exact bytes", st == 200 and data == blob and int(hd.get("content-length", -1)) == len(blob),
              f"st={st} len={len(data)}")
        st, _, js = lfs.batch(full, "download", [{"oid": sha(b"missing"), "size": 7}])
        check("batch download of an unknown object is a per-object 404",
              st == 200 and js["objects"][0].get("error", {}).get("code") == 404, f"{js}")

        # ---- isolation between repositories ----
        st, _, _ = other.get(full, f"{other.base}/objects/{oid}")
        check("an object stored in one repository is 404 through another", st == 404, f"st={st}")
        st, _, js = other.batch(full, "download", [{"oid": oid, "size": len(blob)}])
        check("batch download in another repository reports 404", js["objects"][0].get("error", {}).get("code") == 404, f"{js}")

        # ---- permissions ----
        st, hd, js = lfs.batch(None, "download", [{"oid": oid, "size": len(blob)}])
        check("no credentials: 401 with LFS-Authenticate",
              st == 401 and "lfs-authenticate" in hd, f"st={st} {hd}")
        st, _, _ = lfs.batch(outsider, "download", [{"oid": oid, "size": len(blob)}])
        check("non-member is told 404", st == 404, f"st={st}")
        st, _, js = lfs.batch(viewer, "download", [{"oid": oid, "size": len(blob)}])
        check("viewer may download", st == 200 and "download" in js["objects"][0].get("actions", {}), f"st={st}")
        st, _, _ = lfs.batch(viewer, "upload", [{"oid": sha(b"v"), "size": 1}])
        check("viewer upload batch is 403", st == 403, f"st={st}")
        st, _, _ = lfs.put(viewer, f"{lfs.base}/objects/{sha(b'v')}", b"v")
        check("viewer PUT is 403", st == 403, f"st={st}")
        st, _, _ = lfs.batch(readtok, "upload", [{"oid": sha(b"v"), "size": 1}])
        check("read-only token upload batch is 403", st == 403, f"st={st}")
        st, _, _ = lfs.put(readtok, f"{lfs.base}/objects/{sha(b'v')}", b"v")
        check("read-only token PUT is 403", st == 403, f"st={st}")
        st, _, data = lfs.get(readtok, f"{lfs.base}/objects/{oid}")
        check("read-only token may download", st == 200 and data == blob, f"st={st}")
        if runner_tok:
            rb = {"Authorization": f"Bearer {runner_tok.group(0)}"}
            st, _, data = lfs.get(rb, f"{lfs.base}/objects/{oid}")
            check("CI runner token may download", st == 200 and data == blob, f"st={st}")
            st, _, _ = lfs.batch(rb, "upload", [{"oid": sha(b"v"), "size": 1}])
            check("CI runner token upload batch is 403", st == 403, f"st={st}")
        else:
            check("runner token could be read from create-runner output", False, runner_out[:200])

        # ---- sha mismatch ----
        bad_oid = sha(b"claimed content")
        payload = b"different content!"
        st, _, _ = lfs.put(full, f"{lfs.base}/objects/{bad_oid}?size={len(payload)}", payload)
        check("PUT whose bytes do not hash to the oid is 422", st == 422, f"st={st}")
        st, _, _ = lfs.get(full, f"{lfs.base}/objects/{bad_oid}")
        check("the mismatching object was not stored", st == 404, f"st={st}")
        st, _, _ = lfs.put(full, f"{lfs.base}/objects/{sha(payload)}?size={len(payload) + 5}", payload)
        check("PUT with Content-Length different from ?size is 422", st == 422, f"st={st}")
        leftovers = [p for p in glob.glob(os.path.join(data_dir, "lfs", "*", "tmp", "*"))]
        check("no temporary file is left in the store", not leftovers, str(leftovers))

        # ---- input validation ----
        st, _, _ = lfs.get(full, f"{lfs.base}/objects/not-an-oid")
        check("GET of a malformed oid is 404", st == 404, f"st={st}")
        st, _, _ = lfs.get(full, f"{lfs.base}/objects/{oid.upper()}")
        check("GET of an upper-case oid is 404", st == 404, f"st={st}")
        st, _, js = lfs.batch(full, "upload", [{"oid": "xyz", "size": 1}, {"oid": oid, "size": -1},
                                               {"oid": oid, "size": 1.5}])
        check("malformed objects get per-object 422",
              st == 200 and [o.get("error", {}).get("code") for o in js["objects"]] == [422, 422, 422], f"{js}")
        st, _, _ = lfs.batch(full, "upload", [], raw=b"{not json")
        check("invalid JSON is 400", st == 400, f"st={st}")
        st, _, _ = lfs.batch(full, "upload", [], raw=b"[" * 5000)
        check("deeply nested JSON is 400", st == 400, f"st={st}")
        st, _, _ = lfs.batch(full, "frobnicate", [])
        check("unknown operation is 422", st == 422, f"st={st}")
        st, _, _ = lfs.batch(full, "upload", [], extra={"transfers": ["tus"]})
        check("a transfer list without basic is 422", st == 422, f"st={st}")
        st, _, js = lfs.batch(full, "upload", [{"oid": oid, "size": 1}], extra={"hash_algo": "sha512"})
        check("hash_algo other than sha256 is a per-object 409",
              js["objects"][0].get("error", {}).get("code") == 409, f"{js}")

        # ---- limits ----
        big = MAX_OBJECT + 1
        st, _, js = lfs.batch(full, "upload", [{"oid": sha(b"big"), "size": big}])
        check("batch upload over the per-object limit is a per-object 422",
              st == 200 and js["objects"][0].get("error", {}).get("code") == 422, f"{js}")
        code = raw_put_headers_only(port, f"{lfs.base}/objects/{sha(b'big')}", {**full}, big)
        check("PUT announcing more than the limit is 413 before the body", code == 413, f"code={code}")
        # over-limit chunked body (no Content-Length, no ?size)
        chunks = (os.urandom(32_768) for _ in range(5))  # 160 KiB > MAX_OBJECT
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        code = 0
        chunk_msg = b""
        try:
            conn.request("PUT", f"{lfs.base}/objects/{sha(b'chunky')}",
                         body=chunks, headers=dict(full), encode_chunked=True)
            resp = conn.getresponse()
            code = resp.status
            chunk_msg = resp.read()[:200]
        except (OSError, http.client.HTTPException):
            code = -1  # server cut the connection while we were still sending
        finally:
            conn.close()
        st, _, _ = lfs.get(full, f"{lfs.base}/objects/{sha(b'chunky')}")
        check("an over-limit chunked body is refused and not stored", code in (413, -1) and st == 404,
              f"code={code} get={st} msg={chunk_msg!r}")

        # quota: 40_000 already stored; two more of 60_000 -> 160_000 > 150_000
        b2 = os.urandom(60_000)
        b3 = os.urandom(60_000)
        st, _, js = lfs.batch(full, "upload", [{"oid": sha(b2), "size": len(b2)}, {"oid": sha(b3), "size": len(b3)}])
        codes = [o.get("error", {}).get("code") for o in js["objects"]]
        check("batch counts announced bytes against the quota (first fits, second does not)",
              st == 200 and codes == [None, 422], f"{js}")
        st, _, _ = lfs.put(full, f"{lfs.base}/objects/{sha(b2)}?size={len(b2)}", b2)
        check("upload within the quota is stored", st == 200, f"st={st}")
        st, _, _ = lfs.put(full, f"{lfs.base}/objects/{sha(b3)}?size={len(b3)}", b3)
        check("upload past the quota is 507", st == 507, f"st={st}")
        st, _, _ = lfs.get(full, f"{lfs.base}/objects/{sha(b3)}")
        check("the over-quota object was not stored", st == 404, f"st={st}")

        # a restart re-reads the usage from disk and keeps enforcing the quota
        stop_server(server)
        server = start_server(tmp, env, port, log_path=log)
        st, _, _ = lfs.put(full, f"{lfs.base}/objects/{sha(b3)}?size={len(b3)}", b3)
        check("quota survives a restart (usage is recounted from the store)", st == 507, f"st={st}")
        st, _, data = lfs.get(full, f"{lfs.base}/objects/{oid}")
        check("stored objects survive a restart", st == 200 and data == blob, f"st={st}")

        # ---- backup / restore carries the LFS store ----
        stop_server(server)
        server = None
        bdir = os.path.join(tmp, "backups")
        run([BINARY, "backup", "create", "--backup-dir", bdir, "--data-dir", data_dir,
             "--allow-running"], env=env)  # the lock file of a killed (Windows) server stays
        archives = sorted(glob.glob(os.path.join(bdir, "*")))
        check("backup create wrote an archive", len(archives) == 1, str(archives))
        data2 = os.path.join(tmp, "data2")
        run([BINARY, "backup", "restore", archives[0], "--yes", "--backup-dir", bdir, "--data-dir", data2], env=env)
        env2 = dict(env)
        env2["OKUNINUSHI_DATA_DIR"] = data2
        port2 = free_port()
        server = start_server(tmp, env2, port2, log_path=os.path.join(tmp, "server2.log"))
        st, _, data = Lfs(port2).get(full, f"{lfs.base}/objects/{oid}")
        check("an object is downloadable from the restored instance", st == 200 and data == blob, f"st={st}")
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
    for name, _, detail in failed:
        print(f"  FAILED: {name} {detail}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
