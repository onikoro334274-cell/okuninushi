#!/usr/bin/env python3
"""Okuninushi security and maintenance end-to-end checks.

Covers the batch adopted from the external review:

  * site setting: user registration open/closed (web refused
    politely; the OKUNINUSHI_ALLOW_REGISTRATION env kill switch wins)
  * PR quick actions /draft and /ready (web + API comments)
  * @mention detection ignoring fenced / inline / indented code
  * TOTP two-factor auth: setup, login challenge, recovery codes
    (single use), disable with password re-confirmation
  * git maintenance: manual run from /admin/maintenance, audit log
  * AI badge on AI-worker comments and the member list
  * the bundled "Linear Dark" sample theme is listed

Standard library only. Usage:

    cargo build --release
    python3 tests/e2e_hardening.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import http.client
import json
import os
import re
import shutil
import socket
import struct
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


def bearer(token: str) -> dict:
    return {"Authorization": f"Bearer {token}"}


def api_json(port, method, path, headers, payload=None):
    c = Client(port)
    body = None
    ct = None
    if payload is not None:
        body = json.dumps(payload)
        ct = "application/json"
    status, _, raw = c.request(method, path, body=body, headers=headers, content_type=ct)
    try:
        return status, json.loads(raw)
    except json.JSONDecodeError:
        return status, {}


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


def totp_now(secret_b32: str) -> str:
    """Current 6-digit TOTP for a base32 secret (RFC 6238, SHA-1)."""
    key = base64.b32decode(secret_b32)
    counter = int(time.time()) // 30
    digest = hmac.new(key, struct.pack(">Q", counter), hashlib.sha1).digest()
    off = digest[-1] & 0x0F
    code = struct.unpack(">I", digest[off:off + 4])[0] & 0x7FFFFFFF
    return f"{code % 10 ** 6:06d}"


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-hardening-")
    port = free_port()
    base_env = dict(os.environ)
    base_env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    base_env["OKUNINUSHI_THEMES_DIR"] = os.path.join(ROOT, "themes")

    server = None
    server2 = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=base_env)
        out = run([BINARY, "create-ai-user", "aibot", "AI Bot"], env=base_env).stdout
        m = re.search(r"okuninushi_[0-9a-f]{64}", out)
        if not m:
            print("could not parse AI token from create-ai-user output")
            return 2
        ai_token = m[0]

        env = dict(base_env)
        env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
        server = subprocess.Popen(
            [BINARY, "serve"], cwd=tmp, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        wait_up(port)

        def register(login: str) -> int:
            c = Client(port)
            c.get("/register")
            status, _, _ = c.post("/register", c.form(
                login=login, display_name=login, password=USER_PW))
            return status

        def login(login: str, password: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(login=login, password=password))
            assert status == 303, f"login {login}: {status}"
            return c

        assert register("dev") == 303
        admin = login("admin", ADMIN_PW)
        dev = login("dev", USER_PW)
        check("setup: admin and dev can log in", True)

        # --- project / members / repo / git ------------------------------
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="hardening checks"))
        assert status == 303, f"project: {status}"
        for login_name in ("dev", "aibot"):
            status, _, _ = admin.post("/demo/members", admin.form(
                login=login_name, role="developer"))
            assert status == 303, f"member {login_name}: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert status == 303, f"repo: {status}"
        status, _, body = admin.post("/settings/tokens", admin.form(name="e2e"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "admin token not issued"
        admin_token = m.group(0)

        work = os.path.join(tmp, "work")
        os.makedirs(work)
        clone_url = f"http://admin:{admin_token}@127.0.0.1:{port}/demo/app.git"
        git(["clone", clone_url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        git(["config", "user.email", "a@example.com"], cwd=clone)
        git(["config", "user.name", "Admin"], cwd=clone)
        with open(os.path.join(clone, "README.md"), "w") as fh:
            fh.write("# app\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "initial commit"], cwd=clone)
        git(["branch", "-M", "main"], cwd=clone)
        proc = git(["push", "origin", "main"], cwd=clone, check_rc=False)
        check("git push to main", proc.returncode == 0, proc.stderr.strip()[:200])
        git(["checkout", "-B", "feat-1"], cwd=clone)
        with open(os.path.join(clone, "feat.txt"), "w") as fh:
            fh.write("feature work\n")
        git(["add", "."], cwd=clone)
        git(["commit", "-m", "feat work"], cwd=clone)
        proc = git(["push", "origin", "feat-1"], cwd=clone, check_rc=False)
        check("git push of the feature branch", proc.returncode == 0,
              proc.stderr.strip()[:200])

        status, repos = api_json(port, "GET", "/api/v1/projects/demo/repos",
                                 bearer(admin_token))
        repo_id = next(r["id"] for r in repos["repositories"] if r["name"] == "app")

        # --- 2. registration control --------------------------------------
        status, _, body = admin.get("/admin/site")
        check("site settings page opens for the admin",
              status == 200 and "サイト設定" in body, f"status={status}")
        status, _, body = dev.get("/admin/site")
        check("site settings page is admin-only", status == 403, f"status={status}")
        status, _, _ = admin.post("/admin/site", admin.form())
        check("registration can be closed from the site settings",
              status == 303, f"status={status}")
        anon = Client(port)
        status, _, body = anon.get("/register")
        check("closed registration page explains politely",
              status == 200 and "新規登録は受け付けていません" in body,
              f"status={status}")
        status, _, body = anon.post("/register", anon.form(
            login="newbie", display_name="Newbie", password=USER_PW))
        check("closed registration submission is refused politely",
              status == 200 and "新規登録は受け付けていません" in body,
              f"status={status}")
        probe = Client(port)
        probe.get("/login")
        status, _, _ = probe.post("/login", probe.form(
            login="newbie", password=USER_PW))
        check("the refused account was not created", status == 200,
              f"status={status}")
        status, _, _ = admin.post("/admin/site",
                                  admin.form(registration_open="1"))
        check("registration can be reopened", status == 303, f"status={status}")
        check("registration works again after reopening",
              register("newbie") == 303)
        newbie = login("newbie", USER_PW)

        # --- 4. mention detection ignores code ----------------------------
        status, _, _ = dev.post("/demo/issues", dev.form(
            tracker_id="1", subject="コード内だけのメンション", description=""))
        assert status == 303, f"issue A: {status}"
        status, _, _ = dev.post("/demo/issues", dev.form(
            tracker_id="1", subject="通常のメンション", description=""))
        assert status == 303, f"issue B: {status}"
        code_only = ("例です:\n```\n@dev 直してください\n```\n"
                     "`@dev` インライン\n\n    @dev インデント")
        status, _, _ = admin.post("/demo/issues/1/comments",
                                  admin.form(comment=code_only))
        assert status == 303, f"comment A: {status}"
        status, _, _ = admin.post("/demo/issues/2/comments",
                                  admin.form(comment="@dev 確認をお願いします"))
        assert status == 303, f"comment B: {status}"
        status, _, body = dev.get("/")
        # The activity feed appears below the to-dos: it
        # legitimately names the issue (a comment happened there),
        # so the mention checks below look only at the part of the
        # dashboard above the feed.
        todo_part = body.split("<h2>最近の活動</h2>")[0]
        check("plain @mention reaches the To-Do list",
              status == 200 and "通常のメンション" in todo_part)
        check("mentions inside code (fence / inline / indent) do not",
              "コード内だけのメンション" not in todo_part)

        # --- 6. AI badge ----------------------------------------------------
        status, listing = api_json(port, "GET", "/api/v1/projects/demo/issues",
                                   bearer(admin_token))
        issue_b_id = next(i["id"] for i in listing["issues"]
                          if i["number"] == 2)
        status, posted = api_json(
            port, "POST", f"/api/v1/issues/{issue_b_id}/comments",
            bearer(ai_token), {"body": "AI側で確認しました"})
        check("AI worker can comment via the API", status == 201,
              f"status={status} body={posted}")
        status, _, body = dev.get("/demo/issues/2")
        check("AI comment carries the AI badge",
              status == 200 and 'class="badge ai"' in body and "AI Bot (aibot)" in body)
        status, _, body = dev.get("/demo")
        check("project member list badges the AI account",
              status == 200 and 'class="badge ai"' in body)

        # --- 3. /draft and /ready quick actions -----------------------------
        status, _, _ = dev.post("/demo/app/pulls", dev.form(
            source_branch="feat-1", target_branch="main",
            title="機能PR", body=""))
        check("PR creation via web form", status == 303, f"status={status}")
        status, pulls = api_json(
            port, "GET", f"/api/v1/repos/{repo_id}/pulls?status=all",
            bearer(admin_token))
        pr = next(p for p in pulls["pull_requests"]
                  if p["source_branch"] == "feat-1")
        pr_id, pr_num = pr["id"], pr["number"]
        check("PR starts out not a draft", pr.get("draft") is False)
        status, _, _ = dev.post(f"/demo/app/pulls/{pr_num}/comments",
                                dev.form(body="/draft"))
        check("web comment /draft accepted", status == 303, f"status={status}")
        status, one = api_json(port, "GET", f"/api/v1/pulls/{pr_id}",
                               bearer(admin_token))
        check("/draft turned the PR into a draft", one.get("draft") is True,
              f"pr={one}")
        status, _, _ = dev.post(f"/demo/app/pulls/{pr_num}/comments",
                                dev.form(body="準備できました\n/ready"))
        check("web comment with text + /ready accepted", status == 303,
              f"status={status}")
        status, one = api_json(port, "GET", f"/api/v1/pulls/{pr_id}",
                               bearer(admin_token))
        check("/ready marked the PR ready again", one.get("draft") is False)
        status, _, body = dev.get(f"/demo/app/pulls/{pr_num}")
        check("the comment text survives without the action line",
              status == 200 and "準備できました" in body
              and "<p>/ready</p>" not in body)
        status, _ = api_json(port, "POST", f"/api/v1/pulls/{pr_id}/comments",
                             bearer(admin_token), {"body": "/draft"})
        check("API comment /draft accepted", status in (200, 201),
              f"status={status}")
        status, one = api_json(port, "GET", f"/api/v1/pulls/{pr_id}",
                               bearer(admin_token))
        check("API /draft also works", one.get("draft") is True)
        status, _ = api_json(port, "POST", f"/api/v1/pulls/{pr_id}/comments",
                             bearer(admin_token), {"body": "/ready"})
        status, one = api_json(port, "GET", f"/api/v1/pulls/{pr_id}",
                               bearer(admin_token))
        check("API /ready also works", status in (200, 201)
              and one.get("draft") is False, f"status={status} pr={one}")
        status, posted = api_json(
            port, "POST", f"/api/v1/pulls/{pr_id}/comments",
            bearer(ai_token), {"body": "AIレビューコメント"})
        check("AI worker can comment on the PR", status == 201,
              f"status={status}")
        status, _, body = dev.get(f"/demo/app/pulls/{pr_num}")
        check("AI PR comment carries the AI badge",
              status == 200 and 'class="badge ai"' in body)

        # --- 5. TOTP two-factor authentication ------------------------------
        status, _, body = newbie.get("/settings/totp")
        check("TOTP settings page opens", status == 200 and "二要素認証" in body)
        status, _, _ = newbie.post("/settings/totp/begin", newbie.form())
        check("setup begin redirects back to the settings page",
              status == 303, f"status={status}")
        status, _, body = newbie.get("/settings/totp")
        m = re.search(r"secret=([A-Z2-7]+)", body)
        check("setup shows the secret once", status == 200 and m is not None,
              f"status={status}")
        secret = m.group(1) if m else ""
        status, _, body = newbie.post("/settings/totp/confirm",
                                      newbie.form(code="000000"))
        check("a wrong code cannot enable TOTP",
              status == 200 and "コードが正しくありません" in body,
              f"status={status}")
        status, _, body = newbie.post("/settings/totp/confirm",
                                      newbie.form(code=totp_now(secret)))
        codes = re.findall(r"[0-9a-f]{5}-[0-9a-f]{5}", body)
        check("enabling shows the recovery codes once",
              status == 200 and "リカバリコード" in body and len(codes) >= 10,
              f"status={status} codes={len(codes)}")
        recovery = codes[:2]
        status, _, body = newbie.get("/settings/totp")
        check("the secret is never shown again",
              status == 200 and secret not in body)
        status, _, body = newbie.get("/settings")
        check("settings page reports TOTP on",
              status == 200 and "有効です" in body)

        def password_login(client: Client):
            client.get("/login")
            return client.post("/login", client.form(
                login="newbie", password=USER_PW))

        c = Client(port)
        status, hdrs, _ = password_login(c)
        check("password login now detours to the TOTP challenge",
              status == 303 and "/login/totp" in hdrs.get("location", ""),
              f"status={status} loc={hdrs.get('location')}")
        status, _, _ = c.get("/")
        check("no session before the challenge is answered", status == 303,
              f"status={status}")
        c.get("/login/totp")
        status, _, body = c.post("/login/totp", c.form(code="000000"))
        check("a wrong challenge code is refused",
              status == 200 and "コードが正しくありません" in body,
              f"status={status}")
        status, _, _ = c.post("/login/totp", c.form(code=totp_now(secret)))
        check("the correct TOTP code completes the login", status == 303,
              f"status={status}")
        status, _, _ = c.get("/")
        check("session works after the challenge", status == 200)

        def full_login_with(code: str):
            cc = Client(port)
            password_login(cc)
            cc.get("/login/totp")
            return cc, cc.post("/login/totp", cc.form(code=code))

        c2, (status, _, _) = full_login_with(recovery[0])
        check("a recovery code logs in", status == 303, f"status={status}")
        c3, (status, _, body) = full_login_with(recovery[0])
        check("a recovery code cannot be reused",
              status == 200 and "コードが正しくありません" in body,
              f"status={status}")
        c4, (status, _, _) = full_login_with(recovery[1])
        check("the next recovery code still works", status == 303,
              f"status={status}")
        status, _, body = c4.post("/settings/totp/disable", c4.form(
            password="wrong-password", code=totp_now(secret)))
        check("disabling requires the right password",
              status == 200 and "正しくありません" in body, f"status={status}")
        status, _, _ = c4.post("/settings/totp/disable", c4.form(
            password=USER_PW, code=totp_now(secret)))
        check("TOTP disabled with password + code", status == 303,
              f"status={status}")
        c5 = Client(port)
        status, hdrs, _ = password_login(c5)
        check("login is direct again after disabling",
              status == 303 and hdrs.get("location") == "/", f"status={status}")
        status, _, _ = c5.get("/")
        check("session works without a challenge", status == 200)

        # --- 1. git maintenance ---------------------------------------------
        status, _, body = admin.get("/admin/maintenance")
        m = re.search(r'name="repo_id" value="(\d+)"', body)
        check("maintenance page lists the repository",
              status == 200 and "リポジトリ保守" in body and "demo/app" in body
              and m is not None, f"status={status}")
        target_repo = m.group(1) if m else "0"
        status, _, body = dev.get("/admin/maintenance")
        check("maintenance page is admin-only", status == 403, f"status={status}")
        status, _, _ = admin.post("/admin/maintenance/run",
                                  admin.form(repo_id=target_repo))
        check("manual maintenance run accepted", status == 303,
              f"status={status}")
        status, _, body = admin.get("/admin/maintenance")
        check("the run is in the audit log (commit-graph, ok)",
              status == 200 and "commit-graph" in body and "成功" in body)
        status, _, _ = admin.post("/admin/maintenance/run",
                                  admin.form(repo_id="all"))
        check("run-all accepted", status == 303, f"status={status}")
        status, _, body = admin.get("/admin/maintenance")
        check("run-all logged the gc step too",
              status == 200 and "gc" in body)
        status, _, body = admin.get("/")
        check("admin sidebar links the new admin pages",
              "/admin/site" in body and "/admin/maintenance" in body)

        # --- 7. Linear Dark sample theme -------------------------------------
        status, _, body = admin.get("/admin/theme")
        check("the bundled Linear Dark theme is listed",
              status == 200 and "Linear Dark" in body, f"status={status}")
        status, _, _ = admin.post("/admin/theme",
                                  admin.form(theme="linear-dark"))
        check("selecting Linear Dark redirects", status == 303,
              f"status={status}")
        status, _, body = admin.get("/")
        check("the Linear stylesheet is linked",
              "/assets/themes/linear-dark.css" in body)
        status, _, body = admin.get("/assets/themes/linear-dark.css")
        check("the Linear stylesheet is served with the indigo accent",
              status == 200 and "#5E6AD2" in body)
        status, _, _ = admin.post("/admin/theme", admin.form(theme=""))
        check("theme selection reset", status == 303, f"status={status}")

        # --- env kill switch wins over the site setting ----------------------
        port2 = free_port()
        env2 = dict(base_env)
        env2["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data2")
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env2)
        env2["OKUNINUSHI_BIND"] = f"127.0.0.1:{port2}"
        env2["OKUNINUSHI_ALLOW_REGISTRATION"] = "0"
        server2 = subprocess.Popen(
            [BINARY, "serve"], cwd=tmp, env=env2,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        wait_up(port2)
        anon2 = Client(port2)
        status, _, body = anon2.get("/register")
        check("OKUNINUSHI_ALLOW_REGISTRATION=0 hides the registration page",
              status == 404, f"status={status}")
        admin2 = Client(port2)
        admin2.get("/login")
        admin2.post("/login", admin2.form(login="admin", password=ADMIN_PW))
        status, _, body = admin2.get("/admin/site")
        check("the site page notes the env override",
              status == 200 and "OKUNINUSHI_ALLOW_REGISTRATION" in body,
              f"status={status}")
        admin2.post("/admin/site", admin2.form(registration_open="1"))
        status, _, body = anon2.get("/register")
        check("the env kill switch wins over the setting",
              status == 404, f"status={status}")

    finally:
        for srv in (server, server2):
            if srv is not None:
                srv.terminate()
                try:
                    srv.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    srv.kill()
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)
        else:
            print(f"kept: {tmp}")

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
