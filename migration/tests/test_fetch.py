#!/usr/bin/env python3
"""Fixture tests for the migration fetch scripts.

GitLab / Redmine fetchers are exercised against a local stub HTTP
server that serves the recorded API responses under tests/fixtures/;
the repository mirror clone is pointed at a throwaway local git repo
so no network is needed.  The KB / work-time extractors run against
recorded pg_dump / mysqldump / CSV fixtures.

Run:  python3 migration/tests/test_fetch.py
Exit code 0 = all checks passed.
"""

from __future__ import annotations

import http.server
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
MIGRATION = os.path.dirname(HERE)
FIXTURES = os.path.join(HERE, "fixtures")
sys.path.insert(0, MIGRATION)

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def load_json(path: str):
    with open(path, "r", encoding="utf-8") as fh:
        return json.load(fh)


# ---------------------------------------------------------------------------
# Stub API server: maps request paths (without query) to fixture files.


class StubHandler(http.server.BaseHTTPRequestHandler):
    routes: dict[str, str] = {}
    hits: list[str] = []

    def log_message(self, *args):  # silence
        pass

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        StubHandler.hits.append(self.path)
        if path == "/time_entries.json":
            # Per-issue time entries: serve the issue-11 fixture only for
            # issue 11, an empty page otherwise.
            query = urllib.parse.parse_qs(self.path.split("?", 1)[1] if "?" in self.path else "")
            if query.get("issue_id") == ["11"]:
                target = os.path.join(FIXTURES, "redmine", "time_entries.json")
            else:
                target = os.path.join(FIXTURES, "redmine", "time_entries_empty.json")
        else:
            target = StubHandler.routes.get(path)
        if target is None:
            self.send_response(404)
            self.end_headers()
            self.wfile.write(b'{"message":"not found"}')
            return
        with open(target, "rb") as fh:
            body = fh.read()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        # Redmine list endpoints: honour offset/limit/total_count shape by
        # serving the fixture as-is (fixtures are single-page sized).
        self.end_headers()
        self.wfile.write(body)


