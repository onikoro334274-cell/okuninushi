#!/usr/bin/env python3
"""Okuninushi access-denial log checks.

The 404 given to a non-member must stay indistinguishable from
"project does not exist" (existence hiding) — that response does
not change. The server records the denial for operators in a
structured, greppable server-log line naming the surface, the
user and the project, plus the remedy command.

Verifies, against the real server binary:

  - API: a non-member's 404 body is byte-identical to the 404 for
    a nonexistent project
  - web: a non-member's project page is a plain 404
  - the server log gains one structured `access_denied` line per
    denial, for the api and web surfaces, naming user + project
    and carrying the add-project-member remedy
  - a genuinely nonexistent project produces NO denial line
    (probing noise stays out of the membership record)

Standard library only. Usage:

    cargo build --release
    python3 tests/access_log_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import Client, api, bearer, check, free_port, login_admin, run, stop_server, RESULTS  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINARY = os.path.join(ROOT, "target", "release", "okuninushi")
ADMIN_PW = "admin-pass-123"
OUTSIDER_PW = "outsider-pass-123"


def start_server_logged(tmp, env, port, log_path):
    env = dict(env)
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"
    log_fh = open(log_path, "w", encoding="utf-8")
    server = subprocess.Popen(
        [BINARY, "serve"], cwd=tmp, env=env,
        stdout=log_fh, stderr=subprocess.STDOUT, text=True,
    )
    deadline = time.time() + 30
    while True:
        try:
            status, _, _ = Client(port).get("/login")
            if status == 200:
                return server, log_fh
        except OSError:
            pass
        if server.poll() is not None:
            raise RuntimeError("server exited during startup")
        if time.time() > deadline:
            raise RuntimeError("server did not come up")
        time.sleep(0.2)


def read_log(path):
    with open(path, encoding="utf-8", errors="replace") as fh:
        return fh.read()


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-accesslog-")
    data_dir = os.path.join(tmp, "data")
    log_path = os.path.join(tmp, "server.log")
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = data_dir
    port = free_port()
    server = None
    log_fh = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server, log_fh = start_server_logged(tmp, env, port, log_path)
        admin = login_admin(port)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="access log checks"))
        assert status == 303, f"create project: {status}"

        # A registered outsider (not a member of demo) with a token.
        outsider = Client(port)
        outsider.get("/register")
        status, _, _ = outsider.post("/register", outsider.form(
            login="outsider", password=OUTSIDER_PW, display_name="Outsider"))
        assert status in (303, 302), f"register outsider: {status}"
        # Registration does not start a session; sign in explicitly.
        outsider.get("/login")
        status, _, _ = outsider.post("/login", outsider.form(
            login="outsider", password=OUTSIDER_PW))
        assert status == 303, f"outsider login: {status}"
        status, _, body = outsider.post("/settings/tokens", outsider.form(name="o"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no token issued for outsider"
        otoken = m.group(0)

        # --- API: non-member 404 == nonexistent-project 404 ---------
        c = Client(port)
        s1, _, raw1 = c.request("GET", "/api/v1/projects/demo/issues",
                                headers=bearer(otoken))
        s2, _, raw2 = c.request("GET", "/api/v1/projects/ghost/issues",
                                headers=bearer(otoken))
        check("api: non-member gets 404", s1 == 404, f"status={s1}")
        check("api: nonexistent project gets 404", s2 == 404, f"status={s2}")
        check("api: the two 404 bodies are indistinguishable",
              raw1 == raw2, f"{raw1!r} vs {raw2!r}")

        # --- web: non-member project page is a plain 404 ------------
        status, _, _ = outsider.get("/demo")
        check("web: non-member project page is 404", status == 404,
              f"status={status}")
        status, _, _ = outsider.get("/ghost")
        check("web: nonexistent project page is 404", status == 404,
              f"status={status}")

        # --- the structured denial lines -----------------------------
        time.sleep(0.3)
        log_text = read_log(log_path)
        api_lines = [ln for ln in log_text.splitlines()
                     if "access_denied" in ln and "surface=api" in ln]
        web_lines = [ln for ln in log_text.splitlines()
                     if "access_denied" in ln and "surface=web" in ln]
        check("log: api denial recorded once, structured",
              len(api_lines) == 1
              and "reason=not_member" in api_lines[0]
              and "user_login=outsider" in api_lines[0]
              and "project_key=demo" in api_lines[0],
              f"lines={api_lines}")
        check("log: remedy command is in the api denial line",
              bool(api_lines)
              and "okuninushi add-project-member outsider demo" in api_lines[0],
              f"lines={api_lines}")
        check("log: web denial recorded once, structured",
              len(web_lines) == 1
              and "user_login=outsider" in web_lines[0]
              and "project_key=demo" in web_lines[0],
              f"lines={web_lines}")
        check("log: nonexistent project produced no denial line",
              "project_key=ghost" not in log_text)
    finally:
        stop_server(server)
        if log_fh is not None:
            log_fh.close()
        if keep:
            print(f"kept test directory: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
