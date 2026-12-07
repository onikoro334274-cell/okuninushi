#!/usr/bin/env python3
"""Okuninushi issue-comment (journal) deletion REST API checks.

Boots the release binary against a throwaway data directory and
verifies the comment deletion endpoint:

  - DELETE /api/v1/issues/:id/comments/:comment_id tombstones a
    note and answers 200 with the journal's JSON after the
    deletion (id, issue_id, user, user_id, comment, details,
    created_at, created_at_iso, deleted)
  - tombstoning never removes the row: the comment becomes null
    and a deletion record line (deleter, original author, time)
    is appended to the details; the response carries
    deleted: true and the journal stays in the issue detail's
    journals list as a tombstone
  - deleting an already-tombstoned note is 400, and so is
    PATCHing (editing) a tombstone
  - the note's author, a project admin and the site administrator
    may delete; another project member who is none of those gets
    403 and the comment stays
  - a non-member gets 404 (existence hiding), as do a nonexistent
    comment id and a comment id that belongs to a different issue

The details-carrying journal is produced with a quick action: a
comment whose body contains a "/due YYYY-MM-DD" line records a due
date change (details) alongside the remaining text. /due only
produces details while the issue has no due date yet, so the issue
used for that case is created fresh and never gets a due date from
any other step.

Users are AI users minted by the CLI (their tokens carry full
access); project roles are granted with add-project-member while
the server is stopped, the same setup style as
time_entry_api_check.py. The project-admin actor is a plain user
with the admin *project* role, not a site administrator; the site
administrator acts over HTTP Basic auth with the create-admin
password.

Standard library only. Usage:

    cargo build --release
    python3 tests/comment_delete_api_check.py [--keep]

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
    tmp = tempfile.mkdtemp(prefix="okuninushi-comment-delete-api-")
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
            key="demo", name="Demo", description="comment delete api checks"))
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
        site_admin = basic("admin", ADMIN_PW)

        st, issue = api_json(port, "POST", "/api/v1/projects/demo/issues",
                             author, {"subject": "ノート削除の対象チケット"})
        assert st == 201, f"create issue: {st} {issue}"
        issue_id = issue["id"]
        st, issue2 = api_json(port, "POST", "/api/v1/projects/demo/issues",
                              author, {"subject": "別チケット（付け替え確認用）"})
        assert st == 201, f"create second issue: {st} {issue2}"
        issue2_id = issue2["id"]
        check("setup: issues created by the author via API", True)

        def comments_url(issue_id_: int) -> str:
            return f"/api/v1/issues/{issue_id_}/comments"

        def comment_url(issue_id_: int, comment_id: int) -> str:
            return f"/api/v1/issues/{issue_id_}/comments/{comment_id}"

        def make_comment(issue_id_: int, headers, body_text: str) -> dict:
            st, posted = api_json(port, "POST", comments_url(issue_id_),
                                  headers, {"body": body_text})
            assert st == 201, f"create comment: {st} {posted}"
            return posted

        def find_journal(issue_id_: int, journal_id: int) -> dict | None:
            st, detail = api_json(port, "GET", f"/api/v1/issues/{issue_id_}",
                                  author)
            assert st == 200, f"get issue: {st}"
            for j in detail.get("journals", []):
                if j.get("id") == journal_id:
                    return j
            return None

        # ---------------- author deletes their own note -------------
        own = make_comment(issue_id, author, "削除対象のメモ")
        cid = own["id"]
        st, deleted = api_json(port, "DELETE", comment_url(issue_id, cid),
                               author)
        check("author DELETEs their own plain comment "
              "(200, deleted: true, comment null, record line in details)",
              st == 200 and deleted.get("deleted") is True
              and deleted.get("id") == cid
              and deleted.get("issue_id") == issue_id
              and deleted.get("comment") is None
              and "author" in (deleted.get("details") or ""),
              f"status={st} body={str(deleted)[:240]}")
        check("the delete response carries the full journal shape "
              "(user/user_id/details/created_at/created_at_iso)",
              deleted.get("user") == "author"
              and isinstance(deleted.get("user_id"), int)
              and "details" in deleted
              and isinstance(deleted.get("created_at"), int)
              and isinstance(deleted.get("created_at_iso"), str),
              f"body={str(deleted)[:200]}")
        tomb = find_journal(issue_id, cid)
        check("the tombstoned journal row stays in the issue journals "
              "with comment null and the record line in its details",
              tomb is not None
              and tomb.get("comment") is None
              and "author" in (tomb.get("details") or ""),
              f"journal={str(tomb)[:200]}")

        # ---------------- double delete / tombstone edit: 400 -------
        st, _ = api_json(port, "DELETE", comment_url(issue_id, cid),
                         author)
        check("DELETEing an already-tombstoned note gets 400",
              st == 400, f"status={st}")
        st, _ = api_json(port, "PATCH", comment_url(issue_id, cid),
                         author, {"body": "墓標を書き換える"})
        check("PATCHing (editing) a tombstoned note gets 400",
              st == 400, f"status={st}")
        tomb = find_journal(issue_id, cid)
        check("the tombstone is unchanged by the 400 attempts",
              tomb is not None and tomb.get("comment") is None,
              f"journal={str(tomb)[:160]}")

        # ---------------- project admin deletes another's note ------
        guard = make_comment(issue_id, author, "管理者が消すメモ")
        gid = guard["id"]
        st, deleted = api_json(port, "DELETE", comment_url(issue_id, gid),
                               padmin)
        check("project admin DELETEs another member's comment "
              "(200, deleted: true, comment null, record names deleter "
              "and author)",
              st == 200 and deleted.get("deleted") is True
              and deleted.get("id") == gid
              and deleted.get("comment") is None
              and "padmin" in (deleted.get("details") or "")
              and "author" in (deleted.get("details") or ""),
              f"status={st} body={str(deleted)[:240]}")
        tomb = find_journal(issue_id, gid)
        check("the admin-deleted comment stays as a tombstone row",
              tomb is not None and tomb.get("comment") is None,
              f"journal={str(tomb)[:160]}")

        # ---------------- another member: 403 -----------------------
        guard = make_comment(issue_id, author, "権限なしでは消せないメモ")
        gid = guard["id"]
        st, _ = api_json(port, "DELETE", comment_url(issue_id, gid), other)
        check("another member DELETEing someone else's comment gets 403",
              st == 403, f"status={st}")
        kept = find_journal(issue_id, gid)
        check("the 403 attempt changed nothing (comment intact)",
              kept is not None
              and kept.get("comment") == "権限なしでは消せないメモ",
              f"journal={str(kept)[:160]}")

        # ---------------- non-member: 404 ---------------------------
        hidden = make_comment(issue_id, author, "部外者には見えないメモ")
        hid = hidden["id"]
        st, _ = api_json(port, "DELETE", comment_url(issue_id, hid),
                         outsider)
        check("a non-member DELETE gets 404 (existence hiding)",
              st == 404, f"status={st}")
        kept = find_journal(issue_id, hid)
        check("the non-member attempt changed nothing (comment intact)",
              kept is not None
              and kept.get("comment") == "部外者には見えないメモ",
              f"journal={str(kept)[:160]}")

        # ---------------- wrong issue / nonexistent id: 404 ---------
        foreign = make_comment(issue2_id, author, "別チケットのメモ")
        fid = foreign["id"]
        st, _ = api_json(port, "DELETE", comment_url(issue_id, fid),
                         author)
        check("a comment id from another issue gets 404 on this issue's URL",
              st == 404, f"status={st}")
        kept = find_journal(issue2_id, fid)
        check("the other issue's comment is untouched by the cross-issue attempt",
              kept is not None and kept.get("comment") == "別チケットのメモ",
              f"journal={str(kept)[:160]}")
        st, _ = api_json(port, "DELETE", comment_url(issue_id, 999999),
                         author)
        check("DELETE on a nonexistent comment id gets 404",
              st == 404, f"status={st}")

        # ---------------- site administrator (Basic auth) -----------
        adm = make_comment(issue_id, author, "サイト管理者が消すメモ")
        aid = adm["id"]
        st, deleted = api_json(port, "DELETE", comment_url(issue_id, aid),
                               site_admin)
        check("site admin (Basic auth) DELETEs a member's comment "
              "(200, deleted: true, comment null)",
              st == 200 and deleted.get("deleted") is True
              and deleted.get("id") == aid
              and deleted.get("comment") is None,
              f"status={st} body={str(deleted)[:200]}")
        tomb = find_journal(issue_id, aid)
        check("the site-admin-deleted comment stays as a tombstone row",
              tomb is not None and tomb.get("comment") is None,
              f"journal={str(tomb)[:160]}")

        # ---------------- journal carrying change details -----------
        # A fresh issue: /due only records details while no due date
        # is set yet, so nothing before this point may set one here.
        st, issue3 = api_json(port, "POST", "/api/v1/projects/demo/issues",
                              author, {"subject": "期日変更つきジャーナルのチケット"})
        assert st == 201, f"create third issue: {st} {issue3}"
        issue3_id = issue3["id"]
        posted = make_comment(issue3_id, author, "進捗メモ\n/due 2026-12-20")
        jid = posted["id"]
        before = find_journal(issue3_id, jid)
        details_before = before.get("details") if before else None
        check("setup: a /due comment produced a journal carrying details",
              before is not None
              and before.get("comment") == "進捗メモ"
              and bool(details_before),
              f"journal={str(before)[:200]}")
        st, deleted = api_json(port, "DELETE", comment_url(issue3_id, jid),
                               author)
        check("author DELETEs a details-carrying journal "
              "(200, deleted: true, comment null, original details kept "
              "with the record line appended)",
              st == 200 and deleted.get("deleted") is True
              and deleted.get("id") == jid
              and deleted.get("comment") is None
              and (deleted.get("details") or "").startswith(details_before + "\n")
              and "author" in (deleted.get("details") or ""),
              f"status={st} body={str(deleted)[:240]}")
        after = find_journal(issue3_id, jid)
        check("the details-carrying journal row survives with comment null "
              "and details = original lines plus the record line",
              after is not None
              and after.get("comment") is None
              and after.get("details") == deleted.get("details"),
              f"journal={str(after)[:200]}")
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
