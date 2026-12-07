#!/usr/bin/env python3
"""Okuninushi cross-project Refs and history rescan checks.

Covers, against the real server binary:

  * push path (git_http::link_scanned_commits via PostPush)
    - `Refs beta#n` from a repo in alpha links the beta issue when
      the pusher is a writable (developer) member of beta
    - `Closes beta#n` closes the beta issue
    - a reference into a project the pusher is not a member of
      (gamma) is silently ignored
    - a keyed `@time` suffix records time on the target issue
    - plain `Refs #n` still links the repo's own project

  * CLI path (`okuninushi rescan-refs`, server stopped)
    - a commit pushed while neither pusher nor project owner was a
      member of the target project (delta) stays unlinked; a rescan
      in that state adds nothing
    - after `add-project-member` for the owner, a plain rescan adds
      the link only (no closing, no time entry)
    - a second rescan adds 0 links (idempotent)
    - `rescan-refs --apply-effects` then applies the closing
      transition — but records no time, because the link already
      exists (time is recorded only for newly created links)

  * web button (repo management page, project admins only)
    - the rescan section/form is rendered above the danger zone
    - submitting without the checkbox adds the link only and shows
      the counts; submitting with it applies the closing

Standard library only. Usage:

    cargo build --release
    python3 tests/rescan_refs_check.py [--keep]

Exit code 0 = all checks passed. Everything happens in a temporary
directory; the project's real data/ directory is never touched.
"""

from __future__ import annotations

import base64
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINARY = os.path.join(ROOT, "target", "release", "okuninushi")

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import (  # noqa: E402
    ADMIN_PW,
    Client,
    login_admin,
    start_server,
    stop_server,
)

USER_PW = "user-pass-123"

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def basic(login: str, secret: str) -> dict:
    return {
        "Authorization": "Basic "
        + base64.b64encode(f"{login}:{secret}".encode()).decode()
    }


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
        raise RuntimeError(
            f"command failed {cmd}: {(proc.stderr or proc.stdout).strip()[:400]}")
    return proc


def git(args, cwd, check_rc=True):
    return run(["git"] + args, cwd=cwd, check_rc=check_rc)


