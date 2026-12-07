#!/usr/bin/env bash
# install.sh — Okuninushi installer / updater / uninstaller.
#
# One script for a fresh Debian-family + systemd host:
#
#   ./install.sh install   [--source-dir DIR | --build] [options]
#   ./install.sh update    [--source-dir DIR | --build] [options]
#   ./install.sh uninstall [--purge-data] [--remove-users] [options]
#
# Common options:
#   --dry-run         show what would change (with diffs); change nothing
#   --yes             do not ask for confirmation
#   --print-commands  print the minimal manual procedure and exit
#   --root DIR        install root (default: /srv/okuninushi)
#
# Design rules (docs/install.md has the full manual):
#   * Idempotent: a file whose content, mode and owner already match
#     is left untouched ("unchanged"); a differing existing file is
#     copied to <root>/install-backup/<timestamp>/ before replacement.
#   * Secrets (the initial admin password, runner / AI tokens) are
#     never printed and never logged; they live only in mode-600
#     files.
#   * sshd / sudoers changes (--with-ssh-git) are validated with
#     visudo -c (before placement) and sshd -t (after placement;
#     on failure everything placed for SSH git is removed again).
#     sshd is only ever reloaded, never restarted, and no existing
#     Port / authentication setting is rewritten.
#   * Every external command is resolved through PATH and every
#     system directory can be redirected (--systemd-dir,
#     --ssh-config-dir, --sudoers-dir, --usr-local-bin-dir), so the
#     whole flow can be exercised in a sandbox with stub commands
#     (tests/installer_check.py does exactly that).
#
# update.sh (the test-instance updater) is a separate tool and is
# not used or modified by this script.

set -u
set -o pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

# ------------------------------------------------------------------ defaults

SUBCOMMAND=""
ROOT="/srv/okuninushi"
SOURCE_DIR=""
DO_BUILD=0
DRY_RUN=0
ASSUME_YES=0
PRINT_COMMANDS=0
ALLOW_NONROOT=0
SKIP_PLATFORM_CHECK=0

BIND_HOST="0.0.0.0"
PORT=3300
ADMIN_USER="admin"
ADMIN_PASSWORD=""
ADMIN_PASSWORD_GIVEN=0
RUNNER_NAME="local-runner"
RUNNER_PROJECTS=""          # comma-separated project keys; "" = ask / unset
RUNNER_PROJECTS_GIVEN=0
AI_USER="aibot"
AI_PROJECT=""
NO_CI=0
NO_AI=0
WITH_SSH_GIT=0
SSH_GIT_PORT=""             # extra sshd port to add ("" = do not add)
ALLOW_CIDRS=""              # comma-separated LAN CIDRs for ufw
BACKUP_MODE="stop"          # stop | hot
BACKUP_GENERATIONS=7
BACKUP_TIME="03:30"
BUILD_MEMORY_MAX="2G"
BUILD_CPU_QUOTA="80%"
BUILD_NICE=10
BUILD_JOBS=""
FORCE_PENDING=0             # update: continue even if jobs are pending

SYSTEMD_DIR="${OKUNINUSHI_INSTALLER_SYSTEMD_DIR:-/etc/systemd/system}"
SSH_CONFIG_DIR="${OKUNINUSHI_INSTALLER_SSH_DIR:-/etc/ssh/sshd_config.d}"
SUDOERS_DIR="${OKUNINUSHI_INSTALLER_SUDOERS_DIR:-/etc/sudoers.d}"
USR_LOCAL_BIN="${OKUNINUSHI_INSTALLER_USR_BIN:-/usr/local/bin}"
SSH_SERVICE="ssh"

PURGE_DATA=0
REMOVE_USERS=0

BINARIES="okuninushi omoikane-cli mikazuchi mikazuchi-import mikazuchi-dumpimport"

TS="$(date +%Y%m%d-%H%M%S)"

# ------------------------------------------------------------------ small helpers

info() { printf '%s\n' "$*"; }
warn() { printf 'WARNING: %s\n' "$*" >&2; }
die()  { printf 'ERROR: %s\n' "$*" >&2; exit 1; }

# run_mut CMD... — run a mutating command, or only print it in dry-run.
run_mut() {
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '[dry-run] would run: %s\n' "$*"
        return 0
    fi
    printf '+ %s\n' "$*"
    "$@"
}

# confirm TEXT — ask unless --yes / --dry-run. Returns non-zero on "no".
confirm() {
    [ "$ASSUME_YES" -eq 1 ] && return 0
    [ "$DRY_RUN" -eq 1 ] && return 0
    local reply=""
    printf '%s [y/N] ' "$1"
    if [ -r /dev/tty ]; then
        read -r reply </dev/tty || reply=""
    else
        read -r reply || reply=""
    fi
    case "$reply" in
        y|Y|yes|YES) return 0 ;;
        *) return 1 ;;
    esac
}

# ask_value PROMPT — read one line (interactive only); echoes the value.
ask_value() {
    local reply=""
    if [ -r /dev/tty ]; then
        printf '%s' "$1" >/dev/tty
        read -r reply </dev/tty || reply=""
    fi
    printf '%s' "$reply"
}

mode_of() { stat -c %a "$1" 2>/dev/null || echo ""; }
owner_of() { stat -c %U "$1" 2>/dev/null || echo ""; }

# backup_existing DST — copy an existing file into the install backup
# area before it is replaced. No-op for new files / dry-run.
BACKUP_DIR_DONE=""
backup_existing() {
    local dst="$1"
    [ -e "$dst" ] || return 0
    [ "$DRY_RUN" -eq 1 ] && return 0
    local bdir="$ROOT/install-backup/$TS"
    if [ -z "$BACKUP_DIR_DONE" ]; then
        mkdir -p "$bdir"
        chmod 700 "$ROOT/install-backup" "$bdir" 2>/dev/null || true
        BACKUP_DIR_DONE=1
    fi
    local rel="${dst#/}"
    mkdir -p "$bdir/$(dirname "$rel")"
    cp -a "$dst" "$bdir/$rel"
}

# place_file SRC DST MODE OWNER — install one file idempotently.
place_file() {
    local src="$1" dst="$2" mode="$3" owner="$4"
    if [ -f "$dst" ] && cmp -s "$src" "$dst" && [ "$(mode_of "$dst")" = "$mode" ]; then
        info "unchanged: $dst"
        return 0
    fi
    if [ "$DRY_RUN" -eq 1 ]; then
        info "[dry-run] would install: $dst (mode $mode, owner $owner)"
        if [ -f "$dst" ]; then
            if grep -Iq . "$dst" 2>/dev/null && grep -Iq . "$src" 2>/dev/null; then
                diff -u "$dst" "$src" | head -n 60 || true
            else
                info "[dry-run]   (binary or new content differs)"
            fi
        fi
        return 0
    fi
    backup_existing "$dst"
    mkdir -p "$(dirname "$dst")"
    cp "$src" "$dst"
    chmod "$mode" "$dst"
    if [ -n "$owner" ]; then chown "$owner" "$dst" || warn "could not chown $dst to $owner"; fi
    info "installed: $dst"
}

# place_content DST MODE OWNER — like place_file, content from stdin.
place_content() {
    local dst="$1" mode="$2" owner="$3"
    local tmp
    tmp="$(mktemp)"
    cat >"$tmp"
    place_file "$tmp" "$dst" "$mode" "$owner"
    rm -f "$tmp"
}

# place_tree SRCDIR DSTDIR FILEMODE OWNER — copy a whole directory
# tree file by file (so idempotency and backups apply per file).
place_tree() {
    local src="$1" dst="$2" mode="$3" owner="$4"
    [ -d "$src" ] || { warn "source tree missing, skipped: $src"; return 0; }
    local f rel
    ( cd "$src" && find . -type f | sort ) | while IFS= read -r rel; do
        rel="${rel#./}"
        place_file "$src/$rel" "$dst/$rel" "$mode" "$owner"
    done
}

# ensure_dir PATH MODE OWNER
ensure_dir() {
    local path="$1" mode="$2" owner="$3"
    if [ "$DRY_RUN" -eq 1 ]; then
        [ -d "$path" ] || info "[dry-run] would create directory: $path (mode $mode, owner $owner)"
        return 0
    fi
    mkdir -p "$path"
    chmod "$mode" "$path"
    if [ -n "$owner" ]; then chown "$owner" "$path" || warn "could not chown $path to $owner"; fi
}

# ensure_user NAME HOME SHELL — create a system user if missing.
ensure_user() {
    local name="$1" home="$2" shell="$3"
    if id "$name" >/dev/null 2>&1; then
        info "unchanged: user $name already exists"
        return 0
    fi
    run_mut useradd --system --home-dir "$home" --shell "$shell" \
        --no-create-home "$name" \
        || die "useradd failed for $name"
    info "created user: $name"
}

# remove_file PATH — used by uninstall / SSH rollback.
remove_file() {
    local path="$1"
    if [ -e "$path" ] || [ -L "$path" ]; then
        if [ "$DRY_RUN" -eq 1 ]; then
            info "[dry-run] would remove: $path"
        else
            run_mut rm -f "$path" && info "removed: $path"
        fi
    else
        info "unchanged: $path already absent"
    fi
}

