#!/usr/bin/env python3
"""Preserve redmine_work_time plugin tables into the migration export.

Finding (verified against the plugin source, redmine-work-time /
redmine_work_time, 2026-12): the plugin's hours live entirely in
Redmine's standard ``time_entries`` table, which fetch_redmine.py
already migrates in full.  The plugin does keep six tables of its own;
they were originally display/reporting state with no counterpart in
Okuninushi, and two of them (wt_holidays, wt_daily_memos) have since
gained one -- see below:

  user_issue_months  per-user ordered list of issues pinned to the
                     daily/monthly input view
  wt_project_orders  per-user (or global, uid=-1) project display order
  wt_member_orders   per-project member display order for reports
  wt_ticket_relays   issue -> relay issue mapping for cost roll-up
                     reports, plus display order
  wt_daily_memos     free-text daily memos per user and date
  wt_holidays        user-defined holiday dates (soft-deleted rows
                     carry deleted_on / deleted_by)

This script copies those tables verbatim (timestamps normalised to
ISO-8601 UTC) into EXPORT_DIR/work_time.json so the data survives the
migration.  Two of them have Okuninushi counterparts now and are imported
by mikazuchi-import: wt_holidays populates the site holiday calendar,
and wt_daily_memos populates the daily_memos table shown on the timesheet.
The rest are still preserved only; see docs/migration.md.
"""

from __future__ import annotations

import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import dumpparse  # noqa: E402
from fetch_common import date_only, iso_normalise, write_json  # noqa: E402

WANTED = {
    "user_issue_months",
    "wt_project_orders",
    "wt_member_orders",
    "wt_ticket_relays",
    "wt_daily_memos",
    "wt_holidays",
}

TIME_KEYS = ("created_at", "updated_at", "deleted_on")


def build(source: str) -> dict:
    tables = dumpparse.read_tables(source, WANTED)
    out: dict[str, list[dict]] = {}
    for name in sorted(WANTED):
        rows = []
        for row in tables.get(name, []):
            clean = {}
            for key, value in row.items():
                if key in TIME_KEYS:
                    clean[key] = iso_normalise(value)
                elif key in ("day", "date", "spent_on"):
                    clean[key] = date_only(value)
                else:
                    clean[key] = value
            rows.append(clean)
        out[name] = rows
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, help="export directory")
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument("--dump", help="pg_dump / mysqldump file of the Redmine database")
    src.add_argument("--csv-dir", help="directory with wt_*.csv files")
    args = ap.parse_args()

    payload = build(args.dump or args.csv_dir)
    write_json(os.path.join(args.out, "work_time.json"), {"tables": payload})
    for name, rows in payload.items():
        print(f"  {name}: {len(rows)} rows")
    print(f"work_time preservation written to {os.path.join(args.out, 'work_time.json')}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
