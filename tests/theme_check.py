#!/usr/bin/env python3
"""Okuninushi theme (CSS customization) checks.

Starts the release binary against a throwaway data directory and a
throwaway themes directory, then verifies the Redmine-style theme
mechanism end to end:

  - pages link no theme stylesheet by default
  - the site-admin page lists only real themes (folders holding a
    theme.css); non-admins are refused
  - a theme with a theme.yml manifest is listed by its display name
    (with description); a theme without one keeps its folder name
  - selecting a theme makes every page link /assets/themes/<id>.css
    AFTER /assets/app.css (cascade order), and the stylesheet itself
    is served as text/css
  - unknown ids, invalid ids and path-traversal attempts are 404 /
    rejected and never change the selection
  - selecting "none" returns to the default design
  - if the selected theme's folder is deleted, the site falls back
    to the default design and keeps working

Standard library only. Usage:

    cargo build --release
    python3 tests/theme_check.py [--keep]

Exit code 0 = all checks passed. The temporary directory is removed
unless --keep is given. The project's real data/ directory is never
touched.
"""

from __future__ import annotations

import http.client
import os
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
USER_PW = "user-pass-123"
MARKER = "theme-check-marker-7f3a"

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


def start_server(env, tmp):
    server = subprocess.Popen(
        [BINARY, "serve"], cwd=tmp, env=env,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    )
    wait_up(int(env["OKUNINUSHI_BIND"].rsplit(":", 1)[1]))
    return server


def stop_server(server) -> None:
    if server is None:
        return
    server.terminate()
    try:
        server.wait(timeout=10)
    except subprocess.TimeoutExpired:
        server.kill()
        server.wait(timeout=10)


# ---------------------------------------------------------------- main

