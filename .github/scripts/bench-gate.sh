#!/usr/bin/env bash
# The benchmark regression gate's statistic, its interleaved pairing and
# its confirmation logic.
#
# The gate compares criterion's MEDIAN point estimate between the base
# tree's and the head tree's benchmark run. The median is robust to a
# runner stall: one stalled sample drags a mean far past any 20 percent
# gate (run 40633875876: 911.3 +/- 956.47us on
# rl_episode/batch_step/step_and_observe/16 while the identical
# per-element path at /64 and /256 measured 1.00 exactly) but barely
# moves a median.
#
# The comparison is PAIRED: base and head are separate binaries (each
# tree builds its own), and the rounds alternate base/head per benchmark
# so both sides sample the same environment. A sitting's environment is
# not constant (CPU steal, page-fault behaviour, allocator state), and a
# sequential base phase followed by a head phase charges every drift to
# the head: rl_step/dwelling_step_single measured 36.6us on the base and
# 3.5ms on the head of one job (a stable +9455 percent with a 3.4
# percent relative stddev) while the same two trees measure
# indistinguishable locally. The confirmation re-run could not catch it,
# because it re-ran in the same shifted sitting. Under the interleaved
# design both samples of a benchmark come from one round, so a drift
# lands on both sides of the round it starts in instead of being charged
# to whichever side runs second.
#
# The job screens with ONE interleaved round: the whole suite takes tens
# of minutes on the runner, and a run per side per round is the most the
# job's wall time affords. A flagged bench is real only if it
# reproduces: the confirmation re-runs exactly the flagged benchmarks
# (criterion's single positional FILTER argument, an anchored
# alternation of the flagged ids) in THREE fresh interleaved rounds,
# order flipped each round, and the job fails only when the median of the
# confirmation rounds' ratios also exceeds the threshold. The screen is
# one round wide, so its flag is a question; the confirmation's median is
# the answer.
#
# The ratio a benchmark is judged against is the ceiling of its OWN
# target, not one global threshold: the per-target accepted ceilings are
# recorded in ACCEPTED_RATIOS, next to the BENCH_TARGETS array they
# select from, and every target without an accepted ceiling gates at
# THRESHOLD_RATIO.
#
# Profile-explicit benchmark IDs: an unsuffixed dwelling benchmark ID is
# the Fast arm, kept byte-for-byte stable so it pairs like-for-like against
# the legacy base at 1.20. The same ID with a final `/accurate` segment is
# the Accurate arm under the same target and group. Pairing keys on the
# full criterion ID, so the two arms never cross-pair: on the introducing
# PR a new `/accurate` ID has no base sample and is reported unpaired (never
# gated); once the base carries it too, both arms pair and gate
# independently at the same threshold.
#
# Subcommands:
#   build-binaries <out-dir>
#       Build every managed runtime benchmark target this tree declares
#       and copy each executable into <out-dir> under its target name. Run from the
#       tree whose binaries are wanted. The targets and their owning
#       packages come from the tree's own cargo metadata, and the build
#       passes one explicit -p per package and one --bench per target:
#       never a workspace-wide selector, so the lib/bin test harnesses a
#       bare `cargo bench` links are not built. One parallel build is
#       attempted first, so codegen and linking run across the machine's
#       cores; only when that build fails does it fall back to one build
#       per target over the same package set (so one unbuildable target
#       cannot take the others' binaries with it). A target the tree does
#       not declare is a warning (an older base's fixtures may predate it)
#       and its benchmarks are reported unpaired, never silently compared.
#   check-all-benches
#       Compile every managed bench target (the runtime targets plus the
#       compile-only ones) with the same explicit -p/--bench selection.
#       Fails closed when cargo metadata fails, when two packages declare
#       the same bench name, when a managed target is absent, or when
#       cargo metadata declares a bench target not classified in
#       BENCH_TARGETS or COMPILE_ONLY_BENCH_TARGETS.
#   baseline-ready <base-sha>
#       Exit zero when the paired comparison has a baseline to run
#       against, nonzero (a skip, not a failure) with the reason when it
#       does not: an empty <base-sha> is a run with no baseline commit,
#       which never compares even when target/base-bench still holds
#       executables restored from a target cache, and a nonempty
#       baseline whose build produced no executable is the other skip.
#   rounds <first> <count> [filter]
#       Run <count> interleaved rounds, starting at round number <first>,
#       of every benchmark in target/base-bench and target/head-bench,
#       alternating the two sides per benchmark and flipping their order
#       each round. Every run passes --noplot (Criterion's discarded
#       SVG/HTML plots are not rendered) and logs a UTC ISO-8601 start and
#       end line naming the round, side, and target. Each round saves the
#       criterion baselines base-r<k> and head-r<k> and exports them to
#       target/bench-rounds/{base,head}-r<k>.json. The optional filter is
#       criterion's positional FILTER (the confirmation re-runs only the
#       flagged ids). A base-side binary may be absent or fail on an older
#       tree, leaving its benchmarks unpaired; a missing or failed head-side
#       binary fails the gate. An export that records no benchmark data is
#       an error, never a completed round. Run from the workspace root:
#       critcmp reads ./target/criterion, where the binaries write.
#   paired <base-1.json> <head-1.json> [<base-2.json> <head-2.json> ...]
#       Emit {"statistic", "threshold_ratio", "rounds", "regressions",
#       "unpaired"}: for every benchmark present in every round, the
#       median of its per-round head/base ratios and the median of each
#       side's round medians; a regression is a bench whose ratio median
#       exceeds the threshold. rel stddev and rel MAD are the head
#       side's round-to-round spread (the sitting's noise, measured in
#       the same rounds the ratio comes from; null on a one-round
#       screen). A bench without a sample in every round is listed under
#       "unpaired" and never gated. A round whose two exports carry
#       benchmark data but pair no benchmark with a readable estimate is
#       an ERROR: an export the comparison cannot read refuses the
#       verdict instead of reading as a clean comparison.
#   flag <baseline.json> <current.json> [median|mean]
#       The single-pair comparison (one base export against one current
#       export): the same ratio and threshold without the pairing. Kept
#       for a local one-off comparison; the gate uses paired.
#   filter <regressions.json>
#       Emit the single anchored alternation regex for criterion's
#       positional FILTER argument (empty when nothing is flagged).
#   table <regressions.json>
#       Emit one markdown row per flagged benchmark for the step summary.
#   test
#       Run the fixture matrix and assert the behavior end to end: a
#       clean pair, a poisoned mean with a fine median, a real
#       regression that reproduces on the confirmation rounds, a
#       single-round drift that must not flag, the recorded within-job
#       drift (a sequential base-then-head phase shift) that the paired
#       design absorbs, an unpaired new benchmark, and the profile-explicit
#       Fast/unsuffixed versus `/accurate` pairing rules. jq and bash only:
#       deciding the gate's verdict must never need a Rust build.
#
# critcmp --export shape (BurntSushi/critcmp src/data.rs):
#   {"name": ..., "benchmarks": {"<full_id>": {
#      "criterion_estimates_v1": {"mean"|"median"|"median_abs_dev"|"std_dev":
#        {"point_estimate": <f64 ns>, ...}, "slope": null|...}}}}

set -euo pipefail

THRESHOLD_RATIO="1.20"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# The benchmark targets the gate runs, in the order cargo benches them.
# One list, owned here, so the workflow names none of them.
BENCH_TARGETS=(
    single_building fleet fleet_snapshot rl_step rc_solver metrics_request
    rl_episode output_row_plan diagnostics_report thermal_step checkpoint
    invariant_cost borehole psychrometrics kiva_2d
)

# The bench targets the gate compiles but never runs: they prove the
# workspace's bench set stays compilable (the Python extension's benches),
# and no gated round measures them.
COMPILE_ONLY_BENCH_TARGETS=(rl_batch_step python_equipment)

# The per-target accepted ceilings: the ratio a target's benchmarks may
# hold before the gate calls it a regression. Every target absent from
# this map gates at the default THRESHOLD_RATIO above.
#
# The map holds no entries now. Previously, the RC layer-splitting change
# carried a temporary ceiling here for rl_episode and rl_step (2.30) until
# ISO 13786 ladder model reduction reclaimed that cost and brought every
# benchmark back within the default threshold. The mechanism stays as the
# disposition path for any future deliberate hot-path cost: an entry
# records the measured ratio and the justification for accepting it.
declare -A ACCEPTED_RATIOS=()

# Profile-explicit benchmark IDs: unsuffixed dwelling benchmark IDs are the
# Fast arm paired byte-for-byte against legacy base; a final `/accurate`
# segment names the Accurate arm of the same target and group. The paired
# comparison below keys on the full criterion ID, so an unsuffixed ID and
# its `/accurate` sibling never cross-pair.
#
# One target's ceiling: its accepted ratio from ACCEPTED_RATIOS, the
# default THRESHOLD_RATIO when it carries none.
threshold_for() {
    local target="$1"
    printf '%s' "${ACCEPTED_RATIOS[$target]:-$THRESHOLD_RATIO}"
}

# The ceilings as one JSON map keyed by the bench TARGET's name, every
# target in BENCH_TARGETS carrying an entry: its accepted ratio, or the
# default filled from THRESHOLD_RATIO. The comparisons look the entry
# key's first path component up here.
ceiling_map() {
    local target
    for target in "${BENCH_TARGETS[@]}"; do
        printf '%s\t%s\n' "$target" "$(threshold_for "$target")"
    done | jq -Rn '
        [ inputs | split("\t") | { key: .[0], value: (.[1] | tonumber) } ]
        | from_entries'
}

# The one ratio program both comparisons share. $stat selects the
# estimate (median in the gate, mean only in the test matrix to show the
# old false positive).
# shellcheck disable=SC2016 # the single-quoted jq program's $stat/$base/$curr are jq variables, not shell
JQ_RATIOS='
def median:
  sort as $s
  | ($s | length) as $n
  | if $n == 0 then null
    elif ($n % 2) == 1 then $s[($n - 1) / 2]
    else (($s[$n / 2 - 1] + $s[$n / 2]) / 2)
    end;

def mean: if length == 0 then null else add / length end;

def re_escape: gsub("(?<c>[\\[\\]{}().*+?|^$\\\\])"; "\\\(.c)");

