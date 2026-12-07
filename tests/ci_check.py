#!/usr/bin/env python3
"""Okuninushi CI/CD end-to-end checks.

Starts the release binary against a throwaway data directory and
drives the whole CI surface:

  runner registration (admin UI, one-time token) -> push trigger ->
  fake-runner claim/log/finish over the runner API (stage gating,
  allow_failure, secret masking) -> protected variables -> REST
  manual run / rerun / cancel -> config-error pipeline -> the
  ci_required merge gate -> CI-triggered auto-merge (success and
  failure paths) -> a real hayatama/runner.py subprocess run ->
  runner-token scope security checks.

Standard library only. Usage:

    cargo build --release
    python3 tests/ci_check.py [--keep]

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
RUNNER = os.path.join(ROOT, "hayatama", "runner.py")
FIXTURE = os.path.join(ROOT, "tests", "fixtures", "okuninushi-ci.yml")

ADMIN_PW = "admin-pass-123"
USER_PW = "user-pass-123"
SECRET_VALUE = "s3cr3t-value-12345"
PROTECTED_VALUE = "protected-value-6789"

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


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


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-ci-")
    port = free_port()
    base_env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    base_env["OKUNINUSHI_DATA_DIR"] = data_dir
    # Shrink the no-runner expiry for the suite (production default
    # is 24h): pipelines nobody claims must flip to error quickly.
    base_env["OKUNINUSHI_CI_UNCLAIMED_TIMEOUT_SECS"] = "6"

    server = None
    runner_proc = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=base_env)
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

        # --- project / repo -----------------------------------------
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="ci checks"))
        assert status == 303, f"project creation: {status}"
        status, _, _ = admin.post("/demo/members", admin.form(
            login="dev", role="developer"))
        assert status == 303, f"add member: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        check("repository creation", status == 303, f"status={status}")
        status, _, body = admin.post("/settings/tokens", admin.form(name="ci-e2e"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        check("admin API token issued", status == 200 and m is not None)
        admin_token = m.group(0) if m else ""
        _, repos = api_json(port, "GET", "/api/v1/projects/demo/repos", bearer(admin_token))
        repo_id = repos["repositories"][0]["id"]

        # --- runner registration via the admin UI --------------------
        status, _, body = admin.post("/admin/runners", admin.form(
            name="fake-runner", description="driven by ci_check.py"))
        m = re.search(r"okuninushi-ci_[0-9a-f]{64}", body)
        check("runner registration shows the token once",
              status == 200 and m is not None)
        runner_token = m.group(0) if m else ""
        status, _, body = admin.get("/admin/runners")
        check("runner token is not shown again in the list",
              status == 200 and runner_token not in body and "fake-runner" in body)
        status, _, _ = api(port, "POST", "/api/v1/ci/runners/heartbeat",
                           bearer(runner_token), {})
        check("runner heartbeat accepts the runner token", status == 200,
              f"status={status}")

        # --- git helpers ----------------------------------------------
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        clone_url = f"http://admin:{admin_token}@127.0.0.1:{port}/demo/app.git"
        git(["clone", clone_url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        git(["config", "user.email", "a@example.com"], cwd=clone)
        git(["config", "user.name", "Admin"], cwd=clone)
        git(["branch", "-M", "main"], cwd=clone)

        def commit_push(message: str, files: dict[str, str]) -> str:
            for name, content in files.items():
                path = os.path.join(clone, name)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w") as fh:
                    fh.write(content)
            git(["add", "."], cwd=clone)
            git(["commit", "-m", message], cwd=clone)
            proc = git(["push", "origin", "HEAD"], cwd=clone, check_rc=False)
            assert proc.returncode == 0, f"push failed: {proc.stderr[:300]}"
            return git(["rev-parse", "HEAD"], cwd=clone).stdout.strip()

        def list_pipelines() -> list:
            _, data = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pipelines",
                               bearer(admin_token))
            return data.get("pipelines", [])

        def wait_pipeline(pred, timeout=15.0):
            deadline = time.time() + timeout
            while time.time() < deadline:
                for p in list_pipelines():
                    if pred(p):
                        return p
                time.sleep(0.3)
            return None

        # --- push without a config: no pipeline -----------------------
        commit_push("readme only", {"README.md": "# app\n"})
        time.sleep(1.5)
        check("push without .okuninushi-ci.yml creates no pipeline",
              list_pipelines() == [])

        # --- push with a config: pipeline + stage gating ---------------
        with open(FIXTURE) as fh:
            config_a = fh.read()
        sha2 = commit_push("add CI config", {".okuninushi-ci.yml": config_a})
        p1 = wait_pipeline(lambda p: p["sha"] == sha2 and p["event"] == "push")
        check("push creates a pipeline", p1 is not None)
        assert p1 is not None
        _, detail = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pipelines",
                             bearer(admin_token))
        check("pipeline starts pending", p1["status"] == "pending",
              p1["status"])

        def claim():
            status, _, body = api(port, "GET", "/api/v1/ci/jobs/next",
                                  bearer(runner_token))
            if status == 204:
                return None
            assert status == 200, f"claim: {status} {body[:200]}"
            return json.loads(body)

        def finish(job_id, status, exit_code=0):
            code, _ = api_json(port, "POST", f"/api/v1/ci/jobs/{job_id}/finish",
                               bearer(runner_token),
                               {"status": status, "exit_code": exit_code})
            assert code == 200, f"finish {job_id}: {code}"

        def send_log(job_id, text):
            code, data = api_json(port, "POST", f"/api/v1/ci/jobs/{job_id}/log",
                                  bearer(runner_token), {"text": text})
            assert code == 200, f"log {job_id}: {code}"
            return data

        job = claim()
        check("first claim returns a build-stage job",
              job is not None and job["job_name"] in ("compile", "lint"),
              str(job)[:200] if job else "none")
        first = job
        job2 = claim()
        check("second build-stage job is claimable in parallel",
              job2 is not None and job2["job_name"] in ("compile", "lint")
              and job2["job_id"] != first["job_id"])
        third = claim()
        check("test-stage job is not claimable while build runs",
              third is None)
        # Built-in env vars ride along with the job spec.
        check("job spec carries built-in env vars",
              first["env"].get("OKUNINUSHI_CI") == "1"
              and first["env"].get("OKUNINUSHI_SHA") == sha2
              and first["env"].get("CI_PIPELINE_SOURCE") == "push",
              str(first["env"])[:200])
        # Log with a secret-looking value; masking is checked after
        # the variable exists (below), so here just verify storage.
        send_log(first["job_id"], "compiling main.c\nall good\n")
        finish(first["job_id"], "success")
        finish(job2["job_id"], "failed", 3)  # lint: allow_failure
        job3 = claim()
        check("test-stage job unlocks after build (allow_failure tolerated)",
              job3 is not None and job3["job_name"] == "unit",
              str(job3)[:200] if job3 else "none")
        finish(job3["job_id"], "success")
        p1 = wait_pipeline(lambda p: p["id"] == p1["id"] and p["status"] == "success",
                           timeout=10)
        check("pipeline succeeds with an allow_failure failure inside",
              p1 is not None and p1["status"] == "success")
        status, _, body = admin.get(f"/demo/app/pipelines/{p1['number']}")
        check("pipeline detail page renders jobs",
              status == 200 and "compile" in body and "unit" in body)
        # The stored log is readable on the log page.
        _, detail = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pipelines",
                             bearer(admin_token))
        status, _, body = admin.get(
            f"/demo/app/pipelines/{p1['number']}/jobs/{first['job_id']}/log")
        check("job log page shows the uploaded log",
              status == 200 and "compiling main.c" in body)

        # --- project variables: protected filtering + masking ----------
        status, _, _ = admin.post("/demo/settings/ci_variables", admin.form(
            key="SECRET_X", value=SECRET_VALUE, masked="on"))
        assert status == 303, f"set SECRET_X: {status}"
        status, _, _ = admin.post("/demo/settings/ci_variables", admin.form(
            key="PROTECTED_Y", value=PROTECTED_VALUE, protected="on"))
        assert status == 303, f"set PROTECTED_Y: {status}"
        status, _, body = admin.get("/demo/settings")
        check("variable values are never re-displayed in settings",
              SECRET_VALUE not in body and PROTECTED_VALUE not in body
              and "SECRET_X" in body)
        # Manual run on main (default branch): protected included.
        code, manual = api_json(port, "POST", f"/api/v1/repos/{repo_id}/pipelines",
                                bearer(admin_token), {"ref": "main"})
        check("manual run creates a pipeline", code == 201, f"code={code}")
        spec = claim()
        check("protected variable reaches a default-branch manual run",
              spec is not None
              and spec["env"].get("PROTECTED_Y") == PROTECTED_VALUE
              and spec["env"].get("SECRET_X") == SECRET_VALUE,
              str(spec["env"])[:200] if spec else "none")
        check("masked values are listed for the runner",
              spec is not None and SECRET_VALUE in spec.get("masked_values", []))
        # Upload a log containing the secret: the stored log is masked.
        send_log(spec["job_id"], f"token is {SECRET_VALUE} ok\n")
        finish(spec["job_id"], "success")
        # Drain the rest of the manual pipeline.
        while True:
            nxt = claim()
            if nxt is None:
                break
            finish(nxt["job_id"], "success")
        status, _, body = admin.get(
            f"/demo/app/pipelines/{manual['number']}/jobs/{spec['job_id']}/log")
        check("masked secret never reaches the stored log",
              SECRET_VALUE not in body and "***" in body)
        # A feature-branch push must NOT receive the protected var.
        git(["checkout", "-b", "feat-vars"], cwd=clone)
        sha_feat = commit_push("feature work", {"feature.txt": "x\n"})
        pf = wait_pipeline(lambda p: p["sha"] == sha_feat and p["event"] == "push")
        check("feature push creates a pipeline", pf is not None)
        spec = claim()
        check("protected variable is withheld from feature branches",
              spec is not None and "PROTECTED_Y" not in spec["env"]
              and spec["env"].get("SECRET_X") == SECRET_VALUE,
              str(spec["env"])[:200] if spec else "none")
        finish(spec["job_id"], "success")
        while True:
            nxt = claim()
            if nxt is None:
                break
            finish(nxt["job_id"], "success")
        git(["checkout", "main"], cwd=clone)

        # --- config error pipeline --------------------------------------
        sha_bad = commit_push("bad config", {".okuninushi-ci.yml": "version: 2\njobs:\n  a:\n    script:\n      - x\n"})
        pe = wait_pipeline(lambda p: p["sha"] == sha_bad and p["status"] == "error")
        check("invalid config yields an error pipeline with a line number",
              pe is not None and "line" in pe["message"],
              pe["message"] if pe else "none")
        commit_push("restore config", {".okuninushi-ci.yml": config_a})
        pr_restore = wait_pipeline(lambda p: p["event"] == "push" and p["status"] == "pending")
        # Drain it so later claims stay deterministic.
        while True:
            nxt = claim()
            if nxt is None:
                break
            finish(nxt["job_id"], "success")

        # --- rerun + cancel ----------------------------------------------
        code, rerun = api_json(port, "POST", f"/api/v1/pipelines/{p1['id']}/rerun",
                               bearer(admin_token), {})
        check("rerun creates a new pipeline for the same commit",
              code == 201 and rerun["sha"] == p1["sha"]
              and rerun["number"] != p1["number"],
              f"code={code}")
        code, canceled = api_json(port, "POST",
                                  f"/api/v1/pipelines/{rerun['id']}/cancel",
                                  bearer(admin_token), {})
        check("cancel marks the pipeline canceled",
              code == 200 and canceled["status"] == "canceled",
              f"code={code} {canceled.get('status')}")
        check("canceled pipeline offers no jobs", claim() is None)

        # --- ci_required merge gate ---------------------------------------
        status, _, _ = admin.post("/demo/settings/ci_required", admin.form(
            repository_id=str(repo_id), ci_required="on"))
        check("ci_required can be enabled", status == 303, f"status={status}")
        git(["checkout", "-b", "feat-gate"], cwd=clone)
        commit_push("gate feature", {"gate.txt": "1\n"})
        code, pr = api_json(port, "POST", f"/api/v1/repos/{repo_id}/pulls",
                            bearer(admin_token),
                            {"source_branch": "feat-gate", "target_branch": "main",
                             "title": "Gate PR", "body": ""})
        check("PR created via API", code == 201, f"code={code} {pr}")
        pr_id = pr["id"]
        pr_pipeline = wait_pipeline(
            lambda p: p["event"] == "pull_request" and p["pr_id"] == pr_id)
        check("PR creation triggers a pull_request pipeline",
              pr_pipeline is not None)
        code, err = api_json(port, "POST", f"/api/v1/pulls/{pr_id}/merge",
                             bearer(admin_token), {})
        check("merge is blocked while CI has not succeeded (409)",
              code == 409 and "CI" in str(err), f"code={code} {err}")
        # Run the PR pipeline (and the branch push pipeline) green.
        while True:
            nxt = claim()
            if nxt is None:
                break
            finish(nxt["job_id"], "success")
        p_done = wait_pipeline(
            lambda p: p["id"] == pr_pipeline["id"] and p["status"] == "success")
        check("PR pipeline succeeds", p_done is not None)
        code, merged = api_json(port, "POST", f"/api/v1/pulls/{pr_id}/merge",
                                bearer(admin_token), {})
        check("merge succeeds once CI is green", code == 200, f"code={code}")
        merge_sha = merged.get("merged_sha") or ""
        pm = wait_pipeline(lambda p: p["event"] == "push" and p["ref"] == "main"
                           and p["id"] != pr_pipeline["id"]
                           and p["status"] in ("pending", "running", "success"))
        check("merge completion enqueues a push pipeline for main",
              pm is not None)
        while True:
            nxt = claim()
            if nxt is None:
                break
            finish(nxt["job_id"], "success")
        git(["checkout", "main"], cwd=clone)
        git(["fetch", "--quiet", "origin"], cwd=clone)
        git(["reset", "--hard", "--quiet", "origin/main"], cwd=clone)

        # --- CI-triggered auto-merge: success path -------------------------
        git(["checkout", "-b", "feat-auto"], cwd=clone)
        commit_push("auto feature", {"auto.txt": "1\n"})
        code, pr2 = api_json(port, "POST", f"/api/v1/repos/{repo_id}/pulls",
                             bearer(admin_token),
                             {"source_branch": "feat-auto", "target_branch": "main",
                              "title": "Auto PR", "body": ""})
        assert code == 201, f"PR2: {code}"
        pr2_id, pr2_number = pr2["id"], pr2["number"]
        wait_pipeline(lambda p: p["event"] == "pull_request" and p["pr_id"] == pr2_id)
        status, _, _ = admin.post(f"/demo/app/pulls/{pr2_number}/auto-merge",
                                  admin.form(method="merge"))
        check("auto-merge can be armed while CI is pending",
              status == 303, f"status={status}")
        while True:
            nxt = claim()
            if nxt is None:
                break
            finish(nxt["job_id"], "success")
        deadline = time.time() + 15
        merged2 = None
        while time.time() < deadline:
            _, got = api_json(port, "GET", f"/api/v1/pulls/{pr2_id}",
                              bearer(admin_token))
            if got.get("status") == "merged":
                merged2 = got
                break
            time.sleep(0.3)
        check("CI success triggers the armed auto-merge", merged2 is not None)
        _, got = api_json(port, "GET", f"/api/v1/pulls/{pr2_id}", bearer(admin_token))
        comments = " ".join(c.get("body", "") for c in got.get("comments", []))
        check("auto-merge by CI leaves a note on the PR",
              "CI" in comments and ("自動マージ" in comments or "Auto-merge" in comments),
              comments[:200])
        # Drain the merge-completion pipeline for main.
        while True:
            nxt = claim()
            if nxt is None:
                break
            finish(nxt["job_id"], "success")
        git(["checkout", "main"], cwd=clone)
        git(["fetch", "--quiet", "origin"], cwd=clone)
        git(["reset", "--hard", "--quiet", "origin/main"], cwd=clone)

        # --- CI-triggered auto-merge: failure path --------------------------
        git(["checkout", "-b", "feat-auto-fail"], cwd=clone)
        commit_push("auto fail feature", {"autofail.txt": "1\n"})
        code, pr3 = api_json(port, "POST", f"/api/v1/repos/{repo_id}/pulls",
                             bearer(admin_token),
                             {"source_branch": "feat-auto-fail",
                              "target_branch": "main",
                              "title": "Auto Fail PR", "body": ""})
        assert code == 201, f"PR3: {code}"
        pr3_id, pr3_number = pr3["id"], pr3["number"]
        wait_pipeline(lambda p: p["event"] == "pull_request" and p["pr_id"] == pr3_id)
        status, _, _ = admin.post(f"/demo/app/pulls/{pr3_number}/auto-merge",
                                  admin.form(method="merge"))
        assert status == 303, f"arm PR3: {status}"
        # Fail the first-stage job of BOTH pipelines for this commit
        # (the branch push pipeline and the PR pipeline): the gate
        # reads the newest pipeline for the SHA, so both must fail
        # for the outcome to be unambiguously red. Later stages skip.
        while True:
            nxt = claim()
            if nxt is None:
                break
            if nxt["job_name"] == "compile":
                finish(nxt["job_id"], "failed", 1)
            else:
                finish(nxt["job_id"], "success")
        deadline = time.time() + 15
        note_found = False
        while time.time() < deadline:
            _, got = api_json(port, "GET", f"/api/v1/pulls/{pr3_id}",
                              bearer(admin_token))
            comments = " ".join(c.get("body", "") for c in got.get("comments", []))
            if "CI" in comments and ("取り消し" in comments or "canceled" in comments):
                note_found = True
                break
            if got.get("status") == "merged":
                break
            time.sleep(0.3)
        _, got = api_json(port, "GET", f"/api/v1/pulls/{pr3_id}", bearer(admin_token))
        check("CI failure disarms auto-merge with a note, PR stays open",
              note_found and got.get("status") == "open",
              f"note={note_found} status={got.get('status')}")
        git(["checkout", "main"], cwd=clone)

        # --- no-runner expiry ------------------------------------------------
        # A pipeline nobody claims must terminate as error with a
        # visible reason (suite shrinks the 24h default to 6s), and
        # the ci_required gate must read it as a failure, not wait
        # forever.
        git(["checkout", "-b", "feat-norunner"], cwd=clone)
        commit_push("no runner change", {"README.md": "# demo\nno runner change\n"})
        code, pr4 = api_json(port, "POST", f"/api/v1/repos/{repo_id}/pulls",
                             bearer(admin_token),
                             {"source_branch": "feat-norunner",
                              "target_branch": "main", "title": "No runner PR"})
        assert code == 201, f"create PR4: {code} {pr4}"
        pr4_id, pr4_number = pr4["id"], pr4["number"]
        wait_pipeline(lambda p: p["event"] == "pull_request" and p["pr_id"] == pr4_id)
        time.sleep(7)  # nobody claims anything; the pipeline goes stale
        _, _, pr_page = admin.get(f"/demo/app/pulls/{pr4_number}")
        check("PR checks show the no-runner reason",
              "no runner" in pr_page)
        stale = wait_pipeline(
            lambda p: p["event"] == "pull_request" and p["pr_id"] == pr4_id
            and p["status"] == "error", timeout=10)
        check("unclaimed pipeline terminates as error", stale is not None)
        code, merged = api_json(port, "POST", f"/api/v1/pulls/{pr4_id}/merge",
                                bearer(admin_token), {"method": "merge"})
        check("gate treats the expired pipeline as failed (409)",
              code == 409 and "CI" in str(merged.get("error", "")),
              f"code={code} body={merged}")
        git(["checkout", "main"], cwd=clone)

        # --- runner project scope -------------------
        # A runner whose scope lists only some projects must not
        # claim jobs from the others; an empty scope keeps the
        # earlier behaviour (all projects).
        status, _, _ = admin.post("/projects", admin.form(
            key="other", name="Other", description="scope checks"))
        assert status == 303, f"other project creation: {status}"
        status, _, _ = admin.post("/other/repos", admin.form(name="tool"))
        check("scope: second repository creation", status == 303,
              f"status={status}")
        _, repos2 = api_json(port, "GET", "/api/v1/projects/other/repos",
                             bearer(admin_token))
        repo2_id = repos2["repositories"][0]["id"]
        status, _, body = admin.post("/admin/runners", admin.form(
            name="scoped-runner", description="project scope checks"))
        m = re.search(r"okuninushi-ci_[0-9a-f]{64}", body)
        check("scope: second runner registration shows its token",
              status == 200 and m is not None)
        scoped_token = m.group(0) if m else ""

        def claim_with(token):
            status, _, body = api(port, "GET", "/api/v1/ci/jobs/next",
                                  bearer(token))
            if status == 204:
                return None
            assert status == 200, f"claim: {status} {body[:200]}"
            return json.loads(body)

        def finish_with(token, job_id, status_str):
            code, _ = api_json(port, "POST", f"/api/v1/ci/jobs/{job_id}/finish",
                               bearer(token),
                               {"status": status_str, "exit_code": 0})
            assert code == 200, f"finish {job_id}: {code}"

        def set_scope(runner_name: str, keys: list[str]) -> None:
            status, _, body = admin.get("/admin/runners")
            assert status == 200
            row = next(r for r in body.split("<tr>") if runner_name in r)
            action = re.search(
                r'action="(/admin/runners/\d+/projects)"', row).group(1)
            fields = {}
            for pid, key in re.findall(r'name="scope_(\d+)"[^>]*> ([^<]+)', row):
                if key.strip() in keys:
                    fields[f"scope_{pid}"] = "on"
            status, _, _ = admin.post(action, admin.form(**fields))
            assert status == 303, f"set scope: {status}"

        work2 = os.path.join(tmp, "work2")
        os.makedirs(work2)
        clone2_url = f"http://admin:{admin_token}@127.0.0.1:{port}/other/tool.git"
        git(["clone", clone2_url, "clone"], cwd=work2)
        clone2 = os.path.join(work2, "clone")
        git(["config", "user.email", "a@example.com"], cwd=clone2)
        git(["config", "user.name", "Admin"], cwd=clone2)
        git(["branch", "-M", "main"], cwd=clone2)

        def push_other(message: str) -> str:
            with open(os.path.join(clone2, ".okuninushi-ci.yml"), "w") as fh:
                fh.write("version: 1\njobs:\n  hello:\n    script:\n"
                         "      - echo scoped\n")
            with open(os.path.join(clone2, "README.md"), "a") as fh:
                fh.write(message + "\n")
            git(["add", "."], cwd=clone2)
            git(["commit", "-m", message], cwd=clone2)
            proc = git(["push", "origin", "HEAD"], cwd=clone2, check_rc=False)
            assert proc.returncode == 0, f"push other: {proc.stderr[:300]}"
            return git(["rev-parse", "HEAD"], cwd=clone2).stdout.strip()

        def wait_other_pending(sha: str, timeout=15.0):
            deadline = time.time() + timeout
            while time.time() < deadline:
                _, data = api_json(
                    port, "GET", f"/api/v1/repos/{repo2_id}/pipelines",
                    bearer(admin_token))
                for p in data.get("pipelines", []):
                    if p["sha"] == sha and p["status"] == "pending":
                        return p
                time.sleep(0.3)
            return None

        # Restrict first, then create work: the scoped runner must
        # not see the other project's job, the unrestricted one must.
        set_scope("scoped-runner", ["demo"])
        sha_o1 = push_other("other one")
        check("scope: other project's pipeline is pending",
              wait_other_pending(sha_o1) is not None)
        check("scope: runner restricted to demo cannot claim other job",
              claim_with(scoped_token) is None)
        job = claim_with(runner_token)
        check("scope: unrestricted runner claims other project's job",
              job is not None and job.get("project_key") == "other",
              str(job and job.get("project_key")))
        if job:
            finish_with(runner_token, job["job_id"], "success")
        # Widening the scope lets the scoped runner take other jobs.
        set_scope("scoped-runner", ["demo", "other"])
        sha_o2 = push_other("other two")
        check("scope: second other pipeline is pending",
              wait_other_pending(sha_o2) is not None)
        job = claim_with(scoped_token)
        check("scope: runner claims other job once it is in scope",
              job is not None and job.get("project_key") == "other",
              str(job and job.get("project_key")))
        if job:
            finish_with(scoped_token, job["job_id"], "success")
        # Clearing the scope restores the all-projects behaviour.
        set_scope("scoped-runner", [])
        sha_o3 = push_other("other three")
        check("scope: third other pipeline is pending",
              wait_other_pending(sha_o3) is not None)
        job = claim_with(scoped_token)
        check("scope: empty scope claims any project (legacy behaviour)",
              job is not None and job.get("project_key") == "other",
              str(job and job.get("project_key")))
        if job:
            finish_with(scoped_token, job["job_id"], "success")
        # The admin page shows the restriction for a scoped runner.
        set_scope("scoped-runner", ["other"])
        status, _, body = admin.get("/admin/runners")
        row = next(r for r in body.split("<tr>") if "scoped-runner" in r)
        check("scope: admin page shows the allowed projects",
              status == 200 and "other" in row and 'name="scope_' in row)

        # --- runner token scope (security) ----------------------------------
        code, _ = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pulls",
                           bearer(runner_token))
        check("runner token cannot use the user API", code == 401, f"code={code}")
        code, _ = api_json(port, "GET", "/api/v1/ci/jobs/next",
                           bearer(admin_token))
        check("user token cannot use the runner API", code == 401, f"code={code}")
        c = Client(port)
        status, _, _ = c.get("/demo/app.git/info/refs?service=git-receive-pack",
                             headers=bearer(runner_token))
        check("runner token cannot push (receive-pack refused)",
              status == 403, f"status={status}")
        status, _, body = c.get("/demo/app.git/info/refs?service=git-upload-pack",
                                headers=bearer(runner_token))
        check("runner token can clone (upload-pack allowed)",
              status == 200 and "git-upload-pack" in body, f"status={status}")
        status, _, body = dev.get("/demo/app/pipelines")
        check("pipeline list page renders for members", status == 200)

        # --- project-level pipeline list + runner visibility (5.41) ----
        status, _, body = dev.get("/demo/pipelines")
        check("project pipeline list spans the project's repositories",
              status == 200 and "/demo/app/pipelines/" in body
              and "fake-runner" in body,
              f"status={status}")
        status, _, body = admin.get("/admin/runners")
        check("admin runners page shows each runner's recent jobs",
              status == 200 and 'class="runner-jobs"' in body
              and "/demo/app/pipelines/" in body,
              f"status={status}")
        check("runner scope picker has filter, bulk actions and count",
              status == 200 and "data-scope-box" in body
              and "data-scope-filter" in body and "data-scope-all" in body
              and "data-scope-none" in body and "data-scope-count" in body
              and "/assets/scope.js" in body,
              f"status={status}")

        # --- the real runner, end to end -------------------------------------
        runner_cfg = {
            "api_base": f"http://127.0.0.1:{port}",
            "token": runner_token,
            "name": "ci-check-real",
            "work_dir": os.path.join(tmp, "runner-work"),
            "poll_interval_secs": 1,
            "concurrency": 1,
        }
        cfg_path = os.path.join(tmp, "runner.json")
        with open(cfg_path, "w") as fh:
            json.dump(runner_cfg, fh)
        simple = (
            "version: 1\njobs:\n  hello:\n    script:\n"
            "      - echo hello-from-real-runner\n      - test -f README.md\n"
        )
        sha_real = commit_push("real runner config", {".okuninushi-ci.yml": simple})
        runner_proc = subprocess.Popen(
            [sys.executable, RUNNER, cfg_path],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        p_real = wait_pipeline(
            lambda p: p["sha"] == sha_real and p["status"] == "success",
            timeout=60)
        check("real runner executes a pushed pipeline to success",
              p_real is not None,
              str([ (p["sha"][:8], p["status"]) for p in list_pipelines() ]))
        if p_real is not None:
            _, detail = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pipelines",
                                 bearer(admin_token))
            status, _, body = admin.get(f"/demo/app/pipelines/{p_real['number']}")
            check("real runner pipeline shows on the list page",
                  status == 200 and "成功" in body or "Success" in body)
            # Find the job id from the REST detail of a fresh manual run:
            code, manual2 = api_json(port, "POST",
                                     f"/api/v1/repos/{repo_id}/pipelines",
                                     bearer(admin_token), {"ref": "main"})
            # The real runner picks it up; wait for its log instead.
            deadline = time.time() + 60
            log_seen = False
            while time.time() < deadline:
                time.sleep(1)
                logs_dir = os.path.join(data_dir, "ci", "logs")
                for dirpath, _dirs, files in os.walk(logs_dir):
                    for f in files:
                        with open(os.path.join(dirpath, f), errors="replace") as fh:
                            if "hello-from-real-runner" in fh.read():
                                log_seen = True
                if log_seen:
                    break
            check("real runner streams its log back to the server", log_seen)
        if runner_proc is not None:
            runner_proc.terminate()
            try:
                runner_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                runner_proc.kill()
            runner_proc = None

        # --- Tag triggers + pending endpoint ----------------
        tag_cfg = (
            "version: 1\n"
            "on: [push, tag]\n"
            "tags: [\"v*\"]\n"
            "jobs:\n  rel:\n    script:\n      - echo release\n"
        )
        sha_tag = commit_push("tag trigger config", {".okuninushi-ci.yml": tag_cfg})
        p_push = wait_pipeline(
            lambda p: p["sha"] == sha_tag and p["event"] == "push")
        check("tag: the config push still creates a push pipeline",
              p_push is not None)
        # Pending overview, checked while this push pipeline is
        # still waiting: runner token and admin token may read it, a
        # plain member token may not.
        code, pend = api_json(port, "GET", "/api/v1/ci/pending",
                              bearer(runner_token))
        check("pending: runner token sees the waiting job count",
              code == 200 and pend.get("pending_jobs", 0) >= 1
              and any(b.get("project") == "demo" and b.get("pending_jobs", 0) >= 1
                      for b in pend.get("by_project", [])),
              f"code={code} body={pend}")
        code, pend_admin = api_json(port, "GET", "/api/v1/ci/pending",
                                    bearer(admin_token))
        check("pending: admin user token may read it too",
              code == 200 and pend_admin.get("pending_jobs", 0) >= 1,
              f"code={code}")
        status, _, body = dev.post("/settings/tokens", dev.form(name="ci-dev"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        dev_token = m.group(0) if m else ""
        code, _ = api_json(port, "GET", "/api/v1/ci/pending", bearer(dev_token))
        check("pending: a non-admin user token is refused (403)",
              code == 403, f"code={code}")
        code, _ = api_json(port, "GET", "/api/v1/ci/pending", bearer("bogus"))
        check("pending: an unknown token is refused (401)",
              code == 401, f"code={code}")
        j = claim()
        while j is not None:
            finish(j["job_id"], "success")
            j = claim()
        git(["tag", "v1.0.0"], cwd=clone)
        git(["push", "origin", "v1.0.0"], cwd=clone)
        p_tag = wait_pipeline(
            lambda p: p["event"] == "tag" and p["ref"] == "v1.0.0"
            and p["status"] == "pending")
        check("tag: a matching tag creates a pending tag pipeline",
              p_tag is not None)
        job = claim()
        check("tag: the tag job spec carries the tag env var",
              job is not None and job.get("event") == "tag"
              and job["env"].get("CI_COMMIT_TAG") == "v1.0.0",
              str(job)[:200] if job else "none")
        if job:
            finish(job["job_id"], "success")
        git(["tag", "nightly-1"], cwd=clone)
        git(["push", "origin", "nightly-1"], cwd=clone)
        time.sleep(2.5)
        check("tag: a tag outside the glob creates no pipeline",
              all(p["ref"] != "nightly-1" for p in list_pipelines()))

        # --- Block scalars, after_script, artifacts ---------
        art_cfg = (
            "version: 1\n"
            "on: [push]\n"
            "jobs:\n"
            "  build:\n"
            "    script: |\n"
            "      MSG=hello-block\n"
            "      echo $MSG > block.txt\n"
            "    after_script:\n"
            "      - echo cleaned > cleaned.txt\n"
            "    artifacts:\n"
            "      paths: [block.txt, cleaned.txt]\n"
            "      expire_in: 7\n"
            "  failjob:\n"
            "    script:\n"
            "      - echo diag > diag.txt\n"
            "      - exit 3\n"
            "    after_script:\n"
            "      - echo postmortem > post.txt\n"
            "    artifacts:\n"
            "      paths: [diag.txt, post.txt]\n"
        )
        sha_art = commit_push("artifacts config", {".okuninushi-ci.yml": art_cfg})
        runner_proc = subprocess.Popen(
            [sys.executable, RUNNER, cfg_path],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        p_art = wait_pipeline(
            lambda p: p["sha"] == sha_art and p["status"] == "failed",
            timeout=90)
        check("artifacts: pipeline with a failing job ends failed",
              p_art is not None,
              str([(p["sha"][:8], p["status"]) for p in list_pipelines()]))
        if p_art is not None:
            status, _, body = admin.get(f"/demo/app/pipelines/{p_art['number']}")
            found = dict(
                (name, int(aid))
                for aid, name in re.findall(
                    r"artifacts/(\d+)\">([^<]+)</a>", body))
            check("artifacts: detail page lists all four files",
                  status == 200
                  and {"block.txt", "cleaned.txt", "diag.txt", "post.txt"}
                  <= set(found),
                  f"found={sorted(found)}")

            def download(name):
                aid = found[name]
                st, _, content = admin.get(
                    f"/demo/app/pipelines/{p_art['number']}/artifacts/{aid}")
                assert st == 200, f"download {name}: {st}"
                return content

            if len(found) == 4:
                check("artifacts: block-scalar script kept its variable "
                      "(one shell for the whole block)",
                      download("block.txt") == "hello-block\n",
                      repr(download("block.txt")))
                check("artifacts: after_script ran after a successful job",
                      download("cleaned.txt") == "cleaned\n")
                check("artifacts: failing job still uploads its outputs",
                      download("diag.txt") == "diag\n")
                check("artifacts: after_script ran after a FAILED job",
                      download("post.txt") == "postmortem\n")
        if runner_proc is not None:
            runner_proc.terminate()
            try:
                runner_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                runner_proc.kill()
            runner_proc = None

        # --- Artifact downloads to downstream jobs --------
        # `verify` names only `build` in downloads: it must find
        # build's dist/app.bin in its workspace (a), must NOT see
        # the un-named `other` job's artifact (b), and a job naming
        # a producer that uploaded nothing must fail before its
        # script runs (c).
        dl_cfg = (
            "version: 1\n"
            "stages: [build, test]\n"
            "jobs:\n"
            "  build:\n"
            "    stage: build\n"
            "    script:\n"
            "      - mkdir -p dist\n"
            "      - echo built-binary > dist/app.bin\n"
            "    artifacts:\n"
            "      paths: [dist/app.bin]\n"
            "  other:\n"
            "    stage: build\n"
            "    script:\n"
            "      - echo other-data > other.txt\n"
            "    artifacts:\n"
            "      paths: [other.txt]\n"
            "  verify:\n"
            "    stage: test\n"
            "    downloads: [build]\n"
            "    script:\n"
            "      - grep -q built-binary dist/app.bin\n"
            "      - test ! -e other.txt\n"
        )
        sha_dl = commit_push("downloads config", {".okuninushi-ci.yml": dl_cfg})
        runner_proc = subprocess.Popen(
            [sys.executable, RUNNER, cfg_path],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        p_dl = wait_pipeline(
            lambda p: p["sha"] == sha_dl and p["status"] == "success",
            timeout=90)
        check("downloads (a)+(b): downstream job reads the named job's "
              "artifact and only that one",
              p_dl is not None,
              str([(p["sha"][:8], p["status"]) for p in list_pipelines()]))

        def all_logs() -> str:
            out = []
            logs_dir = os.path.join(data_dir, "ci", "logs")
            for dirpath, _dirs, files in os.walk(logs_dir):
                for f in files:
                    with open(os.path.join(dirpath, f),
                              errors="replace") as fh:
                        out.append(fh.read())
            return "\n".join(out)

        logs = all_logs()
        check("downloads (a): the runner log records the download",
              "artifact downloaded from job 'build': dist/app.bin" in logs)
        check("downloads (b): the un-named job's artifact is not downloaded",
              "artifact downloaded from job 'other'" not in logs)
        if runner_proc is not None:
            runner_proc.terminate()
            try:
                runner_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                runner_proc.kill()
            runner_proc = None

        miss_cfg = (
            "version: 1\n"
            "stages: [build, test]\n"
            "jobs:\n"
            "  empty:\n"
            "    stage: build\n"
            "    script:\n"
            "      - echo nothing-to-upload\n"
            "  needy:\n"
            "    stage: test\n"
            "    downloads: [empty]\n"
            "    script:\n"
            "      - echo should-not-run\n"
        )
        sha_miss = commit_push("missing downloads config",
                               {".okuninushi-ci.yml": miss_cfg})
        runner_proc = subprocess.Popen(
            [sys.executable, RUNNER, cfg_path],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        p_miss = wait_pipeline(
            lambda p: p["sha"] == sha_miss and p["status"] == "failed",
            timeout=90)
        check("downloads (c): naming a job with no artifacts fails "
              "the downstream job",
              p_miss is not None,
              str([(p["sha"][:8], p["status"]) for p in list_pipelines()]))
        logs = all_logs()
        check("downloads (c): the failure reason is in the job log",
              "no artifacts available from job 'empty'" in logs)
        check("downloads (c): the downstream script never ran",
              "should-not-run" not in logs)
        if runner_proc is not None:
            runner_proc.terminate()
            try:
                runner_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                runner_proc.kill()
            runner_proc = None

        failed = [r for r in RESULTS if not r[1]]
        print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
        return 1 if failed else 0
    finally:
        if runner_proc is not None:
            runner_proc.kill()
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)
        else:
            print(f"kept: {tmp}")


if __name__ == "__main__":
    sys.exit(main())
