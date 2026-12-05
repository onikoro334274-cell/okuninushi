#!/usr/bin/env python3
"""Okuninushi CI runner (DESIGN.md 5.10).

A standalone, portable CI runner in the GitLab Runner model: it
polls an Okuninushi instance for jobs, checks out the exact commit,
runs the `.okuninushi-ci.yml` script lines, streams the (secret-masked)
log back, and reports the result. Standard library only — it runs
anywhere Python 3 and git are available, including a PC outside the
server's network (outbound HTTPS only; no inbound ports).

Setup:
    1. A site admin creates the runner on /admin/runners and copies
       the token shown there (it is displayed exactly once).
    2. Copy config.example.json to runner.json and fill in
       `api_base` (the instance URL) and `token`.
    3. Run:  python3 runner.py [path/to/runner.json]
       Or set OKUNINUSHI_CI_API_BASE / OKUNINUSHI_CI_TOKEN and skip the file.
    4. To run it as a service, see hayatama-runner.service
       (systemd unit example) in this directory.

Token resolution order (first hit wins): the OKUNINUSHI_CI_TOKEN
environment variable, then the file named by the `token_file`
config key (its content, whitespace-trimmed), then the `token`
config key. `token_file` keeps the secret out of the main config
file so runner.json can be shared or committed without it.

The shell that runs script lines is the `shell` config key: a list
of argv words the command line is appended to (for example
["/bin/sh", "-c"] or ["powershell", "-NoProfile", "-Command"]), or
a single program name (then "-c" is appended, "/c" on Windows).
The default is ["/bin/sh", "-c"], or ["cmd", "/c"] on Windows.
On Windows the runner also kills job process trees with
taskkill /T /F, starts children without a console window, and
passes the SystemRoot/windir/ComSpec variables CI tools need.

Security notes: the runner executes arbitrary shell commands from
anyone who can push to a repository with a CI config. Run it as a
dedicated OS user, on a machine (or VM/container) you are willing
to let CI jobs use, never as a user that can read the Okuninushi
server's data directory.
"""

from __future__ import annotations

import json
import os
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

MAX_LOG_BYTES = 5 * 1024 * 1024
MAX_ARTIFACT_BYTES = 100 * 1024 * 1024
FLUSH_INTERVAL_SECS = 5.0
FLUSH_BYTES = 32 * 1024
HEARTBEAT_INTERVAL_SECS = 60.0

IS_WINDOWS = os.name == "nt"

STOP = threading.Event()


class RunnerAuthError(RuntimeError):
    """The server rejected the runner token (HTTP 401). Retrying
    cannot fix a bad token, so the poll loop stops on this."""


def log(msg: str) -> None:
    print(f"[{time.strftime('%Y-%m-%d %H:%M:%S')}] {msg}", flush=True)


# ---------------------------------------------------------------- config

def parse_shell(value) -> list[str]:
    """The `shell` config value as an argv prefix: a list is used
    as-is; a single program name gets "-c" ("/c" on Windows)
    appended. Default: /bin/sh -c, or cmd /c on Windows."""
    if value is None:
        return ["cmd", "/c"] if IS_WINDOWS else ["/bin/sh", "-c"]
    if isinstance(value, list) and value and all(isinstance(v, str) for v in value):
        return list(value)
    if isinstance(value, str) and value:
        return [value, "/c" if IS_WINDOWS else "-c"]
    raise SystemExit("invalid 'shell' in runner config (list of words or a program name)")


