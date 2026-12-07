#!/usr/bin/env python3
"""Installer suite: tests/installer_check.py.

Exercises install.sh in a sandbox where every privileged or
system-level command (systemctl, useradd, ufw, sshd, visudo, curl,
tailscale, runuser, ...) is a PATH stub that records its calls and
simulates just enough behaviour (unit active flags, user existence,
other-user readability via permission bits). No systemd and no root
are required.

Checks:
  * --print-commands prints the manual procedure,
  * --dry-run changes nothing at all,
  * a sandbox install completes (units, env, layout modes, tokens in
    mode-600 files only, SSH git files, ufw record),
  * a second install run produces no differences (idempotency),
  * the env file seeds OKUNINUSHI_TIMEZONE from the machine's
    zone (timedatectl stub), a re-install keeps an existing
    value instead of re-detecting, and an unusable machine
    zone is omitted entirely,
  * update swaps binaries and keeps the .prev copies,
  * uninstall --dry-run changes nothing; uninstall removes what was
    installed and keeps the data,
  * an sshd -t failure during --with-ssh-git removes the placed
    files and aborts,
  * the real binary's create-runner CLI (used by the installer)
    works against a scratch data directory.
"""

from __future__ import annotations

import hashlib
import os
import shutil
import stat
import subprocess
import sys
import tempfile

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
INSTALLER = os.path.join(REPO, "install.sh")

CHECKS = 0
FAILURES: list[str] = []


def check(name: str, ok: bool, detail: str = "") -> None:
    global CHECKS
    CHECKS += 1
    if ok:
        print(f"  ok: {name}")
    else:
        FAILURES.append(name)
        print(f"  FAIL: {name} {detail}")


# ------------------------------------------------------------------ stubs

STUBS = {
    "systemctl": r"""#!/usr/bin/env bash
state="${STUB_STATE:?}/systemctl"; mkdir -p "$state/enabled" "$state/active"
echo "systemctl $*" >> "${STUB_STATE}/calls.log"
cmd="${1:-}"; if [ $# -gt 0 ]; then shift; fi
args=(); for a in "$@"; do case "$a" in --quiet|--now) ;; *) args+=("$a");; esac; done
case "$cmd" in
  daemon-reload|reload) exit 0 ;;
  enable)   for u in ${args[@]+"${args[@]}"}; do touch "$state/enabled/$u"; done; exit 0 ;;
  disable)  for u in ${args[@]+"${args[@]}"}; do rm -f "$state/enabled/$u" "$state/active/$u"; done; exit 0 ;;
  start|restart) for u in ${args[@]+"${args[@]}"}; do touch "$state/active/$u"; done; exit 0 ;;
  stop)     for u in ${args[@]+"${args[@]}"}; do rm -f "$state/active/$u"; done; exit 0 ;;
  is-active)  u="${args[0]:-}"; [ -f "$state/active/$u" ] && exit 0 || exit 3 ;;
  is-enabled) u="${args[0]:-}"; [ -f "$state/enabled/$u" ] && exit 0 || exit 1 ;;
  *) exit 0 ;;
esac
""",
    "useradd": r"""#!/usr/bin/env bash
echo "useradd $*" >> "${STUB_STATE:?}/calls.log"
mkdir -p "$STUB_STATE/users"
for last; do :; done
touch "$STUB_STATE/users/$last"
exit 0
""",
    "userdel": r"""#!/usr/bin/env bash
echo "userdel $*" >> "${STUB_STATE:?}/calls.log"
for last; do :; done
rm -f "${STUB_STATE:?}/users/$last"
exit 0
""",
    "id": r"""#!/usr/bin/env bash
name=""
for a in "$@"; do case "$a" in -*) ;; *) name="$a";; esac; done
if [ -z "$name" ]; then echo 0; exit 0; fi
if [ "$name" = "root" ] || [ -f "${STUB_STATE:?}/users/$name" ]; then
  echo "uid=999($name)"; exit 0
fi
exit 1
""",
    "chown": "#!/usr/bin/env bash\necho \"chown $*\" >> \"${STUB_STATE:?}/calls.log\"\nexit 0\n",
    "chgrp": "#!/usr/bin/env bash\nexit 0\n",
    "ufw": "#!/usr/bin/env bash\necho \"ufw $*\" >> \"${STUB_STATE:?}/calls.log\"\necho \"$*\" >> \"${STUB_STATE:?}/ufw.log\"\nexit 0\n",
    "curl": r"""#!/usr/bin/env bash
url=""; want_code=0
for a in "$@"; do
  case "$a" in
    http*) url="$a" ;;
    *'%{http_code}'*) want_code=1 ;;
  esac
done
case "$url" in
  */api/v1/ci/pending) printf '{"pending_jobs":0,"by_project":[]}' ;;
  *) if [ "$want_code" = "1" ]; then printf '200'; else printf '<html>login</html>'; fi ;;
esac
exit 0
""",
    "sshd": "#!/usr/bin/env bash\n[ \"${STUB_SSHD_FAIL:-0}\" = \"1\" ] && exit 1\nexit 0\n",
    "visudo": "#!/usr/bin/env bash\nexit 0\n",
    "systemd-analyze": "#!/usr/bin/env bash\nexit 0\n",
    "systemd-run": "#!/usr/bin/env bash\nexit 0\n",
    "tailscale": "#!/usr/bin/env bash\nprintf '{\"Self\":{\"RunSSH\":true}}'\nexit 0\n",
    "timedatectl": r"""#!/usr/bin/env bash
echo "timedatectl $*" >> "${STUB_STATE:?}/calls.log"
if [ "${1:-}" = "show" ]; then printf '%s\n' "${STUB_TIMEZONE:-Asia/Tokyo}"; fi
exit 0
""",
    "ip": "#!/usr/bin/env bash\nexit 0\n",
    "runuser": r"""#!/usr/bin/env bash
# Simulate "can USER read FILE" from permission bits: the file's
# directory must grant other-execute and the file other-read.
while [ $# -gt 0 ]; do
  case "$1" in
    -u) shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
if [ "${1:-}" = "test" ] && [ "${2:-}" = "-r" ]; then
  f="$3"
  dmode="$(stat -c %a "$(dirname "$f")")"
  fmode="$(stat -c %a "$f")"
  dother="${dmode: -1}"; fother="${fmode: -1}"
  if [ $((dother & 1)) -ne 0 ] && [ $((fother & 4)) -ne 0 ]; then exit 0; fi
  exit 1
fi
exec "$@"
""",
}


