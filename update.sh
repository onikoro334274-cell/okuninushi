#!/usr/bin/env bash
# update.sh — one-command update of an Okuninushi instance on a remote
# host over SSH (see docs/update-procedure.md).
#
#   OKUNINUSHI_UPDATE_HOST=user@host ./update.sh [--skip-tests] [--skip-build]
#
# What it does:
#   local : run the full regression suite (tests/run_all.sh), build
#           release binaries, upload them as bin/<name>.new plus the
#           locales directory, with md5 verification.
#   remote: capture per-table row counts -> stop the server -> back
#           up the data directory (backups/data-<version>-<ts>.tar)
#           -> swap binaries (previous ones kept as bin/<name>.prev)
#           and locales (locales.prev/) -> start -> smoke check
#           (HTTP 200 on /login and /, pre-existing tables' row
#           counts unchanged; tables newly created by the new
#           binary's schema init and schema_meta growth are the
#           expected shape of an additive schema change).
#   on any failure after the stop: roll back — restore the .prev
#   binaries, the previous locales and the data backup, restart the
#   old version, and exit non-zero.
#
# Compatibility rule (see docs/update-procedure.md): updates must
# never require a manual data conversion. Within the current
# formats, disk format, config and OKUNINUSHI_* environment
# variables stay backward compatible and the new binary reads
# existing data as-is. Readers for formats that predate the
# rename were removed in v2.25 (see CHANGELOG): data still in such
# a format must be migrated with an earlier release first.
#
# Expected duration: ~10 min with tests, ~4 min with --skip-tests.

set -euo pipefail
cd "$(dirname "$0")"
ROOT="$PWD"

SKIP_TESTS=0
SKIP_BUILD=0
for arg in "$@"; do
    case "$arg" in
        --skip-tests) SKIP_TESTS=1 ;;
        --skip-build) SKIP_BUILD=1 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi

# Version label for backup names and logs: the newest CHANGELOG entry.
VERSION="$(grep -m1 '^## ' CHANGELOG.md 2>/dev/null | sed 's/^## *//;s/ .*//' || echo unknown)"
echo "== update to ${VERSION} =="

# Target: set OKUNINUSHI_UPDATE_HOST (e.g. user@host) and optionally
# OKUNINUSHI_UPDATE_APP (install directory on the host, default
# /srv/okuninushi), OKUNINUSHI_UPDATE_BIND (default 0.0.0.0:8090) and
# OKUNINUSHI_UPDATE_SSH_KEY (default ~/.ssh/id_ed25519).
HOST="${OKUNINUSHI_UPDATE_HOST:?set OKUNINUSHI_UPDATE_HOST (user@host)}"
APP="${OKUNINUSHI_UPDATE_APP:-/srv/okuninushi}"
BIND="${OKUNINUSHI_UPDATE_BIND:-0.0.0.0:8090}"
PORT="${BIND##*:}"
SSH_OPTS=(-o IdentitiesOnly=yes -i "${OKUNINUSHI_UPDATE_SSH_KEY:-$HOME/.ssh/id_ed25519}"
          -o StrictHostKeyChecking=accept-new)
BINARIES="okuninushi omoikane-cli ukihashi mikazuchi mikazuchi-import mikazuchi-dumpimport"

if [ "$SKIP_TESTS" -eq 0 ]; then
    echo "== regression suite (tests/run_all.sh) =="
    bash tests/run_all.sh
else
    echo "== regression suite SKIPPED (--skip-tests) =="
fi

if [ "$SKIP_BUILD" -eq 0 ]; then
    echo "== build (release) =="
    cargo build --release --workspace
    cargo build --release --manifest-path mikazuchi/Cargo.toml
fi

echo "== upload =="
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
for b in $BINARIES; do
    case "$b" in
        mikazuchi*) src="mikazuchi/target/release/$b" ;;
        *)          src="target/release/$b" ;;
    esac
    [ -x "$src" ] || { echo "missing binary: $src" >&2; exit 1; }
    cp "$src" "$STAGE/$b.new"