# One entry per benchmark both documents carry, with the current over
# baseline ratio.
def ratios($base; $curr; $stat):
  [ $base.benchmarks | to_entries[] |
    . as $entry |
    ($entry.value.criterion_estimates_v1[$stat].point_estimate) as $bns |
    ($curr.benchmarks[$entry.key].criterion_estimates_v1[$stat].point_estimate) as $cns |
    select($bns != null and $cns != null and $bns > 0) |
    { name: $entry.key, baseline_ns: $bns, current_ns: $cns, ratio: ($cns / $bns) } ];
'

# Single pair: every benchmark over its own target's ceiling, with the
# current run's own uncertainty (criterion's std_dev and median_abs_dev
# over the current estimate, from the same JSON, so a verdict
# attributes itself). A benchmark's target is the entry key's first
# path component (the key is the full bench id:
# rl_episode/batch_step/step_and_observe/64). The export's
# criterion group_id is criterion's own group label and is never
# consulted: the live export carries the group PATH the bench declares
# (measured rl_episode/batch_step, the group c.benchmark_group names),
# which is not the target's name, so a lookup keyed on it misses every
# per-target ceiling and falls back to the global threshold (the
# accepted ceilings never applied on the live export's shape). The
# target's ceiling comes from the accepted ceilings' map, the default
# when the map holds none.
run_flag() {
    local base="$1" curr="$2" stat="$3"
    jq -n \
        --arg stat "$stat" \
        --argjson ratio "$THRESHOLD_RATIO" \
        --argjson ceilings "$(ceiling_map)" \
        --slurpfile base "$base" \
        --slurpfile curr "$curr" \
        "$JQ_RATIOS"'
        ratios($base[0]; $curr[0]; $stat) as $rows
        | if ($rows | length) == 0
             and (((($base[0].benchmarks // {}) | length) > 0)
                  or ((($curr[0].benchmarks // {}) | length) > 0))
          then error("flag: the exports carry benchmark data but pair no benchmark with a readable \($stat) estimate: the comparison refuses the verdict instead of reading clean")
          else . end
        | {
          statistic: $stat,
          threshold_ratio: $ratio,
          regressions:
            [ $rows[] |
              . as $r |
              ($r.name | split("/")[0]) as $group |
              ($ceilings[$group] // $ratio) as $ceiling |
              select(.ratio > $ceiling) |
              {
                name: $r.name,
                group: $group,
                ceiling: $ceiling,
                baseline_ns: $r.baseline_ns,
                current_ns: $r.current_ns,
                pct_slower: (((($r.ratio - 1) * 1000) | round) / 10),
                re: ($r.name | re_escape),
                rel_stddev_pct: ((((($curr[0].benchmarks[$r.name].criterion_estimates_v1.std_dev.point_estimate // 0) / $r.current_ns) * 1000) | round) / 10),
                rel_mad_pct: ((((($curr[0].benchmarks[$r.name].criterion_estimates_v1.median_abs_dev.point_estimate // 0) / $r.current_ns) * 1000) | round) / 10)
              } ]
        }'
}

# The paired comparison: the documents arrive alternating base/head, one
# pair per round. The statistic is the median of the per-round ratios;
# a benchmark missing from any round is reported, not gated. Each
# benchmark is judged by its own target's ceiling: the target is the
# entry key's first path component (the export's criterion group_id is
# the group PATH the bench declares, not the target's name, and never
# keys the map), the default when the ceilings' map holds none.
run_paired() {
    local stat="median"
    jq -s \
        --arg stat "$stat" \
        --argjson ratio "$THRESHOLD_RATIO" \
        --argjson ceilings "$(ceiling_map)" \
        "$JQ_RATIOS"'
        def rel_stddev_pct:
          length as $n
          | mean as $m
          | if $n < 2 or $m <= 0 then 0
            else (((((map((. - $m) * (. - $m)) | add / $n) | sqrt) / $m) * 1000) | round) / 10
            end;

        def rel_mad_pct:
          median as $md
          | if $md <= 0 then 0
            else (((map((. - $md) | fabs) | median) / $md) * 1000 | round) / 10
            end;

        . as $docs
        | if ($docs | length) % 2 != 0 or ($docs | length) == 0 then
            error("paired needs an even number of export documents, alternating base/head")
          else . end
        | [ range(0; $docs | length; 2) | ratios($docs[.]; $docs[. + 1]; $stat) ] as $rounds
        | [ range(0; $rounds | length) as $k
            | select(($rounds[$k] | length) == 0
                     and (((($docs[$k * 2].benchmarks // {}) | length) > 0)
                          or ((($docs[$k * 2 + 1].benchmarks // {}) | length) > 0)))
            | $k + 1 ] as $unreadable
        | if ($unreadable | length) > 0
          then error("paired: round(s) \($unreadable | join(", ")) yield no benchmark with a readable \($stat) estimate although their exports carry data: the comparison refuses the verdict instead of reading clean")
          else . end
        | ($rounds | length) as $n_rounds
        | [ ($rounds | map(map(.name)) | add | unique)[] as $name
            | [ $rounds[] | .[] | select(.name == $name) ] as $hits
            | ($hits | map(.current_ns)) as $head_ns
            | { name: $name,
                samples: ($hits | length),
                ratio: ($hits | map(.ratio) | median),
                baseline_ns: ($hits | map(.baseline_ns) | median),
                current_ns: ($head_ns | median),
                per_round_pct: ($hits | map(((.ratio - 1) * 1000 | round) / 10)),
                rel_stddev_pct: ($head_ns | if length < 2 then null else rel_stddev_pct end),
                rel_mad_pct: ($head_ns | if length < 2 then null else rel_mad_pct end) } ] as $scored
        | [ $docs[] | .benchmarks | keys[] ] | unique as $all_names
        | [ $scored[] | select(.samples == $n_rounds) | .name ] as $gated
        | { statistic: $stat,
            threshold_ratio: $ratio,
            rounds: $n_rounds,
            regressions:
              [ $scored[] |
                . as $s |
                ($s.name | split("/")[0]) as $group |
                ($ceilings[$group] // $ratio) as $ceiling |
                select(.samples == $n_rounds and .ratio > $ceiling) |
                { name: .name,
                  group: $group,
                  ceiling: $ceiling,
                  baseline_ns: .baseline_ns,
                  current_ns: .current_ns,
                  pct_slower: ((((.ratio - 1) * 1000) | round) / 10),
                  per_round_pct: .per_round_pct,
                  re: (.name | re_escape),
                  rel_stddev_pct: .rel_stddev_pct,
                  rel_mad_pct: .rel_mad_pct } ],
            unpaired: [ $all_names[] | select(. as $n | ($gated | index($n)) == null) ] }' "$@"
}

cmd_flag() {
    local base="$1" curr="$2" stat="${3:-median}"
    case "$stat" in
        median|mean) ;;
        *) echo "statistic must be median or mean, got: $stat" >&2; exit 2 ;;
    esac
    run_flag "$base" "$curr" "$stat"
}

cmd_paired() {
    if [ "$#" -lt 2 ] || [ $(( $# % 2 )) -ne 0 ]; then
        echo "paired needs base/head export pairs: paired <base-1> <head-1> [<base-2> <head-2> ...]" >&2
        exit 2
    fi
    run_paired "$@"
}

# Extract every bench target this tree declares, one `name<TAB>package`
# line per target, from the tree's own cargo metadata. The owning package
# is what `-p` needs; a name two packages share cannot be selected by
# `--bench <name>`, so it is an error rather than a silent pick. A
# metadata failure fails closed: the gate never guesses its target set.
discover_bench_targets() {
    local metadata
    if ! metadata="$(cargo metadata --locked --no-deps --format-version 1)"; then
        echo "::error::cargo metadata failed: cannot discover this tree's bench targets" >&2
        return 1
    fi
    jq -r '
        [ .packages[] | .name as $pkg
          | .targets[] | select(.kind | index("bench"))
          | { name: .name, package: $pkg } ]
        | ([ .[].name ] | group_by(.) | map(select(length > 1) | .[0])) as $dups
        | if ($dups | length) > 0
          then error("duplicate bench target name(s) across packages: \($dups | join(", "))")
          else . end
        | .[] | "\(.name)\t\(.package)"' <<<"$metadata"
}

# Extract the executable each named target's bench compiler-artifact
# record carries from one cargo JSON message stream and copy it into
# <out> under the target's name. A target the stream does not carry is a
# warning (the tree may predate it) and its benchmarks are reported
# unpaired, never silently compared. Echoes the number of binaries
# copied.
copy_bench_binaries() {
    local manifest="$1" out="$2"
    shift 2
    local copied=0 target exe
    for target in "$@"; do
        exe="$(jq -r --arg t "$target" '
            select(.reason == "compiler-artifact"
                   and .executable != null
                   and .target.name == $t
                   and (.target.kind | index("bench")))
            | .executable' <<<"$manifest" | tail -1)"
        if [ -z "$exe" ] || [ "$exe" = "null" ]; then
            echo "::warning::bench target '$target' produced no executable: its benchmarks are unpaired" >&2
            continue
        fi
        if ! cp -f "$exe" "$out/$target"; then
            echo "::error::failed to copy bench target '$target' into $out" >&2
            return 1
        fi
        copied=$((copied + 1))
    done
    printf '%s' "$copied"
}

cmd_build_binaries() {
    local out="${1:?build-binaries needs an output directory}"
    mkdir -p "$out"

    # The output directory can be restored from a target cache. Remove every
    # managed name before any fallible discovery so a failed build cannot
    # leave an earlier tree's executable available for a paired round.
    local target
    for target in "${BENCH_TARGETS[@]}"; do
        if ! rm -f "$out/$target"; then
            echo "failed to clear the old bench target '$target' from $out" >&2
            return 1
        fi
    done

    # This tree's own bench targets: the base checkout can predate a target
    # the head adds, and only the targets the tree declares can be built
    # here. The mapping also fails closed on a name two packages share,
    # which no `--bench <name>` selection could disambiguate.
    local discovery
    if ! discovery="$(discover_bench_targets)"; then
        return 1
    fi
    local -A package_of=()
    local name package
    while IFS=$'\t' read -r name package; do
        [ -n "$name" ] || continue
        package_of["$name"]="$package"
    done <<<"$discovery"

    # On x86_64, stabilize function, loop, and branch alignment to 64-byte
    # cache/op-cache lines symmetrically across both base and head binaries so
    # unrelated code-size shifts do not move tight microbenchmark loops across
    # 64-byte L1I/op-cache or 32-byte DSB/JCC-erratum boundaries.
    local bench_rustflags="${RUSTFLAGS:-}"
    if [ "$(uname -m)" = "x86_64" ]; then
        bench_rustflags="${bench_rustflags:+$bench_rustflags }-C llvm-args=--align-all-functions=6 -C llvm-args=--align-loops=64 -C llvm-args=--x86-align-branch-boundary=32 -C llvm-args=--x86-align-branch=fused+jcc+jmp"
    fi

    # The present runtime targets and the deduplicated packages that own
    # them, in BENCH_TARGETS order. A target this tree does not declare is
    # warned here, once, and never enters either flag list: an older base
    # keeps the remaining targets on the parallel fast path.
    local present_targets=() pkg_flags=() bench_flags=() seen_pkgs=" "
    for target in "${BENCH_TARGETS[@]}"; do
        if [ -z "${package_of[$target]:-}" ]; then
            echo "::warning::bench target '$target' does not exist here: its benchmarks are unpaired" >&2
            continue
        fi
        present_targets+=("$target")
        bench_flags+=(--bench "$target")
        package="${package_of[$target]}"
        case "$seen_pkgs" in
            *" $package "*) ;;
            *) seen_pkgs="$seen_pkgs$package "; pkg_flags+=(-p "$package") ;;
        esac
    done

    if [ "${#present_targets[@]}" -eq 0 ]; then
        echo "no managed bench target exists in this tree: nothing to build" >&2
        return 1
    fi

    # Fast path: one parallel build of every present target. Both this path
    # and the fallback below pass the same deduplicated -p package set, so
    # feature unification cannot diverge between them; cargo selects the
    # named bench targets from those packages.
    local manifest copied=0
    if manifest="$(RUSTFLAGS="$bench_rustflags" cargo bench --no-run --message-format=json --locked "${pkg_flags[@]}" "${bench_flags[@]}")"; then
        if ! copied="$(copy_bench_binaries "$manifest" "$out" "${present_targets[@]}")"; then
            return 1
        fi
    else
        # Fallback: a build one target's failure takes down must not take
        # the other targets' binaries with it. Build and extract one target
        # at a time over the same package set; a target that does not build
        # is a warning and its benchmarks are reported unpaired.
        local target_copied
        for target in "${present_targets[@]}"; do
            if ! manifest="$(RUSTFLAGS="$bench_rustflags" cargo bench --no-run --message-format=json --locked "${pkg_flags[@]}" --bench "$target")"; then
                echo "::warning::bench target '$target' does not build here: its benchmarks are unpaired" >&2
                continue
            fi
            if ! target_copied="$(copy_bench_binaries "$manifest" "$out" "$target")"; then
                return 1
            fi
            copied=$((copied + target_copied))
        done
    fi

    if [ "$copied" -eq 0 ]; then
        echo "no benchmark binaries built into $out" >&2
        return 1
    fi
    echo "built $copied benchmark binaries into $out"
}

# Compile the workspace's whole managed bench set with the same explicit
# -p/--bench selection build-binaries uses, and nothing else: no alignment
# RUSTFLAGS, no binary copying, and no lib or bin test harness. This is the
# cheap bench-check gate, so a missing managed target, an unclassified
# metadata bench target, or a metadata failure all fail closed rather than
# silently narrowing what compiled.
cmd_check_all_benches() {
    local discovery
    if ! discovery="$(discover_bench_targets)"; then
        return 1
    fi
    local -A package_of=()
    local name package
    while IFS=$'\t' read -r name package; do
        [ -n "$name" ] || continue
        package_of["$name"]="$package"
    done <<<"$discovery"

    local managed=("${BENCH_TARGETS[@]}" "${COMPILE_ONLY_BENCH_TARGETS[@]}")
    local -A is_managed=()
    local missing=()
    local target
    for target in "${managed[@]}"; do
        is_managed["$target"]=1
        if [ -z "${package_of[$target]:-}" ]; then
            missing+=("$target")
        fi
    done
    if [ "${#missing[@]}" -gt 0 ]; then
        echo "::error::managed bench target(s) absent from cargo metadata: ${missing[*]}" >&2
        return 1
    fi

    local unclassified=()
    for name in "${!package_of[@]}"; do
        if [ -z "${is_managed[$name]:-}" ]; then
            unclassified+=("$name")
        fi
    done
    if [ "${#unclassified[@]}" -gt 0 ]; then
        local sorted_unclassified
        sorted_unclassified="$(printf '%s\n' "${unclassified[@]}" | sort | tr '\n' ' ')"
        sorted_unclassified="${sorted_unclassified% }"
        echo "::error::unclassified bench target(s) in cargo metadata (add each to BENCH_TARGETS or COMPILE_ONLY_BENCH_TARGETS): $sorted_unclassified" >&2
        return 1
    fi

    local pkg_flags=() bench_flags=() seen_pkgs=" "
    for target in "${managed[@]}"; do
        bench_flags+=(--bench "$target")
        package="${package_of[$target]}"
        case "$seen_pkgs" in
            *" $package "*) ;;
            *) seen_pkgs="$seen_pkgs$package "; pkg_flags+=(-p "$package") ;;
        esac
    done

    cargo bench --no-run --locked "${pkg_flags[@]}" "${bench_flags[@]}"
}

# Whether this run has a baseline to compare against. The baseline's
# commit is the single source of truth: a run with no baseline commit (an
# empty BASE_SHA on workflow_dispatch or an all-zero push BEFORE) never
# compares, even when target/base-bench still holds executables restored
# from a target cache. A nonempty baseline whose build produced no
# executable is the other skip. Prints the reason and returns nonzero to
# skip, zero to compare.
cmd_baseline_ready() {
    local base_sha="${1:-}"
    if [ -z "$base_sha" ]; then
        echo "::notice::No baseline commit for this run: comparison skipped"
        return 1
    fi
    if [ -z "$(find target/base-bench -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]; then
        echo "::notice::No baseline benchmark binaries could be built at the base commit: comparison skipped"
        return 1
    fi
    return 0
}

cmd_rounds() {
    local first="${1:?rounds needs a first round number}"
    local count="${2:?rounds needs a round count}"
    local filter="${3:-}"
    local bin_dir_base="target/base-bench"
    local bin_dir_head="target/head-bench"
    local out="target/bench-rounds"
    [ -d "$bin_dir_head" ] || { echo "no head bench binaries at $bin_dir_head" >&2; return 2; }
    [ -d "$bin_dir_base" ] || { echo "no base bench binaries at $bin_dir_base" >&2; return 2; }
    mkdir -p "$out"

    local k r side target last
    last=$((first + count - 1))
    # rust-cache restores target/criterion. Remove only the baselines this
    # invocation owns so a missing or failed run cannot export an earlier
    # sitting's numbers; unrelated local baselines stay untouched.
    for ((r = first; r <= last; r++)); do
        if [ -d target/criterion ]; then
            find target/criterion -type d \
                \( -name "base-r$r" -o -name "head-r$r" \) \
                -prune -exec rm -rf -- {} +
        fi
    done

    for ((k = first; k <= last; k++)); do
        for target in "${BENCH_TARGETS[@]}"; do
            # Odd rounds run base then head, even rounds the reverse: a
            # positional effect (the sitting's own warm-up, a co-tenant
            # arriving) lands on the second side of its own round instead
            # of accumulating on one side across the job. An odd round
            # count cannot balance the two orders exactly (the
            # confirmation's three rounds run head-first twice and
            # base-first once); what survives is one round's positional
            # effect, and the spread columns report exactly that
            # round-to-round movement.
            if [ $((k % 2)) -eq 1 ]; then
                for side in base head; do
                    run_round "$side" "$target" "$k" "$filter"
                done
            else
                for side in head base; do
                    run_round "$side" "$target" "$k" "$filter"
                done
            fi
        done
    done

    for ((r = first; r <= last; r++)); do
        for side in base head; do
            local f="$out/$side-r$r.json"
            # A critcmp that exits 0 having recorded nothing (a truncated
            # write) or a document whose shape it cannot read leaves no
            # count below: both are missing data, never a clean round.
            local recorded=0
            if critcmp --export "$side-r$r" > "$f" 2>/dev/null; then
                recorded="$(jq -r '(.benchmarks // {}) | length' "$f" 2>/dev/null)" \
                    || recorded=0
            fi
            if [ -z "$recorded" ] || [ "$recorded" -eq 0 ]; then
                echo "::error::no $side benchmark data was recorded for round $r" >&2
                return 1
            fi
        done
    done
    echo "wrote the base and head exports for rounds $(seq -s, "$first" "$last") to $out"
}

run_round() {
    local side="$1" target="$2" round="$3" filter="${4:-}"
    local bin="target/$side-bench/$target"
    if [ ! -x "$bin" ]; then
        # An older base tree may predate the target; the current tree must
        # always run every managed benchmark or the gate is not evidence.
        if [ "$side" = head ]; then
            echo "::error::head/$target has no binary: the current benchmark did not run" >&2
            return 1
        fi
        echo "::warning::base/$target has no binary: its benchmarks are unpaired this round" >&2
        return 0
    fi
    local args=(--bench --noplot --save-baseline "$side-r$round")
    if [ -n "$filter" ]; then
        args+=("$filter")
    fi
    # One UTC ISO-8601 start and end line per (round, side, target): the pair
    # is the per-target duration record, so a slow or stalled target is
    # auditable from the job log instead of inferred from the whole step.
    printf '== %s round %s start %s/%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$round" "$side" "$target"
    local rc=0
    "$bin" "${args[@]}" || rc=$?
    printf '== %s round %s end %s/%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$round" "$side" "$target"
    if [ "$rc" -ne 0 ]; then
        if [ "$side" = head ]; then
            echo "::error::head/$target failed in round $round: the current benchmark did not run" >&2
            return 1
        fi
        echo "::warning::base/$target failed in round $round: its benchmarks are unpaired this round" >&2
    fi
}

cmd_filter() {
    local payload="${1:-$(cat)}"
    jq -r '
      if (.regressions | length) == 0 then ""
      else "^(?:" + ([.regressions[].re] | join("|")) + ")$"
      end' <<<"$payload"
}

cmd_table() {
    local payload="${1:-$(cat)}"
    echo '| benchmark | baseline median (ns) | current median (ns) | delta | per-round (head/base) | rel stddev | rel MAD |'
    echo '|---|---:|---:|---:|---|---:|---:|'
    jq -r '
      def signed_pct: if . >= 0 then "+\(.)%" else "\(.)%" end;
      .regressions[] |
      "| `\(.name)` | \(.baseline_ns) | \(.current_ns) | \(.pct_slower | signed_pct) | \((.per_round_pct // []) as $r | if ($r | length) == 0 then "n/a" else ([$r[] | select(. != null) | signed_pct] | join(", ")) end) | \(if .rel_stddev_pct == null then "n/a" else "\(.rel_stddev_pct)%" end) | \(if .rel_mad_pct == null then "n/a" else "\(.rel_mad_pct)%" end) |"' <<<"$payload"
}

cmd_test() {
    local fx="$SCRIPT_DIR/fixtures"
    local failures=0 pass=0
    local scratch
    scratch="$(mktemp -d)"
    # shellcheck disable=SC2064
    trap "rm -rf '$scratch'" RETURN

    check() {
        local label="$1" expect="$2" got="$3"
        if [ "$expect" = "$got" ]; then
            echo "PASS  $label (got $got)"
            pass=$((pass + 1))
        else
            echo "FAIL  $label (expected $expect, got $got)"
            failures=$((failures + 1))
        fi
    }

    count() { jq '.regressions | length'; }
    names() { jq -r '[.regressions[].name] | sort | join(",")'; }

    # One round's export: every criterion estimate of the source scaled by
    # the factor. The knob models whatever moved the sitting: a code
    # change (both sides of a pair) or an environment shift (both sides
    # from the round it starts in).
    scale() {
        jq --argjson s "$2" '
          .benchmarks |= with_entries(
            .value.criterion_estimates_v1 |= with_entries(
              if .value == null then . else .value.point_estimate *= $s end
            )
          )' "$1" > "$3"
    }

    echo "== fixture matrix =="

    # 1. Clean pair: nothing flagged under either statistic.
    check "clean pair, median" 0 \
        "$(run_flag "$fx/clean-baseline.json" "$fx/clean-current.json" median | count)"
    check "clean pair, mean" 0 \
        "$(run_flag "$fx/clean-baseline.json" "$fx/clean-current.json" mean | count)"

    # 2. The recorded false positive: the current mean is poisoned by a
    #    runner stall, the median is fine, /64 and /256 are at 1.00
    #    exactly. The old mean gate flags +30.3%; the median gate must
    #    pass. The fixtures carry the metrics_request group (a
    #    default-ceiling target): the pair must prove the statistic
    #    machinery at the DEFAULT threshold, not under any accepted
    #    ceiling.
    check "poisoned mean fixture reproduces the old mean-gate false positive" 1 \
        "$(run_flag "$fx/poisoned-baseline.json" "$fx/poisoned-current.json" mean | count)"
    check "poisoned mean fixture: old gate flags the recorded bench" \
        "metrics_request/batch_step/step_and_observe/16" \
        "$(run_flag "$fx/poisoned-baseline.json" "$fx/poisoned-current.json" mean | names)"
    check "poisoned mean fixture: old gate records +30.3%" "30.3" \
        "$(run_flag "$fx/poisoned-baseline.json" "$fx/poisoned-current.json" mean | jq -r '.regressions[0].pct_slower')"
    check "poisoned mean fixture, median" 0 \
        "$(run_flag "$fx/poisoned-baseline.json" "$fx/poisoned-current.json" median | count)"

    # 3. The recorded within-job drift: a sitting whose environment
    #    shifts after round 1 (the shift holds for the rest of the job).
    #    The sequential design charged the whole shift to the head: base
    #    round 1 at 1x, head round 3 at 96x is +9500 percent, the shape
    #    of the rl_step/dwelling_step_single flag this gate's pairing
    #    exists to stop. The paired design sees the same 96/95 ratio in
    #    the shifted rounds it shares with the base.
    scale "$fx/clean-baseline.json" 1 "$scratch/base-r1.json"
    scale "$fx/clean-baseline.json" 1 "$scratch/head-r1.json"
    scale "$fx/clean-baseline.json" 95 "$scratch/base-r2.json"
    scale "$fx/clean-baseline.json" 96 "$scratch/head-r2.json"
    scale "$fx/clean-baseline.json" 95 "$scratch/base-r3.json"
    scale "$fx/clean-baseline.json" 96 "$scratch/head-r3.json"

    local drift_seq drift_paired
    drift_seq="$(run_flag "$scratch/base-r1.json" "$scratch/head-r3.json" median)"
    drift_paired="$(run_paired "$scratch/base-r1.json" "$scratch/head-r1.json" \
        "$scratch/base-r2.json" "$scratch/head-r2.json" \
        "$scratch/base-r3.json" "$scratch/head-r3.json")"
    check "sequential phases reproduce the recorded drift as a flag" 3 \
        "$(count <<<"$drift_seq")"
    check "sequential phases record the drift's magnitude" "+9500" \
        "$(jq -r '.regressions[0].pct_slower | "+\(.)"' <<<"$drift_seq")"
    check "interleaved pairing absorbs the within-job drift: 0 flags" 0 \
        "$(count <<<"$drift_paired")"
    check "interleaved pairing reports the rounds it compared" 3 \
        "$(jq -r '.rounds' <<<"$drift_paired")"

    # The screen is one round, and it pairs its own samples: the same
    # round's base and head agree, and the spread columns report n/a
    # rather than a fabricated 0.0 (one round has no round-to-round
    # spread).
    local screen
    screen="$(run_paired "$scratch/base-r1.json" "$scratch/head-r1.json")"
    check "one-round screen pairs its own samples: 0 flags" 0 "$(count <<<"$screen")"
    check "one-round screen reports one round" 1 "$(jq -r '.rounds' <<<"$screen")"

    # 4. A real regression: the committed pair's two slower benches
    #    (+29.5 and +27.7 percent by the fixture's own medians),
    #    repeated in every round. All rounds agree, so the paired median
    #    flags; the confirmation rounds (4-6) repeat it, and the job fails.
    #    The renamed group sorts the batch_step bench first, so [0] is
    #    its own delta, not the encode bench's.
    local r
    for r in 1 2 3 4 5 6; do
        cp "$fx/real-baseline.json" "$scratch/rbase-r$r.json"
        cp "$fx/real-confirmed.json" "$scratch/rhead-r$r.json"
    done
    local real_paired real_confirmed
    real_paired="$(run_paired "$scratch/rbase-r1.json" "$scratch/rhead-r1.json" \
        "$scratch/rbase-r2.json" "$scratch/rhead-r2.json" \
        "$scratch/rbase-r3.json" "$scratch/rhead-r3.json")"
    real_confirmed="$(run_paired "$scratch/rbase-r4.json" "$scratch/rhead-r4.json" \
        "$scratch/rbase-r5.json" "$scratch/rhead-r5.json" \
        "$scratch/rbase-r6.json" "$scratch/rhead-r6.json")"
    check "real regression: every paired round flags" 2 "$(count <<<"$real_paired")"
    check "real regression: the ratio median records the fixture's delta" "29.5" \
        "$(jq -r '.regressions[0].pct_slower' <<<"$real_paired")"
    check "real regression: the per-round ratios agree" "29.5,29.5,29.5" \
        "$(jq -r '.regressions[0].per_round_pct | map(tostring) | join(",")' <<<"$real_paired")"
    check "real regression: confirmation rounds still flag (job fails)" 2 \
        "$(count <<<"$real_confirmed")"
    check "real regression: confirmation flags the same benches" \
        "$(names <<<"$real_paired")" "$(names <<<"$real_confirmed")"

    # 5. A shifted round is not a regression: it moved both sides of its
    #    own round, so the ratio it carries is still 1.00. The round rides
    #    on the drift scenario's files (round 3 still carries the 95/96
    #    shift), and the median of the three per-round ratios is still
    #    1.00; the sequential view of the same data (round 1's base
    #    against round 2's head) is +50 percent.
    scale "$fx/clean-baseline.json" 1.5 "$scratch/base-r2.json"
    scale "$fx/clean-baseline.json" 1.5 "$scratch/head-r2.json"
    local one_round one_round_seq
    one_round="$(run_paired "$scratch/base-r1.json" "$scratch/head-r1.json" \
        "$scratch/base-r2.json" "$scratch/head-r2.json" \
        "$scratch/base-r3.json" "$scratch/head-r3.json")"
    one_round_seq="$(run_flag "$scratch/base-r1.json" "$scratch/head-r2.json" median)"
    check "one shifted round does not flag" 0 "$(count <<<"$one_round")"
    check "one shifted round leaves every bench paired" 0 \
        "$(jq -r '.unpaired | length' <<<"$one_round")"
    check "the same shift through sequential phases reads +50%" "+50" \
        "$(jq -r '.regressions[0].pct_slower | "+\(.)"' <<<"$one_round_seq")"

    # 6. The job's whole flow: a screen round whose pair caught a drift
    #    mid-pair flags (+50 percent above), and the confirmation rounds
    #    pair the same trees three more times and clear it, so the job
    #    passes.
    local screen_flag
    screen_flag="$(run_paired "$scratch/base-r1.json" "$scratch/head-r2.json")"
    check "screen flags a drift that split its own pair" 3 \
        "$(count <<<"$screen_flag")"
    check "one-round table reports no round spread" 3 \
        "$(cmd_table <<<"$screen_flag" | grep -c '| n/a | n/a |')"
    for r in 4 5 6; do
        cp "$fx/clean-baseline.json" "$scratch/cbase-r$r.json"
        cp "$fx/clean-current.json" "$scratch/chead-r$r.json"
    done
    local cleared
    cleared="$(run_paired "$scratch/cbase-r4.json" "$scratch/chead-r4.json" \
        "$scratch/cbase-r5.json" "$scratch/chead-r5.json" \
        "$scratch/cbase-r6.json" "$scratch/chead-r6.json")"
    check "first-pass flag cleared on confirmation: 0 flags (job passes)" 0 \
        "$(count <<<"$cleared")"

    # 7. An unpaired benchmark (new on the head side, so no base sample)
    #    is reported and never gated: it has no ratio to judge.
    jq '.benchmarks["rl_step/new_bench"] = .benchmarks["single_building/simulate/16"]' \
        "$scratch/head-r1.json" > "$scratch/head-r1-new.json"
    local unpaired
    unpaired="$(run_paired "$scratch/base-r1.json" "$scratch/head-r1-new.json" \
        "$scratch/base-r3.json" "$scratch/head-r3.json")"
    check "unpaired benchmark is listed" "rl_step/new_bench" \
        "$(jq -r '.unpaired | join(",")' <<<"$unpaired")"
    check "unpaired benchmark is not gated" 0 \
        "$(jq -r '[.regressions[] | select(.name == "rl_step/new_bench")] | length' <<<"$unpaired")"

    # 8. The confirmation filter re-runs ONLY the flagged benchmarks: it
    #    matches every flagged id (including metacharacters and an
    #    apostrophe in the id) and no clean id.
    local bench_filter
    bench_filter="$(cmd_filter <<<"$real_paired")"
    local flagged_match clean_match
    flagged_match="$(jq -r --arg f "$bench_filter" '
        [ .regressions[].name | select(test($f)) ] | length' <<<"$real_paired")"
    check "confirmation filter matches every flagged id" "2" "$flagged_match"
    clean_match="$(jq -n --arg f "$bench_filter" --slurpfile base "$fx/real-baseline.json" \
        '[ $base[0].benchmarks | keys[] | select(test($f)) ] | length')"
    check "confirmation filter matches exactly the flagged baseline keys" "2" "$clean_match"
    check "confirmation filter does not match the unflagged bench" 0 \
        "$(jq -n --arg f "$bench_filter" 'if ("single_building/simulate/16" | test($f)) then 1 else 0 end')"
    check "confirmation filter is anchored and alternated" 1 \
        "$(case "$bench_filter" in '^(?:'*) case "$bench_filter" in *')$') echo 1;; *) echo 0;; esac;; *) echo 0;; esac)"

    # 9. The table renders both sides' medians, the delta, the per-round
    #    ratios and the head side's round-to-round spread.
    local table_out
    table_out="$(cmd_table <<<"$real_confirmed")"
    check "table renders the flagged bench" 1 \
        "$(grep -c 'metrics_request/batch_step/step_and_observe' <<<"$table_out")"
    check "table renders the baseline median" 1 \
        "$(grep -c '| 698900' <<<"$table_out")"
    check "table renders the per-round column" 1 \
        "$(grep -c 'per-round (head/base)' <<<"$table_out")"
    check "table renders the rel stddev column" 1 \
        "$(grep -c 'rel stddev' <<<"$table_out")"

    # 9b. A per-round ratio below 1.00 is a negative delta and must carry
    #     one sign: the old formatter rendered "+-2.3%". The payload is a
    #     real confirmed regression with one round's ratio moved below 1.
    local neg_payload neg_table
    neg_payload="$(jq '.regressions[0].per_round_pct = [-2.3, 4] | .regressions[0].pct_slower = 3' \
        <<<"$real_confirmed")"
    neg_table="$(cmd_table <<<"$neg_payload")"
    check "table formats a negative per-round delta with one sign" 1 \
        "$(grep -cF '| -2.3%' <<<"$neg_table")"
    check "table never renders a doubled sign" 0 \
        "$(grep -cE '\+-[0-9]' <<<"$neg_table")"
    check "table still renders the positive delta with a plus" 1 \
        "$(grep -cF '| +3%' <<<"$neg_table")"

    # 10. The round's export guard: a critcmp that exits 0 having recorded
    #     nothing (a truncated write) or a document whose shape it cannot
    #     read leaves no count, and the round fails. Stub binaries in a
    #     scratch workspace write no criterion data, so the export is the
    #     script's own read.
    local stub="$scratch/stub"
    mkdir -p "$stub/target/base-bench" "$stub/target/head-bench" "$scratch/bin"
    local target
    for target in "${BENCH_TARGETS[@]}"; do
        printf '#!/bin/sh\nexit 0\n' > "$stub/target/base-bench/$target"
        printf '#!/bin/sh\nexit 0\n' > "$stub/target/head-bench/$target"
        chmod +x "$stub/target/base-bench/$target" "$stub/target/head-bench/$target"
    done
    # The base tree predates one target (a PR's new bench).
    rm "$stub/target/base-bench/fleet"
    local stub_rc
    stub_rc=0
    ( cd "$stub" && bash "$SCRIPT_DIR/bench-gate.sh" rounds 1 1 ) \
        >/dev/null 2>"$scratch/stub-err" || stub_rc=$?
    local stub_err
    stub_err="$(cat "$scratch/stub-err")"
    check "a side without a binary warns that its benchmarks are unpaired" 1 \
        "$(grep -c 'base/fleet has no binary' <<<"$stub_err")"
    check "a round with no export data is an error" 1 \
        "$(grep -c 'no base benchmark data was recorded for round 1' <<<"$stub_err")"
    check "a round with no export data fails the gate" 1 "$stub_rc"

    # A critcmp that succeeds but writes nothing is missing data too: the
    # guard reads no count from the file and the round fails, rather than
    # reporting a completed round with no benchmarks.
    printf '#!/bin/sh\nexit 0\n' > "$scratch/bin/critcmp"
    chmod +x "$scratch/bin/critcmp"
    stub_rc=0
    ( cd "$stub" && PATH="$scratch/bin:$PATH" bash "$SCRIPT_DIR/bench-gate.sh" rounds 1 1 ) \
        >/dev/null 2>"$scratch/empty-err" || stub_rc=$?
    check "an export with no benchmark data is an error" 1 \
        "$(grep -c 'no base benchmark data was recorded for round 1' \
            <<<"$(cat "$scratch/empty-err")")"
    check "an export with no benchmark data fails the gate" 1 "$stub_rc"

    # A current-tree benchmark that crashes must fail even when a restored
    # cache gives critcmp plausible data to export. The managed round's stale
    # baseline directories must be cleared without deleting unrelated ones.
    printf '#!/bin/sh\nexit 1\n' > "$stub/target/head-bench/fleet"
    chmod +x "$stub/target/head-bench/fleet"
    mkdir -p "$stub/target/criterion/single_building/simulate/16/base-r1" \
        "$stub/target/criterion/single_building/simulate/16/head-r1" \
        "$stub/target/criterion/single_building/simulate/16/new"
    cat > "$scratch/bin/critcmp" <<'STUB'
#!/bin/sh
cat "$STUB_CRITCMP_EXPORT"
STUB
    chmod +x "$scratch/bin/critcmp"
    stub_rc=0
    ( cd "$stub" && PATH="$scratch/bin:$PATH" \
        STUB_CRITCMP_EXPORT="$fx/clean-baseline.json" \
        bash "$SCRIPT_DIR/bench-gate.sh" rounds 1 1 ) \
        >"$scratch/head-failure-out" 2>"$scratch/head-failure-err" || stub_rc=$?
    check "a failed head benchmark fails even with restored exports" 1 "$stub_rc"
    check "the failed head benchmark names the failing side and target" 1 \
        "$(grep -c 'head/fleet failed in round 1' "$scratch/head-failure-err")"
    check "a failed head benchmark still logs its UTC end" 1 \
        "$(grep -cE '^== [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z round 1 end head/fleet$' "$scratch/head-failure-out")"
    check "the round's stale base and head baselines are removed" 0 \
        "$(find "$stub/target/criterion" -type d \( -name base-r1 -o -name head-r1 \) | wc -l)"
    check "an unrelated Criterion baseline survives the cleanup" 1 \
        "$(test -d "$stub/target/criterion/single_building/simulate/16/new" && echo 1 || echo 0)"
    printf '#!/bin/sh\nexit 0\n' > "$stub/target/head-bench/fleet"
    chmod +x "$stub/target/head-bench/fleet"

    # 11. The flip schedule: odd rounds run the base side first, even
    #     rounds the head side, so a positional effect lands on the second
    #     side of its own round instead of accumulating on one side. The
    #     stub workspace's own log names each run in order.
    local flip_log first_target="${BENCH_TARGETS[0]}"
    flip_log="$( cd "$stub" && bash "$SCRIPT_DIR/bench-gate.sh" rounds 1 2 2>/dev/null )" || true
    check "an odd round runs the base side first" 1 \
        "$(grep -cE "^== .* round 1 start base/$first_target\$" <<<"$flip_log")"
    check "an even round runs the head side first" 1 \
        "$(grep -cE "^== .* round 2 start head/$first_target\$" <<<"$flip_log")"
    check "every run logs a UTC ISO-8601 start and end stamp" \
        "$(grep -c '^== ' <<<"$flip_log")" \
        "$(grep -cE '^== [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z round [12] (start|end) ' <<<"$flip_log")"

    # 11b. run_round's own contract: the benchmark executable gets
    #      --noplot beside --bench and --save-baseline, and each run is
    #      bracketed by a UTC start and end line. A logging stub records
    #      the argv it was handed.
    local rr_dir="$scratch/rr" rr_log="$scratch/rr-args.log" rr_out="$scratch/rr-out.log"
    mkdir -p "$rr_dir/target/head-bench"
    cat > "$rr_dir/target/head-bench/rl_step" <<'STUB'
#!/bin/sh
printf '%s\n' "$*" >> "$STUB_BIN_LOG"
exit 0
STUB
    chmod +x "$rr_dir/target/head-bench/rl_step"
    : > "$rr_log"
    ( cd "$rr_dir" && export STUB_BIN_LOG="$rr_log" && run_round head rl_step 2 ) >"$rr_out" 2>&1
    check "run_round passes --bench --noplot --save-baseline <side-round>" \
        "--bench --noplot --save-baseline head-r2" "$(cat "$rr_log")"
    check "run_round logs a UTC ISO-8601 start line per (round, side, target)" 1 \
        "$(grep -cE '^== [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z round 2 start head/rl_step$' "$rr_out")"
    check "run_round logs a UTC ISO-8601 end line per (round, side, target)" 1 \
        "$(grep -cE '^== [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z round 2 end head/rl_step$' "$rr_out")"

    # 11c. The baseline guard: the baseline commit is the single source of
    #      truth, so an empty BASE_SHA skips the comparison even when
    #      target/base-bench still holds executables restored from a target
    #      cache. The workflow branches on this command, so the cached
    #      directory must not reach cmd_rounds. A nonempty baseline whose
    #      build produced nothing is the other skip.
    local cached_sha="0123456789abcdef0123456789abcdef01234567"
    local guard_rc
    rm -rf "$stub/target/bench-rounds"
    ( cd "$stub" && if bash "$SCRIPT_DIR/bench-gate.sh" baseline-ready ""; then
        bash "$SCRIPT_DIR/bench-gate.sh" rounds 1 1
    fi ) >/dev/null 2>&1 || true
    check "an empty baseline never runs a round against cached base binaries" 0 \
        "$(test -e "$stub/target/bench-rounds" && echo 1 || echo 0)"
    guard_rc=0
    ( cd "$stub" && bash "$SCRIPT_DIR/bench-gate.sh" baseline-ready "" ) \
        >"$scratch/empty-sha-err" 2>&1 || guard_rc=$?
    check "an empty baseline skips the comparison" 1 "$guard_rc"
    check "an empty baseline names the reason" 1 \
        "$(grep -c 'No baseline commit for this run' "$scratch/empty-sha-err")"
    guard_rc=0
    ( cd "$stub" && bash "$SCRIPT_DIR/bench-gate.sh" baseline-ready "$cached_sha" ) \
        >/dev/null 2>&1 || guard_rc=$?
    check "a nonempty baseline with cached binaries compares" 0 "$guard_rc"
    guard_rc=0
    mkdir -p "$scratch/empty-base/target/base-bench"
    ( cd "$scratch/empty-base" && bash "$SCRIPT_DIR/bench-gate.sh" baseline-ready "$cached_sha" ) \
        >"$scratch/no-bins-err" 2>&1 || guard_rc=$?
    check "a nonempty baseline whose build produced nothing skips" 1 "$guard_rc"
    check "a failed baseline build names the reason" 1 \
        "$(grep -c 'No baseline benchmark binaries could be built' "$scratch/no-bins-err")"

    # 12. The comparison's read: an export whose estimates it cannot read
    #     (a criterion schema the critcmp export no longer carries under
    #     criterion_estimates_v1) is refused, never reported as a clean
    #     comparison: the gate's verdict on unreadable data must be an
    #     error, or a schema drift reads as "no regressions".
    jq '.benchmarks |= with_entries(.value |= (.criterion_estimates_v2 = .criterion_estimates_v1
        | del(.criterion_estimates_v1)))' \
        "$fx/clean-current.json" > "$scratch/drift-current.json"
    local drift_rc
    if run_paired "$fx/clean-baseline.json" "$scratch/drift-current.json" \
        >/dev/null 2>&1; then drift_rc=0; else drift_rc=1; fi
    check "the comparison refuses an export it cannot read" 1 "$drift_rc"
    if run_flag "$fx/clean-baseline.json" "$scratch/drift-current.json" median \
        >/dev/null 2>&1; then drift_rc=0; else drift_rc=1; fi
    check "the single-pair comparison refuses it too" 1 "$drift_rc"

    # 13. The per-target accepted ceilings: a benchmark is judged by its
    #     OWN target's ceiling, not one global threshold. The map holds
    #     no entries now (ladder model reduction reclaimed the split
    #     rule's accepted cost), so the default path pins with the
    #     fixtures as they stand: the past-ceiling pair and the ~1.5x
    #     pair both flag, and the flag records the default 1.20 it
    #     judged by. The entry path pins under a test-scoped map
    #     (bash's dynamic scope carries the local declaration into
    #     run_flag); the fixtures mirror the live export's shape: keys
    #     as the full bench id, criterion's group_id carrying the group
    #     PATH the bench declares (measured rl_episode/batch_step), so
    #     the lookup under test is the one the exports exercise. A pair
    #     whose ratio exceeds the accepted ceiling still flags; the
    #     poisoned pair's shape at ~1.5x does not, where the same
    #     ~1.5x shape under the default-ceiling targets flags (the
    #     screen case above): the ceiling is the target's own, and the
    #     default keeps its teeth.
    local ceiling_flag ceiling_pass
    ceiling_flag="$(run_flag "$fx/accepted-ceiling-baseline.json" \
        "$fx/accepted-ceiling-flag-current.json" median)"
    check "the default governs: the pair past the old ceiling flags" 3 \
        "$(count <<<"$ceiling_flag")"
    check "the flag records the default 1.20 it judged by" "1.20" \
        "$(jq -r '.regressions[0].ceiling' <<<"$ceiling_flag")"
    ceiling_pass="$(run_flag "$fx/accepted-ceiling-baseline.json" \
        "$fx/accepted-ceiling-pass-current.json" median)"
    check "the default governs: the ~1.5x pair flags too" 3 \
        "$(count <<<"$ceiling_pass")"

    # shellcheck disable=SC2034 # dynamic scope carries into threshold_for via run_flag
    local -A ACCEPTED_RATIOS=([rl_episode]="2.30")
    ceiling_flag="$(run_flag "$fx/accepted-ceiling-baseline.json" \
        "$fx/accepted-ceiling-flag-current.json" median)"
    check "accepted ceiling: a pair past rl_episode's 2.30 flags" 3 \
        "$(count <<<"$ceiling_flag")"
    check "accepted ceiling: the flags are the rl_episode trio" \
        "rl_episode/batch_step/step_and_observe/16,rl_episode/batch_step/step_and_observe/256,rl_episode/batch_step/step_and_observe/64" \
        "$(names <<<"$ceiling_flag")"
    check "accepted ceiling: the flag records the group's own ceiling" "2.30" \
        "$(jq -r '.regressions[0].ceiling' <<<"$ceiling_flag")"
    ceiling_pass="$(run_flag "$fx/accepted-ceiling-baseline.json" \
        "$fx/accepted-ceiling-pass-current.json" median)"
    check "accepted ceiling: the poisoned shape at ~1.5x under rl_episode passes" 0 \
        "$(count <<<"$ceiling_pass")"
    sed 's/rl_episode/metrics_request/g' "$fx/accepted-ceiling-baseline.json" \
        > "$scratch/mr-ceiling-baseline.json"
    sed 's/rl_episode/metrics_request/g' "$fx/accepted-ceiling-pass-current.json" \
        > "$scratch/mr-ceiling-pass-current.json"
    check "accepted ceiling: the same 1.5x shape under a default group flags" 3 \
        "$(run_flag "$scratch/mr-ceiling-baseline.json" \
            "$scratch/mr-ceiling-pass-current.json" median | count)"

    # 14. build-binaries and check-all-benches: the target set and its
    #     owning packages come from cargo metadata, and every build passes
    #     explicit -p/--bench flags (never a workspace-wide selector). A
    #     stub cargo supplies the metadata and records each invocation's
    #     argv; the fast path fails a multi-target invocation and the
    #     fallback a single-target one, so each test proves which path ran.
    #     jq and bash only: no Rust build.
    stub_metadata() {
        jq -n --arg pairs "$1" '
          ($pairs | split(" ")
            | map(split(":") | {name: .[0], package: .[1]})
            | group_by(.package)
            | map({ name: .[0].package,
                   targets: [ .[] | { name: .name, kind: ["bench"] } ] })) as $packages
          | { packages: $packages }'
    }
    argv_pkgs() {
        # The argument is one recorded argv line; word-splitting it is the point.
        # shellcheck disable=SC2086
        printf '%s\n' $1 | awk 'p{print; p=0} $0=="-p"{p=1}' | sort -u | tr '\n' ' '
    }
    argv_benches() {
        # The argument is one recorded argv line; word-splitting it is the point.
        # shellcheck disable=SC2086
        printf '%s\n' $1 | awk 'p{print; p=0} $0=="--bench"{p=1}' | sort | tr '\n' ' '
    }
    broad_selector() {
        grep -cE -- '--workspace|--benches|--all-targets|--lib|--bins|--tests' <<<"$1" || true
    }

    local benches_pairs metadata_full
    benches_pairs="single_building:hares-core fleet:hares-core fleet_snapshot:hares-core rl_step:hares-core metrics_request:hares-core rl_episode:hares-core output_row_plan:hares-core diagnostics_report:hares-core checkpoint:hares-core invariant_cost:hares-core rc_solver:hares-envelope thermal_step:hares-envelope borehole:hares-physics psychrometrics:hares-physics kiva_2d:hares-physics rl_batch_step:hares-python python_equipment:hares-python"
    metadata_full="$(stub_metadata "$benches_pairs")"

    local build_execs="$scratch/build-execs"
    mkdir -p "$build_execs"
    local target
    for target in "${BENCH_TARGETS[@]}"; do
        printf '#!/bin/sh\nexit 0\n' > "$build_execs/$target"
        chmod +x "$build_execs/$target"
    done

    cat > "$scratch/bin/cargo" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf 'cargo %s\n' "$*" >> "$STUB_CARGO_LOG"
sub="${1:-}"
shift || true
if [ "$sub" = "metadata" ]; then
    if [ "${STUB_CARGO_METADATA_FAIL:-0}" = "1" ]; then
        echo "stub cargo: metadata failed" >&2
        exit 1
    fi
    printf '%s\n' "$STUB_CARGO_METADATA"
    exit 0
fi
benches=()
while [ "$#" -gt 0 ]; do
    case "$1" in
        --bench) shift; benches+=("${1:-}") ;;
    esac
    shift || true
done
if [ "${#benches[@]}" -gt 1 ] && [ "${STUB_CARGO_FASTPATH_FAIL:-0}" = "1" ]; then
    echo "stub cargo: the parallel build fails" >&2
    exit 1
fi
if [ "${#benches[@]}" -eq 1 ] && [ "${STUB_CARGO_FALLBACK_FAIL:-0}" = "1" ]; then
    echo "stub cargo: per-target builds are disabled" >&2
    exit 1
fi
for t in "${benches[@]}"; do
    if [ -n "${STUB_CARGO_SKIP_TARGET:-}" ] && [ "$t" = "$STUB_CARGO_SKIP_TARGET" ]; then
        continue
    fi
    if [ -n "${STUB_CARGO_FAIL_TARGET:-}" ] && [ "$t" = "$STUB_CARGO_FAIL_TARGET" ]; then
        echo "stub cargo: $t fails to build" >&2
        exit 1
    fi
    printf '{"reason":"compiler-artifact","executable":"%s/%s","target":{"name":"%s","kind":["bench"]}}\n' \
        "$STUB_CARGO_EXEC_DIR" "$t" "$t"
done
STUB
    chmod +x "$scratch/bin/cargo"

    local build_out="$scratch/build-out" build_rc build_log="$scratch/cargo-args.log"

    # Fast path: the parallel build succeeds and per-target builds are
    # disabled, so the binaries exist only if the one parallel build made
    # them, and its argv is the one to inspect.
    rm -rf "$build_out"; : > "$build_log"
    build_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$build_log" \
        STUB_CARGO_METADATA="$metadata_full" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        STUB_CARGO_FALLBACK_FAIL=1 \
        cmd_build_binaries "$build_out"
    ) >/dev/null 2>&1 || build_rc=$?
    check "build-binaries: the parallel fast path succeeds" 0 "$build_rc"
    check "build-binaries: the fast path copies every runtime target" "${#BENCH_TARGETS[@]}" \
        "$(find "$build_out" -maxdepth 1 -type f | wc -l)"
    local fast_argv
    fast_argv="$(grep '^cargo bench' "$build_log" | head -1)"
    check "build-binaries: metadata is locked and excludes dependencies" \
        "cargo metadata --locked --no-deps --format-version 1" \
        "$(grep '^cargo metadata' "$build_log")"
    check "build-binaries: the fast path names no broad selector" 0 \
        "$(broad_selector "$fast_argv")"
    check "build-binaries: the fast path deduplicates the owning packages" \
        "hares-core hares-envelope hares-physics " "$(argv_pkgs "$fast_argv")"
    check "build-binaries: the fast path names exactly the runtime targets" \
        "$(printf '%s\n' "${BENCH_TARGETS[@]}" | sort | tr '\n' ' ')" \
        "$(argv_benches "$fast_argv")"
    check "build-binaries: the fast path makes one build call" 1 \
        "$(grep -c '^cargo bench' "$build_log")"

    # Fallback: the parallel build fails, so each target lands from its own
    # invocation, every invocation carries the fast path's package set, and
    # no invocation carries a broad selector.
    rm -rf "$build_out"; : > "$build_log"
    build_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$build_log" \
        STUB_CARGO_METADATA="$metadata_full" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        STUB_CARGO_FASTPATH_FAIL=1 \
        cmd_build_binaries "$build_out"
    ) >/dev/null 2>&1 || build_rc=$?
    check "build-binaries: the per-target fallback succeeds" 0 "$build_rc"
    check "build-binaries: the fallback copies every runtime target" "${#BENCH_TARGETS[@]}" \
        "$(find "$build_out" -maxdepth 1 -type f | wc -l)"
    local fb_sets fb_counts
    fb_sets="$(grep '^cargo bench' "$build_log" | tail -n +2 | while read -r line; do argv_pkgs "$line"; echo; done | sort -u)"
    fb_counts="$(grep '^cargo bench' "$build_log" | tail -n +2 | awk '{n=0; for (i=1;i<=NF;i++) if ($i=="--bench") n++; print n}' | sort -u | tr '\n' ',')"
    check "build-binaries: every fallback invocation passes one package set" 1 \
        "$(wc -l <<<"$fb_sets" | tr -d ' ')"
    check "build-binaries: the fallback package set matches the fast path's" \
        "hares-core hares-envelope hares-physics " "$(head -1 <<<"$fb_sets")"
    check "build-binaries: every fallback invocation names one target" "1," "$fb_counts"
    check "build-binaries: the fallback names no broad selector" 0 \
        "$(broad_selector "$(grep '^cargo bench' "$build_log")")"

    # One target that fails to build must not take the others' binaries
    # with it, and only that target is missing.
    rm -rf "$build_out"; : > "$build_log"
    build_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$build_log" \
        STUB_CARGO_METADATA="$metadata_full" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        STUB_CARGO_FASTPATH_FAIL=1 \
        STUB_CARGO_FAIL_TARGET="fleet" \
        cmd_build_binaries "$build_out"
    ) >/dev/null 2>&1 || build_rc=$?
    check "build-binaries: the fallback tolerates one unbuildable target" 0 "$build_rc"
    check "build-binaries: the unbuildable target is the only one missing" \
        "$(( ${#BENCH_TARGETS[@]} - 1 ))" "$(find "$build_out" -maxdepth 1 -type f | wc -l)"

    # An older base tree lacks a target: warn once, and keep the remaining
    # targets on the parallel fast path rather than forcing the fallback.
    local partial_metadata
    partial_metadata="$(stub_metadata "$(tr ' ' '\n' <<<"$benches_pairs" | grep -v '^fleet:' | tr '\n' ' ')")"
    rm -rf "$build_out"; : > "$build_log"
    build_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$build_log" \
        STUB_CARGO_METADATA="$partial_metadata" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        STUB_CARGO_FALLBACK_FAIL=1 \
        cmd_build_binaries "$build_out"
    ) >"$scratch/absent-out" 2>"$scratch/absent-err" || build_rc=$?
    check "build-binaries: an absent target does not fail the build" 0 "$build_rc"
    check "build-binaries: the absent target is warned about" 1 \
        "$(grep -c "bench target 'fleet' does not exist here" "$scratch/absent-err")"
    check "build-binaries: the absent target keeps the rest on the fast path" 1 \
        "$(grep -c '^cargo bench' "$build_log")"
    check "build-binaries: the present targets are copied" "$(( ${#BENCH_TARGETS[@]} - 1 ))" \
        "$(find "$build_out" -maxdepth 1 -type f | wc -l)"
    check "build-binaries: the absent target leaves no binary" 0 \
        "$(test -e "$build_out/fleet" && echo 1 || echo 0)"

    # A cargo metadata failure is not a narrower target set: fail closed.
    # The output directory may have been restored from a cache, so failure
    # must still remove a stale executable rather than leaving it pairable.
    rm -rf "$build_out"; : > "$build_log"
    mkdir -p "$build_out"
    printf 'stale executable\n' > "$build_out/fleet"
    chmod +x "$build_out/fleet"
    build_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$build_log" \
        STUB_CARGO_METADATA_FAIL=1 \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        cmd_build_binaries "$build_out"
    ) >/dev/null 2>"$scratch/mdfail-err" || build_rc=$?
    check "build-binaries: a cargo metadata failure fails closed" 1 "$build_rc"
    check "build-binaries: the metadata failure is reported" 1 \
        "$(grep -c 'cargo metadata failed' "$scratch/mdfail-err")"
    check "build-binaries: a metadata failure leaves no stale binary" 0 \
        "$(test -e "$build_out/fleet" && echo 1 || echo 0)"

    # A bench name two packages both declare cannot be selected by name.
    rm -rf "$build_out"
    build_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$build_log" \
        STUB_CARGO_METADATA="$(stub_metadata "$benches_pairs fleet:hares-other")" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        cmd_build_binaries "$build_out"
    ) >/dev/null 2>"$scratch/dup-err" || build_rc=$?
    check "build-binaries: a duplicated bench name fails closed" 1 "$build_rc"
    check "build-binaries: the duplicate names the offending target" 1 \
        "$(grep -c 'duplicate bench target name' "$scratch/dup-err")"

    # A restored target directory can carry an earlier run's executable.
    # A target absent from this build must be unpaired, not run stale code.
    rm -rf "$build_out"
    mkdir -p "$build_out"
    printf 'stale executable\n' > "$build_out/fleet"
    chmod +x "$build_out/fleet"
    build_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$build_log" \
        STUB_CARGO_METADATA="$metadata_full" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        STUB_CARGO_SKIP_TARGET="fleet" \
        cmd_build_binaries "$build_out"
    ) >/dev/null 2>&1 || build_rc=$?
    check "build-binaries: a missing artifact does not leave a stale binary" 0 "$build_rc"
    check "build-binaries: the missing target's stale binary is removed" 0 \
        "$(test -e "$build_out/fleet" && echo 1 || echo 0)"

    # cp runs inside a command substitution, where bash does not inherit
    # errexit by default. A failed copy must still fail the build explicitly.
    printf '#!/bin/sh\nexit 1\n' > "$scratch/bin/cp"
    chmod +x "$scratch/bin/cp"
    rm -rf "$build_out"
    build_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$build_log" \
        STUB_CARGO_METADATA="$metadata_full" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        cmd_build_binaries "$build_out"
    ) >/dev/null 2>&1 || build_rc=$?
    check "build-binaries: an executable copy failure fails the build" 1 "$build_rc"

    # 15. check-all-benches: the compile-only gate names every managed
    #     target across their four packages, and fails closed when a
    #     managed target is absent or when metadata carries an
    #     unclassified bench target.
    local cab_log="$scratch/cab-args.log" cab_rc
    : > "$cab_log"
    cab_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$cab_log" \
        STUB_CARGO_METADATA="$metadata_full" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        cmd_check_all_benches
    ) >/dev/null 2>&1 || cab_rc=$?
    check "check-all-benches: the managed targets compile" 0 "$cab_rc"
    local cab_argv cab_benches managed_count
    managed_count=$(( ${#BENCH_TARGETS[@]} + ${#COMPILE_ONLY_BENCH_TARGETS[@]} ))
    cab_argv="$(grep '^cargo bench' "$cab_log" | head -1)"
    check "check-all-benches: one build call" 1 "$(grep -c '^cargo bench' "$cab_log")"
    check "check-all-benches: names no broad selector" 0 "$(broad_selector "$cab_argv")"
    check "check-all-benches: the four owning packages" \
        "hares-core hares-envelope hares-physics hares-python " "$(argv_pkgs "$cab_argv")"
    cab_benches="$(argv_benches "$cab_argv")"
    check "check-all-benches: all managed targets" \
        "$(printf '%s\n' "${BENCH_TARGETS[@]}" "${COMPILE_ONLY_BENCH_TARGETS[@]}" | sort | tr '\n' ' ')" \
        "$cab_benches"
    local cab_flag_count
    # shellcheck disable=SC2086 # $cab_argv is a recorded argv line, split on purpose
    cab_flag_count="$(printf '%s\n' $cab_argv | grep -c -- '^--bench$' || true)"
    check "check-all-benches: exact managed bench flag count" "$managed_count" "$cab_flag_count"

    cab_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$cab_log" \
        STUB_CARGO_METADATA="$(stub_metadata "$(tr ' ' '\n' <<<"$benches_pairs" | grep -v '^python_equipment:' | tr '\n' ' ')")" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        cmd_check_all_benches
    ) >/dev/null 2>"$scratch/cab-missing-err" || cab_rc=$?
    check "check-all-benches: a missing managed target fails closed" 1 "$cab_rc"
    check "check-all-benches: the missing target is named" 1 \
        "$(grep -c 'python_equipment' "$scratch/cab-missing-err")"

    : > "$cab_log"
    cab_rc=0
    (
        PATH="$scratch/bin:$PATH" \
        STUB_CARGO_LOG="$cab_log" \
        STUB_CARGO_METADATA="$(stub_metadata "$benches_pairs unclassified_bench:hares-core")" \
        STUB_CARGO_EXEC_DIR="$build_execs" \
        cmd_check_all_benches
    ) >/dev/null 2>"$scratch/cab-unclassified-err" || cab_rc=$?
    check "check-all-benches: an unclassified metadata bench target fails closed" 1 "$cab_rc"
    check "check-all-benches: the unclassified target is named with ::error::" 1 \
        "$(grep -c '^::error::unclassified bench target(s) in cargo metadata.*unclassified_bench' "$scratch/cab-unclassified-err")"
    check "check-all-benches: an unclassified target stops before compiling" 0 \
        "$(grep -c '^cargo bench' "$cab_log" || true)"

    # 16. Profile-explicit benchmark IDs: every dwelling benchmark's
    #     unsuffixed ID is the Fast arm that pairs byte-for-byte with legacy
    #     base, and its final-segment `/accurate` sibling is the Accurate
    #     arm. Pairing keys on the full criterion ID, so the two profiles
    #     never cross-pair.
    profile_fixture() {
        local out="$1"
        shift
        jq -n --slurpfile src "$fx/clean-baseline.json" --args '
          $src[0] as $base
          | ($base.benchmarks["single_building/simulate/16"]) as $entry
          | reduce $ARGS.positional[] as $spec ($base;
              ($spec | split("=")) as [$key, $scale]
              | .benchmarks[$key] = ($entry
                  | .criterion_estimates_v1 |= with_entries(
                      if .value == null then . else .value.point_estimate *= ($scale | tonumber) end
                    )))' "$@" > "$out"
    }
    local profile_fast="rl_step/dwelling_step_single"
    local profile_accurate="$profile_fast/accurate"
    local profile_base="$scratch/profile-base.json"
    local profile_head="$scratch/profile-head.json"
    local profile_intro profile_fast_pair
    profile_fixture "$profile_base" "$profile_fast=1"
    profile_fixture "$profile_head" "$profile_fast=1" "$profile_accurate=2"
    profile_intro="$(run_paired "$profile_base" "$profile_head")"
    check "profile: a new /accurate id is reported unpaired" "$profile_accurate" \
        "$(jq -r '.unpaired | join(",")' <<<"$profile_intro")"
    check "profile: a new /accurate id is excluded from regressions" 0 \
        "$(jq -r --arg id "$profile_accurate" '[.regressions[] | select(.name == $id)] | length' <<<"$profile_intro")"
    check "profile: unsuffixed Fast id pairs exactly with base (not unpaired)" 0 \
        "$(jq -r --arg id "$profile_fast" '[.unpaired[] | select(. == $id)] | length' <<<"$profile_intro")"
    check "profile: a new /accurate id leaves the Fast gate clean" 0 "$(count <<<"$profile_intro")"
    profile_fixture "$scratch/profile-fast-pair.json" "$profile_fast=1.10"
    profile_fast_pair="$(run_paired "$profile_base" "$scratch/profile-fast-pair.json")"
    check "profile: unsuffixed Fast id pairs against its own base sample" 0 \
        "$(jq -r '.unpaired | length' <<<"$profile_fast_pair")"
    check "profile: unsuffixed Fast id passes below 1.20" 0 "$(count <<<"$profile_fast_pair")"

    # A flagged /accurate id is the only regression, and its confirmation
    # filter matches the head binary's /accurate id without matching the
    # unsuffixed Fast sibling.
    local profile_both="$scratch/profile-both.json"
    local profile_accurate_flag="$scratch/profile-accurate-flag.json"
    local profile_flag profile_filter
    profile_fixture "$profile_both" "$profile_fast=1" "$profile_accurate=1"
    profile_fixture "$profile_accurate_flag" "$profile_fast=1" "$profile_accurate=2"
    profile_flag="$(run_paired "$profile_both" "$profile_accurate_flag")"
    check "profile: flagged /accurate id is the only regression" "$profile_accurate" \
        "$(names <<<"$profile_flag")"
    profile_filter="$(cmd_filter <<<"$profile_flag")"
    check "profile: flagged /accurate id generates a confirmation filter matching the head /accurate id" \
        "$profile_accurate" \
        "$(jq -rn --arg f "$profile_filter" --slurpfile head "$profile_accurate_flag" \
            '[ $head[0].benchmarks | keys[] | select(test($f)) ] | join(",")')"
    check "profile: the /accurate confirmation filter does not match the unsuffixed Fast sibling" 0 \
        "$(jq -n --arg f "$profile_filter" --arg id "$profile_fast" 'if ($id | test($f)) then 1 else 0 end')"

    # Post-merge base carries both unsuffixed Fast and /accurate IDs: both
    # sets pair and gate independently at the same threshold.
    local profile_fleet="fleet/simulate_dwellings/10"
    local profile_fleet_accurate="$profile_fleet/accurate"
    local profile_merged_base="$scratch/profile-merged-base.json"
    local profile_merged_head="$scratch/profile-merged-head.json"
    local profile_merged
    profile_fixture "$profile_merged_base" \
        "$profile_fast=1" "$profile_accurate=1" \
        "$profile_fleet=1" "$profile_fleet_accurate=1"
    profile_fixture "$profile_merged_head" \
        "$profile_fast=2" "$profile_accurate=1" \
        "$profile_fleet=1" "$profile_fleet_accurate=2"
    profile_merged="$(run_paired "$profile_merged_base" "$profile_merged_head")"
    check "profile: post-merge both sets pair (nothing unpaired)" 0 \
        "$(jq -r '.unpaired | length' <<<"$profile_merged")"
    check "profile: post-merge both sets gate independently" \
        "fleet/simulate_dwellings/10/accurate,rl_step/dwelling_step_single" \
        "$(names <<<"$profile_merged")"
    check "profile: post-merge each flagged arm records its own 2x delta" "100,100" \
        "$(jq -r '[.regressions[] | .pct_slower] | map(tostring) | sort | join(",")' <<<"$profile_merged")"

    # No cross-profile pairing: an unsuffixed Fast ID and its /accurate
    # sibling are distinct keys and never pair with each other.
    local profile_fast_only="$scratch/profile-fast-only.json"
    local profile_accurate_only="$scratch/profile-accurate-only.json"
    local profile_no_cross
    profile_fixture "$profile_fast_only" "$profile_fast=1"
    profile_fixture "$profile_accurate_only" "$profile_accurate=2"
    profile_no_cross="$(run_paired "$profile_fast_only" "$profile_accurate_only")"
    check "profile: unmatched Fast base and /accurate head do not compare" 0 \
        "$(count <<<"$profile_no_cross")"
    check "profile: unmatched Fast base id is unpaired" 1 \
        "$(jq -r --arg id "$profile_fast" '[.unpaired[] | select(. == $id)] | length' <<<"$profile_no_cross")"
    check "profile: unmatched /accurate head id is unpaired" 1 \
        "$(jq -r --arg id "$profile_accurate" '[.unpaired[] | select(. == $id)] | length' <<<"$profile_no_cross")"
    local profile_both_base="$scratch/profile-both-base.json"
    local profile_accurate_head="$scratch/profile-accurate-head.json"
    local profile_cross_ratio
    profile_fixture "$profile_both_base" "$profile_fast=1" "$profile_accurate=2"
    profile_fixture "$profile_accurate_head" "$profile_accurate=3"
    profile_cross_ratio="$(run_paired "$profile_both_base" "$profile_accurate_head")"
    check "profile: unmatched Fast base id stays unpaired when /accurate is present" "$profile_fast" \
        "$(jq -r '.unpaired | join(",")' <<<"$profile_cross_ratio")"
    check "profile: /accurate pairs only its own sibling id" "$profile_accurate" \
        "$(names <<<"$profile_cross_ratio")"
    check "profile: /accurate ratio uses its own sibling baseline, not the Fast base" "50" \
        "$(jq -r '.regressions[0].pct_slower' <<<"$profile_cross_ratio")"

    echo ""
    if [ "$failures" -gt 0 ]; then
        echo "FAILED: $failures assertion(s), $pass passed"
        return 1
    fi
    echo "OK: all $pass assertions passed"
}

case "${1:-}" in
    baseline-ready)    shift; cmd_baseline_ready "$@" ;;
    build-binaries)    shift; cmd_build_binaries "$@" ;;
    check-all-benches) shift; cmd_check_all_benches "$@" ;;
    rounds)            shift; cmd_rounds "$@" ;;
    paired)            shift; cmd_paired "$@" ;;
    flag)              shift; cmd_flag "$@" ;;
    filter)            shift; cmd_filter "$@" ;;
    table)             shift; cmd_table "$@" ;;
    test)              shift; cmd_test "$@" ;;
    *) echo "usage: bench-gate.sh {baseline-ready <base-sha> | build-binaries <out> | check-all-benches | rounds <first> <count> [filter] | paired <base-1> <head-1> [...] | flag <base> <curr> [median|mean] | filter <regressions.json> | table <regressions.json> | test}" >&2; exit 2 ;;
esac
