#!/usr/bin/env python3
"""Okuninushi fork feature checks (GitHub/GitLab-style forks).

Covers the full fork set:
  * fork creation from the web UI into another project, with the
    destination project's permissions and a name-collision error
    (never an overwrite)
  * "forked from" display on the fork, fork count + fork list on
    the source
  * the fork behaving as a normal repository (clone / push)
  * cross-repository pull requests: opened from the fork's branch
    on the upstream repository (web form), duplicate detection,
    review display (head repository badge), and merge upstream
  * API-created cross-repository PR (head_repo_id) + API merge,
    with head fields in the PR JSON
  * upstream sync ("Sync fork"): fast-forward when behind, a
    merge commit when diverged
  * fork-of-fork: the grandchild shows its direct source and
    belongs to the same fork network
  * deleting the head repository closes its open cross PRs;
    deleting the upstream detaches the fork (it becomes a root
    and keeps working)

Standard library only. Usage:

    cargo build --release
    python3 tests/fork_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import (  # noqa: E402
    ADMIN_PW,
    BINARY,
    Client,
    login_admin,
    start_server,
    stop_server,
)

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
        text=True, timeout=300,
    )
    if expect_fail:
        if proc.returncode == 0:
            raise RuntimeError(f"command unexpectedly succeeded {cmd}")
    elif proc.returncode != 0:
        raise RuntimeError(
            f"command failed {cmd}: {(proc.stderr or proc.stdout).strip()[:400]}")
    return proc


def git(args, cwd):
    return run(["git"] + args, cwd=cwd)


def api(port, method, path, token, payload=None):
    c = Client(port)
    body = json.dumps(payload) if payload is not None else None
    status, _, raw = c.request(
        method, path, body=body,
        headers={"Authorization": f"Bearer {token}"},
        content_type="application/json" if payload is not None else None,
    )
    try:
        return status, json.loads(raw)
    except Exception:
        return status, {}


def repo_id(port, token, key, name):
    status, data = api(port, "GET", f"/api/v1/projects/{key}/repos", token)
    assert status == 200, f"repos of {key}: {status} {data}"
    for r in data["repositories"]:
        if r["name"] == name:
            return r["id"]
    raise AssertionError(f"repo {key}/{name} not found in {data}")


def write_file(path, text):
    with open(path, "w") as fh:
        fh.write(text)


def commit_all(repo_dir, message):
    git(["add", "."], cwd=repo_dir)
    git(["commit", "-m", message], cwd=repo_dir)


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-fork-")
    port = free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server = start_server(tmp, env, port)
        admin = login_admin(port)
        for key in ("up", "down"):
            status, _, _ = admin.post("/projects", admin.form(
                key=key, name=key.upper(), description="fork checks"))
            assert status == 303, f"create project {key}: {status}"
        status, _, _ = admin.post("/up/repos", admin.form(name="app"))
        assert status == 303, f"create repo: {status}"
        status, _, body = admin.post("/settings/tokens", admin.form(name="fork"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no token issued"
        token = m.group(0)

        def clone_url(key, name):
            return f"http://admin:{token}@127.0.0.1:{port}/{key}/{name}.git"

        work = os.path.join(tmp, "work")
        os.makedirs(work)

        # --- seed the upstream repository -------------------------
        git(["clone", clone_url("up", "app"), "up-seed"], cwd=work)
        seed = os.path.join(work, "up-seed")
        git(["config", "user.email", "a@example.com"], cwd=seed)
        git(["config", "user.name", "Admin"], cwd=seed)
        write_file(os.path.join(seed, "README.md"), "# app v1\n")
        commit_all(seed, "v1")
        git(["branch", "-M", "main"], cwd=seed)
        git(["push", "origin", "main"], cwd=seed)
        check("seed: upstream has main with v1", True)

        # --- fork creation -----------------------------------------
        status, _, body = admin.get("/up/app/fork")
        check("fork page renders with a destination select",
              status == 200 and 'name="dest_project_id"' in body,
              f"status={status}")
        m = re.search(r'<option value="(\d+)"[^>]*>[^<]*\(down\)</option>', body)
        assert m, "down project not offered as a fork destination"
        down_pid = m.group(1)
        status, headers, _ = admin.post("/up/app/fork", admin.form(
            dest_project_id=down_pid, name="app"))
        check("fork creation redirects to the new repository",
              status == 303 and headers.get("location") == "/down/app",
              f"status={status} location={headers.get('location')}")
        fork_id = repo_id(port, token, "down", "app")
        up_id = repo_id(port, token, "up", "app")
        check("fork is registered as its own repository",
              isinstance(fork_id, int) and fork_id != up_id)

        status, _, body = admin.get("/down/app")
        check("fork shows 'forked from' with a link to the source",
              status == 200 and "フォーク元" in body
              and 'href="/up/app"' in body, f"status={status}")
        status, _, body = admin.get("/up/app")
        check("source header shows the fork count",
              status == 200 and "フォーク 1 件" in body, f"status={status}")
        status, _, body = admin.get("/up/app/forks")
        check("source fork list names the fork",
              status == 200 and 'href="/down/app"' in body,
              f"status={status}")

        # Name collision: error, never an overwrite.
        status, _, body = admin.post("/up/app/fork", admin.form(
            dest_project_id=down_pid, name="app"))
        check("forking onto an existing name is refused with an error",
              status == 200 and "同名のリポジトリが既にあります" in body,
              f"status={status}")

        # --- the fork is a normal repository ------------------------
        git(["clone", clone_url("down", "app"), "fork-work"], cwd=work)
        fork_work = os.path.join(work, "fork-work")
        git(["config", "user.email", "a@example.com"], cwd=fork_work)
        git(["config", "user.name", "Admin"], cwd=fork_work)
        readme = open(os.path.join(fork_work, "README.md")).read()
        check("fork clones with the source content", readme == "# app v1\n")
        git(["checkout", "-b", "fix"], cwd=fork_work)
        write_file(os.path.join(fork_work, "fix.txt"), "the fix\n")
        commit_all(fork_work, "fix change")
        git(["push", "origin", "fix"], cwd=fork_work)
        check("push to the fork works", True)

        # --- cross-repository PR (web) -------------------------------
        status, _, body = admin.get(
            f"/up/app/pulls/new?head_repo={fork_id}")
        check("PR form offers the fork's branches for a cross PR",
              status == 200 and 'value="fix"' in body
              and 'name="head_repo"' in body,
              f"status={status}")
        status, headers, _ = admin.post("/up/app/pulls", admin.form(
            head_repo_id=str(fork_id), source_branch="fix",
            target_branch="main", title="Fix from the fork",
            body="please merge"))
        loc = headers.get("location", "")
        m = re.match(r"/up/app/pulls/(\d+)$", loc)
        check("cross-repository PR is created on the upstream",
              status == 303 and m is not None,
              f"status={status} location={loc}")
        pr1 = int(m.group(1)) if m else 0
        status, _, body = admin.get(f"/up/app/pulls/{pr1}")
        check("PR page shows the fork head badge and source",
              status == 200 and "フォークからのプルリクエスト" in body
              and "フォーク down/app のブランチから" in body,
              f"status={status}")
        check("PR diff shows the fork's change",
              status == 200 and "fix.txt" in body, f"status={status}")
        status, _, _ = admin.post("/up/app/pulls", admin.form(
            head_repo_id=str(fork_id), source_branch="fix",
            target_branch="main", title="duplicate", body=""))
        check("a duplicate cross PR is refused", status == 400,
              f"status={status}")

        # Merge it upstream.
        status, _, _ = admin.post(f"/up/app/pulls/{pr1}/merge",
                                  admin.form(method="merge"))
        check("upstream merge of the cross PR succeeds",
              status == 303, f"status={status}")
        git(["clone", clone_url("up", "app"), "up-after"], cwd=work)
        check("merged change is on the upstream main",
              os.path.exists(os.path.join(work, "up-after", "fix.txt")))

        # --- sync fork: fast-forward --------------------------------
        git(["pull", "origin", "main"], cwd=seed)
        write_file(os.path.join(seed, "v2.txt"), "v2\n")
        commit_all(seed, "v2")
        git(["push", "origin", "main"], cwd=seed)
        status, _, body = admin.post("/down/app/sync-upstream", admin.form())
        check("sync fast-forwards a merely-behind fork",
              status == 200 and "早送りで同期しました" in body,
              f"status={status}")
        git(["clone", clone_url("down", "app"), "fork-v2"], cwd=work)
        check("fork has the upstream v2 after the sync",
              os.path.exists(os.path.join(work, "fork-v2", "v2.txt")))

        # --- sync fork: diverged -> merge commit ---------------------
        git(["checkout", "main"], cwd=fork_work)
        git(["pull", "origin", "main"], cwd=fork_work)
        write_file(os.path.join(fork_work, "fork-only.txt"), "fork side\n")
        commit_all(fork_work, "fork side change")
        git(["push", "origin", "main"], cwd=fork_work)
        write_file(os.path.join(seed, "up-only.txt"), "up side\n")
        commit_all(seed, "up side change")
        git(["push", "origin", "main"], cwd=seed)
        status, _, body = admin.post("/down/app/sync-upstream", admin.form())
        check("sync of a diverged fork creates a merge commit",
              status == 200 and "マージコミットを作って同期しました" in body,
              f"status={status}")
        git(["clone", clone_url("down", "app"), "fork-v3"], cwd=work)
        check("synced fork carries both sides' changes",
              os.path.exists(os.path.join(work, "fork-v3", "fork-only.txt"))
              and os.path.exists(os.path.join(work, "fork-v3", "up-only.txt")))
        status, _, body = admin.post("/down/app/sync-upstream", admin.form())
        check("a second sync is a no-op (already up to date)",
              status == 200 and "既に最新でした" in body,
              f"status={status}")

        # --- fork of a fork -------------------------------------------
        status, _, body = admin.get("/down/app/fork")
        m = re.search(r'<option value="(\d+)"[^>]*>[^<]*\(up\)</option>', body)
        assert m, "up project not offered for the fork of the fork"
        up_pid = m.group(1)
        status, headers, _ = admin.post("/down/app/fork", admin.form(
            dest_project_id=up_pid, name="app2"))
        check("fork of a fork is created",
              status == 303 and headers.get("location") == "/up/app2",
              f"status={status} location={headers.get('location')}")
        status, _, body = admin.get("/up/app2")
        check("grandchild fork shows its direct source",
              status == 200 and "フォーク元" in body
              and 'href="/down/app"' in body, f"status={status}")
        app2_id = repo_id(port, token, "up", "app2")

        # --- cross-repository PR via the API --------------------------
        git(["clone", clone_url("up", "app2"), "app2-work"], cwd=work)
        app2_work = os.path.join(work, "app2-work")
        git(["config", "user.email", "a@example.com"], cwd=app2_work)
        git(["config", "user.name", "Admin"], cwd=app2_work)
        git(["checkout", "-b", "api-fix"], cwd=app2_work)
        write_file(os.path.join(app2_work, "api.txt"), "via api\n")
        commit_all(app2_work, "api fix")
        git(["push", "origin", "api-fix"], cwd=app2_work)
        status, data = api(port, "POST", f"/api/v1/repos/{up_id}/pulls",
                           token, {"source_branch": "api-fix",
                                   "target_branch": "main",
                                   "title": "API cross PR",
                                   "head_repo_id": app2_id})
        check("API creates a cross-repository PR with head fields",
              status == 201
              and data.get("head_repository_id") == app2_id
              and data.get("head_project_key") == "up"
              and data.get("head_repository") == "app2",
              f"status={status} data={data}")
        pr2_id = data.get("id", 0)
        status, data = api(port, "POST",
                           f"/api/v1/pulls/{pr2_id}/merge",
                           token, {"method": "merge"})
        check("API merges the cross-repository PR",
              status == 200 and data.get("status") == "merged",
              f"status={status} data={data}")
        git(["clone", clone_url("up", "app"), "up-final"], cwd=work)
        check("API-merged change is on the upstream main",
              os.path.exists(os.path.join(work, "up-final", "api.txt")))

        # --- deleting the head repo closes its open cross PRs ---------
        git(["checkout", "-b", "fix3"], cwd=fork_work)
        write_file(os.path.join(fork_work, "fix3.txt"), "third\n")
        commit_all(fork_work, "third change")
        git(["push", "origin", "fix3"], cwd=fork_work)
        status, headers, _ = admin.post("/up/app/pulls", admin.form(
            head_repo_id=str(fork_id), source_branch="fix3",
            target_branch="main", title="third", body=""))
        m = re.match(r"/up/app/pulls/(\d+)$", headers.get("location", ""))
        assert m, f"third cross PR not created: {status}"
        pr3 = int(m.group(1))
        status, _, _ = admin.post("/down/app/delete",
                                  admin.form(confirm_name="app"))
        check("fork deletion accepted", status == 303, f"status={status}")
        status, data = api(port, "GET", f"/api/v1/repos/{up_id}/pulls", token)
        pr3_state = [p for p in data.get("pull_requests", [])
                     if p.get("number") == pr3]
        check("deleting the head repository closes its open cross PR",
              status == 200 and pr3_state
              and pr3_state[0].get("status") == "closed",
              f"status={status} pr3={pr3_state}")
        status, _, _ = admin.get("/down/app")
        check("deleted fork is gone", status == 404, f"status={status}")

        # --- deleting the upstream detaches the fork ------------------
        status, _, body = admin.get("/up/app/fork")
        m = re.search(r'<option value="(\d+)"[^>]*>[^<]*\(up\)</option>', body)
        assert m, "up project not offered"
        status, headers, _ = admin.post("/up/app/fork", admin.form(
            dest_project_id=m.group(1), name="app-copy"))
        assert status == 303, f"app-copy fork: {status}"
        status, _, body = admin.get("/up/app-copy")
        check("same-project fork shows its source",
              status == 200 and "フォーク元" in body
              and 'href="/up/app"' in body, f"status={status}")
        status, _, _ = admin.post("/up/app/delete",
                                  admin.form(confirm_name="app"))
        check("upstream deletion accepted", status == 303,
              f"status={status}")
        status, _, body = admin.get("/up/app-copy")
        check("fork survives the upstream deletion as a root",
              status == 200 and "フォーク元" not in body,
              f"status={status}")
        git(["clone", clone_url("up", "app-copy"), "copy-clone"], cwd=work)
        check("detached fork still clones",
              os.path.exists(os.path.join(work, "copy-clone", "README.md")))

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