def write_file(path: str, content: str, mode: int = 0o644) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(content)
    os.chmod(path, mode)


FAKE_OKUNINUSHI = r"""#!/usr/bin/env bash
echo "okuninushi $*" >> "${STUB_STATE:-/tmp}/calls.log"
mkdb() {
  if [ -n "${OKUNINUSHI_DATA_DIR:-}" ]; then
    mkdir -p "$OKUNINUSHI_DATA_DIR"
    [ -f "$OKUNINUSHI_DATA_DIR/okuninushi.db" ] || echo fakedb > "$OKUNINUSHI_DATA_DIR/okuninushi.db"
  fi
}
case "${1:-}" in
  serve) echo serving ;;
  create-runner)
    mkdb
    echo "okuninushi: created CI runner 'x' (id 1)"
    echo "Runner token (shown once):"
    echo "okuninushi-ci_FAKETOKEN123" ;;
  create-ai-user)
    mkdb
    echo "okuninushi: created AI user 'x' (id 2)"
    echo "API token (shown once):"
    echo "okuninushi_FAKEAITOKEN123" ;;
  backup)
    if [ "${2:-}" = "create" ]; then
      d="${OKUNINUSHI_BACKUP_DIR:-.}"; mkdir -p "$d"
      touch "$d/1700000000_0.1.0_okuninushi_backup.tar"
      echo "created backup: fake"
    fi ;;
esac
exit 0
"""

FAKE_OMOIKANE_CLI = r"""#!/usr/bin/env bash
if [ "${2:-}" = "tables" ]; then
  echo "users (2 rows)"
  echo "projects (1 rows)"
  echo "issues (3 rows)"
fi
exit 0
"""


