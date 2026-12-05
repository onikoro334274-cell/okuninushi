#!/usr/bin/env python3
"""Okuninushi HTTP/1.1 compatibility checks (raw-socket level).

The Python http.client used by the other suites hides the wire
protocol; this suite talks to kunitokotachi with raw sockets to verify the
edge cases real clients depend on:

  - keep-alive: two requests over one connection
  - pipelining: two requests sent in a single write
  - a chunked request body (login form), including a chunk-size line
    split across two TCP segments and a chunk extension
  - a plain Content-Length request body as the baseline

(git clone/push compatibility with the real git client is covered by
e2e_check.py and backup_check.py.)

Standard library only. Usage:

    cargo build --release
    python3 tests/http_compat_check.py [--keep]

Exit code 0 = all checks passed.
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

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINARY = os.path.join(ROOT, "target", "release", "okuninushi")
ADMIN_PW = "admin-pass-123"

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


class RawConn:
    """A raw HTTP/1.1 connection with response parsing."""

    def __init__(self, port: int):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=30)
        self.buf = b""

    def send(self, data: bytes) -> None:
        self.sock.sendall(data)

    def _fill(self) -> None:
        chunk = self.sock.recv(65536)
        if not chunk:
            raise ConnectionError("server closed the connection")
        self.buf += chunk

    def _read_until(self, marker: bytes) -> bytes:
        while marker not in self.buf:
            self._fill()
        idx = self.buf.index(marker) + len(marker)
        out, self.buf = self.buf[:idx], self.buf[idx:]
        return out

    def _read_exact(self, n: int) -> bytes:
        while len(self.buf) < n:
            self._fill()
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def read_response(self):
        head = self._read_until(b"\r\n\r\n").decode("iso-8859-1")
        lines = head.split("\r\n")
        status = int(lines[0].split(" ")[1])
        headers = {}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers.setdefault(k.strip().lower(), []).append(v.strip())
        if "chunked" in ",".join(headers.get("transfer-encoding", [])):
            body = b""
            while True:
                size_line = self._read_until(b"\r\n").decode("iso-8859-1").strip()
                size = int(size_line.split(";")[0], 16)
                if size == 0:
                    # Trailers end with an empty line.
                    while True:
                        line = self._read_until(b"\r\n")
                        if line == b"\r\n":
                            break
                    break
                body += self._read_exact(size)
                self._read_exact(2)  # trailing CRLF
        elif "content-length" in headers:
            body = self._read_exact(int(headers["content-length"][0]))
        else:
            body = b""
        return status, headers, body

    def close(self) -> None:
        self.sock.close()


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, env=None):
    proc = subprocess.run(
        cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=120,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"command failed {cmd}: {proc.stderr.strip()[:400]}")
    return proc


def get_login_csrf(port: int):
    """GET /login on a fresh connection; return (conn, csrf, cookies)."""
    conn = RawConn(port)
    conn.send(b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n")
    status, headers, _ = conn.read_response()
    assert status == 200, f"GET /login: {status}"
    cookies = {}
    for value in headers.get("set-cookie", []):
        pair = value.split(";", 1)[0]
        if "=" in pair:
            k, v = pair.split("=", 1)
            cookies[k.strip()] = v.strip()
    return conn, cookies.get("okuninushi_csrf", ""), cookies


def cookie_header(cookies) -> str:
    return "; ".join(f"{k}={v}" for k, v in cookies.items())


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-http-")
    port = free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"

    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server = subprocess.Popen(
            [BINARY, "serve"], cwd=tmp, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        deadline = time.time() + 30
        while True:
            try:
                c = RawConn(port)
                c.send(b"GET /login HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                status, _, _ = c.read_response()
                c.close()
                if status == 200:
                    break
            except OSError:
                pass
            if time.time() > deadline:
                raise RuntimeError("server did not come up")
            time.sleep(0.2)

        # --- baseline: Content-Length login ------------------------------
        conn, csrf, cookies = get_login_csrf(port)
        body = urllib.parse.urlencode({
            "login": "admin", "password": ADMIN_PW, "csrf_token": csrf,
        }).encode()
        conn.send(
            b"POST /login HTTP/1.1\r\nHost: localhost\r\n"
            b"Content-Type: application/x-www-form-urlencoded\r\n"
            + f"Content-Length: {len(body)}\r\n".encode()
            + f"Cookie: {cookie_header(cookies)}\r\n\r\n".encode()
            + body
        )
        status, _, _ = conn.read_response()
        check("Content-Length POST (login) succeeds", status == 303,
              f"status={status}")
        conn.close()

        # --- keep-alive: two requests, one connection ---------------------
        conn = RawConn(port)
        conn.send(b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n")
        s1, _, _ = conn.read_response()
        conn.send(b"GET /register HTTP/1.1\r\nHost: localhost\r\n\r\n")
        s2, _, _ = conn.read_response()
        check("keep-alive serves two requests on one connection",
              s1 == 200 and s2 == 200, f"statuses={s1},{s2}")
        conn.close()

        # --- pipelining: both requests in one write ------------------------
        conn = RawConn(port)
        conn.send(
            b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n"
            b"GET /register HTTP/1.1\r\nHost: localhost\r\n\r\n"
        )
        s1, _, _ = conn.read_response()
        s2, _, _ = conn.read_response()
        check("pipelined requests are answered in order",
              s1 == 200 and s2 == 200, f"statuses={s1},{s2}")
        conn.close()

        # --- chunked login, chunk-size line split across segments -----------
        conn, csrf, cookies = get_login_csrf(port)
        body = urllib.parse.urlencode({
            "login": "admin", "password": ADMIN_PW, "csrf_token": csrf,
        }).encode()
        head = (
            b"POST /login HTTP/1.1\r\nHost: localhost\r\n"
            b"Content-Type: application/x-www-form-urlencoded\r\n"
            b"Transfer-Encoding: chunked\r\n"
            + f"Cookie: {cookie_header(cookies)}\r\n\r\n".encode()
        )
        conn.send(head)
        # First chunk carries half the body; its size line is itself
        # split across two TCP segments.
        half = len(body) // 2
        size_line = f"{half:x}\r\n".encode()
        conn.send(size_line[:1])
        time.sleep(0.05)
        conn.send(size_line[1:] + body[:half] + b"\r\n")
        # Second chunk uses a chunk extension.
        rest = body[half:]
        conn.send(f"{len(rest):x};foo=bar\r\n".encode() + rest + b"\r\n")
        conn.send(b"0\r\nX-Trailer: done\r\n\r\n")
        status, _, _ = conn.read_response()
        check("chunked POST (split size line + extension + trailer) succeeds",
              status == 303, f"status={status}")
        conn.close()

        # --- chunked body dribbled one byte at a time -----------------------
        conn, csrf, cookies = get_login_csrf(port)
        body = urllib.parse.urlencode({
            "login": "admin", "password": ADMIN_PW, "csrf_token": csrf,
        }).encode()
        payload = (
            b"POST /login HTTP/1.1\r\nHost: localhost\r\n"
            b"Content-Type: application/x-www-form-urlencoded\r\n"
            b"Transfer-Encoding: chunked\r\n"
            + f"Cookie: {cookie_header(cookies)}\r\n\r\n".encode()
            + f"{len(body):x}\r\n".encode() + body + b"\r\n0\r\n\r\n"
        )
        for i in range(0, len(payload), 7):
            conn.send(payload[i:i + 7])
        status, _, _ = conn.read_response()
        check("chunked POST dribbled in 7-byte segments succeeds",
              status == 303, f"status={status}")
        conn.close()

    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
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
