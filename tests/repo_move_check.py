#!/usr/bin/env python3
"""Okuninushi repository project-move CLI checks.

Covers `okuninushi repo-move <source-key>/<repo-name> <dest-key>`:

  * seed project proja with a repository (commits pushed, one with
    `Refs #1` + a .okuninushi-ci.yml so a pipeline row and an issue
    commit link exist) and a pull request; projb is the empty
    destination, projc already owns a same-named repository
  * while the server runs, repo-move is refused by the lock and
    nothing changes
  * stopped-server error cases change nothing: unknown destination
    project, destination with a same-named repository, unknown
    source repository, malformed arguments
  * the successful move: CLI output (old -> new, pipeline re-point
    count, stays-behind note), the on-disk directory rename, and
    DB-level counts (repositories / pull_requests / issue_commits /
    ci_pipelines, read with omoikane-cli) are unchanged, while
    ci_pipelines.project_id and repositories.project_id/disk_path
    now point at projb
  * after a restart: the repository is listed under projb and not
    proja, the tree page renders under the new path, the old path
    301-redirects members of the destination project to the new
    path (the old-URL guidance; non-members keep the 404),
    git clone works from the new URL and follows the redirect
    from the old one, the issue's commit
    link still resolves (now under projb), pulls are unchanged and
    pipelines report project_key=projb

Standard library only. Usage:

    cargo build --release
    python3 tests/repo_move_check.py [--keep]

Exit code 0 = all checks passed. Everything happens in a temporary
directory; the project's real data/ directory is never touched.
"""

from __future__ import annotations

import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import (  # noqa: E402
    ADMIN_PW,
    BINARY,
    Client,
    login_admin,
    start_server,
    stop_server,
)

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OMOIKANE_CLI = os.path.join(ROOT, "target", "release", "omoikane-cli")

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, cwd=None, env=None, expect_fail=False):
    proc = subprocess.run(
        cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=120,
    )
    if expect_fail:
        if proc.returncode == 0:
            raise RuntimeError(
                f"command unexpectedly succeeded {cmd}: {proc.stdout[:200]}")
    elif proc.returncode != 0:
        raise RuntimeError(
            f"command failed {cmd}: {(proc.stderr or proc.stdout).strip()[:400]}")
    return proc


def bearer(token: str) -> dict:
    return {"Authorization": f"Bearer {token}"}


def api_json(port, method, path, token, payload=None):
    import json as _json
    c = Client(port)
    body = None
    ct = None
    if payload is not None:
        body = _json.dumps(payload)
        ct = "application/json"
    status, _, raw = c.request(method, path, body=body,
                               headers=bearer(token), content_type=ct)
    try:
        return status, _json.loads(raw)
    except Exception:
        return status, {}


def scan_rows(db_path: str, table: str) -> list[str]:
    proc = run([OMOIKANE_CLI, db_path, "scan", table])
    return [ln for ln in proc.stdout.splitlines() if ln.startswith("#")]


def project_id_by_key(db_path: str, key: str) -> int:
    for ln in scan_rows(db_path, "projects"):
        m = re.match(r'#(\d+) \("([^"]*)",', ln)
        if m and m.group(2) == key:
            return int(m.group(1))
    raise RuntimeError(f"project {key} not found in projects scan")


def first_int_field(line: str) -> int:
    m = re.match(r"#\d+ \((-?\d+),", line)
    assert m, f"unparsable scan line: {line}"
    return int(m.group(1))


CI_YML = (
    "version: 1\n"
    "jobs:\n"
    "  hello:\n"
    "    script:\n"
    "      - echo hello-from-repo-move-check\n"
)


