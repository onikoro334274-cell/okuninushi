#!/usr/bin/env python3
"""Okuninushi Git LFS checks with the real `git lfs` client.

Boots the release binary against a throwaway data directory and drives
a real git + git-lfs through it:

  * `git lfs track`, commit and `git push` upload the large files
  * the commit stores only LFS pointers (`git cat-file`), `git lfs
    ls-files` lists the files, and the server's store holds the objects
  * a fresh `git clone` downloads the real bytes (SHA-256 equal)
  * a file over the server's per-object limit makes the push fail
  * a clone with a read-only token downloads; a push with it is refused

Nothing of the user's git configuration is touched: HOME, the global
config (GIT_CONFIG_GLOBAL) and the system config are all redirected into
the temporary directory, and no credential helper is used. Skipped
(exit 0, "SKIP") when `git lfs` is not installed.

Standard library only. Usage:

    cargo build --release
    python3 tests/lfs_git_check.py [--keep]
"""

from __future__ import annotations

import glob
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import (  # noqa: E402
    ADMIN_PW,
    BINARY,
    login_admin,
    start_server,
    stop_server,
)
from lfs_check import free_port  # noqa: E402

RESULTS: list[tuple[str, bool, str]] = []
MAX_OBJECT = 32 * 1024 * 1024


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def sha_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    probe = subprocess.run(["git", "lfs", "version"], stdout=subprocess.PIPE,
                           stderr=subprocess.PIPE, text=True)
    if probe.returncode != 0:
        print("SKIP: git lfs is not installed")
        return 0
    print(f"client: {probe.stdout.strip()}")

    tmp = tempfile.mkdtemp(prefix="okuninushi-lfsgit-")
    port = free_port()
    home = os.path.join(tmp, "home")
    os.makedirs(home)
    gitconfig = os.path.join(tmp, "gitconfig")
    with open(gitconfig, "w") as fh:
        fh.write("[user]\n\temail = lfs@example.com\n\tname = Lfs Check\n"
                 "[credential]\n\thelper =\n[init]\n\tdefaultBranch = main\n")
    genv = dict(os.environ)
    genv.update({
        "HOME": home, "USERPROFILE": home,
        "GIT_CONFIG_GLOBAL": gitconfig, "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0", "GCM_INTERACTIVE": "never",
        "GIT_ASKPASS": "", "SSH_ASKPASS": "",
    })

    def run_tree(cmd, cwd, env, timeout=240):
        """Run a command; on timeout kill the whole process tree (git-lfs
        children hold the pipes open, so a plain timeout would hang)."""
        proc = subprocess.Popen(cmd, cwd=cwd, env=env, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True)
        try:
            out, err = proc.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)]
                           if os.name == "nt" else ["kill", "-9", str(proc.pid)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            out, err = proc.communicate()
            return subprocess.CompletedProcess(cmd, 124, out, (err or "") + "\nTIMED OUT")
        return subprocess.CompletedProcess(cmd, proc.returncode, out, err)

    def git(*args, cwd=None, expect_fail=False):
        p = run_tree(["git", *args], cwd, genv)
        if expect_fail:
            return p
        if p.returncode != 0:
            raise RuntimeError(f"git {' '.join(args[:2])} failed: {(p.stderr or p.stdout).strip()[-500:]}")
        return p

    senv = dict(os.environ)
    data_dir = os.path.join(tmp, "data")
    senv["OKUNINUSHI_DATA_DIR"] = data_dir
    senv["OKUNINUSHI_LFS_MAX_OBJECT_BYTES"] = str(MAX_OBJECT)
    server = None
    try:
        subprocess.run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=senv,
                       check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        server = start_server(tmp, senv, port, log_path=os.path.join(tmp, "server.log"))
        admin = login_admin(port)
        st, _, _ = admin.post("/projects", admin.form(key="demo", name="Demo", description="lfs"))
        assert st == 303
        st, _, _ = admin.post("/demo/repos", admin.form(name="app"))
        assert st == 303

        def mint(scope):
            st, _, body = admin.post("/settings/tokens", admin.form(name="t-" + scope, scope=scope))
            m = re.search(r"okuninushi_[0-9a-f]{64}", body)
            assert st == 200 and m
            return m.group(0)

        url = f"http://admin:{mint('full')}@127.0.0.1:{port}/demo/app.git"
        ro_url = f"http://admin:{mint('read')}@127.0.0.1:{port}/demo/app.git"

        git("lfs", "install", "--skip-repo")
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        git("clone", url, "seed", cwd=work)
        seed = os.path.join(work, "seed")
        git("lfs", "track", "*.bin", cwd=seed)
        files = {"a.bin": 3 * 1024 * 1024 + 17, "b.bin": 5 * 1024 * 1024, "empty-ish.bin": 1}
        digests = {}
        for name, size in files.items():
            data = os.urandom(size)
            with open(os.path.join(seed, name), "wb") as fh:
                fh.write(data)
            digests[name] = hashlib.sha256(data).hexdigest()
        with open(os.path.join(seed, "README.md"), "w") as fh:
            fh.write("# lfs check\n")
        git("add", ".gitattributes", "README.md", *files, cwd=seed)
        git("commit", "-m", "add large files", cwd=seed)
        git("branch", "-M", "main", cwd=seed)

        # Evidence that LFS (and not plain git) carries the files.
        ls = git("lfs", "ls-files", cwd=seed).stdout
        check("git lfs ls-files lists the tracked files", all(n in ls for n in files), ls)
        blob = git("cat-file", "-p", "HEAD:a.bin", cwd=seed).stdout
        check("the commit holds an LFS pointer, not the data",
              blob.startswith("version https://git-lfs.github.com/spec/v1\n")
              and f"oid sha256:{digests['a.bin']}" in blob, blob[:120])

        p = git("push", "-u", "origin", "main", cwd=seed, expect_fail=True)
        check("git push (with LFS upload) succeeds", p.returncode == 0,
              (p.stderr or p.stdout)[-400:])
        stored = {os.path.basename(f) for f in glob.glob(os.path.join(data_dir, "lfs", "*", "objects", "*", "*", "*"))}
        check("the server store holds every object by its sha256",
              stored == set(digests.values()), f"stored={sorted(stored)}")
        leftovers = glob.glob(os.path.join(data_dir, "lfs", "*", "tmp", "*"))
        check("no temporary file is left in the store", not leftovers, str(leftovers))

        # A fresh clone downloads the real bytes.
        p = git("clone", url, "copy", cwd=work, expect_fail=True)
        check("git clone (with LFS download) succeeds", p.returncode == 0, (p.stderr or p.stdout)[-400:])
        copy = os.path.join(work, "copy")
        same = all(os.path.exists(os.path.join(copy, n)) and sha_file(os.path.join(copy, n)) == d
                   for n, d in digests.items())
        check("the cloned files are byte-identical (SHA-256)", same)
        ls2 = git("lfs", "ls-files", cwd=copy).stdout
        check("the clone's git lfs ls-files shows them as present (*)",
              all(re.search(r"\* " + re.escape(n), ls2) for n in files), ls2)

        # Read-only token: clone downloads, push is refused.
        p = git("clone", ro_url, "copy_ro", cwd=work, expect_fail=True)
        ro_same = (p.returncode == 0 and sha_file(os.path.join(work, "copy_ro", "a.bin")) == digests["a.bin"])
        check("clone with a read-only token downloads the objects", ro_same, (p.stderr or p.stdout)[-300:])
        ro = os.path.join(work, "copy_ro")
        extra = os.urandom(200_000)
        with open(os.path.join(ro, "c.bin"), "wb") as fh:
            fh.write(extra)
        git("add", "c.bin", cwd=ro)
        git("commit", "-m", "ro attempt", cwd=ro)
        p = git("push", "origin", "main", cwd=ro, expect_fail=True)
        check("push with a read-only token is refused", p.returncode != 0, "push unexpectedly succeeded")

        # Over the per-object limit: the push must fail.
        big = os.path.join(seed, "huge.bin")
        with open(big, "wb") as fh:
            fh.write(os.urandom(MAX_OBJECT + 1024))
        git("add", "huge.bin", cwd=seed)
        git("commit", "-m", "too big", cwd=seed)
        p = git("push", "origin", "main", cwd=seed, expect_fail=True)
        check("a file over the per-object limit makes the push fail", p.returncode != 0,
              "push unexpectedly succeeded")
        msg = (p.stderr or "") + (p.stdout or "")
        check("the failure names the limit", "larger than" in msg or "limit" in msg, msg[-300:])

        # Credentials from a credential helper instead of the URL (how a
        # user really works): the first request of every step goes out
        # without credentials and is answered 401 before git / git-lfs
        # retry with the stored ones. A ~20 MB file exercises the 401
        # on a PUT whose body is bigger than the 1 MiB the server drains.
        token = re.search(r"okuninushi_[0-9a-f]{64}", url).group(0)
        store = os.path.join(tmp, "cred-store")
        with open(store, "w", newline="\n") as fh:  # a CR would break the store helper
            fh.write(f"http://admin:{token}@127.0.0.1:{port}\n")
        git("config", "--global", "--replace-all", "credential.helper", f"store --file={store.replace(chr(92), '/')}")
        plain_url = f"http://127.0.0.1:{port}/demo/app.git"
        trace_env = dict(genv)
        trace_env["GIT_TRACE"] = "1"
        git("clone", plain_url, "askpass", cwd=work)
        ap = os.path.join(work, "askpass")
        big20 = os.urandom(20 * 1024 * 1024)
        with open(os.path.join(ap, "mozc-like.bin"), "wb") as fh:
            fh.write(big20)
        git("add", "mozc-like.bin", cwd=ap)
        git("commit", "-m", "20MB via credential helper", cwd=ap)
        p = run_tree(["git", "push", "origin", "main"], ap, trace_env)
        check("push of a 20 MB file with credentials from a helper (no token in the URL) succeeds",
              p.returncode == 0, (p.stderr or "")[-300:].replace(token, "***"))
        locks = [ln for ln in (p.stderr or "").splitlines() if "locks" in ln]
        # Only the fact (and the status codes) is reported, never the log itself.
        codes = sorted({m for ln in locks for m in re.findall(r"\b(?:HTTP:?\s*|status[ =:]+)(\d{3})\b", ln)})
        print(f"info: locks lines in the push trace: {len(locks)}, status codes seen: {codes}")
        stored20 = hashlib.sha256(big20).hexdigest()
        check("the 20 MB object is in the server store",
              bool(glob.glob(os.path.join(data_dir, "lfs", "*", "objects", "*", "*", stored20))))
        p = git("clone", plain_url, "askpass_clone", cwd=work, expect_fail=True)
        same20 = (p.returncode == 0
                  and sha_file(os.path.join(work, "askpass_clone", "mozc-like.bin")) == stored20)
        check("clone with a credential helper downloads the 20 MB file (SHA-256 equal)", same20,
              (p.stderr or "")[-300:].replace(token, "***"))

        stop_server(server)
        server = None
    finally:
        stop_server(server)
        if keep:
            print(f"kept test directory: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)

    failed = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
    for name, _, detail in failed:
        print(f"  FAILED: {name} {detail}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
