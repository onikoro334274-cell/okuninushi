#!/usr/bin/env python3
"""Hayatama runner checks: token handling and shell config.

Covers startup authentication errors (a 401 at startup is one clear line and an
exit, not an endless poll), token_file and its precedence
(env > token_file > inline token), and `shell` config parsing
(the POSIX default stays /bin/sh -c).

The 401 behaviour is exercised against a stub API in a subprocess;
the config rules are checked by importing runner.py directly.
Standard library only. Usage: python3 tests/runner_check.py [--keep]
"""

from __future__ import annotations

import http.server
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RUNNER = os.path.join(ROOT, "hayatama", "runner.py")
GOOD = "good-token"

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


SEEN: list[str] = []


class StubHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):  # keep the suite quiet
        pass

    def _auth_ok(self) -> bool:
        auth = self.headers.get("Authorization", "")
        SEEN.append(auth)
        return auth == f"Bearer {GOOD}"

    def do_POST(self):
        if self.path == "/api/v1/ci/runners/heartbeat":
            code = 200 if self._auth_ok() else 401
            body = b"{}"
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        self.send_response(404)
        self.end_headers()

    def do_GET(self):
        if self.path == "/api/v1/ci/jobs/next":
            if not self._auth_ok():
                self.send_response(401)
                self.end_headers()
                return
            self.send_response(204)
            self.end_headers()
            return
        self.send_response(404)
        self.end_headers()


