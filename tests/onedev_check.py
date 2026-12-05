#!/usr/bin/env python3
"""Okuninushi OneDev/Gitea adoption end-to-end checks.

Starts the release binary against a throwaway data directory and
drives the four adopted features with real git round trips:

  R3  commit-message time logging (`Refs #n @1.5h`): unit variants
      (m / h / composite), the commit author (not the pusher) as the
      entry owner with the pusher as fallback, `Closes #n @2h`
      closing the issue, and the duplicate-push guard.
  R1  auto-transition rules: registration through the settings
      form (which groups validation errors), the PR-merge trigger
      with a branch condition that must NOT fire, and the
      CI-success trigger — every application journaled.
  R4  CI-failure auto-issue: off by default, exactly one issue per
      failed pipeline once enabled, assignee = pipeline actor.
  R2  Webhooks: a local stub server receives issue.created with
      the HMAC-SHA256 signature, the delivery UUID header and the
      JSON payload; the delivery log shows the success; redelivery
      and the test (ping) delivery arrive; a link-local URL is
      refused by the SSRF guard; a site-default hook is copied into
      a newly created project and fires there.

Standard library only. Usage:

    cargo build --release
    python3 tests/onedev_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import http.client
import http.server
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
FIXTURE = os.path.join(ROOT, "tests", "fixtures", "okuninushi-ci.yml")

ADMIN_PW = "admin-pass-123"
USER_PW = "user-pass-123"
HOOK_SECRET = "topsecret-value"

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


def basic(login: str, secret: str) -> dict:
    return {
        "Authorization": "Basic "
        + base64.b64encode(f"{login}:{secret}".encode()).decode()
    }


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


class Stub:
    """HTTP receiver for webhook deliveries."""

    def __init__(self):
        self.requests: list[dict] = []
        self.lock = threading.Lock()
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):  # noqa: N802 - stdlib name
                length = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(length)
                with outer.lock:
                    outer.requests.append({
                        "path": self.path,
                        "headers": {k.lower(): v for k, v in self.headers.items()},
                        "body": body,
                    })
                self.send_response(200)
                self.send_header("Content-Type", "text/plain")
                self.end_headers()
                self.wfile.write(b"ok")

            def log_message(self, *args):  # silence
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def clear(self):
        with self.lock:
            self.requests.clear()

    def wait_for(self, pred, timeout=15.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            with self.lock:
                for r in self.requests:
                    if pred(r):
                        return r
            time.sleep(0.25)
        return None

    def stop(self):
        self.server.shutdown()


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-onedev-")
    port = free_port()
    stub = Stub()
    base_env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    base_env["OKUNINUSHI_DATA_DIR"] = data_dir

    server = None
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

        # --- project / repo / token / runner -------------------------
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="onedev checks"))
        assert status == 303, f"project creation: {status}"
        status, _, _ = admin.post("/demo/members", admin.form(
            login="dev", role="developer"))
        assert status == 303, f"add member: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        check("repository creation", status == 303, f"status={status}")
        status, _, body = admin.post("/settings/tokens", admin.form(name="onedev-e2e"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        check("admin API token issued", status == 200 and m is not None)
        admin_token = m.group(0)
        _, repos = api_json(port, "GET", "/api/v1/projects/demo/repos", bearer(admin_token))
        repo_id = repos["repositories"][0]["id"]

        status, _, body = admin.post("/admin/runners", admin.form(
            name="fake-runner", description="driven by onedev_check.py"))
        m = re.search(r"okuninushi-ci_[0-9a-f]{64}", body)
        check("runner registration shows the token once",
              status == 200 and m is not None)
        runner_token = m.group(0)

        # --- issues ---------------------------------------------------
        def create_issue(subject: str) -> int:
            status, _, _ = admin.post("/demo/issues", admin.form(
                tracker_id="1", subject=subject, description="onedev check"))
            assert status == 303, f"issue create {subject}: {status}"
            _, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                                  bearer(admin_token))
            found = [i for i in listing.get("issues", []) if i["subject"] == subject]
            assert found, f"issue not listed: {subject}"
            return found[0]["id"]

        def issue_by_number(number: int) -> dict:
            _, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                                  bearer(admin_token))
            for i in listing.get("issues", []):
                if i["number"] == number:
                    _, full = api_json(port, "GET", f"/api/v1/issues/{i['id']}",
                                       bearer(admin_token))
                    return full
            return {}

        id1 = create_issue("工数記録の対象")
        id2 = create_issue("クローズ対象")
        id3 = create_issue("CI成功ルールの対象")
        id4 = create_issue("PRマージルールの対象")
        check("four issues created", all(x > 0 for x in (id1, id2, id3, id4)))

        # --- git helpers ----------------------------------------------
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        clone_url = f"http://admin:{admin_token}@127.0.0.1:{port}/demo/app.git"
        git(["clone", clone_url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        git(["branch", "-M", "main"], cwd=clone)

        def set_author(name: str, email: str) -> None:
            git(["config", "user.name", name], cwd=clone)
            git(["config", "user.email", email], cwd=clone)

        def commit_push(message: str, files: dict[str, str], ref: str = "HEAD") -> str:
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

        def time_total(issue_id: int) -> float:
            _, data = api_json(port, "GET", f"/api/v1/issues/{issue_id}/time_entries",
                               bearer(admin_token))
            return float(data.get("total_hours", -1))

        def time_entries(issue_id: int) -> list:
            _, data = api_json(port, "GET", f"/api/v1/issues/{issue_id}/time_entries",
                               bearer(admin_token))
            return data.get("time_entries", [])

        def wait_total(issue_id: int, expected: float, timeout=20.0) -> bool:
            deadline = time.time() + timeout
            while time.time() < deadline:
                if abs(time_total(issue_id) - expected) < 1e-9:
                    return True
                time.sleep(0.3)
            return False

        def wait_status(number: int, status_name: str, timeout=20.0) -> bool:
            deadline = time.time() + timeout
            while time.time() < deadline:
                if issue_by_number(number).get("status") == status_name:
                    return True
                time.sleep(0.3)
            return False

        # ================= R3: commit-message time logging ============
        set_author("dev", "dev@example.com")  # author = dev, pusher = admin
        commit_push("初期コミット", {"README.md": "# app\n"})
        check("initial push without references records nothing",
              wait_total(id1, 0.0, timeout=5))

        commit_push("作業 Refs #1 @1.5h", {"a.txt": "a\n"})
        check("R3: Refs #1 @1.5h records 1.5h", wait_total(id1, 1.5),
              f"total={time_total(id1)}")
        entries = time_entries(id1)
        check("R3: the entry belongs to the commit author, not the pusher",
              len(entries) == 1 and entries[0]["user"] == "dev",
              str(entries))
        check("R3: the entry uses the default activity",
              len(entries) == 1 and entries[0]["activity"] == "開発",
              str(entries))

        commit_push("作業 Refs #1 @30m", {"b.txt": "b\n"})
        check("R3: @30m records 0.5h", wait_total(id1, 2.0),
              f"total={time_total(id1)}")
        commit_push("作業 Refs #1 @1h30m", {"c.txt": "c\n"})
        check("R3: composite @1h30m records 1.5h", wait_total(id1, 3.5),
              f"total={time_total(id1)}")

        # Duplicate guard: the same commit pushed on a fresh branch,
        # deleted, and pushed again must not double-record.
        git(["checkout", "-b", "dup"], cwd=clone)
        commit_push("作業 Refs #1 @1h", {"d.txt": "d\n"}, ref="dup")
        check("R3: branch push records its time", wait_total(id1, 4.5),
              f"total={time_total(id1)}")
        git(["push", "origin", ":dup"], cwd=clone)
        git(["push", "origin", "HEAD:refs/heads/dup2"], cwd=clone)
        time.sleep(3)
        check("R3: re-pushing the same commit does not double-record",
              abs(time_total(id1) - 4.5) < 1e-9, f"total={time_total(id1)}")
        git(["checkout", "main"], cwd=clone)

        # Author fallback: an unknown author falls back to the pusher.
        set_author("Nobody Here", "nobody@example.com")
        commit_push("作業 Refs #1 @0.5h", {"e.txt": "e\n"})
        check("R3: unknown author still records the time", wait_total(id1, 5.0),
              f"total={time_total(id1)}")
        entries = time_entries(id1)
        check("R3: unknown author falls back to the pusher",
              entries and entries[-1]["user"] == "admin", str(entries[-1:]))

        set_author("dev", "dev@example.com")
        commit_push("修正 Closes #2 @2h", {"f.txt": "f\n"})
        check("R3: Closes #2 @2h records 2h", wait_total(id2, 2.0),
              f"total={time_total(id2)}")
        check("R3: Closes #2 closes the issue", wait_status(2, "完了"),
              str(issue_by_number(2).get("status")))

        # ================= R1: PR-merge rule ==========================
        status, _, _ = admin.post("/demo/settings/rules", admin.form(
            trigger_kind="pr_merged", from_status_id="0", to_status_id="2", branch=""))
        check("R1: PR-merge rule registration accepted", status == 303,
              f"status={status}")
        status, _, body = admin.post("/demo/settings/rules", admin.form(
            trigger_kind="pr_merged", from_status_id="2", to_status_id="2", branch=""))
        check("R1: from == to is rejected with the aggregated error pattern",
              status == 400 and "同じです" in body, f"status={status}")
        status, _, _ = admin.post("/demo/settings/rules", admin.form(
            trigger_kind="pr_merged", from_status_id="0", to_status_id="3",
            branch="release"))
        check("R1: branch-scoped rule registration accepted", status == 303,
              f"status={status}")
        status, _, body = admin.get("/demo/settings")
        check("R1: settings page lists the rules",
              status == 200 and "自動遷移ルール" in body
              and "PRがマージされたとき" in body)

        git(["checkout", "-b", "feat2"], cwd=clone)
        commit_push("feature work", {"feat2.txt": "x\n"}, ref="feat2")
        git(["checkout", "main"], cwd=clone)
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="feat2", target_branch="main",
            title="feature PR", body="Refs #4"))
        check("R1: PR created", status == 303, f"status={status}")
        _, pulls = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pulls",
                            bearer(admin_token))
        pr = next((p for p in pulls["pull_requests"]
                   if p.get("source_branch") == "feat2"), None)
        assert pr is not None
        status, merged = api_json(port, "POST", f"/api/v1/pulls/{pr['id']}/merge",
                                  bearer(admin_token), {"method": "merge"})
        check("R1: PR merged", status == 200 and merged.get("status") == "merged",
              f"status={status}")
        check("R1: merge rule moved the linked issue to 進行中",
              wait_status(4, "進行中"), str(issue_by_number(4).get("status")))
        check("R1: the branch-scoped rule (release) did not fire",
              issue_by_number(4).get("status") == "進行中")
        status, _, body = admin.get("/demo/issues/4")
        check("R1: the application is journaled as an automatic transition",
              status == 200 and "自動遷移ルールにより「進行中」へ変更" in body
              and "のマージ" in body)

        # ================= CI helpers =================================
        def list_pipelines() -> list:
            _, data = api_json(port, "GET", f"/api/v1/repos/{repo_id}/pipelines",
                               bearer(admin_token))
            return data.get("pipelines", [])

        def wait_pipeline(pred, timeout=20.0):
            deadline = time.time() + timeout
            while time.time() < deadline:
                for p in list_pipelines():
                    if pred(p):
                        return p
                time.sleep(0.3)
            return None

        def claim():
            status, _, body = api(port, "GET", "/api/v1/ci/jobs/next",
                                  bearer(runner_token))
            if status == 204:
                return None
            assert status == 200, f"claim: {status} {body[:200]}"
            return json.loads(body)

        def finish(job_id, job_status, exit_code=0):
            code, _ = api_json(port, "POST", f"/api/v1/ci/jobs/{job_id}/finish",
                               bearer(runner_token),
                               {"status": job_status, "exit_code": exit_code})
            assert code == 200, f"finish {job_id}: {code}"

        def drive_pipeline(sha: str, outcome: str) -> dict | None:
            """Claim and finish every job of the pipeline for `sha`
            with `outcome` ('success' or 'failed') until terminal."""
            p = wait_pipeline(lambda x: x["sha"] == sha)
            assert p is not None, f"no pipeline for {sha}"
            deadline = time.time() + 60
            while time.time() < deadline:
                job = claim()
                if job is not None:
                    finish(job["job_id"], outcome,
                           0 if outcome == "success" else 1)
                    continue
                current = next((x for x in list_pipelines() if x["id"] == p["id"]), None)
                if current and current["status"] in (
                        "success", "failed", "error", "canceled"):
                    return current
                time.sleep(0.3)
            return None

        # ================= R1: CI-success rule ========================
        status, _, _ = admin.post("/demo/settings/rules", admin.form(
            trigger_kind="ci_success", from_status_id="0", to_status_id="3", branch=""))
        check("R1: CI-success rule registration accepted", status == 303,
              f"status={status}")
        # The merge advanced the remote main; catch the clone up
        # before committing on top of it.
        git(["pull", "origin", "main"], cwd=clone)
        with open(FIXTURE) as fh:
            config_text = fh.read()
        sha_ci = commit_push("CI設定と作業 Refs #3", {".okuninushi-ci.yml": config_text})
        p_ok = drive_pipeline(sha_ci, "success")
        check("CI: pipeline for the rule test succeeds",
              p_ok is not None and p_ok["status"] == "success", str(p_ok))
        check("R1: CI-success rule moved the linked issue to レビュー中",
              wait_status(3, "レビュー中"), str(issue_by_number(3).get("status")))
        status, _, body = admin.get("/demo/issues/3")
        check("R1: the CI application is journaled too",
              status == 200 and "自動遷移ルールにより「レビュー中」へ変更" in body
              and "CIパイプライン" in body)

        # ================= R4: CI-failure auto-issue ==================
        sha_fail1 = commit_push("壊す変更", {"g.txt": "g\n"})
        p_fail1 = drive_pipeline(sha_fail1, "failed")
        check("CI: pipeline fails on demand",
              p_fail1 is not None and p_fail1["status"] == "failed", str(p_fail1))
        time.sleep(2)
        _, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                              bearer(admin_token))
        check("R4: disabled by default — no issue is created",
              not any(i["subject"].startswith("CI失敗")
                      for i in listing.get("issues", [])))

        status, _, _ = admin.post("/demo/settings/automation", admin.form(
            ci_failure_issue="on"))
        check("R4: enabling the toggle accepted", status == 303, f"status={status}")
        sha_fail2 = commit_push("また壊す変更", {"h.txt": "h\n"})
        p_fail2 = drive_pipeline(sha_fail2, "failed")
        assert p_fail2 is not None

        def failure_issues() -> list:
            _, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                                  bearer(admin_token))
            return [i for i in listing.get("issues", [])
                    if i["subject"].startswith("CI失敗")]

        deadline = time.time() + 20
        found = []
        while time.time() < deadline:
            found = failure_issues()
            if found:
                break
            time.sleep(0.3)
        check("R4: the failed pipeline created exactly one issue",
              len(found) == 1, str(found))
        if found:
            _, full = api_json(port, "GET", f"/api/v1/issues/{found[0]['id']}",
                               bearer(admin_token))
            check("R4: the subject carries the pipeline number",
                  f"#{p_fail2['number']}" in found[0]["subject"],
                  found[0]["subject"])
            check("R4: the assignee is the pipeline actor (the pusher)",
                  full.get("assignee") == "admin", str(full.get("assignee")))
            check("R4: the body links to the pipeline",
                  f"/demo/app/pipelines/{p_fail2['number']}" in full.get("description", ""),
                  full.get("description", "")[:200])
        time.sleep(2)
        check("R4: still exactly one issue after settling (one-shot)",
              len(failure_issues()) == 1)

        # ================= R2: Webhooks ===============================
        stub_url = f"http://127.0.0.1:{stub.port}/hook"
        status, _, _ = admin.post("/demo/settings/webhooks", admin.form(
            name="stub", url=stub_url, secret=HOOK_SECRET,
            event_issue_created="on", event_push="on", active="on"))
        check("R2: project webhook creation accepted", status == 303,
              f"status={status}")
        status, _, body = admin.get("/demo/settings")
        ids = [int(x) for x in re.findall(r"settings/webhooks/(\d+)", body)]
        check("R2: the webhook is listed on the settings page", bool(ids))
        hook_id = ids[0] if ids else -1

        stub.clear()
        status, _, _ = admin.post("/demo/issues", admin.form(
            tracker_id="1", subject="Webhook対象チケット", description="hook test"))
        assert status == 303
        got = stub.wait_for(
            lambda r: r["headers"].get("x-okuninushi-event") == "issue.created")
        check("R2: issue.created is delivered to the stub", got is not None)
        if got is not None:
            payload = json.loads(got["body"].decode())
            expected_sig = "sha256=" + hmac.new(
                HOOK_SECRET.encode(), got["body"], hashlib.sha256).hexdigest()
            check("R2: the HMAC-SHA256 signature verifies",
                  got["headers"].get("x-okuninushi-signature-256") == expected_sig,
                  got["headers"].get("x-okuninushi-signature-256", ""))
            check("R2: a delivery UUID header is present",
                  len(got["headers"].get("x-okuninushi-delivery", "")) >= 32)
            check("R2: the payload carries the event, project and issue",
                  payload.get("event") == "issue.created"
                  and payload.get("project", {}).get("key") == "demo"
                  and payload.get("issue", {}).get("subject") == "Webhook対象チケット",
                  json.dumps(payload)[:200])

        status, _, body = admin.get(f"/demo/settings/webhooks/{hook_id}/deliveries")
        check("R2: the delivery log shows the success and the 200",
              status == 200 and "成功" in body and ">200<" in body,
              f"status={status}")
        dids = [int(x) for x in re.findall(r"deliveries/(\d+)/redeliver", body)]

        stub.clear()
        status, _, _ = admin.post(f"/demo/settings/webhooks/{hook_id}/test",
                                  admin.form())
        got = stub.wait_for(lambda r: r["headers"].get("x-okuninushi-event") == "ping")
        check("R2: the test delivery sends a ping", got is not None)

        if dids:
            stub.clear()
            status, _, _ = admin.post(
                f"/demo/settings/webhooks/{hook_id}/deliveries/{dids[0]}/redeliver",
                admin.form())
            got = stub.wait_for(
                lambda r: r["headers"].get("x-okuninushi-event") == "issue.created")
            check("R2: redelivery re-sends the stored payload", got is not None)
            status, _, body = admin.get(
                f"/demo/settings/webhooks/{hook_id}/deliveries")
            check("R2: the redelivery is logged as a new row",
                  len(re.findall(r"deliveries/(\d+)/redeliver", body)) > len(dids))

        # SSRF guard: a link-local URL is refused and logged as failed.
        status, _, _ = admin.post("/demo/settings/webhooks", admin.form(
            name="meta", url="http://169.254.169.254:9/hook", secret="",
            event_issue_created="on", active="on"))
        check("R2: a link-local webhook can be registered (guard is at delivery)",
              status == 303, f"status={status}")
        status, _, body = admin.get("/demo/settings")
        ids = [int(x) for x in re.findall(r"settings/webhooks/(\d+)", body)]
        meta_id = max(ids) if ids else -1
        status, _, _ = admin.post(f"/demo/settings/webhooks/{meta_id}/test",
                                  admin.form())
        status, _, body = admin.get(f"/demo/settings/webhooks/{meta_id}/deliveries")
        check("R2: the link-local delivery is refused and logged as failed",
              status == 200 and "失敗" in body and "link-local" in body,
              f"status={status}")

        # Site defaults: copied into a new project and firing there.
        status, _, _ = admin.post("/admin/webhooks", admin.form(
            name="sitehook", url=stub_url, secret="",
            event_issue_created="on", active="on"))
        check("R2: site-default webhook creation accepted", status == 303,
              f"status={status}")
        status, _, _ = admin.post("/projects", admin.form(
            key="second", name="Second", description="copy check"))
        check("R2: second project created", status == 303, f"status={status}")
        status, _, body = admin.get("/second/settings")
        check("R2: the default webhook was copied into the new project",
              status == 200 and "sitehook" in body)
        stub.clear()
        status, _, _ = admin.post("/second/issues", admin.form(
            tracker_id="1", subject="コピー先のチケット", description="copy hook"))
        assert status == 303
        got = stub.wait_for(
            lambda r: r["headers"].get("x-okuninushi-event") == "issue.created"
            and b"second" in r["body"])
        check("R2: the copied webhook fires in the new project", got is not None)

    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        stub.stop()
        if keep:
            print(f"kept: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)

    passed = sum(1 for _, ok, _ in RESULTS if ok)
    print(f"\n{passed}/{len(RESULTS)} checks passed")
    return 0 if passed == len(RESULTS) else 1


if __name__ == "__main__":
    sys.exit(main())