usage() {
    sed -n '2,40p' "$0" | sed 's/^# \{0,1\}//'
    cat <<'EOF'

Options (install):
  --source-dir DIR    directory with the distribution files
                      (bin/, locales/, themes/, plugins/, hayatama/,
                      yatagarasu/; a repository checkout also works).
                      Default: the directory of this script.
  --build             build from source instead (cargo, wrapped in
                      systemd-run with resource limits; the existing
                      target/ directory is reused, see docs/install.md)
  --build-memory-max V / --build-cpu-quota V / --build-nice N / --jobs N
  --bind HOST         listen host (default 0.0.0.0)
  --port N            listen port (default 3300)
  --admin-user NAME   first admin login (default admin)
  --admin-password PW first admin password (default: generated; the
                      value is only written to the mode-600 file
                      <root>/initial-admin-password.txt, never shown)
  --runner-name NAME  CI runner name (default local-runner)
  --runner-projects K1,K2
                      projects this runner may claim jobs from.
                      If omitted, you are asked during install; an
                      empty answer means ALL projects (with a warning)
  --ai-user NAME      AI account login (default aibot)
  --ai-project KEY    also add the AI account to this project
  --no-ci             do not install / register the CI runner
  --no-ai             do not install the AI worker
  --with-ssh-git      also configure Git over SSH (git user, sudoers,
                      sshd Match drop-in; validated before use)
  --ssh-git-port N    with Tailscale SSH present, also listen on this
                      sshd port (e.g. 2223; port 22 is always kept)
  --allow-cidr CIDR   LAN CIDR allowed through ufw (repeatable or
                      comma-separated; tailscale0 is always allowed
                      when present). Existing ufw rules are untouched
  --backup-mode stop|hot   daily backup: stop->backup->start (stop,
                      integrity-safe, default) or backup while running
  --backup-generations N   backup archives to keep (default 7)
  --backup-time HH:MM      daily backup time (default 03:30)

Options (update):
  --force             continue even when CI jobs are pending

Options (uninstall):
  --purge-data        also delete data/ and backups/ (counts are
                      shown and confirmation is required)
  --remove-users      also delete the dedicated users (and git)

Testing / portability options:
  --allow-nonroot     do not require root (sandbox tests)
  --skip-platform-check   do not check OS / architecture / systemd
  --systemd-dir DIR, --ssh-config-dir DIR, --sudoers-dir DIR,
  --usr-local-bin-dir DIR   redirect system directories
  --ssh-service NAME  sshd systemd unit name (default ssh)
EOF
}

# ------------------------------------------------------------------ arguments

parse_args() {
    [ $# -ge 1 ] || { usage; exit 2; }
    case "$1" in
        install|update|uninstall) SUBCOMMAND="$1"; shift ;;
        -h|--help|help) usage; exit 0 ;;
        *) echo "unknown subcommand: $1" >&2; usage >&2; exit 2 ;;
    esac
    while [ $# -gt 0 ]; do
        case "$1" in
            --dry-run) DRY_RUN=1 ;;
            --yes|-y) ASSUME_YES=1 ;;
            --print-commands) PRINT_COMMANDS=1 ;;
            --allow-nonroot) ALLOW_NONROOT=1 ;;
            --skip-platform-check) SKIP_PLATFORM_CHECK=1 ;;
            --build) DO_BUILD=1 ;;
            --force) FORCE_PENDING=1 ;;
            --no-ci) NO_CI=1 ;;
            --no-ai) NO_AI=1 ;;
            --with-ssh-git) WITH_SSH_GIT=1 ;;
            --purge-data) PURGE_DATA=1 ;;
            --remove-users) REMOVE_USERS=1 ;;
            --root) ROOT="$2"; shift ;;
            --source-dir) SOURCE_DIR="$2"; shift ;;
            --bind) BIND_HOST="$2"; shift ;;
            --port) PORT="$2"; shift ;;
            --admin-user) ADMIN_USER="$2"; shift ;;
            --admin-password) ADMIN_PASSWORD="$2"; ADMIN_PASSWORD_GIVEN=1; shift ;;
            --runner-name) RUNNER_NAME="$2"; shift ;;
            --runner-projects) RUNNER_PROJECTS="$2"; RUNNER_PROJECTS_GIVEN=1; shift ;;
            --ai-user) AI_USER="$2"; shift ;;
            --ai-project) AI_PROJECT="$2"; shift ;;
            --ssh-git-port) SSH_GIT_PORT="$2"; shift ;;
            --allow-cidr)
                if [ -n "$ALLOW_CIDRS" ]; then ALLOW_CIDRS="$ALLOW_CIDRS,$2"; else ALLOW_CIDRS="$2"; fi
                shift ;;
            --backup-mode) BACKUP_MODE="$2"; shift ;;
            --backup-generations) BACKUP_GENERATIONS="$2"; shift ;;
            --backup-time) BACKUP_TIME="$2"; shift ;;
            --build-memory-max) BUILD_MEMORY_MAX="$2"; shift ;;
            --build-cpu-quota) BUILD_CPU_QUOTA="$2"; shift ;;
            --build-nice) BUILD_NICE="$2"; shift ;;
            --jobs) BUILD_JOBS="$2"; shift ;;
            --systemd-dir) SYSTEMD_DIR="$2"; shift ;;
            --ssh-config-dir) SSH_CONFIG_DIR="$2"; shift ;;
            --sudoers-dir) SUDOERS_DIR="$2"; shift ;;
            --usr-local-bin-dir) USR_LOCAL_BIN="$2"; shift ;;
            --ssh-service) SSH_SERVICE="$2"; shift ;;
            *) echo "unknown option: $1" >&2; exit 2 ;;
        esac
        shift
    done
    case "$BACKUP_MODE" in
        stop|hot) ;;
        *) die "--backup-mode must be 'stop' or 'hot'" ;;
    esac
}

# ------------------------------------------------------------------ paths

APP_DIR="$ROOT/app"
BIN_DIR="$ROOT/app/bin"
DATA_DIR_PATH="$ROOT/data"
BACKUP_DIR_PATH="$ROOT/backups"
TMP_DIR_PATH="$ROOT/tmp"
HAYATAMA_DIR="$ROOT/hayatama"
YATAGARASU_DIR="$ROOT/yatagarasu"
ENV_FILE="$ROOT/okuninushi.env"
STATE_DIR="$ROOT/installer-state"
STATE_FILE="$STATE_DIR/state.env"
ADMIN_PW_FILE="$ROOT/initial-admin-password.txt"
RUNNER_TOKEN_FILE="$HAYATAMA_DIR/token.txt"
UNIT_MAIN="okuninushi.service"
UNIT_RUNNER="hayatama.service"
UNIT_AI="yatagarasu.service"
UNIT_BACKUP="okuninushi-backup.service"
TIMER_BACKUP="okuninushi-backup.timer"

refresh_paths() {
    APP_DIR="$ROOT/app"; BIN_DIR="$ROOT/app/bin"
    DATA_DIR_PATH="$ROOT/data"; BACKUP_DIR_PATH="$ROOT/backups"
    TMP_DIR_PATH="$ROOT/tmp"; HAYATAMA_DIR="$ROOT/hayatama"
    YATAGARASU_DIR="$ROOT/yatagarasu"; ENV_FILE="$ROOT/okuninushi.env"
    STATE_DIR="$ROOT/installer-state"; STATE_FILE="$STATE_DIR/state.env"
    ADMIN_PW_FILE="$ROOT/initial-admin-password.txt"
    RUNNER_TOKEN_FILE="$HAYATAMA_DIR/token.txt"
}

# ------------------------------------------------------------------ state file
# Written by install, read by update / uninstall. Only the keys below
# are honoured; the file is root-owned and mode 600.

save_state() {
    [ "$DRY_RUN" -eq 1 ] && { info "[dry-run] would write installer state: $STATE_FILE"; return 0; }
    mkdir -p "$STATE_DIR"; chmod 700 "$STATE_DIR"
    {
        printf 'ROOT=%s\n' "$ROOT"
        printf 'PORT=%s\n' "$PORT"
        printf 'BIND_HOST=%s\n' "$BIND_HOST"
        printf 'ADMIN_USER=%s\n' "$ADMIN_USER"
        printf 'RUNNER_NAME=%s\n' "$RUNNER_NAME"
        printf 'AI_USER=%s\n' "$AI_USER"
        printf 'NO_CI=%s\n' "$NO_CI"
        printf 'NO_AI=%s\n' "$NO_AI"
        printf 'WITH_SSH_GIT=%s\n' "$WITH_SSH_GIT"
        printf 'SSH_GIT_PORT=%s\n' "$SSH_GIT_PORT"
        printf 'BACKUP_MODE=%s\n' "$BACKUP_MODE"
        printf 'BACKUP_GENERATIONS=%s\n' "$BACKUP_GENERATIONS"
    } >"$STATE_FILE"
    chmod 600 "$STATE_FILE"
}

load_state() {
    [ -f "$STATE_FILE" ] || return 0
    local key val
    while IFS='=' read -r key val; do
        case "$key" in
            ROOT) ROOT="$val" ;;
            PORT) PORT="$val" ;;
            BIND_HOST) BIND_HOST="$val" ;;
            ADMIN_USER) ADMIN_USER="$val" ;;
            RUNNER_NAME) RUNNER_NAME="$val" ;;
            AI_USER) AI_USER="$val" ;;
            NO_CI) NO_CI="$val" ;;
            NO_AI) NO_AI="$val" ;;
            WITH_SSH_GIT) WITH_SSH_GIT="$val" ;;
            SSH_GIT_PORT) SSH_GIT_PORT="$val" ;;
            BACKUP_MODE) BACKUP_MODE="$val" ;;
            BACKUP_GENERATIONS) BACKUP_GENERATIONS="$val" ;;
        esac
    done <"$STATE_FILE"
    refresh_paths
}

# ------------------------------------------------------------------ platform

check_platform() {
    [ "$SKIP_PLATFORM_CHECK" -eq 1 ] && return 0
    local arch
    arch="$(uname -m)"
    case "$arch" in
        aarch64|x86_64) ;;
        *) die "unsupported architecture: $arch (supported: aarch64, x86_64)" ;;
    esac
    if [ -r /etc/os-release ]; then
        local osid
        osid="$(. /etc/os-release 2>/dev/null; echo "${ID:-}")"
        case "$osid" in
            debian|ubuntu|raspbian) ;;
            *) warn "unrecognised OS id '$osid' (expected a Debian-family system); continuing" ;;
        esac
    fi
    command -v systemctl >/dev/null 2>&1 || die "systemctl not found (a systemd system is required)"
}

check_root() {
    if [ "$(id -u)" != "0" ] && [ "$ALLOW_NONROOT" -eq 0 ] && [ "$DRY_RUN" -eq 0 ]; then
        die "this command must run as root (or pass --allow-nonroot for a sandbox test)"
    fi
}

# ------------------------------------------------------------------ sources

# resolve_source_file NAME — echo the path of a distribution binary.
resolve_binary() {
    local name="$1" src="$SOURCE_DIR"
    if [ -x "$src/bin/$name" ]; then echo "$src/bin/$name"; return 0; fi
    if [ -x "$src/target/release/$name" ]; then echo "$src/target/release/$name"; return 0; fi
    if [ -x "$src/mikazuchi/target/release/$name" ]; then echo "$src/mikazuchi/target/release/$name"; return 0; fi
    if [ -x "$src/$name" ]; then echo "$src/$name"; return 0; fi
    return 1
}

