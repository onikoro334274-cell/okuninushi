#!/usr/bin/env python3
"""Okuninushi locale consistency checks.

Parses locales/ja.yml and locales/en.yml with the same flat
`key: value` rules as okuninushi's hand-rolled parser (okuninushi/src/i18n.rs)
and verifies:

  - both files define exactly the same set of keys (a missing key
    silently falls back to Japanese at runtime, hiding gaps)
  - neither file defines a key twice (the parser silently overwrites,
    so a duplicate would hide a mistake)
  - the {placeholder} names agree between languages for every key
    (tf() substitutes by name; a mismatch leaves a raw {name} or a
    missing value on screen)

Standard library only. Usage:

    python3 tests/i18n_check.py

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LOCALES = os.path.join(ROOT, "locales")

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def parse(text: str):
    """Mirror of okuninushi::i18n::parse: returns (map, duplicate_keys)."""
    out: dict[str, str] = {}
    dups: list[str] = []
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if ":" not in line:
            continue
        key, value = line.split(":", 1)
        key = key.strip()
        if not key:
            continue
        value = value.strip()
        if len(value) >= 2 and value.startswith('"') and value.endswith('"'):
            value = value[1:-1]
        if key in out:
            dups.append(key)
        out[key] = value
    return out, dups


def placeholders(value: str) -> set[str]:
    return set(re.findall(r"\{([^{}]+)\}", value))


def main() -> int:
    ja_text = open(os.path.join(LOCALES, "ja.yml"), encoding="utf-8").read()
    en_text = open(os.path.join(LOCALES, "en.yml"), encoding="utf-8").read()
    ja, ja_dups = parse(ja_text)
    en, en_dups = parse(en_text)

    check("ja.yml parses to a non-trivial key set", len(ja) >= 100, f"keys={len(ja)}")
    check("en.yml parses to a non-trivial key set", len(en) >= 100, f"keys={len(en)}")
    check("ja.yml has no duplicate keys", not ja_dups, f"dups={ja_dups[:5]}")
    check("en.yml has no duplicate keys", not en_dups, f"dups={en_dups[:5]}")

    only_ja = sorted(set(ja) - set(en))
    only_en = sorted(set(en) - set(ja))
    check("key sets are identical (ja-only keys)", not only_ja, f"{only_ja[:10]}")
    check("key sets are identical (en-only keys)", not only_en, f"{only_en[:10]}")

    mismatched = [
        k for k in ja.keys() & en.keys()
        if placeholders(ja[k]) != placeholders(en[k])
    ]
    check("placeholder names agree for every key", not mismatched,
          f"{mismatched[:10]}")

    empty_ja = sorted(k for k, v in ja.items() if v == "")
    empty_en = sorted(k for k, v in en.items() if v == "")
    check("no empty values in ja.yml", not empty_ja, f"{empty_ja[:10]}")
    check("no empty values in en.yml", not empty_en, f"{empty_en[:10]}")

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    if failed:
        for name, _, detail in failed:
            print(f"  FAILED: {name} {detail}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
