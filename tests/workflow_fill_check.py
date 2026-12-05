#!/usr/bin/env python3
"""Okuninushi standard-transition fill checks.

Verifies the on-demand fill operation — the `fill-standard-transitions`
CLI and the workflow page's fill button — against the real binaries:

  - a tracker with ZERO transitions is filled with the standard 10
  - a tracker holding only PART of the standard set gains exactly
    the missing pairs
  - a tracker with hand-adjusted (non-standard) transitions keeps
    them untouched — the fill is additive only
  - running the fill twice adds nothing the second time (idempotent)
  - the workflow page button performs the same fill and reports
    per-tracker counts

The transition rows are manipulated directly in the database file
with omoikane-cli while the server is stopped, mirroring the field
situation (trackers left incomplete by an old import).

Standard library only. Usage:

    cargo build --release
    python3 tests/workflow_fill_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import Client, check, free_port, login_admin, run, start_server, stop_server, RESULTS  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINARY = os.path.join(ROOT, "target", "release", "okuninushi")
OMOIKANE = os.path.join(ROOT, "target", "release", "omoikane-cli")
ADMIN_PW = "admin-pass-123"


def scan_transitions(db_path):
    """(rowid, tracker_id, from_status_id, to_status_id) rows."""
    proc = run([OMOIKANE, db_path, "scan", "status_transitions"])
    rows = []
    for line in proc.stdout.splitlines():
        m = re.match(r"#(\d+) \((-?\d+), (-?\d+), (-?\d+)\)", line.strip())
        if m:
            rows.append(tuple(int(g) for g in m.groups()))
    return rows


def by_tracker(rows, tracker_id):
    return [r for r in rows if r[1] == tracker_id]


def delete_row(db_path, rowid):
    run([OMOIKANE, db_path, "delete", "status_transitions", str(rowid)])


def fill_cli(env):
    proc = run([BINARY, "fill-standard-transitions"], env=env)
    return proc.stdout


def added_for(output, tracker_name):
    m = re.search(rf"tracker '{re.escape(tracker_name)}' \(id \d+\): added (\d+)", output)
    return int(m.group(1)) if m else None


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY) or not os.path.exists(OMOIKANE):
        print("binaries not found (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-wffill-")
    data_dir = os.path.join(tmp, "data")
    db_path = os.path.join(data_dir, "okuninushi.db")
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = data_dir
    port = free_port()
    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        rows = scan_transitions(db_path)
        task_rows = by_tracker(rows, 3)  # built-in tracker タスク
        check("setup: seeded tracker holds the standard 10 transitions",
              len(task_rows) == 10, f"count={len(task_rows)}")

        # --- zero-transition tracker --------------------------------
        for r in task_rows:
            delete_row(db_path, r[0])
        check("setup: tracker emptied", len(by_tracker(scan_transitions(db_path), 3)) == 0)
        out = fill_cli(env)
        check("zero-transition tracker is filled with 10",
              added_for(out, "タスク") == 10, out.strip().splitlines()[-2:])
        check("tracker holds 10 transitions after the fill",
              len(by_tracker(scan_transitions(db_path), 3)) == 10)

        # --- partial tracker: only the missing pairs are added ------
        rows = by_tracker(scan_transitions(db_path), 3)
        for r in rows[:3]:
            delete_row(db_path, r[0])
        out = fill_cli(env)
        check("partial tracker gains exactly the missing 3",
              added_for(out, "タスク") == 3, out.strip().splitlines()[-2:])
        check("partial tracker is back to 10",
              len(by_tracker(scan_transitions(db_path), 3)) == 10)

        # --- hand-adjusted tracker is not rewritten ------------------
        # 新規(1) -> 完了(4) is NOT part of the standard set.
        run([OMOIKANE, db_path, "insert", "status_transitions",
             "int:3", "int:1", "int:4"])
        before = by_tracker(scan_transitions(db_path), 3)
        check("setup: custom transition present", len(before) == 11,
              f"count={len(before)}")
        out = fill_cli(env)
        after = by_tracker(scan_transitions(db_path), 3)
        check("adjusted tracker gains nothing from the fill",
              added_for(out, "タスク") == 0, out.strip().splitlines()[-2:])
        check("custom transition survives the fill untouched",
              len(after) == 11 and any(r[2] == 1 and r[3] == 4 for r in after),
              f"count={len(after)}")

        # --- idempotent: a second full run adds nothing --------------
        out = fill_cli(env)
        check("second run adds 0 in total",
              "fill complete: 0 transition(s) added" in out,
              out.strip().splitlines()[-1:])
        total = len(scan_transitions(db_path))
        check("total transitions stable (4 trackers x 10 + 1 custom)",
              total == 41, f"total={total}")

        # --- the workflow page button does the same fill -------------
        support_rows = by_tracker(scan_transitions(db_path), 4)  # サポート
        for r in support_rows[:2]:
            delete_row(db_path, r[0])
        server = start_server(tmp, env, port)
        admin = login_admin(port)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="fill checks"))
        assert status == 303, f"create project: {status}"
        status, _, body = admin.post("/demo/workflow/fill-transitions", admin.form())
        check("workflow page fill reports the per-tracker result",
              status == 200 and "サポート: +2" in body,
              f"status={status}")
        stop_server(server)
        server = None
        check("button fill restored the tracker to 10",
              len(by_tracker(scan_transitions(db_path), 4)) == 10)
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