build_from_source() {
    local src="$SOURCE_DIR"
    command -v cargo >/dev/null 2>&1 || {
        [ -x "$HOME/.cargo/bin/cargo" ] && export PATH="$HOME/.cargo/bin:$PATH"
    }
    command -v cargo >/dev/null 2>&1 || die "--build needs cargo (install Rust with rustup, minimal profile, as the service user or root)"
    # Reuse the existing target/ directories: with an unchanged
    # Cargo.lock the dependencies are not rebuilt, which keeps a
    # source build on a small machine as short as possible. Never
    # run `cargo clean` here.
    local jobargs=()
    [ -n "$BUILD_JOBS" ] && jobargs=(-j "$BUILD_JOBS")
    info "building from source (target/ is reused; limits: MemoryMax=$BUILD_MEMORY_MAX CPUQuota=$BUILD_CPU_QUOTA Nice=$BUILD_NICE)"
    if [ "$DRY_RUN" -eq 1 ]; then
        info "[dry-run] would run: systemd-run --scope -p MemoryMax=$BUILD_MEMORY_MAX -p CPUQuota=$BUILD_CPU_QUOTA -p Nice=$BUILD_NICE cargo build --release --locked (workspace + mikazuchi)"
        return 0
    fi
    if command -v systemd-run >/dev/null 2>&1; then
        systemd-run --scope -p "MemoryMax=$BUILD_MEMORY_MAX" -p "CPUQuota=$BUILD_CPU_QUOTA" \
            -p "Nice=$BUILD_NICE" --working-directory="$src" \
            cargo build --release --locked "${jobargs[@]}" \
            || die "workspace build failed"
        systemd-run --scope -p "MemoryMax=$BUILD_MEMORY_MAX" -p "CPUQuota=$BUILD_CPU_QUOTA" \
            -p "Nice=$BUILD_NICE" --working-directory="$src/mikazuchi" \
            cargo build --release --locked "${jobargs[@]}" \
            || die "mikazuchi build failed"
    else
        warn "systemd-run not found; building without resource limits"
        ( cd "$src" && nice -n "$BUILD_NICE" cargo build --release --locked "${jobargs[@]}" ) \
            || die "workspace build failed"
        ( cd "$src/mikazuchi" && nice -n "$BUILD_NICE" cargo build --release --locked "${jobargs[@]}" ) \
            || die "mikazuchi build failed"
    fi
}

prepare_sources() {
    [ -n "$SOURCE_DIR" ] || SOURCE_DIR="$SCRIPT_DIR"
    [ -d "$SOURCE_DIR" ] || die "source directory not found: $SOURCE_DIR"
    [ "$DO_BUILD" -eq 1 ] && build_from_source
    local b src
    for b in $BINARIES; do
        src="$(resolve_binary "$b")" || die "distribution binary not found: $b (looked in $SOURCE_DIR/bin, $SOURCE_DIR/target/release, $SOURCE_DIR/mikazuchi/target/release; use --build or --source-dir)"
    done
}

# ------------------------------------------------------------------ generated content

