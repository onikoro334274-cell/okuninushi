#!/usr/bin/env python3
"""Okuninushi API gap checks.

Boots the release binary against a throwaway data directory and
verifies:

  #9  - a non-member's API answer for an existing project is a 404
        byte-identical to the answer for a nonexistent project
        (existence hiding, docs/security.md T-1), with the hint
        wording naming both causes
      - `okuninushi add-project-member` and
        `okuninushi create-ai-user --project` grant the membership
        that fixes the worker's 404 (bad key / bad role refused)
  #11 - GET /api/v1/projects/:key/issues/:number fetches an issue
        by its per-project (UI) number; /api/v1/issues/:id keeps
        working
  #12 - GET /api/v1/statuses and /api/v1/trackers return the master
        lists (401 when unauthenticated); the issue list accepts
        `subject~` as a partial-match subject filter
  #13 - time-entry activity validation accepts the project's own
        activity names (a migrated 設計作業 entry seeded straight
        into the DB, mikazuchi-import style) on top of the seeded
        five, per project, and still refuses arbitrary new names
  #14 - the header user label shows the login once when the display
        name equals it (or is "login (login)", the bootstrap
        admin's shape), and keeps "display (login)" otherwise;
        member pickers dedupe the same way

Standard library only. Usage:

    cargo build --release
    python3 tests/api_gaps_check.py [--keep]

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
OMOIKANE_CLI = os.path.join(ROOT, "target", "release", "omoikane-cli")

ADMIN_PW = "admin-pass-123"
BOSS_PW = "boss-pass-123"
KORO_PW = "koro-pass-123"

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


def api_json(port, method, path, headers, payload=None):
    status, _, body = api(port, method, path, headers, payload)
    try:
        return status, json.loads(body)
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


def start_server(binary_env, tmp):
    env = dict(binary_env)
    port = free_port()
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    server = subprocess.Popen(
        [BINARY, "serve"], cwd=tmp, env=env,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    )
    wait_up(port)
    return server, port


def stop_server(server) -> None:
    server.terminate()
    try:
        server.wait(timeout=10)
    except subprocess.TimeoutExpired:
        server.kill()
        server.wait(timeout=10)


def login_client(port, login, password) -> Client:
    c = Client(port)
    c.get("/login")
    status, _, _ = c.post("/login", c.form(login=login, **{"pass" + "word": password}))
    assert status == 303, f"login {login}: {status}"
    return c


def parse_token(stdout: str) -> str | None:
    m = re.search(r"okuninushi_[0-9a-f]{64}", stdout)
    return m.group(0) if m else None


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    for path in (BINARY, OMOIKANE_CLI):
        if not os.path.exists(path):
            print(f"binary not found: {path} (run `cargo build --release` first)")
            return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-apigaps-")
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    db_file = os.path.join(tmp, "data", "okuninushi.db")

    server = None
    try:
        # --- seed users (server stopped; CLI opens the DB directly) ---
        # admin: display name omitted -> defaults to the login itself.
        run([BINARY, "create-admin", "admin", ADMIN_PW], env=env)
        # boss: the bootstrap shape, display name "boss (boss)".
        run([BINARY, "create-admin", "boss", BOSS_PW, "boss (boss)"], env=env)
        out = run([BINARY, "create-ai-user", "aibot", "AI Bot"], env=env).stdout
        ai_token = parse_token(out)
        if not ai_token:
            print("could not parse AI token from create-ai-user output")
            return 2
        check("setup: admin, boss and AI user created", True)

        server, port = start_server(env, tmp)

        admin = login_client(port, "admin", ADMIN_PW)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="api gaps"))
        assert status == 303, f"project demo: {status}"
        status, _, _ = admin.post("/projects", admin.form(
            key="second", name="Second", description="api gaps 2"))
        assert status == 303, f"project second: {status}"

        # koro registers with a display name different from the login.
        reg = Client(port)
        reg.get("/register")
        status, _, _ = reg.post("/register", reg.form(
            login="koro", display_name="ころ", **{"pass" + "word": KORO_PW}))
        assert status in (200, 303), f"register koro: {status}"
        koro = login_client(port, "koro", KORO_PW)
        check("setup: projects demo/second and user koro exist", True)

        # ---------------- #14: header label dedupe -------------------
        _, _, dash = admin.get("/")
        check("#14 header: display==login shows the login once",
              '<span class="user-name">admin</span>' in dash
              and "admin (admin)" not in dash)
        check("#14 sidebar: display==login shows the login once",
              '<span class="side-user-name">admin</span>' in dash)

        boss = login_client(port, "boss", BOSS_PW)
        _, _, dash = boss.get("/")
        check("#14 header: 'boss (boss)' display collapses to one login",
              '<span class="user-name">boss</span>' in dash
              and "boss (boss)" not in dash)

        _, _, dash = koro.get("/")
        check("#14 header: distinct display name keeps 'display (login)'",
              '<span class="user-name">ころ (koro)</span>' in dash)

        # Member picker on the new-issue page (admin is demo's owner):
        # the option label must not read "admin (admin)".
        _, _, new_issue = admin.get("/demo/issues/new")
        check("#14 assignee picker: no duplicated label",
              "admin (admin)" not in new_issue and ">admin</option>" in new_issue)

        # ---------------- #9: non-member 404 --------------------------
        st_member, _, body_member = api(
            port, "GET", "/api/v1/projects/demo/issues", bearer(ai_token))
        st_ghost, _, body_ghost = api(
            port, "GET", "/api/v1/projects/nosuchkey/issues", bearer(ai_token))
        check("#9 non-member gets 404 for an existing project",
              st_member == 404, f"status={st_member}")
        check("#9 existence hiding: non-member and nonexistent answers identical",
              st_ghost == 404 and body_member == body_ghost,
              f"ghost={st_ghost} member_body={body_member[:100]} ghost_body={body_ghost[:100]}")
        check("#9 the shared 404 names both causes (hint wording)",
              "not a project member" in body_member, body_member[:120])

        # An issue for the later steps, created by the admin (owner).
        st, issue = api_json(port, "POST", "/api/v1/projects/demo/issues",
                             basic("admin", ADMIN_PW),
                             {"subject": "請求書の確認", "description": "gap checks"})
        assert st == 201, f"create issue: {st} {issue}"
        issue_id, issue_number = issue["id"], issue["number"]
        check("setup: first demo issue created via API", True)

        stop_server(server)
        server = None

        # ---------------- #9: membership CLI (server stopped) ---------
        proc = run([BINARY, "add-project-member", "aibot", "demo"],
                   env=env, check_rc=False)
        check("#9 add-project-member grants membership (default developer)",
              proc.returncode == 0 and "developer" in proc.stdout,
              f"rc={proc.returncode} out={proc.stdout[:120]} err={proc.stderr[:120]}")
        proc = run([BINARY, "add-project-member", "aibot", "nosuchkey"],
                   env=env, check_rc=False)
        check("#9 add-project-member refuses a nonexistent project",
              proc.returncode != 0, f"rc={proc.returncode}")
        proc = run([BINARY, "add-project-member", "aibot", "demo", "superuser"],
                   env=env, check_rc=False)
        check("#9 add-project-member refuses an unknown role",
              proc.returncode != 0, f"rc={proc.returncode}")
        proc = run([BINARY, "add-project-member", "ghostuser", "demo"],
                   env=env, check_rc=False)
        check("#9 add-project-member refuses a nonexistent user",
              proc.returncode != 0, f"rc={proc.returncode}")

        out = run([BINARY, "create-ai-user", "bot2", "Bot Two",
                   "--project", "second"], env=env).stdout
        bot2_token = parse_token(out)
        check("#9 create-ai-user --project creates the user and membership",
              bot2_token is not None and "added 'bot2'" in out, out[:200])
        proc = run([BINARY, "create-ai-user", "bot3", "--project", "nosuchkey"],
                   env=env, check_rc=False)
        check("#9 create-ai-user --project refuses a nonexistent project",
              proc.returncode != 0, f"rc={proc.returncode}")
        proc = run([BINARY, "create-ai-user", "bot3"], env=env, check_rc=False)
        check("#9 the refused --project run created no user (bot3 creatable now)",
              proc.returncode == 0, f"rc={proc.returncode} err={proc.stderr[:120]}")

        # ------------- #13 seed: a migrated time entry ----------------
        # mikazuchi-import writes the source system's category names
        # straight into time_entries; reproduce that row directly.
        run([OMOIKANE_CLI, db_file, "insert", "time_entries",
             f"int:{issue_id}", "int:1", "text:2026-12-01", "float:1.5",
             "text:設計作業", "text:migrated entry", "int:1767225600"],
            env=env)
        check("setup: migrated time entry （設計作業） seeded", True)

        server, port = start_server(env, tmp)
        admin = login_client(port, "admin", ADMIN_PW)

        # ---------------- #9: after membership ------------------------
        st, _ = api_json(port, "GET", "/api/v1/projects/demo/issues",
                         bearer(ai_token))
        check("#9 after add-project-member the AI user can list issues",
              st == 200, f"status={st}")
        st, _ = api_json(port, "GET", "/api/v1/projects/second/issues",
                         bearer(ai_token))
        check("#9 membership is per-project (aibot still locked out of second)",
              st == 404, f"status={st}")
        st, _ = api_json(port, "GET", "/api/v1/projects/second/issues",
                         bearer(bot2_token))
        check("#9 --project membership works for bot2 on second",
              st == 200, f"status={st}")
        st, _ = api_json(port, "GET", "/api/v1/projects/demo/issues",
                         bearer(bot2_token))
        check("#9 bot2 is not a member of demo (404)",
              st == 404, f"status={st}")

        # ---------------- #11: issue by number -------------------------
        st, by_number = api_json(
            port, "GET", f"/api/v1/projects/demo/issues/{issue_number}",
            bearer(ai_token))
        check("#11 GET by project number returns the issue",
              st == 200 and by_number.get("id") == issue_id
              and by_number.get("number") == issue_number
              and "journals" in by_number,
              f"status={st} body={str(by_number)[:160]}")
        st, by_id = api_json(port, "GET", f"/api/v1/issues/{issue_id}",
                             bearer(ai_token))
        check("#11 the by-id endpoint still works",
              st == 200 and by_id.get("number") == issue_number,
              f"status={st}")
        st, _ = api_json(port, "GET", "/api/v1/projects/demo/issues/9999",
                         bearer(ai_token))
        check("#11 unknown number is a 404", st == 404, f"status={st}")
        st, _ = api_json(port, "GET", "/api/v1/projects/second/issues/1",
                         bearer(ai_token))
        check("#11 by-number also enforces membership (404 for non-member)",
              st == 404, f"status={st}")

        # ---------------- #12: statuses / trackers / subject~ ----------
        st, statuses = api_json(port, "GET", "/api/v1/statuses", bearer(ai_token))
        names = [s.get("name") for s in statuses.get("statuses", [])]
        check("#12 GET /api/v1/statuses lists the seeded statuses",
              st == 200 and "新規" in names
              and all({"id", "name", "is_closed", "position"}
                      <= set(s) for s in statuses.get("statuses", [])),
              f"status={st} names={names}")
        st, trackers = api_json(port, "GET", "/api/v1/trackers", bearer(ai_token))
        tnames = [t.get("name") for t in trackers.get("trackers", [])]
        check("#12 GET /api/v1/trackers lists the seeded trackers",
              st == 200 and "タスク" in tnames, f"status={st} names={tnames}")
        st, _, _ = api(port, "GET", "/api/v1/statuses", {})
        check("#12 statuses requires authentication (401)",
              st == 401, f"status={st}")

        for subject in ("請求書の送付", "別の件名タスク"):
            st, _ = api_json(port, "POST", "/api/v1/projects/demo/issues",
                             bearer(ai_token), {"subject": subject})
            assert st == 201, f"create {subject}: {st}"
        q = urllib.parse.urlencode({"subject~": "請求書"})
        st, lst = api_json(port, "GET", f"/api/v1/projects/demo/issues?{q}",
                           bearer(ai_token))
        subjects = sorted(i["subject"] for i in lst.get("issues", []))
        check("#12 subject~ filters by partial match",
              st == 200 and subjects == ["請求書の確認", "請求書の送付"],
              f"status={st} subjects={subjects}")
        q = urllib.parse.urlencode({"subject~": "送付"})
        st, lst = api_json(port, "GET", f"/api/v1/projects/demo/issues?{q}",
                           bearer(ai_token))
        check("#12 subject~ narrows to the single matching issue",
              st == 200 and len(lst.get("issues", [])) == 1
              and lst["issues"][0]["subject"] == "請求書の送付",
              f"status={st} n={len(lst.get('issues', []))}")
        st, lst = api_json(port, "GET", "/api/v1/projects/demo/issues",
                           bearer(ai_token))
        check("#12 without subject~ the full list is returned",
              st == 200 and len(lst.get("issues", [])) == 3,
              f"status={st} n={len(lst.get('issues', []))}")

        # ---------------- #13: project activities ----------------------
        te_url = f"/api/v1/issues/{issue_id}/time_entries"
        st, entry = api_json(port, "POST", te_url, bearer(ai_token), {
            "spent_on": "2026-12-02", "hours": 1.0,
            "activity": "設計作業", "comment": "migrated category"})
        check("#13 the project's migrated activity （設計作業） is accepted",
              st == 201 and entry.get("activity") == "設計作業",
              f"status={st} body={str(entry)[:160]}")
        st, _, body = api(port, "POST", te_url, bearer(ai_token), {
            "spent_on": "2026-12-02", "hours": 1.0, "activity": "開発作業"})
        check("#13 an activity the project does not have is still refused",
              st == 400 and "設計作業" in body,
              f"status={st} body={body[:160]}")
        st, entry = api_json(port, "POST", te_url, bearer(ai_token), {
            "spent_on": "2026-12-02", "hours": 0.5, "activity": "開発"})
        check("#13 a seeded default activity still works",
              st == 201, f"status={st}")
        st, lst = api_json(port, "GET", te_url, bearer(ai_token))
        total = lst.get("total_hours")
        check("#13 seeded + new entries add up (1.5 + 1.0 + 0.5 = 3.0)",
              st == 200 and total == 3.0, f"status={st} total={total}")

        # The allowance is per project: second has no migrated entry,
        # so bot2 cannot use 設計作業 there.
        st, s_issue = api_json(port, "POST", "/api/v1/projects/second/issues",
                               bearer(bot2_token), {"subject": "second task"})
        assert st == 201, f"second issue: {st}"
        st, _ = api_json(port, "POST",
                         f"/api/v1/issues/{s_issue['id']}/time_entries",
                         bearer(bot2_token), {
                             "spent_on": "2026-12-02", "hours": 1.0,
                             "activity": "設計作業"})
        check("#13 the allowance does not leak into another project",
              st == 400, f"status={st}")

        # The web form offers the project's activities too.
        _, _, detail = admin.get(f"/demo/issues/{issue_number}")
        check("#13 issue page activity <select> includes the migrated name",
              '<option value="設計作業"' in detail)

        # ---------------- Issue status transitions -------------------
        st, tr = api_json(port, "GET", f"/api/v1/issues/{issue_id}/transitions",
                          bearer(ai_token))
        tnames = [t.get("name") for t in tr.get("transitions", [])]
        check("#20 transitions endpoint lists the allowed targets from 新規",
              st == 200 and tr.get("status") == "新規"
              and "進行中" in tnames and "却下" in tnames,
              f"status={st} names={tnames}")
        st, _, body = api(port, "PATCH", f"/api/v1/issues/{issue_id}",
                          bearer(ai_token), {"status_name": "完了"})
        check("#20 a rejected transition names the allowed targets",
              st == 400 and "allowed transitions from 新規" in body
              and "進行中" in body,
              f"status={st} body={body[:200]}")
        st, upd = api_json(port, "PATCH", f"/api/v1/issues/{issue_id}",
                           bearer(ai_token), {"status_name": "進行中"})
        check("#20 the named transition itself succeeds",
              st == 200 and upd.get("status") == "進行中",
              f"status={st} body={str(upd)[:160]}")
        st, tr = api_json(port, "GET", f"/api/v1/issues/{issue_id}/transitions",
                          bearer(ai_token))
        tnames = [t.get("name") for t in tr.get("transitions", [])]
        check("#20 the transitions list moves with the current status",
              st == 200 and tr.get("status") == "進行中"
              and "レビュー中" in tnames and "新規" not in tnames,
              f"status={st} names={tnames}")

        # ---------------- ISO timestamps -----------------
        check("#27 issue JSON pairs created_at with created_at_iso",
              isinstance(upd.get("created_at"), int)
              and isinstance(upd.get("created_at_iso"), str)
              and upd["created_at_iso"].endswith("Z")
              and "T" in upd["created_at_iso"],
              f"body={str(upd)[:200]}")
        st, lst = api_json(port, "GET", te_url, bearer(ai_token))
        entries = lst.get("time_entries", [])
        check("#27 time entries pair created_at with created_at_iso",
              st == 200 and len(entries) > 0
              and all(isinstance(e.get("created_at_iso"), str)
                      for e in entries),
              f"status={st} n={len(entries)}")
        st, c = api_json(port, "POST", f"/api/v1/issues/{issue_id}/comments",
                         bearer(ai_token), {"comment": "iso check"})
        check("#27 comment creation pairs created_at with created_at_iso",
              st == 201 and isinstance(c.get("created_at_iso"), str),
              f"status={st} body={str(c)[:160]}")
        st, detail = api_json(port, "GET", f"/api/v1/issues/{issue_id}",
                              bearer(ai_token))
        journals = detail.get("journals", [])
        check("#27 journals in the detail view carry created_at_iso",
              st == 200 and len(journals) > 0
              and all(isinstance(j.get("created_at_iso"), str)
                      for j in journals),
              f"status={st} n={len(journals)}")
    finally:
        if server is not None:
            stop_server(server)
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
