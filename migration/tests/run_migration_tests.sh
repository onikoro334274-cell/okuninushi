#!/usr/bin/env bash
# Migration tool test suite: fetch fixture tests (Python), importer
# integration tests (Rust), and the boot smoke test.  Prints one
# combined "N/N checks passed" summary line for tests/run_all.sh.
set -u
cd "$(dirname "$0")/../.."

export PATH="$HOME/.cargo/bin:$PATH"
total=0
passed=0
failed_steps=""

accumulate() {
    # $1 = step name, $2 = output file, $3 = exit code
    local line
    line=$(grep -oE '[0-9]+/[0-9]+ checks passed' "$2" | tail -1)
    if [ -n "$line" ]; then
        local p t
        p=${line%%/*}
        t=$(echo "$line" | sed -E 's#^([0-9]+)/([0-9]+).*#\2#')
        passed=$((passed + p))
        total=$((total + t))
    elif [ "$3" -eq 0 ]; then
        passed=$((passed + 1))
        total=$((total + 1))
    else
        total=$((total + 1))
        failed_steps="$failed_steps $1"
    fi
    if [ "$3" -ne 0 ]; then
        failed_steps="$failed_steps $1(exit=$3)"
    fi
}

tmp=$(mktemp -d)

echo "== fetch fixture tests =="
python3 migration/tests/test_fetch.py >"$tmp/fetch.log" 2>&1
code=$?
cat "$tmp/fetch.log"
accumulate fetch "$tmp/fetch.log" $code

echo "== importer integration tests (cargo) =="
(cd mikazuchi && cargo test --release --offline --test migration_check) >"$tmp/cargo.log" 2>&1
code=$?
grep -E "test result|FAILED|panicked" "$tmp/cargo.log" | head -5
if [ $code -eq 0 ]; then
    passed=$((passed + 1))
    total=$((total + 1))
else
    total=$((total + 1))
    failed_steps="$failed_steps importer-cargo(exit=$code)"
    tail -30 "$tmp/cargo.log"
fi

echo "== migration smoke test =="
# mikazuchi-import binary (release) is needed by the smoke test.
(cd mikazuchi && cargo build --release --offline) >>"$tmp/cargo.log" 2>&1
python3 tests/migration_check.py >"$tmp/smoke.log" 2>&1
code=$?
cat "$tmp/smoke.log"
accumulate smoke "$tmp/smoke.log" $code

rm -rf "$tmp"
echo "$passed/$total checks passed"
if [ -n "$failed_steps" ]; then
    echo "failed steps:$failed_steps"
    exit 1
fi
exit 0