# The machine's own time zone, for the OKUNINUSHI_TIMEZONE seed in
# the env file: `timedatectl` when available, else the
# /etc/localtime symlink target. Only a value made of safe
# characters (letters, digits, '/', '_', '+', '-') is returned;
# anything else yields an empty string and the line is omitted.
detect_machine_timezone() {
    local tz="" target
    if command -v timedatectl >/dev/null 2>&1; then
        tz="$(timedatectl show -p Timezone --value 2>/dev/null | head -n 1 | tr -d '[:space:]')"
    fi
    if [ -z "$tz" ] && [ -L /etc/localtime ]; then
        target="$(readlink /etc/localtime 2>/dev/null || echo "")"
        case "$target" in
            *zoneinfo/*) tz="${target##*zoneinfo/}" ;;
        esac
    fi
    case "$tz" in
        ""|*[!A-Za-z0-9/_+-]*) printf '' ;;
        *) printf '%s' "$tz" ;;
    esac
}

gen_env_file() { # $1 = 1 to include the one-time admin bootstrap lines
    # OKUNINUSHI_TIMEZONE only seeds the site default: the value
    # already in the existing env file wins (an admin may have
    # changed it — regenerating the file must not revert it);
    # otherwise the machine's own zone is detected. At runtime
    # the site setting on /admin/site overrides this anyway.
    local tz_value=""
    if [ -f "$ENV_FILE" ]; then
        tz_value="$(sed -n 's/^OKUNINUSHI_TIMEZONE=//p' "$ENV_FILE" | head -n 1)"
    fi
    case "$tz_value" in
        ""|*[!A-Za-z0-9/_+-]*) tz_value="$(detect_machine_timezone)" ;;
    esac
    cat <<EOF
OKUNINUSHI_BIND=$BIND_HOST:$PORT
OKUNINUSHI_DATA_DIR=$DATA_DIR_PATH
OKUNINUSHI_BACKUP_DIR=$BACKUP_DIR_PATH
OKUNINUSHI_LOCALES_DIR=$ROOT/app/locales
OKUNINUSHI_THEMES_DIR=$ROOT/app/themes
OKUNINUSHI_PLUGINS_DIR=$ROOT/app/plugins
OKUNINUSHI_ALLOW_REGISTRATION=0
EOF
    if [ -n "$tz_value" ]; then
        printf 'OKUNINUSHI_TIMEZONE=%s\n' "$tz_value"
    fi
    if [ "$1" = "1" ]; then
        cat <<EOF
OKUNINUSHI_ADMIN_USER=$ADMIN_USER
OKUNINUSHI_ADMIN_PASSWORD=$ADMIN_PASSWORD
EOF
    fi
}

gen_unit_main() {
    cat <<EOF
[Unit]
Description=Okuninushi (self-hosted Git platform)
After=network-online.target
Wants=network-online.target
RequiresMountsFor=$ROOT

[Service]
Type=simple
User=okuninushi
Group=okuninushi
WorkingDirectory=$ROOT
EnvironmentFile=$ENV_FILE
ExecStart=$BIN_DIR/okuninushi serve
Restart=on-failure
RestartSec=5
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF
}

gen_unit_runner() {
    cat <<EOF
[Unit]
Description=Okuninushi CI runner (hayatama)
After=network-online.target okuninushi.service
Wants=network-online.target
RequiresMountsFor=$ROOT

[Service]
Type=simple
User=hayatama
Group=hayatama
WorkingDirectory=$HAYATAMA_DIR
ExecStart=/usr/bin/python3 $HAYATAMA_DIR/runner.py $HAYATAMA_DIR/runner.json
Restart=on-failure
RestartSec=10
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF
}

gen_unit_ai() {
    cat <<EOF
[Unit]
Description=Okuninushi AI worker (yatagarasu)
After=network-online.target okuninushi.service
Wants=network-online.target
RequiresMountsFor=$ROOT

[Service]
Type=simple
User=yatagarasu
Group=yatagarasu
WorkingDirectory=$YATAGARASU_DIR
ExecStart=/usr/bin/python3 $YATAGARASU_DIR/worker.py --config $YATAGARASU_DIR/config.json
Restart=on-failure
RestartSec=10
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF
}

gen_unit_backup_service() {
    cat <<EOF
[Unit]
Description=Okuninushi daily backup
After=network-online.target
RequiresMountsFor=$ROOT

[Service]
Type=oneshot
ExecStart=$BIN_DIR/okuninushi-backup-run
EOF
}

gen_unit_backup_timer() {
    cat <<EOF
[Unit]
Description=Run the Okuninushi backup every day

[Timer]
OnCalendar=*-*-* $BACKUP_TIME:00
RandomizedDelaySec=300
Persistent=true

[Install]
WantedBy=timers.target
EOF
}

# The daily backup runner. In "stop" mode the main service is stopped
# first (a backup of a live database is only crash-consistent), the
# backup runs, and the service is started again even on failure. In
# "hot" mode the backup is taken with --allow-running. Archives older
# than the newest BACKUP_GENERATIONS are pruned.
gen_backup_run() {
    cat <<EOF
#!/bin/sh
# Generated by install.sh. Daily Okuninushi backup.
set -u
MODE="$BACKUP_MODE"
GENERATIONS="$BACKUP_GENERATIONS"
BIN="$BIN_DIR/okuninushi"
export OKUNINUSHI_DATA_DIR="$DATA_DIR_PATH"
export OKUNINUSHI_BACKUP_DIR="$BACKUP_DIR_PATH"
if [ "\$MODE" = "stop" ]; then
    systemctl stop okuninushi.service
    trap 'systemctl start okuninushi.service' EXIT INT TERM
    "\$BIN" backup create
else
    "\$BIN" backup create --allow-running
fi
ls -1t "$BACKUP_DIR_PATH"/*_okuninushi_backup.tar 2>/dev/null \\
    | tail -n +\$((GENERATIONS + 1)) | while IFS= read -r old; do
        rm -f "\$old"
    done
EOF
}

gen_runner_json() {
    cat <<EOF
{
  "api_base": "http://127.0.0.1:$PORT",
  "name": "$RUNNER_NAME",
  "token_file": "$RUNNER_TOKEN_FILE",
  "token": null,
  "shell": ["/bin/sh", "-c"],
  "prelude": "",
  "pass_env": [],
  "work_dir": "$HAYATAMA_DIR/work",
  "poll_interval_secs": 5,
  "concurrency": 1,
  "local_repos_dir": null,
  "keep_failed_workdir": false
}
EOF
}

gen_ai_config() { # $1 = token
    cat <<EOF
{
  "api_base": "http://127.0.0.1:$PORT",
  "executor": {"type": "demo"},
  "git_user_email": "$AI_USER@okuninushi.local",
  "git_user_name": "$AI_USER",
  "max_commits_per_issue": 20,
  "poll_interval_secs": 60,
  "statuses": {"todo": "新規", "in_progress": "進行中", "review": "レビュー中"},
  "targets": [],
  "token": "$1",
  "user_login": "$AI_USER",
  "work_dir": "$YATAGARASU_DIR/work"
}
EOF
}

# ------------------------------------------------------------------ systemd helpers

# verify_unit_content NAME — systemd-analyze verify on a temp copy,
# before the real unit is placed. Best effort: a missing
# systemd-analyze only warns.
verify_unit_content() {
    local name="$1" tmpdir tmpfile
    command -v systemd-analyze >/dev/null 2>&1 || { warn "systemd-analyze not found; skipping unit verification"; return 0; }
    tmpdir="$(mktemp -d)"
    tmpfile="$tmpdir/$name"
    cat >"$tmpfile"
    if [ "$DRY_RUN" -eq 1 ]; then
        info "[dry-run] would verify unit with: systemd-analyze verify $name"
        rm -rf "$tmpdir"; return 0
    fi
    if ! systemd-analyze verify "$tmpfile" 2>&1; then
        rm -rf "$tmpdir"
        die "systemd-analyze verify failed for $name; unit was not placed"
    fi
    rm -rf "$tmpdir"
}

place_unit() { # NAME GENERATOR_FN
    local name="$1" gen="$2" tmp
    tmp="$(mktemp)"
    "$gen" >"$tmp"
    "$gen" | verify_unit_content "$name"
    place_file "$tmp" "$SYSTEMD_DIR/$name" 644 root
    rm -f "$tmp"
}

systemctl_mut() { run_mut systemctl "$@"; }

wait_for_login() {
    local i code
    for i in $(seq 1 30); do
        code="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/login" 2>/dev/null || echo "")"
        [ "$code" = "200" ] && return 0
        sleep 1
    done
    return 1
}

# ------------------------------------------------------------------ ufw
# Only rules this installer adds are ever touched, and they are
# recorded in $STATE_DIR/ufw.rules (one "ufw delete ..." argument set
# per line) so uninstall can remove exactly those.

ufw_state_file() { echo "$STATE_DIR/ufw.rules"; }

ufw_add_rule() { # description, ufw-args...
    local desc="$1"; shift
    local rule="$*"
    if ! command -v ufw >/dev/null 2>&1; then
        info "ufw not present; skipping firewall rule ($desc)"
        return 0
    fi
    local state; state="$(ufw_state_file)"
    if [ -f "$state" ] && grep -qxF "$rule" "$state"; then
        info "unchanged: ufw rule already added by this installer ($desc)"
        return 0
    fi
    run_mut ufw "$@" || { warn "ufw rule failed ($desc); continuing without it"; return 0; }
    if [ "$DRY_RUN" -eq 0 ]; then
        mkdir -p "$STATE_DIR"; chmod 700 "$STATE_DIR"
        printf '%s\n' "$rule" >>"$state"; chmod 600 "$state"
    fi
    info "ufw: added rule ($desc)"
}

ufw_apply() {
    command -v ufw >/dev/null 2>&1 || { info "ufw not present; no firewall changes"; return 0; }
    local cidr
    if [ -n "$ALLOW_CIDRS" ]; then
        local oldifs="$IFS"; IFS=','
        for cidr in $ALLOW_CIDRS; do
            IFS="$oldifs"
            [ -n "$cidr" ] || continue
            ufw_add_rule "app port $PORT from $cidr" \
                allow from "$cidr" to any port "$PORT" proto tcp comment okuninushi
            if [ -n "$SSH_GIT_PORT" ]; then
                ufw_add_rule "ssh-git port $SSH_GIT_PORT from $cidr" \
                    allow from "$cidr" to any port "$SSH_GIT_PORT" proto tcp comment okuninushi-ssh
            fi
            IFS=','
        done
        IFS="$oldifs"
    else
        warn "no --allow-cidr given: no LAN firewall opening was added for port $PORT"
    fi
    if ip link show tailscale0 >/dev/null 2>&1 || command -v tailscale >/dev/null 2>&1; then
        ufw_add_rule "app port $PORT on tailscale0" \
            allow in on tailscale0 to any port "$PORT" proto tcp comment okuninushi
        if [ -n "$SSH_GIT_PORT" ]; then
            ufw_add_rule "ssh-git port $SSH_GIT_PORT on tailscale0" \
                allow in on tailscale0 to any port "$SSH_GIT_PORT" proto tcp comment okuninushi-ssh
        fi
    fi
}

ufw_remove_recorded() {
    local state; state="$(ufw_state_file)"
    [ -f "$state" ] || { info "no recorded ufw rules to remove"; return 0; }
    command -v ufw >/dev/null 2>&1 || { info "ufw not present; recorded rules left as-is"; return 0; }
    local rule
    while IFS= read -r rule; do
        [ -n "$rule" ] || continue
        # Recorded lines are the arguments of the original "ufw allow
        # ..." call; deletion is the same call with "delete" first.
        # shellcheck disable=SC2086
        run_mut ufw delete $rule || warn "could not delete ufw rule: $rule"
    done <"$state"
    [ "$DRY_RUN" -eq 0 ] && rm -f "$state"
    info "removed the ufw rules this installer had added"
}

# ------------------------------------------------------------------ Tailscale SSH

tailscale_ssh_active() {
    command -v tailscale >/dev/null 2>&1 || return 1
    tailscale status --json 2>/dev/null | grep -q '"RunSSH"[[:space:]]*:[[:space:]]*true'
}

# ------------------------------------------------------------------ SSH git (--with-ssh-git)

SSH_SHELL_PATH="$USR_LOCAL_BIN/okuninushi-ssh-shell"
SSH_AKC_PATH="$USR_LOCAL_BIN/okuninushi-authorized-keys"
SSH_DROPIN="$SSH_CONFIG_DIR/okuninushi.conf"
SSH_PORTS_DROPIN="$SSH_CONFIG_DIR/00-okuninushi-ports.conf"
SSH_SUDOERS="$SUDOERS_DIR/okuninushi-git"

refresh_ssh_paths() {
    SSH_SHELL_PATH="$USR_LOCAL_BIN/okuninushi-ssh-shell"
    SSH_AKC_PATH="$USR_LOCAL_BIN/okuninushi-authorized-keys"
    SSH_DROPIN="$SSH_CONFIG_DIR/okuninushi.conf"
    SSH_PORTS_DROPIN="$SSH_CONFIG_DIR/00-okuninushi-ports.conf"
    SSH_SUDOERS="$SUDOERS_DIR/okuninushi-git"
}

gen_ssh_shell() {
    cat <<EOF
#!/bin/sh
# Okuninushi Git-over-SSH entry point (generated by install.sh).
# sshd runs this as the okuninushi user via sudo from the git
# account; it only ever forwards to "okuninushi ssh-shell".
export OKUNINUSHI_DATA_DIR="$DATA_DIR_PATH"
export OKUNINUSHI_LOCALES_DIR="$ROOT/app/locales"
export OKUNINUSHI_THEMES_DIR="$ROOT/app/themes"
export OKUNINUSHI_PLUGINS_DIR="$ROOT/app/plugins"
exec "$BIN_DIR/okuninushi" ssh-shell "\$@"
EOF
}

gen_ssh_akc() {
    cat <<EOF
#!/bin/sh
# Okuninushi AuthorizedKeysCommand helper (generated by install.sh).
# Runs as the okuninushi user (AuthorizedKeysCommandUser), prints the
# registered keys from the database, and rewrites the forced command
# of every key to the fixed sudo entry point.
export OKUNINUSHI_DATA_DIR="$DATA_DIR_PATH"
"$BIN_DIR/okuninushi" ssh-authorized-keys \\
    | sed 's|^command="[^"]* ssh-shell |command="sudo -u okuninushi $SSH_SHELL_PATH |'
EOF
}

gen_ssh_sudoers() {
    cat <<EOF
Defaults:git env_keep += "SSH_ORIGINAL_COMMAND", !use_pty
git ALL=(okuninushi) NOPASSWD: $SSH_SHELL_PATH
EOF
}

gen_ssh_dropin() {
    cat <<EOF
Match User git
    AuthorizedKeysCommand $SSH_AKC_PATH
    AuthorizedKeysCommandUser okuninushi
    AuthorizedKeysFile none
    PasswordAuthentication no
    PubkeyAuthentication yes
    PermitTTY no
    DisableForwarding yes
EOF
}

gen_ssh_ports_dropin() {
    cat <<EOF
# Added by install.sh: Tailscale SSH owns port 22 on the Tailscale
# address, so Git over SSH also listens on the extra port below.
# Port 22 is always kept — removing it would lock out administration.
Port 22
Port $SSH_GIT_PORT
EOF
}

# Remove everything --with-ssh-git placed (used on validation failure
# and by uninstall).
ssh_git_remove_files() {
    remove_file "$SSH_DROPIN"
    remove_file "$SSH_PORTS_DROPIN"
    remove_file "$SSH_SUDOERS"
    remove_file "$SSH_SHELL_PATH"
    remove_file "$SSH_AKC_PATH"
}

install_ssh_git() {
    info "== Git over SSH (--with-ssh-git) =="
    ensure_user git /var/lib/okuninushi-git /bin/sh
    if [ "$DRY_RUN" -eq 0 ]; then
        # The git account's home is root-owned and not writable by git.
        mkdir -p /var/lib/okuninushi-git 2>/dev/null || true
        chown root:root /var/lib/okuninushi-git 2>/dev/null || true
        chmod 755 /var/lib/okuninushi-git 2>/dev/null || true
    fi

    # Decide the extra port before touching sshd.
    if tailscale_ssh_active; then
        warn "Tailscale SSH is active on this host: Git over SSH will NOT reach sshd on port 22 via the Tailscale address"
        if [ -z "$SSH_GIT_PORT" ] && [ "$ASSUME_YES" -eq 0 ] && [ "$DRY_RUN" -eq 0 ]; then
            local answer
            answer="$(ask_value 'Add an extra sshd port for Git over SSH? [2223] (empty = 2223, "no" = skip): ')"
            case "$answer" in
                no|NO) SSH_GIT_PORT="" ;;
                "") SSH_GIT_PORT=2223 ;;
                *) SSH_GIT_PORT="$answer" ;;
            esac
        elif [ -z "$SSH_GIT_PORT" ]; then
            warn "no --ssh-git-port given: keeping sshd on port 22 only; add e.g. --ssh-git-port 2223 if Git over SSH must work over Tailscale"
        fi
        [ -n "$SSH_GIT_PORT" ] && info "an extra sshd port $SSH_GIT_PORT will be added (port 22 is kept)"
    fi

    # 1. sudoers: validate the NEW file before placing it.
    local tmp; tmp="$(mktemp)"
    gen_ssh_sudoers >"$tmp"
    if [ "$DRY_RUN" -eq 0 ]; then
        if command -v visudo >/dev/null 2>&1; then
            visudo -c -f "$tmp" >/dev/null || { rm -f "$tmp"; die "visudo rejected the new sudoers file; nothing was placed"; }
        else
            warn "visudo not found; placing the sudoers file without validation"
        fi
    fi
    place_file "$tmp" "$SSH_SUDOERS" 440 root
    rm -f "$tmp"

    # 2. Fixed entry point + AuthorizedKeysCommand helper (root-owned).
    gen_ssh_shell | place_content "$SSH_SHELL_PATH" 755 root
    gen_ssh_akc | place_content "$SSH_AKC_PATH" 755 root

    # 3. sshd drop-ins.
    gen_ssh_dropin | place_content "$SSH_DROPIN" 644 root
    if [ -n "$SSH_GIT_PORT" ]; then
        gen_ssh_ports_dropin | place_content "$SSH_PORTS_DROPIN" 644 root
    fi

    # 4. Validate the whole sshd configuration; on failure remove
    #    everything placed above and abort. Reload only, never restart.
    if [ "$DRY_RUN" -eq 0 ]; then
        if command -v sshd >/dev/null 2>&1; then
            if ! sshd -t; then
                warn "sshd -t failed; removing the SSH git configuration again"
                ssh_git_remove_files
                sshd -t 2>/dev/null || warn "sshd -t still fails without the installer files; check the pre-existing configuration"
                die "sshd configuration invalid; SSH git setup was rolled back"
            fi
        else
            warn "sshd binary not found; skipping sshd -t validation"
        fi
        run_mut systemctl reload "$SSH_SERVICE" || warn "could not reload $SSH_SERVICE"
    else
        info "[dry-run] would run: sshd -t && systemctl reload $SSH_SERVICE"
    fi
}

# ------------------------------------------------------------------ smoke check

SMOKE_FAILURES=0
smoke_row() { # name, ok(0/1), detail
    if [ "$2" -eq 0 ]; then
        printf '| %-46s | PASS | %s\n' "$1" "$3"
    else
        printf '| %-46s | FAIL | %s\n' "$1" "$3"
        SMOKE_FAILURES=$((SMOKE_FAILURES + 1))
    fi
}

# run_as_user USER CMD... — run a command as another user for the
# readability checks (runuser preferred, sudo as fallback).
run_as_user() {
    local user="$1"; shift
    if command -v runuser >/dev/null 2>&1; then
        runuser -u "$user" -- "$@"
    elif command -v sudo >/dev/null 2>&1; then
        sudo -u "$user" "$@"
    else
        return 127
    fi
}

run_smoke() {
    info "== smoke check =="
    SMOKE_FAILURES=0
    local code
    code="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/login" 2>/dev/null || echo "")"
    [ "$code" = "200" ]; smoke_row "GET /login returns 200" $? "got: ${code:-no response}"
    local unit
    for unit in "$UNIT_MAIN" "$UNIT_RUNNER" "$UNIT_AI"; do
        case "$unit" in
            "$UNIT_RUNNER") [ "$NO_CI" -eq 1 ] && continue ;;
            "$UNIT_AI") [ "$NO_AI" -eq 1 ] && continue ;;
        esac
        systemctl is-active --quiet "$unit" 2>/dev/null
        smoke_row "unit $unit is active" $? ""
    done
    local dmode
    dmode="$(mode_of "$DATA_DIR_PATH")"
    [ "$dmode" = "700" ]; smoke_row "data directory mode is 700" $? "got: ${dmode:-missing}"
    if [ -f "$DATA_DIR_PATH/okuninushi.db" ]; then
        if run_as_user hayatama test -r "$DATA_DIR_PATH/okuninushi.db" 2>/dev/null; then
            smoke_row "runner user cannot read the database" 1 "hayatama CAN read it — check the 700 permissions"
        else
            smoke_row "runner user cannot read the database" 0 ""
        fi
    else
        smoke_row "runner user cannot read the database" 0 "database file not present yet; skipped"
    fi
    if [ "$SMOKE_FAILURES" -gt 0 ]; then
        warn "smoke check: $SMOKE_FAILURES item(s) failed"
        return 1
    fi
    info "smoke check: all items passed"
    return 0
}

# ------------------------------------------------------------------ registration
# CLI output (the token) is captured into a mode-600 temp file and
# never reaches this script's stdout or any log.

# capture_token OUTFILE CMD... — run CMD, keep its last output line
# (the one-time token) in OUTFILE (600). Returns non-zero on failure.
capture_token() {
    local out="$1"; shift
    local raw="$TMP_DIR_PATH/.cli-out.$$"
    mkdir -p "$TMP_DIR_PATH"; chmod 700 "$TMP_DIR_PATH" 2>/dev/null || true
    if ! OKUNINUSHI_DATA_DIR="$DATA_DIR_PATH" OKUNINUSHI_LOCALES_DIR="$ROOT/app/locales" \
            OKUNINUSHI_THEMES_DIR="$ROOT/app/themes" OKUNINUSHI_PLUGINS_DIR="$ROOT/app/plugins" \
            "$@" >"$raw" 2>"$raw.err"; then
        sed 's/^/cli: /' "$raw.err" >&2 || true
        rm -f "$raw" "$raw.err"
        return 1
    fi
    rm -f "$raw.err"
    # The token is the last non-empty line of the CLI output.
    awk 'NF { line = $0 } END { print line }' "$raw" >"$out"
    rm -f "$raw"
    chmod 600 "$out"
    [ -s "$out" ]
}

register_runner() {
    [ "$NO_CI" -eq 1 ] && return 0
    if [ -f "$RUNNER_TOKEN_FILE" ] && [ -f "$HAYATAMA_DIR/runner.json" ]; then
        info "unchanged: CI runner already registered (token file exists)"
        return 0
    fi
    local args=("$BIN_DIR/okuninushi" create-runner "$RUNNER_NAME" --description "installed by install.sh")
    local key oldifs="$IFS"
    if [ -n "$RUNNER_PROJECTS" ]; then
        IFS=','
        for key in $RUNNER_PROJECTS; do
            [ -n "$key" ] && args+=(--project "$key")
        done
        IFS="$oldifs"
    fi
    local tok_tmp="$TMP_DIR_PATH/.runner-token.$$"
    if ! capture_token "$tok_tmp" "${args[@]}"; then
        if [ -n "$RUNNER_PROJECTS" ]; then
            warn "runner registration with project scope failed (a named project may not exist yet); registering without a scope — set the scope later on /admin/runners or re-run create-runner"
            if ! capture_token "$tok_tmp" "$BIN_DIR/okuninushi" create-runner "$RUNNER_NAME" --description "installed by install.sh"; then
                rm -f "$tok_tmp"; die "runner registration failed"
            fi
            RUNNER_PROJECTS=""
        else
            rm -f "$tok_tmp"; die "runner registration failed"
        fi
    fi
    if [ -n "$RUNNER_PROJECTS" ]; then
        info "CI runner registered; project scope: $RUNNER_PROJECTS"
    else
        warn "CI runner registered WITHOUT a project scope: it may claim jobs from ALL projects. Set --runner-projects or use /admin/runners to restrict it"
    fi
    place_file "$tok_tmp" "$RUNNER_TOKEN_FILE" 600 hayatama
    rm -f "$tok_tmp"
    gen_runner_json | place_content "$HAYATAMA_DIR/runner.json" 600 hayatama
}

register_ai() {
    [ "$NO_AI" -eq 1 ] && return 0
    if [ -f "$YATAGARASU_DIR/config.json" ] && grep -q '"token": "okuninushi_' "$YATAGARASU_DIR/config.json" 2>/dev/null; then
        info "unchanged: AI account already created (worker config exists)"
        return 0
    fi
    local args=("$BIN_DIR/okuninushi" create-ai-user "$AI_USER" "$AI_USER (AI)")
    [ -n "$AI_PROJECT" ] && args+=(--project "$AI_PROJECT")
    local tok_tmp="$TMP_DIR_PATH/.ai-token.$$"
    if ! capture_token "$tok_tmp" "${args[@]}"; then
        if [ -n "$AI_PROJECT" ]; then
            warn "AI account creation with --project $AI_PROJECT failed (the project may not exist yet); creating the account without a membership — without one the API answers 404. Add it later: okuninushi add-project-member $AI_USER <project>"
            if ! capture_token "$tok_tmp" "$BIN_DIR/okuninushi" create-ai-user "$AI_USER" "$AI_USER (AI)"; then
                rm -f "$tok_tmp"; die "AI account creation failed"
            fi
        else
            rm -f "$tok_tmp"; die "AI account creation failed"
        fi
    fi
    if [ -z "$AI_PROJECT" ]; then
        warn "AI account created without a project membership: the API will answer 404 until it is added to a project: okuninushi add-project-member $AI_USER <project>"
    fi
    local token; token="$(cat "$tok_tmp")"
    rm -f "$tok_tmp"
    gen_ai_config "$token" | place_content "$YATAGARASU_DIR/config.json" 600 yatagarasu
    info "AI account created; worker config written (executor is 'demo' and targets are empty — edit $YATAGARASU_DIR/config.json before real use)"
}

# ------------------------------------------------------------------ install

plan_summary_install() {
    cat <<EOF
About to install Okuninushi:
  root:          $ROOT (711; data/backups/tmp inside it are 700)
  listen:        $BIND_HOST:$PORT (registration closed)
  source:        $SOURCE_DIR$( [ "$DO_BUILD" -eq 1 ] && echo ' (with --build)' )
  users:         okuninushi, hayatama, yatagarasu (system, nologin)
  units:         $UNIT_MAIN, $UNIT_RUNNER, $UNIT_AI, $TIMER_BACKUP (daily backup, mode: $BACKUP_MODE)
  CI runner:     $( [ "$NO_CI" -eq 1 ] && echo 'skipped (--no-ci)' || echo "name $RUNNER_NAME, projects: ${RUNNER_PROJECTS:-<all — warning at registration>}" )
  AI worker:     $( [ "$NO_AI" -eq 1 ] && echo 'skipped (--no-ai)' || echo "account $AI_USER${AI_PROJECT:+, project $AI_PROJECT}" )
  SSH git:       $( [ "$WITH_SSH_GIT" -eq 1 ] && echo "yes${SSH_GIT_PORT:+, extra port $SSH_GIT_PORT}" || echo 'no (pass --with-ssh-git)' )
  firewall:      ufw only if present; LAN CIDRs: ${ALLOW_CIDRS:-<none>}, tailscale0 when present
Existing files that differ are backed up to $ROOT/install-backup/$TS/ first.
EOF
}

do_install() {
    check_platform
    prepare_sources

    # The runner's project scope must be asked for at install time
    # Two runners with an empty scope race for every project.
    if [ "$NO_CI" -eq 0 ] && [ "$RUNNER_PROJECTS_GIVEN" -eq 0 ] && [ "$DRY_RUN" -eq 0 ]; then
        if [ "$ASSUME_YES" -eq 0 ]; then
            RUNNER_PROJECTS="$(ask_value "CI runner project scope — comma-separated project keys this runner may claim jobs from (empty = ALL projects): ")"
        fi
        if [ -z "$RUNNER_PROJECTS" ]; then
            warn "runner project scope is empty: this runner may claim jobs from ALL projects and can race runners on other machines"
        fi
    fi
    if [ "$NO_CI" -eq 0 ]; then
        warn "the CI runner executes arbitrary code from repositories it builds; on this same machine it is isolated only by its dedicated user and the 700 data directory"
    fi

    plan_summary_install
    if [ "$DRY_RUN" -eq 0 ]; then
        confirm "Proceed with the install?" || die "aborted by user"
    fi

    # Users and layout.
    ensure_user okuninushi "$ROOT" /usr/sbin/nologin
    [ "$NO_CI" -eq 0 ] && ensure_user hayatama "$HAYATAMA_DIR" /usr/sbin/nologin
    [ "$NO_AI" -eq 0 ] && ensure_user yatagarasu "$YATAGARASU_DIR" /usr/sbin/nologin
    ensure_dir "$ROOT" 711 root
    ensure_dir "$APP_DIR" 755 root
    ensure_dir "$BIN_DIR" 755 root
    ensure_dir "$ROOT/app/locales" 755 root
    ensure_dir "$ROOT/app/themes" 755 root
    ensure_dir "$ROOT/app/plugins" 755 root
    ensure_dir "$DATA_DIR_PATH" 700 okuninushi
    ensure_dir "$BACKUP_DIR_PATH" 700 okuninushi
    ensure_dir "$TMP_DIR_PATH" 700 okuninushi
    [ "$NO_CI" -eq 0 ] && ensure_dir "$HAYATAMA_DIR" 755 hayatama
    [ "$NO_CI" -eq 0 ] && ensure_dir "$HAYATAMA_DIR/work" 755 hayatama
    [ "$NO_AI" -eq 0 ] && ensure_dir "$YATAGARASU_DIR" 755 yatagarasu
    [ "$NO_AI" -eq 0 ] && ensure_dir "$YATAGARASU_DIR/work" 755 yatagarasu

    # Ancestor traversal: the service user must be able to reach the
    # root through every parent directory. A mode-700 home directory
    # above the root otherwise surfaces only later, as a service start
    # failure (CHDIR / Permission denied), after everything is placed.
    local anc anc_mode anc_owner
    anc="$ROOT"
    while [ "$anc" != "/" ]; do
        anc="$(dirname "$anc")"
        anc_mode="$(stat -c '%a' "$anc" 2>/dev/null || echo '')"
        anc_owner="$(stat -c '%U' "$anc" 2>/dev/null || echo '')"
        [ -n "$anc_mode" ] || continue
        [ "$anc_owner" = "okuninushi" ] && continue
        case "${anc_mode: -1}" in
            1|3|5|7) : ;;
            *) warn "parent directory $anc (mode $anc_mode) may block the okuninushi service user from reaching $ROOT: the service needs search (x) permission on every parent directory of the root"
               break ;;
        esac
    done

    # Payload.
    local b src
    for b in $BINARIES; do
        src="$(resolve_binary "$b")"
        place_file "$src" "$BIN_DIR/$b" 755 root
    done
    place_tree "$SOURCE_DIR/locales" "$ROOT/app/locales" 644 root
    place_tree "$SOURCE_DIR/themes" "$ROOT/app/themes" 644 root
    place_tree "$SOURCE_DIR/plugins" "$ROOT/app/plugins" 644 root
    if [ "$NO_CI" -eq 0 ]; then
        place_file "$SOURCE_DIR/hayatama/runner.py" "$HAYATAMA_DIR/runner.py" 644 hayatama
    fi
    if [ "$NO_AI" -eq 0 ]; then
        place_file "$SOURCE_DIR/yatagarasu/worker.py" "$YATAGARASU_DIR/worker.py" 644 yatagarasu
        place_file "$SOURCE_DIR/yatagarasu/executors.py" "$YATAGARASU_DIR/executors.py" 644 yatagarasu
    fi
    gen_backup_run | place_content "$BIN_DIR/okuninushi-backup-run" 755 root

    # Environment file + one-time admin bootstrap.
    local admin_pending=0
    if [ -f "$ENV_FILE" ] && grep -q '^OKUNINUSHI_ADMIN_PASSWORD=' "$ENV_FILE"; then
        admin_pending=1
    elif [ ! -f "$ADMIN_PW_FILE" ]; then
        admin_pending=1
    fi
    if [ "$admin_pending" -eq 1 ]; then
        if [ "$ADMIN_PASSWORD_GIVEN" -eq 0 ]; then
            ADMIN_PASSWORD="$(LC_ALL=C tr -dc 'A-Za-z0-9' </dev/urandom | head -c 32)"
        fi
        gen_env_file 1 | place_content "$ENV_FILE" 600 okuninushi
        if [ "$DRY_RUN" -eq 0 ]; then
            printf '%s\n' "$ADMIN_PASSWORD" >"$ADMIN_PW_FILE"
            chmod 600 "$ADMIN_PW_FILE"; chown okuninushi "$ADMIN_PW_FILE" 2>/dev/null || true
            info "the initial admin password was written to $ADMIN_PW_FILE (mode 600; the value is not shown here)"
        else
            info "[dry-run] would generate the initial admin password into $ADMIN_PW_FILE (mode 600, value never shown)"
        fi
    else
        gen_env_file 0 | place_content "$ENV_FILE" 600 okuninushi
        info "unchanged: initial admin already created (password file: $ADMIN_PW_FILE)"
    fi

    # Units.
    place_unit "$UNIT_MAIN" gen_unit_main
    [ "$NO_CI" -eq 0 ] && place_unit "$UNIT_RUNNER" gen_unit_runner
    [ "$NO_AI" -eq 0 ] && place_unit "$UNIT_AI" gen_unit_ai
    place_unit "$UNIT_BACKUP" gen_unit_backup_service
    place_unit "$TIMER_BACKUP" gen_unit_backup_timer
    systemctl_mut daemon-reload || warn "systemctl daemon-reload failed"
    systemctl_mut enable "$UNIT_MAIN" || warn "could not enable $UNIT_MAIN"
    [ "$NO_CI" -eq 0 ] && { systemctl_mut enable "$UNIT_RUNNER" || warn "could not enable $UNIT_RUNNER"; }
    [ "$NO_AI" -eq 0 ] && { systemctl_mut enable "$UNIT_AI" || warn "could not enable $UNIT_AI"; }
    systemctl_mut enable "$TIMER_BACKUP" || warn "could not enable $TIMER_BACKUP"

    # Optional Git over SSH (before the firewall rules, so a port
    # decided here is included in the ufw rules).
    [ "$WITH_SSH_GIT" -eq 1 ] && install_ssh_git

    # Firewall (only when ufw exists; existing rules are untouched).
    ufw_apply

    if [ "$DRY_RUN" -eq 1 ]; then
        info "[dry-run] would then: start $UNIT_MAIN, create the first admin, register the runner / AI account, strip the admin bootstrap from the env file, restart, and run the smoke check"
        save_state
        info "[dry-run] nothing was changed"
        return 0
    fi

    # First start: creates the initial admin from the env file.
    local registration_needed=0
    [ "$admin_pending" -eq 1 ] && registration_needed=1
    if [ "$NO_CI" -eq 0 ] && [ ! -f "$RUNNER_TOKEN_FILE" ]; then registration_needed=1; fi
    if [ "$NO_AI" -eq 0 ] && [ ! -f "$YATAGARASU_DIR/config.json" ]; then registration_needed=1; fi
    if [ "$registration_needed" -eq 1 ]; then
        systemctl_mut start "$UNIT_MAIN" || die "could not start $UNIT_MAIN"
        wait_for_login || die "$UNIT_MAIN did not answer on /login; check: journalctl -u $UNIT_MAIN"
        systemctl_mut stop "$UNIT_MAIN" || warn "could not stop $UNIT_MAIN for registration"
        register_runner
        register_ai
        if grep -q '^OKUNINUSHI_ADMIN_PASSWORD=' "$ENV_FILE"; then
            gen_env_file 0 | place_content "$ENV_FILE" 600 okuninushi
            info "removed the one-time admin bootstrap (ADMIN_USER/ADMIN_PASSWORD) from the env file"
        fi
    fi

    systemctl_mut start "$UNIT_MAIN" || die "could not start $UNIT_MAIN"
    [ "$NO_CI" -eq 0 ] && { systemctl_mut start "$UNIT_RUNNER" || warn "could not start $UNIT_RUNNER"; }
    [ "$NO_AI" -eq 0 ] && { systemctl_mut start "$UNIT_AI" || warn "could not start $UNIT_AI"; }
    systemctl_mut start "$TIMER_BACKUP" || warn "could not start $TIMER_BACKUP"
    wait_for_login || warn "$UNIT_MAIN did not answer on /login after the final start"

    save_state
    run_smoke || warn "install finished, but the smoke check has failures (see the table above)"
    if [ -f "$ADMIN_PW_FILE" ]; then
        info "initial admin password file: $ADMIN_PW_FILE (mode 600; read it once, then delete it)"
    fi
    info "install complete"
}

# ------------------------------------------------------------------ update
# The update.sh procedure, generalised: every path, unit name and the
# port come from the installer state / options instead of being
# baked in for one test host.

table_counts() { # $1 = output file
    local cli="$BIN_DIR/omoikane-cli" db="$DATA_DIR_PATH/okuninushi.db"
    [ -x "$cli" ] && [ -f "$db" ] || return 1
    "$cli" "$db" tables 2>/dev/null \
        | grep -E '^[a-z_]+ \([0-9]+ rows\)' | sed 's/:.*//' | sort >"$1"
    [ -s "$1" ]
}

