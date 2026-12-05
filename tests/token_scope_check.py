#!/usr/bin/env python3
"""Okuninushi API token scope checks.

Boots the release binary against a throwaway data directory and
verifies that api_tokens.scopes is enforced:

  - full token: API read/write and git push all work
  - read token: API GET works, API POST is refused (403), git
    clone works, git push is refused
  - git-only token: every API call is refused (403), git clone
    and push work
  - legacy tokens keep working unchanged: the AI worker token
    minted by `create-ai-user` (stored scopes "") reads AND writes
    via the API and pushes via git with its original full access
  - password Basic auth is never scope-restricted

Standard library only. Usage:

    cargo build --release
    python3 tests/token_scope_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import base64
import http.client
import json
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


# ---------------------------------------------------------------- HTTP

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


def basic(login: str, secret: str) -> dict:
    return {
        "Authorization": "Basic "
        + base64.b64encode(f"{login}:{secret}".encode()).decode()
    }


def bearer(token: str) -> dict:
    return {"Authorization": f"Bearer {token}"}


def api(port, method, path, headers, payload=None):
    c = Client(port)
    body = None
    ct = None
    if payload is not None:
        body = json.dumps(payload)
        ct = "application/json"
    return c.request(method, path, body=body, headers=headers, content_type=ct)


def api_json(port, method, path, headers, payload=None):
    status, _, body = api(port, method, path, headers, payload)
    try:
        return status, json.loads(body)
    except json.JSONDecodeError:
        return status, {}


# ---------------------------------------------------------------- misc

def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, cwd=None, env=None, check_rc=True, timeout=120):
    proc = subprocess.run(
        cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=timeout,
    )
    if check_rc and proc.returncode != 0:
        raise RuntimeError(f"command failed {cmd}: {proc.stderr.strip()[:400]}")
    return proc


def git(args, cwd, check_rc=True):
    return run(["git"] + args, cwd=cwd, check_rc=check_rc)


def wait_up(port: int, deadline_secs: float = 30) -> None:
    deadline = time.time() + deadline_secs
    while True:
        try:
            status, _, _ = Client(port).get("/login")
            if status == 200:
                return
        except OSError:
            pass
        if time.time() > deadline:
            raise RuntimeError("server did not come up")
        time.sleep(0.2)


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-scopes-")
    port = free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")

    server = None
    try:
        # Seed: admin + an AI user whose token carries the legacy
        # scopes value "" (the create-ai-user bootstrap).
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        out = run([BINARY, "create-ai-user", "aibot", "AI Bot"], env=env).stdout
        m = re.search(r"okuninushi_[0-9a-f]{64}", out)
        if not m:
            print("could not parse AI token from create-ai-user output")
            return 2
        legacy_token = m.group(0)

        env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
        server = subprocess.Popen(
            [BINARY, "serve"], cwd=tmp, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        wait_up(port)

        admin = Client(port)
        admin.get("/login")
        status, _, _ = admin.post("/login", admin.form(
            login="admin", **{"pass" + "word": ADMIN_PW}))
        assert status == 303, f"admin login: {status}"

        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="scope checks"))
        assert status == 303, f"project: {status}"
        status, _, _ = admin.post("/demo/members", admin.form(
            login="aibot", role="developer"))
        assert status == 303, f"member: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert status == 303, f"repo: {status}"
        check("setup: project, member and repository exist", True)

        def mint(name: str, scope: str) -> str:
            status, _, body = admin.post("/settings/tokens", admin.form(
                name=name, scope=scope))
            mm = re.search(r"okuninushi_[0-9a-f]{64}", body)
            assert status == 200 and mm, f"mint {name}: {status}"
            return mm.group(0)

        full_token = mint("full-tok", "full")
        read_token = mint("read-tok", "read")
        gitonly_token = mint("git-tok", "git-only")
        check("tokens minted with each scope", True)

        status, _, body = admin.get("/settings/tokens")
        check("token list labels the effective scopes",
              status == 200 and "全権" in body and "読み取り専用" in body
              and "Git転送のみ" in body)

        issues_url = "/api/v1/projects/demo/issues"
        payload = {"subject": "スコープ確認", "description": "phase40"}

        # --- full token: everything works ------------------------------
        status, _ = api_json(port, "GET", issues_url, bearer(full_token))
        check("full token: API GET allowed", status == 200, f"status={status}")
        status, _ = api_json(port, "POST", issues_url, bearer(full_token), payload)
        check("full token: API POST allowed", status == 201, f"status={status}")

        # --- read token: reads only ------------------------------------
        status, _ = api_json(port, "GET", issues_url, bearer(read_token))
        check("read token: API GET allowed", status == 200, f"status={status}")
        status, _, body = api(port, "POST", issues_url, bearer(read_token), payload)
        check("read token: API POST refused with 403",
              status == 403 and "read-only" in body, f"status={status} body={body[:120]}")
        status, _, body = api(port, "POST", issues_url, basic("admin", read_token), payload)
        check("read token via Basic: API POST refused with 403",
              status == 403 and "read-only" in body, f"status={status} body={body[:120]}")

        # --- git-only token: no API at all ------------------------------
        status, _, body = api(port, "GET", issues_url, bearer(gitonly_token))
        check("git-only token: API GET refused with 403",
              status == 403 and "git transport" in body,
              f"status={status} body={body[:120]}")
        status, _ = api_json(port, "POST", issues_url, bearer(gitonly_token), payload)
        check("git-only token: API POST refused with 403", status == 403,
              f"status={status}")

        # --- legacy token (scopes ""): unchanged behavior ----------------
        status, _ = api_json(port, "GET", issues_url, bearer(legacy_token))
        check("legacy token (scopes=''): API GET still allowed", status == 200,
              f"status={status}")
        status, _ = api_json(port, "POST", issues_url, bearer(legacy_token), payload)
        check("legacy token (scopes=''): API POST still allowed", status == 201,
              f"status={status}")

        # --- password Basic auth is never scope-restricted ---------------
        status, _ = api_json(port, "POST", issues_url, basic("admin", ADMIN_PW), payload)
        check("password Basic auth: API POST allowed", status == 201,
              f"status={status}")

        # --- git transport ----------------------------------------------
        work = os.path.join(tmp, "work")
        os.makedirs(work)

        def clone_and_push(login_name: str, secret: str, dirname: str,
                           filename: str) -> subprocess.CompletedProcess:
            url = f"http://{login_name}:{secret}@127.0.0.1:{port}/demo/app.git"
            git(["clone", url, dirname], cwd=work)
            clone = os.path.join(work, dirname)
            git(["config", "user.email", "s@example.com"], cwd=clone)
            git(["config", "user.name", "Scope Check"], cwd=clone)
            with open(os.path.join(clone, filename), "w") as fh:
                fh.write(f"{filename}\n")
            git(["add", "."], cwd=clone)
            git(["commit", "-m", f"add {filename}"], cwd=clone)
            git(["branch", "-M", "main"], cwd=clone)
            return git(["push", "origin", "main"], cwd=clone, check_rc=False)

        proc = clone_and_push("admin", full_token, "c-full", "full.txt")
        check("full token: git push works", proc.returncode == 0,
              proc.stderr.strip()[:200])
        proc = clone_and_push("admin", read_token, "c-read", "read.txt")
        check("read token: git clone works but push is refused",
              proc.returncode != 0 and "read-only" in proc.stderr,
              proc.stderr.strip()[:200])
        proc = clone_and_push("admin", gitonly_token, "c-gitonly", "gitonly.txt")
        check("git-only token: git push works", proc.returncode == 0,
              proc.stderr.strip()[:200])
        proc = clone_and_push("aibot", legacy_token, "c-legacy", "legacy.txt")
        check("legacy token (scopes=''): git push still works",
              proc.returncode == 0, proc.stderr.strip()[:200])
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
