#!/usr/bin/env python3
"""Okuninushi issue-note (journal) deletion Web UI checks.

Boots the release binary against a throwaway data directory and
verifies the note deletion form on the issue detail page:

  - the delete form (POST /{key}/issues/{number}/comments/
    {journal_id}/delete, button "ノートを削除") is rendered only on
    journals that carry a comment body, and only for a viewer who
    may delete that note: its author, a project admin, or the site
    administrator
  - POSTing the form tombstones the note and redirects (303) back
    to the issue detail page; the journal row stays as history
    with the note text gone and a deletion record line in its
    details, and POSTing the delete URL again is refused with 400
  - a project member who is neither author nor admin sees no form
    on someone else's note, and a direct POST is refused with 403
    (the note stays)
  - a non-member cannot see the issue detail page at all (404)
    and a POST to the delete URL is likewise 404
  - a GET on the delete URL does not delete anything (the route
    is POST-only; the GET is answered 404 or 405)
  - a journal that also carries change details keeps its row when
    its note is deleted: only the comment text goes away, the
    details lines stay

The details-carrying journal is produced through the web comment
form itself: add_comment_submit runs the same quick-action
machinery as the REST API, so a comment body of "進捗メモ" plus a
"/due 2026-12-20" line records a due-date change (details)
alongside the remaining text in a single journal. /due only
produces details while the issue has no due date yet, so the
issue used for that case is created fresh and never gets a due
date from any other step.

Everything is set up over the web, in the style of e2e_check.py:
the site administrator is minted with the create-admin CLI (server
stopped), the four actors register through /register with
passwords, and project membership is granted through the member
form (POST /demo/members) from the admin session. Issues and
comments are created by the author's web session through the real
forms (issue form fields tracker_id/subject/description; comment
form field "comment" on POST /{key}/issues/{number}/comments).

Journal ids are not guessed: each test issue carries exactly one
note with a body (the issue-creation journal has details only, so
it renders no delete form), and the id is read back from the
delete form's action URL on the author's detail page.

Standard library only. Usage:

    cargo build --release
    python3 tests/comment_delete_web_check.py [--keep]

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


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-comment-delete-web-")
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")

    server = None
    try:
        # --- seed the site administrator (server stopped) -----------
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        check("setup: site admin created via CLI", True)

        server, port = start_server(env, tmp)

        def register(login: str) -> None:
            c = Client(port)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                login=login, display_name=login, password=USER_PW))
            assert status == 303, f"register {login}: {status}"

        def login(login_name: str, password: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(
                login=login_name, password=password))
            assert status == 303, f"login {login_name}: {status}"
            return c

        for name in ("author", "other", "padmin", "outsider"):
            register(name)
        admin = login("admin", ADMIN_PW)
        author = login("author", USER_PW)
        other = login("other", USER_PW)
        padmin = login("padmin", USER_PW)
        outsider = login("outsider", USER_PW)
        check("setup: author/other/padmin/outsider registered and logged in",
              True)

        # --- project + members, all through the web forms -----------
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="comment delete web checks"))
        check("setup: project demo created via web form", status == 303,
              f"status={status}")
        for login_name, role in (("author", "developer"),
                                 ("other", "developer"),
                                 ("padmin", "admin")):
            status, _, _ = admin.post("/demo/members", admin.form(
                login=login_name, role=role))
            assert status == 303, f"add member {login_name}: {status}"
        check("setup: author/other are developers, padmin is project admin "
              "(outsider stays a non-member)", True)

        # --- helpers -------------------------------------------------
        def make_issue(subject: str) -> int:
            status, hdrs, _ = author.post("/demo/issues", author.form(
                tracker_id="1", subject=subject,
                description="ノート削除Web確認用のチケット"))
            assert status == 303, f"create issue {subject}: {status}"
            m = re.search(r"/demo/issues/(\d+)", hdrs.get("location", ""))
            assert m, f"no issue number in redirect: {hdrs.get('location')}"
            return int(m.group(1))

        def post_comment(number: int, text: str) -> None:
            status, _, _ = author.post(
                f"/demo/issues/{number}/comments",
                author.form(comment=text))
            assert status == 303, f"post comment on #{number}: {status}"

        def detail(client: Client, number: int):
            return client.get(f"/demo/issues/{number}")

        def delete_url(number: int, journal_id: int) -> str:
            return f"/demo/issues/{number}/comments/{journal_id}/delete"

        def delete_form_ids(body: str, number: int) -> list[int]:
            pat = re.compile(
                rf'action="/demo/issues/{number}/comments/(\d+)/delete"')
            return [int(x) for x in pat.findall(body)]

        def sole_journal_id(client: Client, number: int) -> int:
            """The one deletable journal on the issue, via its form."""
            status, _, body = detail(client, number)
            assert status == 200, f"detail #{number}: {status}"
            ids = delete_form_ids(body, number)
            return ids[0] if len(ids) == 1 else -1

        # ---------------- 1. author deletes their own note ----------
        n1 = make_issue("作者削除のチケット")
        post_comment(n1, "作者が消すメモ")
        status, _, body = detail(author, n1)
        ids = delete_form_ids(body, n1)
        check("author sees the delete form for their own comment "
              "(action URL carries the journal id)",
              status == 200 and "作者が消すメモ" in body and len(ids) == 1,
              f"status={status} forms={ids}")
        check("the delete form's button reads ノートを削除",
              "ノートを削除" in body)
        jid = ids[0] if ids else -1
        status, hdrs, _ = author.post(delete_url(n1, jid), author.form())
        check("author POSTing the delete form redirects (303) to the "
              "issue detail",
              status == 303
              and hdrs.get("location", "").endswith(f"/demo/issues/{n1}"),
              f"status={status} location={hdrs.get('location')}")
        status, _, body = detail(author, n1)
        check("the author's comment text is gone after the delete and "
              "no delete form remains for the tombstone",
              status == 200 and "作者が消すメモ" not in body
              and delete_url(n1, jid) not in body,
              f"status={status}")
        check("the tombstone shows as history: the deletion record "
              "line is rendered in the journal's details",
              status == 200 and "ノート削除" in body
              and "author" in body,
              f"status={status}")
        status, _, _ = author.post(delete_url(n1, jid), author.form())
        check("POSTing the delete URL again on the tombstone gets 400",
              status == 400, f"status={status}")

        # ---------------- 2. another member: no form, POST 403 ------
        n2 = make_issue("権限なし削除のチケット")
        post_comment(n2, "権限なしでは消せないメモ")
        jid = sole_journal_id(author, n2)
        check("setup: the author sees the form on the guarded comment",
              jid > 0, f"jid={jid}")
        status, _, body = detail(other, n2)
        check("another member sees the comment but no delete form for it",
              status == 200 and "権限なしでは消せないメモ" in body
              and delete_url(n2, jid) not in body,
              f"status={status}")
        status, _, _ = other.post(delete_url(n2, jid), other.form())
        check("another member POSTing the delete URL directly gets 403",
              status == 403, f"status={status}")
        status, _, body = detail(author, n2)
        check("the 403 attempt changed nothing (comment intact)",
              status == 200 and "権限なしでは消せないメモ" in body,
              f"status={status}")

        # ---------------- 3. project admin deletes another's note ---
        n3 = make_issue("プロジェクト管理者削除のチケット")
        post_comment(n3, "プロジェクト管理者が消すメモ")
        status, _, body = detail(padmin, n3)
        ids = delete_form_ids(body, n3)
        check("project admin sees the delete form on the author's comment",
              status == 200 and "プロジェクト管理者が消すメモ" in body
              and len(ids) == 1,
              f"status={status} forms={ids}")
        jid = ids[0] if ids else -1
        status, hdrs, _ = padmin.post(delete_url(n3, jid), padmin.form())
        check("project admin POSTing the delete form redirects (303)",
              status == 303
              and hdrs.get("location", "").endswith(f"/demo/issues/{n3}"),
              f"status={status} location={hdrs.get('location')}")
        status, _, body = detail(author, n3)
        check("the comment deleted by the project admin is gone",
              status == 200 and "プロジェクト管理者が消すメモ" not in body,
              f"status={status}")

        # ---------------- 4. non-member: 404 on GET and POST --------
        n4 = make_issue("部外者には見えないチケット")
        post_comment(n4, "部外者には見えないメモ")
        jid = sole_journal_id(author, n4)
        check("setup: the author sees the form on the hidden comment",
              jid > 0, f"jid={jid}")
        status, _, _ = detail(outsider, n4)
        check("a non-member GETting the issue detail gets 404",
              status == 404, f"status={status}")
        status, _, _ = outsider.post(delete_url(n4, jid), outsider.form())
        check("a non-member POSTing the delete URL gets 404",
              status == 404, f"status={status}")
        status, _, body = detail(author, n4)
        check("the non-member attempts changed nothing (comment intact)",
              status == 200 and "部外者には見えないメモ" in body,
              f"status={status}")

        # ---------------- 5. GET on the delete URL deletes nothing --
        n5 = make_issue("GET削除不可のチケット")
        post_comment(n5, "GETでは消えないメモ")
        jid = sole_journal_id(author, n5)
        check("setup: the author sees the form on the GET-guarded comment",
              jid > 0, f"jid={jid}")
        status, _, _ = author.get(delete_url(n5, jid))
        check("GETting the delete URL is refused (404 or 405, POST-only "
              "route)", status in (404, 405), f"status={status}")
        status, _, body = detail(author, n5)
        check("the comment survives the GET attempt",
              status == 200 and "GETでは消えないメモ" in body,
              f"status={status}")

        # ---------------- 6. details-carrying journal ---------------
        # Fresh issue with no due date: the /due quick action in the
        # web comment form records the due-date change as details on
        # the same journal that carries the remaining comment text.
        n6 = make_issue("期日変更つきジャーナルのチケット")
        post_comment(n6, "進捗メモ\n/due 2026-12-20")
        due_detail = "期日: － → 2026-12-20"
        status, _, body = detail(author, n6)
        ids = delete_form_ids(body, n6)
        check("setup: the /due web comment produced one journal carrying "
              "both the comment text and the due-date details",
              status == 200 and "進捗メモ" in body and due_detail in body
              and len(ids) == 1,
              f"status={status} forms={ids}")
        jid = ids[0] if ids else -1
        status, hdrs, _ = author.post(delete_url(n6, jid), author.form())
        check("author POSTing the delete form on the details journal "
              "redirects (303)",
              status == 303
              and hdrs.get("location", "").endswith(f"/demo/issues/{n6}"),
              f"status={status} location={hdrs.get('location')}")
        status, _, body = detail(author, n6)
        check("the comment text is gone but the journal row's due-date "
              "details line remains, with the deletion record appended",
              status == 200 and "進捗メモ" not in body
              and due_detail in body and "ノート削除" in body,
              f"status={status}")

        # ---------------- 7. site administrator (bonus) -------------
        n7 = make_issue("サイト管理者削除のチケット")
        post_comment(n7, "サイト管理者が消すメモ")
        status, _, body = detail(admin, n7)
        ids = delete_form_ids(body, n7)
        check("site admin sees the delete form on a member's comment",
              status == 200 and "サイト管理者が消すメモ" in body
              and len(ids) == 1,
              f"status={status} forms={ids}")
        jid = ids[0] if ids else -1
        status, _, _ = admin.post(delete_url(n7, jid), admin.form())
        check("site admin POSTing the delete form redirects (303)",
              status == 303, f"status={status}")
        status, _, body = detail(author, n7)
        check("the comment deleted by the site admin is gone",
              status == 200 and "サイト管理者が消すメモ" not in body,
              f"status={status}")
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