def make_source(base: str, version_tag: str) -> str:
    src = os.path.join(base, "src" + version_tag)
    write_file(os.path.join(src, "bin", "okuninushi"), FAKE_OKUNINUSHI + f"# {version_tag}\n", 0o755)
    write_file(os.path.join(src, "bin", "omoikane-cli"), FAKE_OMOIKANE_CLI, 0o755)
    for b in ("mikazuchi", "mikazuchi-import", "mikazuchi-dumpimport"):
        write_file(os.path.join(src, "bin", b), f"#!/bin/sh\necho fake {b} {version_tag}\n", 0o755)
    write_file(os.path.join(src, "locales", "ja.yml"), "lang: ja\n")
    write_file(os.path.join(src, "locales", "en.yml"), "lang: en\n")
    write_file(os.path.join(src, "themes", "sample-dark", "theme.yml"), "name: sample\n")
    write_file(os.path.join(src, "themes", "sample-dark", "theme.css"), "/* sample */\n")
    write_file(os.path.join(src, "themes", "linear-dark", "theme.yml"), "name: linear\n")
    write_file(os.path.join(src, "themes", "linear-dark", "theme.css"), "/* linear */\n")
    write_file(os.path.join(src, "plugins", "event-logger", "plugin.yml"), "id: event-logger\n")
    write_file(os.path.join(src, "plugins", "event-logger", "handler.py"), "# handler\n")
    write_file(os.path.join(src, "hayatama", "runner.py"), "# fake runner\n")
    write_file(os.path.join(src, "yatagarasu", "worker.py"), "# fake worker\n")
    write_file(os.path.join(src, "yatagarasu", "executors.py"), "# fake executors\n")
    return src


class Sandbox:
    def __init__(self, base: str):
        self.base = base
        self.stubbin = os.path.join(base, "stubbin")
        self.stubstate = os.path.join(base, "stubstate")
        self.root = os.path.join(base, "srv", "okuninushi")
        self.systemd_dir = os.path.join(base, "etc", "systemd", "system")
        self.ssh_dir = os.path.join(base, "etc", "ssh", "sshd_config.d")
        self.sudoers_dir = os.path.join(base, "etc", "sudoers.d")
        self.usr_bin = os.path.join(base, "usr", "local", "bin")
        os.makedirs(self.stubstate, exist_ok=True)
        for name, body in STUBS.items():
            write_file(os.path.join(self.stubbin, name), body, 0o755)

    def env(self, extra: dict | None = None) -> dict:
        env = {
            "PATH": self.stubbin + ":/usr/bin:/bin",
            "HOME": self.base,
            "STUB_STATE": self.stubstate,
            "LC_ALL": "C",
        }
        if extra:
            env.update(extra)
        return env

    def run(self, args: list[str], extra_env: dict | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["bash", INSTALLER] + args,
            env=self.env(extra_env),
            capture_output=True, text=True, timeout=300,
        )

    def common_args(self, source: str) -> list[str]:
        return [
            "--yes", "--allow-nonroot", "--skip-platform-check",
            "--root", self.root,
            "--source-dir", source,
            "--systemd-dir", self.systemd_dir,
            "--ssh-config-dir", self.ssh_dir,
            "--sudoers-dir", self.sudoers_dir,
            "--usr-local-bin-dir", self.usr_bin,
        ]


def snapshot(sb: Sandbox) -> dict:
    out = {}
    for top in (sb.root, sb.systemd_dir, sb.ssh_dir, sb.sudoers_dir, sb.usr_bin):
        if not os.path.exists(top):
            continue
        for dirpath, _dirs, files in os.walk(top):
            for f in files:
                p = os.path.join(dirpath, f)
                rel = os.path.relpath(p, sb.base)
                with open(p, "rb") as fh:
                    out[rel] = (hashlib.sha256(fh.read()).hexdigest(),
                                stat.S_IMODE(os.lstat(p).st_mode))
    return out


def mode(path: str) -> int:
    return stat.S_IMODE(os.stat(path).st_mode)


def read(path: str) -> str:
    with open(path, encoding="utf-8") as fh:
        return fh.read()


# ------------------------------------------------------------------ main

