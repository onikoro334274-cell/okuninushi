#!/usr/bin/env python3
"""Okuninushi forced-password-change checks.

The feature is an opt-in site setting (default OFF): while on,
accounts created afterwards must replace their initial password
at first WEB login. Verifies, against the real server binary:

  - setting off (default): a created account signs in and uses
    the web normally — no gate
  - accounts created while the setting was off are NOT flagged
    when it is later turned on
  - setting on: a created account's web session is redirected to
    the change form from every other page
  - while flagged, API (Basic auth) and git (smart HTTP) access
    with the initial password keep working — the gate is web-only
  - after completing the change, the web works normally, the old
    password no longer signs in, and the new one does

Standard library only. Usage:

    cargo build --release
    python3 tests/password_change_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import base64
import os
import shutil
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import Client, check, free_port, login_admin, run, start_server, stop_server, RESULTS  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINARY = os.path.join(ROOT, "target", "release", "okuninushi")
ADMIN_PW = "admin-pass-123"
EARLY_PW = "early-pass-123"
MIG_PW = "mig-pass-123"
MIG_NEW_PW = "mig-new-pass-456"


def basic(login, password):
    raw = base64.b64encode(f"{login}:{password}".encode()).decode()
    return {"Authorization": f"Basic {raw}"}


def web_login(port, login, password):
    c = Client(port)
    c.get("/login")
    status, headers, _ = c.post("/login", c.form(login=login, password=password))
    return c, status, headers


def admin_create_user(admin, login, password):
    status, _, _ = admin.post("/admin/users", admin.form(
        login=login, display_name=login, email="", password=password))
    assert status == 303, f"admin create user {login}: {status}"


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-pwchange-")
    data_dir = os.path.join(tmp, "data")
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = data_dir
    port = free_port()
    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server = start_server(tmp, env, port)
        admin = login_admin(port)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="password change checks"))
        assert status == 303, f"create project: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert status in (303, 302), f"create repo: {status}"

        # --- default off: created account uses the web normally -----
        admin_create_user(admin, "early", EARLY_PW)
        early, status, _ = web_login(port, "early", EARLY_PW)
        assert status == 303, f"early login: {status}"
        status, _, _ = early.get("/")
        check("off: created account reaches the dashboard (no gate)",
              status == 200, f"status={status}")
        status, _, _ = early.get("/demo")
        check("off: project page reachable (member-less 404, not a gate)",
              status == 404, f"status={status}")

        # --- turn the setting on -------------------------------------
        status, _, body = admin.get("/admin/site")
        check("site settings page shows the password-change switch",
              status == 200 and 'name="force_password_change"' in body,
              f"status={status}")
        status, _, _ = admin.post("/admin/site/password-change",
                                  admin.form(force_password_change="1"))
        check("enabling the setting saves", status == 303, f"status={status}")

        # early was created while off: still not gated.
        early2, status, _ = web_login(port, "early", EARLY_PW)
        assert status == 303, f"early re-login: {status}"
        status, _, _ = early2.get("/")
        check("on: account created while off is not retroactively gated",
              status == 200, f"status={status}")

        # --- an account created while on is flagged -------------------
        admin_create_user(admin, "mig", MIG_PW)
        status, _, _ = admin.post("/demo/members", admin.form(
            login="mig", role="developer"))
        assert status in (303, 302), f"add member: {status}"

        # API + git keep working with the initial password.
        c = Client(port)
        status, _, _ = c.request("GET", "/api/v1/projects/demo/issues",
                                 headers=basic("mig", MIG_PW))
        check("on: API Basic auth works while flagged",
              status == 200, f"status={status}")
        status, _, _ = c.request(
            "GET", "/demo/app.git/info/refs?service=git-upload-pack",
            headers=basic("mig", MIG_PW))
        check("on: git smart HTTP works while flagged",
              status == 200, f"status={status}")

        # Web: everything redirects to the change form.
        mig, status, _ = web_login(port, "mig", MIG_PW)
        assert status == 303, f"mig login: {status}"
        status, headers, _ = mig.get("/")
        check("on: dashboard redirects to the change form",
              status == 303
              and headers.get("location") == "/settings/password-required",
              f"status={status} location={headers.get('location')}")
        status, headers, _ = mig.get("/demo")
        check("on: project page also redirects to the change form",
              status == 303
              and headers.get("location") == "/settings/password-required",
              f"status={status} location={headers.get('location')}")
        status, _, body = mig.get("/settings/password-required")
        check("on: the change form itself is reachable",
              status == 200 and 'name="new_password"' in body,
              f"status={status}")

        # A wrong current password does not clear the flag.
        status, _, _ = mig.post("/settings/password-required", mig.form(
            current_password="not-the-password",
            new_password=MIG_NEW_PW, confirm_password=MIG_NEW_PW))
        check("wrong current password is refused on the forced form",
              status == 200, f"status={status}")
        status, headers, _ = mig.get("/")
        check("still gated after a failed change attempt",
              status == 303
              and headers.get("location") == "/settings/password-required",
              f"status={status}")

        # --- completing the change restores normal use -----------------
        status, headers, _ = mig.post("/settings/password-required", mig.form(
            current_password=MIG_PW,
            new_password=MIG_NEW_PW, confirm_password=MIG_NEW_PW))
        check("correct change is accepted and leaves the form",
              status == 303 and headers.get("location") == "/",
              f"status={status} location={headers.get('location')}")
        status, _, _ = mig.get("/")
        check("after change: dashboard reachable", status == 200,
              f"status={status}")
        status, _, _ = mig.get("/demo")
        check("after change: project page reachable", status == 200,
              f"status={status}")

        _, status, _ = web_login(port, "mig", MIG_PW)
        check("after change: the initial password no longer signs in",
              status != 303, f"status={status}")
        mig2, status, _ = web_login(port, "mig", MIG_NEW_PW)
        check("after change: the new password signs in",
              status == 303, f"status={status}")
        status, _, _ = mig2.get("/")
        check("after change: new-password session is not gated",
              status == 200, f"status={status}")
    finally:
        stop_server(server)
        if keep:
            print(f"kept test directory: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