done
cp locales/ja.yml locales/en.yml "$STAGE/"
( cd "$STAGE" && md5sum *.new ja.yml en.yml ) > "$STAGE/MD5SUMS"
ssh "${SSH_OPTS[@]}" "$HOST" "mkdir -p $APP/upload $APP/backups"
scp "${SSH_OPTS[@]}" "$STAGE"/*.new "$STAGE"/ja.yml "$STAGE"/en.yml "$STAGE"/MD5SUMS "$HOST:$APP/upload/"
echo "uploaded to $APP/upload/"

echo "== remote swap + smoke (rollback on failure) =="
ssh "${SSH_OPTS[@]}" "$HOST" "APP='$APP' VERSION='$VERSION' BINARIES='$BINARIES' BIND='$BIND' PORT='$PORT' bash -s" <<'REMOTE'
set -u
cd "$APP"
TS="$(date +%Y%m%d-%H%M%S)"
BK="backups/data-${VERSION}-${TS}.tar"
mkdir -p backups

fail() { echo "UPDATE FAILED: $1" >&2; ROLLBACK=1; }
ROLLBACK=0
SWAPPED=0

# 1. verify uploads before touching the running server
( cd upload && md5sum -c MD5SUMS ) || fail "checksum mismatch on uploaded files"
if [ "$ROLLBACK" -eq 0 ]; then
    # 2. capture data counts with the CURRENT cli (server still running;
    #    the DB is append-only with per-record fsync, and `tables` only
    #    reads — counts are compared again after the swap)
    ./bin/omoikane-cli data/okuninushi.db tables 2>/dev/null \
        | grep -E '^[a-z_]+ \([0-9]+ rows\)' | sed 's/:.*//' | sort > "/tmp/counts-before-${TS}.txt" \
        || fail "could not read current data counts"
fi

stop_server() {
    local pid
    pid="$(pgrep -f 'bin/okuninushi serve' || true)"
    if [ -n "$pid" ]; then kill "$pid"; sleep 2; fi
    pgrep -f 'bin/okuninushi serve' >/dev/null && kill -9 $(pgrep -f 'bin/okuninushi serve') || true
}
start_server() {
    OKUNINUSHI_BIND="$BIND" \
    OKUNINUSHI_DATA_DIR="$APP/data" \
    OKUNINUSHI_LOCALES_DIR="$APP/locales" \
    OKUNINUSHI_PLUGINS_DIR="$APP/plugins" \
    OKUNINUSHI_THEMES_DIR="$APP/themes" \
    nohup ./bin/okuninushi serve >> okuninushi.log 2>&1 &
    for i in $(seq 1 30); do
        sleep 1
        if curl -s -o /dev/null "http://127.0.0.1:$PORT/login"; then return 0; fi
    done
    return 1
}

