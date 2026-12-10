#!/usr/bin/env bash
# Okuninushi regression runner: builds the workspace and runs every test
# suite, then prints a per-suite summary.
#
#   tests/run_all.sh              # unit + mikazuchi importer + migration +
#                                 # e2e + security + recovery +
#                                 # backup + i18n + http compat
#   tests/run_all.sh --with-perf  # also run the performance suite
#                                 # (tests/perf_check.py; takes minutes)
#
# Exit code 0 = every suite passed.

set -u
set -o pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"

WITH_PERF=0
for arg in "$@"; do
    case "$arg" in
        --with-perf) WITH_PERF=1 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

# cargo is not always on PATH in non-login shells.
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi

declare -a NAMES=()
declare -a RESULTS=()
OVERALL=0

record() { # name, ok(0/1), detail
    NAMES+=("$1")
    if [ "$2" -eq 0 ]; then
        RESULTS+=("PASS  $3")
    else
        RESULTS+=("FAIL  $3")
        OVERALL=1
    fi
}

echo "== build (release) =="
if cargo build --release 2>&1 | tail -1; then
    record "build" 0 "cargo build --release"
else
    record "build" 1 "cargo build --release"
    echo "build failed; aborting"
    exit 1
fi

echo "== unit tests (cargo test) =="
UNIT_LOG="$(mktemp)"
if cargo test --workspace >"$UNIT_LOG" 2>&1; then
    UNIT_OK=0
else
    UNIT_OK=1
fi
UNIT_PASSED="$(grep -E '^test result:' "$UNIT_LOG" | awk '{s += $4} END {print s+0}')"
UNIT_FAILED="$(grep -E '^test result:' "$UNIT_LOG" | awk '{s += $6} END {print s+0}')"
if [ "$UNIT_OK" -ne 0 ]; then
    grep -E '^test .* FAILED|failures:' "$UNIT_LOG" | head -20
fi
record "unit (Rust)" "$UNIT_OK" "${UNIT_PASSED} passed, ${UNIT_FAILED} failed"
rm -f "$UNIT_LOG"

run_suite() { # display-name, script
    local name="$1" script="$2"
    echo "== $name ($script) =="
    local log
    log="$(mktemp)"
    if python3 "tests/$script" >"$log" 2>&1; then
        local ok=0
    else
        local ok=1
    fi
    cat "$log"
    local summary
    summary="$(grep -E '^[0-9]+/[0-9]+ checks passed' "$log" | tail -1)"
    if [ -z "$summary" ]; then
        summary="no summary line (exit $ok)"
        if [ "$ok" -eq 0 ]; then ok=1; fi
    fi
    record "$name" "$ok" "$summary"
    rm -f "$log"
}

echo "== migration tools (migration/tests/run_migration_tests.sh) =="
MIG_LOG="$(mktemp)"
if bash migration/tests/run_migration_tests.sh >"$MIG_LOG" 2>&1; then MIG_OK=0; else MIG_OK=1; fi
cat "$MIG_LOG"
MIG_SUMMARY="$(grep -E '^[0-9]+/[0-9]+ checks passed' "$MIG_LOG" | tail -1)"
record "migration" "$MIG_OK" "${MIG_SUMMARY:-no summary line (exit $MIG_OK)}"
rm -f "$MIG_LOG"

# mikazuchi lives in its own workspace, so the root `cargo test
# --workspace` above does not cover it.  Run its full test suite
# here; this includes the importer integration tests
# (migration_check, import_check and project_map_check).
echo "== mikazuchi importer tests (cargo test) =="
MIK_LOG="$(mktemp)"
if (cd mikazuchi && cargo test --release --offline) >"$MIK_LOG" 2>&1; then
    MIK_OK=0
else
    MIK_OK=1
fi
MIK_PASSED="$(grep -E '^test result:' "$MIK_LOG" | awk '{s += $4} END {print s+0}')"
MIK_FAILED="$(grep -E '^test result:' "$MIK_LOG" | awk '{s += $6} END {print s+0}')"
if [ "$MIK_OK" -ne 0 ]; then
    grep -E '^test .* FAILED|failures:|error' "$MIK_LOG" | head -20
    tail -30 "$MIK_LOG"
fi
record "mikazuchi (Rust)" "$MIK_OK" "${MIK_PASSED} passed, ${MIK_FAILED} failed"
rm -f "$MIK_LOG"

run_suite "functional E2E" "e2e_check.py"
run_suite "hardening" "e2e_hardening.py"
run_suite "CI/CD" "ci_check.py"
run_suite "CI runner" "runner_check.py"
run_suite "CI enhancements (5.44)" "ci_enhance_check.py"
run_suite "CI isolation (5.45)" "ci_isolation_check.py"
run_suite "OneDev features" "onedev_check.py"
run_suite "keyboard shortcuts + triage" "keys_check.py"
run_suite "notifications" "notify_check.py"
run_suite "plugin providers" "provider_check.py"
run_suite "user administration" "users_admin_check.py"
run_suite "token scopes" "token_scope_check.py"
run_suite "branch protection" "branch_protection_check.py"
run_suite "milestones" "milestones_check.py"
run_suite "API gaps" "api_gaps_check.py"
run_suite "time entry API" "time_entry_api_check.py"
run_suite "comment delete API" "comment_delete_api_check.py"
run_suite "comment delete web" "comment_delete_web_check.py"
run_suite "comment edit + duplicate guard" "comment_edit_check.py"
run_suite "cross-project refs + rescan" "rescan_refs_check.py"
run_suite "time zones" "timezone_check.py"
run_suite "transition fill" "workflow_fill_check.py"
run_suite "access log" "access_log_check.py"
run_suite "password change" "password_change_check.py"
run_suite "themes" "theme_check.py"
run_suite "installer" "installer_check.py"
run_suite "security" "security_check.py"
run_suite "crash / recovery" "recovery_check.py"
run_suite "backup / restore" "backup_check.py"
run_suite "backup CLI" "backup_cli_check.py"
run_suite "repository move" "repo_move_check.py"
run_suite "git gzip clone" "git_gzip_clone_check.py"
run_suite "forks + cross-repo PRs" "fork_check.py"
run_suite "releases + archives" "releases_check.py"
run_suite "project export" "export_check.py"
run_suite "git lfs (HTTP)" "lfs_check.py"
run_suite "git lfs (real git-lfs client)" "lfs_git_check.py"
run_suite "git lfs (through ukihashi)" "lfs_proxy_check.py"
run_suite "i18n" "i18n_check.py"
run_suite "HTTP compat" "http_compat_check.py"

if [ "$WITH_PERF" -eq 1 ]; then
    echo "== performance (perf_check.py) =="
    if python3 tests/perf_check.py; then
        record "performance" 0 "completed (see docs/performance.md)"
    else
        record "performance" 1 "perf_check.py failed"
    fi
fi

echo
echo "================ summary ================"
for i in "${!NAMES[@]}"; do
    printf '%-18s %s\n' "${NAMES[$i]}" "${RESULTS[$i]}"
done
if [ "$OVERALL" -eq 0 ]; then
    echo "ALL SUITES PASSED"
else
    echo "SOME SUITES FAILED"
fi
exit "$OVERALL"