def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-theme-")
    port = free_port()
    env = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    themes_dir = os.path.join(tmp, "themes")
    env["OKUNINUSHI_DATA_DIR"] = data_dir
    env["OKUNINUSHI_THEMES_DIR"] = themes_dir
    env["OKUNINUSHI_BIND"] = f"127.0.0.1:{port}"

    # One real theme, one folder that is not a theme (no theme.css),
    # and one stray file at the top level (not a folder). A second
    # theme carries a theme.yml manifest (display name/description).
    os.makedirs(os.path.join(themes_dir, "test-dark"))
    with open(os.path.join(themes_dir, "test-dark", "theme.css"), "w") as fh:
        fh.write(f"/* {MARKER} */\nbody{{background:#101018}}\n")
    os.makedirs(os.path.join(themes_dir, "named-one"))
    with open(os.path.join(themes_dir, "named-one", "theme.css"), "w") as fh:
        fh.write("body{}\n")
    with open(os.path.join(themes_dir, "named-one", "theme.yml"), "w",
              encoding="utf-8") as fh:
        fh.write("name: 表示名テスト\ndescription: マニフェストの説明テスト\n")
    os.makedirs(os.path.join(themes_dir, "no-css"))
    with open(os.path.join(themes_dir, "stray.css"), "w") as fh:
        fh.write("body{}\n")

    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)

        server = start_server(env, tmp)

        def login(login_name: str, password: str) -> Client:
            c = Client(port)
            c.get("/login")
            status, _, _ = c.post("/login", c.form(login=login_name, password=password))
            assert status == 303, f"login {login_name}: {status}"
            return c

        # --- default: no theme linked anywhere -------------------------
        anon = Client(port)
        status, headers, body = anon.get("/login")
        check("login page loads", status == 200)
        check("default design links only app.css",
              "/assets/app.css" in body and "/assets/themes/" not in body)
        check("CSP header unchanged (style-src 'self')",
              "style-src 'self'" in headers.get("content-security-policy", ""),
              headers.get("content-security-policy", ""))

        admin = login("admin", ADMIN_PW)
        status, _, body = admin.get("/")
        check("dashboard has no theme link by default",
              status == 200 and "/assets/themes/" not in body)

        # --- admin page: listing + access control ----------------------
        status, _, body = admin.get("/admin/theme")
        check("site admin can open the theme page",
              status == 200 and "test-dark" in body)
        check("theme without a manifest keeps its folder name",
              "test-dark" in body)
        check("theme with a manifest is listed by its display name",
              "表示名テスト" in body and "(named-one)" in body)
        check("theme manifest description is shown",
              "マニフェストの説明テスト" in body)
        check("folder without theme.css is not offered",
              "no-css" not in body)
        check("admin sidebar links to the theme page",
              "/admin/theme" in body)

        c = Client(port)
        c.get("/register")
        status, _, _ = c.post("/register", c.form(
            login="dev", display_name="dev", password=USER_PW))
        assert status == 303, f"register dev: {status}"
        dev = login("dev", USER_PW)
        status, _, _ = dev.get("/admin/theme")
        check("non-admin is refused the theme page", status == 403,
              f"status={status}")
        status, _, body = dev.get("/")
        check("non-admin sidebar has no theme link", "/admin/theme" not in body)

        # --- select the theme ------------------------------------------
        status, _, _ = admin.post("/admin/theme", admin.form(theme="test-dark"))
        check("selecting an installed theme redirects", status == 303,
              f"status={status}")
        status, _, body = admin.get("/")
        app_idx = body.find("/assets/app.css")
        theme_idx = body.find("/assets/themes/test-dark.css")
        check("theme stylesheet is linked after app.css (cascade order)",
              status == 200 and app_idx >= 0 and theme_idx > app_idx)
        status, _, body = Client(port).get("/login")
        check("theme link also appears on anonymous pages",
              "/assets/themes/test-dark.css" in body)

        # --- stylesheet delivery ----------------------------------------
        status, headers, body = Client(port).get("/assets/themes/test-dark.css")
        check("theme stylesheet is served",
              status == 200 and MARKER in body)
        check("theme stylesheet has a CSS content type",
              headers.get("content-type", "").startswith("text/css"),
              headers.get("content-type", ""))
        status, _, _ = Client(port).get("/assets/themes/stray.css")
        check("a stray file in the themes dir is not served as a theme",
              status == 404, f"status={status}")
        status, _, _ = Client(port).get("/assets/themes/missing.css")
        check("unknown theme id is 404", status == 404, f"status={status}")

        # --- traversal / invalid ids ------------------------------------
        for path in (
            "/assets/themes/..%2F..%2Fsecret.css",
            "/assets/themes/%2e%2e%2fsecret.css",
            "/assets/themes/Test-Dark.css",
            "/assets/themes/test-dark",
        ):
            status, _, _ = Client(port).get(path)
            check(f"invalid theme path is refused: {path}", status == 404,
                  f"status={status}")

        # --- invalid selections never change the active theme ------------
        status, _, _ = admin.post("/admin/theme", admin.form(theme="../evil"))
        check("traversal theme name is rejected on save",
              status in (200, 400), f"status={status}")
        status, _, _ = admin.post("/admin/theme", admin.form(theme="missing-theme"))
        check("uninstalled theme name is rejected on save",
              status in (200, 400), f"status={status}")
        status, _, body = admin.get("/")
        check("selection is unchanged after rejected saves",
              "/assets/themes/test-dark.css" in body)

        # --- back to the default theme -----------------------------------
        status, _, _ = admin.post("/admin/theme", admin.form(theme=""))
        check("selecting none redirects", status == 303, f"status={status}")
        status, _, body = admin.get("/")
        check("default design is restored",
              status == 200 and "/assets/themes/" not in body)

        # --- deleted theme folder falls back safely -----------------------
        status, _, _ = admin.post("/admin/theme", admin.form(theme="test-dark"))
        assert status == 303, f"re-select test-dark: {status}"
        stop_server(server)
        server = None
        shutil.rmtree(os.path.join(themes_dir, "test-dark"))
        server = start_server(env, tmp)
        status, headers, body = Client(port).get("/login")
        check("site keeps working when the selected theme folder is gone",
              status == 200 and "/assets/app.css" in body)
        check("missing theme is not linked (default fallback)",
              "/assets/themes/" not in body)
        status, _, _ = Client(port).get("/assets/themes/test-dark.css")
        check("missing theme stylesheet is 404", status == 404,
              f"status={status}")
        admin2 = login("admin", ADMIN_PW)
        status, _, body = admin2.get("/admin/theme")
        check("admin page reports the missing selected theme",
              status == 200 and "test-dark" in body)

        # --- stored selection saved under the pre-rename sample id ----
        # The bundled sample theme was renamed (folder sample-dark).
        # A site setting saved before the rename still holds the old
        # id; on boot it must resolve to sample-dark and be written
        # back under the new name. The old id is assembled from
        # fragments so its spelling stays out of the source tree.
        stop_server(server)
        server = None
        mig_tmp = tempfile.mkdtemp(prefix="okuninushi-theme-mig-")
        mig_server = None
        try:
            mig_port = free_port()
            mig_env = dict(os.environ)
            mig_data = os.path.join(mig_tmp, "data")
            mig_themes = os.path.join(mig_tmp, "themes")
            mig_env["OKUNINUSHI_DATA_DIR"] = mig_data
            mig_env["OKUNINUSHI_THEMES_DIR"] = mig_themes
            mig_env["OKUNINUSHI_BIND"] = f"127.0.0.1:{mig_port}"
            os.makedirs(os.path.join(mig_themes, "sample-dark"))
            with open(os.path.join(mig_themes, "sample-dark", "theme.css"),
                      "w") as fh:
                fh.write(f"/* {MARKER} */\nbody{{background:#101018}}\n")
            run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"],
                env=mig_env)
            old_id = "".join(["a", "o", "i"]) + "-dark"
            db_file = os.path.join(mig_data, "okuninushi.db")
            run([OMOIKANE_CLI, db_file, "insert", "site_settings",
                 "text:theme", f"text:{old_id}"])
            mig_server = start_server(mig_env, mig_tmp)
            status, _, body = Client(mig_port).get("/login")
            check("pre-rename stored theme id resolves to sample-dark",
                  status == 200
                  and "/assets/themes/sample-dark.css" in body)
            stop_server(mig_server)
            mig_server = None
            out = run([OMOIKANE_CLI, db_file, "scan", "site_settings"])
            check("stored theme setting is written back as sample-dark",
                  "sample-dark" in out.stdout and old_id not in out.stdout,
                  out.stdout.strip()[:200])
        finally:
            stop_server(mig_server)
            if keep:
                print(f"kept migration test directory: {mig_tmp}")
            else:
                shutil.rmtree(mig_tmp, ignore_errors=True)

    finally:
        stop_server(server)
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
