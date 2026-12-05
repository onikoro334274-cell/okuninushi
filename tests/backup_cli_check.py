#!/usr/bin/env python3
"""Okuninushi / Omoikane command-line backup & restore checks.

Covers the GitLab-style CLI added in the backup phase:

  * `okuninushi backup create / list / verify / restore`
    - seed a real instance, stop it, take a backup archive
    - corrupt archives (payload bit-flip, truncation) are refused
      by both `verify` and `restore`, leaving the data dir untouched
    - restore without `--yes` is refused
    - wipe + restore brings back login, issues, wiki and git clone
    - restoring over a populated data dir snapshots the old state
      into a `pre-restore` archive that itself verifies
    - while a server runs on the data dir, create/restore are
      refused by the lock; `create --allow-running` is the explicit
      escape hatch
  * `omoikane-cli <db> backup / restore`
    - round trip: backup, add rows, restore, original rows are back
    - restore without `--yes` and a damaged backup are refused
    - the previous database is kept as `<db>.pre-restore-<unix>`

Standard library only. Usage:

    cargo build --release
    python3 tests/backup_cli_check.py [--keep]

Exit code 0 = all checks passed. Everything happens in a temporary
directory; the project's real data/ directory is never touched.
"""

from __future__ import annotations

import glob
import os
import re
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import urllib.parse

# Reuse the client/server plumbing from the recovery suite.
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import (  # noqa: E402
    ADMIN_PW,
    BINARY,
    Client,
    login_admin,
    start_server,
    stop_server,
)

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OMOIKANE_CLI = os.path.join(ROOT, "target", "release", "omoikane-cli")
MARKER = "OKUNINUSHI-BACKUP-MARKER-0123456789abcdef"

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, cwd=None, env=None, expect_fail=False):
    proc = subprocess.run(
        cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=120,
    )
    if expect_fail:
        if proc.returncode == 0:
            raise RuntimeError(f"command unexpectedly succeeded {cmd}: {proc.stdout[:200]}")
    elif proc.returncode != 0:
        raise RuntimeError(
            f"command failed {cmd}: {(proc.stderr or proc.stdout).strip()[:400]}")
    return proc


def backup_env(data_dir: str) -> dict:
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = data_dir
    return env


def list_archives(backup_dir: str) -> list[str]:
    return sorted(glob.glob(os.path.join(backup_dir, "*_okuninushi_backup.tar")))


def mode_of(path: str) -> int:
    return stat.S_IMODE(os.stat(path).st_mode)


def check_private_tree(root: str, label: str) -> None:
    """After a restore the data directory is
    0700 and nothing inside it is group/other accessible, however
    loose the archived modes or the process umask were."""
    if os.name == "nt":
        check(f"#34 {label}: permission check skipped on Windows", True)
        return
    check(f"#34 {label}: data dir is 0700", mode_of(root) == 0o700,
          f"mode={oct(mode_of(root))}")
    offenders = []
    for dirpath, dirnames, filenames in os.walk(root):
        if mode_of(dirpath) != 0o700:
            offenders.append(f"dir {dirpath} {oct(mode_of(dirpath))}")
        for name in filenames:
            p = os.path.join(dirpath, name)
            if os.path.islink(p):
                continue
            if mode_of(p) & 0o077:
                offenders.append(f"file {p} {oct(mode_of(p))}")
    check(f"#34 {label}: no group/other access inside the tree",
          not offenders, "; ".join(offenders[:4]))


