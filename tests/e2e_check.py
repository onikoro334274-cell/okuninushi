#!/usr/bin/env python3
"""Okuninushi functional end-to-end checks.

Starts the release binary against a throwaway data directory and walks
the whole user journey over the real HTTP and git surfaces:

  login -> project -> git push -> issue -> comment -> time entry ->
  kanban move -> gantt -> pull request -> merge -> wiki -> search ->
  plugin delivery -> AI worker cycle (demo executor)

Standard library only. Usage:

    cargo build --release
    python3 tests/e2e_check.py [--keep]

Exit code 0 = all checks passed. The temporary directory is removed
unless --keep is given. The project's real data/ directory is never
touched.
"""

from __future__ import annotations

import base64
import datetime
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
WORKER = os.path.join(ROOT, "yatagarasu", "worker.py")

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
    tmp = tempfile.mkdtemp(prefix="okuninushi-e2e-")
    port = free_port()
    base_env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    base_env["OKUNINUSHI_DATA_DIR"] = data_dir
    plugins_dir = os.path.join(tmp, "plugins")
    shutil.copytree(os.path.join(ROOT, "plugins", "event-logger"),
                    os.path.join(plugins_dir, "event-logger"))
    base_env["OKUNINUSHI_PLUGINS_DIR"] = plugins_dir

    server = None
    try:
        # --- seed users via CLI -----------------------------------------
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=base_env)
        out = run([BINARY, "create-ai-user", "aibot", "AI Bot"], env=base_env).stdout
        m = re.search(r"okuninushi_[0-9a-f]{64}", out)
        if not m:
            print("could not parse AI token from create-ai-user output")
            return 2
        ai_token = m.group(0)

        env = dict(base_env)
        env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
        server = subprocess.Popen(
            [BINARY, "serve"], cwd=tmp, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        wait_up(port)

        def register(login: str) -> None:
            c = Client(port)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                login=login, display_name=login, password=USER_PW))
            assert status == 303, f"register {login}: {status}"

        def login(login: str, password: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(login=login, password=password))
            assert status == 303, f"login {login}: {status}"
            return c

        admin = login("admin", ADMIN_PW)
        register("dev")
        dev = login("dev", USER_PW)
        check("setup: admin and dev can log in", True)

        # --- project / members / repo ------------------------------------
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="e2e checks"))
        check("project creation", status == 303, f"status={status}")
        for login_name, role in (("dev", "developer"), ("aibot", "developer")):
            status, _, _ = admin.post("/demo/members", admin.form(
                login=login_name, role=role))
            assert status == 303, f"add member {login_name}: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        check("repository creation", status == 303, f"status={status}")

        status, _, body = admin.post("/settings/tokens", admin.form(name="e2e"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        check("admin API token issued", status == 200 and m is not None)
        admin_token = m.group(0) if m else ""

        # --- git push (real git client) -----------------------------------
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        clone_url = f"http://admin:{admin_token}@127.0.0.1:{port}/demo/app.git"
        git(["clone", clone_url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        git(["config", "user.email", "a@example.com"], cwd=clone)
        git(["config", "user.name", "Admin"], cwd=clone)
        with open(os.path.join(clone, "README.md"), "w") as fh:
            fh.write("# app\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "initial commit"], cwd=clone)
        git(["branch", "-M", "main"], cwd=clone)
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("git push to main (real git client)", proc.returncode == 0,
              proc.stderr.strip()[:200])
        status, _, body = admin.get("/demo/app/branches")
        check("branch list shows main", status == 200 and "main" in body)
        status, _, body = admin.get("/demo/app")
        check("repo home shows the README box with the rendered heading",
              status == 200 and 'class="readme"' in body
              and "<h3>app</h3>" in body, f"status={status}")
        check("repo home shows the clone popover with the HTTPS clone URL",
              status == 200 and "clone-panel" in body
              and f"http://127.0.0.1:{port}/demo/app.git" in body,
              f"status={status}")
        check("repo home shows the global menu",
              status == 200 and 'id="global-menu"' in body,
              f"status={status}")
        check("repo home shows the repo-nav",
              status == 200 and 'class="repo-nav"' in body,
              f"status={status}")

        # --- tags: list page, switcher, ?ref= tree/blob ----------------
        git(["tag", "v1.0"], cwd=clone)
        proc = git(["push", "origin", "v1.0"], cwd=clone, check_rc=False)
        check("git push of a tag", proc.returncode == 0,
              proc.stderr.strip()[:200])
        with open(os.path.join(clone, "CHANGES.md"), "w") as fh:
            fh.write("changes after v1.0\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "post-tag change"], cwd=clone)
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("git push after tagging", proc.returncode == 0,
              proc.stderr.strip()[:200])
        status, _, body = admin.get("/demo/app/tags")
        check("tag list page shows v1.0",
              status == 200 and "v1.0" in body, f"status={status}")
        status, _, body = admin.get("/demo/app")
        check("repo header links the tag list when tags exist",
              status == 200 and 'href="/demo/app/tags"' in body)
        check("ref switcher offers the tag in its own group",
              '<optgroup label="タグ">' in body
              and '<option value="v1.0">v1.0</option>' in body)
        status, _, body = admin.get("/demo/app/tree?ref=v1.0")
        check("tree at the tag ref shows the tagged tree",
              status == 200 and "README.md" in body
              and "CHANGES.md" not in body, f"status={status}")
        status, _, body = admin.get("/demo/app/tree?ref=main")
        check("tree at the branch ref shows the newer file",
              status == 200 and "CHANGES.md" in body)
        status, _, body = admin.get("/demo/app?ref=v1.0")
        check("repo home honours ?ref= (tag tree, not the branch)",
              status == 200 and "README.md" in body
              and "CHANGES.md" not in body, f"status={status}")
        status, _, body = admin.get("/demo/app/blob?ref=v1.0&path=README.md")
        check("blob at the tag ref renders the file",
              status == 200 and "# app" in body, f"status={status}")
        # A repository without tags still shows the repo-nav tag
        # link, but the ref switcher has no tag group.
        status, _, _ = admin.post("/demo/repos", admin.form(name="plain"))
        assert status == 303, f"create plain repo: {status}"
        plain_url = f"http://admin:{admin_token}@127.0.0.1:{port}/demo/plain.git"
        git(["clone", plain_url, "plain-clone"], cwd=work)
        plain = os.path.join(work, "plain-clone")
        git(["config", "user.email", "a@example.com"], cwd=plain)
        git(["config", "user.name", "Admin"], cwd=plain)
        with open(os.path.join(plain, "PLAIN.md"), "w") as fh:
            fh.write("plain repo\n")
        git(["add", "."], cwd=plain)
        git(["commit", "-m", "plain initial"], cwd=plain)
        git(["branch", "-M", "main"], cwd=plain)
        proc = git(["push", "origin", "main"], cwd=plain, check_rc=False)
        assert proc.returncode == 0, proc.stderr.strip()[:200]
        status, _, body = admin.get("/demo/plain")
        check("tagless repo shows the repo-nav tag link but no tag group",
              status == 200 and 'href="/demo/plain/tags"' in body
              and "<optgroup" not in body, f"status={status}")

        # --- Japanese / space-containing file names -----------
        # Plain `git ls-tree` C-style quotes non-ASCII names
        # ("SuperCard\350\250\255..."); the web UI must show the raw
        # names and the rendered links must keep working.
        os.makedirs(os.path.join(clone, "設定フォルダ"))
        with open(os.path.join(clone, "設定フォルダ", "SuperCard設定メモ.txt"),
                  "w") as fh:
            fh.write("supercard 設定メモ\n")
        with open(os.path.join(clone, "スペース 入り ファイル.txt"), "w") as fh:
            fh.write("space file\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "add Japanese-named files"], cwd=clone)
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("git push of Japanese-named files", proc.returncode == 0,
              proc.stderr.strip()[:200])
        status, _, body = admin.get("/demo/app/tree?ref=main")
        check("tree lists raw Japanese directory and space file names",
              status == 200 and "設定フォルダ" in body
              and "スペース 入り ファイル.txt" in body)
        check("tree shows no C-style octal escapes",
              "\\350" not in body and "\\343" not in body)
        m = re.search(r'href="([^"]+)"[^>]*>設定フォルダ</a>', body)
        check("tree renders a link into the Japanese directory",
              m is not None)
        if m:
            status, _, body = admin.get(m.group(1))
            check("Japanese directory tree lists its file raw",
                  status == 200 and "SuperCard設定メモ.txt" in body
                  and "\\350" not in body)
        jp_path = "設定フォルダ/SuperCard設定メモ.txt"
        status, _, body = admin.get(
            "/demo/app/blob?ref=main&path="
            + urllib.parse.quote(jp_path, safe="/"))
        check("blob of the Japanese-named file shows raw path and content",
              status == 200 and "SuperCard設定メモ.txt" in body
              and "supercard 設定メモ" in body and "\\350" not in body)
        status, _, body = admin.get(
            "/demo/app/search?ref=main&q=" + urllib.parse.quote("supercard"))
        check("code search shows the raw Japanese path",
              status == 200 and jp_path in body and "\\350" not in body)

        # --- issue: create / view / comment --------------------------------
        status, _, _ = dev.post("/demo/issues", dev.form(
            tracker_id="1", subject="請求書の様式を直す",
            description="月末締めに間に合わせる"))
        check("issue creation via web form", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/issues/1")
        check("issue detail shows subject and description",
              status == 200 and "請求書の様式を直す" in body
              and "月末締めに間に合わせる" in body)

        # --- form errors keep the submitted input ----------------
        status, _, body = dev.post("/demo/issues", dev.form(
            tracker_id="1", subject="",
            description="保持される本文テキスト", due_date="abc",
            estimated_hours="-2"))
        check("issue create with errors re-renders the form (400)",
              status == 400, f"status={status}")
        check("error summary lists the errors with field anchors",
              "error-summary" in body and "題名を入力してください" in body
              and 'href="#field-subject"' in body
              and 'href="#field-due_date"' in body)
        check("submitted description survives the failed create",
              "保持される本文テキスト" in body)
        status, _, body = dev.post("/demo/issues", dev.form(
            tracker_id="1", subject="保持される題名", due_date="abc"))
        check("submitted subject survives the failed create",
              status == 400 and 'value="保持される題名"' in body,
              f"status={status}")
        status, _, _ = dev.post("/demo/issues/1/comments", dev.form(
            comment="様式のサンプルを添付しました"))
        check("comment submission", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/issues/1")
        check("comment is visible on the issue page",
              "様式のサンプルを添付しました" in body)

        # --- time-entry create errors re-render the detail page -----------
        status, _, body = dev.post("/demo/issues/1/time_entries", dev.form(
            spent_on="2026-12-01", hours="-2", activity="開発",
            comment="保持される作業メモ"))
        check("failed time entry re-renders the issue detail page (400)",
              status == 400 and "請求書の様式を直す" in body
              and "様式のサンプルを添付しました" in body,
              f"status={status}")
        check("time entry errors are summarized with field anchors",
              "error-summary" in body
              and 'href="#field-hours"' in body)
        check("submitted time entry values survive the failure",
              'value="-2"' in body and 'value="保持される作業メモ"' in body)
        status, _, body = dev.post("/demo/issues/1/time_entries", dev.form(
            spent_on="not-a-date", hours="abc", activity="開発",
            comment=""))
        check("multiple time entry errors are all listed",
              status == 400 and 'href="#field-spent_on"' in body
              and 'href="#field-hours"' in body, f"status={status}")

        # --- per-screen UI patterns ---------------------------
        status, _, body = Client(port).get("/login")
        check("login page uses the auth card",
              status == 200 and "auth-card" in body)
        status, _, body = admin.get("/demo/app/tree?ref=main")
        check("repo tree uses SVG icons, not emoji",
              status == 200 and "tree-icon" in body and "📄" not in body)
        status, _, body = admin.get("/demo/app/blob?ref=main&path=README.md")
        check("blob page renders the file box with line numbers and meta",
              status == 200 and "file-box" in body and "file-meta" in body
              and "1 行" in body and "# app" in body)
        status, _, body = admin.get("/demo/app/pulls")
        check("pull request list uses the tab bar",
              status == 200 and 'class="tabs"' in body)
        status, _, body = dev.get("/demo/board")
        check("kanban cards show the priority badge",
              status == 200 and "badge pri-" in body)
        status, _, body = dev.get("/demo/search?q=%E8%AB%8B%E6%B1%82%E6%9B%B8")
        check("search results label the kind with a badge",
              status == 200 and 'class="badge"' in body
              and "result-snippet" in body and "🎫" not in body)
        # Redmine-style jump: an issue number in the search box
        # goes straight to that issue.
        status, headers, _ = dev.get("/demo/search?q=%231")
        check("searching #1 jumps straight to issue 1",
              status == 303 and headers.get("location") == "/demo/issues/1",
              f"status={status} location={headers.get('location')}")
        status, headers, _ = dev.get("/demo/search?q=1")
        check("searching a bare number also jumps to the issue",
              status == 303 and headers.get("location") == "/demo/issues/1",
              f"status={status} location={headers.get('location')}")
        status, _, body = dev.get("/demo/search?q=987654")
        check("a number with no matching issue falls back to search",
              status == 200 and 'name="q"' in body,
              f"status={status}")
        status, _, body = dev.get("/demo/gantt")
        check("gantt filter bar uses the shared filters style",
              status == 200 and 'class="filters"' in body)

        # The API addresses issues by global id; resolve it from the list.
        status, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                                    basic("dev", USER_PW))
        issues = listing.get("issues", [])
        issue1 = next((i for i in issues if i.get("number") == 1), None)
        check("issue is listed via the API", issue1 is not None)
        issue1_id = issue1["id"] if issue1 else -1

        # --- time entry via API ---------------------------------------------
        today = datetime.date.today().isoformat()
        status, entry = api_json(
            port, "POST", f"/api/v1/issues/{issue1_id}/time_entries",
            basic("dev", USER_PW),
            {"spent_on": today, "hours": 1.5, "activity": "開発",
             "comment": "様式の調査"})
        check("time entry creation via API", status == 201, f"status={status}")
        status, issue = api_json(port, "GET", f"/api/v1/issues/{issue1_id}",
                                 basic("dev", USER_PW))
        check("issue spent_hours reflects the entry",
              status == 200 and abs(issue.get("spent_hours", 0) - 1.5) < 1e-9,
              f"spent={issue.get('spent_hours')}")

        # --- kanban ----------------------------------------------------------
        status, _, body = dev.get("/demo/board")
        check("kanban board renders with the issue card",
              status == 200 and "請求書の様式を直す" in body)
        status, _, _ = dev.post("/demo/issues/1/move", dev.form(to_status_id="2"))
        check("kanban move accepted", status == 200, f"status={status}")
        status, issue = api_json(port, "GET", f"/api/v1/issues/{issue1_id}",
                                 basic("dev", USER_PW))
        check("issue status is now 進行中",
              issue.get("status") == "進行中", f"status={issue.get('status')}")

        # --- gantt -------------------------------------------------------------
        status, _, body = dev.get("/demo/gantt")
        check("gantt chart renders", status == 200 and "請求書の様式を直す" in body)

        # --- pull request: create via web, merge via API -----------------------
        git(["checkout", "-b", "feat"], cwd=clone)
        with open(os.path.join(clone, "feature.txt"), "w") as fh:
            fh.write("feature\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "feature work Refs #1"], cwd=clone)
        proc = git(["push", "origin", "feat"], cwd=clone, check_rc=False)
        check("git push of a feature branch", proc.returncode == 0,
              proc.stderr.strip()[:200])

        # --- branch switcher in the repo header ---------------------------
        status, _, body = admin.get("/demo/app/tree?ref=main")
        check("repo header renders a working branch switch form",
              status == 200 and "branch-switch" in body
              and "data-branch-switch" in body
              and '<option value="main" selected>' in body
              and '<option value="feat"' in body)
        check("tree on main does not list the feature file",
              status == 200 and "feature.txt" not in body)
        status, _, body = admin.get("/demo/app/tree?ref=feat")
        check("switching to feat changes the tree contents",
              status == 200 and "feature.txt" in body
              and '<option value="feat" selected>' in body)
        status, _, body = admin.get("/demo/app/blob?ref=feat&path=feature.txt")
        check("blob page switch form keeps the file path",
              status == 200 and "feature" in body
              and 'name="path" value="feature.txt"' in body
              and '<option value="feat" selected>' in body)
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="feat", target_branch="main",
            title="feature PR", body="Refs #1"))
        check("pull request creation via web form", status == 303,
              f"status={status}")
        status, _, body = dev.get("/demo/app/pulls/1")
        check("pull request page shows the diff",
              status == 200 and "feature.txt" in body)

        status, repos = api_json(port, "GET", "/api/v1/projects/demo/repos",
                                 bearer(admin_token))
        repo_id = next(r["id"] for r in repos["repositories"] if r["name"] == "app")
        status, pulls = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pulls",
                                 bearer(admin_token))
        pr = next((p for p in pulls["pull_requests"]
                   if p.get("source_branch") == "feat"), None)
        check("pull request is listed via the API", pr is not None)
        pr_id = pr["id"] if pr else -1
        status, merged = api_json(port, "POST", f"/api/v1/pulls/{pr_id}/merge",
                                  bearer(admin_token), {"method": "merge"})
        check("pull request merge via API",
              status == 200 and merged.get("status") == "merged",
              f"status={status} body={merged}")

        # The push carried "Refs #1": the issue page must link the
        # commit (the section lists short hashes, not messages).
        feat_sha = git(["rev-parse", "feat"], cwd=clone).stdout.strip()
        linked = False
        for _ in range(25):  # the post-push scan runs in the background
            status, _, body = dev.get("/demo/issues/1")
            if status == 200 and f"/demo/app/commit/{feat_sha}" in body:
                linked = True
                break
            time.sleep(0.2)
        check("issue shows the linked commit from the push", linked)

        # --- wiki + search ------------------------------------------------------
        status, _, _ = dev.post("/demo/wiki", dev.form(
            title="運用メモ", body="請求書の締め日は月末です。", comment=""))
        check("wiki page creation", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/wiki/" + urllib.parse.quote("運用メモ"))
        check("wiki page shows its body",
              status == 200 and "請求書の締め日は月末です" in body)
        status, _, body = dev.post("/demo/wiki", dev.form(
            title="運用メモ", body="重複時の本文", comment=""))
        check("duplicate wiki title re-renders with input kept",
              status == 400 and "error-summary" in body
              and "同じタイトルのページが既にあります" in body
              and "重複時の本文" in body,
              f"status={status}")
        q = urllib.parse.quote("請求書")
        status, _, body = dev.get(f"/demo/search?q={q}")
        check("search finds both the issue and the wiki page",
              status == 200 and "請求書の様式を直す" in body and "運用メモ" in body)

        # --- knowledge base -----------------------------------
        status, hdrs, _ = dev.post("/demo/kb/categories", dev.form(
            name="運用ガイド", description="運用まわりの知識", parent_id=""))
        check("kb category creation", status == 303, f"status={status}")
        m = re.search(r"/demo/kb/categories/(\d+)", hdrs.get("location", ""))
        kb_cat_id = int(m.group(1)) if m else -1
        status, _, _ = dev.post("/demo/kb/categories", dev.form(
            name="締め処理", description="", parent_id=str(kb_cat_id)))
        check("kb subcategory creation (hierarchy)", status == 303,
              f"status={status}")
        status, hdrs, _ = dev.post("/demo/kb/articles", dev.form(
            title="請求書の締め日ガイド",
            body="ナレッジ検証キーワード を含む本文です。",
            category_id=str(kb_cat_id), comment=""))
        check("kb article creation", status == 303, f"status={status}")
        m = re.search(r"/demo/kb/articles/(\d+)", hdrs.get("location", ""))
        kb_art_id = int(m.group(1)) if m else -1
        kb_art_url = f"/demo/kb/articles/{kb_art_id}"
        status, _, body = dev.get(kb_art_url)
        check("kb article shows its body and category",
              status == 200 and "ナレッジ検証キーワード" in body
              and "運用ガイド" in body)
        status, _, body = dev.get("/demo/kb")
        check("kb top lists categories, subcategories and recent articles",
              status == 200 and "運用ガイド" in body and "締め処理" in body
              and "請求書の締め日ガイド" in body)
        status, _, body = dev.get(f"/demo/kb/categories/{kb_cat_id}")
        check("kb category page lists its articles",
              status == 200 and "請求書の締め日ガイド" in body)
        status, _, body = admin.get("/demo")
        check("project home links to the knowledge base",
              status == 200 and 'href="/demo/kb"' in body)
        q = urllib.parse.quote("ナレッジ検証キーワード")
        status, _, body = dev.get(f"/demo/search?q={q}")
        check("search finds the kb article with the kb kind badge",
              status == 200 and "請求書の締め日ガイド" in body
              and 'class="badge"' in body and "ナレッジベース" in body)
        status, _, body = dev.post("/demo/kb/articles", dev.form(
            title="請求書の締め日ガイド", body="重複時の本文",
            category_id="", comment=""))
        check("duplicate kb title re-renders with input kept",
              status == 400 and "同じタイトルの記事がすでにあります" in body
              and "重複時の本文" in body, f"status={status}")
        status, _, _ = dev.post(kb_art_url + "/update", dev.form(
            title="請求書の締め日ガイド", body="差し替え後の本文",
            category_id=str(kb_cat_id), comment="更新"))
        check("kb article update accepted", status == 303, f"status={status}")
        status, _, body = dev.get(kb_art_url)
        check("kb article shows the updated body",
              status == 200 and "差し替え後の本文" in body)
        status, _, body = dev.get(kb_art_url + "/history")
        check("kb article history lists both versions",
              status == 200 and "v1" in body and "v2" in body)
        status, _, _ = dev.post(kb_art_url + "/rollback", dev.form(version="1"))
        check("kb article rollback accepted", status == 303,
              f"status={status}")
        status, _, body = dev.get(kb_art_url)
        check("kb article body is rolled back to v1",
              status == 200 and "ナレッジ検証キーワード" in body)

        register("kbviewer")
        kbviewer = login("kbviewer", USER_PW)
        status, _, _ = admin.post("/demo/members", admin.form(
            login="kbviewer", role="viewer"))
        assert status == 303
        status, _, body = kbviewer.get(kb_art_url)
        check("viewer can read kb articles", status == 200
              and "ナレッジ検証キーワード" in body)
        status, _, _ = kbviewer.post("/demo/kb/articles", kbviewer.form(
            title="書けない記事", body="x", category_id="", comment=""))
        check("viewer cannot create kb articles", status == 403,
              f"status={status}")
        status, _, _ = kbviewer.post("/demo/kb/categories", kbviewer.form(
            name="書けないカテゴリ", description="", parent_id=""))
        check("viewer cannot create kb categories", status == 403,
              f"status={status}")
        register("kboutsider")
        kboutsider = login("kboutsider", USER_PW)
        status, _, _ = kboutsider.get("/demo/kb")
        check("non-member cannot see the kb", status == 404,
              f"status={status}")

        status, hdrs, _ = dev.post("/demo/kb/categories", dev.form(
            name="一時カテゴリ", description="", parent_id=""))
        m = re.search(r"/demo/kb/categories/(\d+)", hdrs.get("location", ""))
        tmp_cat_id = int(m.group(1)) if m else -1
        status, hdrs, _ = dev.post("/demo/kb/articles", dev.form(
            title="一時記事", body="カテゴリ削除の確認用",
            category_id=str(tmp_cat_id), comment=""))
        m = re.search(r"/demo/kb/articles/(\d+)", hdrs.get("location", ""))
        tmp_art_url = f"/demo/kb/articles/{m.group(1)}" if m else "/demo/kb"
        status, _, _ = dev.post(
            f"/demo/kb/categories/{tmp_cat_id}/delete", dev.form())
        check("kb category deletion accepted", status == 303,
              f"status={status}")
        status, _, body = dev.get(tmp_art_url)
        check("articles survive category deletion as uncategorized",
              status == 200 and "カテゴリなし" in body)
        status, _, body = dev.get("/demo/kb")
        check("deleted category is gone from the kb top",
              "一時カテゴリ" not in body)

        # --- timesheet ------------------------------------------
        first_of_month = datetime.date.today().replace(day=1).isoformat()
        status, _ = api_json(
            port, "POST", f"/api/v1/issues/{issue1_id}/time_entries",
            basic("dev", USER_PW),
            {"spent_on": first_of_month, "hours": 2.5, "activity": "開発",
             "comment": "月初作業"})
        check("second time entry for the timesheet", status == 201,
              f"status={status}")
        status, _, body = dev.get("/demo/time_entries")
        check("time report links to the timesheet",
              status == 200 and "/demo/time_entries/sheet" in body)
        status, _, body = dev.get("/demo/time_entries/sheet")
        check("timesheet renders the month grid with totals",
              status == 200 and "工数一覧" in body and "dev" in body
              and '<td class="num">4</td>' in body
              and "time_entries/sheet?month=" in body,
              f"status={status}")
        ym = datetime.date.today().strftime("%Y-%m")
        status, _, body = dev.get(f"/demo/time_entries/sheet?month={ym}")
        check("timesheet accepts an explicit month",
              status == 200 and ym in body and "dev" in body)
        check("timesheet details list shows the entry comment (memo)",
              status == 200 and "明細" in body and "月初作業" in body)
        status, headers, body = dev.get(
            f"/demo/time_entries/sheet.csv?month={ym}")
        check("timesheet CSV downloads with BOM, filename and totals",
              status == 200
              and headers.get("content-type", "").startswith("text/csv")
              and f"demo-timesheet-{ym}.csv"
              in headers.get("content-disposition", "")
              and body.startswith("\ufeff")
              and "チケット別集計" in body and "月初作業" in body
              and re.search(r"^合計,.*?,4\r$", body, re.M) is not None,
              f"status={status}")
        status, _, _ = kboutsider.get(f"/demo/time_entries/sheet.csv?month={ym}")
        check("timesheet CSV is refused to non-members", status == 404,
              f"status={status}")
        status, _, body = dev.get("/demo/time_entries/sheet?month=1999-01")
        check("timesheet shows the empty state for a month without entries",
              status == 200 and "この月の工数記録はありません" in body)

        # --- holidays ------------------------------------
        import http.server
        import threading

        today = datetime.date.today()
        first_day = today.replace(day=1).isoformat()
        mid_day = today.replace(day=15).isoformat()

        status, _, _ = dev.get("/admin/holidays")
        check("holidays admin page is site-admin only", status == 403,
              f"status={status}")
        status, _, body = admin.get("/admin/holidays")
        check("holidays admin page renders",
              status == 200 and "祝日設定" in body, f"status={status}")

        status, _, _ = admin.post("/admin/holidays", admin.form(
            date=first_day, name="テスト祝日"))
        check("manual holiday add accepted", status == 303,
              f"status={status}")
        status, _, body = dev.get(f"/demo/time_entries/sheet?month={ym}")
        check("timesheet colours the holiday and lists it in the legend",
              status == 200 and "hol" in body and "テスト祝日" in body,
              f"status={status}")
        check("timesheet has the weekday header row and the by-issue grid",
              "wday" in body and "チケット別集計" in body
              and "請求書の様式を直す" in body)

        status, _, body = admin.post("/admin/holidays", admin.form(
            date="2026-02-30", name="存在しない日"))
        check("manual holiday add rejects a nonexistent date",
              status == 200 and "日付の形式が正しくありません" in body,
              f"status={status}")

        # Fetch from a local stub API (the real fetch path, via
        # curl): the manual entry for the 1st must be kept as-is,
        # the 15th is new, and the malformed row is rejected.
        payload = json.dumps({
            first_day: "API側の名前",
            mid_day: "API祝日",
            "not-a-date": "壊れた行",
        }).encode()

        class _Stub(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args):
                pass

        stub = http.server.HTTPServer(("127.0.0.1", 0), _Stub)
        threading.Thread(target=stub.serve_forever, daemon=True).start()
        stub_url = f"http://127.0.0.1:{stub.server_address[1]}/date.json"
        status, _, body = admin.post("/admin/holidays/fetch",
                                     admin.form(url=stub_url))
        check("holiday fetch from a stub API reports counts",
              status == 200 and "追加 1 件" in body and "保持 1 件" in body
              and "除外 1 件" in body,
              f"status={status}")
        status, _, body = admin.get(f"/admin/holidays?year={today.year}")
        check("manual holiday survives the fetch; API holiday is added",
              status == 200 and "テスト祝日" in body and "API祝日" in body
              and "API側の名前" not in body)
        status, _, body = dev.get(f"/demo/time_entries/sheet?month={ym}")
        check("fetched holiday shows on the timesheet",
              status == 200 and "API祝日" in body)
        status, _, body = admin.post("/admin/holidays/fetch", admin.form(
            url="ftp://example.com/holidays.json"))
        check("holiday fetch rejects a non-http(s) URL",
              status == 200 and "http://" in body, f"status={status}")
        status, _, _ = admin.post("/admin/holidays/delete",
                                  admin.form(date=mid_day))
        check("holiday delete accepted", status == 303, f"status={status}")
        status, _, body = admin.get(f"/admin/holidays?year={today.year}")
        check("deleted holiday is gone",
              status == 200 and "API祝日" not in body)
        stub.shutdown()

        # --- project home: stats strip / repo freshness / recent
        status, _, body = admin.get("/demo")
        check("project home shows the stats strip",
              status == 200 and 'class="stats"' in body
              and "未完了チケット" in body and "総工数" in body,
              f"status={status}")
        check("project home repo row shows the last commit and counts",
              re.search(r"/demo/app/commit/[0-9a-f]{40}", body) is not None
              and "最終コミット" in body and '<td class="num">2</td>' in body)
        check("project home lists recent issues",
              "最近のチケット" in body and "請求書の様式を直す" in body)

        # A project with nothing in it gets blankslate empty states
        # instead of headings over empty tables.
        status, _, _ = admin.post("/projects", admin.form(
            key="fresh", name="Fresh", description="empty project"))
        assert status == 303, f"create fresh project: {status}"
        status, _, body = admin.get("/fresh")
        check("empty project home uses blankslate states",
              status == 200 and "blankslate" in body
              and "まだリポジトリがありません" in body
              and "まだチケットがありません" in body,
              f"status={status}")

        # --- project sidebar + settings page ----------------------
        status, _, body = admin.get("/demo")
        check("project top renders the sidebar with overview current",
              status == 200 and 'class="pnav"' in body
              and '/demo" class="active" aria-current="page"' in body,
              f"status={status}")
        check("project sidebar links the project pipeline list",
              'href="/demo/pipelines"' in body)
        check("project top sidebar carries the open-issue counter",
              '/demo/issues">チケット <span class="kb-count">' in body)
        check("project top no longer has the link row or admin forms",
              '· <a href="/demo/workflow">' not in body
              and 'action="/demo/repos"' not in body
              and 'action="/demo/members"' not in body
              and 'name="ai_merge_allowed"' not in body)
        status, _, body = admin.get("/demo/issues")
        check("issues page highlights the issues item in the sidebar",
              status == 200 and '/demo/issues" class="active" aria-current="page"' in body)
        status, _, body = admin.get("/demo/board")
        check("board page highlights the board item in the sidebar",
              status == 200 and '/demo/board" class="active" aria-current="page"' in body)
        status, _, body = admin.get("/demo/app")
        check("repository page highlights the repositories item in the sidebar",
              status == 200 and '/demo/app" class="active" aria-current="page"' in body)
        status, _, body = admin.get("/demo/wiki")
        check("wiki page highlights the wiki item in the sidebar",
              status == 200 and '/demo/wiki" class="active" aria-current="page"' in body)
        status, _, body = admin.get("/demo/settings")
        check("settings page gathers the moved admin forms",
              status == 200 and 'id="repo-create"' in body
              and 'action="/demo/repos"' in body
              and 'action="/demo/members"' in body
              and 'name="ai_merge_allowed"' in body
              and 'action="/demo/plugins"' in body
              and 'href="/demo/workflow"' in body
              and '/demo/settings" class="active" aria-current="page"' in body,
              f"status={status}")
        check("member addition offers non-member users as candidates",
              '<select name="login" required>' in body
              and '<option value="kboutsider">' in body
              and '<option value="kbviewer">' not in body
              and '<option value="dev">' not in body,
              f"status={status}")
        check("settings page uses the section-nav + cards layout",
              'class="settings-layout"' in body
              and 'class="settings-nav"' in body
              and 'href="#sec-general"' in body
              and 'href="#sec-repos"' in body
              and 'href="#sec-members"' in body
              and 'href="#sec-templates"' in body
              and 'href="#sec-ci"' in body
              and 'href="#sec-integrations"' in body
              and 'class="settings-card" id="sec-repos"' in body
              and 'class="settings-card" id="sec-ci"' in body,
              f"status={status}")
        status, _, _ = dev.get("/demo/settings")
        check("settings page is admin-only", status == 403, f"status={status}")
        status, _, body = dev.get("/demo")
        check("non-admin project top has no settings link in the sidebar",
              status == 200 and 'href="/demo/settings"' not in body)
        status, _, body = admin.get("/demo/workflow")
        check("workflow page sits under the settings item in the sidebar",
              status == 200 and '/demo/settings" class="active" aria-current="page"' in body)
        status, _, _ = admin.post("/demo/repos", admin.form(name="second"))
        check("repository creation from the settings page works",
              status == 303, f"status={status}")
        status, _, body = admin.get("/demo/second")
        check("the repository created via settings renders",
              status == 200 and 'class="pnav"' in body)

        # --- plugin delivery ------------------------------------------------------
        status, _, _ = admin.post("/demo/plugins", admin.form(
            plugin_id="event-logger", enabled="on", setting_prefix="e2e"))
        check("plugin enablement", status == 303, f"status={status}")
        status, _, _ = dev.post("/demo/issues", dev.form(
            tracker_id="1", subject="プラグイン確認用", description="probe"))
        assert status == 303
        events_log = os.path.join(plugins_dir, "event-logger", "events.log")
        content = ""
        for _ in range(30):
            if os.path.exists(events_log):
                content = open(events_log, encoding="utf-8").read()
                if "issue.created" in content:
                    break
            time.sleep(0.2)
        check("plugin received the issue.created event",
              "issue.created" in content and "プラグイン確認用" in content)

        # --- AI worker cycle -------------------------------------------------------
        status, created = api_json(
            port, "POST", "/api/v1/projects/demo/issues", bearer(admin_token),
            {"subject": "AIにお願いする作業", "description": "デモ実行者に任せる",
             "assignee_login": "aibot"})
        check("issue assigned to the AI account", status == 201,
              f"status={status} body={created}")
        ai_issue_number = created.get("number")
        ai_issue_id = created.get("id")

        cfg = {
            "api_base": f"http://127.0.0.1:{port}",
            "token": ai_token,
            "user_login": "aibot",
            "targets": [{"project_key": "demo", "repo": "app"}],
            "executor": {"type": "demo"},
            "work_dir": os.path.join(tmp, "ai-work"),
            "git_user_name": "aibot",
            "git_user_email": "aibot@okuninushi.local",
        }
        cfg_path = os.path.join(tmp, "worker-config.json")
        with open(cfg_path, "w") as fh:
            json.dump(cfg, fh)
        proc = run([sys.executable, WORKER, "--config", cfg_path, "--once"],
                   cwd=tmp, check_rc=False, timeout=300)
        check("AI worker --once cycle exits cleanly", proc.returncode == 0,
              (proc.stdout + proc.stderr)[-300:])

        status, pulls = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pulls",
                                 bearer(admin_token))
        ai_pr = next((p for p in pulls.get("pull_requests", [])
                      if p.get("source_branch") == f"ai/issue-{ai_issue_number}"),
                     None)
        check("AI worker opened a PR from its branch", ai_pr is not None,
              f"pulls={pulls.get('pull_requests')}")
        status, issue = api_json(port, "GET", f"/api/v1/issues/{ai_issue_id}",
                                 bearer(admin_token))
        check("AI worker moved its issue to レビュー中",
              issue.get("status") == "レビュー中", f"status={issue.get('status')}")
        check("AI worker registered its time",
              (issue.get("spent_hours") or 0) >= 0.25,
              f"spent={issue.get('spent_hours')}")

        # === leftover features ==========================================
        ai_pr_number = ai_pr["number"] if ai_pr else -1
        ai_pr_id = ai_pr["id"] if ai_pr else -1

        # --- PR extras: diff folding + reviewers -------------------------
        status, _, body = admin.get(f"/demo/app/pulls/{ai_pr_number}")
        check("PR diff files fold with <details>",
              status == 200 and '<details class="pr-file" open>' in body)
        # Labels are deduplicated — dev's display name
        # equals the login, so the option reads just "dev" now (the
        # legacy "dev (dev)" form is accepted too).
        m = re.search(r'<option value="(\d+)">dev(?: \(dev\))?</option>', body)
        dev_uid = int(m.group(1)) if m else -1
        check("reviewer candidates list project members", dev_uid > 0)
        status, _, _ = admin.post(
            f"/demo/app/pulls/{ai_pr_number}/reviewers",
            admin.form(user_id=str(dev_uid)))
        check("reviewer assignment accepted", status == 303, f"status={status}")
        status, pr_detail = api_json(port, "GET", f"/api/v1/pulls/{ai_pr_id}",
                                     bearer(admin_token))
        check("API exposes the assigned reviewers",
              pr_detail.get("reviewers") == ["dev"],
              f"reviewers={pr_detail.get('reviewers')}")
        status, _, _ = admin.post(
            f"/demo/app/pulls/{ai_pr_number}/reviewers/delete",
            admin.form(user_id=str(dev_uid)))
        status, pr_detail = api_json(port, "GET", f"/api/v1/pulls/{ai_pr_id}",
                                     bearer(admin_token))
        check("reviewer removal works",
              status == 200 and pr_detail.get("reviewers") == [])

        # --- AI follow-up after a change request --------------------------
        status, _ = api_json(
            port, "POST", f"/api/v1/pulls/{ai_pr_id}/comments",
            basic("dev", USER_PW),
            {"kind": "request_changes", "body": "もう少し詳しく書いてください"})
        check("change request posted via API", status == 201, f"status={status}")
        proc = run([sys.executable, WORKER, "--config", cfg_path, "--once"],
                   cwd=tmp, check_rc=False, timeout=300)
        check("AI worker follow-up cycle exits cleanly", proc.returncode == 0,
              (proc.stdout + proc.stderr)[-300:])
        status, pr_detail = api_json(port, "GET", f"/api/v1/pulls/{ai_pr_id}",
                                     bearer(admin_token))
        comments = pr_detail.get("comments", [])
        check("follow-up commit was pushed and reported on the PR",
              any("追加コミット" in (c.get("body") or "") for c in comments),
              f"comments={[c.get('body', '')[:40] for c in comments]}")
        status, issue = api_json(port, "GET", f"/api/v1/issues/{ai_issue_id}",
                                 bearer(admin_token))
        check("follow-up logged additional time",
              (issue.get("spent_hours") or 0) >= 0.5,
              f"spent={issue.get('spent_hours')}")
        n_comments = len(comments)
        proc = run([sys.executable, WORKER, "--config", cfg_path, "--once"],
                   cwd=tmp, check_rc=False, timeout=300)
        status, pr_detail = api_json(port, "GET", f"/api/v1/pulls/{ai_pr_id}",
                                     bearer(admin_token))
        check("no duplicate follow-up once addressed",
              proc.returncode == 0
              and len(pr_detail.get("comments", [])) == n_comments)

        # --- merge, then delete the source branch -------------------------
        status, merged = api_json(port, "POST", f"/api/v1/pulls/{ai_pr_id}/merge",
                                  bearer(admin_token), {"method": "merge"})
        check("AI PR merged for branch-cleanup checks",
              status == 200 and merged.get("status") == "merged")
        status, _, body = admin.get(f"/demo/app/pulls/{ai_pr_number}")
        check("merged PR offers source-branch deletion",
              status == 200 and "delete-branch" in body)
        status, _, _ = admin.post(
            f"/demo/app/pulls/{ai_pr_number}/delete-branch", admin.form())
        check("source branch deletion accepted", status == 303,
              f"status={status}")
        status, _, body = admin.get("/demo/app/branches")
        # The row's link text is the branch name (the merge commit's
        # subject also mentions it, so match the link form).
        check("deleted branch no longer listed",
              f">ai/issue-{ai_issue_number}</a>" not in body)
        status, _, _ = admin.post(
            f"/demo/app/pulls/{ai_pr_number}/delete-branch", admin.form())
        check("deleting a missing branch is refused", status == 400,
              f"status={status}")

        # --- workflow administration ---------------------------------------
        status, _, _ = dev.get("/demo/workflow")
        check("workflow page is admin-only", status == 403, f"status={status}")
        status, _, body = admin.get("/demo/workflow")
        check("workflow page renders trackers and statuses",
              status == 200 and "バグ" in body and "進行中" in body)
        status, _, _ = admin.post("/demo/workflow/statuses",
                                  admin.form(name="保留"))
        check("status creation", status == 303, f"status={status}")
        status, _, body = admin.get("/demo/workflow")
        check("new status appears on the workflow page", "保留" in body)
        # Status 進行中 (id 2 by seed order) is in use by issue #1.
        status, _, _ = admin.post("/demo/workflow/statuses/2/delete",
                                  admin.form())
        check("deleting an in-use status is refused", status == 400,
              f"status={status}")
        m = re.search(r'action="/demo/workflow/statuses/(\d+)"', body)
        # Find the id of the fresh 保留 status from its update form.
        m2 = re.search(
            r'action="/demo/workflow/statuses/(\d+)"><input type="hidden"[^>]*>'
            r'\s*<label>[^<]*<input[^>]*name="name" value="保留"', body)
        hold_id = m2.group(1) if m2 else None
        check("fresh status id located on the page", hold_id is not None)
        if hold_id:
            status, _, _ = admin.post(
                f"/demo/workflow/statuses/{hold_id}/delete", admin.form())
            check("deleting an unused status works", status == 303,
                  f"status={status}")
        status, _, _ = admin.post("/demo/workflow/trackers",
                                  admin.form(name="調査"))
        check("tracker creation", status == 303, f"status={status}")
        status, _, body = admin.get("/demo/workflow")
        check("new tracker appears with a transition matrix",
              "調査" in body and "transitions" in body)
        m3 = re.search(r'action="/demo/workflow/trackers/(\d+)"><input', body)
        # The 調査 tracker is the last tracker form; take its transitions.
        forms = re.findall(
            r'action="/demo/workflow/trackers/(\d+)/transitions"', body)
        if forms:
            tid = forms[-1]
            # Uncheck everything for this tracker, then verify the
            # matrix renders with no checked boxes for it.
            status, _, _ = admin.post(
                f"/demo/workflow/trackers/{tid}/transitions", admin.form())
            check("transition update accepted", status == 303,
                  f"status={status}")
            status, _, _ = admin.post(
                f"/demo/workflow/trackers/{tid}/delete", admin.form())
            check("deleting an unused tracker works", status == 303,
                  f"status={status}")

        # --- wiki soft delete / restore --------------------------------------
        status, _, _ = dev.post("/demo/wiki", dev.form(
            title="削除テスト", body="消去検証キーワード", comment=""))
        assert status == 303
        wurl = "/demo/wiki/" + urllib.parse.quote("削除テスト")
        status, _, body = dev.get(wurl)
        check("wiki page to delete renders", status == 200)
        register("guest")
        guest = login("guest", USER_PW)
        status, _, _ = admin.post("/demo/members", admin.form(
            login="guest", role="viewer"))
        assert status == 303
        status, _, _ = guest.post(wurl + "/delete", guest.form())
        check("viewer cannot delete a wiki page", status == 403,
              f"status={status}")
        status, _, _ = dev.post(wurl + "/delete", dev.form())
        check("wiki page deletion accepted", status == 303, f"status={status}")
        status, _, body = dev.get(wurl)
        check("deleted wiki page shows the tombstone notice",
              status == 410 and "削除しました" in body, f"status={status}")
        status, _, body = dev.get("/demo/wiki")
        check("deleted page is gone from the wiki index", "削除テスト" not in body)
        q2 = urllib.parse.quote("消去検証キーワード")
        status, _, body = dev.get(f"/demo/search?q={q2}")
        check("deleted page is gone from search", "削除テスト" not in body)
        status, _, _ = dev.get(wurl + "/history")
        check("deleted page history stays readable", status == 200)
        status, _, _ = dev.post(wurl + "/restore", dev.form())
        check("wiki page restore accepted", status == 303, f"status={status}")
        status, _, body = dev.get(wurl)
        check("restored wiki page renders its body again",
              status == 200 and "消去検証キーワード" in body)

        # --- SSH git access ----------------------------------------------------
        key_dir = os.path.join(tmp, "ssh")
        os.makedirs(key_dir)
        run(["ssh-keygen", "-t", "ed25519", "-N", "", "-f",
             os.path.join(key_dir, "admin_key")])
        with open(os.path.join(key_dir, "admin_key.pub")) as fh:
            pub_line = fh.read().strip()
        status, _, _ = admin.post("/settings/keys", admin.form(
            name="e2e", public_key=pub_line))
        check("SSH key registration", status == 303, f"status={status}")
        status, _, body = admin.get("/settings/keys")
        check("key list shows the SHA256 fingerprint",
              status == 200 and "SHA256:" in body)
        out = run([BINARY, "ssh-authorized-keys"], env=base_env).stdout
        check("ssh-authorized-keys binds the key to its user",
              "ssh-shell admin" in out and pub_line.split()[1] in out)
        shim = os.path.join(key_dir, "shim.sh")
        with open(shim, "w") as fh:
            fh.write(
                "#!/bin/sh\n"
                "for last; do :; done\n"
                "export SSH_ORIGINAL_COMMAND=\"$last\"\n"
                f"export OKUNINUSHI_DATA_DIR={data_dir}\n"
                f"exec {BINARY} ssh-shell \"$OKUNINUSHI_SSH_LOGIN\"\n"
            )
        os.chmod(shim, 0o755)
        ssh_env = dict(os.environ)
        ssh_env["GIT_SSH_COMMAND"] = shim
        ssh_env["OKUNINUSHI_SSH_LOGIN"] = "admin"
        proc = run(["git", "clone", "ssh://git@localhost/demo/app.git",
                    "sshclone"], cwd=work, env=ssh_env, check_rc=False)
        check("git clone over the SSH shell", proc.returncode == 0,
              proc.stderr.strip()[:200])
        sshclone = os.path.join(work, "sshclone")
        if proc.returncode == 0:
            git(["config", "user.email", "a@example.com"], cwd=sshclone)
            git(["config", "user.name", "Admin"], cwd=sshclone)
            with open(os.path.join(sshclone, "ssh.txt"), "w") as fh:
                fh.write("via ssh\n")
            git(["add", "."], cwd=sshclone)
            git(["commit", "-m", "commit over ssh"], cwd=sshclone)
            proc = run(["git", "push", "origin", "main"], cwd=sshclone,
                       env=ssh_env, check_rc=False)
            check("git push over the SSH shell", proc.returncode == 0,
                  proc.stderr.strip()[:200])
        # A viewer member may clone but must not push.
        run(["ssh-keygen", "-t", "ed25519", "-N", "", "-f",
             os.path.join(key_dir, "guest_key")])
        with open(os.path.join(key_dir, "guest_key.pub")) as fh:
            guest_pub = fh.read().strip()
        status, _, _ = guest.post("/settings/keys", guest.form(
            name="guest", public_key=guest_pub))
        assert status == 303
        genv = dict(ssh_env)
        genv["OKUNINUSHI_SSH_LOGIN"] = "guest"
        proc = run(["git", "clone", "ssh://git@localhost/demo/app.git",
                    "guestclone"], cwd=work, env=genv, check_rc=False)
        check("viewer clone over SSH is allowed", proc.returncode == 0,
              proc.stderr.strip()[:200])
        guestclone = os.path.join(work, "guestclone")
        if proc.returncode == 0:
            git(["config", "user.email", "g@example.com"], cwd=guestclone)
            git(["config", "user.name", "Guest"], cwd=guestclone)
            with open(os.path.join(guestclone, "nope.txt"), "w") as fh:
                fh.write("nope\n")
            git(["add", "."], cwd=guestclone)
            git(["commit", "-m", "viewer push attempt"], cwd=guestclone)
            proc = run(["git", "push", "origin", "main"], cwd=guestclone,
                       env=genv, check_rc=False)
            check("viewer push over SSH is refused", proc.returncode != 0)
        # A non-git command is refused outright.
        bad_env = dict(base_env)
        bad_env["SSH_ORIGINAL_COMMAND"] = "bash -i"
        proc = run([BINARY, "ssh-shell", "admin"], env=bad_env, check_rc=False)
        check("ssh-shell refuses non-git commands", proc.returncode != 0)

        # --- password change ---------------------------------------------------
        status, _, body = dev.post("/settings/password", dev.form(
            current_password="wrong-pass", new_password="new-pass-456",
            confirm_password="new-pass-456"))
        check("password change with wrong current password is refused",
              status == 200 and "正しくありません" in body, f"status={status}")
        status, _, body = dev.post("/settings/password", dev.form(
            current_password=USER_PW, new_password="short",
            confirm_password="short"))
        check("too-short new password is refused",
              status == 200 and "8文字以上" in body)
        status, _, _ = dev.post("/settings/password", dev.form(
            current_password=USER_PW, new_password="new-pass-456",
            confirm_password="new-pass-456"))
        check("password change accepted", status == 303, f"status={status}")
        c = Client(port)
        c.get("/login")
        status, _, _ = c.post("/login", c.form(login="dev", password=USER_PW))
        check("old password no longer signs in", status == 200,
              f"status={status}")
        dev = login("dev", "new-pass-456")
        check("new password signs in", True)
        status, _, _ = dev.post("/settings/password", dev.form(
            current_password="new-pass-456", new_password=USER_PW,
            confirm_password=USER_PW))
        check("password restored for later sections", status == 303)

        # --- issue convenience features ------------------------------
        # dev's user id, resolved through the API (author of issue 1).
        status, issue1_now = api_json(port, "GET", f"/api/v1/issues/{issue1_id}",
                                      basic("dev", USER_PW))
        dev_id = issue1_now.get("author_id")

        # 1. Templates: a global default for the タスク tracker (id 3),
        # managed on the workflow page.
        status, _, body = admin.get("/demo/workflow")
        check("workflow page shows the templates section",
              status == 200 and "チケットテンプレート" in body)
        status, _, _ = admin.post("/demo/workflow/templates", admin.form(
            name="定例報告", tracker_id="3", subject="定例報告の件名",
            description="週次でまとめる", priority="3", assignee_id="",
            is_default="on", position=""))
        check("global template creation", status == 303, f"status={status}")
        status, _, body = admin.get("/demo/workflow")
        m = re.search(r"workflow/templates/(\d+)", body)
        check("global template is listed on the workflow page", m is not None)
        tpl1_id = int(m.group(1)) if m else -1
        # The tracker's default template pre-fills the create form.
        status, _, body = dev.get("/demo/issues/new?tracker=3")
        check("default template auto-applies on the create page",
              status == 200 and 'value="定例報告の件名"' in body
              and "週次でまとめる" in body, f"status={status}")
        # A project template (settings page) with an assignee.
        status, _, _ = admin.post("/demo/settings/templates", admin.form(
            name="プロジェクト用", tracker_id="", subject="PJ件名",
            description="プロジェクト専用", priority="", assignee_id=str(dev_id),
            position=""))
        check("project template creation", status == 303, f"status={status}")
        status, _, body = admin.get("/demo/settings")
        m = re.search(r"settings/templates/(\d+)", body)
        check("project template is listed on the settings page", m is not None)
        ptpl_id = int(m.group(1)) if m else -1
        status, _, body = dev.get(f"/demo/issues/new?template={ptpl_id}")
        check("chosen template pre-fills subject and assignee",
              status == 200 and 'value="PJ件名"' in body
              and f'value="{dev_id}" selected' in body, f"status={status}")
        # The API fills omitted fields from a template too.
        status, created = api_json(
            port, "POST", "/api/v1/projects/demo/issues",
            basic("dev", USER_PW), {"template_id": tpl1_id})
        check("API issue creation from a template",
              status == 201 and created.get("subject") == "定例報告の件名"
              and created.get("priority") == 3, f"status={status}")
        # A second default for the same tracker takes the flag over.
        status, _, _ = admin.post("/demo/workflow/templates", admin.form(
            name="第二の既定", tracker_id="3", subject="第二の件名",
            description="", priority="", assignee_id="", is_default="on",
            position=""))
        check("second default template creation", status == 303,
              f"status={status}")
        status, _, body = dev.get("/demo/issues/new?tracker=3")
        check("the default flag moved to the newer template",
              status == 200 and 'value="第二の件名"' in body)
        status, _, body = admin.get("/demo/workflow")
        tpl2 = [int(x) for x in re.findall(r"workflow/templates/(\d+)", body)
                if int(x) != tpl1_id]
        if tpl2:
            admin.post(f"/demo/workflow/templates/{tpl2[0]}/delete",
                       admin.form())
        status, _, body = dev.get("/demo/issues/new?tracker=3")
        check("deleting the default leaves the form blank again",
              status == 200 and 'value="第二の件名"' not in body)

        # 2. Copy: the create form pre-filled from issue 1, and the
        # copy is linked back with a copied_from relation.
        status, _, body = dev.get("/demo/issues/1")
        check("issue detail offers the copy link",
              status == 200 and "コピーして新規作成" in body
              and "copy_from=1" in body)
        status, _, body = dev.get("/demo/issues/new?copy_from=1")
        check("copy pre-fills the create form",
              status == 200 and 'value="請求書の様式を直す"' in body)
        status, _, _ = dev.post("/demo/issues", dev.form(
            tracker_id="1", subject="請求書の様式を直す（コピー）",
            description="月末締めに間に合わせる", copy_from=str(issue1_id)))
        check("copy creation", status == 303, f"status={status}")
        status, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                                   basic("dev", USER_PW))
        copies = [i for i in listing.get("issues", [])
                  if i.get("subject") == "請求書の様式を直す（コピー）"]
        copy_num = copies[0]["number"] if copies else -1
        status, _, body = dev.get(f"/demo/issues/{copy_num}")
        check("the copy shows its copied_from relation",
              status == 200 and "コピー元" in body and "#1 " in body)

        # 3. CSV export of the (filtered) list.
        status, _, body = dev.get("/demo/issues.csv")
        check("issue list CSV downloads with a BOM and the rows",
              status == 200 and body.startswith("\ufeff")
              and "請求書の様式を直す" in body)
        status, _, body = dev.get("/demo/issues.csv?tracker=4")
        check("issue list CSV honors the filter",
              status == 200 and "請求書の様式を直す" not in body)

        # 4. Saved filters: save the current conditions, apply, delete.
        status, _, _ = dev.post("/demo/issues/filters", dev.form(
            name="マイフィルタ", status="1"))
        check("saved filter creation", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/issues")
        check("saved filter is listed on the issue list",
              status == 200 and "マイフィルタ" in body
              and "/demo/issues?status=1" in body)
        m = re.search(r"issues/filters/(\d+)/delete", body)
        if m:
            status, _, _ = dev.post(
                f"/demo/issues/filters/{m.group(1)}/delete", dev.form())
            check("saved filter deletion", status == 303, f"status={status}")
        status, _, body = dev.get("/demo/issues")
        check("deleted saved filter is gone",
              status == 200 and "マイフィルタ" not in body)

        # 5. Relations: blocks reads both ways, duplicates refused.
        for subj in ("関連テストA", "関連テストB"):
            status, _, _ = dev.post("/demo/issues", dev.form(
                tracker_id="3", subject=subj, description=""))
            assert status == 303, f"relation seed issue {subj}: {status}"
        status, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                                   basic("dev", USER_PW))
        by_subject = {i["subject"]: i["number"]
                      for i in listing.get("issues", [])}
        rel_a = by_subject.get("関連テストA", -1)
        rel_b = by_subject.get("関連テストB", -1)
        status, _, _ = dev.post(f"/demo/issues/{rel_a}/relations", dev.form(
            other_number=str(rel_b), relation_type="blocks"))
        check("relation creation", status == 303, f"status={status}")
        status, _, body = dev.get(f"/demo/issues/{rel_a}")
        check("the source side reads 'blocks'",
              status == 200 and "ブロックする" in body)
        status, _, body = dev.get(f"/demo/issues/{rel_b}")
        check("the target side reads 'blocked by'",
              status == 200 and "ブロックされている" in body)
        status, _, body = dev.post(f"/demo/issues/{rel_a}/relations", dev.form(
            other_number=str(rel_b), relation_type="blocks"))
        check("a duplicate relation is refused with the error on the page",
              status == 400 and "その関連はすでにあります" in body,
              f"status={status}")
        status, _, body = dev.post(f"/demo/issues/{rel_a}/relations", dev.form(
            other_number=str(rel_a), relation_type="relates"))
        check("a self relation is refused",
              status == 400 and "自分自身とは関連付けできません" in body,
              f"status={status}")
        status, _, body = dev.get(f"/demo/issues/{rel_a}")
        m = re.search(r"relations/(\d+)/delete", body)
        if m:
            status, _, _ = dev.post(
                f"/demo/issues/{rel_a}/relations/{m.group(1)}/delete",
                dev.form())
            check("relation deletion", status == 303, f"status={status}")
        status, _, body = dev.get(f"/demo/issues/{rel_a}")
        check("deleted relation is gone",
              status == 200 and "関連チケットはありません" in body)

        # 6. Quick actions in comments (web), then via the API the
        # AI worker uses.
        status, _, _ = dev.post("/demo/issues", dev.form(
            tracker_id="3", subject="クイックアクション確認", description=""))
        check("quick-action issue creation", status == 303, f"status={status}")
        status, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                                   basic("dev", USER_PW))
        quick = next((i for i in listing.get("issues", [])
                      if i.get("subject") == "クイックアクション確認"), None)
        q_num = quick["number"] if quick else -1
        q_id = quick["id"] if quick else -1
        status, _, _ = dev.post(f"/demo/issues/{q_num}/comments", dev.form(
            comment="/assign @dev\n/due 2027-01-15\n/spend 1.5h\n"
                    "作業メモです\n/unknowncmd x"))
        check("quick-action comment accepted", status == 303, f"status={status}")
        status, issue = api_json(port, "GET", f"/api/v1/issues/{q_id}",
                                 basic("dev", USER_PW))
        check("quick actions assigned, set the due date and logged time",
              status == 200 and issue.get("assignee") == "dev"
              and issue.get("due_date") == "2027-01-15"
              and abs(issue.get("spent_hours", 0) - 1.5) < 1e-9,
              f"issue={issue}")
        status, _, body = dev.get(f"/demo/issues/{q_num}")
        check("executed commands leave the comment text, unknown ones stay",
              status == 200 and "作業メモです" in body
              and "/unknowncmd x" in body and "/assign @dev" not in body
              and "担当者:" in body and "工数を登録" in body)
        status, _, _ = dev.post(f"/demo/issues/{q_num}/comments",
                                dev.form(comment="/close"))
        check("quick /close accepted", status == 303, f"status={status}")
        status, issue = api_json(port, "GET", f"/api/v1/issues/{q_id}",
                                 basic("dev", USER_PW))
        check("/close from a fresh issue lands on a closed status",
              issue.get("status") == "却下", f"status={issue.get('status')}")
        status, _, _ = dev.post(f"/demo/issues/{q_num}/comments",
                                dev.form(comment="/reopen"))
        status, issue = api_json(port, "GET", f"/api/v1/issues/{q_id}",
                                 basic("dev", USER_PW))
        check("/reopen returns the issue to an open status",
              issue.get("status") == "進行中", f"status={issue.get('status')}")
        status, _, _ = dev.post(f"/demo/issues/{q_num}/comments",
                                dev.form(comment="/close"))
        status, issue = api_json(port, "GET", f"/api/v1/issues/{q_id}",
                                 basic("dev", USER_PW))
        check("/close prefers 完了 when it is reachable",
              issue.get("status") == "完了", f"status={issue.get('status')}")
        # The AI worker's comment API interprets the same commands.
        status, posted = api_json(
            port, "POST", f"/api/v1/issues/{q_id}/comments",
            bearer(ai_token), {"body": "/spend 30m"})
        check("API comment of commands only is accepted",
              status == 201 and posted.get("comment") == "",
              f"status={status} posted={posted}")
        status, issue = api_json(port, "GET", f"/api/v1/issues/{q_id}",
                                 basic("dev", USER_PW))
        check("the API /spend logged its time too",
              abs(issue.get("spent_hours", 0) - 2.0) < 1e-9,
              f"spent={issue.get('spent_hours')}")
        status, posted = api_json(
            port, "POST", f"/api/v1/issues/{q_id}/comments",
            bearer(ai_token), {"body": "/assign @dev\n進捗を記録しました"})
        check("API comment strips the executed command from the text",
              status == 201 and posted.get("comment") == "進捗を記録しました",
              f"status={status} posted={posted}")

        # --- GitHub/GitLab strengths + pain-point fixes -------------
        # Real-git setup: four branches off the current origin/main.
        git(["fetch", "origin"], cwd=clone)

        def make_branch(name: str, files: dict) -> None:
            git(["checkout", "-B", name, "origin/main"], cwd=clone)
            for fname, content in files.items():
                with open(os.path.join(clone, fname), "w") as fh:
                    fh.write(content)
            git(["add", "."], cwd=clone)
            git(["commit", "-m", f"{name} work"], cwd=clone)
            proc = git(["push", "origin", name], cwd=clone, check_rc=False)
            assert proc.returncode == 0, f"push {name}: {proc.stderr}"

        make_branch("ghgl-a", {
            "search_target.txt": "alpha needle one\nbeta\ngamma needle two\n"})
        make_branch("ghgl-b", {
            "big.txt": "".join(f"row {i}\n" for i in range(350)),
            "small.txt": "tiny\n"})
        make_branch("ghgl-c", {"auto.txt": "auto merge target\n"})
        make_branch("ghgl-d", {"d1.txt": "first reviewed file\n"})
        make_branch("ghgl-e", {"e.txt": "direct merge target\n"})

        def api_pr(source: str):
            status, pulls = api_json(port, "GET",
                                     f"/api/v1/repos/{repo_id}/pulls?status=all",
                                     bearer(admin_token))
            return next((p for p in pulls.get("pull_requests", [])
                         if p.get("source_branch") == source), None)

        # 2. PR template: set on the project settings page, the new-PR
        # form comes pre-filled, clearing removes the effect.
        status, _, _ = admin.post("/demo/settings/pr_template", admin.form(
            body="## 概要\nテンプレート本文GHGL"))
        check("PR template saved from the settings page", status == 303,
              f"status={status}")
        status, _, body = admin.get("/demo/app/pulls/new?source=ghgl-a")
        check("new PR form is pre-filled from the template",
              status == 200 and "テンプレート本文GHGL" in body)
        status, _, _ = admin.post("/demo/settings/pr_template",
                                  admin.form(body=""))
        check("PR template cleared", status == 303, f"status={status}")
        status, _, body = admin.get("/demo/app/pulls/new?source=ghgl-a")
        check("cleared template no longer pre-fills",
              status == 200 and "テンプレート本文GHGL" not in body)

        # 1. Draft PR: created as a draft, merge refused, toggles work.
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="ghgl-a", target_branch="main",
            title="下書きPR", body="", draft="on"))
        check("draft PR creation via web form", status == 303,
              f"status={status}")
        draft_pr = api_pr("ghgl-a")
        check("API reports the PR as a draft",
              draft_pr is not None and draft_pr.get("draft") is True,
              f"pr={draft_pr}")
        draft_num = draft_pr["number"] if draft_pr else -1
        draft_id = draft_pr["id"] if draft_pr else -1
        status, _, body = dev.get(f"/demo/app/pulls/{draft_num}")
        check("draft PR page shows the draft badge and ready button",
              status == 200 and "ドラフト" in body and "レビュー準備完了" in body)
        status, merged = api_json(port, "POST", f"/api/v1/pulls/{draft_id}/merge",
                                  bearer(admin_token), {"method": "merge"})
        check("merging a draft PR is refused",
              status == 409 and merged.get("status") != "merged",
              f"status={status} body={merged}")
        status, _, body = dev.get("/demo/app/pulls?status=open")
        check("draft PR is badged in the list",
              status == 200 and "下書きPR" in body and "ドラフト" in body)

        # 3. Saved replies: managed under /settings/replies, inserted
        # into the issue and PR comment boxes via the GET picker.
        status, _, _ = dev.post("/settings/replies", dev.form(
            title="定型1", body="確認しましたGHGL"))
        check("saved reply creation", status == 303, f"status={status}")
        status, _, body = dev.get("/settings/replies")
        m = re.search(r"/settings/replies/(\d+)", body)
        check("saved reply is listed with its id", m is not None)
        reply_id = int(m.group(1)) if m else -1
        status, _, body = dev.get(f"/demo/issues/1?reply={reply_id}")
        check("saved reply pre-fills the issue comment box",
              status == 200 and "確認しましたGHGL" in body)
        status, _, body = dev.get(f"/demo/app/pulls/{draft_num}?reply={reply_id}")
        check("saved reply pre-fills the PR comment box",
              status == 200 and "確認しましたGHGL" in body)

        # Extra: quick actions reach PR comments — /close closes the PR.
        status, _, _ = dev.post(f"/demo/app/pulls/{draft_num}/comments",
                                dev.form(body="/close"))
        check("PR comment /close accepted", status == 303, f"status={status}")
        closed_pr = api_pr("ghgl-a")
        check("PR was closed by the quick action",
              closed_pr is not None and closed_pr.get("status") == "closed",
              f"pr={closed_pr}")
        status, _, _ = dev.post(f"/demo/app/pulls/{draft_num}/reopen",
                                dev.form())
        check("PR reopened for the draft toggle checks", status == 303)
        status, _, _ = dev.post(f"/demo/app/pulls/{draft_num}/ready",
                                dev.form())
        check("draft -> ready toggle", status == 303, f"status={status}")
        ready_pr = api_pr("ghgl-a")
        check("API no longer reports a draft after ready",
              ready_pr is not None and ready_pr.get("draft") is False)
        status, _, _ = dev.post(f"/demo/app/pulls/{draft_num}/draft",
                                dev.form())
        check("ready -> draft toggle", status == 303, f"status={status}")
        status, _, _ = dev.post(f"/demo/app/pulls/{draft_num}/close",
                                dev.form())
        check("draft PR closed at the end of its checks", status == 303)

        # 5. Code search inside the repository (git grep, no index).
        q = urllib.parse.quote("needle")
        status, _, body = admin.get(f"/demo/app/search?q={q}&ref=ghgl-a")
        check("code search finds both matching lines",
              status == 200 and "search_target.txt" in body
              and "2 件ヒット" in body and "alpha needle one" in body
              and "gamma needle two" in body, f"status={status}")
        status, _, body = admin.get(
            f"/demo/app/search?q=NEEDLE&ref=ghgl-a&icase=on")
        check("code search honors the ignore-case option",
              status == 200 and "2 件ヒット" in body)
        status, _, body = admin.get(f"/demo/app/search?q=zzzznothing&ref=ghgl-a")
        check("code search with no hits says so",
              status == 200 and "0 件ヒット" in body)
        status, _, body = admin.get("/demo/app/search?q=%5B&ref=ghgl-a")
        check("an invalid pattern is reported, not silently empty",
              status == 200 and "検索できませんでした" in body)

        # 8. Large diffs: totals up front, big files start folded.
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="ghgl-b", target_branch="main",
            title="大きなPR", body=""))
        check("large-diff PR creation", status == 303, f"status={status}")
        big_pr = api_pr("ghgl-b")
        big_num = big_pr["number"] if big_pr else -1
        status, _, body = dev.get(f"/demo/app/pulls/{big_num}")
        check("diff header states the totals",
              status == 200 and "2 ファイル変更" in body and "351 行追加" in body,
              f"status={status}")
        i_big = body.find("<code>big.txt</code>")
        i_small = body.find("<code>small.txt</code>")
        tag_big = body.rfind("<details", 0, i_big) if i_big >= 0 else -1
        tag_small = body.rfind("<details", 0, i_small) if i_small >= 0 else -1
        check("the big file starts folded, the small one open",
              i_big >= 0 and tag_big >= 0
              and " open>" not in body[tag_big:tag_big + 40]
              and i_small >= 0 and tag_small >= 0
              and " open>" in body[tag_small:tag_small + 40])

        # 7. Diff since the last review: review, push more, compare.
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="ghgl-d", target_branch="main",
            title="レビュー差分PR", body=""))
        check("since-review PR creation", status == 303, f"status={status}")
        d_pr = api_pr("ghgl-d")
        d_num = d_pr["number"] if d_pr else -1
        status, _, _ = admin.post(f"/demo/app/pulls/{d_num}/review",
                                  admin.form(body="", verdict="approve"))
        check("review approval recorded", status == 303, f"status={status}")
        git(["checkout", "ghgl-d"], cwd=clone)
        with open(os.path.join(clone, "d2.txt"), "w") as fh:
            fh.write("added after the review\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "post-review work"], cwd=clone)
        proc = git(["push", "origin", "ghgl-d"], cwd=clone, check_rc=False)
        check("post-review push", proc.returncode == 0,
              proc.stderr.strip()[:200])
        status, _, body = admin.get(f"/demo/app/pulls/{d_num}")
        check("the page banners the commits added since the review",
              status == 200 and "前回レビュー以降に 1 件のコミット" in body
              and "since_review=1" in body)
        status, _, body = admin.get(f"/demo/app/pulls/{d_num}?since_review=1")
        check("since-review diff shows only the new file",
              status == 200 and "d2.txt" in body and "d1.txt" not in body)

        # 4. Approval rules + auto-merge (real git round trip).
        status, _, _ = admin.post("/demo/settings/merge_rules", admin.form(
            repository_id=str(repo_id), required_approvals="1"))
        check("approval rule saved", status == 303, f"status={status}")
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="ghgl-c", target_branch="main",
            title="自動マージPR", body=""))
        check("auto-merge PR creation", status == 303, f"status={status}")
        c_pr = api_pr("ghgl-c")
        c_num = c_pr["number"] if c_pr else -1
        c_id = c_pr["id"] if c_pr else -1
        status, merged = api_json(port, "POST", f"/api/v1/pulls/{c_id}/merge",
                                  basic("dev", USER_PW), {"method": "merge"})
        check("merge is refused while approvals are missing",
              status == 409 and merged.get("status") != "merged",
              f"status={status} body={merged}")
        status, _, _ = dev.post(f"/demo/app/pulls/{c_num}/auto-merge",
                                dev.form(method="merge"))
        check("auto-merge arming accepted", status == 303, f"status={status}")
        status, _, body = dev.get(f"/demo/app/pulls/{c_num}")
        check("the PR page shows the armed auto-merge",
              status == 200 and "自動マージ予約中" in body)
        status, posted = api_json(
            port, "POST", f"/api/v1/pulls/{c_id}/comments",
            bearer(admin_token), {"body": "問題ありません", "kind": "approve"})
        check("approval via the API", status == 201, f"status={status}")
        merged_pr = api_pr("ghgl-c")
        check("the approval triggered the armed auto-merge",
              merged_pr is not None and merged_pr.get("status") == "merged",
              f"pr={merged_pr}")
        git(["fetch", "origin"], cwd=clone)
        tree = git(["ls-tree", "--name-only", "origin/main"],
                   cwd=clone).stdout
        check("the merge really landed on main (real git)",
              "auto.txt" in tree, f"tree={tree!r}")
        # Without arming: approval first, then a manual merge passes.
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="ghgl-e", target_branch="main",
            title="手動マージPR", body=""))
        check("manual-merge PR creation", status == 303, f"status={status}")
        e_pr = api_pr("ghgl-e")
        e_num = e_pr["number"] if e_pr else -1
        e_id = e_pr["id"] if e_pr else -1
        status, _, _ = admin.post(f"/demo/app/pulls/{e_num}/review",
                                  admin.form(body="", verdict="approve"))
        check("web approval recorded", status == 303, f"status={status}")
        status, merged = api_json(port, "POST", f"/api/v1/pulls/{e_id}/merge",
                                  basic("dev", USER_PW), {"method": "merge"})
        check("merge passes once the approval count is met",
              status == 200 and merged.get("status") == "merged",
              f"status={status} body={merged}")
        status, _, _ = admin.post("/demo/settings/merge_rules", admin.form(
            repository_id=str(repo_id), required_approvals="0"))
        check("approval rule reset", status == 303, f"status={status}")

        # 6. To-Do aggregation on the dashboard: assignment, mention,
        # review request — and dismissal.
        status, _, _ = dev.post("/demo/issues", dev.form(
            tracker_id="3", subject="TODO確認用", description="",
            assignee_id=str(dev_id)))
        check("todo seed issue creation", status == 303, f"status={status}")
        status, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                                   basic("dev", USER_PW))
        todo_issue = next((i for i in listing.get("issues", [])
                           if i.get("subject") == "TODO確認用"), None)
        todo_num = todo_issue["number"] if todo_issue else -1
        status, _, _ = admin.post(f"/demo/issues/{todo_num}/comments",
                                  admin.form(comment="@dev 確認お願いします"))
        check("mention comment posted", status == 303, f"status={status}")
        status, _, _ = admin.post(f"/demo/app/pulls/{big_num}/reviewers",
                                  admin.form(user_id=str(dev_id)))
        check("reviewer assigned for the todo check", status == 303,
              f"status={status}")
        status, _, body = dev.get("/")
        check("dashboard aggregates assignment, mention and review request",
              status == 200 and "TODO確認用" in body and "担当" in body
              and "メンション" in body and "レビュー依頼" in body
              and "大きなPR" in body)
        m = re.search(
            r'name="kind" value="mention_issue">'
            r'<input type="hidden" name="ref_id" value="(\d+)">'
            r'<input type="hidden" name="stamp" value="(\d+)"', body)
        check("the mention todo carries a dismiss form", m is not None)
        if m:
            status, _, _ = dev.post("/todos/dismiss", dev.form(
                kind="mention_issue", ref_id=m.group(1), stamp=m.group(2)))
            check("todo dismissal accepted", status == 303,
                  f"status={status}")
            status, _, body = dev.get("/")
            check("the dismissed mention todo is gone",
                  status == 200 and "メンション" not in body)

        # Saved-reply cleanup (keeps later settings assertions simple).
        status, _, _ = dev.post(f"/settings/replies/{reply_id}/delete",
                                dev.form())
        check("saved reply deletion", status == 303, f"status={status}")

        # --- GFM tables in the README (Markdown table support) --------
        # Other sections pushed to this repository after the local
        # clone's last fetch (and left it on another branch); put
        # the clone back on the current remote main first so the
        # push is a fast-forward.
        git(["fetch", "origin"], cwd=clone)
        git(["checkout", "-B", "main", "origin/main"], cwd=clone)
        with open(os.path.join(clone, "README.md"), "w") as fh:
            fh.write("# app\n\n"
                     "| 機能 | 操作 | 出力先 |\n"
                     "| --- | :---: | ---: |\n"
                     "| 音声 | F1 | waveOut |\n"
                     "| 録画 | `F3` | GIF |\n\n"
                     "a | b は表ではありません\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "readme with a GFM table"], cwd=clone)
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("push README with a GFM table", proc.returncode == 0,
              proc.stderr.strip()[:200])
        status, _, body = admin.get("/demo/app")
        check("repo home renders the GFM table as a table",
              status == 200 and 'class="md-table"' in body
              and "<th>機能</th>" in body
              and '<th class="ta-center">操作</th>' in body
              and '<th class="ta-right">出力先</th>' in body
              and '<td class="ta-right">waveOut</td>' in body
              and "<code>F3</code>" in body
              and "| ---" not in body,
              f"status={status}")
        check("non-table pipe text stays a paragraph",
              status == 200 and "a | b は表ではありません" in body
              and body.count('class="md-table"') == 1,
              f"status={status}")

        # --- repository deletion -------------------------------------------------
        status, _, _ = admin.post("/demo/repos", admin.form(name="temp"))
        assert status == 303
        status, _, _ = dev.get("/demo/temp/delete")
        check("repository delete page is admin-only", status == 403,
              f"status={status}")
        status, _, _ = admin.post("/demo/temp/delete",
                                  admin.form(confirm_name="wrong"))
        check("deletion without the typed name does not delete",
              status == 200, f"status={status}")
        status, _, _ = admin.get("/demo/temp")
        check("repository still there after a bad confirmation",
              status == 200)
        status, _, _ = admin.post("/demo/temp/delete",
                                  admin.form(confirm_name="temp"))
        check("repository deletion accepted", status == 303, f"status={status}")
        status, _, _ = admin.get("/demo/temp")
        check("deleted repository is gone", status == 404, f"status={status}")

    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        if keep:
            print(f"kept test directory: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    if failed:
        for name, _, detail in failed:
            print(f"  FAILED: {name} {detail}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
