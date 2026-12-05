"""Shared helpers for the Okuninushi migration fetch scripts.

Standard library only.  Credentials are read from environment variables
by the callers and are never written to disk or printed: the only files
produced are the intermediate export (JSON + git mirrors), and the git
clone is arranged so the token travels in an HTTP header supplied
through git's environment configuration, never in a URL or in the
cloned repository's stored config.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone


def die(message: str) -> "SystemExit":
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(2)


def iso_from_unix(ts) -> str | None:
    if ts is None:
        return None
    try:
        return datetime.fromtimestamp(float(ts), tz=timezone.utc).strftime(
            "%Y-%m-%dT%H:%M:%SZ"
        )
    except (TypeError, ValueError, OSError):
        return None


def iso_normalise(value) -> str | None:
    """Normalise a source timestamp to ISO-8601 UTC ('...Z').

    Accepts ISO strings (with offset or naive = assumed UTC) and the
    'YYYY-MM-DD HH:MM:SS' shape used in SQL dumps (Redmine stores UTC).
    """
    if value is None:
        return None
    if isinstance(value, (int, float)):
        return iso_from_unix(value)
    text = str(value).strip()
    if not text:
        return None
    text = text.replace(" ", "T", 1) if re.match(r"^\d{4}-\d{2}-\d{2} ", text) else text
    # GitLab-style timestamps carry fractional seconds before the 'Z'
    # ("2024-02-01T09:00:00.000Z"); fromisoformat on Python 3.10 does not
    # accept a trailing 'Z', so translate it to an explicit offset.
    if text.endswith(("Z", "z")):
        text = text[:-1] + "+00:00"
    # Expand a bare ±HH offset (e.g. pg_dump "+09") for Python 3.10,
    # whose fromisoformat requires ±HH:MM.
    text = re.sub(r"(T.*)([+-]\d{2})$", r"\1\2:00", text)
    try:
        dt = datetime.fromisoformat(text)
    except ValueError:
        return None
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def date_only(value) -> str | None:
    if value is None:
        return None
    text = str(value).strip()
    m = re.match(r"^(\d{4}-\d{2}-\d{2})", text)
    return m.group(1) if m else None


class HttpClient:
    """Tiny JSON HTTP client over urllib with a fixed auth header."""

    def __init__(self, base: str, headers: dict[str, str]):
        self.base = base.rstrip("/")
        self.headers = headers

    def get(self, path: str, params: dict | None = None):
        url = self.base + path
        if params:
            url += "?" + urllib.parse.urlencode(params)
        req = urllib.request.Request(url, headers=self.headers, method="GET")
        try:
            with urllib.request.urlopen(req) as resp:
                body = resp.read().decode("utf-8")
                headers = {k.lower(): v for k, v in resp.headers.items()}
        except urllib.error.HTTPError as exc:
            raise HttpError(exc.code, url) from exc
        except urllib.error.URLError as exc:
            die(f"cannot reach {self.base}: {exc.reason}")
        return (json.loads(body) if body.strip() else None), headers


class HttpError(Exception):
    def __init__(self, status: int, url: str):
        super().__init__(f"HTTP {status} for {url}")
        self.status = status
        self.url = url


def write_json(path: str, data) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as fh:
        json.dump(data, fh, ensure_ascii=False, indent=1, sort_keys=True)
        fh.write("\n")


def user_ref(user: dict | None, *, login_keys=("username", "login")) -> dict | None:
    """Reduce a source user object to the intermediate {id, login, name}."""
    if not user:
        return None
    login = None
    for key in login_keys:
        if user.get(key):
            login = user[key]
            break
    name = user.get("name") or user.get("display_name") or login
    return {"id": user.get("id"), "login": login, "name": name}


def mirror_clone(clone_url: str, dest: str, extra_header: str | None) -> bool:
    """git clone --mirror without persisting credentials anywhere.

    The auth header (when given) is passed through GIT_CONFIG_* env so
    it never lands in argv (visible in ps) or in the mirror's config.
    Returns True on success.
    """
    if os.path.exists(dest):
        print(f"  mirror already present, skipping clone: {dest}")
        return True
    env = dict(os.environ)
    cmd = ["git", "clone", "--mirror", clone_url, dest]
    if extra_header and clone_url.startswith(("http://", "https://")):
        env["GIT_CONFIG_COUNT"] = "1"
        env["GIT_CONFIG_KEY_0"] = "http.extraHeader"
        env["GIT_CONFIG_VALUE_0"] = extra_header
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True)
    if proc.returncode != 0:
        print(f"  WARNING: mirror clone failed for {clone_url}: {proc.stderr.strip()[:300]}")
        if os.path.exists(dest):
            subprocess.run(["rm", "-rf", dest])
        return False
    return True


def sanitise_remote(repo_dir: str) -> None:
    """Strip any userinfo from the stored origin URL of a fresh mirror."""
    cfg = os.path.join(repo_dir, "config")
    if not os.path.exists(cfg):
        return
    with open(cfg, "r", encoding="utf-8") as fh:
        text = fh.read()

    def _strip(match: re.Match) -> str:
        url = match.group(2)
        cleaned = re.sub(r"(https?://)[^/@\s]+@", r"\1", url)
        return match.group(1) + cleaned

    text = re.sub(r"(url\s*=\s*)(\S+)", _strip, text)
    with open(cfg, "w", encoding="utf-8") as fh:
        fh.write(text)