class Config:
    def __init__(self, path: str | None):
        data: dict = {}
        if path:
            with open(path, encoding="utf-8") as fh:
                data = json.load(fh)
        self.api_base = (
            os.environ.get("OKUNINUSHI_CI_API_BASE")
            or data.get("api_base", "")
        ).rstrip("/")
        # Token precedence: environment, then token_file, then the
        # inline token (see the module docstring).
        token = os.environ.get("OKUNINUSHI_CI_TOKEN") or ""
        if not token and data.get("token_file"):
            token_path = os.path.expanduser(str(data["token_file"]))
            try:
                with open(token_path, encoding="utf-8") as fh:
                    token = fh.read().strip()
            except OSError as e:
                raise SystemExit(f"cannot read token_file {token_path}: {e}")
        self.token = token or data.get("token", "")
        self.shell = parse_shell(data.get("shell"))
        # `prelude`: a snippet prepended to every script
        # invocation. The same shell process runs the prelude and
        # then the script, so variables, functions and shell
        # settings defined by the prelude are visible to the script
        # (on Windows wrappers this replaces hand-rolled setup such
        # as the UTF-8 code page or $ErrorActionPreference). It
        # applies to `script:` and `after_script:`, to block
        # scalars (one invocation) and to plain per-line lists
        # alike, because it is woven into each invocation's command
        # string. Default "" = no prelude, behaviour unchanged.
        prelude = data.get("prelude", "")
        if not isinstance(prelude, str):
            raise SystemExit("invalid 'prelude' in runner config (a string)")
        self.prelude = prelude
        # `pass_env`: names of environment variables inherited
        # from the runner process into job children. The default
        # stays the historical minimal environment (PATH/HOME/LANG/
        # TERM plus platform extras and the job spec's env) —
        # nothing else is inherited unless the operator lists it
        # here. A listed name that is unset in the runner process
        # is simply absent for the job.
        pass_env = data.get("pass_env", [])
        if not isinstance(pass_env, list) or not all(
            isinstance(v, str) and v and "=" not in v for v in pass_env
        ):
            raise SystemExit(
                "invalid 'pass_env' in runner config (a list of variable names)"
            )
        self.pass_env = list(pass_env)
        self.name = data.get("name", "runner")
        self.work_dir = data.get("work_dir") or os.path.join(
            os.path.expanduser("~"), "hayatama-work"
        )
        self.poll_interval = float(data.get("poll_interval_secs", 5))
        self.concurrency = max(1, min(4, int(data.get("concurrency", 1))))
        self.local_repos_dir = data.get("local_repos_dir") or None
        self.keep_failed_workdir = bool(data.get("keep_failed_workdir", False))
        if not self.api_base or not self.token:
            raise SystemExit(
                "api_base and token are required (config file or "
                "OKUNINUSHI_CI_API_BASE / OKUNINUSHI_CI_TOKEN)"
            )


# ---------------------------------------------------------------- HTTP