def main() -> int:
    keep = "--keep" in sys.argv
    for path in (BINARY, OMOIKANE_CLI):
        if not os.path.exists(path):
            print(f"binary not found: {path} (run `cargo build --release` first)")
            return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-backup-cli-")
    port = free_port()
    data = os.path.join(tmp, "data")
    backups = os.path.join(tmp, "backups")
    env = backup_env(data)

    server = None
    try:
        # --- seed an instance -------------------------------------------
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server = start_server(tmp, env, port)
        admin = login_admin(port)
        status, _, _ = admin.post("/projects", admin.form(
            key="demo", name="Demo", description="backup CLI checks"))
        assert status == 303, f"create project: {status}"
        status, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert status == 303, f"create repo: {status}"
        status, _, _ = admin.post("/demo/issues", admin.form(
            tracker_id="1", subject="CLIバックアップ対象のチケット",
            description="復元後に見えること"))
        assert status == 303, f"create issue: {status}"
        status, _, _ = admin.post("/demo/wiki", admin.form(
            title="復元メモ", body="CLIリストア確認用の本文です。", comment=""))
        assert status == 303, f"create wiki: {status}"
        status, _, body = admin.post("/settings/tokens", admin.form(name="bk"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no token issued"
        token = m.group(0)

        work = os.path.join(tmp, "work")
        os.makedirs(work)
        url = f"http://admin:{token}@127.0.0.1:{port}/demo/app.git"
        run(["git", "clone", url, "clone"], cwd=work)
        clone = os.path.join(work, "clone")
        run(["git", "config", "user.email", "a@example.com"], cwd=clone)
        run(["git", "config", "user.name", "Admin"], cwd=clone)
        with open(os.path.join(clone, "README.md"), "w") as fh:
            fh.write("# app\n")
        run(["git", "add", "."], cwd=clone)
        run(["git", "commit", "-m", "initial commit"], cwd=clone)
        run(["git", "branch", "-M", "main"], cwd=clone)
        run(["git", "push", "origin", "main"], cwd=clone)
        stop_server(server)
        server = None
        check("setup: instance seeded (project/issue/wiki/repo)", True)

        # A wiki-attachment-like payload file with a findable marker,
        # so the corruption test can flip a byte inside file data
        # (exercising the SHA-256 check, not just header checks).
        marker_dir = os.path.join(data, "wiki_files", "99")
        os.makedirs(marker_dir)
        with open(os.path.join(marker_dir, "marker.txt"), "w") as fh:
            fh.write(MARKER + "\n")

        # --- create / list / verify --------------------------------------
        proc = run([BINARY, "backup", "create", "--backup-dir", backups], env=env)
        archives = list_archives(backups)
        check("backup create writes one archive",
              len(archives) == 1 and "created backup:" in proc.stdout,
              proc.stdout[:200])
        arc = archives[0]

        proc = run([BINARY, "backup", "list", "--backup-dir", backups], env=env)
        check("backup list shows the archive",
              os.path.basename(arc) in proc.stdout and "full" in proc.stdout,
              proc.stdout[:200])

        proc = run([BINARY, "backup", "verify", arc], env=env)
        check("backup verify passes on a good archive", "OK:" in proc.stdout,
              proc.stdout[:200])

        # --- corrupted archives are refused -------------------------------
        raw = open(arc, "rb").read()
        at = raw.find(MARKER.encode())
        assert at > 0, "marker not found in archive"
        bad_payload = os.path.join(tmp, "bad-payload.tar")
        flipped = bytearray(raw)
        flipped[at + 5] ^= 0xFF
        with open(bad_payload, "wb") as fh:
            fh.write(flipped)
        bad_trunc = os.path.join(tmp, "bad-truncated.tar")
        with open(bad_trunc, "wb") as fh:
            fh.write(raw[: len(raw) // 2])

        proc = run([BINARY, "backup", "verify", bad_payload], env=env,
                   expect_fail=True)
        check("verify refuses a payload-corrupted archive",
              "SHA-256 mismatch" in proc.stderr, proc.stderr[:200])
        run([BINARY, "backup", "verify", bad_trunc], env=env, expect_fail=True)
        check("verify refuses a truncated archive", True)

        db_before = open(os.path.join(data, "okuninushi.db"), "rb").read()
        run([BINARY, "backup", "restore", bad_payload, "--yes",
             "--backup-dir", backups], env=env, expect_fail=True)
        untouched = (
            open(os.path.join(data, "okuninushi.db"), "rb").read() == db_before
            and open(os.path.join(marker_dir, "marker.txt")).read() == MARKER + "\n"
        )
        check("restore of a corrupted archive is refused and changes nothing",
              untouched)

        # --- restore requires --yes ---------------------------------------
        run([BINARY, "backup", "restore", arc, "--backup-dir", backups],
            env=env, expect_fail=True)
        check("restore without --yes is refused", True)

        # --- wipe + restore ------------------------------------------------
        shutil.rmtree(data)
        proc = run([BINARY, "backup", "restore", arc, "--yes",
                    "--backup-dir", backups], env=env)
        check("restore into a wiped data dir succeeds",
              "restored" in proc.stdout, proc.stdout[:200])
        check_private_tree(data, "wipe + restore")

        server = start_server(tmp, env, port)
        admin = login_admin(port)
        check("login works after CLI restore", True)
        status, _, body = admin.get("/demo/issues/1")
        check("issue is visible after CLI restore",
              status == 200 and "CLIバックアップ対象のチケット" in body)
        status, _, body = admin.get(
            "/demo/wiki/" + urllib.parse.quote("復元メモ"))
        check("wiki page is visible after CLI restore",
              status == 200 and "CLIリストア確認用の本文です" in body)
        run(["git", "clone", url, "clone-restored"], cwd=work)
        readme = os.path.join(work, "clone-restored", "README.md")
        ok = os.path.exists(readme) and open(readme).read() == "# app\n"
        check("git clone works after CLI restore", ok)

        # --- the running-server lock ---------------------------------------
        run([BINARY, "backup", "create", "--backup-dir", backups], env=env,
            expect_fail=True)
        check("backup create refuses while the server is running", True)
        run([BINARY, "backup", "restore", arc, "--yes",
             "--backup-dir", backups], env=env, expect_fail=True)
        check("backup restore refuses while the server is running", True)
        before = list_archives(backups)
        run([BINARY, "backup", "create", "--backup-dir", backups,
             "--allow-running"], env=env)
        check("backup create --allow-running is the explicit escape hatch",
              len(list_archives(backups)) == len(before) + 1)
        stop_server(server)
        server = None

        # --- restore over a populated dir snapshots the old state ----------
        before = list_archives(backups)
        proc = run([BINARY, "backup", "restore", arc, "--yes",
                    "--backup-dir", backups], env=env)
        after = list_archives(backups)
        new = [p for p in after if p not in before]
        pre = [p for p in new if "pre-restore" in os.path.basename(p)]
        check("restore over a populated dir creates a pre-restore archive",
              len(pre) == 1 and "pre-restore backup" in proc.stdout,
              proc.stdout[:300])
        if pre:
            proc = run([BINARY, "backup", "verify", pre[0]], env=env)
            check("the pre-restore archive itself verifies",
                  "OK:" in proc.stdout, proc.stdout[:200])

        # --- Help, --data-dir, and orphan repository folders -----
        proc = run([BINARY, "backup", "--help"], env=env)
        check("#22 backup --help prints usage and succeeds",
              "usage: okuninushi backup" in proc.stdout, proc.stdout[:120])
        proc = run([BINARY, "backup", "restore", "--help"], env=env)
        check("#22 backup restore --help prints usage and succeeds",
              "usage: okuninushi backup" in proc.stdout, proc.stdout[:120])
        proc = run([BINARY, "backup", "create", "--help"], env=env)
        check("#22 backup create --help prints usage and succeeds",
              "usage: okuninushi backup" in proc.stdout, proc.stdout[:120])

        # --data-dir aims a restore at a scratch directory without
        # the environment variable pointing anywhere.
        scratch = os.path.join(tmp, "scratch-data")
        env_no_dir = dict(os.environ)
        env_no_dir.pop("OKUNINUSHI_DATA_DIR", None)
        proc = run([BINARY, "backup", "restore", arc, "--yes",
                    "--backup-dir", backups, "--data-dir", scratch],
                   env=env_no_dir)
        check("#22 restore --data-dir works without OKUNINUSHI_DATA_DIR",
              "restored" in proc.stdout
              and os.path.exists(os.path.join(scratch, "okuninushi.db")),
              proc.stdout[:200])
        check_private_tree(scratch, "restore --data-dir")

        # Restore swaps the whole data directory, so
        # a repo folder the archive does not contain does NOT stay
        # behind — it is removed with the replaced tree (and kept in
        # the pre-restore snapshot). The summary must name it.
        orphan = os.path.join(data, "repos", "ghostkey")
        os.makedirs(orphan)
        with open(os.path.join(orphan, "leftover.txt"), "w") as fh:
            fh.write("not in any backup\n")
        proc = run([BINARY, "backup", "restore", arc, "--yes",
                    "--backup-dir", backups], env=env)
        check("#23 restore names on-disk repos missing from the archive",
              "warning:" in proc.stdout and "ghostkey" in proc.stdout,
              proc.stdout[-400:])
        check("#23 the orphan repo folder is gone after restore",
              not os.path.exists(orphan))
        check_private_tree(data, "restore over a populated dir")

        # --- omoikane-cli backup / restore -------------------------------------
        dbf = os.path.join(tmp, "single.db")
        run([OMOIKANE_CLI, dbf, "create-table", "items", "name:text", "n:int"])
        run([OMOIKANE_CLI, dbf, "insert", "items", "text:apple", "int:1"])
        bak = os.path.join(tmp, "single.bak")
        run([OMOIKANE_CLI, dbf, "backup", bak])
        check("omoikane-cli backup writes a file", os.path.exists(bak))
        run([OMOIKANE_CLI, dbf, "insert", "items", "text:banana", "int:2"])
        run([OMOIKANE_CLI, dbf, "restore", bak], expect_fail=True)
        check("omoikane-cli restore without --yes is refused", True)
        run([OMOIKANE_CLI, dbf, "restore", bak, "--yes"])
        proc = run([OMOIKANE_CLI, dbf, "scan", "items"])
        check("omoikane-cli restore brings back the original rows",
              "apple" in proc.stdout and "banana" not in proc.stdout,
              proc.stdout[:200])
        kept = glob.glob(dbf + ".pre-restore-*")
        check("omoikane-cli restore keeps the previous db as .pre-restore-*",
              len(kept) == 1, str(kept))
        damaged = os.path.join(tmp, "single-damaged.bak")
        raw = bytearray(open(bak, "rb").read())
        raw[len(raw) // 2] ^= 0xFF
        # Corrupt the middle AND truncate the tail: a torn tail is the
        # damage the replay-length check is built to catch.
        with open(damaged, "wb") as fh:
            fh.write(raw[: len(raw) - 3])
        run([OMOIKANE_CLI, dbf, "restore", damaged, "--yes"], expect_fail=True)
        proc = run([OMOIKANE_CLI, dbf, "scan", "items"])
        check("omoikane-cli refuses a damaged backup and keeps the current db",
              "apple" in proc.stdout, proc.stdout[:200])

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
