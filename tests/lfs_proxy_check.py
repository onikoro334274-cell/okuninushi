#!/usr/bin/env python3
"""Okuninushi Git LFS through ukihashi (TLS reverse proxy).

Starts okuninushi (trusting 127.0.0.1 as a proxy) behind ukihashi with a
self-signed certificate and checks over HTTPS that:

  * the batch answer's hrefs are https://<the public host>/... (an http
    href would make the client's PUT hit ukihashi's 301)
  * a 3 MiB upload through the proxy (PUT, streamed) and the download
    back are byte-identical
  * a PUT announcing more than ukihashi's --max-body-mb is refused by
    the proxy with 413 before the body is sent

Standard library + the `openssl` command. Usage:

    cargo build --release          # builds okuninushi and ukihashi
    python3 tests/lfs_proxy_check.py
"""

from __future__ import annotations

import base64
import hashlib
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
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import ADMIN_PW, BINARY, login_admin, start_server, stop_server  # noqa: E402
from lfs_check import free_port  # noqa: E402

UKIHASHI = os.path.join(os.path.dirname(BINARY), "ukihashi.exe" if os.name == "nt" else "ukihashi")
RESULTS: list[tuple[str, bool, str]] = []


def check(name, ok, detail=""):
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def https(port, method, path, headers, body=None):
    conn = http.client.HTTPSConnection("localhost", port, timeout=60,
                                       context=ssl._create_unverified_context())
    try:
        conn.request(method, path, body=body, headers=headers)
        r = conn.getresponse()
        return r.status, r.read()
    finally:
        conn.close()


def main() -> int:
    for b in (BINARY, UKIHASHI):
        if not os.path.exists(b):
            print(f"missing {b} - run: cargo build --release")
            return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-lfsproxy-")
    cert, key = os.path.join(tmp, "c.pem"), os.path.join(tmp, "k.pem")
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", key,
                    "-out", cert, "-days", "1", "-subj", "/CN=localhost"],
                   check=True, capture_output=True)
    port, pport = free_port(), free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    env["OKUNINUSHI_TRUSTED_PROXIES"] = "127.0.0.1"
    server = proxy = None
    try:
        subprocess.run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env, check=True,
                       capture_output=True)
        server = start_server(tmp, env, port, log_path=os.path.join(tmp, "server.log"))
        admin = login_admin(port)
        assert admin.post("/projects", admin.form(key="demo", name="Demo", description="x"))[0] == 303
        assert admin.post("/demo/repos", admin.form(name="app"))[0] == 303
        st, _, body = admin.post("/settings/tokens", admin.form(name="t", scope="full"))
        tok = re.search(r"okuninushi_[0-9a-f]{64}", body).group(0)
        auth = {"Authorization": "Basic " + base64.b64encode(f"admin:{tok}".encode()).decode()}

        proxy = subprocess.Popen(
            [UKIHASHI, "--listen", f"127.0.0.1:{pport}", "--cert", cert, "--key", key,
             "--backend", f"127.0.0.1:{port}", "--max-body-mb", "4"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(50):
            try:
                socket.create_connection(("127.0.0.1", pport), timeout=0.2).close()
                break
            except OSError:
                time.sleep(0.1)

        blob = os.urandom(3 * 1024 * 1024)
        oid = hashlib.sha256(blob).hexdigest()
        base = "/demo/app.git/info/lfs"
        st, raw = https(pport, "POST", base + "/objects/batch",
                        {**auth, "Content-Type": "application/vnd.git-lfs+json"},
                        json.dumps({"operation": "upload", "transfers": ["basic"],
                                    "objects": [{"oid": oid, "size": len(blob)}]}).encode())
        js = json.loads(raw)
        up = js["objects"][0]["actions"]["upload"]["href"]
        ver = js["objects"][0]["actions"]["verify"]["href"]
        check("hrefs are https on the public host",
              up.startswith(f"https://localhost:{pport}/demo/app.git/info/lfs/objects/{oid}")
              and ver.startswith(f"https://localhost:{pport}/"), f"{up} {ver}")
        st, _ = https(pport, "PUT", up[len(f"https://localhost:{pport}"):], auth, blob)
        check("3 MiB PUT through the proxy answers 200", st == 200, f"st={st}")
        st, got = https(pport, "GET", f"{base}/objects/{oid}", auth)
        check("GET through the proxy is byte-identical", st == 200 and got == blob, f"st={st} len={len(got)}")

        s = socket.create_connection(("127.0.0.1", pport), timeout=15)
        s = ssl._create_unverified_context().wrap_socket(s, server_hostname="localhost")
        hdr = (f"PUT {base}/objects/{hashlib.sha256(b'big').hexdigest()} HTTP/1.1\r\nHost: localhost\r\n"
               f"Authorization: {auth['Authorization']}\r\nContent-Length: {5 * 1024 * 1024}\r\n\r\n")
        s.sendall(hdr.encode())
        head = s.recv(4096).decode("latin-1")
        check("the proxy refuses an announced body over its limit (413)", head.startswith("HTTP/1.1 413"), head[:60])
        s.close()
    finally:
        for p in (proxy,):
            if p and p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    p.kill()
        stop_server(server)
        shutil.rmtree(tmp, ignore_errors=True)
    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    for name, _, detail in failed:
        print(f"  FAILED: {name} {detail}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
