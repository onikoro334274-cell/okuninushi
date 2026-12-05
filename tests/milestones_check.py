#!/usr/bin/env python3
"""Okuninushi milestone checks.

Boots the release binary against a throwaway data directory and
verifies project milestones end to end:

  - the project tab bar links to /:key/milestones and non-members
    get a 404
  - a project admin/developer can create a milestone (name, due
    date, description); the page explains the split of roles
    (Gantt = issue schedule, milestone = release progress)
  - an issue can be assigned from its detail page and shows the
    milestone there; the milestones page progress counts assigned
    issues and the closed share moves when the issue closes
  - milestones can be edited and closed/reopened; unassigning
    works; viewers (no write role) cannot create or assign

Standard library only. Usage:

    cargo build --release
    python3 tests/milestones_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import http.client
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
    tmp = tempfile.mkdtemp(prefix="okuninushi-milestones-")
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

        def register(login_name: str) -> None:
            c = Client(port)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                login=login_name, display_name=login_name,
                **{"pass" + "word": USER_PW}))
            assert status == 303, f"register {login_name}: {status}"

        def login(login_name: str, pw: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(
                login=login_name, **{"pass" + "word": pw}))
            assert status == 303, f"login {login_name}: {status}"
            return c

        admin = login("admin", ADMIN_PW)
        register("dev")
        register("viewer")
        register("outsider")
        dev = login("dev", USER_PW)
        viewer = login("viewer", USER_PW)
        outsider = login("outsider", USER_PW)

        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="milestone checks"))
        assert status == 303, f"project: {status}"
        for login_name, role in (("dev", "developer"), ("viewer", "viewer")):
            status, _, _ = admin.post("/demo/members", admin.form(
                login=login_name, role=role))
            assert status == 303, f"member {login_name}: {status}"
        check("setup: project with developer and viewer members", True)

        # --- navigation / access --------------------------------------
        status, _, body = dev.get("/demo")
        check("project tab bar links to the milestones page",
              status == 200 and 'href="/demo/milestones"' in body
              and "マイルストーン" in body)
        status, _, _ = outsider.get("/demo/milestones")
        check("non-member gets 404 on the milestones page", status == 404,
              f"status={status}")
        status, _, body = dev.get("/demo/milestones")
        check("milestones page explains the Gantt/milestone split",
              status == 200 and "ガント" in body and "リリース" in body)
        check("empty state is shown before any milestone exists",
              "まだマイルストーンがありません" in body)

        # --- creation ---------------------------------------------------
        status, _, _ = viewer.post("/demo/milestones", viewer.form(
            name="viewer-made", due_date="", description=""))
        check("viewer cannot create a milestone", status == 403,
              f"status={status}")
        status, _, body = dev.post("/demo/milestones", dev.form(
            name="", due_date="", description=""))
        check("empty milestone name is refused with an error",
              status == 200 and "名前を入力してください" in body,
              f"status={status}")
        status, _, _ = dev.post("/demo/milestones", dev.form(
            name="v1.0", due_date="2026-12-20", description="初回リリース"))
        check("developer creates a milestone", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/milestones")
        m = re.search(r"/demo/milestones/(\d+)/closed", body)
        check("milestone is listed with its due date and description",
              status == 200 and "v1.0" in body and "2026-12-20" in body
              and "初回リリース" in body and m is not None)
        ms_id = m.group(1) if m else "0"
        check("progress starts at 0 of 0", "0 / 0" in body)

        # --- assignment from the issue page ------------------------------
        for subject in ("最初の作業", "二番目の作業"):
            status, _, _ = dev.post("/demo/issues", dev.form(
                tracker_id="1", subject=subject, description="ms check"))
            assert status == 303, f"issue {subject}: {status}"
        status, _, body = dev.get("/demo/issues/1")
        check("issue page offers milestone assignment",
              status == 200 and 'action="/demo/issues/1/milestone"' in body)
        status, _, _ = viewer.post("/demo/issues/1/milestone", viewer.form(
            milestone_id=ms_id))
        check("viewer cannot assign a milestone", status == 403,
              f"status={status}")
        status, _, _ = dev.post("/demo/issues/1/milestone", dev.form(
            milestone_id=ms_id))
        check("developer assigns issue #1 to the milestone",
              status == 303, f"status={status}")
        status, _, body = dev.get("/demo/issues/1")
        check("issue page shows the assigned milestone",
              status == 200 and "v1.0" in body)
        status, _, body = dev.get("/demo/milestones")
        check("progress counts the assigned issue (0 of 1)",
              "0 / 1" in body)

        status, _, _ = dev.post("/demo/issues/2/milestone", dev.form(
            milestone_id=ms_id))
        assert status == 303, f"assign #2: {status}"
        status, _, body = dev.get("/demo/milestones")
        check("progress counts both issues (0 of 2)", "0 / 2" in body)

        # Closing issue #1 (新規 -> 進行中 -> 完了) moves the progress.
        status, _, _ = dev.post("/demo/issues/1/move", dev.form(to_status_id="2"))
        assert status == 200, f"move to 2: {status}"
        status, _, _ = dev.post("/demo/issues/1/move", dev.form(to_status_id="4"))
        assert status == 200, f"move to 4: {status}"
        status, _, body = dev.get("/demo/milestones")
        check("progress shows 1 of 2 after closing one issue",
              "1 / 2" in body and "50%" in body)

        # --- edit / close / reopen ---------------------------------------
        status, _, _ = dev.post(f"/demo/milestones/{ms_id}", dev.form(
            name="v1.0 改", due_date="2026-12-25", description="説明を更新"))
        check("milestone can be edited", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/milestones")
        check("edits are reflected in the list",
              "v1.0 改" in body and "2026-12-25" in body and "説明を更新" in body)

        status, _, _ = dev.post(f"/demo/milestones/{ms_id}/closed", dev.form(
            closed="1"))
        check("milestone can be closed", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/milestones")
        check("closed state is shown", "閉じている" in body)
        status, _, _ = dev.post(f"/demo/milestones/{ms_id}/closed", dev.form(
            closed="0"))
        check("milestone can be reopened", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/milestones")
        check("reopened state is shown", "開いている" in body)

        # --- unassign ------------------------------------------------------
        status, _, _ = dev.post("/demo/issues/2/milestone", dev.form(
            milestone_id=""))
        check("unassigning an issue works", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/milestones")
        check("progress drops back to 1 of 1 after unassigning",
              "1 / 1" in body)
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
