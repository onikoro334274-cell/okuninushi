#!/usr/bin/env python3
"""Okuninushi sample plugin: event logger.

Receives one event as JSON on stdin (see docs/plugins.md for the
format) and appends it as a single line to `events.log` next to this
script, prefixed with the project's `prefix` plugin setting.

Standard library only. Exit code 0 means the delivery is recorded as
successful in Okuninushi's plugin delivery log.
"""

import json
import os
import sys


def main() -> int:
    raw = sys.stdin.read()
    try:
        event = json.loads(raw)
    except ValueError:
        event = {"unparsed": raw}

    prefix = "event"
    if isinstance(event, dict):
        settings = event.get("settings")
        if isinstance(settings, dict) and settings.get("prefix"):
            prefix = str(settings["prefix"])

    log_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "events.log")
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write("{}: {}\n".format(prefix, json.dumps(event, ensure_ascii=False)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
