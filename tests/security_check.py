#!/usr/bin/env python3
"""Okuninushi security regression checks (see docs/security.md).

Starts the release binary against a throwaway data directory on a
random localhost port, seeds users/projects through the real HTTP and
git surfaces, and verifies the security properties documented in
docs/security.md:

  - unauthenticated / non-member access is refused
  - viewer (read-only) members cannot write, even with a valid CSRF token
  - state-changing POSTs without a valid CSRF token are refused
  - Markdown / template XSS payloads are neutralized
  - path traversal attempts in the code browser are refused
  - a branch named like a git option (`--output=<path>`) cannot make
    the server write files when the branch list is viewed
    (git argument injection regression)
  - AI gates: with the per-project settings off, an AI account can
    neither merge via the API nor push to the default branch;
    with them on, merging works (also the merge regression check)
  - plugin event JSON contains no credentials
  - uploaded .html attachments are not served as HTML
  - session cookie flags and security headers are present
  - authenticated HTML carries Cache-Control: no-store, and after
    logout the old session cookie no longer opens any page (the
    back-button / bfcache regression)
  - the kanban drag-and-drop script is served as an external file
    (the CSP has no inline-script allowance, so an inlined script
    would be blocked by real browsers)
  - git/API Basic-auth failures are rate limited per (IP, login),
    while Bearer tokens and other accounts stay unaffected
  - X-Forwarded-For is honored only from trusted proxies (rightmost
    entry), and the session cookie gains `Secure` behind a trusted
    HTTPS proxy
  - a first-visit login succeeds on the first submit when the
    browser-style flow is used (CSRF token taken from the rendered
    form, not from the cookie jar): the cookie layer must issue a
    token that the same response's form already carries
  - repository creation is admin-only in the handler too (R-5), and
    API issue creation cannot pick a non-default initial status (R-6)
  - login rate limiting kicks in (runs last: the limiter is per-IP
    and every test client shares 127.0.0.1)

Standard library only. Usage:

    cargo build --release
    python3 tests/security_check.py [--keep]

Exit code 0 = all checks passed. The temporary directory (server
data, clones, plugin copy) is removed unless --keep is given.
The project's real data/ directory is never touched.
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


def basic(login: str, secret: str) -> dict:
    return {
        "Authorization": "Basic "
        + base64.b64encode(f"{login}:{secret}".encode()).decode()
    }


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


# ---------------------------------------------------------------- misc

def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, cwd=None, env=None, check_rc=True):
    proc = subprocess.run(
        cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=120,
    )
    if check_rc and proc.returncode != 0:
        raise RuntimeError(f"command failed {cmd}: {proc.stderr.strip()[:400]}")
    return proc


def git(args, cwd, check_rc=True):
    return run(["git"] + args, cwd=cwd, check_rc=check_rc)


def start_server(base_env, cwd, extra_env=None):
    """Boot an extra server instance on a random port; returns
    (process, port). Used for the trusted-proxy scenarios, which need
    different environment configuration than the main instance."""
    port = free_port()
    env = dict(base_env)
    if extra_env:
        env.update(extra_env)
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    proc = subprocess.Popen(
        [BINARY, "serve"], cwd=cwd, env=env,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    )
    deadline = time.time() + 30
    while True:
        try:
            status, _, _ = Client(port).get("/login")
            if status == 200:
                return proc, port
        except OSError:
            pass
        if time.time() > deadline:
            proc.kill()
            raise RuntimeError("extra server did not come up")
        time.sleep(0.2)


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-sec-")
    port = free_port()
    base_env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    base_env["OKUNINUSHI_DATA_DIR"] = data_dir
    # A private copy of the sample plugin so its events.log lands in tmp.
    plugins_dir = os.path.join(tmp, "plugins")
    shutil.copytree(os.path.join(ROOT, "plugins", "event-logger"),
                    os.path.join(plugins_dir, "event-logger"))
    base_env["OKUNINUSHI_PLUGINS_DIR"] = plugins_dir

    server = None
    extra_servers: list = []
    try:
        # --- seed users via CLI (admin + AI account) -------------------
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=base_env)
        out = run([BINARY, "create-ai-user", "aibot", "AI Bot"], env=base_env).stdout
        m = re.search(r"okuninushi_[0-9a-f]{64}", out)
        if not m:
            print("could not parse AI token from create-ai-user output")
            return 2
        ai_token = m.group(0)

        # --- start the server ------------------------------------------
        env = dict(base_env)
        env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
        server = subprocess.Popen(
            [BINARY, "serve"], cwd=tmp, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        deadline = time.time() + 30
        while True:
            try:
                status, _, _ = Client(port).get("/login")
                if status == 200:
                    break
            except OSError:
                pass
            if time.time() > deadline:
                raise RuntimeError("server did not come up")
            time.sleep(0.2)

        # --- first-visit login, browser-style ---------------------------
        # A real browser submits the csrf_token rendered into the
        # form, not the cookie value (the helpers below read the
        # token from the cookie jar, which masks this). On a first
        # visit there is no CSRF cookie yet when the page is
        # rendered, so the form must already carry the token that
        # the same response sets as a cookie — otherwise the very
        # first submit is refused with a 403 (regression check).
        fresh = Client(port)
        status, _, body = fresh.get("/login")
        m = re.search(r'name="csrf_token" value="([^"]*)"', body)
        check("first-visit login form carries a CSRF token",
              status == 200 and m is not None and m.group(1) != "",
              f"status={status}")
        form_token = m.group(1) if m else ""
        status, _, _ = fresh.post("/login", {
            "login": "admin", "password": ADMIN_PW,
            "csrf_token": form_token})
        check("first-visit login succeeds on the first submit",
              status == 303, f"status={status}")

        # --- register + log in the human users --------------------------
        def register(login: str) -> Client:
            c = Client(port)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                login=login, display_name=login, password=USER_PW))
            assert status == 303, f"register {login}: {status}"
            return c

        def login(login: str, password: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(login=login, password=password))
            assert status == 303, f"login {login}: {status}"
            return c

        admin = login("admin", ADMIN_PW)
        register("dev")
        register("view")
        register("outsider")
        dev = login("dev", USER_PW)
        view = login("view", USER_PW)
        outsider = login("outsider", USER_PW)
        anon = Client(port)

        # --- project, members, repo -------------------------------------
        status, _, _ = admin.post("/projects", admin.form(
            key="test", name="Test", description="security checks"))
        check("setup: admin creates project", status == 303, f"status={status}")
        for login_name, role in (("dev", "developer"), ("view", "viewer"),
                                 ("aibot", "developer")):
            status, _, _ = admin.post("/test/members", admin.form(
                login=login_name, role=role))
            assert status == 303, f"add member {login_name}: {status}"
        status, _, _ = admin.post("/test/repos", admin.form(name="demo"))
        check("setup: admin creates repository", status == 303, f"status={status}")

        # Admin API token (for git pushes as a human).
        status, _, body = admin.post("/settings/tokens", admin.form(name="sec-test"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        check("setup: admin API token issued", status == 200 and m is not None)
        admin_token = m.group(0) if m else ""

        # --- git seed: human pushes main + a feature branch -------------
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        clone_url = f"http://admin:{admin_token}@127.0.0.1:{port}/test/demo.git"
        git(["clone", clone_url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        git(["config", "user.email", "a@example.com"], cwd=clone)
        git(["config", "user.name", "Admin"], cwd=clone)
        with open(os.path.join(clone, "README.md"), "w") as fh:
            fh.write("# demo\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "initial commit"], cwd=clone)
        git(["branch", "-M", "main"], cwd=clone)
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("regression: human push to main works", proc.returncode == 0,
              proc.stderr.strip()[:200])
        git(["checkout", "-b", "feat"], cwd=clone)
        with open(os.path.join(clone, "feature.txt"), "w") as fh:
            fh.write("feature\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "feature work"], cwd=clone)
        git(["push", "origin", "feat"], cwd=clone)

        # === 1. unauthenticated access ==================================
        status, hdrs, _ = anon.get("/test/issues")
        check("unauthenticated web access redirects to login",
              status == 303 and "/login" in hdrs.get("location", ""),
              f"status={status}")
        status, _, _ = api(port, "GET", "/api/v1/projects/test/issues", {})
        check("unauthenticated API access is 401", status == 401, f"status={status}")
        status, _, _ = anon.get("/test/demo.git/info/refs?service=git-upload-pack")
        check("unauthenticated git access is 401", status == 401, f"status={status}")

        # === 2. non-member access =======================================
        status, _, _ = outsider.get("/test")
        check("non-member cannot open the project page", status == 404,
              f"status={status}")
        status, _, _ = outsider.get("/test/issues")
        check("non-member cannot list issues", status == 404, f"status={status}")
        status, _, _ = api(port, "GET", "/api/v1/projects/test/issues",
                           basic("outsider", USER_PW))
        check("non-member API access is hidden (404)", status == 404,
              f"status={status}")

        # === 3. viewer (read-only) write attempts =======================
        status, _, body = view.get("/test/issues")
        check("viewer can read the issue list", status == 200, f"status={status}")
        status, _, _ = view.post("/test/issues", view.form(
            tracker_id="1", subject="viewer should not create this"))
        check("viewer POST create issue is 403", status == 403, f"status={status}")
        status, _, body = api(port, "POST", "/api/v1/projects/test/issues",
                              basic("view", USER_PW),
                              {"subject": "viewer via api"})
        check("viewer API create issue is 403", status == 403, f"status={status}")

        # === 4. CSRF =====================================================
        status, _, _ = dev.post("/test/issues",
                                {"tracker_id": "1", "subject": "no csrf token"})
        check("POST without CSRF token is 403", status == 403, f"status={status}")
        bad = dev.form(tracker_id="1", subject="wrong csrf token")
        bad["csrf_token"] = "deadbeef"
        status, _, _ = dev.post("/test/issues", bad)
        check("POST with wrong CSRF token is 403", status == 403, f"status={status}")

        # === 5. XSS payloads =============================================
        payload_subject = "<script>alert(1)</script>"
        payload_body = ("<img src=x onerror=alert(2)>\n\n"
                        "[click](javascript:alert(3))\n\n"
                        "<svg onload=alert(4)>")
        status, hdrs, _ = dev.post("/test/issues", dev.form(
            tracker_id="1", subject=payload_subject, description=payload_body))
        check("setup: dev creates the XSS probe issue", status == 303,
              f"status={status}")
        status, _, body = dev.get("/test/issues/1")
        check("issue subject is HTML-escaped",
              "&lt;script&gt;alert(1)&lt;/script&gt;" in body
              and "<script>alert(1)</script>" not in body)
        check("markdown payload is neutralized (no onerror / javascript: href)",
              "onerror=alert(2)" not in body.replace("&lt;img src=x onerror=alert(2)&gt;", "")
              and 'href="javascript:' not in body)
        # The validation error re-render restores submitted values into
        # the form; they must pass through the same escaping, or the
        # retention itself becomes an XSS hole.
        status, _, body = dev.post("/test/issues", dev.form(
            tracker_id="1", subject="", description=payload_subject,
            due_date="abc"))
        check("error re-render escapes the restored input",
              status == 400 and "error-summary" in body
              and "&lt;script&gt;alert(1)&lt;/script&gt;" in body
              and "<script>alert(1)</script>" not in body,
              f"status={status}")
        status, _, _ = dev.post("/test/wiki", dev.form(
            title="XSSProbe", body=payload_body, comment=""))
        check("setup: dev creates the XSS probe wiki page", status == 303,
              f"status={status}")
        status, _, body = dev.get("/test/wiki/XSSProbe")
        check("wiki body payload is neutralized",
              "<svg onload=alert(4)>" not in body and 'href="javascript:' not in body)

        # === 6. SQL injection probes =====================================
        status, _, _ = dev.post("/test/issues", dev.form(
            tracker_id="1", subject="x'); DROP TABLE users;--", description="probe"))
        check("SQLi-shaped subject is stored as plain data", status == 303,
              f"status={status}")
        q = urllib.parse.quote("' OR '1'='1")
        status, _, _ = dev.get(f"/test/search?q={q}")
        check("search with SQLi-shaped query answers normally", status == 200,
              f"status={status}")
        status, _, _ = admin.get("/")
        check("database intact after SQLi probes", status == 200, f"status={status}")

        # === 7. path traversal ===========================================
        status, _, _ = dev.get("/test/demo/tree?ref=main&path=..")
        check("tree path '..' is refused", status == 404, f"status={status}")
        status, _, _ = dev.get(
            "/test/demo/blob?ref=main&path=" + urllib.parse.quote("../../okuninushi.db"))
        check("blob path traversal is refused", status == 404, f"status={status}")
        status, _, _ = dev.get("/test/wiki/XSSProbe/attachments/99999")
        check("nonexistent attachment id is 404", status == 404, f"status={status}")

        # === 8. git argument injection via branch name ===================
        pwned = os.path.join(tmp, "pwned.txt")
        evil_ref = f"HEAD:refs/heads/--output={pwned}"
        proc = git(["push", "origin", evil_ref], cwd=clone, check_rc=False)
        check("setup: push of option-like branch name succeeds",
              proc.returncode == 0, proc.stderr.strip()[:200])
        status, _, _ = admin.get("/test/demo/branches")
        check("branch list renders despite the malicious branch name",
              status == 200, f"status={status}")
        check("viewing the branch list did NOT write the --output file",
              not os.path.exists(pwned))

        # === 9. attachment content type ==================================
        boundary = "----okuninushisectest"
        mp_body = (
            f"--{boundary}\r\n"
            'Content-Disposition: form-data; name="csrf_token"\r\n\r\n'
            f"{dev.csrf()}\r\n"
            f"--{boundary}\r\n"
            'Content-Disposition: form-data; name="file"; filename="evil.html"\r\n'
            "Content-Type: text/html\r\n\r\n"
            "<script>alert(9)</script>\r\n"
            f"--{boundary}--\r\n"
        )
        status, _, _ = dev.post("/test/wiki/XSSProbe/attachments", body=mp_body,
                                content_type=f"multipart/form-data; boundary={boundary}")
        check("setup: .html attachment uploads", status == 303, f"status={status}")
        status, _, body = dev.get("/test/wiki/XSSProbe")
        m = re.search(r"/test/wiki/XSSProbe/attachments/(\d+)", body)
        if m:
            status, hdrs, _ = dev.get(f"/test/wiki/XSSProbe/attachments/{m.group(1)}")
            check(".html attachment is served as a download, not HTML",
                  hdrs.get("content-type", "").startswith("application/octet-stream"),
                  f"content-type={hdrs.get('content-type')}")
        else:
            check(".html attachment is served as a download, not HTML", False,
                  "attachment link not found on the wiki page")

        # === 10. plugin events carry no secrets ==========================
        status, _, _ = admin.post("/test/plugins", admin.form(
            plugin_id="event-logger", enabled="on", setting_prefix="sec"))
        check("setup: admin enables the event-logger plugin", status == 303,
              f"status={status}")
        status, _, _ = dev.post("/test/issues", dev.form(
            tracker_id="1", subject="plugin probe", description="probe"))
        assert status == 303
        events_log = os.path.join(plugins_dir, "event-logger", "events.log")
        content = ""
        for _ in range(30):
            if os.path.exists(events_log):
                content = open(events_log, encoding="utf-8").read()
                if "issue.created" in content:
                    break
            time.sleep(0.2)
        check("plugin received the issue.created event", "issue.created" in content)
        leaks = [s for s in (ADMIN_PW, USER_PW, admin_token, ai_token,
                             "password_hash", "$argon2", "okuninushi_session")
                 if s and s in content]
        check("plugin event JSON contains no credentials", not leaks,
              f"leaked: {leaks}")

        # === 11. AI gates =================================================
        status, _, body = api(port, "GET", "/api/v1/projects/test/repos",
                              bearer(ai_token))
        repos = json.loads(body)["repositories"]
        repo_id = next(r["id"] for r in repos if r["name"] == "demo")
        status, _, body = api(port, "POST", f"/api/v1/repos/{repo_id}/pulls",
                              bearer(ai_token),
                              {"source_branch": "feat", "target_branch": "main",
                               "title": "feature PR", "body": "Refs #1"})
        check("setup: AI creates a pull request", status == 201, f"status={status}")
        pr_id = json.loads(body)["id"] if status == 201 else -1

        # Turn both AI permissions OFF (unchecked checkboxes are absent).
        status, _, _ = admin.post("/test/ai_settings", admin.form())
        assert status == 303
        status, _, _ = api(port, "POST", f"/api/v1/pulls/{pr_id}/merge",
                           bearer(ai_token), {"method": "merge"})
        check("AI merge via API is 403 while ai_merge_allowed is off",
              status == 403, f"status={status}")

        ai_clone_url = f"http://aibot:{ai_token}@127.0.0.1:{port}/test/demo.git"
        git(["clone", ai_clone_url, "ai-clone"], cwd=work)
        ai_clone = os.path.join(work, "ai-clone")
        git(["config", "user.email", "ai@example.com"], cwd=ai_clone)
        git(["config", "user.name", "AI Bot"], cwd=ai_clone)
        with open(os.path.join(ai_clone, "ai.txt"), "w") as fh:
            fh.write("ai direct push\n")
        git(["add", "."], cwd=ai_clone)
        git(["commit", "-m", "ai direct push attempt"], cwd=ai_clone)
        proc = git(["push", "origin", "main"], cwd=ai_clone, check_rc=False)
        check("AI direct push to main is refused while ai_direct_push_allowed is off",
              proc.returncode != 0, "push unexpectedly succeeded")

        # Turn both back ON: the merge must now succeed (regression).
        status, _, _ = admin.post("/test/ai_settings", admin.form(
            ai_merge_allowed="on", ai_direct_push_allowed="on"))
        assert status == 303
        status, _, body = api(port, "POST", f"/api/v1/pulls/{pr_id}/merge",
                              bearer(ai_token), {"method": "merge"})
        check("AI merge via API succeeds once ai_merge_allowed is on",
              status == 200 and json.loads(body).get("status") == "merged",
              f"status={status}")

        # === 12. headers / cookie flags ==================================
        status, hdrs, _ = anon.get("/login")
        check("security headers are present",
              hdrs.get("x-frame-options") == "DENY"
              and hdrs.get("x-content-type-options") == "nosniff"
              and "content-security-policy" in hdrs)
        # Log in over a raw connection to capture the Set-Cookie headers.
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        c2 = Client(port)
        c2.get("/login")
        conn.request("POST", "/login",
                     body=urllib.parse.urlencode(c2.form(login="dev", password=USER_PW)),
                     headers={"Content-Type": "application/x-www-form-urlencoded",
                              "Cookie": f"okuninushi_csrf={c2.csrf()}"})
        resp = conn.getresponse()
        resp.read()
        set_cookies = [v for k, v in resp.getheaders() if k.lower() == "set-cookie"]
        conn.close()
        session_cookie = next((v for v in set_cookies if "okuninushi_session=" in v), "")
        check("session cookie is HttpOnly + SameSite=Lax",
              "HttpOnly" in session_cookie and "SameSite=Lax" in session_cookie,
              session_cookie[:80])

        # === 13. kanban script is external (CSP) ========================
        status, board_hdrs, body = dev.get("/test/board")
        check("board page loads", status == 200, f"status={status}")
        check("board references the external kanban script",
              '<script src="/assets/kanban.js"' in body)
        check("board page contains no inline drag-and-drop code",
              "dragstart" not in body)
        status, hdrs, js = anon.get("/assets/kanban.js")
        check("kanban script is served as JavaScript",
              status == 200 and "javascript" in hdrs.get("content-type", ""),
              f"status={status} ct={hdrs.get('content-type')}")
        check("served script carries the drag-and-drop logic",
              "dragstart" in js and "kb-csrf" in js)
        csp = board_hdrs.get("content-security-policy", "")
        directives = {}
        for part in csp.split(";"):
            part = part.strip()
            if part:
                name, _, rest = part.partition(" ")
                directives[name.strip()] = rest
        script_policy = directives.get(
            "script-src", directives.get("default-src", ""))
        check("CSP permits same-origin scripts but not inline scripts",
              "'self'" in script_policy and "'unsafe-inline'" not in script_policy,
              f"effective script policy: {script_policy}")

        # === 14. git/API Basic-auth rate limiting (R-2) =================
        for i in range(20):
            status, _, _ = api(port, "GET", "/api/v1/projects/test/issues",
                               basic("dev", "wrong-password"))
            assert status == 401, f"failure attempt {i + 1}: {status}"
        status, _, _ = api(port, "GET", "/api/v1/projects/test/issues",
                           basic("dev", USER_PW))
        check("R-2: API Basic auth is blocked after 20 failures (429 even with the correct password)",
              status == 429, f"status={status}")
        status, _, _ = anon.get(
            "/test/demo.git/info/refs?service=git-upload-pack",
            headers=basic("dev", USER_PW))
        check("R-2: the git transport shares the same auth limiter (429)",
              status == 429, f"status={status}")
        status, _, _ = api(port, "GET", "/api/v1/projects/test/issues",
                           basic("view", USER_PW))
        check("R-2: other accounts from the same IP are not locked out",
              status == 200, f"status={status}")
        status, _, _ = api(port, "GET", "/api/v1/projects/test/repos",
                           bearer(ai_token))
        check("R-2: Bearer auth is unaffected by the Basic limiter",
              status == 200, f"status={status}")
        c_dev2 = Client(port)
        c_dev2.get("/login")
        status, _, _ = c_dev2.post("/login", c_dev2.form(
            login="dev", password=USER_PW))
        check("R-2: the web login limiter is separate (form login still works)",
              status == 303, f"status={status}")

        # === 15. trusted proxies: XFF handling + Secure cookie ==========
        def boot_xff_server(name, trusted):
            sub = os.path.join(tmp, name)
            os.makedirs(sub)
            env = dict(base_env)
            env["OKUNINUSHI_DATA_DIR"] = os.path.join(sub, "data")
            run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
            proc, prt = start_server(env, sub,
                                     {"OKUNINUSHI_TRUSTED_PROXIES": trusted})
            extra_servers.append(proc)
            return prt

        def login_attempt(prt, password, headers=None):
            c = Client(prt)
            c.get("/login", headers=headers)
            status, _, _ = c.post(
                "/login", c.form(login="admin", password=password),
                headers=headers)
            return status

        # Server B: the test client (127.0.0.1) IS a trusted proxy.
        port_b = boot_xff_server("xff-trusted", "127.0.0.1")
        last = None
        for _ in range(11):
            last = login_attempt(port_b, "wrong-password",
                                 {"X-Forwarded-For": "198.51.100.23"})
        check("R-1: failures through a trusted proxy count against the forwarded IP (429)",
              last == 429, f"status={last}")
        status = login_attempt(port_b, "wrong-password",
                               {"X-Forwarded-For": "198.51.100.24"})
        check("R-1: a different forwarded IP is not blocked",
              status == 200, f"status={status}")
        status = login_attempt(port_b, ADMIN_PW,
                               {"X-Forwarded-For": "6.6.6.6, 198.51.100.23"})
        check("R-1: only the rightmost XFF entry is trusted (left entries are client-controlled)",
              status == 429, f"status={status}")
        status = login_attempt(port_b, "wrong-password")
        check("R-1: requests without XFF use the peer IP (not blocked)",
              status == 200, f"status={status}")

        # R-3: with X-Forwarded-Proto: https from the trusted proxy,
        # the session cookie gains the Secure attribute.
        conn = http.client.HTTPConnection("127.0.0.1", port_b, timeout=30)
        c_b = Client(port_b)
        c_b.get("/login")
        conn.request("POST", "/login",
                     body=urllib.parse.urlencode(
                         c_b.form(login="admin", password=ADMIN_PW)),
                     headers={"Content-Type": "application/x-www-form-urlencoded",
                              "Cookie": f"okuninushi_csrf={c_b.csrf()}",
                              "X-Forwarded-For": "198.51.100.24",
                              "X-Forwarded-Proto": "https"})
        resp = conn.getresponse()
        resp.read()
        set_cookies_b = [v for k, v in resp.getheaders()
                         if k.lower() == "set-cookie"]
        conn.close()
        session_b = next((v for v in set_cookies_b if "okuninushi_session=" in v), "")
        check("R-3: session cookie is Secure behind a trusted HTTPS proxy",
              "Secure" in session_b, session_b[:100])

        # Server C: the client is NOT in the trusted list, so XFF must
        # be ignored — rotating fake addresses cannot dodge the limit.
        port_c = boot_xff_server("xff-untrusted", "192.0.2.1")
        last = None
        for i in range(11):
            last = login_attempt(port_c, "wrong-password",
                                 {"X-Forwarded-For": f"198.51.100.{i + 1}"})
        check("R-1: XFF from an untrusted peer is ignored (rotating it cannot dodge the limit)",
              last == 429, f"status={last}")

        # === 16. R-5 / R-6 regressions ==================================
        status, _, _ = dev.post("/test/repos", dev.form(name="devrepo"))
        check("R-5: a developer cannot create a repository (handler is admin-only, like the UI)",
              status == 403, f"status={status}")
        status, _, _ = api(port, "POST", "/api/v1/projects/test/issues",
                           bearer(admin_token),
                           {"subject": "r6 probe", "status_id": 2})
        check("R-6: API issue creation rejects a non-default initial status",
              status == 400, f"status={status}")
        status, _, _ = api(port, "POST", "/api/v1/projects/test/issues",
                           bearer(admin_token), {"subject": "r6 ok"})
        check("R-6: API issue creation without status_id still works",
              status == 201, f"status={status}")

        # === 17. Cache-Control after logout ==================
        # Authenticated HTML must carry `Cache-Control: no-store`:
        # without it the browser's back/forward cache restores the
        # signed-in page after logout even though the session is
        # gone server-side. The header is applied centrally (the
        # framework's security-headers middleware, keyed on the
        # HTML content type), so it also covers anonymous HTML
        # such as the login page; static assets stay cacheable.
        cache_user = login("view", USER_PW)
        status, hdrs, _ = cache_user.get("/")
        check("authenticated page carries Cache-Control: no-store",
              status == 200 and hdrs.get("cache-control") == "no-store",
              f"status={status} cache-control={hdrs.get('cache-control')}")
        status, hdrs, _ = cache_user.get("/test/issues")
        check("project page carries Cache-Control: no-store",
              status == 200 and hdrs.get("cache-control") == "no-store",
              f"status={status} cache-control={hdrs.get('cache-control')}")
        status, hdrs, _ = anon.get("/login")
        check("login page (anonymous HTML) also carries no-store",
              status == 200 and hdrs.get("cache-control") == "no-store",
              f"status={status} cache-control={hdrs.get('cache-control')}")
        status, hdrs, _ = anon.get("/assets/app.css")
        check("static assets do NOT get no-store (they stay cacheable)",
              status == 200 and hdrs.get("cache-control") != "no-store",
              f"status={status} cache-control={hdrs.get('cache-control')}")
        old_session = cache_user.cookies.get("okuninushi_session", "")
        check("setup: session cookie captured before logout", bool(old_session))
        status, _, _ = cache_user.post("/logout", cache_user.form())
        check("logout is accepted", status == 303, f"status={status}")
        stale = Client(port)
        stale.cookies["okuninushi_session"] = old_session
        status, hdrs, _ = stale.get("/")
        check("after logout the old session redirects to login (no restored page)",
              status == 303 and "/login" in hdrs.get("location", ""),
              f"status={status} location={hdrs.get('location')}")

        # === 18. login rate limit (LAST: poisons the shared IP) =========
        c3 = Client(port)
        c3.get("/login")
        last_status = None
        for i in range(11):
            last_status, _, _ = c3.post("/login", c3.form(
                login="admin", password="wrong-password"))
        check("login is rate limited after repeated failures (429)",
              last_status == 429, f"status={last_status}")

    finally:
        for proc in extra_servers:
            proc.terminate()
        for proc in extra_servers:
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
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