def main() -> int:
    tmp = tempfile.mkdtemp(prefix="installer-check-")
    try:
        sb = Sandbox(os.path.join(tmp, "sb1"))
        src1 = make_source(sb.base, "v1")
        src2 = make_source(sb.base, "v2")
        install_args = sb.common_args(src1) + [
            "--runner-projects", "demo", "--ai-project", "demo",
            "--allow-cidr", "192.168.1.0/24",
            "--with-ssh-git", "--ssh-git-port", "2223",
        ]

        print("== --print-commands ==")
        r = sb.run(["install", "--print-commands", "--with-ssh-git", "--root", sb.root])
        check("print-commands exits 0", r.returncode == 0, r.stderr[-300:])
        check("print-commands shows unit enablement", "systemctl enable" in r.stdout)
        check("print-commands shows runner registration", "create-runner" in r.stdout)
        check("print-commands shows sshd validation", "sshd -t" in r.stdout)
        check("print-commands notes target reuse", "target/" in r.stdout)

        print("== --dry-run changes nothing ==")
        r = sb.run(["install", "--dry-run"] + install_args)
        check("dry-run exits 0", r.returncode == 0, r.stderr[-300:])
        check("dry-run created no install root", not os.path.exists(sb.root))
        check("dry-run created no unit files", not os.path.exists(sb.systemd_dir))
        check("dry-run lists planned actions", "would install" in r.stdout or "would run" in r.stdout)

        print("== install (sandbox) ==")
        r = sb.run(["install"] + install_args)
        out = r.stdout + r.stderr
        check("install exits 0", r.returncode == 0, out[-500:])
        root = sb.root
        check("binary placed", os.path.isfile(os.path.join(root, "app", "bin", "okuninushi")))
        check("locales placed", os.path.isfile(os.path.join(root, "app", "locales", "ja.yml")))
        check("themes placed", os.path.isfile(os.path.join(root, "app", "themes", "sample-dark", "theme.css")))
        check("plugins placed", os.path.isfile(os.path.join(root, "app", "plugins", "event-logger", "plugin.yml")))
        check("runner.py placed", os.path.isfile(os.path.join(root, "hayatama", "runner.py")))
        check("worker.py placed", os.path.isfile(os.path.join(root, "yatagarasu", "worker.py")))
        check("root mode 711", mode(root) == 0o711, oct(mode(root)))
        for d in ("data", "backups", "tmp"):
            check(f"{d} mode 700", mode(os.path.join(root, d)) == 0o700, oct(mode(os.path.join(root, d))))
        env_file = os.path.join(root, "okuninushi.env")
        env_text = read(env_file)
        check("env mode 600", mode(env_file) == 0o600)
        check("env closes registration", "OKUNINUSHI_ALLOW_REGISTRATION=0" in env_text)
        check("env seeds the machine time zone (timedatectl stub)",
              "OKUNINUSHI_TIMEZONE=Asia/Tokyo" in env_text)
        check("env admin bootstrap stripped", "ADMIN_PASSWORD" not in env_text)
        pw_file = os.path.join(root, "initial-admin-password.txt")
        check("admin password file exists, mode 600", os.path.isfile(pw_file) and mode(pw_file) == 0o600)
        pw_value = read(pw_file).strip()
        check("admin password value never printed", pw_value and pw_value not in out)
        check("runner token never printed", "okuninushi-ci_FAKETOKEN123" not in out)
        check("AI token never printed", "okuninushi_FAKEAITOKEN123" not in out)
        unit = read(os.path.join(sb.systemd_dir, "okuninushi.service"))
        check("main unit user", "User=okuninushi" in unit)
        check("main unit hardening", "NoNewPrivileges=true" in unit and "PrivateTmp=true" in unit)
        check("main unit RequiresMountsFor", f"RequiresMountsFor={root}" in unit)
        check("main unit Restart", "Restart=on-failure" in unit)
        runner_unit = read(os.path.join(sb.systemd_dir, "hayatama.service"))
        check("runner unit After main", "After=network-online.target okuninushi.service" in runner_unit)
        timer = read(os.path.join(sb.systemd_dir, "okuninushi-backup.timer"))
        check("backup timer daily", "OnCalendar=" in timer and "03:30" in timer)
        runner_json = read(os.path.join(root, "hayatama", "runner.json"))
        check("runner.json uses token_file", '"token_file"' in runner_json)
        check("runner.json mode 600", mode(os.path.join(root, "hayatama", "runner.json")) == 0o600)
        token_file = os.path.join(root, "hayatama", "token.txt")
        check("runner token file content + mode 600",
              read(token_file).strip() == "okuninushi-ci_FAKETOKEN123" and mode(token_file) == 0o600)
        ai_conf = read(os.path.join(root, "yatagarasu", "config.json"))
        check("AI config carries the token, mode 600",
              "okuninushi_FAKEAITOKEN123" in ai_conf
              and mode(os.path.join(root, "yatagarasu", "config.json")) == 0o600)
        check("state file written", os.path.isfile(os.path.join(root, "installer-state", "state.env")))
        ufw_rules = read(os.path.join(root, "installer-state", "ufw.rules"))
        check("ufw rule recorded for app port", "3300" in ufw_rules)
        check("ufw rule recorded for ssh port", "2223" in ufw_rules)
        dropin = read(os.path.join(sb.ssh_dir, "okuninushi.conf"))
        check("sshd drop-in Match User git", "Match User git" in dropin)
        check("sshd drop-in AKC user", "AuthorizedKeysCommandUser okuninushi" in dropin)
        ports = read(os.path.join(sb.ssh_dir, "00-okuninushi-ports.conf"))
        check("ports drop-in keeps 22 and adds 2223", "Port 22" in ports and "Port 2223" in ports)
        sudoers = read(os.path.join(sb.sudoers_dir, "okuninushi-git"))
        check("sudoers single rule + env_keep", "NOPASSWD:" in sudoers and "SSH_ORIGINAL_COMMAND" in sudoers)
        check("ssh entry scripts placed",
              os.path.isfile(os.path.join(sb.usr_bin, "okuninushi-ssh-shell"))
              and os.path.isfile(os.path.join(sb.usr_bin, "okuninushi-authorized-keys")))
        check("smoke table all passed", "smoke check: all items passed" in out, out[-400:])

        print("== install again (idempotent) ==")
        snap1 = snapshot(sb)
        r = sb.run(["install"] + install_args)
        check("second install exits 0", r.returncode == 0, (r.stdout + r.stderr)[-400:])
        snap2 = snapshot(sb)
        check("second install changes nothing", snap1 == snap2,
              f"diff: {sorted(set(snap1.items()) ^ set(snap2.items()))[:5]}")
        check("second install reports unchanged", "unchanged" in r.stdout)

        print("== env time zone is carried over, not re-detected ==")
        env_path = os.path.join(root, "okuninushi.env")
        edited = read(env_path).replace(
            "OKUNINUSHI_TIMEZONE=Asia/Tokyo", "OKUNINUSHI_TIMEZONE=Europe/Paris")
        assert edited != read(env_path)
        write_file(env_path, edited, 0o600)
        r = sb.run(["install"] + install_args)
        check("third install exits 0", r.returncode == 0, (r.stdout + r.stderr)[-400:])
        env_text = read(env_path)
        check("existing OKUNINUSHI_TIMEZONE wins over re-detection",
              "OKUNINUSHI_TIMEZONE=Europe/Paris" in env_text
              and "OKUNINUSHI_TIMEZONE=Asia/Tokyo" not in env_text)

        print("== update ==")
        r = sb.run(["update"] + sb.common_args(src2))
        out = r.stdout + r.stderr
        check("update exits 0", r.returncode == 0, out[-500:])
        new_bin = read(os.path.join(root, "app", "bin", "okuninushi"))
        check("update swapped the binary", "# v2" in new_bin)
        prev_bin = read(os.path.join(root, "app", "bin", "okuninushi.prev"))
        check("update kept the .prev binary", "# v1" in prev_bin)
        check("update kept locales.prev", os.path.isdir(os.path.join(root, "app", "locales.prev")))
        check("update kept themes.prev", os.path.isdir(os.path.join(root, "app", "themes.prev")))
        check("update reports downtime", "downtime" in out)
        check("update re-checks data mode", "permission check:" in out)

        print("== uninstall --dry-run ==")
        r = sb.run(["uninstall", "--dry-run"] + sb.common_args(src1))
        check("uninstall dry-run exits 0", r.returncode == 0, r.stderr[-300:])
        check("uninstall dry-run kept the units", os.path.isfile(os.path.join(sb.systemd_dir, "okuninushi.service")))

        print("== uninstall ==")
        r = sb.run(["uninstall"] + sb.common_args(src1))
        out = r.stdout + r.stderr
        check("uninstall exits 0", r.returncode == 0, out[-400:])
        check("units removed", not os.path.exists(os.path.join(sb.systemd_dir, "okuninushi.service")))
        check("sshd drop-in removed", not os.path.exists(os.path.join(sb.ssh_dir, "okuninushi.conf")))
        check("sudoers removed", not os.path.exists(os.path.join(sb.sudoers_dir, "okuninushi-git")))
        check("entry script removed", not os.path.exists(os.path.join(sb.usr_bin, "okuninushi-ssh-shell")))
        check("app files removed", not os.path.exists(os.path.join(root, "app")))
        check("data kept after uninstall",
              os.path.isfile(os.path.join(root, "data", "okuninushi.db")))
        check("backups kept after uninstall", os.path.isdir(os.path.join(root, "backups")))

        print("== --with-ssh-git with a failing sshd -t ==")
        sb2 = Sandbox(os.path.join(tmp, "sb2"))
        src = make_source(sb2.base, "v1")
        args2 = sb2.common_args(src) + ["--runner-projects", "demo", "--with-ssh-git"]
        r = sb2.run(["install"] + args2, {"STUB_SSHD_FAIL": "1"})
        check("install aborts when sshd -t fails", r.returncode != 0)
        check("sshd drop-in removed again", not os.path.exists(os.path.join(sb2.ssh_dir, "okuninushi.conf")))
        check("sudoers removed again", not os.path.exists(os.path.join(sb2.sudoers_dir, "okuninushi-git")))
        check("entry script removed again", not os.path.exists(os.path.join(sb2.usr_bin, "okuninushi-ssh-shell")))

        print("== unusable machine time zone is not written ==")
        sb3 = Sandbox(os.path.join(tmp, "sb3"))
        src3 = make_source(sb3.base, "v1")
        args3 = sb3.common_args(src3) + [
            "--runner-projects", "demo", "--ai-project", "demo",
        ]
        r = sb3.run(["install"] + args3, {"STUB_TIMEZONE": "Bad Zone!"})
        check("install exits 0 with an unusable time zone",
              r.returncode == 0, (r.stdout + r.stderr)[-400:])
        env3 = read(os.path.join(sb3.root, "okuninushi.env"))
        check("no OKUNINUSHI_TIMEZONE line for an unusable value",
              "OKUNINUSHI_TIMEZONE=" not in env3)

        print("== real create-runner CLI ==")
        real_bin = os.path.join(REPO, "target", "release", "okuninushi")
        check("real binary exists (built by run_all)", os.path.isfile(real_bin))
        if os.path.isfile(real_bin):
            data_dir = os.path.join(tmp, "real-data")
            env = dict(os.environ, OKUNINUSHI_DATA_DIR=data_dir)
            r = subprocess.run([real_bin, "create-admin", "admin", "password-123"],
                               env=env, capture_output=True, text=True, timeout=60)
            check("create-admin works", r.returncode == 0, r.stderr[-200:])
            r = subprocess.run([real_bin, "create-runner", "r1", "--project", "nope"],
                               env=env, capture_output=True, text=True, timeout=60)
            check("create-runner rejects an unknown project", r.returncode != 0)
            r = subprocess.run([real_bin, "create-runner", "r1"],
                               env=env, capture_output=True, text=True, timeout=60)
            last = [ln for ln in r.stdout.splitlines() if ln.strip()][-1] if r.stdout.strip() else ""
            check("create-runner prints a token once", r.returncode == 0 and last.startswith("okuninushi-ci_"),
                  (r.stdout + r.stderr)[-300:])
            r = subprocess.run([real_bin, "create-runner", "r1"],
                               env=env, capture_output=True, text=True, timeout=60)
            check("create-runner rejects a duplicate name", r.returncode != 0)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    print(f"{CHECKS - len(FAILURES)}/{CHECKS} checks passed")
    if FAILURES:
        print("FAILURES:", ", ".join(FAILURES))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