def wait_for(fn, timeout=6.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if fn():
            return True
        time.sleep(0.25)
    return fn()


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-rescan-")
    port = free_port()
    base_env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    base_env["OKUNINUSHI_DATA_DIR"] = data_dir

    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=base_env)
        server = start_server(tmp, base_env, port)
        admin = login_admin(port)

        def register(login_name: str) -> None:
            c = Client(port)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                login=login_name, display_name=login_name, password=USER_PW))
            assert status == 303, f"register {login_name}: {status}"

        def login(login_name: str, password: str = USER_PW) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(login=login_name, password=password))
            assert status == 303, f"login {login_name}: {status}"
            return c

        register("lead")
        register("dev")
        register("boss")
        lead = login("lead")
        dev = login("dev")

        # --- projects -------------------------------------------------
        # alpha is owned by `lead` (not a site admin), so the CLI
        # rescan's actor (the project owner) has no implicit rights
        # in other projects. beta/gamma/delta/zeta are admin's.
        status, _, _ = lead.post("/projects", lead.form(
            key="alpha", name="Alpha", description="repo project"))
        assert status == 303, f"create alpha: {status}"
        status, _, _ = lead.post("/alpha/repos", lead.form(name="app"))
        assert status == 303, f"create alpha/app: {status}"
        status, _, _ = lead.post("/alpha/members", lead.form(
            login="dev", role="developer"))
        assert status == 303, f"dev joins alpha: {status}"
        for key in ("beta", "gamma", "delta", "zeta"):
            status, _, _ = admin.post("/projects", admin.form(
                key=key, name=key.capitalize(), description="target project"))
            assert status == 303, f"create {key}: {status}"
        # boss: admin of alpha (so it may use the management page)
        # and a developer of zeta (so its rescan may link zeta) —
        # deliberately NOT a site admin, so the member-role
        # condition is what lets the web rescan through, and NOT a
        # member of beta/gamma/delta, so no other history reference
        # can add a link during the web phase and skew the counts.
        status, _, _ = lead.post("/alpha/members", lead.form(
            login="boss", role="admin"))
        assert status == 303, f"boss joins alpha: {status}"
        status, _, _ = admin.post("/zeta/members", admin.form(
            login="boss", role="developer"))
        assert status == 303, f"boss joins zeta: {status}"

        import http.client
        import json as json_mod
        import urllib.parse

        def api(method, path, payload=None):
            c = Client(port)
            body = None
            ct = None
            if payload is not None:
                body = json_mod.dumps(payload)
                ct = "application/json"
            status, _, raw = c.request(
                method, path, body=body,
                headers=basic("admin", ADMIN_PW), content_type=ct)
            try:
                return status, json_mod.loads(raw)
            except ValueError:
                return status, {}

        def make_issue(key: str, subject: str) -> int:
            status, created = api("POST", f"/api/v1/projects/{key}/issues",
                                  {"subject": subject})
            assert status == 201, f"issue {key}/{subject}: {status} {created}"
            return created["number"]

        def issue_info(key: str, number: int) -> dict:
            status, listing = api("GET", f"/api/v1/projects/{key}/issues")
            assert status == 200, f"list {key}: {status}"
            row = next(i for i in listing["issues"] if i["number"] == number)
            status, one = api("GET", f"/api/v1/issues/{row['id']}")
            assert status == 200, f"get issue {key}#{number}: {status}"
            return one

        alpha_issue = make_issue("alpha", "alpha own issue")
        beta_neg = make_issue("beta", "beta negative (pusher not member yet)")
        beta_refs = make_issue("beta", "beta refs target")
        beta_closes = make_issue("beta", "beta closes target")
        beta_time = make_issue("beta", "beta timed closes target")
        gamma_issue = make_issue("gamma", "gamma unreachable target")
        delta_issue = make_issue("delta", "delta CLI rescan target")
        zeta_issue = make_issue("zeta", "zeta web rescan target")
        check("setup: projects and issues created", True)

        # dev's API token (git Basic auth for pushes).
        status, _, body = dev.post("/settings/tokens", dev.form(name="rescan"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no token issued for dev"
        dev_token = m.group(0)

        # --- git work clone (pusher: dev) ------------------------------
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        clone_url = f"http://dev:{dev_token}@127.0.0.1:{port}/alpha/app.git"
        git(["clone", clone_url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        git(["config", "user.email", "dev@example.com"], cwd=clone)
        git(["config", "user.name", "dev"], cwd=clone)

        shas: dict[str, str] = {}

        def push_commit(fname: str, message: str, label: str) -> str:
            with open(os.path.join(clone, fname), "w") as fh:
                fh.write(f"{label}\n")
            git(["add", "."], cwd=clone)
            git(["commit", "-m", message], cwd=clone)
            proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
            assert proc.returncode == 0, f"push {label}: {proc.stderr[:200]}"
            sha = git(["rev-parse", "HEAD"], cwd=clone).stdout.strip()
            shas[label] = sha
            return sha

        with open(os.path.join(clone, "README.md"), "w") as fh:
            fh.write("# app\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "initial commit"], cwd=clone)
        git(["branch", "-M", "main"], cwd=clone)
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("setup: initial push", proc.returncode == 0, proc.stderr.strip()[:200])

        def issue_page_has_commit(key: str, number: int, sha: str) -> bool:
            status, _, body = admin.get(f"/{key}/issues/{number}")
            return status == 200 and f"/alpha/app/commit/{sha}" in body

        # --- push path: negative while dev is not a beta member -------
        sha = push_commit("n1.txt", f"Refs beta#{beta_neg}", "neg")
        time.sleep(2.0)  # post-push scan runs in the background
        check("push: cross ref from a non-member does not link",
              not issue_page_has_commit("beta", beta_neg, sha))

        # dev becomes a writable member of beta.
        status, _, _ = admin.post("/beta/members", admin.form(
            login="dev", role="developer"))
        assert status == 303, f"dev joins beta: {status}"

        sha = push_commit("r1.txt", f"Refs beta#{beta_refs}", "refs")
        check("push: Refs key#n links the other project's issue",
              wait_for(lambda: issue_page_has_commit("beta", beta_refs, sha)))

        sha = push_commit("c1.txt", f"Closes beta#{beta_closes}", "closes")
        check("push: Closes key#n closes the other project's issue",
              wait_for(lambda: issue_info("beta", beta_closes).get("status") == "完了"),
              f"status={issue_info('beta', beta_closes).get('status')}")

        sha = push_commit("g1.txt", f"Refs gamma#{gamma_issue}", "gamma")
        time.sleep(2.0)
        check("push: ref into a project the pusher is not a member of is ignored",
              not issue_page_has_commit("gamma", gamma_issue, sha))

        sha = push_commit("t1.txt", f"Closes beta#{beta_time} @2h", "timed")
        ok = wait_for(lambda: abs(
            (issue_info("beta", beta_time).get("spent_hours") or 0) - 2.0) < 1e-9)
        check("push: keyed @time records time on the target issue", ok,
              f"spent={issue_info('beta', beta_time).get('spent_hours')}")
        check("push: keyed Closes with @time also closes",
              issue_info("beta", beta_time).get("status") == "完了")

        sha = push_commit("s1.txt", f"Refs #{alpha_issue}", "self")
        check("push: plain Refs #n still links the repo's own project",
              wait_for(lambda: issue_page_has_commit("alpha", alpha_issue, sha)))

        # --- CLI path ---------------------------------------------------
        # delta: neither dev (pusher) nor lead (alpha's owner, the
        # CLI actor) is a member, so the push links nothing and a
        # rescan in the same state must also add nothing.
        sha = push_commit("d1.txt", f"Closes delta#{delta_issue} @1h", "delta")
        time.sleep(2.0)
        check("cli setup: push while nobody relevant is a delta member links nothing",
              not issue_page_has_commit("delta", delta_issue, sha))
        delta_sha = sha

        stop_server(server)
        server = None

        def rescan(*extra):
            return run([BINARY, "rescan-refs", "alpha/app", *extra],
                       env=base_env, check_rc=False)

        proc = rescan()
        check("cli: rescan runs with the server stopped", proc.returncode == 0,
              (proc.stderr or proc.stdout).strip()[:300])
        check("cli: rescan adds nothing while the owner is not a target member",
              "links added: 0" in proc.stdout, proc.stdout.strip()[:300])

        proc = run([BINARY, "add-project-member", "lead", "delta", "developer"],
                   env=base_env, check_rc=False)
        check("cli: add-project-member lead -> delta", proc.returncode == 0,
              (proc.stderr or proc.stdout).strip()[:200])

        proc = rescan()
        out = proc.stdout
        check("cli: plain rescan adds the link only",
              proc.returncode == 0 and "links added: 1" in out, out.strip()[:300])
        check("cli: plain rescan reports the skipped closing and time",
              "transitions applied: 0" in out and "transitions skipped: 1" in out
              and "time entries recorded: 0" in out
              and "time entries skipped: 1" in out, out.strip()[:300])
        check("cli: plain rescan reports the scanned commit count",
              re.search(r"scanned commits: [1-9]\d*", out) is not None,
              out.strip()[:200])

        proc = rescan()
        check("cli: re-running the plain rescan adds no duplicate links",
              proc.returncode == 0 and "links added: 0" in proc.stdout,
              proc.stdout.strip()[:300])

        server = start_server(tmp, base_env, port)
        admin = login_admin(port)
        info = issue_info("delta", delta_issue)
        check("cli: after the plain rescan the issue is linked but not closed",
              issue_page_has_commit("delta", delta_issue, delta_sha)
              and info.get("status") != "完了",
              f"status={info.get('status')}")
        check("cli: after the plain rescan no time was recorded",
              abs((info.get("spent_hours") or 0) - 0.0) < 1e-9,
              f"spent={info.get('spent_hours')}")
        stop_server(server)
        server = None

        proc = rescan("--apply-effects")
        out = proc.stdout
        check("cli: --apply-effects applies the closing, adds no link, records no time",
              proc.returncode == 0 and "links added: 0" in out
              and "transitions applied: 1" in out
              and "time entries recorded: 0" in out, out.strip()[:300])

        # A live server must make the CLI refuse.
        server = start_server(tmp, base_env, port)
        admin = login_admin(port)
        proc = rescan()
        check("cli: rescan refuses while a server is live",
              proc.returncode != 0 and "running" in (proc.stderr + proc.stdout),
              (proc.stderr or proc.stdout).strip()[:200])
        info = issue_info("delta", delta_issue)
        check("cli: --apply-effects closed the issue (time still unrecorded)",
              info.get("status") == "完了"
              and abs((info.get("spent_hours") or 0) - 0.0) < 1e-9,
              f"status={info.get('status')} spent={info.get('spent_hours')}")

        # --- web button -------------------------------------------------
        sha = push_commit("z1.txt", f"Closes zeta#{zeta_issue} @1.5h", "zeta")
        time.sleep(2.0)
        check("web setup: push links nothing in zeta (pusher not a member)",
              not issue_page_has_commit("zeta", zeta_issue, sha))
        zeta_sha = sha

        status, _, body = admin.get("/alpha/app/delete")
        check("web: management page shows the rescan form above the danger zone",
              status == 200 and 'action="/alpha/app/rescan-refs"' in body
              and 'name="apply_effects"' in body
              and body.index('action="/alpha/app/rescan-refs"')
              < body.index('class="danger-zone"'),
              f"status={status}")
        dev2 = login("dev")
        status, _, _ = dev2.get("/alpha/app/delete")
        check("web: management page (and its rescan form) is admin-only",
              status == 403, f"status={status}")

        boss = login("boss")
        status, _, body = boss.post("/alpha/app/rescan-refs", boss.form())
        check("web: rescan without the checkbox adds the link and shows counts",
              status == 200 and "追加した結び付け: 1" in body
              and "見送った完了遷移: 1" in body and "見送った工数: 1" in body,
              f"status={status}")
        info = issue_info("zeta", zeta_issue)
        check("web: link-only rescan leaves the issue open with no time",
              issue_page_has_commit("zeta", zeta_issue, zeta_sha)
              and info.get("status") != "完了"
              and abs((info.get("spent_hours") or 0) - 0.0) < 1e-9,
              f"status={info.get('status')} spent={info.get('spent_hours')}")

        status, _, body = boss.post(
            "/alpha/app/rescan-refs", boss.form(apply_effects="on"))
        check("web: rescan with the checkbox shows the applied closing",
              status == 200 and "適用した完了遷移: 1" in body
              and "追加した結び付け: 0" in body, f"status={status}")
        check("web: checkbox rescan closed the issue",
              wait_for(lambda: issue_info("zeta", zeta_issue).get("status") == "完了"))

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