compare_counts() { # $1 = before file, $2 = after file
    awk '
        NR==FNR { c=$2; gsub(/[()]/, "", c); before[$1]=c; next }
        {
            name=$1; c=$2; gsub(/[()]/, "", c)
            if (name in before) {
                if (before[name] != c && name != "schema_meta") {
                    print "count changed: " name " " before[name] " -> " c
                    bad=1
                }
                delete before[name]
            } else {
                print "new table after update: " name " (" c " rows)"
            }
        }
        END {
            for (n in before) {
                if (n != "schema_meta") {
                    print "table missing after update: " n
                    bad=1
                }
            }
            exit bad
        }' "$1" "$2"
}

pending_jobs_check() {
    local token=""
    [ -f "$RUNNER_TOKEN_FILE" ] && token="$(cat "$RUNNER_TOKEN_FILE" 2>/dev/null || echo "")"
    if [ -z "$token" ]; then
        warn "no runner token file; cannot check pending CI jobs — continuing"
        return 0
    fi
    local body n
    body="$(curl -s -H "Authorization: Bearer $token" "http://127.0.0.1:$PORT/api/v1/ci/pending" 2>/dev/null || echo "")"
    n="$(printf '%s' "$body" | sed -n 's/.*"pending_jobs"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' | head -n 1)"
    if [ -z "$n" ]; then
        warn "pending-jobs check did not answer; continuing"
        return 0
    fi
    info "pending CI jobs: $n"
    if [ "$n" != "0" ] && [ "$FORCE_PENDING" -eq 0 ]; then
        die "there are $n pending CI job(s); wait for them or re-run with --force"
    fi
    [ "$n" != "0" ] && warn "continuing despite $n pending job(s) (--force)"
    return 0
}

