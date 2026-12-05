#!/usr/bin/env python3
"""Okuninushi end-to-end checks for the admin user
management page (/admin/users).

Covers: access control (anonymous -> login redirect, non-admin ->
403, missing CSRF -> 403), the user list, creation with the
registration validation rules (format / uniqueness / password
length / mail format), profile editing (display name, mail,
locale), password reset (old password dies, sessions of the
account are dropped), activation toggling (a disabled account
cannot sign in with a fresh login, an existing session, or an API
token; re-enabling restores access), admin grant/revoke, and the
self-disable / self-demote guards.

Note on the last-admin guard: through the UI it can only be
reached together with the self guards (the acting admin is always
an active admin distinct from the target, so at least one active
admin remains), which is why this suite exercises the guards via
the self paths and cross-admin disable/demote flows; the
last-admin check itself is defence-in-depth in the handler.

Standard library only. Usage:

    cargo build --release
    python3 tests/users_admin_check.py [--keep]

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


def user_id_in(list_html: str, login: str) -> int:
    """The id of `login`'s row in the admin user list (0 if absent)."""
    m = re.search(r"<td>" + re.escape(login) + r"(?:\s|<).*?</tr>", list_html, re.S)
    if not m:
        return 0
    e = re.search(r"/admin/users/(\d+)/edit", m.group(0))
    return int(e.group(1)) if e else 0


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-users-admin-")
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

        def try_login(login: str, password: str):
            c = Client(port)
            c.get("/login")
            fields = {"login": login, "password": password}
            status, _, body = c.post("/login", c.form(**fields))
            return c, status, body

        def login(login: str, password: str) -> Client:
            c, status, _ = try_login(login, password)
            assert status == 303, f"login {login}: {status}"
            return c

        def register(login: str) -> int:
            c = Client(port)
            c.get("/register")
            fields = {"login": login, "display_name": login,
                      "password": USER_PW}
            status, _, _ = c.post("/register", c.form(**fields))
            return status

        assert register("dev") == 303
        admin = login("admin", ADMIN_PW)
        dev = login("dev", USER_PW)
        check("setup: admin and dev can log in", True)

        # --- access control -------------------------------------------
        status, hdrs, _ = Client(port).get("/admin/users")
        check("anonymous is redirected to /login",
              status == 303 and hdrs.get("location") == "/login",
              f"status={status}")
        status, _, _ = dev.get("/admin/users")
        check("non-admin gets 403 on the user list", status == 403, f"status={status}")
        status, _, _ = dev.post("/admin/users", dev.form(
            login="mallory", password="mallory-pass-1"))
        check("non-admin cannot create users", status == 403, f"status={status}")
        status, _, _ = admin.post("/admin/users", {"login": "nocsrf",
                                                    "password": "nocsrf-pass-1"})
        check("POST without CSRF token is refused", status == 403, f"status={status}")

        # --- the list --------------------------------------------------
        status, _, body = admin.get("/admin/users")
        check("admin sees the user list",
              status == 200 and "ユーザー一覧" in body and "admin" in body and "dev" in body,
              f"status={status}")
        check("sidebar links to /admin/users for admins",
              'href="/admin/users"' in body)
        status, _, dev_home = dev.get("/")
        check("sidebar has no admin link for non-admins",
              status == 200 and 'href="/admin/users"' not in dev_home)
        admin_id = user_id_in(body, "admin")
        dev_id = user_id_in(body, "dev")
        check("list rows carry edit links with ids", admin_id > 0 and dev_id > 0,
              f"admin={admin_id} dev={dev_id}")

        # --- creation ----------------------------------------------------
        status, _, _ = admin.post("/admin/users", admin.form(
            login="alice", display_name="Alice A", email="alice@example.com",
            password="alice-pass-1"))
        check("admin creates a user", status == 303, f"status={status}")
        status, _, body = admin.get("/admin/users")
        alice_id = user_id_in(body, "alice")
        check("the new user is listed with her mail address",
              alice_id > 0 and "alice@example.com" in body and "Alice A" in body)
        alice = login("alice", "alice-pass-1")
        check("the created user can log in with the initial password", True)

        status, _, body = admin.post("/admin/users", admin.form(
            login="alice", password="alice-pass-2"))
        check("duplicate login is refused with the taken message",
              status == 200 and "そのログインIDは既に使われています" in body,
              f"status={status}")
        status, _, body = admin.post("/admin/users", admin.form(
            login="Bad Name", password="bad-pass-123"))
        check("invalid login format is refused",
              status == 200 and "ログインIDの形式が正しくありません" in body,
              f"status={status}")
        status, _, body = admin.post("/admin/users", admin.form(
            login="admin", password="bad-pass-123"))
        check("a reserved login ID is refused as a format error",
              status == 200 and "ログインIDの形式が正しくありません" in body,
              f"status={status}")
        status, _, body = admin.post("/admin/users", admin.form(
            login="shorty", password="short"))
        check("short password is refused",
              status == 200 and "パスワードは8文字以上" in body, f"status={status}")
        status, _, body = admin.post("/admin/users", admin.form(
            login="badmail", email="not-an-address", password="badmail-pass-1"))
        check("malformed mail address is refused",
              status == 200 and "メールアドレスの形式が正しくありません" in body,
              f"status={status}")
        status, _, body = admin.get("/admin/users")
        check("refused creations left no accounts behind",
              user_id_in(body, "shorty") == 0 and user_id_in(body, "badmail") == 0
              and user_id_in(body, "mallory") == 0 and user_id_in(body, "nocsrf") == 0)

        # --- creation with the admin flag --------------------------------
        status, _, _ = admin.post("/admin/users", admin.form(
            login="boss", display_name="Boss", password="boss-pass-123",
            is_admin="1"))
        check("admin creates a second admin", status == 303, f"status={status}")
        boss = login("boss", "boss-pass-123")
        status, _, _ = boss.get("/admin/users")
        check("the created admin reaches the user list", status == 200,
              f"status={status}")

        # --- profile editing ----------------------------------------------
        status, _, _ = admin.post(f"/admin/users/{alice_id}", admin.form(
            display_name="Alice B", email="alice-b@example.com", locale="en"))
        check("profile edit redirects to the list", status == 303, f"status={status}")
        status, _, body = admin.get("/admin/users")
        check("list shows the edited display name and mail",
              "Alice B" in body and "alice-b@example.com" in body)
        alice2 = login("alice", "alice-pass-1")
        status, _, home = alice2.get("/")
        check("the edited locale takes effect (English UI)",
              status == 200 and "Log out" in home, f"status={status}")
        status, _, body = admin.post(f"/admin/users/{alice_id}", admin.form(
            display_name=" ", email="", locale="ja"))
        check("empty display name is refused",
              status == 200 and "表示名を入力してください" in body, f"status={status}")
        status, _, _ = admin.get("/admin/users/99999/edit")
        check("editing a missing user is 404", status == 404, f"status={status}")
        status, _, _ = dev.post(f"/admin/users/{alice_id}", dev.form(
            display_name="Hacked", email="", locale="ja"))
        check("non-admin cannot edit profiles", status == 403, f"status={status}")

        # --- password reset -------------------------------------------------
        status, _, _ = admin.post(f"/admin/users/{alice_id}/password", admin.form(
            password="alice-pass-2"))
        check("password reset redirects", status == 303, f"status={status}")
        _, status, _ = try_login("alice", "alice-pass-1")
        check("the old password no longer works", status == 200, f"status={status}")
        # alice2 held a session from before the reset: it must be dead.
        status, hdrs, _ = alice2.get("/")
        check("the reset dropped the account's existing sessions",
              status == 303 and hdrs.get("location") == "/login", f"status={status}")
        alice = login("alice", "alice-pass-2")
        check("the new password works", True)
        status, _, body = admin.post(f"/admin/users/{alice_id}/password", admin.form(
            password="short"))
        check("short replacement password is refused",
              status == 200 and "パスワードは8文字以上" in body, f"status={status}")

        # --- deactivation -----------------------------------------------------
        # Give alice an API token and a project membership first.
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="users admin checks"))
        assert status == 303, f"project: {status}"
        status, _, _ = admin.post("/demo/members", admin.form(
            login="alice", role="developer"))
        assert status == 303, f"member: {status}"
        status, _, body = alice.post("/settings/tokens", alice.form(name="alice-token"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        check("alice issues an API token", status == 200 and m is not None)
        alice_token = m.group(0) if m else ""
        status, _, _ = Client(port).request(
            "GET", "/api/v1/projects/demo/issues",
            headers={"Authorization": f"Bearer {alice_token}"})
        check("the token works while the account is active", status == 200,
              f"status={status}")

        status, _, _ = admin.post(f"/admin/users/{alice_id}/active", admin.form(
            active="0"))
        check("deactivation redirects", status == 303, f"status={status}")
        status, _, body = admin.get("/admin/users")
        alice_row = re.search(r"<td>alice(?:\s|<).*?</tr>", body, re.S)
        check("the list marks the account as disabled",
              alice_row is not None and "<td>無効</td>" in alice_row.group(0))
        _, status, body = try_login("alice", "alice-pass-2")
        check("a disabled account cannot log in (disabled message)",
              status == 200 and "無効化されています" in body, f"status={status}")
        status, hdrs, _ = alice.get("/")
        check("an existing session of a disabled account is dead",
              status == 303 and hdrs.get("location") == "/login", f"status={status}")
        status, _, _ = Client(port).request(
            "GET", "/api/v1/projects/demo/issues",
            headers={"Authorization": f"Bearer {alice_token}"})
        check("an API token of a disabled account is refused", status == 401,
              f"status={status}")

        status, _, _ = admin.post(f"/admin/users/{alice_id}/active", admin.form(
            active="1"))
        check("reactivation redirects", status == 303, f"status={status}")
        alice = login("alice", "alice-pass-2")
        check("a reactivated account can log in again", True)
        status, _, _ = Client(port).request(
            "GET", "/api/v1/projects/demo/issues",
            headers={"Authorization": f"Bearer {alice_token}"})
        check("the token works again after reactivation", status == 200,
              f"status={status}")

        # --- self guards -------------------------------------------------------
        status, _, body = admin.post(f"/admin/users/{admin_id}/active", admin.form(
            active="0"))
        check("an admin cannot deactivate themselves",
              status == 200 and "自分のアカウントは無効化できません" in body,
              f"status={status}")
        status, _, body = admin.post(f"/admin/users/{admin_id}/admin", admin.form(
            is_admin="0"))
        check("an admin cannot demote themselves",
              status == 200 and "自分の管理者権限は外せません" in body,
              f"status={status}")
        status, _, _ = admin.get("/admin/users")
        check("the admin is still an active admin after the guard refusals",
              status == 200, f"status={status}")

        # --- cross-admin flows ---------------------------------------------------
        status, _, body = admin.get("/admin/users")
        boss_id = user_id_in(body, "boss")
        check("boss is listed", boss_id > 0)
        status, _, _ = boss.post(f"/admin/users/{admin_id}/active", boss.form(
            active="0"))
        check("one admin can deactivate another while one remains",
              status == 303, f"status={status}")
        _, status, _ = try_login("admin", ADMIN_PW)
        check("the deactivated admin cannot log in", status == 200,
              f"status={status}")
        status, _, _ = boss.post(f"/admin/users/{admin_id}/active", boss.form(
            active="1"))
        check("the other admin can be reactivated", status == 303, f"status={status}")
        admin = login("admin", ADMIN_PW)
        status, _, _ = admin.post(f"/admin/users/{boss_id}/admin", admin.form(
            is_admin="0"))
        check("demoting the other admin works while one remains",
              status == 303, f"status={status}")
        status, _, _ = boss.get("/admin/users")
        check("the demoted admin loses admin access", status == 403,
              f"status={status}")
        status, _, _ = admin.post(f"/admin/users/{boss_id}/admin", admin.form(
            is_admin="1"))
        check("admin rights can be granted back", status == 303, f"status={status}")
        status, _, _ = boss.get("/admin/users")
        check("the re-granted admin reaches the list again", status == 200,
              f"status={status}")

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
