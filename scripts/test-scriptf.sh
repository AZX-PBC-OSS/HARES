#!/usr/bin/env bash
set -euo pipefail

# The hares-core test targets that carry tests gated behind the
# experimental-scriptf feature: the lib unit tests plus the three integration
# binaries. The feature is never enabled by another feature or by default.
test_targets=(
    -p hares-core
    --lib
    --test bestest_strict_b8
    --test wiring_properties
    --test natural_ventilation_stack
)

# Count the tests cargo collects for the selected targets. `cargo test --list`
# works whether or not cargo-nextest is installed.
count_listed_tests() {
    cargo test "${test_targets[@]}" --locked "$@" -- --list \
        | awk '/: test$/ { count += 1 } END { print count + 0 }'
}

without_feature="$(count_listed_tests)"
with_feature="$(count_listed_tests --features experimental-scriptf)"

# A lane that compiles the feature but collects none of its tests would pass
# as an empty green run. Comparing against the feature-off collection catches
# a dropped gate without pinning a test count or test names.
if (( with_feature <= without_feature )); then
    echo "FAIL: experimental-scriptf added no collected tests (${without_feature} without the feature, ${with_feature} with it)" >&2
    exit 1
fi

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

exec "${runner[@]}" "${test_targets[@]}" --features experimental-scriptf --locked --no-fail-fast