do_update() {
    check_platform
    prepare_sources
    [ -d "$ROOT" ] || die "no installation found at $ROOT (run install first)"
    cat <<EOF
About to update the Okuninushi installation at $ROOT:
  counts snapshot -> pending-jobs check -> stop -> data backup
  -> swap binaries + locales + themes (previous versions kept as
  .prev) -> start -> smoke + counts comparison -> on failure, roll
  back to the .prev files. Data is only restored on rollback when
  the counts comparison failed.
EOF
    if [ "$DRY_RUN" -eq 0 ]; then
        confirm "Proceed with the update?" || die "aborted by user"
    fi
    if [ "$DRY_RUN" -eq 1 ]; then
        info "[dry-run] would capture table counts, check pending jobs, stop the units, back up data, swap binaries/locales/themes, verify the data directory is mode 700, start, smoke-check and compare counts"
        info "[dry-run] nothing was changed"
        return 0
    fi

    local work="$TMP_DIR_PATH/update-$TS"
    mkdir -p "$work"; chmod 700 "$work"
    local counts_before="$work/counts-before.txt" counts_after="$work/counts-after.txt"
    table_counts "$counts_before" || warn "could not capture table counts before the update (continuing without the comparison)"
    pending_jobs_check

    local stop_started stop_seconds
    stop_started="$(date +%s)"
    systemctl_mut stop "$UNIT_RUNNER" 2>/dev/null || true
    systemctl_mut stop "$UNIT_AI" 2>/dev/null || true
    systemctl_mut stop "$UNIT_MAIN" || warn "could not stop $UNIT_MAIN"

    local bk="$BACKUP_DIR_PATH/data-update-$TS.tar"
    if ! tar -cf "$bk" -C "$ROOT" data; then
        systemctl_mut start "$UNIT_MAIN" || true
        die "data backup failed; the server was restarted and nothing was swapped"
    fi
    chmod 600 "$bk"
    info "data backup: $bk"

    local rollback=0 rollback_data=0 b src
    for b in $BINARIES; do
        [ -f "$BIN_DIR/$b" ] && cp -a "$BIN_DIR/$b" "$BIN_DIR/$b.prev"
        src="$(resolve_binary "$b")"
        place_file "$src" "$BIN_DIR/$b" 755 root || rollback=1
    done
    rm -rf "$ROOT/app/locales.prev" "$ROOT/app/themes.prev"
    [ -d "$ROOT/app/locales" ] && cp -a "$ROOT/app/locales" "$ROOT/app/locales.prev"
    [ -d "$ROOT/app/themes" ] && cp -a "$ROOT/app/themes" "$ROOT/app/themes.prev"
    place_tree "$SOURCE_DIR/locales" "$ROOT/app/locales" 644 root
    place_tree "$SOURCE_DIR/themes" "$ROOT/app/themes" 644 root
    if [ "$NO_CI" -eq 0 ] && [ -f "$SOURCE_DIR/hayatama/runner.py" ]; then
        [ -f "$HAYATAMA_DIR/runner.py" ] && cp -a "$HAYATAMA_DIR/runner.py" "$HAYATAMA_DIR/runner.py.prev"
        place_file "$SOURCE_DIR/hayatama/runner.py" "$HAYATAMA_DIR/runner.py" 644 hayatama
    fi
    if [ "$NO_AI" -eq 0 ] && [ -f "$SOURCE_DIR/yatagarasu/worker.py" ]; then
        [ -f "$YATAGARASU_DIR/worker.py" ] && cp -a "$YATAGARASU_DIR/worker.py" "$YATAGARASU_DIR/worker.py.prev"
        place_file "$SOURCE_DIR/yatagarasu/worker.py" "$YATAGARASU_DIR/worker.py" 644 yatagarasu
        [ -f "$YATAGARASU_DIR/executors.py" ] && cp -a "$YATAGARASU_DIR/executors.py" "$YATAGARASU_DIR/executors.py.prev"
        place_file "$SOURCE_DIR/yatagarasu/executors.py" "$YATAGARASU_DIR/executors.py" 644 yatagarasu
    fi

    # Permission invariant: after any swap the data directory
    # must be 700 again, whatever the payload did to it.
    chmod 700 "$DATA_DIR_PATH" "$BACKUP_DIR_PATH" "$TMP_DIR_PATH" 2>/dev/null || true
    if [ "$(mode_of "$DATA_DIR_PATH")" = "700" ]; then
        info "permission check: data directory is 700"
    else
        warn "permission check: data directory is $(mode_of "$DATA_DIR_PATH"), expected 700"
        rollback=1
    fi

    systemctl_mut start "$UNIT_MAIN" || rollback=1
    if [ "$rollback" -eq 0 ]; then
        wait_for_login || rollback=1
    fi
    if [ "$rollback" -eq 0 ] && [ -s "$counts_before" ]; then
        if table_counts "$counts_after"; then
            compare_counts "$counts_before" "$counts_after" || { rollback=1; rollback_data=1; }
        else
            warn "could not capture table counts after the update"
            rollback=1
        fi
    fi
    stop_seconds=$(( $(date +%s) - stop_started ))

    if [ "$rollback" -eq 1 ]; then
        warn "update failed; rolling back to the .prev files"
        systemctl_mut stop "$UNIT_MAIN" 2>/dev/null || true
        for b in $BINARIES; do
            [ -f "$BIN_DIR/$b.prev" ] && mv "$BIN_DIR/$b.prev" "$BIN_DIR/$b"
        done
        [ -d "$ROOT/app/locales.prev" ] && { rm -rf "$ROOT/app/locales"; mv "$ROOT/app/locales.prev" "$ROOT/app/locales"; }
        [ -d "$ROOT/app/themes.prev" ] && { rm -rf "$ROOT/app/themes"; mv "$ROOT/app/themes.prev" "$ROOT/app/themes"; }
        [ -f "$HAYATAMA_DIR/runner.py.prev" ] && mv "$HAYATAMA_DIR/runner.py.prev" "$HAYATAMA_DIR/runner.py"
        if [ "$rollback_data" -eq 1 ]; then
            warn "restoring the data directory from $bk"
            rm -rf "$DATA_DIR_PATH"
            tar -xf "$bk" -C "$ROOT"
            chmod 700 "$DATA_DIR_PATH"
        fi
        systemctl_mut start "$UNIT_MAIN" || warn "rollback start failed; manual recovery needed (backup: $bk)"
        die "update failed and was rolled back (data backup: $bk)"
    fi

    [ "$NO_CI" -eq 0 ] && { systemctl_mut start "$UNIT_RUNNER" || warn "could not start $UNIT_RUNNER"; }
    [ "$NO_AI" -eq 0 ] && { systemctl_mut start "$UNIT_AI" || warn "could not start $UNIT_AI"; }
    info "update complete (server downtime during the swap: ${stop_seconds}s)"
    run_smoke || warn "update finished, but the smoke check has failures (see the table above)"
    save_state
}