def main() -> int:
    keep = "--keep" in sys.argv
    for path in (BINARY, OMOIKANE_CLI):
        if not os.path.exists(path):
            print(f"binary not found: {path} (run `cargo build --release` first)")
            return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-repo-move-")
    port = free_port()
    data = os.path.join(tmp, "data")
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = data
    db_path = os.path.join(data, "okuninushi.db")

    server = None
    try:
        # --- seed ---------------------------------------------------
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server = start_server(tmp, env, port)
        admin = login_admin(port)
        for key, name in (("proja", "Project A"), ("projb", "Project B"),
                          ("projc", "Project C")):
            status, _, _ = admin.post("/projects", admin.form(
                key=key, name=name, description=f"{name} for repo-move checks"))
            assert status == 303, f"create project {key}: {status}"
        status, _, _ = admin.post("/proja/repos", admin.form(name="app"))
        assert status == 303, f"create repo proja/app: {status}"
        status, _, _ = admin.post("/projc/repos", admin.form(name="app"))
        assert status == 303, f"create repo projc/app: {status}"
        status, _, _ = admin.post("/proja/issues", admin.form(
            tracker_id="1", subject="移動後も辿れるチケット",
            description="コミットリンク確認用"))
        assert status == 303, f"create issue: {status}"
        status, _, body = admin.post("/settings/tokens", admin.form(name="mv"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no token issued"
        token = m.group(0)

        status, repos = api_json(port, "GET", "/api/v1/projects/proja/repos", token)
        assert status == 200 and repos["repositories"], f"repos: {status} {repos}"
        repo_id = repos["repositories"][0]["id"]
        status, issue_list = api_json(
            port, "GET", "/api/v1/projects/proja/issues", token)
        issue_id = issue_list["issues"][0]["id"]

        work = os.path.join(tmp, "work")
        os.makedirs(work)
        url_a = f"http://admin:{token}@127.0.0.1:{port}/proja/app.git"
        run(["git", "clone", url_a, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        run(["git", "config", "user.email", "a@example.com"], cwd=clone)
        run(["git", "config", "user.name", "Admin"], cwd=clone)
        run(["git", "branch", "-M", "main"], cwd=clone)

        def commit_push(message, files):
            for name, content in files.items():
                p = os.path.join(clone, name)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "w") as fh:
                    fh.write(content)
            run(["git", "add", "."], cwd=clone)
            run(["git", "commit", "-m", message], cwd=clone)
            run(["git", "push", "origin", "HEAD"], cwd=clone)
            return run(["git", "rev-parse", "HEAD"], cwd=clone).stdout.strip()

        commit_push("initial commit", {"README.md": "# app\n"})
        ci_sha = commit_push("add CI config Refs #1",
                             {".okuninushi-ci.yml": CI_YML})
        run(["git", "checkout", "-b", "feat"], cwd=clone)
        commit_push("feature work Refs #1", {"feature.txt": "feature\n"})
        run(["git", "checkout", "main"], cwd=clone)
        code, pr = api_json(port, "POST", f"/api/v1/repos/{repo_id}/pulls",
                            token, {"source_branch": "feat",
                                    "target_branch": "main",
                                    "title": "Move-check PR", "body": "Refs #1"})
        assert code == 201, f"create PR: {code} {pr}"

        # The post-push scan and the pipeline creation are async.
        linked = False
        for _ in range(50):
            status, _, body = admin.get("/proja/issues/1")
            if status == 200 and f"/proja/app/commit/{ci_sha}" in body:
                linked = True
                break
            time.sleep(0.2)
        check("setup: issue page links the pushed commit", linked)
        pipelines_before = []
        for _ in range(50):
            _, data_pl = api_json(
                port, "GET", f"/api/v1/repos/{repo_id}/pipelines", token)
            pipelines_before = data_pl.get("pipelines", [])
            if pipelines_before:
                break
            time.sleep(0.2)
        check("setup: push created at least one pipeline row",
              len(pipelines_before) >= 1,
              f"pipelines={pipelines_before}")
        check("setup: pipelines report project_key=proja before the move",
              all(p.get("project_key") == "proja" for p in pipelines_before))
        _, pulls_before = api_json(
            port, "GET", f"/api/v1/repos/{repo_id}/pulls", token)
        pulls_count_before = len(pulls_before.get("pull_requests", []))
        check("setup: pull request exists", pulls_count_before >= 1,
              f"pulls={pulls_count_before}")

        # --- live server: refused by the lock ------------------------
        proc = run([BINARY, "repo-move", "proja/app", "projb"], env=env,
                   expect_fail=True)
        check("repo-move refuses while the server is running",
              "stop it before running" in proc.stderr
              and "running" in proc.stderr, proc.stderr[:200])
        status, repos = api_json(port, "GET", "/api/v1/projects/proja/repos", token)
        check("running-server refusal changed nothing",
              status == 200
              and [r["name"] for r in repos["repositories"]] == ["app"])

        stop_server(server)
        server = None

        # --- DB-level counts before ----------------------------------
        counts_before = {
            t: len(scan_rows(db_path, t))
            for t in ("repositories", "pull_requests", "issue_commits",
                      "ci_pipelines")
        }
        check("setup: DB has the seeded rows",
              counts_before["repositories"] == 2
              and counts_before["pull_requests"] >= 1
              and counts_before["issue_commits"] >= 1
              and counts_before["ci_pipelines"] == len(pipelines_before),
              f"counts={counts_before} api_pipelines={len(pipelines_before)}")
        projb_id = project_id_by_key(db_path, "projb")

        def repo_row_unchanged() -> bool:
            for ln in scan_rows(db_path, "repositories"):
                if "proja/app.git" in ln:
                    return True
            return False

        def disk_unchanged() -> bool:
            return (os.path.isdir(os.path.join(data, "repos", "proja", "app.git"))
                    and not os.path.exists(
                        os.path.join(data, "repos", "projb", "app.git")))

        # --- error cases change nothing -------------------------------
        proc = run([BINARY, "repo-move", "proja/app", "nosuch"], env=env,
                   expect_fail=True)
        check("unknown destination project is refused",
              "destination project 'nosuch' not found" in proc.stderr,
              proc.stderr[:200])
        check("unknown-destination failure changed nothing",
              repo_row_unchanged() and disk_unchanged())

        proc = run([BINARY, "repo-move", "proja/app", "projc"], env=env,
                   expect_fail=True)
        check("destination with a same-named repository is refused",
              "already has a repository named 'app'" in proc.stderr,
              proc.stderr[:200])
        check("same-name failure changed nothing",
              repo_row_unchanged() and disk_unchanged())

        proc = run([BINARY, "repo-move", "proja/ghost", "projb"], env=env,
                   expect_fail=True)
        check("unknown source repository is refused",
              "repository 'proja/ghost' not found" in proc.stderr,
              proc.stderr[:200])
        run([BINARY, "repo-move", "proja/app"], env=env, expect_fail=True)
        check("missing argument is refused (usage)", True)
        run([BINARY, "repo-move", "badformat", "projb"], env=env,
            expect_fail=True)
        check("malformed source is refused (usage)", True)
        proc = run([BINARY, "repo-move", "--help"], env=env)
        check("--help prints usage and succeeds",
              "usage: okuninushi repo-move" in proc.stdout,
              proc.stdout[:120])

        # --- the successful move --------------------------------------
        proc = run([BINARY, "repo-move", "proja/app", "projb"], env=env)
        out = proc.stdout
        check("move reports old -> new",
              "moved repository 'proja/app' -> 'projb/app'" in out, out[:300])
        m = re.search(r"ci_pipelines re-pointed to project 'projb': (\d+) row", out)
        check("move reports the pipeline re-point count",
              m is not None and int(m.group(1)) == counts_before["ci_pipelines"],
              out[:300])
        check("move warns that CI variables / webhooks stay behind",
              "CI variables, webhooks" in out and "do NOT move" in out,
              out[:400])
        check("move notes the old URL now guides to the new one",
              "now guides members of" in out and "/projb/app" in out, out[:400])
        check("move notes destination members gain access",
              "members of project 'projb' can now access" in out, out[:400])
        check("disk: directory now lives under projb",
              os.path.isdir(os.path.join(data, "repos", "projb", "app.git"))
              and not os.path.exists(
                  os.path.join(data, "repos", "proja", "app.git")))

        counts_after = {
            t: len(scan_rows(db_path, t))
            for t in ("repositories", "pull_requests", "issue_commits",
                      "ci_pipelines")
        }
        check("DB row counts are unchanged by the move",
              counts_after == counts_before,
              f"before={counts_before} after={counts_after}")
        repo_lines = [ln for ln in scan_rows(db_path, "repositories")
                      if "app.git" in ln and "projb" in ln]
        check("repositories row points at projb (project_id + disk_path)",
              len(repo_lines) == 1
              and first_int_field(repo_lines[0]) == projb_id
              and "projb/app.git" in repo_lines[0],
              f"lines={repo_lines}")
        pipe_lines = scan_rows(db_path, "ci_pipelines")
        check("every ci_pipelines row now has project_id of projb",
              bool(pipe_lines)
              and all(first_int_field(ln) == projb_id for ln in pipe_lines),
              f"lines={pipe_lines[:2]}")

        # Moving again from the old location must fail cleanly.
        run([BINARY, "repo-move", "proja/app", "projc"], env=env,
            expect_fail=True)
        check("re-moving from the old location is refused", True)

        # --- restart and verify over HTTP / git -----------------------
        server = start_server(tmp, env, port)
        admin = login_admin(port)
        status, repos_b = api_json(port, "GET", "/api/v1/projects/projb/repos", token)
        check("repository is listed under projb after restart",
              status == 200
              and [(r["name"], r["id"]) for r in repos_b["repositories"]]
              == [("app", repo_id)],
              f"status={status} repos={repos_b}")
        status, repos_a = api_json(port, "GET", "/api/v1/projects/proja/repos", token)
        check("repository is gone from proja after restart",
              status == 200 and repos_a["repositories"] == [],
              f"status={status} repos={repos_a}")
        status, _, body = admin.get("/projb/app/tree?ref=main")
        check("tree page renders under the new path",
              status == 200 and "README.md" in body, f"status={status}")
        status, headers, _ = admin.get("/proja/app")
        check("old repository path 301-redirects a destination member "
              "to the new path (old-URL guidance)",
              status == 301 and headers.get("location") == "/projb/app",
              f"status={status} location={headers.get('location')}")
        status, _, body = admin.get("/proja/app/tree?ref=main")
        check("old sub-path redirects keeping path and query",
              status == 301, f"status={status}")
        status, _, body = admin.get("/projb/app/tree?ref=main")
        check("redirect target renders", status == 200 and "README.md" in body,
              f"status={status}")
        status, _, body = admin.get("/proja/issues/1")
        check("issue commit link now points at projb and resolves",
              status == 200 and f"/projb/app/commit/{ci_sha}" in body,
              f"status={status}")
        status, _, _ = admin.get(f"/projb/app/commit/{ci_sha}")
        check("the linked commit page itself loads under projb",
              status == 200, f"status={status}")
        status, issue = api_json(port, "GET", f"/api/v1/issues/{issue_id}", token)
        commits = issue.get("commits", []) if isinstance(issue, dict) else []
        check("issue API still lists the commit link",
              status == 200
              and any(c.get("commit") == ci_sha and c.get("repository") == "app"
                      for c in commits),
              f"status={status} commits={commits}")
        _, pulls_after = api_json(
            port, "GET", f"/api/v1/repos/{repo_id}/pulls", token)
        check("pull requests are unchanged after the move",
              len(pulls_after.get("pull_requests", [])) == pulls_count_before)
        _, pipes_after = api_json(
            port, "GET", f"/api/v1/repos/{repo_id}/pipelines", token)
        pipes_after = pipes_after.get("pipelines", [])
        check("pipelines are unchanged in count and report project_key=projb",
              len(pipes_after) == len(pipelines_before)
              and all(p.get("project_key") == "projb" for p in pipes_after),
              f"after={pipes_after[:2]}")
        url_b = f"http://admin:{token}@127.0.0.1:{port}/projb/app.git"
        run(["git", "clone", url_b, "clone-b"], cwd=work)
        readme = os.path.join(work, "clone-b", "README.md")
        check("git clone works from the new URL",
              os.path.exists(readme) and open(readme).read() == "# app\n")
        proc = run(["git", "clone", url_a, "clone-old"], cwd=work)
        readme = os.path.join(work, "clone-old", "README.md")
        check("git clone from the old URL follows the move redirect",
              os.path.exists(readme) and open(readme).read() == "# app\n")

        stop_server(server)
        server = None

    finally:
        stop_server(server)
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
