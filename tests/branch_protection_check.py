#!/usr/bin/env python3
"""Okuninushi human branch protection checks.

Boots the release binary against a throwaway data directory and
verifies the per-repository protection settings over real git
HTTP pushes:

  - protection off (default): direct push to the default branch
    and force push work as before
  - no_direct_push on: direct pushes to the default branch are
    refused, feature-branch pushes still work, and a pull request
    merge still lands on the default branch (merges are
    server-side, never blocked)
  - no_force_push on: non-fast-forward pushes are refused while
    normal pushes pass
  - turning the settings off again restores the old behavior
    (the emergency escape hatch), and only project admins can
    change them

Standard library only. Usage:

    cargo build --release
    python3 tests/branch_protection_check.py [--keep]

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
USER_PW = "user-pass-123"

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


def bearer(token: str) -> dict:
    return {"Authorization": f"Bearer {token}"}


def api_json(port, method, path, headers, payload=None):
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
    tmp = tempfile.mkdtemp(prefix="okuninushi-protect-")
    port = free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")

    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
        server = subprocess.Popen(
            [BINARY, "serve"], cwd=tmp, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        wait_up(port)

        def login(login_name: str, pw: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(
                login=login_name, **{"pass" + "word": pw}))
            assert status == 303, f"login {login_name}: {status}"
            return c

        admin = login("admin", ADMIN_PW)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="protection checks"))
        assert status == 303, f"project: {status}"

        rc = Client(port)
        rc.get("/register")
        status, _, _ = rc.post("/register", rc.form(
            login="dev", display_name="dev", **{"pass" + "word": USER_PW}))
        assert status == 303, f"register dev: {status}"
        status, _, _ = admin.post("/demo/members", admin.form(
            login="dev", role="developer"))
        assert status == 303, f"member: {status}"
        dev = login("dev", USER_PW)

        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert status == 303, f"repo: {status}"

        status, _, body = admin.post("/settings/tokens", admin.form(
            name="protect", scope="full"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert status == 200 and m, f"token: {status}"
        token = m.group(0)

        status, repos = api_json(port, "GET", "/api/v1/projects/demo/repos",
                                 bearer(token))
        repo_id = next(r["id"] for r in repos["repositories"] if r["name"] == "app")
        check("setup: project, repository and token exist", True)

        def set_protection(client: Client, direct: bool, force: bool):
            fields = {"repository_id": str(repo_id)}
            if direct:
                fields["no_direct_push"] = "on"
            if force:
                fields["no_force_push"] = "on"
            return client.post("/demo/settings/branch_protection",
                               client.form(**fields))

        # A project developer (not admin) cannot change the settings.
        status, _, _ = set_protection(dev, True, True)
        check("non-admin cannot change branch protection", status == 403,
              f"status={status}")

        # The settings page renders the protection form for admins.
        status, _, body = admin.get("/demo/settings")
        check("settings page shows the branch protection form",
              status == 200 and 'action="/demo/settings/branch_protection"' in body
              and "ブランチ保護" in body)

        # --- git work area ----------------------------------------------
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        url = f"http://admin:{token}@127.0.0.1:{port}/demo/app.git"
        git(["clone", url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        git(["config", "user.email", "p@example.com"], cwd=clone)
        git(["config", "user.name", "Protect Check"], cwd=clone)

        def commit_file(name: str, text: str) -> None:
            with open(os.path.join(clone, name), "w") as fh:
                fh.write(text)
            git(["add", "."], cwd=clone)
            git(["commit", "-m", f"add {name}"], cwd=clone)

        def remote_tip(ref: str) -> str:
            out = git(["ls-remote", "origin", ref], cwd=clone).stdout.split()
            return out[0] if out else ""

        commit_file("README.md", "# app\n")
        git(["branch", "-M", "main"], cwd=clone)
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("protection off: direct push to main works",
              proc.returncode == 0, proc.stderr.strip()[:200])
        main_tip = remote_tip("main")

        # --- no_direct_push ----------------------------------------------
        status, _, _ = set_protection(admin, True, False)
        check("admin enables no_direct_push", status == 303, f"status={status}")

        commit_file("direct.txt", "direct\n")
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("no_direct_push: direct push to main is refused",
              proc.returncode != 0, proc.stderr.strip()[:200])
        check("no_direct_push: remote main did not move",
              remote_tip("main") == main_tip)

        git(["checkout", "-b", "feat"], cwd=clone)
        proc = git(["push", "origin", "feat"], cwd=clone, check_rc=False)
        check("no_direct_push: feature branch push still works",
              proc.returncode == 0, proc.stderr.strip()[:200])

        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="feat", target_branch="main",
            title="feature PR", body=""))
        assert status == 303, f"PR create: {status}"
        status, pulls = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pulls",
                                 bearer(token))
        pr = next((p for p in pulls["pull_requests"]
                   if p.get("source_branch") == "feat"), None)
        assert pr is not None, "PR not listed"
        status, merged = api_json(port, "POST", f"/api/v1/pulls/{pr['id']}/merge",
                                  bearer(token), {"method": "merge"})
        check("no_direct_push: PR merge still lands on main",
              status == 200 and merged.get("status") == "merged",
              f"status={status} body={merged}")
        check("no_direct_push: main advanced via the merge",
              remote_tip("main") != main_tip)
        main_tip = remote_tip("main")

        # Emergency escape: turning protection off restores direct pushes.
        status, _, _ = set_protection(admin, False, False)
        assert status == 303, f"disable: {status}"
        git(["fetch", "origin"], cwd=clone)
        git(["checkout", "main"], cwd=clone)
        git(["merge", "--ff-only", "origin/main"], cwd=clone)
        commit_file("after.txt", "after\n")
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("protection off again: direct push works (escape hatch)",
              proc.returncode == 0, proc.stderr.strip()[:200])
        main_tip = remote_tip("main")

        # --- no_force_push -------------------------------------------------
        status, _, _ = set_protection(admin, False, True)
        check("admin enables no_force_push", status == 303, f"status={status}")
        commit_file("normal.txt", "normal\n")
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("no_force_push: normal fast-forward push works",
              proc.returncode == 0, proc.stderr.strip()[:200])
        main_tip = remote_tip("main")

        git(["commit", "--amend", "-m", "rewritten history"], cwd=clone)
        proc = git(["push", "--force", "origin", "main"], cwd=clone, check_rc=False)
        check("no_force_push: force push is refused",
              proc.returncode != 0, proc.stderr.strip()[:200])
        check("no_force_push: remote main did not move",
              remote_tip("main") == main_tip)

        status, _, _ = set_protection(admin, False, False)
        assert status == 303, f"disable2: {status}"
        proc = git(["push", "--force", "origin", "main"], cwd=clone, check_rc=False)
        check("no_force_push off again: force push works",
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
