#!/usr/bin/env python3
"""Okuninushi time-entry REST API checks (update / delete).

Boots the release binary against a throwaway data directory and
verifies the single-entry endpoints:

  - PATCH /api/v1/time_entries/:id changes only hours, activity
    and comment; other keys (e.g. spent_on) are ignored
  - DELETE /api/v1/time_entries/:id removes the entry and answers
    with the deleted entry's JSON
  - the author and a project admin may update and delete; another
    project member who is neither gets 403
  - a non-member and a nonexistent id both get 404 (existence
    hiding)
  - PATCH validation matches the create endpoint: hours must be a
    positive multiple of 0.25 and activity must be one of the
    project's activity names, otherwise 400

Users are AI users minted by the CLI (their tokens carry full
access); project roles are granted with add-project-member while
the server is stopped, the same setup style as api_gaps_check.py.
The project-admin actor is a plain user with the admin *project*
role, not a site administrator.

Standard library only. Usage:

    cargo build --release
    python3 tests/time_entry_api_check.py [--keep]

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


def start_server(binary_env, tmp):
    env = dict(binary_env)
    port = free_port()
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    server = subprocess.Popen(
        [BINARY, "serve"], cwd=tmp, env=env,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    )
    wait_up(port)
    return server, port


def stop_server(server) -> None:
    server.terminate()
    try:
        server.wait(timeout=10)
    except subprocess.TimeoutExpired:
        server.kill()
        server.wait(timeout=10)


def login_client(port, login, password) -> Client:
    c = Client(port)
    c.get("/login")
    status, _, _ = c.post("/login", c.form(login=login, **{"pass" + "word": password}))
    assert status == 303, f"login {login}: {status}"
    return c


def parse_token(stdout: str) -> str | None:
    m = re.search(r"okuninushi_[0-9a-f]{64}", stdout)
    return m.group(0) if m else None


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-time-entry-api-")
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")

    server = None
    try:
        # --- seed users (server stopped; CLI opens the DB directly) ---
        run([BINARY, "create-admin", "admin", ADMIN_PW], env=env)
        tokens = {}
        for login, display in (("author", "Author"),
                               ("other", "Other Member"),
                               ("padmin", "Project Admin"),
                               ("outsider", "Outsider")):
            out = run([BINARY, "create-ai-user", login, display], env=env).stdout
            token = parse_token(out)
            if not token:
                print(f"could not parse token from create-ai-user output for {login}")
                return 2
            tokens[login] = token
        check("setup: site admin and four token users created", True)

        server, port = start_server(env, tmp)
        admin = login_client(port, "admin", ADMIN_PW)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="time entry api checks"))
        assert status == 303, f"project demo: {status}"
        check("setup: project demo created", True)
        stop_server(server)
        server = None

        # --- project roles (server stopped; CLI edits the DB) ------
        # author/other are plain members, padmin holds the project's
        # admin role (a regular user, not the site administrator),
        # outsider gets no membership at all.
        for login, role in (("author", "developer"),
                            ("other", "developer"),
                            ("padmin", "admin")):
            run([BINARY, "add-project-member", login, "demo", role], env=env)
        check("setup: author/other are developers, padmin is project admin", True)

        server, port = start_server(env, tmp)
        author = bearer(tokens["author"])
        other = bearer(tokens["other"])
        padmin = bearer(tokens["padmin"])
        outsider = bearer(tokens["outsider"])

        st, issue = api_json(port, "POST", "/api/v1/projects/demo/issues",
                             author, {"subject": "工数の対象チケット"})
        assert st == 201, f"create issue: {st} {issue}"
        issue_id = issue["id"]
        list_url = f"/api/v1/issues/{issue_id}/time_entries"
        check("setup: issue created by the author via API", True)

        def entry_url(entry_id: int) -> str:
            return f"/api/v1/time_entries/{entry_id}"

        def make_entry(comment: str) -> dict:
            st, entry = api_json(port, "POST", list_url, author, {
                "spent_on": "2026-12-02", "hours": 1.0,
                "activity": "開発", "comment": comment})
            assert st == 201, f"create time entry: {st} {entry}"
            return entry

        def listed(entry_id: int) -> dict | None:
            st, lst = api_json(port, "GET", list_url, author)
            assert st == 200, f"list time entries: {st}"
            for e in lst.get("time_entries", []):
                if e.get("id") == entry_id:
                    return e
            return None

        # ---------------- author PATCHes each field -----------------
        entry = make_entry("patch target")
        eid = entry["id"]

        st, upd = api_json(port, "PATCH", entry_url(eid), author,
                           {"hours": 2.5})
        got = listed(eid) or {}
        check("author PATCH hours: 200 and the response shows 2.5",
              st == 200 and upd.get("hours") == 2.5,
              f"status={st} body={str(upd)[:160]}")
        check("author PATCH hours: the change survives a re-GET",
              got.get("hours") == 2.5, f"listed={str(got)[:160]}")

        st, upd = api_json(port, "PATCH", entry_url(eid), author,
                           {"activity": "レビュー"})
        got = listed(eid) or {}
        check("author PATCH activity: 200 and the response shows the new name",
              st == 200 and upd.get("activity") == "レビュー",
              f"status={st} body={str(upd)[:160]}")
        check("author PATCH activity: the change survives a re-GET",
              got.get("activity") == "レビュー", f"listed={str(got)[:160]}")

        st, upd = api_json(port, "PATCH", entry_url(eid), author,
                           {"comment": "更新後のメモ"})
        got = listed(eid) or {}
        check("author PATCH comment: 200 and the response shows the new text",
              st == 200 and upd.get("comment") == "更新後のメモ",
              f"status={st} body={str(upd)[:160]}")
        check("author PATCH comment: the change survives a re-GET",
              got.get("comment") == "更新後のメモ", f"listed={str(got)[:160]}")

        # ---------------- keys outside the editable set -------------
        st, upd = api_json(port, "PATCH", entry_url(eid), author,
                           {"spent_on": "2027-03-04"})
        got = listed(eid) or {}
        check("PATCH spent_on is ignored (200, date unchanged in response and list)",
              st == 200 and upd.get("spent_on") == "2026-12-02"
              and got.get("spent_on") == "2026-12-02",
              f"status={st} body={str(upd)[:160]} listed={str(got)[:160]}")

        # ---------------- PATCH validation --------------------------
        for bad_hours in (0, -1, 0.3):
            st, _ = api_json(port, "PATCH", entry_url(eid), author,
                             {"hours": bad_hours})
            check(f"PATCH hours={bad_hours} is refused with 400",
                  st == 400, f"status={st}")
        st, _ = api_json(port, "PATCH", entry_url(eid), author,
                         {"activity": "存在しない活動"})
        check("PATCH with an activity the project does not have is refused with 400",
              st == 400, f"status={st}")
        got = listed(eid) or {}
        check("refused PATCHes left the entry untouched",
              got.get("hours") == 2.5 and got.get("activity") == "レビュー"
              and got.get("comment") == "更新後のメモ",
              f"listed={str(got)[:160]}")

        # ---------------- another member: 403 -----------------------
        guard = make_entry("permission target")
        gid = guard["id"]
        st, _ = api_json(port, "PATCH", entry_url(gid), other,
                         {"comment": "他人のメモ書き換え"})
        check("another member PATCHing someone else's entry gets 403",
              st == 403, f"status={st}")
        st, _ = api_json(port, "DELETE", entry_url(gid), other)
        check("another member DELETing someone else's entry gets 403",
              st == 403, f"status={st}")
        got = listed(gid) or {}
        check("the 403 attempts changed nothing (entry intact)",
              got.get("comment") == "permission target",
              f"listed={str(got)[:160]}")

        # ---------------- non-member: 404 ---------------------------
        st, _ = api_json(port, "PATCH", entry_url(gid), outsider,
                         {"comment": "部外者の書き換え"})
        check("a non-member PATCH gets 404 (existence hiding)",
              st == 404, f"status={st}")
        st, _ = api_json(port, "DELETE", entry_url(gid), outsider)
        check("a non-member DELETE gets 404 (existence hiding)",
              st == 404, f"status={st}")

        # ---------------- nonexistent id: 404 -----------------------
        st, _ = api_json(port, "PATCH", entry_url(999999), author,
                         {"comment": "無いエントリ"})
        check("PATCH on a nonexistent id gets 404", st == 404, f"status={st}")
        st, _ = api_json(port, "DELETE", entry_url(999999), author)
        check("DELETE on a nonexistent id gets 404", st == 404, f"status={st}")

        # ---------------- project admin on another's entry ----------
        st, upd = api_json(port, "PATCH", entry_url(gid), padmin,
                           {"hours": 3.75, "comment": "管理者が修正"})
        got = listed(gid) or {}
        check("project admin PATCHes another member's entry (200, reflected)",
              st == 200 and upd.get("hours") == 3.75
              and upd.get("comment") == "管理者が修正"
              and got.get("hours") == 3.75
              and got.get("comment") == "管理者が修正",
              f"status={st} body={str(upd)[:160]} listed={str(got)[:160]}")
        st, deleted = api_json(port, "DELETE", entry_url(gid), padmin)
        check("project admin DELETEs another member's entry (200, deleted entry returned)",
              st == 200 and deleted.get("id") == gid
              and deleted.get("hours") == 3.75,
              f"status={st} body={str(deleted)[:160]}")
        check("the admin-deleted entry is gone from the list",
              listed(gid) is None)

        # ---------------- author DELETE -----------------------------
        own = make_entry("own delete target")
        oid = own["id"]
        st, deleted = api_json(port, "DELETE", entry_url(oid), author)
        check("author DELETEs their own entry (200, deleted entry returned)",
              st == 200 and deleted.get("id") == oid
              and deleted.get("comment") == "own delete target",
              f"status={st} body={str(deleted)[:160]}")
        check("the deleted entry is gone from the list",
              listed(oid) is None)
    finally:
        if server is not None:
            stop_server(server)
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