def load_runner_module():
    spec = importlib.util.spec_from_file_location("hayatama_runner", RUNNER)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def main() -> int:
    keep = "--keep" in sys.argv
    tmp = tempfile.mkdtemp(prefix="okuninushi-runner-")
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), StubHandler)
    port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        mod = load_runner_module()

        # --- shell parsing --------------------------------------
        if os.name == "nt":
            check("#17 default shell on Windows is cmd /c",
                  mod.parse_shell(None) == ["cmd", "/c"])
        else:
            check("#17 default shell stays /bin/sh -c",
                  mod.parse_shell(None) == ["/bin/sh", "-c"])
            check("#17 a program name gets -c appended",
                  mod.parse_shell("bash") == ["bash", "-c"])
        check("#17 an argv list is used as-is",
              mod.parse_shell(["pwsh", "-NoProfile", "-Command"])
              == ["pwsh", "-NoProfile", "-Command"])

        # --- token_file + precedence ------------------------------
        token_file = os.path.join(tmp, "token.txt")
        with open(token_file, "w") as fh:
            fh.write(GOOD + "\n")

        def write_cfg(fname: str, **kw) -> str:
            path = os.path.join(tmp, fname)
            with open(path, "w") as fh:
                json.dump(kw, fh)
            return path

        base = {"api_base": f"http://127.0.0.1:{port}", "name": "t"}
        saved_env = os.environ.pop("OKUNINUSHI_CI_TOKEN", None)
        try:
            cfg = mod.Config(write_cfg("a.json", token_file=token_file, **base))
            check("#29 token_file supplies the token (trimmed)",
                  cfg.token == GOOD, cfg.token)
            cfg = mod.Config(write_cfg(
                "b.json", token_file=token_file, token="inline-token", **base))
            check("#29 token_file wins over the inline token",
                  cfg.token == GOOD, cfg.token)
            os.environ["OKUNINUSHI_CI_TOKEN"] = "env-token"
            cfg = mod.Config(write_cfg(
                "c.json", token_file=token_file, token="inline-token", **base))
            check("#29 the environment wins over token_file",
                  cfg.token == "env-token", cfg.token)
        finally:
            if saved_env is None:
                os.environ.pop("OKUNINUSHI_CI_TOKEN", None)
            else:
                os.environ["OKUNINUSHI_CI_TOKEN"] = saved_env

        # --- a bad token at startup is one line and an exit -------
        bad_cfg = write_cfg("bad.json", token="wrong-token",
                            poll_interval_secs=1, **base)
        proc = subprocess.run(
            [sys.executable, RUNNER, bad_cfg],
            capture_output=True, text=True, timeout=30)
        check("#28 startup 401 exits instead of polling forever",
              proc.returncode == 1, f"rc={proc.returncode} out={proc.stdout[-200:]}")
        check("#28 startup 401 says the token is invalid, in one line",
              "invalid runner token" in proc.stdout, proc.stdout[-300:])

        # And the good token (via token_file) starts polling normally.
        good_cfg = write_cfg("good.json", token_file=token_file,
                             poll_interval_secs=1, **base)
        proc = subprocess.Popen(
            [sys.executable, RUNNER, good_cfg],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        try:
            import time
            deadline = time.time() + 15
            saw = False
            while time.time() < deadline:
                if any(a == f"Bearer {GOOD}" for a in SEEN):
                    saw = True
                    break
                if proc.poll() is not None:
                    break
                time.sleep(0.2)
            check("#29 runner with token_file heartbeats with that token",
                  saw and proc.poll() is None,
                  f"saw={saw} rc={proc.poll()}")
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()

        # --- prelude + pass_env --------------------------------
        class DummyApi:
            def __init__(self):
                self.logs = []

            def send_log(self, job_id, text):
                self.logs.append(text)
                return False

        def make_run(cfg, job_id=9901):
            run = mod.JobRun(cfg, DummyApi(), {
                "job_id": job_id, "timeout_secs": 30, "script": [],
            })
            os.makedirs(run.workdir, exist_ok=True)
            return run

        if os.name != "nt":
            pcfg = mod.Config(write_cfg(
                "prelude.json", token=GOOD,
                prelude="PRELUDE_MARK=from-prelude", **base))
            prun = make_run(pcfg)
            rc = prun.run_shell(prun.job_env(),
                                'test "$PRELUDE_MARK" = from-prelude')
            check("#32 prelude runs before a per-line script entry",
                  rc == 0, f"rc={rc}")
            rc = prun.run_shell(
                prun.job_env(),
                'STEP=one\ntest "$PRELUDE_MARK" = from-prelude')
            check("#32 prelude also applies to block-scalar entries",
                  rc == 0, f"rc={rc}")
            ncfg = mod.Config(write_cfg("noprelude.json", token=GOOD, **base))
            nrun = make_run(ncfg, job_id=9902)
            rc = nrun.run_shell(nrun.job_env(), 'test -z "$PRELUDE_MARK"')
            check("#32 without a prelude nothing extra is defined",
                  rc == 0, f"rc={rc}")

        os.environ["HAYATAMA_PASSED_VAR"] = "passed-value"
        os.environ["HAYATAMA_UNLISTED_VAR"] = "unlisted-value"
        try:
            ecfg = mod.Config(write_cfg(
                "passenv.json", token=GOOD,
                pass_env=["HAYATAMA_PASSED_VAR"], **base))
            erun = make_run(ecfg, job_id=9903)
            env = erun.job_env()
            check("#32 pass_env variables reach the job environment",
                  env.get("HAYATAMA_PASSED_VAR") == "passed-value")
            check("#32 unlisted variables stay out of the job environment",
                  "HAYATAMA_UNLISTED_VAR" not in env)
            dcfg = mod.Config(write_cfg("defaultenv.json", token=GOOD, **base))
            drun = make_run(dcfg, job_id=9904)
            denv = drun.job_env()
            check("#32 default config keeps the minimal environment",
                  "HAYATAMA_PASSED_VAR" not in denv
                  and "HAYATAMA_UNLISTED_VAR" not in denv)
            if os.name != "nt":
                rc = erun.run_shell(
                    env, 'test "$HAYATAMA_PASSED_VAR" = passed-value')
                check("#32 pass_env variable is visible to the script",
                      rc == 0, f"rc={rc}")
                rc = erun.run_shell(env, 'test -z "$HAYATAMA_UNLISTED_VAR"')
                check("#32 unlisted variable is invisible to the script",
                      rc == 0, f"rc={rc}")
        finally:
            os.environ.pop("HAYATAMA_PASSED_VAR", None)
            os.environ.pop("HAYATAMA_UNLISTED_VAR", None)
    finally:
        server.shutdown()
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
