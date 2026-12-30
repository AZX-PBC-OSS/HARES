#!/usr/bin/env bash
set -euo pipefail

# The hares-core test targets that carry tests gated behind the
# experimental-scriptf feature: the lib unit tests plus the three integration
# binaries. The feature is never enabled by another feature or by default.
feature_name=experimental-scriptf
test_targets=(
    -p hares-core
    --lib
    --test bestest_strict_b8
    --test wiring_properties
    --test natural_ventilation_stack
)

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

# Collection uses the runner itself: nextest lists suites as JSON, while
# cargo test prints one `name: test` line per binary. The nextest list command
# is the same argv with `run` replaced by `list`.
list_runner=()
if [[ "$runner_kind" == nextest ]]; then
    replaced=false
    for token in "${runner[@]}"; do
        if [[ "$token" == run && "$replaced" == false ]]; then
            list_runner+=(list)
            replaced=true
        else
            list_runner+=("$token")
        fi
    done
    if ! $replaced; then
        echo "FAIL: CARGO_TEST must invoke the nextest run subcommand: ${CARGO_TEST}" >&2
        exit 1
    fi
else
    list_runner=("${runner[@]}")
fi

# Print `<identity>\t<ignored>` for every test the runner collects. nextest
# identities are suite-qualified; cargo test lists bare test names and reports
# ignored tests through a second `--list --ignored` pass.
collect_tests() {
    local out="$1" enabled="$2"
    shift 2
    local cmd=("${list_runner[@]}" "$@")
    if (( enabled )); then
        cmd+=(--features "$feature_name")
    fi
    cmd+=(--locked)

    if [[ "$runner_kind" == nextest ]]; then
        "${cmd[@]}" --message-format json \
            | jq -r '
                ."rust-suites" | to_entries[] | .key as $suite
                | .value.testcases | to_entries[]
                | "\($suite)::\(.key)\t\(if .value.ignored then 1 else 0 end)"
            ' > "$out"
        return
    fi

    local listed ignored
    listed="$("${cmd[@]}" -- --list \
        | awk '/: test$/ { sub(/: test$/, ""); print }')"
    ignored="$("${cmd[@]}" -- --list --ignored \
        | awk '/: test$/ { sub(/: test$/, ""); print }')"
    awk '
        NR == FNR { if ($0 != "") seen_ignored[$0] = 1; next }
        $0 != "" { printf "%s\t%d\n", $0, ($0 in seen_ignored) }
    ' <(printf '%s\n' "$ignored") <(printf '%s\n' "$listed") > "$out"
}

check_guard() {
    local tmp="$1"
    awk -F '\t' -v feature="$feature_name" '
        FILENAME == ARGV[1] {
            before_raw[$1] = 1
            if ($2 == 0) before_exec[$1] = 1
            next
        }
        FILENAME == ARGV[2] {
            if (!($1 in before_raw) && $2 == 1) {
                ignored_added++
                print "FAIL: " feature " gated test is ignored: " $1 > "/dev/stderr"
            }
            if ($2 == 0 && !($1 in before_exec) && !($1 in added)) {
                added[$1] = 1
                added_count++
            }
            next
        }
        FILENAME == ARGV[3] && $2 == 0 {
            selected[$1] = 1
        }
        END {
            missing = 0
            for (key in added) {
                if (!(key in selected)) {
                    missing++
                    print "FAIL: " feature " gated test is not selected for execution: " key > "/dev/stderr"
                }
            }
            if (added_count == 0) {
                print "FAIL: " feature " added no executable tests" > "/dev/stderr"
            }
            if (added_count == 0 || ignored_added > 0 || missing > 0) {
                exit 1
            }
            printf "guard: %d %s-gated executable tests selected\n", added_count, feature
        }
    ' "$tmp/without" "$tmp/with" "$tmp/selected"
}

run_lane() {
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT

    # Compare the whole hares-core package with and without the feature, then
    # verify every feature-added executable test is selected by the lane's
    # four targets. A lane that compiles the feature but collects no added
    # executable tests (or only ignored tests, or tests in an unselected
    # target) fails closed instead of passing as an empty green run.
    collect_tests "$tmp/without" 0 -p hares-core
    collect_tests "$tmp/with" 1 -p hares-core
    collect_tests "$tmp/selected" 1 "${test_targets[@]}"

    check_guard "$tmp"
    rm -rf "$tmp"
    trap - EXIT

    exec "${runner[@]}" "${test_targets[@]}" --features "$feature_name" --locked --no-fail-fast
}

