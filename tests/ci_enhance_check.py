#!/usr/bin/env python3
"""Okuninushi CI enhancement checks (DESIGN.md 5.44).

Starts the release binary against a throwaway data directory and
drives the v2.44 CI additions:

  matrix expansion (job names, per-instance env) -> depends_on
  skip propagation inside one stage -> when.paths include/exclude
  -> when.status failure/always gating -> cron schedules
  (registration via project settings, invalid cron rejected, a
  `* * * * *` schedule firing through runner polling) -> a real
  hayatama/runner.py subprocess run covering the dependency cache
  (miss + save, then hit on the second run), retry, and services
  (TCP readiness, reachability from the script).

Standard library only. Usage:

    cargo build --release
    python3 tests/ci_enhance_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import http.client
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINARY = os.path.join(ROOT, "target", "release", "okuninushi")
RUNNER = os.path.join(ROOT, "hayatama", "runner.py")

ADMIN_PW = "admin-pass-123"
USER_PW = "user-pass-123"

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
    tmp = tempfile.mkdtemp(prefix="okuninushi-ci-enh-")
    port = free_port()
    base_env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    base_env["OKUNINUSHI_DATA_DIR"] = data_dir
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

        def login(login: str, password: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(login=login, password=password))
            assert status == 303, f"login {login}: {status}"
            return c

        admin = login("admin", ADMIN_PW)
        check("setup: admin can log in", True)

        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="ci enhancement checks"))
        assert status == 303, f"project creation: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        check("repository creation", status == 303, f"status={status}")
        status, _, body = admin.post("/settings/tokens", admin.form(name="ci-enh"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        check("admin API token issued", status == 200 and m is not None)
        admin_token = m.group(0) if m else ""
        _, repos = api_json(port, "GET", "/api/v1/projects/demo/repos", bearer(admin_token))
        repo_id = repos["repositories"][0]["id"]

        status, _, body = admin.post("/admin/runners", admin.form(
            name="fake-runner", description="driven by ci_enhance_check.py"))
        m = re.search(r"okuninushi-ci_[0-9a-f]{64}", body)
        check("runner registration shows the token once",
              status == 200 and m is not None)
        runner_token = m.group(0) if m else ""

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

        def finish(job_id, status, exit_code=0):
            code, _ = api_json(port, "POST", f"/api/v1/ci/jobs/{job_id}/finish",
                               bearer(runner_token),
                               {"status": status, "exit_code": exit_code})
            assert code == 200, f"finish {job_id}: {code}"

        def drain(outcomes: dict[str, str]) -> list[dict]:
            """Claim and finish jobs until none are claimable;
            `outcomes` maps job name -> finish status (default
            success). Returns the claimed specs in order."""
            claimed = []
            for _ in range(40):
                spec = claim()
                if spec is None:
                    break
                claimed.append(spec)
                status = outcomes.get(spec["job_name"], "success")
                finish(spec["job_id"], status, 0 if status == "success" else 1)
            return claimed

        def pipeline_logs(pipeline_id: int) -> str:
            root = os.path.join(data_dir, "ci", "logs", str(pipeline_id))
            out = []
            if os.path.isdir(root):
                for f in sorted(os.listdir(root)):
                    with open(os.path.join(root, f), errors="replace") as fh:
                        out.append(fh.read())
            return "\n".join(out)

        commit_push("readme", {"README.md": "# app\n"})

        # --- S1: matrix expansion -----------------------------------
        matrix_cfg = (
            "version: 1\n"
            "jobs:\n"
            "  build:\n"
            "    matrix:\n"
            "      OS: [linux, win]\n"
            "      V: [\"1\", \"2\"]\n"
            "    script:\n"
            "      - echo build\n"
        )
        sha = commit_push("matrix config", {".okuninushi-ci.yml": matrix_cfg})
        p = wait_pipeline(lambda p: p["sha"] == sha)
        check("matrix: pipeline created", p is not None)
        claimed = drain({})
        names = sorted(s["job_name"] for s in claimed)
        expect = sorted([
            "build (OS=linux, V=1)", "build (OS=linux, V=2)",
            "build (OS=win, V=1)", "build (OS=win, V=2)",
        ])
        check("matrix: expands to 4 instances with display names",
              names == expect, str(names))
        env_ok = all(
            s["env"].get("OS") in ("linux", "win")
            and s["env"].get("V") in ("1", "2")
            and f"(OS={s['env']['OS']}, V={s['env']['V']})" in s["job_name"]
            and s.get("matrix", {}).get("OS") == s["env"].get("OS")
            for s in claimed
        ) and len(claimed) == 4
        check("matrix: values ride as env vars matching the instance", env_ok)
        p = wait_pipeline(lambda p: p["sha"] == sha and p["status"] == "success")
        check("matrix: pipeline succeeds", p is not None)

        # --- S2: depends_on skip propagation (same stage) ------------
        dep_cfg = (
            "version: 1\n"
            "jobs:\n"
            "  a:\n"
            "    script:\n"
            "      - echo a\n"
            "  b:\n"
            "    depends_on: [a]\n"
            "    script:\n"
            "      - echo b\n"
            "  c:\n"
            "    script:\n"
            "      - echo c\n"
        )
        sha = commit_push("depends_on config", {".okuninushi-ci.yml": dep_cfg})
        p = wait_pipeline(lambda p: p["sha"] == sha)
        check("depends_on: pipeline created", p is not None)
        first = claim()
        second = claim()
        got = sorted(s["job_name"] for s in (first, second) if s)
        check("depends_on: dependent is not claimable before its dependency",
              got == ["a", "c"], str(got))
        third = claim()
        check("depends_on: nothing else claimable while deps run",
              third is None)
        for s in (first, second):
            if s["job_name"] == "a":
                finish(s["job_id"], "failed", 1)
            else:
                finish(s["job_id"], "success")
        after = claim()
        check("depends_on: dependent is skipped after the dependency fails",
              after is None)
        p = wait_pipeline(lambda p: p["sha"] == sha and p["status"] == "failed")
        check("depends_on: pipeline fails", p is not None)
        status, _, body = admin.get(f"/demo/app/pipelines/{p['number']}")
        check("depends_on: skipped status shows on the detail page",
              status == 200 and ("スキップ" in body or "Skipped" in body))

        # --- S3: when.paths ------------------------------------------
        paths_cfg = (
            "version: 1\n"
            "jobs:\n"
            "  docs:\n"
            "    when:\n"
            "      paths: [\"docs/**\"]\n"
            "    script:\n"
            "      - echo docs\n"
            "  code:\n"
            "    when:\n"
            "      paths: [\"src/**\"]\n"
            "    script:\n"
            "      - echo code\n"
        )
        sha = commit_push("paths config + src", {
            ".okuninushi-ci.yml": paths_cfg,
            "src/x.txt": "x\n",
        })
        p = wait_pipeline(lambda p: p["sha"] == sha)
        check("when.paths: pipeline created for a src change", p is not None)
        claimed = drain({})
        check("when.paths: only the matching job is created",
              [s["job_name"] for s in claimed] == ["code"],
              str([s["job_name"] for s in claimed]))
        sha = commit_push("docs change", {"docs/guide.md": "# guide\n"})
        p = wait_pipeline(lambda p: p["sha"] == sha)
        check("when.paths: pipeline created for a docs change", p is not None)
        claimed = drain({})
        check("when.paths: the other job runs for its own paths",
              [s["job_name"] for s in claimed] == ["docs"],
              str([s["job_name"] for s in claimed]))

        # --- S4: when.status failure / always -------------------------
        status_cfg = (
            "version: 1\n"
            "jobs:\n"
            "  main:\n"
            "    script:\n"
            "      - echo main\n"
            "  cleanup:\n"
            "    when:\n"
            "      status: failure\n"
            "    script:\n"
            "      - echo cleanup\n"
            "  report:\n"
            "    when:\n"
            "      status: always\n"
            "    script:\n"
            "      - echo report\n"
        )
        sha = commit_push("status config", {".okuninushi-ci.yml": status_cfg})
        p = wait_pipeline(lambda p: p["sha"] == sha)
        check("when.status: pipeline created", p is not None)
        claimed = drain({"main": "failed"})
        names = sorted(s["job_name"] for s in claimed)
        check("when.status: failure job runs after a failure, always job runs too",
              names == ["cleanup", "main", "report"], str(names))
        p = wait_pipeline(lambda p: p["sha"] == sha and p["status"] == "failed")
        check("when.status: pipeline still fails overall", p is not None)
        sha = commit_push("status config run 2", {"note.txt": "again\n"})
        p = wait_pipeline(lambda p: p["sha"] == sha)
        claimed = drain({})
        names = sorted(s["job_name"] for s in claimed)
        check("when.status: failure job does not run when nothing failed",
              names == ["main", "report"], str(names))
        p = wait_pipeline(lambda p: p["sha"] == sha and p["status"] == "success")
        check("when.status: pipeline succeeds with the failure job skipped",
              p is not None)

        # --- S5: schedules --------------------------------------------
        trivial_cfg = (
            "version: 1\njobs:\n  hello:\n    script:\n      - echo hi\n"
        )
        commit_push("trivial config", {".okuninushi-ci.yml": trivial_cfg})
        drain({})
        status, _, body = admin.get("/demo/settings")
        check("schedules: settings page carries the schedules section",
              status == 200 and "/demo/settings/ci_schedules" in body)
        status, _, _ = admin.post("/demo/settings/ci_schedules", admin.form(
            name="bad-cron", repository_id=str(repo_id), branch="main",
            cron="not a cron"))
        status, _, body = admin.get("/demo/settings")
        check("schedules: an invalid cron expression is not registered",
              "bad-cron" not in body)
        status, _, _ = admin.post("/demo/settings/ci_schedules", admin.form(
            name="every-minute", repository_id=str(repo_id), branch="main",
            cron="* * * * *"))
        check("schedules: registration accepted", status == 303, f"status={status}")
        status, _, body = admin.get("/demo/settings")
        check("schedules: the schedule shows on the settings page",
              status == 200 and "every-minute" in body)

        def heartbeat():
            api(port, "POST", "/api/v1/ci/runners/heartbeat", bearer(runner_token), {})

        deadline = time.time() + 170
        sched_pipe = None
        while time.time() < deadline:
            heartbeat()
            sched_pipe = next(
                (p for p in list_pipelines() if p["event"] == "schedule"), None)
            if sched_pipe is not None:
                break
            time.sleep(4)
        check("schedules: a * * * * * schedule fires via runner polling",
              sched_pipe is not None)
        if sched_pipe is not None:
            claimed = drain({})
            names = [s["job_name"] for s in claimed]
            check("schedules: the fired pipeline's job runs",
                  len(names) >= 1 and all(n == "hello" for n in names),
                  str(names))

        # --- S6: real runner — cache / retry / services ----------------
        svc_port = 18741
        real_cfg = (
            "version: 1\n"
            "jobs:\n"
            "  svc:\n"
            "    services:\n"
            "      echo-srv:\n"
            "        command: \"python3 -m http.server 18741 --bind 127.0.0.1\"\n"
            "        port: 18741\n"
            "        wait: 20\n"
            "    script:\n"
            "      - python3 -c \"import socket; "
            "socket.create_connection(('127.0.0.1', 18741), timeout=3).close(); "
            "print('service reachable')\"\n"
            "  cached:\n"
            "    cache:\n"
            "      key: \"deps-{branch}\"\n"
            "      paths: [cachedata]\n"
            "    script: |\n"
            "      if [ -f cachedata/marker.txt ]; then echo CACHE-HIT; "
            "else echo CACHE-MISS; mkdir -p cachedata; "
            "echo warmed > cachedata/marker.txt; fi\n"
            "  flaky:\n"
            "    retry: 2\n"
            "    script: |\n"
            "      if [ -f .flaky-once ]; then echo FLAKY-OK; "
            "else touch .flaky-once; echo FLAKY-FAIL; exit 1; fi\n"
        )
        runner_cfg = {
            "api_base": f"http://127.0.0.1:{port}",
            "token": runner_token,
            "name": "ci-enh-real",
            "work_dir": os.path.join(tmp, "runner-work"),
            "cache_dir": os.path.join(tmp, "runner-cache"),
            "poll_interval_secs": 1,
            "concurrency": 1,
        }
        cfg_path = os.path.join(tmp, "runner.json")
        with open(cfg_path, "w") as fh:
            json.dump(runner_cfg, fh)
        sha = commit_push("real runner config", {".okuninushi-ci.yml": real_cfg})
        runner_proc = subprocess.Popen(
            [sys.executable, RUNNER, cfg_path],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        p = wait_pipeline(
            lambda p: p["sha"] == sha and p["status"] == "success", timeout=150)
        check("real runner: cache/retry/service pipeline succeeds", p is not None,
              str([(x["sha"][:8], x["status"]) for x in list_pipelines()]))
        if p is not None:
            logs = pipeline_logs(p["id"])
            check("service: readiness waited and the port was reachable",
                  "service echo-srv: ready on port 18741" in logs
                  and "service reachable" in logs)
            check("retry: the flaky job needed and used a second attempt",
                  "retry: attempt 2 of 3" in logs and "FLAKY-OK" in logs)
            check("cache: first run misses and saves",
                  "CACHE-MISS" in logs and "cache saved: deps-main" in logs)
            code, manual = api_json(port, "POST",
                                    f"/api/v1/repos/{repo_id}/pipelines",
                                    bearer(admin_token), {"ref": "main"})
            check("cache: manual rerun created", code == 201, f"code={code}")
            p2 = wait_pipeline(
                lambda p: p["id"] == manual.get("id") and p["status"] == "success",
                timeout=150)
            check("cache: second run succeeds", p2 is not None)
            if p2 is not None:
                logs2 = pipeline_logs(p2["id"])
                check("cache: second run restores and hits",
                      "cache restored: deps-main.tar.gz" in logs2
                      and "CACHE-HIT" in logs2,
                      logs2[:400])
        if runner_proc is not None:
            runner_proc.terminate()
            try:
                runner_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                runner_proc.kill()
            runner_proc = None

    finally:
        if runner_proc is not None:
            runner_proc.terminate()
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        if keep:
            print(f"kept scratch dir: {tmp}")
        else:
            import shutil
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
