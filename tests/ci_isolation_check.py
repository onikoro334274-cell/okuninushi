#!/usr/bin/env python3
"""Okuninushi CI isolation checks (DESIGN.md 5.45).

Starts the release binary against a throwaway data directory and
drives the v2.45 Torifune step isolation:

  config errors (image/limits without isolation, an unknown
  isolation mode, isolation without an image, an unknown limits
  key) -> the job spec carries the isolation object (and a plain
  job's spec carries null) -> a real hayatama/runner.py whose
  torifune binary does not exist fails the isolated job with the
  reason in the log and never runs its script -> a plain job on
  the same runner still succeeds.

The actual in-container execution (PID 1, workspace bind mount,
exit-code propagation, timeout kill, OOM) needs a root Linux host
with Torifune and an imported image, so it is verified separately
on such a host.

Standard library only. Usage:

    cargo build --release
    python3 tests/ci_isolation_check.py [--keep]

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
    tmp = tempfile.mkdtemp(prefix="okuninushi-ci-iso-")
    port = free_port()
    base_env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    base_env["OKUNINUSHI_DATA_DIR"] = data_dir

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
            key="demo", name="Demo", description="ci isolation checks"))
        assert status == 303, f"project creation: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        check("repository creation", status == 303, f"status={status}")
        status, _, body = admin.post("/settings/tokens", admin.form(name="ci-iso"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        check("admin API token issued", status == 200 and m is not None)
        admin_token = m.group(0)
        _, repos = api_json(port, "GET", "/api/v1/projects/demo/repos", bearer(admin_token))
        repo_id = repos["repositories"][0]["id"]

        status, _, body = admin.post("/admin/runners", admin.form(
            name="iso-runner", description="driven by ci_isolation_check.py"))
        m = re.search(r"okuninushi-ci_[0-9a-f]{64}", body)
        check("runner registration shows the token once",
              status == 200 and m is not None)
        runner_token = m.group(0)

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

        def wait_pipeline(pred, timeout=30.0):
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

        def pipeline_logs(pipeline_id: int) -> str:
            root = os.path.join(data_dir, "ci", "logs", str(pipeline_id))
            out = []
            if os.path.isdir(root):
                for f in sorted(os.listdir(root)):
                    with open(os.path.join(root, f), errors="replace") as fh:
                        out.append(fh.read())
            return "\n".join(out)

        commit_push("readme", {"README.md": "# app\n"})

        # --- S1: configuration errors --------------------------------
        bad_configs = [
            ("image without isolation",
             "version: 1\njobs:\n  a:\n    script:\n      - x\n    image: debian\n",
             "isolation"),
            ("limits without isolation",
             "version: 1\njobs:\n  a:\n    script:\n      - x\n    limits:\n      memory: 512M\n",
             "isolation"),
            ("unknown isolation mode",
             "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: docker\n    image: debian\n",
             "unknown isolation"),
            ("isolation without an image",
             "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n",
             "image"),
            ("unknown limits key",
             "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n    image: debian\n    limits:\n      disk: 1G\n",
             "unknown key"),
            ("invalid image name",
             "version: 1\njobs:\n  a:\n    script:\n      - x\n    isolation: torifune\n    image: ../evil\n",
             "image"),
        ]
        for label, cfg_text, needle in bad_configs:
            sha = commit_push(f"bad: {label}", {".okuninushi-ci.yml": cfg_text})
            pe = wait_pipeline(lambda p: p["sha"] == sha and p["status"] == "error")
            check(f"config error: {label}",
                  pe is not None and needle in pe.get("message", ""),
                  pe.get("message", "none") if pe else "no pipeline")

        # --- S2: the spec carries the isolation object ---------------
        iso_cfg = (
            "version: 1\n"
            "jobs:\n"
            "  boxed:\n"
            "    isolation: torifune\n"
            "    image: debian\n"
            "    limits:\n"
            "      memory: 512M\n"
            "      cpu: 0.5\n"
            "      pids: 256\n"
            "    script:\n"
            "      - echo boxed\n"
            "  plain:\n"
            "    script:\n"
            "      - echo plain\n"
        )
        sha = commit_push("isolation config", {".okuninushi-ci.yml": iso_cfg})
        p = wait_pipeline(lambda p: p["sha"] == sha)
        check("spec: pipeline created", p is not None)
        specs = {}
        for _ in range(4):
            spec = claim()
            if spec is None:
                break
            specs[spec["job_name"]] = spec
        boxed = specs.get("boxed") or {}
        check("spec: isolated job carries the isolation object",
              boxed.get("isolation") == {
                  "mode": "torifune",
                  "image": "debian",
                  "memory_bytes": 512 * 1024 * 1024,
                  "cpu": 0.5,
                  "pids": 256,
              },
              json.dumps(boxed.get("isolation"))[:200])
        plain = specs.get("plain") or {}
        check("spec: plain job carries isolation null",
              "isolation" in plain and plain.get("isolation") is None,
              json.dumps(plain.get("isolation"))[:100])
        for spec in specs.values():
            finish(spec["job_id"], "success")
        p = wait_pipeline(lambda p: p["sha"] == sha and p["status"] == "success")
        check("spec: pipeline succeeds via the fake runner", p is not None)

        # --- S3/S4: a real runner without torifune --------------------
        runner_cfg = {
            "api_base": f"http://127.0.0.1:{port}",
            "token": runner_token,
            "name": "ci-iso-real",
            "work_dir": os.path.join(tmp, "runner-work"),
            "cache_dir": os.path.join(tmp, "runner-cache"),
            "poll_interval_secs": 1,
            "concurrency": 1,
            # The preflight failure under test: no torifune here.
            "torifune_bin": "/nonexistent/torifune",
        }
        cfg_path = os.path.join(tmp, "runner.json")
        with open(cfg_path, "w") as fh:
            json.dump(runner_cfg, fh)
        runner_proc = subprocess.Popen(
            [sys.executable, RUNNER, cfg_path],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )

        fail_cfg = (
            "version: 1\n"
            "jobs:\n"
            "  boxed:\n"
            "    isolation: torifune\n"
            "    image: debian\n"
            "    script:\n"
            "      - echo SHOULD-NOT-RUN\n"
        )
        sha = commit_push("isolated job, no torifune", {".okuninushi-ci.yml": fail_cfg})
        p = wait_pipeline(lambda p: p["sha"] == sha and p["status"] == "failed",
                          timeout=120)
        check("preflight: isolated job fails without a torifune binary",
              p is not None,
              str([(x["sha"][:8], x["status"]) for x in list_pipelines()]))
        if p is not None:
            logs = pipeline_logs(p["id"])
            check("preflight: the log names the reason",
                  "isolation failed: torifune binary not found" in logs,
                  logs[:300])
            check("preflight: the script never ran unisolated",
                  "SHOULD-NOT-RUN" not in logs)

        plain_cfg = (
            "version: 1\n"
            "jobs:\n"
            "  plain:\n"
            "    script:\n"
            "      - echo plain-ok\n"
        )
        sha = commit_push("plain job", {".okuninushi-ci.yml": plain_cfg})
        p = wait_pipeline(lambda p: p["sha"] == sha and p["status"] == "success",
                          timeout=120)
        check("regression: a plain job still succeeds on the same runner",
              p is not None)
        if p is not None:
            check("regression: plain job output is in the log",
                  "plain-ok" in pipeline_logs(p["id"]))

    finally:
        if runner_proc is not None:
            runner_proc.terminate()
            try:
                runner_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                runner_proc.kill()
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        if not keep:
            import shutil
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
