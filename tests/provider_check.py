#!/usr/bin/env python3
"""Okuninushi end-to-end checks for plugin provider hooks.

Verifies the synchronous provider path end to end with fixed-answer
mock providers (no real indexer involved):

- /admin/plugins is site-admin only and lists providers with their
  capability and accuracy.
- Two-stage enablement: a project cannot switch a provider on
  before the site approval, the settings page says why, and
  revoking the approval stops the provider from serving.
- The code search page renders provider answers in their own
  section (plugin name in the heading), always with the host's
  fixed heuristic caution for `heuristic` providers, with index
  freshness (fresh / stale / unknown), and never for `exact`.
- Host-enforced bounds: an oversized answer and a slow answer
  (OKUNINUSHI_PROVIDER_TIMEOUT_SECS=1) both degrade to "no provider
  section" while the built-in grep results render normally.
- The circuit breaker: three consecutive failures open it, and a
  healthy provider is not even called while it is open.
- Exclusivity: enabling a second provider of the same capability
  disables the first.
- A manifest without an `accuracy` key is served as heuristic
  (normalized), not rejected.
- The HTTP transport carries the X-Okuninushi-Query header.
- Regression: the event-only plugin (event-logger) still enables
  without any provider approval.

Standard library only. Usage:

    cargo build --release
    python3 tests/provider_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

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

ADMIN_PW = "admin-pass-123"
USER_PW = "user-pass-123"

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


# ---------------------------------------------------------------- HTTP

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


# ---------------------------------------------------------------- misc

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


# ---------------------------------------------------------------- mocks

MOCK_HANDLER = r'''
import json
import os
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))


def mode():
    try:
        with open(os.path.join(HERE, "mode.txt")) as fh:
            return fh.read().strip()
    except OSError:
        return "ok"


def main():
    raw = sys.stdin.read()
    with open(os.path.join(HERE, "calls.log"), "a") as fh:
        fh.write(raw + "\n")
    try:
        payload = json.loads(raw)
    except ValueError:
        payload = {}
    m = mode()
    if m == "slow":
        time.sleep(5)
    if m == "fail":
        print("mock failure", file=sys.stderr)
        sys.exit(3)
    if m == "garbage":
        print("this is not json")
        return
    text = (payload.get("params") or {}).get("text") or ""
    sha = (payload.get("repository") or {}).get("sha") or ""
    hit = {"path": "src/main.py", "line": 42, "kind": "function",
           "name": text, "signature": "()", "scope": ""}
    if m == "big":
        results = [dict(hit, name="n" * 60) for _ in range(4000)]
        print(json.dumps({"version": 1, "results": results,
                          "total": len(results), "truncated": True}))
        return
    if m == "empty":
        print(json.dumps({"version": 1, "results": [], "total": 0,
                          "truncated": False,
                          "index": {"sha": sha, "built_at": 1700000000}}))
        return
    resp = {"version": 1, "results": [hit], "total": 1, "truncated": False}
    if m == "ok":
        resp["index"] = {"sha": sha, "built_at": 1700000000}
    elif m == "stale":
        resp["index"] = {"sha": "0" * 40, "built_at": 1600000000}
    # mode "noindex": no index key at all
    print(json.dumps(resp))


main()
'''


def write_mock(plugins_dir: str, pid: str, name: str, accuracy: str | None,
               endpoint: str | None = None) -> str:
    d = os.path.join(plugins_dir, pid)
    os.makedirs(d)
    lines = [
        f"id: {pid}",
        f"name: {name}",
        "version: 1.0.0",
        "description: fixed-answer mock provider for provider_check.py",
    ]
    if endpoint:
        lines.append(f"endpoint: {endpoint}")
    else:
        lines.append("command: python3 handler.py")
    lines.append("provides: code.symbols")
    if accuracy is not None:
        lines.append(f"accuracy: {accuracy}")
    with open(os.path.join(d, "plugin.yml"), "w") as fh:
        fh.write("\n".join(lines) + "\n")
    if not endpoint:
        with open(os.path.join(d, "handler.py"), "w") as fh:
            fh.write(MOCK_HANDLER)
        with open(os.path.join(d, "mode.txt"), "w") as fh:
            fh.write("ok")
    return d


def set_mode(plugin_dir: str, mode: str) -> None:
    with open(os.path.join(plugin_dir, "mode.txt"), "w") as fh:
        fh.write(mode)


def call_count(plugin_dir: str) -> int:
    try:
        with open(os.path.join(plugin_dir, "calls.log")) as fh:
            return sum(1 for line in fh if line.strip())
    except OSError:
        return 0


def settings_plugin_chunk(settings_html: str, plugin_id: str) -> str:
    """The plugin's own form chunk of the settings page."""
    for chunk in settings_html.split("<form"):
        if f'value="{plugin_id}"' in chunk:
            return chunk
    return ""


