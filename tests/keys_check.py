#!/usr/bin/env python3
"""Okuninushi end-to-end checks for keyboard shortcuts and triage.

Keyboard shortcuts live in an external script (/assets/keys.js,
the nav.js pattern), so this suite verifies what a server-side
test can: the script is served, it carries the typing guard and
the row-highlight logic, signed-in pages load it and render the
localized help overlay, anonymous pages do neither, and the
issue list marks its table for j/k navigation.

The triage view is verified end to end: only issues in the
initial status with no assignee appear, oldest first; assigned
or status-moved issues drop out; the issue list links to it;
non-members get 404.

Standard library only. Usage:

    cargo build --release
    python3 tests/keys_check.py [--keep]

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
    tmp = tempfile.mkdtemp(prefix="okuninushi-keys-")
    port = free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    env["OKUNINUSHI_THEMES_DIR"] = os.path.join(ROOT, "themes")
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"

    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server = subprocess.Popen(
            [BINARY, "serve"], cwd=tmp, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        wait_up(port)

        def register(login: str) -> int:
            c = Client(port)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                login=login, display_name=login, password=USER_PW))
            return status

        def login(login: str, password: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(login=login, password=password))
            assert status == 303, f"login {login}: {status}"
            return c

        assert register("dev") == 303
        assert register("outsider") == 303
        admin = login("admin", ADMIN_PW)
        dev = login("dev", USER_PW)
        outsider = login("outsider", USER_PW)
        check("setup: admin, dev and outsider can log in", True)

        # --- the shortcut script itself -------------------------------
        status, hdrs, js = Client(port).get("/assets/keys.js")
        check("keys.js is served without authentication",
              status == 200 and "javascript" in hdrs.get("content-type", ""),
              f"status={status}")
        check("keys.js listens for keydown and toggles the help overlay",
              "keydown" in js and "kbd-help" in js and "'?'" in js)
        check("keys.js disables shortcuts while typing (input/textarea/select/contentEditable)",
              all(s in js for s in ("INPUT", "TEXTAREA", "SELECT", "isContentEditable")))
        check("keys.js ignores Ctrl/Meta/Alt combinations",
              "ctrlKey" in js and "metaKey" in js and "altKey" in js)
        check("keys.js moves rows with j/k and opens with Enter",
              "data-kbd-list" in js and "kbd-focus" in js
              and "'j'" in js and "'k'" in js and "'Enter'" in js)
        js_code = "\n".join(
            line for line in js.splitlines() if not line.strip().startswith("//"))
        check("keys.js binds no destructive action (no submit / fetch / delete / merge)",
              ".submit(" not in js_code and "fetch(" not in js_code
              and "XMLHttpRequest" not in js_code
              and "delete" not in js_code.lower() and "merge" not in js_code.lower())

        # --- pages load the script + help only when signed in ---------
        status, _, body = Client(port).get("/login")
        check("anonymous pages do not load keys.js or the help overlay",
              status == 200 and "keys.js" not in body and "kbd-help" not in body)
        status, _, body = admin.get("/")
        check("signed-in pages load keys.js",
              status == 200 and "/assets/keys.js" in body)
        check("signed-in pages render the shortcut help overlay (hidden, localized)",
              'id="kbd-help" hidden' in body and "キーボードショートカット" in body
              and 'id="kbd-help-close"' in body)
        check("help lists the navigation and list keys",
              all(s in body for s in ("ダッシュボードへ移動", "チケット一覧・未整理で行を移動",
                                      "詳細から一覧へ戻る")))

        # --- project + issues ------------------------------------------
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="phase 34 checks"))
        assert status == 303, f"project: {status}"
        status, _, _ = admin.post("/demo/members", admin.form(
            login="dev", role="developer"))
        assert status == 303, f"member: {status}"

        def make_issue(subject: str, **extra) -> int:
            fields = dict(tracker_id="1", subject=subject, description="",
                          priority="2")
            fields.update(extra)
            status, hdrs, _ = dev.post("/demo/issues", dev.form(**fields))
            assert status == 303, f"issue {subject}: {status}"
            m = re.search(r"/demo/issues/(\d+)", hdrs.get("location", ""))
            assert m, f"no redirect target for {subject}"
            return int(m.group(1))

        # dev's user id (for the assignee case): the members page lists it.
        _, _, members_body = admin.get("/demo")
        m = re.search(r"dev", members_body)
        assert m
        # Resolve ids through the API-free route: create with assignee
        # given as the second registered user via the update form is
        # brittle; instead read the id from the issue form options.
        _, _, new_form = dev.get("/demo/issues/new")
        m = re.search(r'name="assignee_id"[^>]*>.*?<option value="(\d+)"[^>]*>\s*dev',
                      new_form, re.S)
        if not m:
            m = re.search(r'<option value="(\d+)"[^>]*>[^<]*\(dev\)', new_form)
        assert m, "could not find dev's user id in the new-issue form"
        dev_id = m.group(1)

        n1 = make_issue("未整理の古いチケット")
        n2 = make_issue("未整理の新しいチケット")
        n3 = make_issue("担当者が付いたチケット", assignee_id=dev_id)
        n4 = make_issue("ステータスが進んだチケット")
        status, _, _ = dev.post(f"/demo/issues/{n4}/move",
                                dev.form(to_status_id="2"))
        assert status in (200, 303), f"move: {status}"
        check("setup: four issues created (2 untriaged, 1 assigned, 1 moved)", True)

        # --- triage view ------------------------------------------------
        status, _, body = dev.get("/demo/issues/triage")
        check("triage page opens for a project member", status == 200,
              f"status={status}")
        check("triage explains its fixed condition (initial status + unassigned)",
              "初期ステータス" in body and "担当者" in body)
        check("triage lists both unassigned initial-status issues",
              "未整理の古いチケット" in body and "未整理の新しいチケット" in body)
        check("triage excludes the assigned issue",
              "担当者が付いたチケット" not in body)
        check("triage excludes the status-moved issue",
              "ステータスが進んだチケット" not in body)
        check("triage is oldest first",
              body.index("未整理の古いチケット") < body.index("未整理の新しいチケット"))
        check("triage rows link to the issue detail",
              f'href="/demo/issues/{n1}"' in body and f'href="/demo/issues/{n2}"' in body)
        check("triage table is marked for keyboard navigation",
              "data-kbd-list" in body)
        status, _, _ = outsider.get("/demo/issues/triage")
        check("triage is 404 for a non-member", status == 404, f"status={status}")

        # Assigning from the detail flow clears the issue from triage.
        status, _, _ = dev.post(f"/demo/issues/{n1}/update", dev.form(
            tracker_id="1", subject="未整理の古いチケット", priority="2",
            status_id="1", assignee_id=dev_id, description="",
            start_date="", due_date="", estimated_hours="", done_ratio="0",
            parent_issue_id=""))
        assert status in (200, 303), f"update: {status}"
        status, _, body = dev.get("/demo/issues/triage")
        check("an issue leaves triage once it has an assignee",
              status == 200 and "未整理の古いチケット" not in body
              and "未整理の新しいチケット" in body)

        # --- the list page links to triage and is keyboard-ready -------
        status, _, body = dev.get("/demo/issues")
        check("issue list links to the triage view",
              status == 200 and 'href="/demo/issues/triage"' in body)
        check("issue list table is marked for keyboard navigation",
              "data-kbd-list" in body)

        failed = [r for r in RESULTS if not r[1]]
        print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
        return 1 if failed else 0
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)
        else:
            print(f"kept: {tmp}")


if __name__ == "__main__":
    sys.exit(main())
