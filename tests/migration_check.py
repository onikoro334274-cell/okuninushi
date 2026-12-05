#!/usr/bin/env python3
"""Migration smoke test: fixture export -> mikazuchi-import -> boot okuninushi.

Builds a Redmine-flavoured export (the KB part is produced by the real
fetch_redmine_kb.py from the recorded pg_dump fixture), imports it with
mikazuchi-import into a throwaway data directory, boots the real okuninushi
server on the imported data, signs in as an imported user with the
one-time password from the import report, and checks that the project,
its issues and its wiki are visible on the rendered pages.

Prerequisites (built by tests/run_all.sh / the migration suite):
    cargo build --release                      (okuninushi)
    (cd mikazuchi && cargo build --release)   (mikazuchi-import)

Standard library only.  Exit code 0 = all checks passed.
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
import time
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OKUNINUSHI = os.path.join(ROOT, "target", "release", "okuninushi")
IMPORTER = os.path.join(ROOT, "mikazuchi", "target", "release", "mikazuchi-import")
KB_FETCH = os.path.join(ROOT, "migration", "fetch_redmine_kb.py")
WT_FETCH = os.path.join(ROOT, "migration", "fetch_redmine_wt.py")
KB_FIXTURE = os.path.join(ROOT, "migration", "tests", "fixtures", "kb_pg.sql")

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def write_json(path: str, data) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as fh:
        json.dump(data, fh, ensure_ascii=False, indent=1)


def git(args: list[str], cwd: str) -> None:
    subprocess.run(["git"] + args, cwd=cwd, check=True, capture_output=True, text=True)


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
        return resp.status, raw.decode("utf-8", errors="replace")

    def get(self, path):
        return self.request("GET", path)

    def post_form(self, path, fields):
        fields = dict(fields)
        fields.setdefault("csrf_token", self.cookies.get("okuninushi_csrf", ""))
        return self.request("POST", path, fields)


def free_port() -> int:
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def scrape_form(html: str, action: str) -> dict[str, str] | None:
    """Collect the fields a browser would submit for the form that
    posts to `action` (inputs, selects with their selected option,
    textareas)."""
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


def status_options(html: str, action: str) -> dict[str, str]:
    """Map status name -> id from the status select of the form that
    posts to `action`.  The select only offers the current status plus
    the transitions the workflow allows, so a missing name means the
    transition is not permitted."""
    match = re.search(
        r'<form[^>]*action="' + re.escape(action) + r'"[^>]*>(.*?)</form>',
        html, re.S)
    if not match:
        return {}
    sel = re.search(r'<select[^>]*name="status_id"[^>]*>(.*?)</select>',
                    match.group(1), re.S)
    if not sel:
        return {}
    return {name: value for value, name in
            re.findall(r'<option value="(\d+)"[^>]*>([^<]+)</option>',
                       sel.group(1))}


def boot_server(data: str, port: int):
    """Start okuninushi on `data`; returns (proc, client, up)."""
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = data
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    env["OKUNINUSHI_LOCALES_DIR"] = os.path.join(ROOT, "locales")
    proc = subprocess.Popen(
        [OKUNINUSHI], cwd=ROOT, env=env,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    client = Client(port)
    up = False
    for _ in range(60):
        try:
            status, _ = client.get("/login")
            if status == 200:
                up = True
                break
        except OSError:
            pass
        time.sleep(0.25)
    return proc, client, up


def build_export(base: str) -> str:
    export = os.path.join(base, "export")
    carol = {"id": 3, "login": "carol", "name": "Carol C"}
    dave = {"id": 4, "login": "dave", "name": "Dave D"}
    write_json(os.path.join(export, "manifest.json"),
               {"format": 1, "source": "redmine", "projects": ["demo"]})
    write_json(os.path.join(export, "users.json"), [
        {**carol, "email": "carol@example.com"},
        {**dave, "email": "dave@example.com"},
    ])
    pdir = os.path.join(export, "projects", "demo")
    write_json(os.path.join(pdir, "project.json"), {
        "key": "demo", "name": "Demo", "description": "Demo project",
        "owner": carol, "created_at": "2024-01-05T08:00:00Z",
        "repo": {"name": "demo", "mirror": "repos/demo.git"},
    })
    write_json(os.path.join(pdir, "members.json"), [
        {"user": carol, "role": "Manager"},
        {"user": dave, "role": "Developer"},
    ])
    write_json(os.path.join(pdir, "issues.json"), [
        {
            "number": 11, "subject": "Installer crashes",
            "description": "Crash on start.", "tracker": "Bug",
            "status": {"name": "In Progress", "closed": False},
            "priority": "High", "labels": [], "author": carol, "assignee": dave,
            "parent_number": None, "start_date": "2024-02-01",
            "due_date": "2024-02-10", "estimated_hours": 4.5, "done_ratio": 30,
            "created_at": "2024-02-01T09:00:00Z", "updated_at": "2024-02-03T09:00:00Z",
            "journals": [
                {"kind": "comment", "user": dave, "comment": "Looking into it.",
                 "details": "", "created_at": "2024-02-01T10:00:00Z"},
            ],
            "time_entries": [
                {"user": dave, "spent_on": "2024-02-01", "hours": 2.5,
                 "activity": "Development", "comment": "Initial investigation",
                 "created_at": "2024-02-01T18:00:00Z"},
            ],
        },
        {
            "number": 12, "subject": "Sub task", "description": "",
            "tracker": "Task", "status": {"name": "New", "closed": False},
            "priority": "Normal", "labels": [], "author": dave, "assignee": None,
            "parent_number": 11, "start_date": None, "due_date": None,
            "estimated_hours": None, "done_ratio": 0,
            "created_at": "2024-02-02T09:00:00Z", "updated_at": "2024-02-02T09:00:00Z",
            "journals": [], "time_entries": [],
        },
        {
            # Mapped by the test's overlay mapping to the tracker 機能,
            # which the import has to create. Check that the new tracker
            # receives status transitions so that its issues can move
            # out of 新規.
            "number": 13, "subject": "Add dark mode", "description": "",
            "tracker": "Feature Request", "status": {"name": "New", "closed": False},
            "priority": "Normal", "labels": [], "author": carol, "assignee": None,
            "parent_number": None, "start_date": None, "due_date": None,
            "estimated_hours": None, "done_ratio": 0,
            "created_at": "2024-02-02T12:00:00Z", "updated_at": "2024-02-02T12:00:00Z",
            "journals": [], "time_entries": [],
        },
    ])
    write_json(os.path.join(pdir, "wiki.json"), [
        {"title": "Guide", "parent_title": None, "versions": [
            {"version": 1, "body": "First draft of the guide.", "author": carol,
             "comment": "", "created_at": "2024-02-01T09:00:00Z"},
            {"version": 2, "body": "Second version of the guide.", "author": carol,
             "comment": "Expanded", "created_at": "2024-02-05T09:00:00Z"},
        ]},
    ])
    write_json(os.path.join(pdir, "pulls.json"), [])

    # The KB part comes from the real extractor over the recorded dump.
    proc = subprocess.run(
        [sys.executable, KB_FETCH, "--out", export, "--dump", KB_FIXTURE],
        capture_output=True, text=True,
    )
    assert proc.returncode == 0, proc.stderr

    # The work_time preservation (same dump) carries one active
    # wt_holidays row (2024-02-03) for the importer to pick up.
    proc = subprocess.run(
        [sys.executable, WT_FETCH, "--out", export, "--dump", KB_FIXTURE],
        capture_output=True, text=True,
    )
    assert proc.returncode == 0, proc.stderr

    # A real git repository, mirrored into the export.
    work = os.path.join(base, "work")
    os.makedirs(work)
    git(["init", "-b", "main"], work)
    with open(os.path.join(work, "README.md"), "w") as fh:
        fh.write("# demo\n")
    git(["add", "."], work)
    git(["-c", "user.email=t@example.com", "-c", "user.name=T", "commit", "-m", "initial"], work)
    git(["branch", "fix-login"], work)
    mirror_parent = os.path.join(export, "repos")
    os.makedirs(mirror_parent)
    git(["clone", "--mirror", work, os.path.join(mirror_parent, "demo.git")], base)
    return export


SVN_FETCH = os.path.join(ROOT, "migration", "fetch_svn.py")


def svn_smoke(base: str) -> None:
    """SVN end-to-end: svnadmin fixture -> fetch_svn.py -> import -> boot.

    Verifies that a converted Subversion repository (branch + tag +
    .gitkeep-preserved empty directories) is registered by
    mikazuchi-import and browsable on the real server.  Skipped when the
    svn tools are not installed.
    """
    def svn(*argv, cwd=None):
        subprocess.run(["svn"] + list(argv), cwd=cwd, check=True,
                       capture_output=True, text=True)

    src = os.path.join(base, "svn-src")
    os.makedirs(src)
    repo = os.path.join(src, "repo")
    subprocess.run(["svnadmin", "create", repo], check=True, capture_output=True)
    url = "file://" + repo
    wc = os.path.join(src, "wc")
    svn("checkout", "-q", url, wc)
    for d in ("trunk", "branches", "tags"):
        svn("mkdir", "-q", d, cwd=wc)
    with open(os.path.join(wc, "trunk", "README.md"), "w") as fh:
        fh.write("hello\n")
    svn("add", "-q", "trunk/README.md", cwd=wc)
    svn("mkdir", "-q", "trunk/emptydir", cwd=wc)
    svn("commit", "-q", "-m", "r1 initial", "--username", "alice", cwd=wc)
    svn("copy", "-q", "trunk", "branches/feature-x", cwd=wc)
    svn("commit", "-q", "-m", "r2 branch", "--username", "alice", cwd=wc)
    svn("copy", "-q", f"{url}/trunk", f"{url}/tags/v1.0", "-m", "r3 tag",
        "--username", "alice")
    authors = os.path.join(src, "authors.txt")
    with open(authors, "w") as fh:
        fh.write("alice = Alice A <alice@example.com>\n")

    export = os.path.join(base, "svn-export")
    proc = subprocess.run(
        [sys.executable, SVN_FETCH, "--out", export, "--project", "svn-demo",
         "--url", url, "--authors", authors],
        capture_output=True, text=True,
    )
    check("svn smoke: fetch exits 0", proc.returncode == 0,
          (proc.stderr + proc.stdout)[-400:])
    if proc.returncode != 0:
        return
    data = os.path.join(base, "svn-data")
    proc = subprocess.run([IMPORTER, export, data], capture_output=True, text=True)
    check("svn smoke: import exits 0", proc.returncode == 0, proc.stderr[-400:])
    if proc.returncode != 0:
        return
    with open(os.path.join(export, "import-report.json"), encoding="utf-8") as fh:
        report = json.load(fh)
    proj = report["projects"]["svn-demo"]
    check("svn smoke: repo registered", proj["status"] == "imported"
          and proj["repo"] == "svn-demo", str(proj))
    passwords = {u["login"]: u["password"] for u in report["users_created"]}
    check("svn smoke: author became a user", "alice" in passwords)

    port = free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = data
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    env["OKUNINUSHI_LOCALES_DIR"] = os.path.join(ROOT, "locales")
    server = subprocess.Popen(
        [OKUNINUSHI], cwd=ROOT, env=env,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        client = Client(port)
        up = False
        for _ in range(60):
            try:
                status, _ = client.get("/login")
                if status == 200:
                    up = True
                    break
            except OSError:
                pass
            time.sleep(0.25)
        check("svn smoke: server boots", up)
        if not up:
            return
        status, _ = client.post_form(
            "/login", {"login": "alice", "password": passwords["alice"]})
        check("svn smoke: imported user can sign in", status in (200, 303),
              f"status {status}")
        status, body = client.get("/svn-demo/svn-demo")
        check("svn smoke: repository page shows files",
              status == 200 and "README.md" in body)
        check("svn smoke: .gitkeep directory visible",
              "emptydir" in body)
        status, body = client.get("/svn-demo/svn-demo/branches")
        check("svn smoke: converted branch listed",
              status == 200 and "feature-x" in body)
    finally:
        server.terminate()
        try:
            server.wait(timeout=5)
        except subprocess.TimeoutExpired:
            server.kill()


def main() -> int:
    if not os.path.exists(OKUNINUSHI) or not os.path.exists(IMPORTER):
        print("binaries missing; build okuninushi and mikazuchi-import first")
        return 1
    base = tempfile.mkdtemp(prefix="okuninushi-migration-smoke-")
    server = None
    try:
        export = build_export(base)
        data = os.path.join(base, "data")
        # Overlay mapping: the fixture's "Feature Request" tracker
        # becomes 機能, a tracker the import has to create.
        mapping = os.path.join(base, "mapping.json")
        write_json(mapping, {"trackers": {"Feature Request": "機能"}})
        proc = subprocess.run([IMPORTER, export, data, "--mapping", mapping],
                              capture_output=True, text=True)
        check("import exits 0", proc.returncode == 0, proc.stderr[-400:])
        with open(os.path.join(export, "import-report.json"), encoding="utf-8") as fh:
            report = json.load(fh)
        check("report: project imported",
              report["projects"]["demo"]["status"] == "imported")
        kb_report = report["projects"]["demo"].get("kb", {})
        check("report: KB imported",
              kb_report.get("status") == "imported"
              and kb_report.get("categories") == 2
              and kb_report.get("articles") == 2
              and kb_report.get("versions") == 3,
              str(kb_report))
        wt_holidays = report.get("work_time", {}).get("holidays", {})
        check("report: wt_holidays imported",
              wt_holidays.get("status") == "imported"
              and wt_holidays.get("imported") == 1,
              str(wt_holidays))
        wt_memos = report.get("work_time", {}).get("daily_memos", {})
        check("report: wt_daily_memos imported",
              wt_memos.get("status") == "imported"
              and wt_memos.get("imported") == 1,
              str(wt_memos))
        passwords = {u["login"]: u["password"] for u in report["users_created"]}
        check("report: two users created", set(passwords) == {"carol", "dave"})

        port = free_port()
        env = dict(os.environ)
        env["OKUNINUSHI_DATA_DIR"] = data
        env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
        env["OKUNINUSHI_LOCALES_DIR"] = os.path.join(ROOT, "locales")
        server = subprocess.Popen(
            [OKUNINUSHI], cwd=ROOT, env=env,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        client = Client(port)
        up = False
        for _ in range(60):
            try:
                status, _ = client.get("/login")
                if status == 200:
                    up = True
                    break
            except OSError:
                pass
            time.sleep(0.25)
        check("server boots on imported data", up)
        if not up:
            raise SystemExit(1)

        status, _ = client.post_form("/login", {"login": "carol", "password": passwords["carol"]})
        check("imported user can sign in", status in (200, 303), f"status {status}")
        status, body = client.get("/")
        check("dashboard lists the project", status == 200 and "Demo" in body)
        status, body = client.get("/demo")
        check("project page shows recent issue", status == 200 and "Installer crashes" in body)
        status, body = client.get("/demo/issues")
        check("issue list shows both issues",
              status == 200 and "Installer crashes" in body and "Sub task" in body)
        status, body = client.get("/demo/issues/11")
        check("issue detail shows journal comment",
              status == 200 and "Looking into it." in body)
        check("issue detail shows time entry",
              "Initial investigation" in body)

        # Workflow regression: issue 13 sits on the tracker
        # 機能, created by this import.  Before the fix the tracker
        # had no transitions at all, so 進行中 was not even offered
        # and every status change was rejected by the workflow.
        wf_action = "/demo/issues/13/update"
        status, body = client.get("/demo/issues/13")
        check("imported issue on the import-created tracker is shown",
              status == 200 and "Add dark mode" in body)
        options = status_options(body, wf_action)
        check("import-created tracker offers 新規 -> 進行中",
              "進行中" in options, str(options))
        form = scrape_form(body, wf_action)
        if form is not None and "進行中" in options:
            form["status_id"] = options["進行中"]
            status, _ = client.post_form("/demo/issues/13/update", form)
            check("status change on the import-created tracker succeeds",
                  status == 303, f"status {status}")
            status, body = client.get("/demo/issues/13")
            options = status_options(body, wf_action)
            check("moved issue offers 進行中 -> レビュー中",
                  "レビュー中" in options, str(options))
        status, body = client.get("/demo/wiki")
        check("wiki index shows the page", status == 200 and "Guide" in body)
        status, body = client.get("/demo/wiki/Guide")
        check("wiki page shows current version body",
              status == 200 and "Second version of the guide." in body)
        status, body = client.get("/demo/demo")
        check("repository page shows files", status == 200 and "README.md" in body)
        status, body = client.get("/demo/kb")
        check("KB top shows category and article",
              status == 200 and "Guides" in body and "How to install" in body)
        match = re.search(r"/demo/kb/articles/(\d+)", body)
        check("KB article link present", match is not None)
        if match:
            status, body = client.get(f"/demo/kb/articles/{match.group(1)}")
            check("KB article shows current body",
                  status == 200 and "Full install body." in body)

        if shutil.which("svnadmin") and shutil.which("svn"):
            svn_smoke(base)
        else:
            print("svn tools not available; SVN smoke skipped")
        status, body = client.get("/demo/time_entries/sheet?month=2024-02")
        check("imported wt_holidays colours the timesheet",
              status == 200 and 'class="num hol"' in body
              and "sheet-legend" in body and "2/3" in body)
        check("timesheet details show the imported entry comment and daily memo",
              status == 200 and "Initial investigation" in body
              and "Worked on the installer" in body)
        status, body = client.get("/demo/time_entries/sheet.csv?month=2024-02")
        check("timesheet CSV carries the comment and the daily memo",
              status == 200 and body.startswith("\ufeff")
              and "Initial investigation" in body
              and "Worked on the installer" in body)

        # Rescue path: put the import-created tracker into
        # the state pre-fix imports left behind -- no transitions at
        # all -- by clearing its matrix in the workflow admin UI, then
        # re-run the import.  The project itself is skipped (--force),
        # but the importer must top the tracker back up with the
        # standard transitions.
        status, body = client.get("/demo/workflow")
        match = re.search(
            r'<h3>機能</h3><form[^>]*action="/demo/workflow/trackers/(\d+)/transitions"',
            body)
        check("workflow page lists the import-created tracker",
              match is not None)
        if match:
            tracker_id = match.group(1)
            status, _ = client.post_form(
                f"/demo/workflow/trackers/{tracker_id}/transitions", {})
            check("clearing the tracker's transitions succeeds",
                  status == 303, f"status {status}")
            status, body = client.get("/demo/issues/13")
            options = status_options(body, wf_action)
            check("cleared tracker offers no way forward",
                  "レビュー中" not in options and "完了" not in options,
                  str(options))
            server.terminate()
            server.wait(timeout=5)
            server = None
            proc = subprocess.run(
                [IMPORTER, export, data, "--mapping", mapping, "--force"],
                capture_output=True, text=True)
            check("rescue re-import exits 0", proc.returncode == 0,
                  proc.stderr[-400:])
            server, client, up = boot_server(data, port)
            check("server reboots after the rescue import", up)
            status, _ = client.post_form(
                "/login", {"login": "carol", "password": passwords["carol"]})
            check("sign-in still works after the rescue import",
                  status in (200, 303), f"status {status}")
            status, body = client.get("/demo/issues/13")
            options = status_options(body, wf_action)
            check("rescued tracker offers 進行中 -> レビュー中 again",
                  "レビュー中" in options, str(options))
            form = scrape_form(body, wf_action)
            if form is not None and "レビュー中" in options:
                form["status_id"] = options["レビュー中"]
                status, _ = client.post_form("/demo/issues/13/update", form)
                check("status change works after the rescue",
                      status == 303, f"status {status}")

        # Incremental import: a second
        # export that adds one journal and one time entry to the
        # existing issue 11, a brand-new issue 14, a new wiki page
        # and a merged PR must merge append-only into the project
        # imported above -- and running it again must change nothing.
        server.terminate()
        server.wait(timeout=5)
        server = None
        export2 = os.path.join(base, "export2")
        shutil.copytree(export, export2)
        pdir2 = os.path.join(export2, "projects", "demo")
        carol_ref = {"id": 3, "login": "carol", "name": "Carol C"}
        dave_ref = {"id": 4, "login": "dave", "name": "Dave D"}
        with open(os.path.join(pdir2, "issues.json"), encoding="utf-8") as fh:
            issues2 = json.load(fh)
        issues2[0]["journals"].append(
            {"kind": "comment", "user": dave_ref, "comment": "Follow-up note.",
             "details": "", "created_at": "2024-02-04T10:00:00Z"})
        issues2[0]["time_entries"].append(
            {"user": carol_ref, "spent_on": "2024-02-04", "hours": 1.5,
             "activity": "Design", "comment": "Follow-up work",
             "created_at": "2024-02-04T18:00:00Z"})
        issues2.append({
            "number": 14, "subject": "New follow-up issue", "description": "",
            "tracker": "Bug", "status": {"name": "New", "closed": False},
            "priority": "Normal", "labels": [], "author": carol_ref,
            "assignee": None, "parent_number": None, "start_date": None,
            "due_date": None, "estimated_hours": None, "done_ratio": 0,
            "created_at": "2024-02-06T09:00:00Z",
            "updated_at": "2024-02-06T09:00:00Z",
            "journals": [
                {"kind": "comment", "user": carol_ref,
                 "comment": "First note on the new issue.", "details": "",
                 "created_at": "2024-02-06T09:30:00Z"},
            ],
            "time_entries": [],
        })
        write_json(os.path.join(pdir2, "issues.json"), issues2)
        with open(os.path.join(pdir2, "wiki.json"), encoding="utf-8") as fh:
            wiki2 = json.load(fh)
        wiki2.append({"title": "Changelog", "parent_title": None, "versions": [
            {"version": 1, "body": "Changes so far.", "author": carol_ref,
             "comment": "", "created_at": "2024-02-06T09:00:00Z"},
        ]})
        write_json(os.path.join(pdir2, "wiki.json"), wiki2)
        write_json(os.path.join(pdir2, "pulls.json"), [{
            "number": 7, "title": "Fix the login crash", "body": "",
            "source_branch": "fix-login", "target_branch": "main",
            "status": "merged", "author": dave_ref, "merged_by": carol_ref,
            "merged_at": "2024-02-03T12:00:00Z", "merge_method": "merge",
            "created_at": "2024-02-03T09:00:00Z",
            "updated_at": "2024-02-03T12:00:00Z", "comments": [],
        }])
        proc = subprocess.run(
            [IMPORTER, export2, data, "--mapping", mapping, "--incremental"],
            capture_output=True, text=True)
        check("incremental import exits 0", proc.returncode == 0,
              proc.stderr[-400:])
        with open(os.path.join(export2, "import-report.json"), encoding="utf-8") as fh:
            report2 = json.load(fh)
        demo2 = report2["projects"]["demo"]
        check("incremental: project merged in incremental mode",
              demo2.get("mode") == "incremental"
              and demo2.get("status") == "imported", str(demo2)[:300])
        check("incremental: only the new issue is added",
              demo2.get("issues") == 1 and demo2.get("issues_existing") == 3,
              str(demo2)[:300])
        check("incremental: journal and time entry appended to issue 11",
              demo2.get("journals_appended") == 1
              and demo2.get("time_entries_appended") == 1,
              str(demo2)[:300])
        check("incremental: new wiki page added, merged PR recorded",
              demo2.get("wiki_pages") == 1 and demo2.get("pull_requests") == 1,
              str(demo2)[:300])
        kb2 = demo2.get("kb", {})
        check("incremental: KB articles already present are left alone",
              kb2.get("articles") == 0 and kb2.get("articles_existing") == 2,
              str(kb2))
        check("incremental: no new users created",
              report2["users_created_count"] == 0)
        # Idempotency: the very same export again must change nothing.
        proc = subprocess.run(
            [IMPORTER, export2, data, "--mapping", mapping, "--incremental"],
            capture_output=True, text=True)
        check("incremental re-run exits 0", proc.returncode == 0,
              proc.stderr[-400:])
        with open(os.path.join(export2, "import-report.json"), encoding="utf-8") as fh:
            report3 = json.load(fh)
        demo3 = report3["projects"]["demo"]
        check("incremental re-run adds nothing",
              demo3.get("issues") == 0 and demo3.get("issues_existing") == 4
              and demo3.get("journals_appended") == 0
              and demo3.get("time_entries_appended") == 0
              and demo3.get("wiki_pages") == 0
              and demo3.get("pull_requests") == 0
              and demo3.get("pull_requests_existing") == 1,
              str(demo3)[:300])
        server, client, up = boot_server(data, port)
        check("server reboots after the incremental imports", up)
        status, _ = client.post_form(
            "/login", {"login": "carol", "password": passwords["carol"]})
        check("sign-in still works after the incremental imports",
              status in (200, 303), f"status {status}")
        status, body = client.get("/demo/issues/11")
        check("appended journal shows on the existing issue",
              status == 200 and "Follow-up note." in body)
        check("appended time entry shows on the existing issue",
              "Follow-up work" in body)
        status, body = client.get("/demo/issues")
        check("the new issue is listed",
              status == 200 and "New follow-up issue" in body)
        status, body = client.get("/demo/wiki/Changelog")
        check("the new wiki page shows",
              status == 200 and "Changes so far." in body)
        status, body = client.get("/demo/demo/pulls?status=merged")
        check("the merged PR is listed once",
              status == 200 and body.count("Fix the login crash") >= 1)

        # Opt-in sync propagation. Local
        # edits are made FIRST (issues 12 and 14, through the real
        # UI), then the server is stopped and three more exports are
        # run: one that adds a fresh issue 15, and one (export3)
        # that changes issue 11 at the source only, renames issue
        # 12 at the source, and deletes issues 13..15 at the source.
        def local_edit_subject(number: int, subject: str) -> None:
            status, body = client.get(f"/demo/issues/{number}")
            assert status == 200, f"issue {number} page: {status}"
            form = scrape_form(body, f"/demo/issues/{number}/update")
            assert form is not None, f"no update form for issue {number}"
            form["subject"] = subject
            status, _ = client.post_form(f"/demo/issues/{number}/update", form)
            assert status == 303, f"local edit of issue {number}: {status}"

        local_edit_subject(12, "Sub task (local edit)")
        local_edit_subject(14, "New follow-up issue (local edit)")
        status, body = client.get("/demo/issues/12")
        check("sync setup: local edit of issue 12 is in place",
              status == 200 and "Sub task (local edit)" in body)
        server.terminate()
        server.wait(timeout=5)
        server = None

        def run_import(export_dir: str, *flags: str) -> dict:
            proc = subprocess.run(
                [IMPORTER, export_dir, data, "--mapping", mapping, *flags],
                capture_output=True, text=True)
            assert proc.returncode == 0, proc.stderr[-400:]
            with open(os.path.join(export_dir, "import-report.json"),
                      encoding="utf-8") as fh:
                return json.load(fh)["projects"]["demo"]

        check("sync setup: the import baseline file exists",
              os.path.exists(os.path.join(data, "migration-sync", "demo.json")))
        # A fresh issue 15 arrives by plain incremental import; it
        # is never touched locally, so its later source-side
        # deletion must propagate cleanly.
        export_mid = os.path.join(base, "export_mid")
        shutil.copytree(export2, export_mid)
        pdir_mid = os.path.join(export_mid, "projects", "demo")
        with open(os.path.join(pdir_mid, "issues.json"), encoding="utf-8") as fh:
            issues_mid = json.load(fh)
        issues_mid.append({
            "number": 15, "subject": "Doomed issue", "description": "",
            "tracker": "Bug", "status": {"name": "New", "closed": False},
            "priority": "Normal", "labels": [], "author": carol_ref,
            "assignee": None, "parent_number": None, "start_date": None,
            "due_date": None, "estimated_hours": None, "done_ratio": 0,
            "created_at": "2024-02-08T09:00:00Z",
            "updated_at": "2024-02-08T09:00:00Z",
            "journals": [], "time_entries": [],
        })
        write_json(os.path.join(pdir_mid, "issues.json"), issues_mid)
        demo_mid = run_import(export_mid, "--incremental")
        check("sync setup: issue 15 added by a plain incremental run",
              demo_mid.get("issues") == 1, str(demo_mid)[:300])

        export3 = os.path.join(base, "export3")
        shutil.copytree(export2, export3)
        pdir3 = os.path.join(export3, "projects", "demo")
        with open(os.path.join(pdir3, "issues.json"), encoding="utf-8") as fh:
            issues3 = json.load(fh)
        by_number = {i["number"]: i for i in issues3}
        by_number[11]["subject"] = "Installer crashes on startup"
        by_number[11]["description"] = "Crash on start (updated)."
        by_number[11]["updated_at"] = "2024-02-07T09:00:00Z"
        by_number[11]["journals"][0]["comment"] = "Looking into it (updated)."
        by_number[11]["time_entries"][0]["comment"] = \
            "Initial investigation (revised)"
        by_number[12]["subject"] = "Sub task renamed at source"
        issues3 = [i for i in issues3 if i["number"] not in (13, 14, 15)]
        write_json(os.path.join(pdir3, "issues.json"), issues3)

        # Default stays safe: without the sync flags, nothing is
        # updated or deleted, however the export changed. (This
        # variant carries the subject changes and the deletions
        # but NOT the journal/time-entry edits: under the
        # fingerprint rule an edited note is simply a new note, so
        # the append-only run would legitimately append it — the
        # in-place update path is what the sync run below tests.)
        export_plain = os.path.join(base, "export_plain")
        shutil.copytree(export2, export_plain)
        pdir_plain = os.path.join(export_plain, "projects", "demo")
        with open(os.path.join(pdir_plain, "issues.json"),
                  encoding="utf-8") as fh:
            issues_plain = json.load(fh)
        by_number_plain = {i["number"]: i for i in issues_plain}
        by_number_plain[11]["subject"] = "Installer crashes on startup"
        by_number_plain[12]["subject"] = "Sub task renamed at source"
        issues_plain = [i for i in issues_plain
                        if i["number"] not in (13, 14, 15)]
        write_json(os.path.join(pdir_plain, "issues.json"), issues_plain)
        demo_plain = run_import(export_plain, "--incremental")
        check("sync: plain --incremental still updates and deletes nothing",
              demo_plain.get("issues_updated") == 0
              and demo_plain.get("issues_deleted") == 0
              and demo_plain.get("journals_appended") == 0
              and demo_plain.get("time_entries_appended") == 0
              and demo_plain.get("sync_conflicts") == [],
              str(demo_plain)[:300])
        # With the flags: (a) source-only changes land, (b) the
        # locally edited issue 12 is a conflict and stays local,
        # (c) untouched issue 15 is deleted, (d) locally edited
        # issue 14 survives its source-side deletion as a conflict.
        demo_sync = run_import(export3, "--incremental",
                               "--sync-updates", "--sync-deletes")
        check("sync (a): source-only issue change is propagated",
              demo_sync.get("issues_updated") == 1, str(demo_sync)[:300])
        check("sync (a): source-only journal and time entry edits land",
              demo_sync.get("journals_updated") == 1
              and demo_sync.get("time_entries_updated") == 1,
              str(demo_sync)[:300])
        check("sync (c): untouched issue deleted at the source is deleted",
              demo_sync.get("issues_deleted") == 1, str(demo_sync)[:300])
        conflict_keys = {(c["kind"], c["key"])
                         for c in demo_sync.get("sync_conflicts", [])}
        check("sync (b)+(d): locally edited rows are reported as conflicts",
              ("issue", "12") in conflict_keys
              and ("issue", "14") in conflict_keys,
              str(conflict_keys))
        # (e) Idempotency: the same export again changes nothing
        # (unresolved conflicts are simply reported again).
        demo_sync2 = run_import(export3, "--incremental",
                                "--sync-updates", "--sync-deletes")
        check("sync (e): re-running the same sync changes nothing",
              demo_sync2.get("issues_updated") == 0
              and demo_sync2.get("journals_updated") == 0
              and demo_sync2.get("time_entries_updated") == 0
              and demo_sync2.get("issues_deleted") == 0,
              str(demo_sync2)[:300])
        server, client, up = boot_server(data, port)
        check("server reboots after the sync imports", up)
        status, _ = client.post_form(
            "/login", {"login": "carol", "password": passwords["carol"]})
        check("sign-in still works after the sync imports",
              status in (200, 303), f"status {status}")
        status, body = client.get("/demo/issues/11")
        check("sync (a): issue 11 shows the source-side subject",
              status == 200 and "Installer crashes on startup" in body)
        check("sync (a): issue 11 shows the updated journal and time entry",
              "Looking into it (updated)." in body
              and "Initial investigation (revised)" in body)
        status, body = client.get("/demo/issues/12")
        check("sync (b): issue 12 keeps the local subject",
              status == 200 and "Sub task (local edit)" in body
              and "Sub task renamed at source" not in body)
        status, body = client.get("/demo/issues/14")
        check("sync (d): issue 14 survives with its local subject",
              status == 200 and "New follow-up issue (local edit)" in body)
        status, _ = client.get("/demo/issues/15")
        check("sync (c): issue 15 is gone", status == 404,
              f"status {status}")
        status, body = client.get("/demo/issues")
        check("sync: the issue list reflects updates, conflicts, deletion",
              status == 200 and "Installer crashes on startup" in body
              and "Doomed issue" not in body
              and "Add dark mode" in body)

        # Every password issued across all the runs
        # above is collected in ONE file in the data directory.
        pw_path = os.path.join(data, "initial-passwords.json")
        with open(pw_path, encoding="utf-8") as fh:
            pw_entries = json.load(fh)
        pw_map = {e["login"]: e["password"] for e in pw_entries}
        check("#24 initial passwords are aggregated into one file",
              pw_map == passwords, str(sorted(pw_map)))
        if os.name == "posix":
            mode = os.stat(pw_path).st_mode & 0o777
            check("#24 the aggregated password list is 0600",
                  mode == 0o600, oct(mode))

        # A status created BEFORE a tracker (the
        # first issue introduces "Resolved" on the seeded バグ
        # tracker; the second issue then creates the "Investigation"
        # tracker) must still be reachable for the later tracker --
        # before the fix it had no transitions for it at all.
        export47 = os.path.join(base, "export47")
        data47 = os.path.join(base, "data47")
        write_json(os.path.join(export47, "manifest.json"),
                   {"format": 1, "source": "redmine", "projects": ["wf"]})
        write_json(os.path.join(export47, "users.json"),
                   [{**carol_ref, "email": "carol@example.com"}])
        p47 = os.path.join(export47, "projects", "wf")
        write_json(os.path.join(p47, "project.json"), {
            "key": "wf", "name": "Workflow", "description": "",
            "owner": carol_ref, "created_at": "2024-01-05T08:00:00Z",
            "repo": None,
        })
        write_json(os.path.join(p47, "members.json"),
                   [{"user": carol_ref, "role": "Manager"}])

        def wf_issue(number, tracker, status_name, closed):
            return {
                "number": number, "subject": f"wf issue {number}",
                "description": "", "tracker": tracker,
                "status": {"name": status_name, "closed": closed},
                "priority": "Normal", "labels": [], "author": carol_ref,
                "assignee": None, "parent_number": None, "start_date": None,
                "due_date": None, "estimated_hours": None, "done_ratio": 0,
                "created_at": "2024-02-01T09:00:00Z",
                "updated_at": "2024-02-01T09:00:00Z",
                "journals": [], "time_entries": [],
            }

        write_json(os.path.join(p47, "issues.json"), [
            wf_issue(1, "Bug", "Resolved", True),
            wf_issue(2, "Investigation", "New", False),
        ])
        write_json(os.path.join(p47, "wiki.json"), [])
        write_json(os.path.join(p47, "pulls.json"), [])
        # Custom statuses only come into being through the mapping
        # overlay (unmapped names fall back to the default status),
        # exactly like the field migrations that produced 解決.
        mapping47 = os.path.join(base, "mapping47.json")
        write_json(mapping47, {"statuses": {"Resolved": "解決"}})
        proc = subprocess.run([IMPORTER, export47, data47,
                               "--mapping", mapping47],
                              capture_output=True, text=True)
        check("#47 workflow export imports cleanly", proc.returncode == 0,
              proc.stderr[-400:])
        with open(os.path.join(export47, "import-report.json"),
                  encoding="utf-8") as fh:
            report47 = json.load(fh)
        pw47 = {u["login"]: u["password"] for u in report47["users_created"]}
        server47, client47, up47 = boot_server(data47, free_port())
        try:
            check("#47 server boots on the workflow export", up47)
            status, _ = client47.post_form(
                "/login", {"login": "carol", "password": pw47["carol"]})
            check("#47 sign-in works on the workflow export",
                  status in (200, 303), f"status {status}")
            wf_action = "/wf/issues/2/update"
            status, body = client47.get("/wf/issues/2")
            options = status_options(body, wf_action)
            check("#47 the late tracker offers the standard first step",
                  "進行中" in options, str(options))
            form = scrape_form(body, wf_action)
            if form is not None and "進行中" in options:
                form["status_id"] = options["進行中"]
                status, _ = client47.post_form(wf_action, form)
                check("#47 the first step succeeds", status == 303,
                      f"status {status}")
                status, body = client47.get("/wf/issues/2")
                options = status_options(body, wf_action)
                check("#47 status created before the tracker is offered for it",
                      "解決" in options, str(options))
        finally:
            if server47 is not None:
                server47.terminate()
                try:
                    server47.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    server47.kill()
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        shutil.rmtree(base, ignore_errors=True)
    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
