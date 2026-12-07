#!/usr/bin/env python3
"""Okuninushi issue-note (journal) editing + double-submit guard checks.

Boots the release binary against a throwaway data directory and
verifies note editing and duplicate protection:

REST API (PATCH /api/v1/issues/:id/comments/:comment_id):

  - the note's author, a project admin and the site administrator
    can replace the body (200, the journal JSON carries the new
    text; details and created_at are untouched)
  - the body key is `body` (alias `comment`), as on POST
  - another project member gets 403 (and the refusal is worded
    for editing), a non-member gets 404 (existence hiding), as do
    a nonexistent comment id and a comment id from another issue
  - an empty / whitespace-only / missing body is 400

Web UI (GET /{key}/issues/{number}/comments/{journal_id}/edit,
POST .../update):

  - the edit link renders under the same condition as the delete
    form (note body present, viewer is the author or an admin)
  - the edit page shows the current body in a textarea; saving
    redirects (303) to the issue detail, which shows the new text
  - a member without the right gets 403 on both the page and a
    direct POST (the note stays); a non-member gets 404
  - an empty body re-renders the form with 400

Double-submit guard (shared by the API and the web form):

  - API: re-posting the identical body on the same issue by the
    same author within 10 seconds is 409 `duplicate comment` and
    records nothing; a different body, a different issue, a
    different author, or waiting 11 seconds all post fine (201)
  - Web: the immediate re-post is answered with a 409 error page
    carrying the duplicate message, and only one note is recorded

Setup follows the existing suites: the site administrator and the
API actors are minted with the CLI (create-admin / create-ai-user,
tokens for the API actors), project roles are granted with
add-project-member while the server is stopped, and the web actors
register through /register with passwords and log in with web
sessions (comment_delete_api_check.py / comment_delete_web_check.py
styles).

Standard library only. Usage:

    cargo build --release
    python3 tests/comment_edit_check.py [--keep]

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
    tmp = tempfile.mkdtemp(prefix="okuninushi-comment-edit-")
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
            key="demo", name="Demo", description="comment edit checks"))
        assert status == 303, f"project demo: {status}"

        def register(login: str) -> None:
            c = Client(port)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                login=login, display_name=login, password=USER_PW))
            assert status == 303, f"register {login}: {status}"

        for name in ("wauthor", "wother", "wpadmin", "woutsider"):
            register(name)
        check("setup: project demo created; web actors registered", True)
        stop_server(server)
        server = None

        # --- project roles (server stopped; CLI edits the DB) ------
        for login, role in (("author", "developer"),
                            ("other", "developer"),
                            ("padmin", "admin"),
                            ("wauthor", "developer"),
                            ("wother", "developer"),
                            ("wpadmin", "admin")):
            run([BINARY, "add-project-member", login, "demo", role], env=env)
        check("setup: author/wauthor/other/wother are developers, "
              "padmin/wpadmin are project admins; outsiders have no role",
              True)

        server, port = start_server(env, tmp)
        author = bearer(tokens["author"])
        other = bearer(tokens["other"])
        padmin = bearer(tokens["padmin"])
        outsider = bearer(tokens["outsider"])
        site_admin = basic("admin", ADMIN_PW)

        st, issue = api_json(port, "POST", "/api/v1/projects/demo/issues",
                             author, {"subject": "ノート編集の対象チケット"})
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

        # ============ API: author edits their own note ==============
        own = make_comment(issue_id, author, "編集前の本文")
        cid = own["id"]
        before = find_journal(issue_id, cid)
        st, edited = api_json(port, "PATCH", comment_url(issue_id, cid),
                              author, {"body": "編集後の本文"})
        check("author PATCHes their own note (200, new body returned, "
              "deleted: false)",
              st == 200 and edited.get("id") == cid
              and edited.get("comment") == "編集後の本文"
              and edited.get("deleted") is False,
              f"status={st} body={str(edited)[:200]}")
        after = find_journal(issue_id, cid)
        check("the stored journal shows the new body with created_at "
              "and details unchanged",
              after is not None
              and after.get("comment") == "編集後の本文"
              and after.get("created_at") == before.get("created_at")
              and after.get("details") == before.get("details"),
              f"journal={str(after)[:200]}")

        # ============ API: `comment` alias key ======================
        st, edited = api_json(port, "PATCH", comment_url(issue_id, cid),
                              author, {"comment": "別名キーで編集"})
        check("PATCH accepts the `comment` alias key like POST does",
              st == 200 and edited.get("comment") == "別名キーで編集",
              f"status={st} body={str(edited)[:200]}")

        # ============ API: empty body is 400 ========================
        for payload, label in (({"body": ""}, "empty string"),
                               ({"body": "   "}, "whitespace only"),
                               ({}, "missing key")):
            st, _ = api_json(port, "PATCH", comment_url(issue_id, cid),
                             author, payload)
            check(f"PATCH with {label} body gets 400",
                  st == 400, f"status={st}")
        kept = find_journal(issue_id, cid)
        check("the 400 attempts changed nothing",
              kept is not None and kept.get("comment") == "別名キーで編集",
              f"journal={str(kept)[:160]}")

        # ============ API: project admin edits another's note =======
        adm_target = make_comment(issue_id, author, "管理者が編集する本文")
        aid = adm_target["id"]
        st, edited = api_json(port, "PATCH", comment_url(issue_id, aid),
                              padmin, {"body": "管理者が書き換えた本文"})
        check("project admin PATCHes another member's note (200)",
              st == 200 and edited.get("comment") == "管理者が書き換えた本文",
              f"status={st} body={str(edited)[:200]}")

        # ============ API: site administrator edits =================
        site_target = make_comment(issue_id, author, "サイト管理者が編集する本文")
        sid = site_target["id"]
        st, edited = api_json(port, "PATCH", comment_url(issue_id, sid),
                              site_admin, {"body": "サイト管理者の書き換え"})
        check("site admin (Basic auth) PATCHes a member's note (200)",
              st == 200 and edited.get("comment") == "サイト管理者の書き換え",
              f"status={st} body={str(edited)[:200]}")

        # ============ API: another member gets 403 ==================
        guard = make_comment(issue_id, author, "権限なしでは編集できない本文")
        gid = guard["id"]
        st, err = api_json(port, "PATCH", comment_url(issue_id, gid),
                           other, {"body": "乗っ取り本文"})
        check("another member PATCHing someone else's note gets 403 "
              "worded for editing",
              st == 403 and "edit" in (err.get("error") or ""),
              f"status={st} body={str(err)[:160]}")
        kept = find_journal(issue_id, gid)
        check("the 403 attempt changed nothing",
              kept is not None
              and kept.get("comment") == "権限なしでは編集できない本文",
              f"journal={str(kept)[:160]}")

        # ============ API: non-member / wrong issue / missing: 404 ==
        st, _ = api_json(port, "PATCH", comment_url(issue_id, gid),
                         outsider, {"body": "部外者の書き換え"})
        check("a non-member PATCH gets 404 (existence hiding)",
              st == 404, f"status={st}")
        foreign = make_comment(issue2_id, author, "別チケットの本文")
        fid = foreign["id"]
        st, _ = api_json(port, "PATCH", comment_url(issue_id, fid),
                         author, {"body": "付け替え本文"})
        check("a comment id from another issue gets 404 on this issue's URL",
              st == 404, f"status={st}")
        kept = find_journal(issue2_id, fid)
        check("the other issue's comment is untouched by the cross-issue "
              "attempt",
              kept is not None and kept.get("comment") == "別チケットの本文",
              f"journal={str(kept)[:160]}")
        st, _ = api_json(port, "PATCH", comment_url(issue_id, 999999),
                         author, {"body": "存在しない本文"})
        check("PATCH on a nonexistent comment id gets 404",
              st == 404, f"status={st}")

        # ============ API: details/created_at survive an edit =======
        # Fresh issue: /due only records details while no due date is
        # set yet.
        st, issue3 = api_json(port, "POST", "/api/v1/projects/demo/issues",
                              author, {"subject": "期日変更つきジャーナルの編集"})
        assert st == 201, f"create third issue: {st} {issue3}"
        issue3_id = issue3["id"]
        posted = make_comment(issue3_id, author, "進捗メモ\n/due 2026-12-20")
        jid = posted["id"]
        before = find_journal(issue3_id, jid)
        assert before and before.get("details"), f"setup journal: {before}"
        st, edited = api_json(port, "PATCH", comment_url(issue3_id, jid),
                              author, {"body": "進捗メモ（更新）"})
        after = find_journal(issue3_id, jid)
        check("editing a details-carrying journal changes only the body "
              "(details and created_at intact)",
              st == 200 and edited.get("comment") == "進捗メモ（更新）"
              and after is not None
              and after.get("details") == before.get("details")
              and after.get("created_at") == before.get("created_at"),
              f"status={st} after={str(after)[:200]}")

        # ============ API: double-submit guard ======================
        st, issue4 = api_json(port, "POST", "/api/v1/projects/demo/issues",
                              author, {"subject": "二重送信ガードのチケット"})
        assert st == 201, f"create fourth issue: {st} {issue4}"
        issue4_id = issue4["id"]
        dup_body = "二重送信ガード確認の本文"
        st, first = api_json(port, "POST", comments_url(issue4_id),
                             author, {"body": dup_body})
        check("guard setup: the first post succeeds (201)",
              st == 201, f"status={st} body={str(first)[:160]}")
        st, err = api_json(port, "POST", comments_url(issue4_id),
                           author, {"body": dup_body})
        check("the identical re-post within 10 seconds gets "
              "409 `duplicate comment`",
              st == 409 and err.get("error") == "duplicate comment",
              f"status={st} body={str(err)[:160]}")
        st, detail = api_json(port, "GET", f"/api/v1/issues/{issue4_id}",
                              author)
        same = [j for j in detail.get("journals", [])
                if j.get("comment") == dup_body]
        check("the 409 recorded no second journal",
              st == 200 and len(same) == 1,
              f"journals with the body: {len(same)}")
        st, _ = api_json(port, "POST", comments_url(issue4_id),
                         author, {"body": "別の本文なら通る"})
        check("a different body posts fine inside the window (201)",
              st == 201, f"status={st}")
        st, _ = api_json(port, "POST", comments_url(issue_id),
                         author, {"body": dup_body})
        check("the same body on a different issue posts fine (201)",
              st == 201, f"status={st}")
        st, _ = api_json(port, "POST", comments_url(issue4_id),
                         other, {"body": dup_body})
        check("the same body by a different author posts fine (201)",
              st == 201, f"status={st}")
        print("waiting 11s for the duplicate-guard window to lapse...")
        time.sleep(11)
        st, _ = api_json(port, "POST", comments_url(issue4_id),
                         author, {"body": dup_body})
        check("the same body posts fine again after 11 seconds (201)",
              st == 201, f"status={st}")

        # ============ Web: edit link / page / submit ================
        wauthor = login_client(port, "wauthor", USER_PW)
        wother = login_client(port, "wother", USER_PW)
        wpadmin = login_client(port, "wpadmin", USER_PW)
        woutsider = login_client(port, "woutsider", USER_PW)
        check("setup: web actors logged in", True)

        def make_web_issue(subject: str) -> int:
            status, hdrs, _ = wauthor.post("/demo/issues", wauthor.form(
                tracker_id="1", subject=subject,
                description="ノート編集Web確認用のチケット"))
            assert status == 303, f"create web issue {subject}: {status}"
            m = re.search(r"/demo/issues/(\d+)", hdrs.get("location", ""))
            assert m, f"no issue number in redirect: {hdrs.get('location')}"
            return int(m.group(1))

        def post_web_comment(client: Client, number: int, text: str):
            return client.post(f"/demo/issues/{number}/comments",
                               client.form(comment=text))

        def detail(client: Client, number: int):
            return client.get(f"/demo/issues/{number}")

        def edit_url(number: int, journal_id: int) -> str:
            return f"/demo/issues/{number}/comments/{journal_id}/edit"

        def update_url(number: int, journal_id: int) -> str:
            return f"/demo/issues/{number}/comments/{journal_id}/update"

        def edit_link_ids(body: str, number: int) -> list[int]:
            pat = re.compile(
                rf'href="/demo/issues/{number}/comments/(\d+)/edit"')
            return [int(x) for x in pat.findall(body)]

        # --- author edits their own note through the web UI --------
        n1 = make_web_issue("作者編集のチケット")
        status, _, _ = post_web_comment(wauthor, n1, "Web編集前の本文")
        assert status == 303, f"web comment on #{n1}: {status}"
        status, _, body = detail(wauthor, n1)
        ids = edit_link_ids(body, n1)
        check("author sees the edit link on their own note",
              status == 200 and "Web編集前の本文" in body and len(ids) == 1,
              f"status={status} links={ids}")
        jid = ids[0] if ids else -1
        status, _, body = wauthor.get(edit_url(n1, jid))
        check("the edit page renders the current body in a textarea",
              status == 200 and "Web編集前の本文" in body
              and "<textarea" in body,
              f"status={status}")
        status, hdrs, _ = wauthor.post(
            update_url(n1, jid), wauthor.form(comment="Web編集後の本文"))
        check("author POSTing the update form redirects (303) to the "
              "issue detail",
              status == 303
              and hdrs.get("location", "").endswith(f"/demo/issues/{n1}"),
              f"status={status} location={hdrs.get('location')}")
        status, _, body = detail(wauthor, n1)
        check("the detail page shows the new body and not the old one",
              status == 200 and "Web編集後の本文" in body
              and "Web編集前の本文" not in body,
              f"status={status}")

        # --- empty body re-renders the form with 400 ---------------
        status, _, _ = wauthor.post(
            update_url(n1, jid), wauthor.form(comment="   "))
        check("POSTing an empty body gets the form back with 400",
              status == 400, f"status={status}")
        status, _, body = detail(wauthor, n1)
        check("the empty-body attempt changed nothing",
              status == 200 and "Web編集後の本文" in body,
              f"status={status}")

        # --- another member: no link, page 403, POST 403 -----------
        status, _, body = detail(wother, n1)
        check("another member sees the note but no edit link for it",
              status == 200 and "Web編集後の本文" in body
              and edit_url(n1, jid) not in body,
              f"status={status}")
        status, _, _ = wother.get(edit_url(n1, jid))
        check("another member GETting the edit page gets 403",
              status == 403, f"status={status}")
        status, _, _ = wother.post(
            update_url(n1, jid), wother.form(comment="乗っ取り本文"))
        check("another member POSTing the update URL directly gets 403",
              status == 403, f"status={status}")
        status, _, body = detail(wauthor, n1)
        check("the 403 attempts changed nothing",
              status == 200 and "Web編集後の本文" in body
              and "乗っ取り本文" not in body,
              f"status={status}")

        # --- project admin sees the link and can save --------------
        status, _, body = detail(wpadmin, n1)
        ids = edit_link_ids(body, n1)
        check("project admin sees the edit link on the author's note",
              status == 200 and ids == [jid],
              f"status={status} links={ids}")
        status, hdrs, _ = wpadmin.post(
            update_url(n1, jid), wpadmin.form(comment="管理者が直した本文"))
        check("project admin POSTing the update form redirects (303)",
              status == 303
              and hdrs.get("location", "").endswith(f"/demo/issues/{n1}"),
              f"status={status}")
        status, _, body = detail(wauthor, n1)
        check("the admin's edit is visible on the detail page",
              status == 200 and "管理者が直した本文" in body,
              f"status={status}")

        # --- non-member: 404 on the page and the POST --------------
        status, _, _ = woutsider.get(edit_url(n1, jid))
        check("a non-member GETting the edit page gets 404",
              status == 404, f"status={status}")
        status, _, _ = woutsider.post(
            update_url(n1, jid), woutsider.form(comment="部外者の本文"))
        check("a non-member POSTing the update URL gets 404",
              status == 404, f"status={status}")

        # ============ Web: double-submit guard ======================
        n2 = make_web_issue("Web二重送信ガードのチケット")
        web_dup = "Web二重送信ガード確認の本文"
        status, _, _ = post_web_comment(wauthor, n2, web_dup)
        check("web guard setup: the first post redirects (303)",
              status == 303, f"status={status}")
        status, _, body = post_web_comment(wauthor, n2, web_dup)
        check("the immediate identical re-post gets a 409 error page "
              "with the duplicate message",
              status == 409 and "二重送信" in body,
              f"status={status}")
        status, _, body = detail(wauthor, n2)
        check("only one copy of the note was recorded",
              status == 200 and body.count(web_dup) == 1,
              f"status={status} count={body.count(web_dup)}")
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
