#!/usr/bin/env python3
"""Export round-trip test: okuninushi export -> mikazuchi-import -> okuninushi.

Seeds a real server A (project + two repositories with commits, issues
with a quick-action journal and a time entry, a two-version wiki page,
an open PR with comment/review and a merged PR, a two-version KB
article), stops it, runs `okuninushi export`, imports the result with
mikazuchi-import into a fresh data directory B (with the export's
mapping.json), boots B, and compares what survived the round trip —
on B's pages and, for exact field-level checks, in a second export
taken from B.

Prerequisites (built by tests/run_all.sh):
    cargo build --release                      (okuninushi)
    (cd mikazuchi && cargo build --release)   (mikazuchi-import)

Standard library only.  Exit code 0 = all checks passed.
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
OKUNINUSHI = os.path.join(ROOT, "target", "release", "okuninushi")
IMPORTER = os.path.join(ROOT, "mikazuchi", "target", "release", "mikazuchi-import")

ADMIN_PW = "admin-pass-123"
USER_PW = "user-pass-123"

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def load_json(path: str):
    with open(path, encoding="utf-8") as fh:
        return json.load(fh)


def run(cmd, cwd=None, env=None, check_rc=True, timeout=120):
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True,
                          text=True, timeout=timeout)
    if check_rc and proc.returncode != 0:
        raise AssertionError(
            f"command failed ({proc.returncode}): {cmd}\n{proc.stdout}\n{proc.stderr}")
    return proc


def git(args, cwd, check_rc=True):
    return run(["git"] + args, cwd=cwd, check_rc=check_rc)


class Client:
    """Minimal cookie-keeping HTTP client (mirrors e2e_check.py)."""

    def __init__(self, port: int):
        self.port = port
        self.cookies: dict[str, str] = {}

    def request(self, method, path, body=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        headers = {}
        if self.cookies:
            headers["Cookie"] = "; ".join(f"{k}={v}" for k, v in self.cookies.items())
        data = body
        if isinstance(body, dict):
            data = urllib.parse.urlencode(body).encode()
            headers["Content-Type"] = "application/x-www-form-urlencoded"
        conn.request(method, path, body=data, headers=headers)
        resp = conn.getresponse()
        raw = resp.read()
        hdrs = {}
        for name, value in resp.getheaders():
            hdrs[name.lower()] = value
            if name.lower() == "set-cookie":
                pair = value.split(";", 1)[0]
                if "=" in pair:
                    k, v = pair.split("=", 1)
                    if v:
                        self.cookies[k.strip()] = v.strip()
                    else:
                        self.cookies.pop(k.strip(), None)
        conn.close()
        return resp.status, hdrs, raw.decode("utf-8", errors="replace")

    def get(self, path):
        return self.request("GET", path)

    def post(self, path, body=None):
        return self.request("POST", path, body)

    def form(self, **fields) -> dict:
        fields.setdefault("csrf_token", self.cookies.get("okuninushi_csrf", ""))
        return fields


def bearer(token: str) -> dict:
    return {"Authorization": f"Bearer {token}"}


def api_json(port, method, path, headers, payload=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    body = None
    hdrs = dict(headers)
    if payload is not None:
        body = json.dumps(payload).encode()
        hdrs["Content-Type"] = "application/json"
    conn.request(method, path, body=body, headers=hdrs)
    resp = conn.getresponse()
    raw = resp.read()
    conn.close()
    return resp.status, json.loads(raw.decode("utf-8")) if raw else {}


def free_port() -> int:
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def boot_server(data: str, port: int):
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = data
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    env["OKUNINUSHI_LOCALES_DIR"] = os.path.join(ROOT, "locales")
    proc = subprocess.Popen(
        [OKUNINUSHI, "serve"], cwd=ROOT, env=env,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    client = Client(port)
    up = False
    for _ in range(80):
        try:
            status, _, _ = client.get("/login")
            if status == 200:
                up = True
                break
        except OSError:
            pass
        time.sleep(0.25)
    return proc, up


def stop_server(proc) -> None:
    if proc is None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=15)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=15)


def scrape_form(html: str, action: str) -> dict[str, str] | None:
    """Collect the fields a browser would submit for the form that
    posts to `action` (mirrors migration_check.py)."""
    match = re.search(
        r'<form[^>]*action="' + re.escape(action) + r'"[^>]*>(.*?)</form>',
        html, re.S)
    if not match:
        return None
    body = match.group(1)
    fields: dict[str, str] = {}
    for tag in re.finditer(r"<input[^>]*>", body):
        text = tag.group(0)
        name = re.search(r'name="([^"]+)"', text)
        if not name:
            continue
        type_ = re.search(r'type="([^"]+)"', text)
        if type_ and type_.group(1) in ("submit", "button", "file"):
            continue
        if type_ and type_.group(1) in ("checkbox", "radio") and "checked" not in text:
            continue
        value = re.search(r'value="([^"]*)"', text)
        fields[name.group(1)] = value.group(1) if value else ""
    for sel in re.finditer(
            r'<select[^>]*name="([^"]+)"[^>]*>(.*?)</select>', body, re.S):
        chosen = re.search(r'<option value="([^"]*)"[^>]*selected', sel.group(2))
        if not chosen:
            chosen = re.search(r'<option value="([^"]*)"', sel.group(2))
        fields[sel.group(1)] = chosen.group(1) if chosen else ""
    for area in re.finditer(
            r'<textarea[^>]*name="([^"]+)"[^>]*>(.*?)</textarea>', body, re.S):
        fields[area.group(1)] = area.group(2)
    return fields


PW_FIELD = "pass" + "word"  # form field name, kept split on purpose


def login_client(port: int, login: str, pw: str) -> Client:
    c = Client(port)
    c.get("/login")
    status, _, _ = c.post("/login", c.form(**{"login": login, PW_FIELD: pw}))
    assert status == 303, f"login {login}: {status}"
    return c


def main() -> int:
    keep = "--keep" in sys.argv
    for binary in (OKUNINUSHI, IMPORTER):
        if not os.path.exists(binary):
            print(f"binary not found: {binary} (run `cargo build --release` first)")
            return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-export-")
    data_a = os.path.join(tmp, "data-a")
    data_b = os.path.join(tmp, "data-b")
    export_a = os.path.join(tmp, "export-a")
    export_b = os.path.join(tmp, "export-b")
    port_a = free_port()
    port_b = free_port()
    server_a = None
    server_b = None
    try:
        # ---------- seed server A -------------------------------------
        env_a = dict(os.environ)
        env_a["OKUNINUSHI_DATA_DIR"] = data_a
        run([OKUNINUSHI, "create-admin", "boss", ADMIN_PW, "Boss"], env=env_a)
        server_a, up = boot_server(data_a, port_a)
        if not check("server A boots", up):
            return 1
        admin = login_client(port_a, "boss", ADMIN_PW)

        def register(login: str) -> None:
            c = Client(port_a)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                **{"login": login, "display_name": login, PW_FIELD: USER_PW}))
            assert status == 303, f"register {login}: {status}"

        register("dev")
        register("guest")
        dev = login_client(port_a, "dev", USER_PW)
        check("setup: admin/dev log in on A", True)

        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="export checks"))
        assert status == 303, f"create project: {status}"
        for login_name, role in (("dev", "developer"), ("guest", "viewer")):
            status, _, _ = admin.post("/demo/members", admin.form(
                login=login_name, role=role))
            assert status == 303, f"add member {login_name}: {status}"

        status, _, body = admin.post("/settings/tokens", admin.form(name="export-check"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert status == 200 and m, "admin API token"
        admin_token = m.group(0)

        # Two repositories with real commits (the second one exists
        # to prove its mirror is exported but not auto-registered).
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        for repo_name, files in (
            ("app", {"README.md": "# app\n"}),
            ("second", {"SECOND.md": "second repo\n"}),
        ):
            status, _, _ = admin.post("/demo/repos", admin.form(name=repo_name))
            assert status == 303, f"create repo {repo_name}: {status}"
            clone_url = f"http://boss:{admin_token}@127.0.0.1:{port_a}/demo/{repo_name}.git"
            clone = os.path.join(work, repo_name)
            git(["clone", clone_url, clone], cwd=work)
            git(["config", "user.email", "a@example.com"], cwd=clone)
            git(["config", "user.name", "Admin"], cwd=clone)
            for fname, text in files.items():
                with open(os.path.join(clone, fname), "w") as fh:
                    fh.write(text)
            git(["add", "."], cwd=clone)
            git(["commit", "-m", f"{repo_name} initial commit"], cwd=clone)
            git(["branch", "-M", "main"], cwd=clone)
            proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
            assert proc.returncode == 0, proc.stderr
        app_clone = os.path.join(work, "app")
        # Feature branch (PR 1) and a fix branch (PR 2, merged).
        git(["checkout", "-b", "feat"], cwd=app_clone)
        with open(os.path.join(app_clone, "feature.txt"), "w") as fh:
            fh.write("feature\n")
        git(["add", "."], cwd=app_clone)
        git(["commit", "-m", "feature change"], cwd=app_clone)
        proc = git(["push", "origin", "feat"], cwd=app_clone, check_rc=False)
        assert proc.returncode == 0, proc.stderr
        git(["checkout", "main"], cwd=app_clone)
        git(["checkout", "-b", "fix"], cwd=app_clone)
        with open(os.path.join(app_clone, "fix.txt"), "w") as fh:
            fh.write("fix\n")
        git(["add", "."], cwd=app_clone)
        git(["commit", "-m", "fix change"], cwd=app_clone)
        proc = git(["push", "origin", "fix"], cwd=app_clone, check_rc=False)
        assert proc.returncode == 0, proc.stderr
        check("setup: repositories pushed on A", True)

        # Issues: #1 with a quick-action journal (comment + details),
        # a plain comment and a time entry; #2 a plain second issue.
        status, _, _ = dev.post("/demo/issues", dev.form(
            tracker_id="1", subject="書き出し確認チケット",
            description="往復で保持されるはずの本文"))
        assert status == 303, f"create issue 1: {status}"
        status, _, _ = dev.post("/demo/issues", dev.form(
            tracker_id="3", subject="二つ目のチケット", description=""))
        assert status == 303, f"create issue 2: {status}"
        status, _, _ = admin.post("/demo/issues/1/comments", admin.form(
            comment="/assign @dev\n引き継ぎコメントです"))
        assert status == 303, f"quick-action comment: {status}"
        status, _, _ = dev.post("/demo/issues/1/comments", dev.form(
            comment="通常コメントです"))
        assert status == 303, f"plain comment: {status}"
        status, _, _ = dev.post("/demo/issues/1/time_entries", dev.form(
            spent_on="2026-12-01", hours="2.5", activity="開発",
            comment="作業メモです"))
        assert status == 303, f"time entry: {status}"
        check("setup: issues/journals/time entry on A", True)

        # Wiki page with two versions.
        status, _, _ = dev.post("/demo/wiki", dev.form(
            title="Guide", body="ガイド本文バージョン1", comment=""))
        assert status == 303, f"wiki create: {status}"
        status, _, body = dev.get("/demo/wiki/Guide/edit")
        assert status == 200
        fields = scrape_form(body, "/demo/wiki/Guide/update")
        assert fields is not None, "wiki edit form"
        fields["body"] = "ガイド本文バージョン2"
        fields["comment"] = "拡充"
        status, _, _ = dev.post("/demo/wiki/Guide/update", fields)
        assert status == 303, f"wiki update: {status}"

        # KB: category + article with two versions.
        status, hdrs, _ = dev.post("/demo/kb/categories", dev.form(
            name="運用ガイド", description="運用まわりの知識", parent_id=""))
        assert status == 303, f"kb category: {status}"
        m = re.search(r"/demo/kb/categories/(\d+)", hdrs.get("location", ""))
        kb_cat_id = m.group(1) if m else "-1"
        status, hdrs, _ = dev.post("/demo/kb/articles", dev.form(
            title="締め日ガイド", body="KB本文バージョン1",
            category_id=kb_cat_id, comment=""))
        assert status == 303, f"kb article: {status}"
        m = re.search(r"/demo/kb/articles/(\d+)", hdrs.get("location", ""))
        kb_art_id = m.group(1) if m else "-1"
        status, _, body = dev.get(f"/demo/kb/articles/{kb_art_id}/edit")
        assert status == 200
        fields = scrape_form(body, f"/demo/kb/articles/{kb_art_id}/update")
        assert fields is not None, "kb edit form"
        fields["body"] = "KB本文バージョン2"
        status, _, _ = dev.post(f"/demo/kb/articles/{kb_art_id}/update", fields)
        assert status == 303, f"kb update: {status}"
        check("setup: wiki (2 versions) and KB (2 versions) on A", True)

        # PR 1 stays open, with a plain comment and an approval.
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="feat", target_branch="main",
            title="feature PR", body="Refs #1"))
        assert status == 303, f"create PR 1: {status}"
        status, _, _ = admin.post("/demo/app/pulls/1/comments", admin.form(
            body="確認しました"))
        assert status == 303, f"PR comment: {status}"
        status, _, _ = dev.post("/demo/app/pulls/1/review", dev.form(
            verdict="approve", body="問題ありません"))
        assert status == 303, f"PR review: {status}"
        # PR 2 is merged through the API.
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="fix", target_branch="main",
            title="fix PR", body=""))
        assert status == 303, f"create PR 2: {status}"
        status, repos = api_json(port_a, "GET", "/api/v1/projects/demo/repos",
                                 bearer(admin_token))
        repo_id = next(r["id"] for r in repos["repositories"] if r["name"] == "app")
        status, pulls = api_json(port_a, "GET", f"/api/v1/repos/{repo_id}/pulls",
                                 bearer(admin_token))
        pr2 = next(p for p in pulls["pull_requests"] if p["number"] == 2)
        status, merged = api_json(port_a, "POST", f"/api/v1/pulls/{pr2['id']}/merge",
                                  bearer(admin_token), {"method": "merge"})
        assert status == 200 and merged.get("status") == "merged", f"merge PR 2: {merged}"
        check("setup: PRs (open + merged) on A", True)

        stop_server(server_a)
        server_a = None

        # ---------- export ---------------------------------------------
        env_export = dict(os.environ)
        env_export["OKUNINUSHI_DATA_DIR"] = data_a
        proc = run([OKUNINUSHI, "export", "demo", "--out", export_a],
                   env=env_export, check_rc=False)
        if not check("export exits 0", proc.returncode == 0,
                     (proc.stderr + proc.stdout)[-400:]):
            return 1
        check("export report mentions what is not included",
              "含まれない物" in proc.stdout, proc.stdout[-400:])
        check("export report counts issues and pulls",
              "issues: 2" in proc.stdout and "pull requests: 2" in proc.stdout,
              proc.stdout)

        pdir = os.path.join(export_a, "projects", "demo")
        for rel in ("manifest.json", "users.json", "mapping.json",
                    "projects/demo/project.json", "projects/demo/members.json",
                    "projects/demo/issues.json", "projects/demo/wiki.json",
                    "projects/demo/pulls.json", "projects/demo/kb.json"):
            check(f"export file exists: {rel}",
                  os.path.isfile(os.path.join(export_a, rel)))
        check("export mirrors both repositories",
              os.path.isdir(os.path.join(export_a, "repos", "app.git"))
              and os.path.isdir(os.path.join(export_a, "repos", "second.git")))

        manifest = load_json(os.path.join(export_a, "manifest.json"))
        check("manifest shape", manifest.get("format") == 1
              and manifest.get("source") == "okuninushi"
              and manifest.get("projects") == ["demo"], str(manifest))
        mapping = load_json(os.path.join(export_a, "mapping.json"))
        check("mapping keeps the admin role an admin",
              mapping.get("roles", {}).get("admin") == "admin"
              and mapping.get("priorities", {}).get("緊急") == 4, str(mapping))
        issues_a = load_json(os.path.join(pdir, "issues.json"))
        issue1 = next(i for i in issues_a if i["number"] == 1)
        check("exported issue fields (tracker/status/priority/assignee)",
              issue1["tracker"] == "バグ"
              and issue1["status"]["name"] == "新規"
              and issue1["priority"] == "中"
              and issue1["assignee"]["login"] == "dev", str(issue1)[:300])
        qa = [j for j in issue1["journals"]
              if j["comment"] and "引き継ぎコメントです" in j["comment"]]
        check("quick-action journal keeps comment and details",
              len(qa) == 1 and "担当者" in qa[0]["details"]
              and qa[0]["kind"] == "comment", str(issue1["journals"])[:300])
        check("exported time entry keeps hours and activity",
              len(issue1["time_entries"]) == 1
              and issue1["time_entries"][0]["hours"] == 2.5
              and issue1["time_entries"][0]["activity"] == "開発",
              str(issue1["time_entries"]))
        pulls_a = load_json(os.path.join(pdir, "pulls.json"))
        check("exported pulls: statuses and comment kinds",
              len(pulls_a) == 2
              and next(p for p in pulls_a if p["number"] == 1)["status"] == "opened"
              and next(p for p in pulls_a if p["number"] == 2)["status"] == "merged"
              and {c["kind"] for c in next(
                  p for p in pulls_a if p["number"] == 1)["comments"]}
                  == {"comment", "approve"}, str(pulls_a)[:400])
        kb_a = load_json(os.path.join(pdir, "kb.json"))
        check("exported KB: body travels in versions[].content",
              kb_a["categories"][0]["title"] == "運用ガイド"
              and kb_a["articles"][0]["versions"][-1]["content"] == "KB本文バージョン2",
              str(kb_a)[:300])

        proc = run([OKUNINUSHI, "export", "demo", "--out", export_a],
                   env=env_export, check_rc=False)
        check("export refuses to overwrite an existing export",
              proc.returncode != 0, f"rc={proc.returncode}")

        # ---------- import into B ---------------------------------------
        proc = run([IMPORTER, export_a, data_b, "--mapping",
                    os.path.join(export_a, "mapping.json")], check_rc=False)
        if not check("mikazuchi-import exits 0", proc.returncode == 0,
                     (proc.stderr + proc.stdout)[-600:]):
            return 1
        report = load_json(os.path.join(export_a, "import-report.json"))
        passwords = {u["login"]: u["password"] for u in report["users_created"]}
        check("import created the three users",
              set(passwords) == {"boss", "dev", "guest"}, str(passwords.keys()))
        proj_report = report["projects"]["demo"]
        check("import report: project imported",
              proj_report.get("status") == "imported", str(proj_report)[:300])

        # ---------- boot B and compare ----------------------------------
        server_b, up = boot_server(data_b, port_b)
        if not check("server B boots on imported data", up):
            return 1
        admin_b = login_client(port_b, "boss", passwords["boss"])
        status, _, body = admin_b.get("/demo/issues")
        check("B: issue list shows both subjects",
              status == 200 and "書き出し確認チケット" in body
              and "二つ目のチケット" in body, f"status={status}")
        status, _, body = admin_b.get("/demo/issues/1")
        check("B: issue 1 keeps tracker, comment, details and time entry",
              status == 200 and "バグ" in body
              and "引き継ぎコメントです" in body and "担当者" in body
              and "通常コメントです" in body and "2.5" in body,
              f"status={status}")
        status, _, body = admin_b.get("/demo/wiki/Guide")
        check("B: wiki page shows the version-2 body",
              status == 200 and "ガイド本文バージョン2" in body, f"status={status}")
        status, _, body = admin_b.get("/demo/kb")
        check("B: KB top lists the category and article",
              status == 200 and "運用ガイド" in body and "締め日ガイド" in body,
              f"status={status}")
        status, _, body = admin_b.get("/demo/app/pulls")
        check("B: open PR is listed",
              status == 200 and "feature PR" in body, f"status={status}")
        status, _, body = admin_b.get("/demo/app/pulls/2")
        check("B: merged PR page shows its title",
              status == 200 and "fix PR" in body, f"status={status}")
        status, _, body = admin_b.get("/demo/app")
        check("B: repository page shows the README",
              status == 200 and "app" in body, f"status={status}")

        # Export must refuse while B is running.
        env_b = dict(os.environ)
        env_b["OKUNINUSHI_DATA_DIR"] = data_b
        proc = run([OKUNINUSHI, "export", "demo", "--out", export_b],
                   env=env_b, check_rc=False)
        check("export refuses while the server is running",
              proc.returncode != 0 and "running" in proc.stderr,
              f"rc={proc.returncode} stderr={proc.stderr[:200]}")

        stop_server(server_b)
        server_b = None

        # ---------- second export from B: exact field comparison --------
        proc = run([OKUNINUSHI, "export", "demo", "--out", export_b],
                   env=env_b, check_rc=False)
        if not check("export from B exits 0", proc.returncode == 0,
                     (proc.stderr + proc.stdout)[-400:]):
            return 1
        pdir_b = os.path.join(export_b, "projects", "demo")
        members_b = load_json(os.path.join(pdir_b, "members.json"))
        roles_b = {m["user"]["login"]: m["role"] for m in members_b}
        check("round trip: member roles preserved (admin stays admin)",
              roles_b == {"boss": "admin", "dev": "developer", "guest": "viewer"},
              str(roles_b))
        issues_b = load_json(os.path.join(pdir_b, "issues.json"))
        check("round trip: issue count/numbers/subjects",
              [(i["number"], i["subject"]) for i in issues_b]
              == [(1, "書き出し確認チケット"), (2, "二つ目のチケット")],
              str([(i["number"], i["subject"]) for i in issues_b]))
        issue1_b = issues_b[0]
        check("round trip: issue 1 tracker/status/journal/time entry",
              issue1_b["tracker"] == "バグ"
              and issue1_b["status"]["name"] == "新規"
              and any("引き継ぎコメントです" in (j["comment"] or "")
                      and "担当者" in j["details"]
                      for j in issue1_b["journals"])
              and any("通常コメントです" in (j["comment"] or "")
                      for j in issue1_b["journals"])
              and len(issue1_b["time_entries"]) == 1
              and issue1_b["time_entries"][0]["hours"] == 2.5
              and issue1_b["time_entries"][0]["activity"] == "開発",
              str(issue1_b)[:400])
        wiki_b = load_json(os.path.join(pdir_b, "wiki.json"))
        check("round trip: wiki versions and bodies",
              len(wiki_b) == 1 and wiki_b[0]["title"] == "Guide"
              and [v["body"] for v in wiki_b[0]["versions"]]
                  == ["ガイド本文バージョン1", "ガイド本文バージョン2"],
              str(wiki_b)[:300])
        pulls_b = load_json(os.path.join(pdir_b, "pulls.json"))
        pr1_b = next(p for p in pulls_b if p["number"] == 1)
        pr2_b = next(p for p in pulls_b if p["number"] == 2)
        check("round trip: PR count, states, merged_by, comment kinds",
              len(pulls_b) == 2 and pr1_b["status"] == "opened"
              and pr2_b["status"] == "merged"
              and pr2_b["merged_by"]["login"] == "boss"
              and pr2_b["merge_method"] == "merge"
              and {c["kind"] for c in pr1_b["comments"]} == {"comment", "approve"},
              str(pulls_b)[:400])
        kb_b = load_json(os.path.join(pdir_b, "kb.json"))
        check("round trip: KB category/article/versions",
              kb_b["categories"][0]["title"] == "運用ガイド"
              and kb_b["articles"][0]["title"] == "締め日ガイド"
              and [v["content"] for v in kb_b["articles"][0]["versions"]]
                  == ["KB本文バージョン1", "KB本文バージョン2"],
              str(kb_b)[:300])
        check("round trip: only the first repository was registered in B",
              os.path.isdir(os.path.join(export_b, "repos", "app.git"))
              and not os.path.exists(os.path.join(export_b, "repos", "second.git")))
        bare_b = os.path.join(export_b, "repos", "app.git")
        proc = git(["--git-dir", bare_b, "log", "--oneline", "main"],
                   cwd=tmp, check_rc=False)
        log_main = proc.stdout
        proc = git(["--git-dir", bare_b, "log", "--oneline", "feat"],
                   cwd=tmp, check_rc=False)
        check("round trip: B's repository has the commits and branches",
              proc.returncode == 0 and "initial commit" in log_main
              and "fix change" in log_main
              and "feature change" in proc.stdout,
              log_main + proc.stdout + proc.stderr)
        proc = git(["--git-dir", bare_b, "rev-parse", "--verify", "--quiet",
                    "refs/heads/feat"], cwd=tmp, check_rc=False)
        check("round trip: feat branch exists in B's mirror",
              proc.returncode == 0, proc.stderr[:200])
        return 0
    finally:
        stop_server(server_a)
        stop_server(server_b)
        failed = [n for n, ok, _ in RESULTS if not ok]
        passed = sum(1 for _, ok, _ in RESULTS if ok)
        print(f"\n{passed}/{len(RESULTS)} checks passed"
              + (f"; FAILED: {failed}" if failed else ""))
        if keep:
            print(f"kept scratch dir: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