# Hermetic self-test of the collection guard and runner argv construction
# using a fake cargo on PATH; no network, wall-clock waits, or real build.
self_test() {
    local self
    self="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT
    mkdir -p "$tmp/bin"

    cat > "$tmp/bin/cargo" <<'PY'
#!/usr/bin/env python3
import json
import os
import sys

args = sys.argv[1:]
with open(os.environ["FAKE_CARGO_LOG"], "a", encoding="utf-8") as log:
    log.write(" ".join(args) + "\n")

scenario = os.environ["FAKE_CARGO_SCENARIO"]
is_nextest = "nextest" in args
is_list = ("list" in args) if is_nextest else ("--list" in args)
if is_list and os.environ.get("FAKE_CARGO_FAIL_LIST") == "1":
    print("fake cargo: collection failed", file=sys.stderr)
    raise SystemExit(1)
if is_nextest and "run" in args:
    print("fake nextest run")
    raise SystemExit(0)

feature = "experimental-scriptf" in args
selected = "--lib" in args or "--test" in args
ignored_only = "--ignored" in args

tests = [("hares-core", "base::ok", False), ("hares-core", "base::slow", True)]
if feature and scenario == "baseline":
    tests.append(("hares-core", "gated::ok", False))
elif feature and scenario == "ignored":
    tests.append(("hares-core", "gated::ignored", True))
elif feature and scenario == "unselected":
    tests.append(("hares-core", "gated::selected", False))
    tests.append(("hares-core::other_target", "gated::unselected", False))
if selected:
    tests = [t for t in tests if t[0] != "hares-core::other_target"]

if is_nextest:
    suites = {}
    for suite, name, ignored in tests:
        suites.setdefault(suite, {})[name] = {"kind": "test", "ignored": ignored}
    print(json.dumps({"rust-suites": {s: {"testcases": t} for s, t in suites.items()}}))
    raise SystemExit(0)

if ignored_only:
    tests = [t for t in tests if t[2]]
for _, name, _ in tests:
    print(f"{name}: test")
PY
    chmod +x "$tmp/bin/cargo"

    run_lane() {
        local log="$1" scenario="$2" cargo_test="$3"
        shift 3
        env PATH="$tmp/bin:$PATH" \
            CARGO_TEST="$cargo_test" \
            FAKE_CARGO_LOG="$log" \
            FAKE_CARGO_SCENARIO="$scenario" \
            "$@" \
            bash "$self"
    }

    expect_failure() {
        local name="$1" scenario="$2" cargo_test="$3" pattern="$4"
        shift 4
        local log="$tmp/log.$name" out="$tmp/out.$name"
        if run_lane "$log" "$scenario" "$cargo_test" "$@" >"$out" 2>&1; then
            echo "self-test FAIL: $name unexpectedly passed" >&2
            exit 1
        fi
        if ! grep -q "$pattern" "$out"; then
            echo "self-test FAIL: $name did not report: $pattern" >&2
            cat "$out" >&2
            exit 1
        fi
        if [[ -f "$log" ]] && grep -Eq '^(nextest run|test .*--no-fail-fast)' "$log"; then
            echo "self-test FAIL: $name reached test execution" >&2
            exit 1
        fi
    }

    expect_success() {
        local name="$1" scenario="$2" cargo_test="$3"
        shift 3
        local log="$tmp/log.$name" out="$tmp/out.$name"
        if ! run_lane "$log" "$scenario" "$cargo_test" "$@" >"$out" 2>&1; then
            echo "self-test FAIL: $name failed" >&2
            cat "$out" >&2
            exit 1
        fi
    }

    expect_failure empty empty "cargo nextest run" "added no executable tests"
    expect_failure ignored ignored "cargo nextest run" "gated test is ignored"
    expect_failure unselected unselected "cargo nextest run" "not selected for execution"
    expect_failure collection_failure baseline "cargo nextest run" "collection failed" \
        FAKE_CARGO_FAIL_LIST=1

    expect_success nextest baseline "cargo nextest run"
    grep -q 'guard: 1 experimental-scriptf-gated executable tests selected' "$tmp/out.nextest"
    diff -u - "$tmp/log.nextest" <<'EOF'
nextest list -p hares-core --locked --message-format json
nextest list -p hares-core --features experimental-scriptf --locked --message-format json
nextest list -p hares-core --lib --test bestest_strict_b8 --test wiring_properties --test natural_ventilation_stack --features experimental-scriptf --locked --message-format json
nextest run -p hares-core --lib --test bestest_strict_b8 --test wiring_properties --test natural_ventilation_stack --features experimental-scriptf --locked --no-fail-fast
EOF

    expect_success cargo baseline "cargo test"
    grep -q 'guard: 1 experimental-scriptf-gated executable tests selected' "$tmp/out.cargo"
    diff -u - "$tmp/log.cargo" <<'EOF'
test -p hares-core --locked -- --list
test -p hares-core --locked -- --list --ignored
test -p hares-core --features experimental-scriptf --locked -- --list
test -p hares-core --features experimental-scriptf --locked -- --list --ignored
test -p hares-core --lib --test bestest_strict_b8 --test wiring_properties --test natural_ventilation_stack --features experimental-scriptf --locked -- --list
test -p hares-core --lib --test bestest_strict_b8 --test wiring_properties --test natural_ventilation_stack --features experimental-scriptf --locked -- --list --ignored
test -p hares-core --lib --test bestest_strict_b8 --test wiring_properties --test natural_ventilation_stack --features experimental-scriptf --locked --no-fail-fast
EOF

    rm -rf "$tmp"
    trap - EXIT
    echo "self-test passed"
}

case "${1:-}" in
    --self-test)
        self_test
        ;;
    "")
        run_lane
        ;;
    *)
        echo "usage: $0 [--self-test]" >&2
        exit 2
        ;;
esac