# ------------------------------------------------------------------ uninstall

do_uninstall() {
    cat <<EOF
About to uninstall Okuninushi from $ROOT:
  stop + disable the units, remove the unit files, the SSH git
  configuration (sshd drop-ins, sudoers, entry scripts), and the
  ufw rules this installer added. The application files under
  $ROOT/app, the runner/worker directories, the env file and the
  installer state are removed.
  KEPT by default: $DATA_DIR_PATH and $BACKUP_DIR_PATH (your data).
$( [ "$PURGE_DATA" -eq 1 ] && echo '  --purge-data: data and backups WILL be deleted (counts shown first).' )
$( [ "$REMOVE_USERS" -eq 1 ] && echo '  --remove-users: the dedicated users WILL be deleted.' )
EOF
    if [ "$PURGE_DATA" -eq 1 ]; then
        info "data that would be deleted:"
        if [ -x "$BIN_DIR/omoikane-cli" ] && [ -f "$DATA_DIR_PATH/okuninushi.db" ]; then
            "$BIN_DIR/omoikane-cli" "$DATA_DIR_PATH/okuninushi.db" tables 2>/dev/null | head -n 40 || true
        fi
        du -sh "$DATA_DIR_PATH" "$BACKUP_DIR_PATH" 2>/dev/null || true
    fi
    if [ "$DRY_RUN" -eq 0 ]; then
        confirm "Proceed with the uninstall?" || die "aborted by user"
        [ "$PURGE_DATA" -eq 1 ] && { confirm "Really delete the data and backups under $ROOT?" || die "aborted by user"; }
    fi

    local unit
    for unit in "$UNIT_RUNNER" "$UNIT_AI" "$UNIT_MAIN" "$TIMER_BACKUP" "$UNIT_BACKUP"; do
        systemctl_mut stop "$unit" 2>/dev/null || true
        systemctl_mut disable "$unit" 2>/dev/null || true
    done
    for unit in "$UNIT_MAIN" "$UNIT_RUNNER" "$UNIT_AI" "$UNIT_BACKUP" "$TIMER_BACKUP"; do
        remove_file "$SYSTEMD_DIR/$unit"
    done
    systemctl_mut daemon-reload || warn "systemctl daemon-reload failed"

    if [ "$WITH_SSH_GIT" -eq 1 ] || [ -e "$SSH_DROPIN" ] || [ -e "$SSH_SUDOERS" ]; then
        ssh_git_remove_files
        if [ "$DRY_RUN" -eq 0 ] && command -v sshd >/dev/null 2>&1; then
            if sshd -t; then
                run_mut systemctl reload "$SSH_SERVICE" || warn "could not reload $SSH_SERVICE"
            else
                warn "sshd -t failed after removing the drop-ins; sshd was NOT reloaded — check the configuration"
            fi
        fi
    fi

    ufw_remove_recorded

    if [ "$DRY_RUN" -eq 0 ]; then
        rm -rf "$APP_DIR" "$HAYATAMA_DIR" "$YATAGARASU_DIR" "$TMP_DIR_PATH"
        rm -f "$ENV_FILE" "$ADMIN_PW_FILE"
        info "removed the application files (data and backups were kept)"
    else
        info "[dry-run] would remove: $APP_DIR, $HAYATAMA_DIR, $YATAGARASU_DIR, $TMP_DIR_PATH, $ENV_FILE, $ADMIN_PW_FILE"
    fi

    if [ "$REMOVE_USERS" -eq 1 ]; then
        local u
        for u in okuninushi hayatama yatagarasu git; do
            if id "$u" >/dev/null 2>&1; then
                run_mut userdel "$u" || warn "could not delete user $u"
            fi
        done
    fi

    if [ "$PURGE_DATA" -eq 1 ]; then
        if [ "$DRY_RUN" -eq 0 ]; then
            rm -rf "$DATA_DIR_PATH" "$BACKUP_DIR_PATH" "$ROOT/install-backup" "$STATE_DIR"
            rmdir "$ROOT" 2>/dev/null || rm -rf "$ROOT"
            info "purged: data, backups and $ROOT were deleted"
        else
            info "[dry-run] would delete: $DATA_DIR_PATH, $BACKUP_DIR_PATH and the rest of $ROOT"
        fi
    else
        [ "$DRY_RUN" -eq 0 ] && rm -rf "$STATE_DIR"
        info "data kept: $DATA_DIR_PATH, backups kept: $BACKUP_DIR_PATH"
    fi
    [ "$DRY_RUN" -eq 1 ] && info "[dry-run] nothing was changed"
    info "uninstall complete"
}