class Api:
    def __init__(self, cfg: Config):
        self.base = cfg.api_base
        self.token = cfg.token

    def request(self, method: str, path: str, payload: dict | None = None):
        url = self.base + path
        body = None
        headers = {"Authorization": f"Bearer {self.token}"}
        if payload is not None:
            body = json.dumps(payload).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=body, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                raw = resp.read()
                return resp.status, (json.loads(raw) if raw else {})
        except urllib.error.HTTPError as e:
            raw = e.read()
            try:
                detail = json.loads(raw) if raw else {}
            except json.JSONDecodeError:
                detail = {}
            return e.code, detail

    def heartbeat(self) -> int:
        status, _ = self.request("POST", "/api/v1/ci/runners/heartbeat", {})
        return status

    def next_job(self) -> dict | None:
        status, data = self.request("GET", "/api/v1/ci/jobs/next")
        if status == 204:
            return None
        if status == 401:
            raise RunnerAuthError("job poll failed: HTTP 401 invalid runner token")
        if status != 200:
            raise RuntimeError(f"job poll failed: HTTP {status} {data}")
        return data

    def upload_artifact(self, job_id: int, rel_path: str, data: bytes) -> int:
        """Upload one artifact file (raw bytes; the checkout-relative
        path rides in a header). Returns the HTTP status."""
        url = self.base + f"/api/v1/ci/jobs/{job_id}/artifacts"
        headers = {
            "Authorization": f"Bearer {self.token}",
            "Content-Type": "application/octet-stream",
            "X-Artifact-Path": urllib.parse.quote(rel_path),
        }
        req = urllib.request.Request(url, data=data, headers=headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                resp.read()
                return resp.status
        except urllib.error.HTTPError as e:
            e.read()
            return e.code

    def list_downloads(self, job_id: int):
        """Artifacts of this pipeline available to this job (the
        ones produced by the jobs named in its `downloads:`).
        Returns (HTTP status, parsed body)."""
        return self.request("GET", f"/api/v1/ci/jobs/{job_id}/artifacts")

    def download_artifact(self, job_id: int, artifact_id: int):
        """One artifact's raw bytes. Returns (HTTP status, bytes)."""
        url = self.base + f"/api/v1/ci/jobs/{job_id}/artifacts/{artifact_id}"
        req = urllib.request.Request(
            url,
            headers={"Authorization": f"Bearer {self.token}"},
            method="GET",
        )
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                return resp.status, resp.read()
        except urllib.error.HTTPError as e:
            e.read()
            return e.code, b""

    def send_log(self, job_id: int, text: str) -> bool:
        """Returns True when the server asks to cancel the job."""
        status, data = self.request(
            "POST", f"/api/v1/ci/jobs/{job_id}/log", {"text": text}
        )
        if status != 200:
            raise RuntimeError(f"log upload failed: HTTP {status} {data}")
        return bool(data.get("cancel"))

    def finish(self, job_id: int, status: str, exit_code: int) -> None:
        code, data = self.request(
            "POST",
            f"/api/v1/ci/jobs/{job_id}/finish",
            {"status": status, "exit_code": exit_code},
        )
        if code != 200:
            raise RuntimeError(f"finish failed: HTTP {code} {data}")


# ---------------------------------------------------------------- masking

class Masker:
    def __init__(self, values: list[str]):
        self.values = [v for v in values if len(v) >= 3]

    def mask(self, text: str) -> str:
        for v in self.values:
            text = text.replace(v, "***")
        return text


# ---------------------------------------------------------------- job run

class JobRun:
    def __init__(self, cfg: Config, api: Api, spec: dict):
        self.cfg = cfg
        self.api = api
        self.spec = spec
        self.job_id = int(spec["job_id"])
        self.workdir = os.path.join(cfg.work_dir, f"job-{self.job_id}")
        self.masker = Masker(spec.get("masked_values") or [])
        self.buffer: list[str] = []
        self.buffer_bytes = 0
        self.sent_bytes = 0
        self.truncated = False
        self.lock = threading.Lock()
        self.cancel_requested = threading.Event()
        self.proc: subprocess.Popen | None = None

    # -- log shipping ------------------------------------------------

    def feed(self, text: str) -> None:
        text = self.masker.mask(text)
        with self.lock:
            if self.truncated:
                return
            self.buffer.append(text)
            self.buffer_bytes += len(text.encode("utf-8"))
            if self.sent_bytes + self.buffer_bytes > MAX_LOG_BYTES:
                marker = "\n... log truncated (5 MiB limit)\n"
                self.buffer.append(marker)
                self.buffer_bytes += len(marker.encode("utf-8"))
                self.truncated = True
            flush = self.buffer_bytes >= FLUSH_BYTES
        if flush:
            self.flush()

    def flush(self) -> None:
        with self.lock:
            if not self.buffer:
                return
            text = "".join(self.buffer)
            self.buffer = []
            self.buffer_bytes = 0
        try:
            cancel = self.api.send_log(self.job_id, text)
        except Exception as e:  # a lost log chunk must not kill the job
            log(f"job {self.job_id}: log upload error: {e}")
            return
        self.sent_bytes += len(text.encode("utf-8"))
        if cancel:
            self.cancel_requested.set()

    def flush_loop(self) -> None:
        while not self.cancel_requested.wait(FLUSH_INTERVAL_SECS):
            if self.proc is None or self.proc.poll() is not None:
                return
            self.flush()

    # -- process control ----------------------------------------------

    def kill_group(self) -> None:
        proc = self.proc
        if proc is None or proc.poll() is not None:
            return
        if IS_WINDOWS:
            # No process groups / SIGKILL on Windows: taskkill /T
            # takes down the whole tree rooted at the child.
            try:
                subprocess.run(
                    ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=15,
                )
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass
            return
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            return
        try:
            proc.wait(timeout=3)
            return
        except subprocess.TimeoutExpired:
            pass
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass

    def run_command(self, cmd_env: dict, argv: list[str], cwd: str) -> int:
        """Run one command, streaming output; returns its exit code,
        or -1 when killed by timeout/cancel."""
        popen_extra: dict = {}
        if IS_WINDOWS:
            # Own process group (so the tree can be addressed) and
            # no console window flashing up for every command.
            popen_extra["creationflags"] = (
                subprocess.CREATE_NEW_PROCESS_GROUP | subprocess.CREATE_NO_WINDOW
            )
        else:
            popen_extra["start_new_session"] = True
        proc = subprocess.Popen(
            argv,
            cwd=cwd,
            env=cmd_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
            **popen_extra,
        )
        self.proc = proc
        flusher = threading.Thread(target=self.flush_loop, daemon=True)
        flusher.start()
        deadline = time.monotonic() + float(self.spec["timeout_secs"])
        state = {"timed_out": False}

        def watch() -> None:
            while proc.poll() is None:
                if self.cancel_requested.is_set() or STOP.is_set():
                    self.kill_group()
                    return
                if time.monotonic() > deadline:
                    state["timed_out"] = True
                    self.kill_group()
                    return
                time.sleep(0.2)

        watcher = threading.Thread(target=watch, daemon=True)
        watcher.start()
        assert proc.stdout is not None
        for line in proc.stdout:
            self.feed(line)
        rc = proc.wait()
        self.proc = None
        self.flush()
        if self.cancel_requested.is_set() or STOP.is_set():
            self.feed("== job canceled ==\n")
            self.flush()
            return -1
        if state["timed_out"]:
            self.feed(
                f"== job timed out after {self.spec['timeout_secs']}s ==\n"
            )
            self.flush()
            return -1
        return rc

    # -- checkout + script ---------------------------------------------

    def checkout(self, cmd_env: dict) -> int:
        os.makedirs(self.cfg.work_dir, exist_ok=True)
        if os.path.exists(self.workdir):
            shutil.rmtree(self.workdir, ignore_errors=True)
        spec = self.spec
        # git needs the proxy settings of the runner's own
        # environment when the instance is reached through an HTTP
        # proxy (the job script env stays minimal on purpose).
        git_env = dict(cmd_env)
        for key in ("http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY",
                    "no_proxy", "NO_PROXY"):
            if key in os.environ:
                git_env[key] = os.environ[key]
        if self.cfg.local_repos_dir:
            source = os.path.join(
                self.cfg.local_repos_dir,
                spec["project_key"],
                f"{spec['repo']}.git",
            )
            argv = ["git", "clone", "--quiet", source, self.workdir]
        else:
            url = self.cfg.api_base + spec["clone_path"]
            argv = [
                "git",
                "-c",
                f"http.extraHeader=Authorization: Bearer {self.cfg.token}",
                "clone",
                "--quiet",
                url,
                self.workdir,
            ]
        rc = self.run_command(git_env, argv, self.cfg.work_dir)
        if rc != 0:
            return rc
        return self.run_command(
            git_env, ["git", "checkout", "--quiet", spec["sha"]], self.workdir
        )

    def run_shell(self, cmd_env: dict, line: str) -> int:
        """Run one script entry through the configured shell. An
        entry may itself contain newlines (a block-scalar script):
        it still goes to ONE shell invocation, so variables set on
        its first line survive to the last — unlike separate list
        entries, which each run in their own shell process.

        The configured `prelude` is woven into the SAME
        invocation, ahead of the entry: prelude and script share
        one shell process, so what the prelude defines (variables,
        functions, shell settings) is visible to the script. This
        holds for block scalars and per-line entries alike; the
        log shows the entry as written in the pipeline file, not
        the woven command."""
        command = line
        if self.cfg.prelude:
            command = self.cfg.prelude.rstrip("\n") + "\n" + line
        self.feed(f"$ {line}\n")
        self.flush()
        return self.run_command(cmd_env, self.cfg.shell + [command], self.workdir)

    def upload_artifacts(self, arts: dict) -> None:
        import glob as glob_mod

        seen: list[str] = []
        for pattern in arts.get("paths") or []:
            matches = glob_mod.glob(
                os.path.join(self.workdir, pattern), recursive=True
            )
            for path in sorted(matches):
                if not os.path.isfile(path):
                    continue
                rel = os.path.relpath(path, self.workdir).replace(os.sep, "/")
                if rel == ".git" or rel.startswith(".git/") or rel in seen:
                    continue
                seen.append(rel)
                size = os.path.getsize(path)
                if size > MAX_ARTIFACT_BYTES:
                    self.feed(
                        f"== artifact skipped (over the 100 MiB limit): {rel} ==\n"
                    )
                    continue
                with open(path, "rb") as fh:
                    data = fh.read()
                status = self.api.upload_artifact(self.job_id, rel, data)
                if status in (200, 201):
                    self.feed(f"== artifact uploaded: {rel} ({size} bytes) ==\n")
                else:
                    self.feed(
                        f"== artifact upload failed: {rel} (HTTP {status}) ==\n"
                    )
        if not seen:
            self.feed("== no files matched the artifact paths ==\n")
        self.flush()

    def download_artifacts(self, names: list[str]) -> bool:
        """Expand the artifacts of the jobs named in `downloads:`
        into this job's workspace. Returns False when
        any named job has no artifacts available — never uploaded
        or already expired — in which case the caller fails the
        job before its script runs: building on silently missing
        inputs would produce wrong results with a green check.
        Artifact names are server-validated relative paths; the
        runner re-checks them before writing, defence in depth."""
        try:
            status, data = self.api.list_downloads(self.job_id)
        except Exception as e:
            self.feed(f"== artifact download failed: {e} ==\n")
            self.flush()
            return False
        if status != 200:
            self.feed(
                f"== artifact download failed: list request HTTP {status} ==\n"
            )
            self.flush()
            return False
        artifacts = data.get("artifacts") or []
        present = {a.get("job_name") for a in artifacts}
        missing = [n for n in names if n not in present]
        if missing:
            for n in missing:
                self.feed(
                    f"== artifact download failed: no artifacts available "
                    f"from job '{n}' (not uploaded or expired) ==\n"
                )
            self.flush()
            return False
        for a in artifacts:
            rel = str(a.get("name") or "")
            parts = rel.split("/")
            if (
                not rel
                or rel.startswith("/")
                or "\\" in rel
                or any(p in ("", ".", "..") for p in parts)
            ):
                self.feed(f"== artifact download skipped (bad path): {rel} ==\n")
                continue
            status, blob = self.api.download_artifact(
                self.job_id, int(a.get("id") or 0)
            )
            if status != 200:
                self.feed(
                    f"== artifact download failed: {rel} "
                    f"from job '{a.get('job_name')}' (HTTP {status}) ==\n"
                )
                self.flush()
                return False
            dest = os.path.join(self.workdir, *parts)
            os.makedirs(os.path.dirname(dest), exist_ok=True)
            with open(dest, "wb") as fh:
                fh.write(blob)
            self.feed(
                f"== artifact downloaded from job '{a.get('job_name')}': "
                f"{rel} ({len(blob)} bytes) ==\n"
            )
        self.flush()
        return True

    def job_env(self) -> dict:
        """The environment for checkout and script children.

        Minimal by default: PATH/HOME/LANG/TERM (plus the Windows
        essentials on Windows) and the job spec's own env. PATH is
        always inherited as a whole from the runner process. The
        `pass_env` config additionally inherits the named
        variables from the runner process — and only those; with
        no `pass_env` configured the behaviour is exactly the
        historical one. The spec's env wins over inherited values
        on a name clash, since it is the more specific source."""
        spec = self.spec
        env = {
            "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
            "HOME": self.workdir,
            "LANG": os.environ.get("LANG", "C.UTF-8"),
            "TERM": "dumb",
        }
        if IS_WINDOWS:
            # The minimal POSIX-style env above starves Windows
            # tools: git and most compilers need SystemRoot & co.
            system_root = os.environ.get("SystemRoot", r"C:\Windows")
            env["SystemRoot"] = system_root
            env["windir"] = os.environ.get("windir", system_root)
            env["ComSpec"] = os.environ.get(
                "ComSpec", os.path.join(system_root, "System32", "cmd.exe")
            )
            for key in ("PATHEXT", "TEMP", "TMP", "USERPROFILE"):
                if key in os.environ:
                    env[key] = os.environ[key]
        for key in self.cfg.pass_env:
            if key in os.environ:
                env[key] = os.environ[key]
        env.update({k: str(v) for k, v in (spec.get("env") or {}).items()})
        return env

    def execute(self) -> tuple[str, int]:
        spec = self.spec
        env = self.job_env()
        self.feed(
            f"== Okuninushi CI: pipeline #{spec['pipeline_number']} "
            f"job {spec['job_name']} on runner {self.cfg.name} ==\n"
        )
        rc = self.checkout(env)
        if rc != 0:
            self.flush()
            if self.cancel_requested.is_set():
                return "canceled", -1
            return "failed", rc
        # Artifact downloads: the artifacts of the jobs
        # named in `downloads:` are expanded into the fresh checkout
        # before the script runs. A named job with nothing available
        # fails the job here (see download_artifacts).
        downloads = spec.get("downloads") or []
        if downloads:
            if not self.download_artifacts(downloads):
                self.flush()
                if self.cancel_requested.is_set():
                    return "canceled", -1
                return "failed", 1
        status, exit_code = "success", 0
        for line in spec["script"]:
            rc = self.run_shell(env, line)
            if self.cancel_requested.is_set() or STOP.is_set():
                return "canceled", -1
            if rc != 0:
                status, exit_code = "failed", rc
                break
        # after_script runs whenever the checkout succeeded, pass or
        # fail; its own exit codes never change the job result.
        after = spec.get("after_script") or []
        if after:
            self.feed("== after_script ==\n")
            self.flush()
            for line in after:
                self.run_shell(env, line)
                if self.cancel_requested.is_set() or STOP.is_set():
                    return "canceled", -1
        # Artifacts are collected on success and failure alike (build
        # outputs on success, diagnostics on failure).
        arts = spec.get("artifacts")
        if arts:
            self.upload_artifacts(arts)
        return status, exit_code

    def run(self) -> None:
        spec = self.spec
        log(
            f"job {self.job_id}: pipeline #{spec['pipeline_number']} "
            f"{spec['project_key']}/{spec['repo']}@{spec['sha'][:8]} "
            f"job {spec['job_name']}"
        )
        status, exit_code = "failed", -1
        try:
            status, exit_code = self.execute()
        except Exception as e:
            log(f"job {self.job_id}: runner error: {e}")
            try:
                self.feed(f"== runner error: {e} ==\n")
                self.flush()
            except Exception:
                pass
        try:
            self.api.finish(self.job_id, status, exit_code)
        except Exception as e:
            log(f"job {self.job_id}: could not report finish: {e}")
        log(f"job {self.job_id}: {status} (exit {exit_code})")
        keep = status == "failed" and self.cfg.keep_failed_workdir
        if not keep and os.path.exists(self.workdir):
            shutil.rmtree(self.workdir, ignore_errors=True)


# ---------------------------------------------------------------- main loop

def heartbeat_loop(api: Api) -> None:
    while not STOP.wait(HEARTBEAT_INTERVAL_SECS):
        try:
            if api.heartbeat() == 401:
                log("error: runner token rejected (HTTP 401); stopping")
                STOP.set()
                return
        except Exception as e:
            log(f"heartbeat failed: {e}")


def main(argv: list[str]) -> int:
    cfg_path = argv[1] if len(argv) > 1 else None
    if cfg_path is None and os.path.exists("runner.json"):
        cfg_path = "runner.json"
    cfg = Config(cfg_path)
    api = Api(cfg)
    os.makedirs(cfg.work_dir, exist_ok=True)
    log(
        f"hayatama-runner '{cfg.name}' polling {cfg.api_base} "
        f"(concurrency {cfg.concurrency}, work_dir {cfg.work_dir})"
    )
    try:
        if api.heartbeat() == 401:
            # A rejected token will never start working on its own;
            # say so in one line and exit instead of polling forever.
            log(
                "error: invalid runner token (HTTP 401) — check the token "
                "(runner.json / token_file / OKUNINUSHI_CI_TOKEN) and restart"
            )
            return 1
    except Exception as e:
        log(f"initial heartbeat failed (continuing): {e}")

    def on_signal(signum, _frame):
        log(f"signal {signum}: shutting down")
        STOP.set()

    signal.signal(signal.SIGTERM, on_signal)
    signal.signal(signal.SIGINT, on_signal)
    threading.Thread(target=heartbeat_loop, args=(api,), daemon=True).start()

    workers: list[threading.Thread] = []
    while not STOP.is_set():
        workers = [w for w in workers if w.is_alive()]
        if len(workers) >= cfg.concurrency:
            STOP.wait(0.5)
            continue
        try:
            spec = api.next_job()
        except RunnerAuthError as e:
            log(f"error: {e} — stopping (fix the token and restart)")
            STOP.set()
            break
        except Exception as e:
            log(f"poll failed: {e}")
            STOP.wait(min(30.0, cfg.poll_interval * 4))
            continue
        if spec is None:
            STOP.wait(cfg.poll_interval)
            continue
        worker = threading.Thread(
            target=JobRun(cfg, api, spec).run, daemon=True
        )
        worker.start()
        workers.append(worker)
    for w in workers:
        w.join(timeout=10)
    log("runner stopped")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