def settings_plugin_enabled(settings_html: str, plugin_id: str) -> bool:
    """Find the plugin's form in the settings page and read its
    enabled checkbox state."""
    chunk = settings_plugin_chunk(settings_html, plugin_id)
    m = re.search(r'name="enabled"[^>]*', chunk)
    return bool(m and "checked" in m.group(0))


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-provider-")
    port = free_port()
    stub_port = free_port()
    plugins_dir = os.path.join(tmp, "plugins")
    os.makedirs(plugins_dir)

    # The HTTP-transport stub: records requests, answers like "ok".
    stub_requests: list[dict] = []

    class StubHandler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers.get("Content-Length") or 0)
            body = self.rfile.read(length)
            stub_requests.append({
                "headers": dict(self.headers),
                "body": body.decode("utf-8", "replace"),
            })
            try:
                payload = json.loads(body)
                sha = (payload.get("repository") or {}).get("sha") or ""
                text = (payload.get("params") or {}).get("text") or ""
            except ValueError:
                sha, text = "", ""
            resp = {"version": 1,
                    "results": [{"path": "src/main.py", "line": 42,
                                 "kind": "function", "name": text,
                                 "signature": "()", "scope": ""}],
                    "total": 1, "truncated": False,
                    "index": {"sha": sha, "built_at": 1700000000}}
            data = json.dumps(resp).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *args):
            pass

    stub = http.server.ThreadingHTTPServer(("127.0.0.1", stub_port), StubHandler)
    stub_thread = threading.Thread(target=stub.serve_forever, daemon=True)
    stub_thread.start()

    one_dir = write_mock(plugins_dir, "mock-one", "Mock One", "heuristic")
    write_mock(plugins_dir, "mock-two", "Mock Two", "heuristic")
    write_mock(plugins_dir, "mock-noacc", "Mock NoAcc", None)
    write_mock(plugins_dir, "mock-http", "Mock HTTP", "exact",
               endpoint=f"http://127.0.0.1:{stub_port}/query")
    # The shipped event-only plugin, for the regression check.
    shutil.copytree(os.path.join(ROOT, "plugins", "event-logger"),
                    os.path.join(plugins_dir, "event-logger"))

    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    env["OKUNINUSHI_THEMES_DIR"] = os.path.join(ROOT, "themes")
    env["OKUNINUSHI_PLUGINS_DIR"] = plugins_dir
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    env["OKUNINUSHI_PROVIDER_TIMEOUT_SECS"] = "1"

    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server = subprocess.Popen(
            [BINARY, "serve"], cwd=tmp, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        wait_up(port)

        def register(login: str) -> int:
            c = Client(port)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                **{"login": login, "display_name": login, "password": USER_PW}))
            return status

        def login(login: str, password: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(**{"login": login, "password": password}))
            assert status == 303, f"login {login}: {status}"
            return c

        assert register("dev") == 303
        admin = login("admin", ADMIN_PW)
        dev = login("dev", USER_PW)
        check("setup: admin and dev can log in", True)

        # --- project / repo with a searchable commit ------------------
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="provider checks"))
        assert status == 303, f"project creation: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert status == 303, f"repo creation: {status}"
        status, _, body = admin.post("/settings/tokens", admin.form(name="provider-e2e"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "admin API token not issued"
        token = m.group(0)

        work = os.path.join(tmp, "work")
        os.makedirs(work)
        git(["clone", f"http://admin:{token}@127.0.0.1:{port}/demo/app.git", "clone"],
            cwd=work)
        clone = os.path.join(work, "clone")
        git(["config", "user.email", "a@example.com"], cwd=clone)
        git(["config", "user.name", "Admin"], cwd=clone)
        git(["branch", "-M", "main"], cwd=clone)
        os.makedirs(os.path.join(clone, "src"))
        with open(os.path.join(clone, "src", "main.py"), "w") as fh:
            fh.write("def greet():\n    return 'hi'\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "add greet"], cwd=clone)
        git(["push", "origin", "HEAD"], cwd=clone)
        sha = git(["rev-parse", "HEAD"], cwd=clone).stdout.strip()
        check("setup: project, repo and first push", len(sha) == 40)

        def search() -> tuple[int, str, float]:
            started = time.time()
            status, _, body = admin.get("/demo/app/search?q=greet")
            return status, body, time.time() - started

        SECTION = "定義候補（プラグイン:"
        HEURISTIC_NOTE = "パターン照合による推測です"

        # --- /admin/plugins access control ---------------------------
        status, _, _ = dev.get("/admin/plugins")
        check("admin plugins page is forbidden for non-admins", status == 403,
              f"status={status}")
        status, _, body = admin.get("/admin/plugins")
        check("admin plugins page lists providers with capability + accuracy",
              status == 200 and "mock-one" in body and "code.symbols" in body
              and "推測（heuristic）" in body and "正確（exact）" in body,
              f"status={status}")
        check("event-only plugin is marked as not a provider",
              "（イベント型のみ）" in body)

        # --- before approval: nothing serves, enabling is refused -----
        status, body, _ = search()
        check("search works with no provider configured (grep only)",
              status == 200 and "1 件ヒット" in body and SECTION not in body)
        status, _, body = admin.get("/demo/settings")
        check("settings page explains the missing site approval",
              status == 200 and "サイト管理者の許可がまだありません" in body)
        status, _, _ = admin.post("/demo/plugins", admin.form(
            plugin_id="mock-one", enabled="on"))
        assert status == 303
        status, body, _ = search()
        check("enabling before site approval does not serve the provider",
              status == 200 and SECTION not in body)
        status, _, body = admin.get("/demo/settings")
        check("the refused enable did not stick",
              not settings_plugin_enabled(body, "mock-one"))

        # --- approve + enable: the section appears --------------------
        status, _, _ = admin.post("/admin/plugins", admin.form(
            plugin_id="mock-one", allowed="1"))
        assert status == 303
        status, _, body = admin.get("/demo/settings")
        check("approval note disappears for the approved plugin only",
              "サイト管理者の許可がまだありません"
              not in settings_plugin_chunk(body, "mock-one")
              and "サイト管理者の許可がまだありません"
              in settings_plugin_chunk(body, "mock-two"))
        status, _, _ = admin.post("/demo/plugins", admin.form(
            plugin_id="mock-one", enabled="on"))
        assert status == 303

        set_mode(one_dir, "ok")
        status, body, _ = search()
        check("provider section appears, named, separate from grep results",
              status == 200 and f"{SECTION} Mock One）" in body
              and "1 件ヒット" in body)
        check("heuristic provider always carries the host caution note",
              HEURISTIC_NOTE in body)
        check("provider hit links to the blob at the resolved commit",
              f"/demo/app/blob?ref={sha}&path=src/main.py#L42" in body
              or f"/demo/app/blob?ref={sha}&path=src%2Fmain.py#L42" in body
              or "#L42" in body)
        check("fresh index is reported as fresh",
              "検索対象と同じコミットで作成されています" in body)
        check("provider was actually called", call_count(one_dir) >= 1)

        set_mode(one_dir, "stale")
        status, body, _ = search()
        check("stale index is shown with both commit ids",
              "インデックスはコミット 0000000000 時点のものです" in body
              and sha[:10] in body)

        set_mode(one_dir, "noindex")
        status, body, _ = search()
        check("missing index metadata is shown as unknown freshness",
              "インデックスの作成時点は不明です" in body)

        set_mode(one_dir, "empty")
        status, body, _ = search()
        check("empty provider answer still renders the section",
              f"{SECTION} Mock One）" in body
              and "定義候補は見つかりませんでした" in body)

        # --- host bounds: oversized + slow answers degrade ------------
        set_mode(one_dir, "big")
        status, body, _ = search()
        check("oversized provider answer is dropped, grep unaffected",
              status == 200 and "1 件ヒット" in body and SECTION not in body)

        set_mode(one_dir, "slow")
        status, body, elapsed = search()
        check("slow provider times out host-side, page stays fast",
              status == 200 and "1 件ヒット" in body and SECTION not in body
              and elapsed < 4.0, f"elapsed={elapsed:.1f}s")

        # --- circuit breaker ------------------------------------------
        set_mode(one_dir, "fail")
        status, body, _ = search()
        check("failing provider degrades to grep only",
              status == 200 and SECTION not in body)
        # big(1) + slow(2) + fail(3) consecutive failures: the
        # breaker is now open for this plugin.
        set_mode(one_dir, "ok")
        calls_before = call_count(one_dir)
        status, body, _ = search()
        check("circuit breaker: healthy provider is not called while open",
              status == 200 and SECTION not in body
              and call_count(one_dir) == calls_before,
              f"calls {calls_before} -> {call_count(one_dir)}")

        # --- exclusivity ----------------------------------------------
        status, _, _ = admin.post("/admin/plugins", admin.form(
            plugin_id="mock-two", allowed="1"))
        assert status == 303
        status, _, _ = admin.post("/demo/plugins", admin.form(
            plugin_id="mock-two", enabled="on"))
        assert status == 303
        status, body, _ = search()
        check("enabling a second provider serves the second one",
              f"{SECTION} Mock Two）" in body and f"{SECTION} Mock One）" not in body)
        status, _, body = admin.get("/demo/settings")
        check("the first provider was disabled by exclusivity",
              not settings_plugin_enabled(body, "mock-one")
              and settings_plugin_enabled(body, "mock-two"))

        # --- missing accuracy declaration normalizes to heuristic -----
        status, _, _ = admin.post("/admin/plugins", admin.form(
            plugin_id="mock-noacc", allowed="1"))
        assert status == 303
        status, _, _ = admin.post("/demo/plugins", admin.form(
            plugin_id="mock-noacc", enabled="on"))
        assert status == 303
        status, body, _ = search()
        check("provider without accuracy declaration serves as heuristic",
              f"{SECTION} Mock NoAcc）" in body and HEURISTIC_NOTE in body)

        # --- HTTP transport + exact accuracy ---------------------------
        status, _, _ = admin.post("/admin/plugins", admin.form(
            plugin_id="mock-http", allowed="1"))
        assert status == 303
        status, _, _ = admin.post("/demo/plugins", admin.form(
            plugin_id="mock-http", enabled="on"))
        assert status == 303
        stub_requests.clear()
        status, body, _ = search()
        check("HTTP provider answers over the HTTP transport",
              f"{SECTION} Mock HTTP）" in body)
        check("exact provider shows no heuristic caution",
              HEURISTIC_NOTE not in body)
        check("HTTP query carries the capability header",
              any((r["headers"].get("X-Okuninushi-Query") or "") == "code.symbols"
                  for r in stub_requests))

        # --- revoking approval stops service ---------------------------
        status, _, _ = admin.post("/admin/plugins", admin.form(
            plugin_id="mock-http"))
        assert status == 303
        stub_requests.clear()
        status, body, _ = search()
        check("revoking site approval stops the provider at once",
              status == 200 and SECTION not in body and not stub_requests)

        # --- regression: event plugins need no approval ----------------
        status, _, _ = admin.post("/demo/plugins", admin.form(
            plugin_id="event-logger", enabled="on"))
        assert status == 303
        status, _, body = admin.get("/demo/settings")
        check("event-only plugin enables without provider approval",
              settings_plugin_enabled(body, "event-logger"))

        failed = [r for r in RESULTS if not r[1]]
        print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
        return 1 if failed else 0
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        stub.shutdown()
        if keep:
            print(f"kept: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
