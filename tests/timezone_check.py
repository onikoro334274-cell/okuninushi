#!/usr/bin/env python3
"""Okuninushi display time zone checks.

Boots the release binary in three configurations and verifies:

  (c) with nothing configured, timestamps render in UTC exactly
      as before (backward compatibility);
  (a) with OKUNINUSHI_TIMEZONE=Asia/Tokyo, the same kind of page
      renders the current time +9 hours with a "JST" label, and
      with +09:00 the label is the offset itself;
  user override: a user who picks a zone on the settings screen
      sees that zone even when the site default is UTC, other
      users still see the site default, and an invalid value is
      rejected instead of stored;
  site setting: a site admin can save a site default time zone
      on /admin/site (site_settings key `timezone`); it beats
      the OKUNINUSHI_TIMEZONE environment value, a user's own
      setting still beats it, an invalid value is rejected, and
      clearing it falls back to the environment value;
  (b) date boundary: with a user zone whose local date differs
      from the UTC date right now (chosen from the current UTC
      hour so the test is deterministic at any time of day), the
      time-entry form's default work date (spent_on) is the
      *local* date, and an entry logged for that date lands in
      that date's column of the monthly timesheet;
  API timestamps stay UTC: the *_at_iso fields keep their "Z"
  form regardless of the display zone.

Standard library only. Usage:

    cargo build --release
    python3 tests/timezone_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import base64
import datetime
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


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, env=None):
    proc = subprocess.run(
        cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=120,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"command failed {cmd}: {proc.stderr.strip()[:400]}")
    return proc


def start_server(base_env, cwd, extra_env=None):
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
            raise RuntimeError("server did not come up")
        time.sleep(0.2)


def login(port, login_name, password):
    c = Client(port)
    c.get("/login")
    status, _, _ = c.post("/login", c.form(login=login_name, password=password))
    assert status == 303, f"login {login_name}: {status}"
    return c


def register(port, login_name):
    c = Client(port)
    c.get("/register")
    status, _, _ = c.post("/register", c.form(
        login=login_name, display_name=login_name, password=USER_PW))
    assert status == 303, f"register {login_name}: {status}"
    return login(port, login_name, USER_PW)


TS_RE = re.compile(r"(\d{4}-\d{2}-\d{2} \d{2}:\d{2}) ([A-Z]{2,5}|[+-]\d{2}:\d{2}|UTC)")


def page_timestamps(body):
    """All rendered 'YYYY-MM-DD HH:MM LABEL' timestamps on a page."""
    return TS_RE.findall(body)


def seed_project_with_issue(port):
    """Admin + one project + one issue; returns (admin_client, issue_api_id)."""
    admin = login(port, "admin", ADMIN_PW)
    status, _, _ = admin.post("/projects", admin.form(
        key="demo", name="Demo", description="tz checks"))
    assert status == 303, f"create project: {status}"
    status, _, body = admin.post("/demo/issues", admin.form(
        tracker_id="1", subject="tz probe issue"))
    assert status == 303, f"create issue: {status}"
    # The API id of issue #1 via the by-number endpoint.
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    conn.request("GET", "/api/v1/projects/demo/issues/1",
                 headers=basic("admin", ADMIN_PW))
    resp = conn.getresponse()
    payload = json.loads(resp.read())
    conn.close()
    return admin, payload["id"], payload


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-tz-")
    servers = []
    try:
        def boot(name, extra_env=None):
            sub = os.path.join(tmp, name)
            os.makedirs(sub)
            env = dict(os.environ)
            env["OKUNINUSHI_DATA_DIR"] = os.path.join(sub, "data")
            run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
            proc, port = start_server(env, sub, extra_env)
            servers.append(proc)
            return port

        # ---------- (c) no configuration: UTC, as before ----------
        port = boot("utc")
        admin, issue_id, payload = seed_project_with_issue(port)
        status, _, body = admin.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("(c) unconfigured page renders timestamps with the UTC label",
              status == 200 and bool(stamps) and all(lbl == "UTC" for _, lbl in stamps),
              f"status={status} stamps={stamps[:3]}")
        now_utc = datetime.datetime.now(datetime.timezone.utc)
        if stamps:
            shown = datetime.datetime.strptime(
                stamps[0][0], "%Y-%m-%d %H:%M").replace(tzinfo=datetime.timezone.utc)
            check("(c) unconfigured page time matches UTC now",
                  abs((now_utc - shown).total_seconds()) < 600,
                  f"shown={shown} now={now_utc}")
        check("API *_at_iso stays UTC (Z form) when unconfigured",
              str(payload.get("created_at_iso", "")).endswith("Z"),
              f"created_at_iso={payload.get('created_at_iso')}")

        # ---------- user override on the UTC site ----------
        dev = register(port, "dev")
        status, _, _ = admin.post("/demo/members", admin.form(
            login="dev", role="developer"))
        assert status == 303
        status, _, _ = dev.post("/settings/timezone", dev.form(timezone="Asia/Tokyo"))
        check("user can save Asia/Tokyo on the settings screen",
              status == 303, f"status={status}")
        status, _, body = dev.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("user override renders JST on the same UTC site",
              status == 200 and bool(stamps) and all(lbl == "JST" for _, lbl in stamps),
              f"status={status} stamps={stamps[:3]}")
        if stamps:
            shown = datetime.datetime.strptime(
                stamps[0][0], "%Y-%m-%d %H:%M").replace(tzinfo=datetime.timezone.utc)
            check("user override time is UTC+9",
                  abs(((now_utc + datetime.timedelta(hours=9)) - shown).total_seconds()) < 900,
                  f"shown={shown} expected~{now_utc + datetime.timedelta(hours=9)}")
        status, _, body = admin.get("/demo/issues/1")
        stamps_admin = page_timestamps(body)
        check("another user without an override still sees the site default (UTC)",
              bool(stamps_admin) and all(lbl == "UTC" for _, lbl in stamps_admin),
              f"stamps={stamps_admin[:3]}")
        status, _, body = dev.post("/settings/timezone", dev.form(timezone="Mars/Olympus"))
        check("an invalid time zone is rejected with an error page",
              status == 200 and "タイムゾーン" in body, f"status={status}")
        status, _, body = dev.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("the rejected value was not stored (still JST)",
              bool(stamps) and all(lbl == "JST" for _, lbl in stamps),
              f"stamps={stamps[:3]}")
        status, _, _ = dev.post("/settings/timezone", dev.form(timezone=""))
        check("clearing the user setting is accepted", status == 303,
              f"status={status}")
        status, _, body = dev.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("after clearing, the site default (UTC) applies again",
              bool(stamps) and all(lbl == "UTC" for _, lbl in stamps),
              f"stamps={stamps[:3]}")

        # ---------- (b) date boundary ----------
        # Pick an offset whose local date differs from the UTC
        # date *right now*: at UTC hour h, +14:00 is already
        # tomorrow when h >= 10 and -12:00 is still yesterday
        # when h < 12, so one of the two always differs.
        now_utc = datetime.datetime.now(datetime.timezone.utc)
        plus14 = now_utc + datetime.timedelta(hours=14)
        minus12 = now_utc - datetime.timedelta(hours=12)
        if plus14.date() != now_utc.date():
            zone_spec, local_date = "+14:00", plus14.date()
        else:
            zone_spec, local_date = "-12:00", minus12.date()
        assert local_date != now_utc.date()
        status, _, _ = dev.post("/settings/timezone", dev.form(timezone=zone_spec))
        assert status == 303, f"set boundary zone: {status}"
        status, _, body = dev.get("/demo/issues/1")
        m = re.search(r'name="spent_on" value="(\d{4}-\d{2}-\d{2})"', body)
        check("(b) time-entry form default date is the local date, not the UTC date",
              status == 200 and m is not None and m.group(1) == local_date.isoformat(),
              f"status={status} form_date={m.group(1) if m else None} "
              f"local={local_date} utc={now_utc.date()}")
        # Log time for that local date through the API (spent_on
        # is an explicit calendar date) and confirm the entry
        # lands in that date's column / month of the timesheet.
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        conn.request(
            "POST", f"/api/v1/issues/{issue_id}/time_entries",
            body=json.dumps({"spent_on": local_date.isoformat(), "hours": 1.5,
                             "activity": "開発", "comment": "boundary probe"}),
            headers={**basic("dev", USER_PW), "Content-Type": "application/json"})
        resp = conn.getresponse()
        resp.read()
        conn.close()
        check("(b) API accepts a time entry for the local date",
              resp.status == 201, f"status={resp.status}")
        ym = local_date.strftime("%Y-%m")
        status, _, body = dev.get(f"/demo/time_entries/sheet?month={ym}")
        check("(b) the entry shows in the local date's month sheet with its comment",
              status == 200 and "boundary probe" in body and ym in body,
              f"status={status}")
        status, headers, body = dev.get(f"/demo/time_entries/sheet.csv?month={ym}")
        check("(b) the timesheet CSV for that month contains the entry date",
              status == 200 and local_date.isoformat() in body,
              f"status={status}")

        # ---------- (a) site default Asia/Tokyo ----------
        port2 = boot("tokyo", {"OKUNINUSHI_TIMEZONE": "Asia/Tokyo"})
        admin2, _issue2, payload2 = seed_project_with_issue(port2)
        status, _, body = admin2.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("(a) site Asia/Tokyo renders the JST label",
              status == 200 and bool(stamps) and all(lbl == "JST" for _, lbl in stamps),
              f"status={status} stamps={stamps[:3]}")
        now_utc = datetime.datetime.now(datetime.timezone.utc)
        if stamps:
            shown = datetime.datetime.strptime(
                stamps[0][0], "%Y-%m-%d %H:%M").replace(tzinfo=datetime.timezone.utc)
            check("(a) site Asia/Tokyo time is UTC+9",
                  abs(((now_utc + datetime.timedelta(hours=9)) - shown).total_seconds()) < 900,
                  f"shown={shown}")
        check("(a) API *_at_iso stays UTC even on a JST site",
              str(payload2.get("created_at_iso", "")).endswith("Z"),
              f"created_at_iso={payload2.get('created_at_iso')}")

        # ---------- site default as an offset ----------
        port3 = boot("offset", {"OKUNINUSHI_TIMEZONE": "+09:00"})
        admin3, _i3, _p3 = seed_project_with_issue(port3)
        status, _, body = admin3.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("site +09:00 renders the offset as the label",
              status == 200 and bool(stamps) and all(lbl == "+09:00" for _, lbl in stamps),
              f"status={status} stamps={stamps[:3]}")

        # ---------- site setting (admin screen) beats the env ----------
        port4 = boot("site-setting", {"OKUNINUSHI_TIMEZONE": "+03:00"})
        admin4, _i4, _p4 = seed_project_with_issue(port4)
        status, _, body = admin4.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("before any site setting, the env value (+03:00) applies",
              status == 200 and bool(stamps) and all(lbl == "+03:00" for _, lbl in stamps),
              f"status={status} stamps={stamps[:3]}")
        status, _, body = admin4.get("/admin/site")
        check("admin site page has a time zone field showing the env value as env-sourced",
              status == 200 and 'name="timezone"' in body
              and "+03:00" in body and "OKUNINUSHI_TIMEZONE" in body,
              f"status={status}")
        status, _, _ = admin4.post("/admin/site/timezone",
                                   admin4.form(timezone="Asia/Tokyo"))
        check("admin can save Asia/Tokyo as the site default",
              status == 303, f"status={status}")
        status, _, body = admin4.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("site setting beats the env value (JST, not +03:00)",
              status == 200 and bool(stamps) and all(lbl == "JST" for _, lbl in stamps),
              f"status={status} stamps={stamps[:3]}")
        status, _, body = admin4.get("/admin/site")
        check("admin site page shows the saved site setting in the field",
              status == 200 and 'value="Asia/Tokyo"' in body,
              f"status={status}")
        # A user's own setting still wins over the site setting,
        # and the user settings page names the effective site
        # default in its note.
        dev4 = register(port4, "dev4")
        status, _, _ = admin4.post("/demo/members", admin4.form(
            login="dev4", role="developer"))
        assert status == 303
        status, _, body = dev4.get("/settings")
        check("user settings page names the effective site default (Asia/Tokyo)",
              status == 200 and "Asia/Tokyo (JST)" in body,
              f"status={status}")
        status, _, _ = dev4.post("/settings/timezone",
                                 dev4.form(timezone="America/New_York"))
        assert status == 303, f"set user zone: {status}"
        status, _, body = dev4.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("user setting beats the site setting (EST, not JST)",
              status == 200 and bool(stamps) and all(lbl == "EST" for _, lbl in stamps),
              f"status={status} stamps={stamps[:3]}")
        status, _, body = admin4.post("/admin/site/timezone",
                                      admin4.form(timezone="Mars/Olympus"))
        check("an invalid site time zone is rejected with an error page",
              status == 200 and "タイムゾーン" in body, f"status={status}")
        status, _, body = admin4.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("the rejected site value was not stored (still JST)",
              bool(stamps) and all(lbl == "JST" for _, lbl in stamps),
              f"stamps={stamps[:3]}")
        status, _, _ = admin4.post("/admin/site/timezone", admin4.form(timezone=""))
        check("clearing the site setting is accepted", status == 303,
              f"status={status}")
        status, _, body = admin4.get("/demo/issues/1")
        stamps = page_timestamps(body)
        check("after clearing, the env value (+03:00) applies again",
              bool(stamps) and all(lbl == "+03:00" for _, lbl in stamps),
              f"stamps={stamps[:3]}")

    finally:
        for proc in servers:
            proc.terminate()
        for proc in servers:
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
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
