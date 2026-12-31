#!/usr/bin/env bash
set -euo pipefail

# Fetch and hash-verify the ASHRAE 140-2023 Addendum b Section 13 archive,
# then run the archive-dependent ETNA tests that the default offline suite
# leaves ignored. The runner must report a non-zero number of executed tests
# that all passed, so a quietly skipped or uncollected archive test fails the
# lane instead of turning it green.

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

python3 scripts/fetch_etna_fixtures.py
python3 scripts/fetch_etna_fixtures.py --check

# Reuse the Makefile's CARGO_TEST selection (cargo nextest when installed,
# cargo test otherwise) so local and CI runs share one runner convention.
if [[ -z "${CARGO_TEST:-}" ]]; then
    if command -v cargo-nextest >/dev/null 2>&1; then
        CARGO_TEST="cargo nextest run"
    else
        CARGO_TEST="cargo test"
    fi
fi
read -r -a runner <<< "$CARGO_TEST"

runner_kind=cargo
if [[ " ${runner[*]} " == *" nextest "* ]]; then
    runner_kind=nextest
fi

tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT

set +e
if [[ "$runner_kind" == nextest ]]; then
    "${runner[@]}" -p hares-core --test etna --locked \
        --run-ignored only --no-fail-fast 2>&1 | tee "$tmp"
    status=${PIPESTATUS[0]}
else
    "${runner[@]}" -p hares-core --test etna --locked -- --ignored 2>&1 | tee "$tmp"
    status=${PIPESTATUS[0]}
fi
set -e

if (( status != 0 )); then
    echo "FAIL: ETNA archive tests exited with status $status" >&2
    exit "$status"
fi

if [[ "$runner_kind" == nextest ]]; then
    summary="$(grep -E 'Summary \[' "$tmp" | tail -n 1 || true)"
    if [[ "$summary" =~ ([0-9]+)\ tests\ run:\ ([0-9]+)\ passed ]]; then
        run_count="${BASH_REMATCH[1]}"
        passed_count="${BASH_REMATCH[2]}"
    else
        echo "FAIL: could not read the nextest summary; the archive tests did not prove execution" >&2
        exit 1
    fi
else
    running_line="$(grep -E '^running [0-9]+ tests?$' "$tmp" | tail -n 1 || true)"
    result_line="$(grep -E '^test result:' "$tmp" | tail -n 1 || true)"
    running_re='^running ([0-9]+) tests?$'
    result_re='^test result: ok\. ([0-9]+) passed; ([0-9]+) failed;'
    if [[ "$running_line" =~ $running_re ]]; then
        run_count="${BASH_REMATCH[1]}"
    else
        echo "FAIL: could not read the cargo test run count; the archive tests did not prove execution" >&2
        exit 1
    fi
    if [[ "$result_line" =~ $result_re ]]; then
        passed_count="${BASH_REMATCH[1]}"
        failed_count="${BASH_REMATCH[2]}"
    else
        echo "FAIL: could not read the cargo test result summary" >&2
        exit 1
    fi
    if (( failed_count != 0 )); then
        echo "FAIL: ETNA archive lane reported $failed_count failing tests" >&2
        exit 1
    fi
fi

if (( run_count == 0 )); then
    echo "FAIL: the ETNA archive lane executed zero tests" >&2
    exit 1
fi
if (( passed_count != run_count )); then
    echo "FAIL: the ETNA archive lane ran $run_count tests but passed $passed_count" >&2
    exit 1
fi

echo "ETNA archive lane: $run_count archive tests executed and passed"