# ------------------------------------------------------------------ --print-commands

print_commands_install() {
    cat <<EOF
# Minimal manual procedure equivalent to: install.sh install
# (values already substituted; run as root on the target host)
# Note for --build: reuse the existing target/ directory — with an
# unchanged Cargo.lock the dependencies are not rebuilt.
# Never run cargo clean before an update build.

mkdir -p $ROOT/app/bin $ROOT/app/locales $ROOT/app/themes $ROOT/app/plugins \\
         $DATA_DIR_PATH $BACKUP_DIR_PATH $TMP_DIR_PATH $HAYATAMA_DIR $YATAGARASU_DIR
useradd --system --home-dir $ROOT --shell /usr/sbin/nologin --no-create-home okuninushi
useradd --system --home-dir $HAYATAMA_DIR --shell /usr/sbin/nologin --no-create-home hayatama
useradd --system --home-dir $YATAGARASU_DIR --shell /usr/sbin/nologin --no-create-home yatagarasu
chmod 711 $ROOT
chmod 700 $DATA_DIR_PATH $BACKUP_DIR_PATH $TMP_DIR_PATH
chown okuninushi $DATA_DIR_PATH $BACKUP_DIR_PATH $TMP_DIR_PATH
cp <source>/bin/{okuninushi,omoikane-cli,mikazuchi,mikazuchi-import,mikazuchi-dumpimport} $BIN_DIR/
cp -r <source>/locales/. $ROOT/app/locales/   # locales, themes and plugins must
cp -r <source>/themes/.  $ROOT/app/themes/    # always be copied together with
cp -r <source>/plugins/. $ROOT/app/plugins/   # the binaries
cp <source>/hayatama/runner.py $HAYATAMA_DIR/
cp <source>/yatagarasu/worker.py <source>/yatagarasu/executors.py $YATAGARASU_DIR/
# write $ENV_FILE (mode 600) with OKUNINUSHI_BIND=$BIND_HOST:$PORT,
# OKUNINUSHI_DATA_DIR, OKUNINUSHI_BACKUP_DIR, OKUNINUSHI_LOCALES_DIR,
# OKUNINUSHI_THEMES_DIR, OKUNINUSHI_PLUGINS_DIR,
# OKUNINUSHI_ALLOW_REGISTRATION=0 and, only for the first start,
# OKUNINUSHI_ADMIN_USER / OKUNINUSHI_ADMIN_PASSWORD
# write the three units (see docs/install.md) into $SYSTEMD_DIR,
# check each with: systemd-analyze verify <unit>
systemctl daemon-reload
systemctl enable okuninushi.service hayatama.service yatagarasu.service okuninushi-backup.timer
systemctl start okuninushi.service
curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:$PORT/login   # expect 200
systemctl stop okuninushi.service
OKUNINUSHI_DATA_DIR=$DATA_DIR_PATH $BIN_DIR/okuninushi create-runner $RUNNER_NAME --project <key>
#   -> write the printed token (shown once) to $RUNNER_TOKEN_FILE (mode 600)
#   -> write $HAYATAMA_DIR/runner.json (mode 600) with "token_file" pointing there
OKUNINUSHI_DATA_DIR=$DATA_DIR_PATH $BIN_DIR/okuninushi create-ai-user $AI_USER --project <key>
#   -> write the printed token (shown once) into $YATAGARASU_DIR/config.json (mode 600)
# remove OKUNINUSHI_ADMIN_USER / OKUNINUSHI_ADMIN_PASSWORD from $ENV_FILE
systemctl start okuninushi.service hayatama.service yatagarasu.service okuninushi-backup.timer
EOF
    if [ "$WITH_SSH_GIT" -eq 1 ]; then
        cat <<EOF
# Git over SSH (--with-ssh-git):
useradd --system --home-dir /var/lib/okuninushi-git --shell /bin/sh --no-create-home git
# write $SSH_SHELL_PATH and $SSH_AKC_PATH (root-owned, 755; see docs/install.md)
visudo -c -f <new sudoers file>        # validate BEFORE placing
cp <new sudoers file> $SSH_SUDOERS     # mode 440
cp <sshd drop-in> $SSH_DROPIN          # Match User git only; no existing setting is rewritten
sshd -t                                # on failure: remove the files above and stop
systemctl reload $SSH_SERVICE          # reload only, never restart
EOF
    fi
}

print_commands_update() {
    cat <<EOF
# Minimal manual procedure equivalent to: install.sh update
OKUNINUSHI_CI_TOKEN=<runner token> curl -s http://127.0.0.1:$PORT/api/v1/ci/pending  # expect pending_jobs: 0
$BIN_DIR/omoikane-cli $DATA_DIR_PATH/okuninushi.db tables   # record the counts
systemctl stop hayatama.service yatagarasu.service okuninushi.service
OKUNINUSHI_DATA_DIR=$DATA_DIR_PATH OKUNINUSHI_BACKUP_DIR=$BACKUP_DIR_PATH $BIN_DIR/okuninushi backup create
for b in okuninushi omoikane-cli mikazuchi mikazuchi-import mikazuchi-dumpimport; do
  cp $BIN_DIR/\$b $BIN_DIR/\$b.prev; cp <source>/bin/\$b $BIN_DIR/\$b
done
cp -a $ROOT/app/locales $ROOT/app/locales.prev; cp -r <source>/locales/. $ROOT/app/locales/
cp -a $ROOT/app/themes  $ROOT/app/themes.prev;  cp -r <source>/themes/.  $ROOT/app/themes/
chmod 700 $DATA_DIR_PATH    # re-check after every update
systemctl start okuninushi.service hayatama.service yatagarasu.service
curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:$PORT/login   # expect 200
$BIN_DIR/omoikane-cli $DATA_DIR_PATH/okuninushi.db tables   # counts must match
# on failure: stop, move the .prev files back, start again
EOF
}

print_commands_uninstall() {
    cat <<EOF
# Minimal manual procedure equivalent to: install.sh uninstall
systemctl disable --now okuninushi.service hayatama.service yatagarasu.service okuninushi-backup.timer
rm $SYSTEMD_DIR/{okuninushi,hayatama,yatagarasu,okuninushi-backup}.service $SYSTEMD_DIR/okuninushi-backup.timer
systemctl daemon-reload
rm -f $SSH_DROPIN $SSH_PORTS_DROPIN $SSH_SUDOERS $SSH_SHELL_PATH $SSH_AKC_PATH
sshd -t && systemctl reload $SSH_SERVICE
# delete only the ufw rules recorded in $STATE_DIR/ufw.rules (ufw delete <rule>)
rm -rf $APP_DIR $HAYATAMA_DIR $YATAGARASU_DIR $ENV_FILE $ADMIN_PW_FILE
# data ($DATA_DIR_PATH) and backups ($BACKUP_DIR_PATH) are kept
# unless --purge-data was given; users are kept unless --remove-users
EOF
}

# ------------------------------------------------------------------ main

parse_args "$@"
refresh_paths
refresh_ssh_paths

if [ "$PRINT_COMMANDS" -eq 1 ]; then
    case "$SUBCOMMAND" in
        install) print_commands_install ;;
        update) print_commands_update ;;
        uninstall) print_commands_uninstall ;;
    esac
    exit 0
fi

case "$SUBCOMMAND" in
    install)
        check_root
        do_install
        ;;
    update)
        load_state
        check_root
        do_update
        ;;
    uninstall)
        load_state
        check_root
        do_uninstall
        ;;
esac