def start_stub(routes: dict[str, str]) -> tuple[http.server.HTTPServer, str]:
    StubHandler.routes = routes
    StubHandler.hits = []
    server = http.server.HTTPServer(("127.0.0.1", 0), StubHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{server.server_address[1]}"


def run_script(script: str, args: list[str], env_extra: dict) -> subprocess.CompletedProcess:
    env = dict(os.environ)
    env.update(env_extra)
    return subprocess.run(
        [sys.executable, os.path.join(MIGRATION, script)] + args,
        env=env,
        capture_output=True,
        text=True,
    )


def make_source_repo(path: str) -> None:
    def git(*argv, cwd=None):
        subprocess.run(["git"] + list(argv), cwd=cwd or path, check=True,
                       capture_output=True, text=True)
    os.makedirs(path)
    git("init", "-b", "main")
    git("config", "user.email", "fetch-test@example.com")
    git("config", "user.name", "Fetch Test")
    with open(os.path.join(path, "README.md"), "w") as fh:
        fh.write("# demo\n")
    git("add", ".")
    git("commit", "-m", "initial commit")


# ---------------------------------------------------------------------------


def test_gitlab(tmp: str) -> None:
    repo_src = os.path.join(tmp, "gl-src")
    make_source_repo(repo_src)
    # The recorded project fixture carries a placeholder for the repo URL;
    # substitute the local path so `git clone --mirror` works offline.
    fixture_dir = os.path.join(tmp, "gl-fixtures")
    shutil.copytree(os.path.join(FIXTURES, "gitlab"), fixture_dir)
    project_file = os.path.join(fixture_dir, "project.json")
    project = load_json(project_file)
    project["http_url_to_repo"] = repo_src
    with open(project_file, "w") as fh:
        json.dump(project, fh)

    routes = {
        "/api/v4/projects/42": os.path.join(fixture_dir, "project.json"),
        "/api/v4/projects/42/members/all": os.path.join(fixture_dir, "members.json"),
        "/api/v4/users/7": os.path.join(fixture_dir, "user7.json"),
        "/api/v4/users/8": os.path.join(fixture_dir, "user8.json"),
        "/api/v4/projects/42/issues": os.path.join(fixture_dir, "issues.json"),
        "/api/v4/projects/42/issues/1/notes": os.path.join(fixture_dir, "issue1_notes.json"),
        "/api/v4/projects/42/issues/2/notes": os.path.join(fixture_dir, "issue2_notes.json"),
        "/api/v4/projects/42/merge_requests": os.path.join(fixture_dir, "mrs.json"),
        "/api/v4/projects/42/merge_requests/5/notes": os.path.join(fixture_dir, "mr5_notes.json"),
        "/api/v4/projects/42/wikis": os.path.join(fixture_dir, "wikis.json"),
        "/api/v4/projects/42/wikis/home": os.path.join(fixture_dir, "wiki_home.json"),
        "/api/v4/projects/42/wikis/home%2Fsetup": os.path.join(fixture_dir, "wiki_setup.json"),
    }
    server, base = start_stub(routes)
    out = os.path.join(tmp, "gl-export")
    try:
        proc = run_script(
            "fetch_gitlab.py",
            ["--out", out, "--project", "42"],
            {"GITLAB_URL": base, "GITLAB_TOKEN": "test-token-not-a-secret"},
        )
    finally:
        server.shutdown()
    check("gitlab fetch exits 0", proc.returncode == 0, proc.stderr[-500:])
    check("gitlab token never printed", "test-token-not-a-secret" not in proc.stdout + proc.stderr)

    manifest = load_json(os.path.join(out, "manifest.json"))
    check("gitlab manifest source", manifest["source"] == "gitlab" and manifest["projects"] == ["demoapp"])
    pdir = os.path.join(out, "projects", "demoapp")
    proj = load_json(os.path.join(pdir, "project.json"))
    check("gitlab project key/name", proj["key"] == "demoapp" and proj["name"] == "Demo App")
    check("gitlab project owner", (proj["owner"] or {}).get("login") == "alice")
    members = load_json(os.path.join(pdir, "members.json"))
    roles = {m["user"]["login"]: m["role"] for m in members}
    check("gitlab member roles", roles == {"alice": "Owner", "bob": "Developer"}, str(roles))
    users = {u["login"]: u for u in load_json(os.path.join(out, "users.json"))}
    check("gitlab user email captured", users["alice"]["email"] == "alice@example.com")

    issues = load_json(os.path.join(pdir, "issues.json"))
    check("gitlab issues count", len(issues) == 2)
    first = issues[0]
    check("gitlab issue fields", first["number"] == 1 and first["status"]["closed"] is False
          and first["due_date"] == "2025-01-20")
    # GitLab timestamps carry fractional seconds ("...T09:00:00.000Z");
    # they must survive normalisation instead of becoming null.
    check("gitlab timestamps kept (fractional Z)",
          first["created_at"] == "2024-02-01T09:00:00Z"
          and first["updated_at"] == "2024-02-02T09:00:00Z"
          and first["journals"][0]["created_at"] == "2024-02-01T09:30:00Z"
          and proj["created_at"] == "2024-01-10T10:00:00Z")
    check("gitlab issue estimate hours", abs(first["estimated_hours"] - 2.0) < 1e-9)
    kinds = [(j["kind"], (j["comment"] or "")[:4]) for j in first["journals"]]
    check("gitlab journals split comment/detail",
          kinds == [("comment", "Repr"), ("detail", "")], str(kinds))
    check("gitlab detail body kept", "Status changed" in first["journals"][1]["details"])
    pulls = load_json(os.path.join(pdir, "pulls.json"))
    check("gitlab MR mapped", len(pulls) == 1 and pulls[0]["status"] == "merged"
          and pulls[0]["merge_method"] == "merge" and len(pulls[0]["comments"]) == 1)
    wiki = load_json(os.path.join(pdir, "wiki.json"))
    by_title = {p["title"]: p for p in wiki}
    check("gitlab wiki pages", set(by_title) == {"Home", "Setup"})
    check("gitlab wiki parent from slug", by_title["Setup"]["parent_title"] == "Home")
    check("gitlab mirror cloned", os.path.exists(os.path.join(out, "repos", "demoapp.git", "HEAD")))
    cfg = open(os.path.join(out, "repos", "demoapp.git", "config")).read()
    check("gitlab mirror config has no token", "test-token" not in cfg)


def test_redmine(tmp: str) -> None:
    routes = {
        "/projects/demo.json": os.path.join(FIXTURES, "redmine", "project.json"),
        "/users.json": os.path.join(FIXTURES, "redmine", "users.json"),
        "/projects/5/memberships.json": os.path.join(FIXTURES, "redmine", "memberships.json"),
        "/issues.json": os.path.join(FIXTURES, "redmine", "issues.json"),
        "/issues/11.json": os.path.join(FIXTURES, "redmine", "issue11.json"),
        "/issues/12.json": os.path.join(FIXTURES, "redmine", "issue12.json"),
        "/projects/demo/wiki/index.json": os.path.join(FIXTURES, "redmine", "wiki_index.json"),
        "/projects/demo/wiki/Guide.json": os.path.join(FIXTURES, "redmine", "wiki_guide.json"),
        "/projects/demo/wiki/Guide/1.json": os.path.join(FIXTURES, "redmine", "wiki_guide_v1.json"),
        "/issue_statuses.json": os.path.join(FIXTURES, "redmine", "issue_statuses.json"),
        "/trackers.json": os.path.join(FIXTURES, "redmine", "trackers.json"),
        "/enumerations/issue_priorities.json": os.path.join(FIXTURES, "redmine", "priorities.json"),
        "/enumerations/time_entry_activities.json": os.path.join(FIXTURES, "redmine", "activities.json"),
    }
    server, base = start_stub(routes)
    out = os.path.join(tmp, "rm-export")
    try:
        proc = run_script(
            "fetch_redmine.py",
            ["--out", out, "--project", "demo"],
            {"REDMINE_URL": base, "REDMINE_API_KEY": "rm-key-not-a-secret"},
        )
    finally:
        server.shutdown()
    check("redmine fetch exits 0", proc.returncode == 0, proc.stderr[-500:])
    check("redmine key never printed", "rm-key-not-a-secret" not in proc.stdout + proc.stderr)

    pdir = os.path.join(out, "projects", "demo")
    proj = load_json(os.path.join(pdir, "project.json"))
    check("redmine project key", proj["key"] == "demo" and proj["repo"] is None)
    # Redmine calls the project timestamp "created_on", not "created_at".
    check("redmine project created_at", proj["created_at"] == "2024-01-05T08:00:00Z")
    members = load_json(os.path.join(pdir, "members.json"))
    roles = {(m["user"]["login"], m["role"]) for m in members}
    check("redmine member roles", roles == {("carol", "Manager"), ("dave", "Developer")}, str(roles))
    issues = load_json(os.path.join(pdir, "issues.json"))
    check("redmine issues count", len(issues) == 2)
    first, second = issues
    check("redmine issue fields", first["number"] == 11 and first["tracker"] == "Bug"
          and first["status"] == {"name": "In Progress", "closed": False}
          and first["priority"] == "High" and first["estimated_hours"] == 4.5)
    check("redmine custom fields appended", "Environment: production" in first["description"])
    kinds = [j["kind"] for j in first["journals"]]
    check("redmine journals", kinds == ["comment", "detail"], str(kinds))
    # The list fixture deliberately carries no journals (the real list
    # endpoint never returns them); they must come from per-issue
    # detail requests.
    check("redmine journals fetched per issue",
          any(h.startswith("/issues/11.json") for h in StubHandler.hits),
          str(StubHandler.hits))
    check("redmine journal detail line", "status_id" in first["journals"][1]["details"])
    check("redmine parent ref", second["parent_number"] == 11)
    check("redmine time entries", len(first["time_entries"]) == 1
          and first["time_entries"][0]["hours"] == 2.5
          and first["time_entries"][0]["activity"] == "Development")
    wiki = load_json(os.path.join(pdir, "wiki.json"))
    check("redmine wiki versions", len(wiki) == 1 and len(wiki[0]["versions"]) == 2
          and wiki[0]["versions"][0]["body"] == "First draft of the guide.")
    meta = load_json(os.path.join(out, "source_meta.json"))["redmine"]
    check("redmine source_meta", [s["name"] for s in meta["statuses"]] == ["New", "In Progress", "Closed"])


def test_kb_and_wt(tmp: str) -> None:
    import fetch_redmine_kb
    import fetch_redmine_wt

    per_project, global_payload, user_refs = fetch_redmine_kb.build(
        os.path.join(FIXTURES, "kb_pg.sql")
    )
    check("kb pg projects", set(per_project) == {"demo"}, str(set(per_project)))
    payload = per_project["demo"]
    check("kb pg categories", len(payload["categories"]) == 2)
    child = [c for c in payload["categories"] if c["title"] == "Install"][0]
    check("kb pg category parent", child["parent_id"] == 1)
    check("kb pg category order kept (lft)", child["lft"] == 2)
    check("kb pg articles", len(payload["articles"]) == 2)
    art = [a for a in payload["articles"] if a["id"] == 10][0]
    check("kb pg article fields", art["title"] == "How to install"
          and art["author"]["login"] == "carol" and art["version"] == 2)
    check("kb pg article tags", art["tags"] == ["guide", "setup"], str(art["tags"]))
    check("kb pg article versions", len(art["versions"]) == 2
          and art["versions"][0]["content"] == "Old body.")
    check("kb pg article timestamps", art["created_at"] == "2024-03-01T09:00:00Z")
    orphan = [a for a in payload["articles"] if a["id"] == 11][0]
    check("kb pg project derived from category", orphan["project_id"] == 5)
    check("kb global empty", global_payload == {"categories": [], "articles": []})
    check("kb user refs", {u["login"] for u in user_refs} == {"carol", "dave"})

    per_mysql, _, _ = fetch_redmine_kb.build(os.path.join(FIXTURES, "kb_mysql.sql"))
    m_art = per_mysql["demo"]["articles"][0]
    check("kb mysql article", m_art["title"] == "It's a test" and m_art["content"] == "Line one\nLine two")

    csv_dir = os.path.join(tmp, "kb-csv")
    shutil.copytree(os.path.join(FIXTURES, "kb_csv"), csv_dir)
    per_csv, _, _ = fetch_redmine_kb.build(csv_dir)
    check("kb csv article", per_csv["demo"]["articles"][0]["title"] == "CSV article")

    wt = fetch_redmine_wt.build(os.path.join(FIXTURES, "kb_pg.sql"))
    tables = wt
    check("wt relays", len(tables["wt_ticket_relays"]) == 1
          and tables["wt_ticket_relays"][0]["issue_id"] == 11)
    check("wt daily memo", tables["wt_daily_memos"][0]["memo"] == "Worked on the installer")
    check("wt holidays", len(tables["wt_holidays"]) == 1)
    check("wt user issue months", len(tables["user_issue_months"]) == 1)

    # End-to-end: the KB script writes kb.json into an export directory.
    out = os.path.join(tmp, "kb-export")
    proc = run_script(
        "fetch_redmine_kb.py",
        ["--out", out, "--dump", os.path.join(FIXTURES, "kb_pg.sql")],
        {},
    )
    check("kb script exits 0", proc.returncode == 0, proc.stderr[-400:])
    check("kb.json written", os.path.exists(os.path.join(out, "projects", "demo", "kb.json")))


def svn_tools_available() -> bool:
    if not (shutil.which("svnadmin") and shutil.which("svn")):
        return False
    if subprocess.run(["git", "svn", "--version"], capture_output=True).returncode == 0:
        return True
    # A wrapped git may not dispatch to git-svn directly; the fetcher
    # itself falls back to the real binary in that case.
    return os.path.exists("/usr/lib/git-core/git-svn") or shutil.which("git-svn") is not None


def make_svn_repo(base: str) -> str:
    """Standard-layout SVN fixture: 2 authors, a branch, a tag, empty dirs."""
    def svn(*argv, cwd=None):
        subprocess.run(["svn"] + list(argv), cwd=cwd, check=True,
                       capture_output=True, text=True)

    repo = os.path.join(base, "svn-repo")
    subprocess.run(["svnadmin", "create", repo], check=True, capture_output=True)
    url = "file://" + repo
    wc = os.path.join(base, "svn-wc")
    svn("checkout", "-q", url, wc)
    for d in ("trunk", "branches", "tags"):
        svn("mkdir", "-q", d, cwd=wc)
    with open(os.path.join(wc, "trunk", "README.md"), "w") as fh:
        fh.write("hello\n")
    svn("add", "-q", "trunk/README.md", cwd=wc)
    for d in ("trunk/emptydir", "trunk/docs", "trunk/docs/nested", "trunk/docs/nested/deep"):
        svn("mkdir", "-q", d, cwd=wc)
    svn("commit", "-q", "-m", "r1 initial", "--username", "alice", cwd=wc)
    with open(os.path.join(wc, "trunk", "README.md"), "a") as fh:
        fh.write("world\n")
    os.makedirs(os.path.join(wc, "trunk", "src"))
    with open(os.path.join(wc, "trunk", "src", "main.txt"), "w") as fh:
        fh.write("code\n")
    svn("add", "-q", "trunk/src", cwd=wc)
    svn("commit", "-q", "-m", "r2 work", "--username", "bob", cwd=wc)
    svn("copy", "-q", "trunk", "branches/feature-x", cwd=wc)
    svn("commit", "-q", "-m", "r3 branch", "--username", "alice", cwd=wc)
    wcb = os.path.join(base, "svn-wcb")
    svn("checkout", "-q", f"{url}/branches/feature-x", wcb)
    with open(os.path.join(wcb, "feature.txt"), "w") as fh:
        fh.write("feat\n")
    svn("add", "-q", "feature.txt", cwd=wcb)
    svn("commit", "-q", "-m", "r4 feature work", "--username", "bob", cwd=wcb)
    svn("copy", "-q", f"{url}/trunk", f"{url}/tags/v1.0", "-m", "r5 tag",
        "--username", "alice")
    return url


def bgit(bare: str, *argv) -> str:
    proc = subprocess.run(["git", f"--git-dir={bare}"] + list(argv),
                          check=True, capture_output=True, text=True)
    return proc.stdout


def test_svn(tmp: str) -> None:
    # The owner defaults to the FIRST author of the authors file, so
    # the parser must preserve file order (not alphabetical order).
    import fetch_svn

    authors_order = os.path.join(tmp, "authors-order.txt")
    with open(authors_order, "w") as fh:
        fh.write("zoe = Zoe Z <zoe@example.com>\namy = Amy A <amy@example.com>\n")
    parsed = fetch_svn.parse_authors_file(authors_order)
    check("svn authors file order preserved (first author = owner)",
          list(parsed) == ["zoe", "amy"], str(list(parsed)))
    if not svn_tools_available():
        print("svn tools (svnadmin/svn/git-svn) not available; SVN fetch tests skipped")
        return
    url = make_svn_repo(tmp)
    authors = os.path.join(tmp, "authors.txt")
    with open(authors, "w") as fh:
        fh.write("alice = Alice A <alice@example.com>\nbob = Bob B <bob@example.com>\n")
    out = os.path.join(tmp, "svn-export")
    proc = run_script("fetch_svn.py",
                      ["--out", out, "--project", "svn-demo", "--url", url,
                       "--authors", authors], {})
    check("svn fetch exits 0", proc.returncode == 0, proc.stderr[-500:] + proc.stdout[-300:])

    manifest = load_json(os.path.join(out, "manifest.json"))
    check("svn manifest", manifest["source"] == "svn" and manifest["projects"] == ["svn-demo"])
    pdir = os.path.join(out, "projects", "svn-demo")
    proj = load_json(os.path.join(pdir, "project.json"))
    check("svn project owner/repo", proj["owner"]["login"] == "alice"
          and proj["repo"] == {"name": "svn-demo", "mirror": "repos/svn-demo.git"})
    members = load_json(os.path.join(pdir, "members.json"))
    roles = {m["user"]["login"]: m["role"] for m in members}
    check("svn member roles", roles == {"alice": "Owner", "bob": "Developer"}, str(roles))
    users = {u["login"]: u for u in load_json(os.path.join(out, "users.json"))}
    check("svn users from authors file",
          users["alice"]["name"] == "Alice A" and users["alice"]["email"] == "alice@example.com")

    bare = os.path.join(out, "repos", "svn-demo.git")
    refs = bgit(bare, "for-each-ref", "--format=%(refname)")
    check("svn refs converted", "refs/heads/main" in refs and "refs/heads/feature-x" in refs
          and "refs/tags/v1.0" in refs, refs)
    with open(os.path.join(bare, "HEAD")) as fh:
        check("svn HEAD is trunk branch", fh.read().strip() == "ref: refs/heads/main")
    subjects = bgit(bare, "log", "--format=%s", "main").splitlines()
    check("svn main history + one migration commit",
          len(subjects) == 3 and subjects[1:] == ["r2 work", "r1 initial"]
          and subjects[0].startswith("Preserve empty directories"), str(subjects))
    tip_author = bgit(bare, "log", "-1", "--format=%an", "main").strip()
    check("svn migration commit author", tip_author == "Okuninushi Migration")
    log_all = bgit(bare, "log", "--format=%an <%ae>|%s", "main")
    check("svn author mapping applied", "Alice A <alice@example.com>|r1 initial" in log_all
          and "Bob B <bob@example.com>|r2 work" in log_all)
    body = bgit(bare, "log", "--format=%b", "main")
    check("svn git-svn-id trailers kept", "git-svn-id:" in body and "/trunk@1" in body)
    tree = set(bgit(bare, "ls-tree", "-r", "--name-only", "main").splitlines())
    check("svn .gitkeep preserves empty dirs",
          tree == {"README.md", "src/main.txt", "emptydir/.gitkeep",
                   "docs/nested/deep/.gitkeep"}, str(tree))
    ftree = set(bgit(bare, "ls-tree", "-r", "--name-only", "feature-x").splitlines())
    check("svn branch tree", "feature.txt" in ftree and "emptydir/.gitkeep" in ftree)
    tag_subjects = bgit(bare, "log", "--format=%s", "v1.0").splitlines()
    check("svn tag tip gains migration commit",
          tag_subjects[0].startswith("Preserve empty directories")
          and tag_subjects[1] == "r5 tag", str(tag_subjects))

    out2 = os.path.join(tmp, "svn-export-nokeep")
    proc = run_script("fetch_svn.py",
                      ["--out", out2, "--project", "svn-demo", "--url", url,
                       "--authors", authors, "--no-gitkeep"], {})
    check("svn fetch --no-gitkeep exits 0", proc.returncode == 0, proc.stderr[-300:])
    bare2 = os.path.join(out2, "repos", "svn-demo.git")
    tree2 = set(bgit(bare2, "ls-tree", "-r", "--name-only", "main").splitlines())
    check("svn --no-gitkeep drops empty dirs",
          tree2 == {"README.md", "src/main.txt"}, str(tree2))
    check("svn --no-gitkeep adds no commit",
          len(bgit(bare2, "log", "--format=%s", "main").splitlines()) == 2)

    # No-layout repository (files at the root).
    flat = os.path.join(tmp, "svn-flat")
    subprocess.run(["svnadmin", "create", flat], check=True, capture_output=True)
    furl = "file://" + flat
    fwc = os.path.join(tmp, "svn-flat-wc")
    subprocess.run(["svn", "checkout", "-q", furl, fwc], check=True, capture_output=True)
    with open(os.path.join(fwc, "root.txt"), "w") as fh:
        fh.write("root\n")
    subprocess.run(["svn", "add", "-q", "root.txt"], cwd=fwc, check=True, capture_output=True)
    subprocess.run(["svn", "mkdir", "-q", "emptyroot"], cwd=fwc, check=True, capture_output=True)
    subprocess.run(["svn", "commit", "-q", "-m", "flat r1", "--username", "carol"],
                   cwd=fwc, check=True, capture_output=True)
    out3 = os.path.join(tmp, "svn-export-flat")
    proc = run_script("fetch_svn.py",
                      ["--out", out3, "--project", "flat", "--url", furl,
                       "--no-layout", "--owner", "carol"], {})
    check("svn no-layout fetch exits 0", proc.returncode == 0, proc.stderr[-400:])
    bare3 = os.path.join(out3, "repos", "flat.git")
    tree3 = set(bgit(bare3, "ls-tree", "-r", "--name-only", "main").splitlines())
    check("svn no-layout tree + .gitkeep",
          tree3 == {"root.txt", "emptyroot/.gitkeep"}, str(tree3))


def test_common_timestamps() -> None:
    import fetch_common

    cases = {
        # GitLab API shape: fractional seconds + Z.
        "2024-02-01T09:00:00.000Z": "2024-02-01T09:00:00Z",
        "2024-02-01T09:00:00.123456Z": "2024-02-01T09:00:00Z",
        # Redmine API shapes.
        "2024-02-01T09:00:00Z": "2024-02-01T09:00:00Z",
        "2007-01-01T05:21:00+01:00": "2007-01-01T04:21:00Z",
        # SQL dump shapes.
        "2024-03-01 09:00:00": "2024-03-01T09:00:00Z",
        "2024-03-01 09:00:00.123456": "2024-03-01T09:00:00Z",
        "2024-03-01 09:00:00+09": "2024-03-01T00:00:00Z",
    }
    for raw, want in cases.items():
        got = fetch_common.iso_normalise(raw)
        check(f"iso_normalise {raw}", got == want, f"got {got}")


def test_gitlab_path_resolution(tmp: str) -> None:
    """Encoded-path 404 (proxy decodes %2F) -> resolve via project list."""
    repo_src = os.path.join(tmp, "gl-src2")
    make_source_repo(repo_src)
    fixture_dir = os.path.join(tmp, "gl-fixtures2")
    shutil.copytree(os.path.join(FIXTURES, "gitlab"), fixture_dir)
    project_file = os.path.join(fixture_dir, "project.json")
    project = load_json(project_file)
    project["http_url_to_repo"] = repo_src
    with open(project_file, "w") as fh:
        json.dump(project, fh)

    routes = {
        # NOTE: no "/api/v4/projects/acme%2Fdemoapp" route -- the stub
        # 404s it, simulating a proxy that decoded %2F before GitLab.
        "/api/v4/projects": os.path.join(fixture_dir, "projects_search.json"),
        "/api/v4/projects/42": os.path.join(fixture_dir, "project.json"),
        "/api/v4/projects/42/members/all": os.path.join(fixture_dir, "members.json"),
        "/api/v4/users/7": os.path.join(fixture_dir, "user7.json"),
        "/api/v4/users/8": os.path.join(fixture_dir, "user8.json"),
        "/api/v4/projects/42/issues": os.path.join(fixture_dir, "issues.json"),
        "/api/v4/projects/42/issues/1/notes": os.path.join(fixture_dir, "issue1_notes.json"),
        "/api/v4/projects/42/issues/2/notes": os.path.join(fixture_dir, "issue2_notes.json"),
        "/api/v4/projects/42/merge_requests": os.path.join(fixture_dir, "mrs.json"),
        "/api/v4/projects/42/merge_requests/5/notes": os.path.join(fixture_dir, "mr5_notes.json"),
        "/api/v4/projects/42/wikis": os.path.join(fixture_dir, "wikis.json"),
        "/api/v4/projects/42/wikis/home": os.path.join(fixture_dir, "wiki_home.json"),
        "/api/v4/projects/42/wikis/home%2Fsetup": os.path.join(fixture_dir, "wiki_setup.json"),
    }
    server, base = start_stub(routes)
    out = os.path.join(tmp, "gl-export-resolved")
    try:
        proc = run_script(
            "fetch_gitlab.py",
            ["--out", out, "--project", "acme/demoapp", "--no-repo"],
            {"GITLAB_URL": base, "GITLAB_TOKEN": "test-token-not-a-secret"},
        )
    finally:
        server.shutdown()
    check("gitlab path fallback exits 0", proc.returncode == 0, proc.stderr[-500:])
    check("gitlab path fallback note printed",
          "resolved to project id 42" in proc.stdout, proc.stdout[-300:])
    if proc.returncode == 0:
        manifest = load_json(os.path.join(out, "manifest.json"))
        check("gitlab path fallback project", manifest["projects"] == ["demoapp"])

    # The explicit numeric-id route needs no path lookup at all.
    server, base = start_stub(routes)
    out2 = os.path.join(tmp, "gl-export-byid")
    try:
        proc = run_script(
            "fetch_gitlab.py",
            ["--out", out2, "--project-id", "42", "--no-repo"],
            {"GITLAB_URL": base, "GITLAB_TOKEN": "test-token-not-a-secret"},
        )
    finally:
        server.shutdown()
    check("gitlab --project-id exits 0", proc.returncode == 0, proc.stderr[-500:])
    if proc.returncode == 0:
        manifest = load_json(os.path.join(out2, "manifest.json"))
        check("gitlab --project-id project", manifest["projects"] == ["demoapp"])


def test_redmine_non_admin(tmp: str) -> None:
    """No admin key: /users.json is unreadable and embedded user
    references carry {id, name} only (login is null in the real API).
    The fetcher must resolve logins per user where possible and warn
    about the rest instead of silently exporting login: null."""
    routes = {
        "/projects/demo.json": os.path.join(FIXTURES, "redmine", "project.json"),
        # No "/users.json" route: the stub 404s it, like a non-admin key.
        "/users/3.json": os.path.join(FIXTURES, "redmine", "user3_detail.json"),
        # No "/users/4.json": dave's login stays unknown.
        "/projects/5/memberships.json": os.path.join(FIXTURES, "redmine", "memberships.json"),
        "/issues.json": os.path.join(FIXTURES, "redmine", "issues.json"),
        "/issues/11.json": os.path.join(FIXTURES, "redmine", "issue11.json"),
        "/issues/12.json": os.path.join(FIXTURES, "redmine", "issue12.json"),
        "/projects/demo/wiki/index.json": os.path.join(FIXTURES, "redmine", "wiki_index.json"),
        "/projects/demo/wiki/Guide.json": os.path.join(FIXTURES, "redmine", "wiki_guide.json"),
        "/projects/demo/wiki/Guide/1.json": os.path.join(FIXTURES, "redmine", "wiki_guide_v1.json"),
        "/issue_statuses.json": os.path.join(FIXTURES, "redmine", "issue_statuses.json"),
        "/trackers.json": os.path.join(FIXTURES, "redmine", "trackers.json"),
        "/enumerations/issue_priorities.json": os.path.join(FIXTURES, "redmine", "priorities.json"),
        "/enumerations/time_entry_activities.json": os.path.join(FIXTURES, "redmine", "activities.json"),
    }
    server, base = start_stub(routes)
    out = os.path.join(tmp, "rm-export-nonadmin")
    try:
        proc = run_script(
            "fetch_redmine.py",
            ["--out", out, "--project", "demo"],
            {"REDMINE_URL": base, "REDMINE_API_KEY": "rm-key-not-a-secret"},
        )
    finally:
        server.shutdown()
    check("redmine non-admin fetch exits 0", proc.returncode == 0, proc.stderr[-500:])
    check("redmine non-admin warns about unknown login",
          "login could not be determined for 1 user(s)" in proc.stdout
          and "#4" in proc.stdout, proc.stdout[-400:])
    if proc.returncode != 0:
        return
    users = {u["id"]: u for u in load_json(os.path.join(out, "users.json"))}
    check("redmine non-admin login resolved per user",
          users[3]["login"] == "carol" and users[3]["email"] == "carol@example.com",
          str(users))
    check("redmine non-admin unresolved login stays null",
          users[4]["login"] is None and users[4]["name"] == "Dave D", str(users))
    members = load_json(os.path.join(out, "projects", "demo", "members.json"))
    member_logins = {(m["user"]["id"], m["user"]["login"]) for m in members}
    check("redmine non-admin member refs filled",
          (3, "carol") in member_logins and (4, None) in member_logins,
          str(member_logins))
    # Journals are collected BEFORE the login resolution pass runs; the
    # fill must still reach the user references embedded in them
    # (ordering regression from the 2026-12-05 field report).
    issues = load_json(os.path.join(out, "projects", "demo", "issues.json"))
    journal_users = {(j["user"]["id"], j["user"]["login"]) for j in issues[0]["journals"]}
    check("redmine non-admin journal refs filled after journals fetch",
          (3, "carol") in journal_users and (4, None) in journal_users,
          str(journal_users))


def test_redmine_non_admin_full_resolution(tmp: str) -> None:
    """Non-admin key, but every user resolves via /users/:id.json.

    Regression for the field report of 2026-12-05: when the login fill
    does not run after the per-issue journal fetch, note (journal)
    authors come back with login: null.  Here ALL embedded references
    -- the note author included -- must carry their login, and no
    'login could not be determined' warning may be printed."""
    routes = {
        "/projects/demo.json": os.path.join(FIXTURES, "redmine", "project.json"),
        # No "/users.json" route: non-admin key.  Both detail routes exist.
        "/users/3.json": os.path.join(FIXTURES, "redmine", "user3_detail.json"),
        "/users/4.json": os.path.join(FIXTURES, "redmine", "user4_detail.json"),
        "/projects/5/memberships.json": os.path.join(FIXTURES, "redmine", "memberships.json"),
        "/issues.json": os.path.join(FIXTURES, "redmine", "issues.json"),
        "/issues/11.json": os.path.join(FIXTURES, "redmine", "issue11.json"),
        "/issues/12.json": os.path.join(FIXTURES, "redmine", "issue12.json"),
        "/projects/demo/wiki/index.json": os.path.join(FIXTURES, "redmine", "wiki_index.json"),
        "/projects/demo/wiki/Guide.json": os.path.join(FIXTURES, "redmine", "wiki_guide.json"),
        "/projects/demo/wiki/Guide/1.json": os.path.join(FIXTURES, "redmine", "wiki_guide_v1.json"),
        "/issue_statuses.json": os.path.join(FIXTURES, "redmine", "issue_statuses.json"),
        "/trackers.json": os.path.join(FIXTURES, "redmine", "trackers.json"),
        "/enumerations/issue_priorities.json": os.path.join(FIXTURES, "redmine", "priorities.json"),
        "/enumerations/time_entry_activities.json": os.path.join(FIXTURES, "redmine", "activities.json"),
    }
    server, base = start_stub(routes)
    out = os.path.join(tmp, "rm-export-nonadmin-full")
    try:
        proc = run_script(
            "fetch_redmine.py",
            ["--out", out, "--project", "demo"],
            {"REDMINE_URL": base, "REDMINE_API_KEY": "rm-key-not-a-secret"},
        )
    finally:
        server.shutdown()
    check("redmine non-admin full fetch exits 0", proc.returncode == 0, proc.stderr[-500:])
    check("redmine non-admin full: no unresolved-login warning",
          "login could not be determined" not in proc.stdout, proc.stdout[-300:])
    if proc.returncode != 0:
        return
    issues = load_json(os.path.join(out, "projects", "demo", "issues.json"))
    first = issues[0]
    note, detail = first["journals"]
    check("redmine note author login filled (ordering regression)",
          note["kind"] == "comment" and note["user"]["login"] == "dave",
          str(note.get("user")))
    check("redmine detail author login filled",
          detail["kind"] == "detail" and detail["user"]["login"] == "carol",
          str(detail.get("user")))
    check("redmine time entry author login filled",
          first["time_entries"][0]["user"]["login"] == "dave",
          str(first["time_entries"][0].get("user")))
    check("redmine issue author/assignee logins filled",
          first["author"]["login"] == "carol" and first["assignee"]["login"] == "dave",
          str((first["author"], first["assignee"])))


def test_redmine_login_override(tmp: str) -> None:
    """--login ID=LOGIN: a
    login the API would not reveal (user 4 in the non-admin fixture)
    can be supplied by hand. The override is applied after automatic
    resolution and before the reference fill, so members and journal
    authors carry it too, and the unresolved warning disappears."""
    routes = {
        "/projects/demo.json": os.path.join(FIXTURES, "redmine", "project.json"),
        "/users/3.json": os.path.join(FIXTURES, "redmine", "user3_detail.json"),
        # No "/users/4.json": dave's login is unresolvable via the API.
        "/projects/5/memberships.json": os.path.join(FIXTURES, "redmine", "memberships.json"),
        "/issues.json": os.path.join(FIXTURES, "redmine", "issues.json"),
        "/issues/11.json": os.path.join(FIXTURES, "redmine", "issue11.json"),
        "/issues/12.json": os.path.join(FIXTURES, "redmine", "issue12.json"),
        "/projects/demo/wiki/index.json": os.path.join(FIXTURES, "redmine", "wiki_index.json"),
        "/projects/demo/wiki/Guide.json": os.path.join(FIXTURES, "redmine", "wiki_guide.json"),
        "/projects/demo/wiki/Guide/1.json": os.path.join(FIXTURES, "redmine", "wiki_guide_v1.json"),
        "/issue_statuses.json": os.path.join(FIXTURES, "redmine", "issue_statuses.json"),
        "/trackers.json": os.path.join(FIXTURES, "redmine", "trackers.json"),
        "/enumerations/issue_priorities.json": os.path.join(FIXTURES, "redmine", "priorities.json"),
        "/enumerations/time_entry_activities.json": os.path.join(FIXTURES, "redmine", "activities.json"),
    }
    server, base = start_stub(routes)
    out = os.path.join(tmp, "rm-export-login-override")
    try:
        proc = run_script(
            "fetch_redmine.py",
            ["--out", out, "--project", "demo", "--login", "4=erin"],
            {"REDMINE_URL": base, "REDMINE_API_KEY": "rm-key-not-a-secret"},
        )
        bad = run_script(
            "fetch_redmine.py",
            ["--out", out, "--project", "demo", "--login", "not-a-pair"],
            {"REDMINE_URL": base, "REDMINE_API_KEY": "rm-key-not-a-secret"},
        )
    finally:
        server.shutdown()
    check("redmine --login fetch exits 0", proc.returncode == 0, proc.stderr[-500:])
    check("redmine --login bad format is refused", bad.returncode != 0,
          f"rc={bad.returncode}")
    check("redmine --login removes the unresolved warning",
          "login could not be determined" not in proc.stdout, proc.stdout[-300:])
    if proc.returncode != 0:
        return
    users = {u["id"]: u for u in load_json(os.path.join(out, "users.json"))}
    check("redmine --login sets the login in the user directory",
          users[4]["login"] == "erin" and users[3]["login"] == "carol",
          str(users))
    issues = load_json(os.path.join(out, "projects", "demo", "issues.json"))
    journal_users = {(j["user"]["id"], j["user"]["login"]) for j in issues[0]["journals"]}
    check("redmine --login reaches journal author references",
          (4, "erin") in journal_users, str(journal_users))
    members = load_json(os.path.join(out, "projects", "demo", "members.json"))
    member_logins = {(m["user"]["id"], m["user"]["login"]) for m in members}
    check("redmine --login reaches member references",
          (4, "erin") in member_logins, str(member_logins))


def test_dumpparse_unwanted_copy(tmp: str) -> None:
    """A full pg_dump carries tables the extractors do not read; their
    COPY data (apostrophes, semicolons) must not break the parse."""
    import fetch_redmine_kb

    with open(os.path.join(FIXTURES, "kb_pg.sql"), encoding="utf-8") as fh:
        sql = fh.read()
    unwanted = (
        "CREATE TABLE public.issues (id integer, subject character varying, "
        "description text);\n"
        "COPY public.issues (id, subject, description) FROM stdin;\n"
        "1\tIt's broken\tUsers can't log in; it's urgent\n"
        "2\tPlain\tNo quotes here\n"
        "\\.\n"
    )
    path = os.path.join(tmp, "full_dump.sql")
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(sql.replace("COPY public.kb_categories", unwanted + "COPY public.kb_categories"))
    per_project, _, _ = fetch_redmine_kb.build(path)
    check("dump with unwanted COPY data parses",
          set(per_project) == {"demo"} and len(per_project["demo"]["articles"]) == 2,
          str(set(per_project)))


def main() -> int:
    tmp = tempfile.mkdtemp(prefix="okuninushi-fetch-test-")
    try:
        test_common_timestamps()
        test_gitlab(tmp)
        test_gitlab_path_resolution(tmp)
        test_redmine(tmp)
        test_redmine_non_admin(tmp)
        test_redmine_non_admin_full_resolution(tmp)
        test_redmine_login_override(tmp)
        test_kb_and_wt(tmp)
        test_dumpparse_unwanted_copy(tmp)
        test_svn(tmp)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
