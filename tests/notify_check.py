#!/usr/bin/env python3
"""Okuninushi end-to-end checks for notifications, mail, and blob
comments + activity feed + diff improvements + AI activity.

Covers, against a throwaway server:
  * the in-site notification center — assignment (web + API),
    mentions (issue/PR comments, code regions excluded), review
    requests, status changes (edit form, kanban, API PATCH), the
    header unread badge, open-marks-read and mark-all-read, and
    the rule that nobody is notified about their own actions;
  * mail as an optional feature — with no SMTP configured nothing
    is sent; with an admin-configured stub SMTP server only users
    who saved an address *and* opted in receive mail; the SMTP
    password is never rendered back;
  * blob line comments — post from the blob page's per-line link,
    anchored to the resolved commit, visible at that commit,
    deletable only by their author, 404 for non-members;
  * the dashboard activity feed (issues / PRs / CI merged
    chronologically from existing data);
  * the PR diff improvements — per-file +n/−m counts in the file
    header and the changed-lines-only view, which keeps anchored
    comments visible;
  * the AI activity section on the issue detail page.

Standard library only. Usage:

    cargo build --release
    python3 tests/notify_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import http.client
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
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
    body = json.dumps(payload) if payload is not None else None
    status, _, text = c.request(
        method, path, body=body, headers=headers,
        content_type="application/json" if body else None,
    )
    try:
        return status, json.loads(text)
    except json.JSONDecodeError:
        return status, {"raw": text}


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


# ---------------------------------------------------------------- SMTP stub

class SmtpStub:
    """The smallest SMTP server curl can deliver to: greeting,
    EHLO/HELO, MAIL FROM, RCPT TO, DATA, QUIT. Captures messages."""

    def __init__(self):
        self.messages: list[bytes] = []
        self.lock = threading.Lock()
        self.sock = socket.socket()
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(5)
        self.port = self.sock.getsockname()[1]
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def _serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self._handle, args=(conn,), daemon=True).start()

    def _handle(self, conn: socket.socket):
        f = conn.makefile("rb")

        def send(line: str):
            conn.sendall((line + "\r\n").encode())

        send("220 stub ESMTP ready")
        data_mode = False
        buf: list[bytes] = []
        while True:
            line = f.readline()
            if not line:
                break
            if data_mode:
                if line.rstrip(b"\r\n") == b".":
                    with self.lock:
                        self.messages.append(b"".join(buf))
                    buf = []
                    data_mode = False
                    send("250 queued")
                else:
                    buf.append(line)
                continue
            cmd = line.decode("utf-8", "replace").strip().upper()
            if cmd.startswith("EHLO") or cmd.startswith("HELO"):
                send("250-stub greets")
                send("250 8BITMIME")
            elif cmd.startswith("MAIL FROM"):
                send("250 sender ok")
            elif cmd.startswith("RCPT TO"):
                send("250 recipient ok")
            elif cmd.startswith("DATA"):
                send("354 end with .")
                data_mode = True
            elif cmd.startswith("RSET"):
                send("250 reset ok")
            elif cmd.startswith("NOOP"):
                send("250 noop ok")
            elif cmd.startswith("QUIT"):
                send("221 bye")
                break
            else:
                send("250 ok")
        conn.close()

    def wait_for(self, needle: bytes, timeout=20.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            with self.lock:
                for m in self.messages:
                    if needle in m:
                        return m
            time.sleep(0.25)
        return None

    def count(self) -> int:
        with self.lock:
            return len(self.messages)

    def stop(self):
        self.sock.close()


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-notify-")
    port = free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    env["OKUNINUSHI_THEMES_DIR"] = os.path.join(ROOT, "themes")
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"

    server = None
    runner = None
    smtp = SmtpStub()
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        ai_out = run([BINARY, "create-ai-user", "aibot", "AI Bot"], env=env).stdout
        m = re.search(r"okuninushi_[0-9a-f]{64}", ai_out)
        assert m, f"could not parse AI token: {ai_out[:200]}"
        ai_token = m.group(0)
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

        for name in ("alice", "bob", "outsider"):
            assert register(name) == 303, f"register {name}"
        admin = login("admin", ADMIN_PW)
        alice = login("alice", USER_PW)
        bob = login("bob", USER_PW)
        outsider = login("outsider", USER_PW)
        check("setup: admin + alice + bob + outsider can log in", True)

        status, _, body = admin.post("/settings/tokens", admin.form(name="notify-e2e"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "admin token not issued"
        admin_token = m.group(0)

        # --- project, members, repo --------------------------------
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="phase 35 checks"))
        assert status == 303, f"project: {status}"
        for login_name in ("alice", "bob", "aibot"):
            status, _, _ = admin.post("/demo/members", admin.form(
                login=login_name, role="developer"))
            assert status == 303, f"member {login_name}: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert status == 303, f"repo: {status}"
        _, repos = api_json(port, "GET", "/api/v1/projects/demo/repos",
                            bearer(admin_token))
        repo_id = repos["repositories"][0]["id"]

        # User ids from the new-issue form's assignee options.
        _, _, new_form = alice.get("/demo/issues/new")
        def uid_of(login_name: str) -> str:
            # Labels are deduplicated — a user whose
            # display name equals the login appears as just the login
            # (the legacy "… (login)" form is accepted too).
            mm = re.search(
                r'<option value="(\d+)"[^>]*>(?:[^<]*\(' + login_name
                + r'\)|' + login_name + r'</option>)',
                new_form)
            assert mm, f"user id for {login_name} not found in issue form"
            return mm.group(1)
        alice_id = uid_of("alice")
        bob_id = uid_of("bob")

        def notif_page(c: Client) -> str:
            status, _, body = c.get("/notifications")
            assert status == 200, f"notifications page: {status}"
            return body

        def unread_badge(c: Client) -> int:
            _, _, body = c.get("/")
            mm = re.search(r'href="/notifications">通知\s*<span class="kb-count">(\d+)</span>', body)
            return int(mm.group(1)) if mm else 0

        # --- 1. assignment on create (web) --------------------------
        status, hdrs, _ = admin.post("/demo/issues", admin.form(
            tracker_id="1", subject="担当テスト", description="説明",
            priority="2", assignee_id=alice_id))
        assert status == 303, f"issue create: {status}"
        n1 = int(re.search(r"/demo/issues/(\d+)", hdrs["location"]).group(1))
        body = notif_page(alice)
        check("assignment on create notifies the assignee",
              "担当割当" in body and "担当テスト" in body)
        check("header shows the unread badge (1)",
              unread_badge(alice) == 1, f"badge={unread_badge(alice)}")
        check("the actor gets no notification for their own action",
              "担当テスト" not in notif_page(admin))

        # Self-assignment: no notification.
        status, _, _ = alice.post("/demo/issues", alice.form(
            tracker_id="1", subject="自分担当", description="",
            priority="2", assignee_id=alice_id))
        assert status == 303
        check("self-assignment does not notify",
              unread_badge(alice) == 1, f"badge={unread_badge(alice)}")

        # --- 2. mentions --------------------------------------------
        status, _, _ = admin.post(f"/demo/issues/{n1}/comments", admin.form(
            comment="@alice 確認お願いします"))
        assert status == 303, f"comment: {status}"
        body = notif_page(alice)
        check("a mention in an issue comment notifies",
              "メンション" in body and "確認お願いします" in body)
        check("badge counts both unread notifications",
              unread_badge(alice) == 2, f"badge={unread_badge(alice)}")

        status, _, _ = admin.post(f"/demo/issues/{n1}/comments", admin.form(
            comment="```\n@alice コード内\n```"))
        assert status == 303
        check("a mention inside a code block does not notify",
              unread_badge(alice) == 2, f"badge={unread_badge(alice)}")

        status, _, _ = alice.post(f"/demo/issues/{n1}/comments", alice.form(
            comment="@alice 自分へのメンション"))
        assert status == 303
        check("mentioning yourself does not notify",
              unread_badge(alice) == 2, f"badge={unread_badge(alice)}")

        # --- 3. open marks read / mark all read ----------------------
        body = notif_page(alice)
        m = re.search(r'action="/notifications/(\d+)/open"', body)
        assert m, "no open form on the notifications page"
        first_id = m.group(1)
        status, hdrs, _ = alice.post(f"/notifications/{first_id}/open", alice.form())
        check("opening a notification redirects to its target",
              status == 303 and f"/demo/issues/{n1}" in hdrs.get("location", ""),
              f"status={status} loc={hdrs.get('location')}")
        check("opening marks exactly that one read",
              unread_badge(alice) == 1, f"badge={unread_badge(alice)}")
        # Someone else's notification id answers 404 for bob.
        body = notif_page(alice)
        m = re.search(r'action="/notifications/(\d+)/open"', body)
        assert m
        status, _, _ = bob.post(f"/notifications/{m.group(1)}/open", bob.form())
        check("opening another user's notification is 404", status == 404,
              f"status={status}")
        status, _, _ = alice.post("/notifications/read_all", alice.form())
        assert status == 303
        check("mark-all-read clears the badge", unread_badge(alice) == 0)
        check("read rows lose the unread highlight",
              "notif-unread" not in notif_page(alice))

        # --- 4. status change (kanban move) --------------------------
        status, _, _ = admin.post(f"/demo/issues/{n1}/move",
                                  admin.form(to_status_id="2"))
        assert status == 200, f"kanban move: {status}"
        body = notif_page(alice)
        check("a status change on my issue notifies (kanban)",
              "状態変更" in body and "新規 → 進行中" in body)

        # --- 5. API assignment + PATCH status ------------------------
        status, issue = api_json(port, "POST", "/api/v1/projects/demo/issues",
                                 bearer(admin_token),
                                 {"subject": "API割当", "assignee_id": int(bob_id)})
        assert status == 201, f"api create: {status} {issue}"
        n2 = issue["number"]
        check("API issue creation notifies the assignee",
              "担当割当" in notif_page(bob) and "API割当" in notif_page(bob))
        status, _ = api_json(port, "PATCH",
                             f"/api/v1/issues/{issue['id']}",
                             bearer(admin_token), {"status_name": "進行中"})
        assert status == 200, f"api patch: {status}"
        check("API status change notifies the assignee",
              "状態変更" in notif_page(bob))

        # API comment mention (by the AI user, also feeds section 11).
        status, _ = api_json(port, "POST", f"/api/v1/issues/{issue['id']}/comments",
                             bearer(ai_token), {"body": "@bob AIからの進捗です"})
        assert status == 201, f"ai comment: {status}"
        check("an API comment mention notifies",
              "メンション" in notif_page(bob))

        # --- 6. mail: default off, opt-in only, stub SMTP ------------
        # No SMTP configured yet: even an opted-in user gets no mail.
        status, _, _ = alice.post("/settings/notifications", alice.form(
            notify_email="alice@example.com", mail_enabled="1"))
        assert status == 303, f"prefs save: {status}"
        status, _, _ = admin.post(f"/demo/issues/{n1}/comments", admin.form(
            comment="@alice SMTP未設定のメンション"))
        assert status == 303
        time.sleep(1.0)
        check("no SMTP configured -> no mail is sent", smtp.count() == 0,
              f"count={smtp.count()}")

        status, _, _ = admin.post("/admin/site/smtp", admin.form(
            smtp_host="127.0.0.1", smtp_port=str(smtp.port),
            smtp_security="none", smtp_from="okuninushi@example.com",
            smtp_username="", smtp_password="smtp-secret-999"))
        assert status == 303, f"smtp save: {status}"
        _, _, site_body = admin.get("/admin/site")
        check("the SMTP password is never rendered back",
              "smtp-secret-999" not in site_body and "設定済み" in site_body)

        status, _, _ = admin.post(f"/demo/issues/{n1}/comments", admin.form(
            comment="@alice メール確認のメンション"))
        assert status == 303
        msg = smtp.wait_for("メール確認のメンション".encode(), timeout=20)
        check("opted-in user receives the notification by mail",
              msg is not None)
        check("the mail goes to the saved address",
              msg is not None and b"alice@example.com" in msg)
        # bob never opted in: a mention for bob sends nothing.
        before = smtp.count()
        status, _, _ = admin.post(f"/demo/issues/{n1}/comments", admin.form(
            comment="@bob メール不要のメンション"))
        assert status == 303
        time.sleep(2.0)
        check("a user who did not opt in gets no mail",
              smtp.count() == before, f"{before} -> {smtp.count()}")

        # --- 7. git history: blob comments + PR ----------------------
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        clone_url = f"http://admin:{admin_token}@127.0.0.1:{port}/demo/app.git"
        git(["clone", clone_url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        git(["branch", "-M", "main"], cwd=clone)
        git(["config", "user.name", "Admin"], cwd=clone)
        git(["config", "user.email", "a@example.com"], cwd=clone)

        def commit_push(message, files, ref="HEAD"):
            for name, content in files.items():
                path = os.path.join(clone, name)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w") as fh:
                    fh.write(content)
            git(["add", "."], cwd=clone)
            git(["commit", "-m", message], cwd=clone)
            proc = git(["push", "origin", ref], cwd=clone, check_rc=False)
            assert proc.returncode == 0, f"push failed: {proc.stderr[:300]}"
            return git(["rev-parse", "HEAD"], cwd=clone).stdout.strip()

        file_v1 = "line one\nline two\nline three\nline four\nline five\n"
        sha1 = commit_push("add file", {"code.txt": file_v1})

        status, _, body = alice.get(f"/demo/app/blob?ref=main&path=code.txt")
        check("blob page shows the line-comment section",
              status == 200 and "行コメント" in body)
        check("blob page offers a per-line comment link",
              "cline=2" in body)
        status, _, _ = alice.post("/demo/app/blob/comments", alice.form(
            sha=sha1, path="code.txt", line="2", body="この行の意図を確認したい"))
        assert status == 303, f"blob comment: {status}"
        status, _, body = bob.get(f"/demo/app/blob?ref={sha1}&path=code.txt")
        check("the blob comment shows at its commit for other members",
              status == 200 and "この行の意図を確認したい" in body)
        m = re.search(r'action="/demo/app/blob/comments/(\d+)/delete"', body)
        check("another member sees no delete button for it", m is None)
        status, _, body = alice.get(f"/demo/app/blob?ref={sha1}&path=code.txt")
        m = re.search(r'action="/demo/app/blob/comments/(\d+)/delete"', body)
        assert m, "author delete form missing"
        comment_id = m.group(1)
        status, _, _ = bob.post(f"/demo/app/blob/comments/{comment_id}/delete",
                                bob.form())
        check("another member cannot delete it (404)", status == 404,
              f"status={status}")
        status, _, _ = alice.post(f"/demo/app/blob/comments/{comment_id}/delete",
                                  alice.form())
        assert status == 303, f"delete own: {status}"
        status, _, body = alice.get(f"/demo/app/blob?ref={sha1}&path=code.txt")
        check("the author can delete their blob comment",
              "この行の意図を確認したい" not in body)
        status, _, _ = outsider.get(f"/demo/app/blob?ref=main&path=code.txt")
        check("non-members cannot see the blob page (404)", status == 404,
              f"status={status}")

        # Anchoring: the comment stays on the old commit's version.
        status, _, _ = alice.post("/demo/app/blob/comments", alice.form(
            sha=sha1, path="code.txt", line="1", body="旧版へのコメント"))
        assert status == 303
        file_v2 = "line one changed\nline two\nline three\nline four\nline five\nline six\n"
        sha2 = commit_push("edit file", {"code.txt": file_v2})
        status, _, body = alice.get(f"/demo/app/blob?ref=main&path=code.txt")
        check("the comment does not leak onto the new commit's page",
              "旧版へのコメント" not in body)
        status, _, body = alice.get(f"/demo/app/blob?ref={sha1}&path=code.txt")
        check("the comment is still on the old commit's page",
              "旧版へのコメント" in body)

        # --- 8. PR: review request, mention, diff improvements -------
        git(["checkout", "-b", "feature"], cwd=clone)
        pr_sha = commit_push("feature work", {
            "code.txt": "line one changed\nline two\nline three\nline four\nline five\nline six\nfeature line\n",
            ".okuninushi-ci.yml": "version: 1\non:\n  - push\njobs:\n  build:\n    script:\n      - echo ok\n",
        }, ref="feature")
        git(["checkout", "main"], cwd=clone)
        status, hdrs, _ = alice.post("/demo/app/pulls", alice.form(
            source_branch="feature", target_branch="main",
            title="機能追加PR", body="お願いします"))
        assert status == 303, f"pr create: {status}"
        pr_num = int(re.search(r"/pulls/(\d+)", hdrs["location"]).group(1))

        status, _, _ = alice.post(f"/demo/app/pulls/{pr_num}/reviewers",
                                  alice.form(user_id=bob_id))
        assert status == 303, f"reviewer add: {status}"
        check("a review request notifies the reviewer",
              "レビュー依頼" in notif_page(bob) and "機能追加PR" in notif_page(bob))

        status, _, _ = admin.post(f"/demo/app/pulls/{pr_num}/comments",
                                  admin.form(body="@bob レビュー観点の共有です"))
        assert status == 303, f"pr comment: {status}"
        check("a mention in a PR comment notifies",
              "レビュー観点の共有です" in notif_page(bob))

        status, _, body = alice.get(f"/demo/app/pulls/{pr_num}")
        check("the PR diff header shows per-file +n/-m counts",
              'class="diff-add">+' in body and 'class="diff-del">−' in body)
        # A line comment on a context line (line 2 is unchanged).
        status, _, _ = admin.post(f"/demo/app/pulls/{pr_num}/line_comments",
                                  admin.form(path="code.txt", line="2",
                                             body="文脈行へのコメント"))
        assert status == 303, f"line comment: {status}"
        status, _, body = alice.get(f"/demo/app/pulls/{pr_num}?diff=changes")
        check("changed-lines-only view is offered and active",
              status == 200 and "diff=full" in body and "全行表示" in body)
        check("changed lines still show in that view",
              "feature line" in body)
        check("the context-line comment survives the changed-only view",
              "文脈行へのコメント" in body)

        # --- 9. CI result notification -------------------------------
        status, _, body = admin.post("/admin/runners", admin.form(
            name="notify-runner", description="driven by notify_check.py"))
        m = re.search(r"okuninushi-ci_[0-9a-f]{64}", body)
        assert m, "runner token not shown"
        runner_token = m.group(0)
        runner_env = dict(os.environ)
        runner_env["OKUNINUSHI_CI_API_BASE"] = f"http://127.0.0.1:{port}"
        runner_env["OKUNINUSHI_CI_TOKEN"] = runner_token
        runner_env["OKUNINUSHI_CI_WORK_DIR"] = os.path.join(tmp, "runner-work")
        runner = subprocess.Popen(
            [sys.executable, os.path.join(ROOT, "hayatama", "runner.py")],
            env=runner_env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True)
        # A fresh push by admin to the PR branch runs CI; its tip is
        # the PR's source tip, so the PR author (alice) is notified.
        git(["checkout", "feature"], cwd=clone)
        commit_push("more feature work", {
            "code.txt": "line one changed\nline two\nline three\nline four\nline five\nline six\nfeature line\nmore\n",
        }, ref="feature")
        git(["checkout", "main"], cwd=clone)

        def ci_notified() -> bool:
            return "CI結果" in notif_page(alice) and "機能追加PR" in notif_page(alice)
        deadline = time.time() + 90
        ok = False
        while time.time() < deadline:
            if ci_notified():
                ok = True
                break
            time.sleep(2)
        check("a finished CI pipeline notifies the PR author", ok)
        if runner is not None:
            runner.terminate()
            runner = None

        # --- 10. activity feed ----------------------------------------
        _, _, body = alice.get("/")
        check("the dashboard has an activity feed section",
              "最近の活動" in body)
        check("the feed shows issue and PR events",
              "担当テスト" in body and "機能追加PR" in body)

        # --- 11. AI activity on the issue detail ----------------------
        # (The AI user's comment above went to the API-created issue.)
        _, _, body = alice.get(f"/demo/issues/{n2}")
        check("the issue detail has an AI activity section",
              "AIの活動" in body and "AIからの進捗です" in body)
        _, _, body = alice.get(f"/demo/issues/{n1}")
        check("issues without AI activity have no such section",
              "AIの活動" not in body)

        # --- 12. anonymous access --------------------------------------
        status, hdrs, _ = Client(port).get("/notifications")
        check("the notification center requires login",
              status == 303 and "/login" in hdrs.get("location", ""),
              f"status={status}")

        failed = [r for r in RESULTS if not r[1]]
        print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
        return 1 if failed else 0
    finally:
        if runner is not None:
            runner.terminate()
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        smtp.stop()
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)
        else:
            print(f"kept: {tmp}")


if __name__ == "__main__":
    sys.exit(main())