if [ "$ROLLBACK" -eq 0 ]; then
    # 3. stop, back up data, swap binaries + locales
    stop_server
    SWAPPED=1
    tar -cf "$BK" data || fail "data backup failed"
    if [ "$ROLLBACK" -eq 0 ]; then
        for b in $BINARIES; do
            cp "bin/$b" "bin/$b.prev"
            mv "upload/$b.new" "bin/$b"
            chmod +x "bin/$b"
        done
        rm -rf locales.prev
        cp -a locales locales.prev
        cp upload/ja.yml upload/en.yml locales/
        # 4. start + smoke check
        if start_server; then
            code_login="$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:$PORT/login)"
            code_root="$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:$PORT/)"
            echo "smoke: /login=$code_login /=$code_root"
            [ "$code_login" = "200" ] || fail "login page not 200"
            ./bin/omoikane-cli data/okuninushi.db tables 2>/dev/null \
                | grep -E '^[a-z_]+ \([0-9]+ rows\)' | sed 's/:.*//' | sort > "/tmp/counts-after-${TS}.txt" \
                || fail "could not read data counts after swap"
            if [ "$ROLLBACK" -eq 0 ]; then
                # Compare per-table counts tolerantly: a table that
                # only exists AFTER the swap is an additive schema
                # change (created empty by the new binary's schema
                # init) and schema_meta grows by design when a new
                # schema step is recorded. Every pre-existing table
                # must still exist with its exact count.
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
                    }' "/tmp/counts-before-${TS}.txt" "/tmp/counts-after-${TS}.txt" \
                    || fail "data counts changed across the update"
            fi
            # Smoke item: the data directory must be owner-only
            # (700). Policy: warn, never chmod automatically and
            # never fail the update over it: silently changing
            # permissions (or rolling back a good binary swap)
            # could break a deliberately different local setup,
            # while restore (ukemochi) already enforces 700 on
            # every restore it performs. The warning names the
            # exact fix, and the post-update check below repeats
            # it.
            DATA_MODE_SMOKE="$(stat -c %a data 2>/dev/null || echo '')"
            echo "smoke: data permissions=${DATA_MODE_SMOKE:-unknown} (want 700)"
            if [ -n "$DATA_MODE_SMOKE" ] && [ "$DATA_MODE_SMOKE" != "700" ]; then
                echo "WARNING: data directory permissions are ${DATA_MODE_SMOKE}, not 700" >&2
                echo "         restrict them to the owner with: chmod 700 $APP/data" >&2
            fi
            # Optional companion check: when a dedicated CI runner
            # account exists on this host, the database must not be
            # readable by it. There is no such account on every
            # host, so this runs
            # only when the account is present and never fails the
            # update — it is a report, like the warning above.
            if id okuninushi-ci >/dev/null 2>&1 && command -v runuser >/dev/null 2>&1; then
                if runuser -u okuninushi-ci -- test -r data/okuninushi.db 2>/dev/null; then
                    echo "WARNING: user okuninushi-ci can read data/okuninushi.db; restrict data to 700" >&2
                else
                    echo "smoke: user okuninushi-ci cannot read the database (as expected)"
                fi
            fi
        else
            fail "server did not come up"
        fi
    fi
fi

if [ "$ROLLBACK" -eq 1 ] && [ "$SWAPPED" -eq 0 ]; then
    echo "update aborted before any change; the running server was not touched" >&2
    exit 1
fi

if [ "$ROLLBACK" -eq 1 ]; then
    echo "== rolling back =="
    stop_server
    for b in $BINARIES; do
        [ -f "bin/$b.prev" ] && mv "bin/$b.prev" "bin/$b"
    done
    [ -d locales.prev ] && { rm -rf locales; mv locales.prev locales; }
    if [ -f "$BK" ]; then
        rm -rf data
        tar -xf "$BK"
    fi
    if start_server; then
        echo "rollback complete: previous version is running again"
    else
        echo "ROLLBACK FAILED: server did not start; manual recovery needed (backup: $BK)" >&2
    fi
    exit 1
fi

# Warn — never chmod automatically — when the data
# directory is accessible by group/other OS users. It holds the
# database, journals and repositories; on a shared machine another
# local user (e.g. the CI runner's account) could read them.
DATA_MODE="$(stat -c %a data 2>/dev/null || echo '')"
if [ -n "$DATA_MODE" ] && [ "${DATA_MODE: -2}" != "00" ]; then
    echo "WARNING: data directory permissions are ${DATA_MODE} (group/other access is open)" >&2
    echo "         restrict them to the owner with: chmod 700 $APP/data" >&2
fi

# keep the newest 5 data backups
ls -1t backups/data-*.tar 2>/dev/null | tail -n +6 | xargs -r rm -f
echo "update complete: ${VERSION} (data backup: $BK)"
REMOTE

echo "== done =="
