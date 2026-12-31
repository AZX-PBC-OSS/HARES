#!/usr/bin/env python3
"""Paired release measurement runner for the Accurate and Fast physics profiles.

The runner executes the Section 2.7 / J-10 campaign on one host without touching
the CI benchmark regression gate. Every pair runs in fresh child processes with
alternating profile order per round: even rounds run Fast then Accurate, odd
rounds run Accurate then Fast. Wall time comes from the workload's own report
(Criterion's median point estimate for the existing benches, the child's
runtime seconds for the profile harness), and peak RSS comes from
``eplus_process.run_measured_process``'s ``wait4`` child ``ru_maxrss``.

Build the measurement binaries first::

    bash .github/scripts/bench-gate.sh build-binaries target/profile-bench
    cargo build --release -p hares-core --example profile_sim --locked
    cp target/release/examples/profile_sim target/release/examples/profile_sim-measure
    cargo build --release -p hares-core --features profiling --example profile_sim --locked
    mv target/release/examples/profile_sim target/release/examples/profile_sim-alloc
    mv target/release/examples/profile_sim-measure target/release/examples/profile_sim
    uv run --no-sync maturin develop --release --locked

Usage::

    bench_physics_profiles.py campaign --output PATH [--rounds 3] [--phases ...]
    bench_physics_profiles.py analyze INPUT_JSON
    bench_physics_profiles.py metadata
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ET
from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Final, Literal

from eplus_process import (
    ProcessMeasurement,
    install_cancellation_handlers,
    restore_cancellation_handlers,
    run_measured_process,
    stderr_tail,
)
from eplus_record import write_json_atomic

ProfileName = Literal["accurate", "fast"]
PROFILES: Final[tuple[ProfileName, ProfileName]] = ("accurate", "fast")
REPO_ROOT: Final[Path] = Path(__file__).resolve().parent.parent
CORPUS_MANIFEST: Final[Path] = REPO_ROOT / "tests/fixtures/profile-validation/corpus-manifest.json"
DEFAULT_BENCH_DIR: Final[Path] = REPO_ROOT / "target/profile-bench"
DEFAULT_TIMEOUT_S: Final[float] = 1800.0
DEFAULT_ROUNDS: Final[int] = 3
ENERGYPLUS_PENDING_REASON: Final[str] = (
    "no EnergyPlus or OpenStudio binary is installed on this host; the external "
    "EnergyPlus wall/RSS comparison remains pending and no parity or speed claim is made"
)
NEUTRAL_CONTROLS: Final[tuple[str, ...]] = ("thermal_step", "rc_solver")
CAMPAIGN_PHASES: Final[frozenset[str]] = frozenset(
    {
        "metadata",
        "bench",
        "single",
        "fleet",
        "retained",
        "allocations",
        "checkpoint",
        "corpus",
        "python",
    }
)
DERIVED_ANALYSIS_KEYS: Final[tuple[str, ...]] = (
    "paired_workloads",
    "j10_acceptance",
    "retention_review",
    "utility_formulas",
    "energyplus_comparison",
    "neutral_controls",
)


class MeasurementError(Exception):
    """A fail-closed measurement or analysis error."""


def round_profile_order(round_index: int) -> tuple[ProfileName, ProfileName]:
    """The profile run order for one paired round, flipped every round."""
    if round_index < 0:
        raise MeasurementError(f"round index must be nonnegative, got {round_index}")
    return ("fast", "accurate") if round_index % 2 == 0 else ("accurate", "fast")


def require_physics_profile(actual: object, requested: str, context: str) -> str:
    """Fail closed when a child read-back profile differs from the requested one."""
    if actual != requested:
        raise SystemExit(
            f"physics profile mismatch in {context}: requested {requested!r}, got {actual!r}"
        )
    assert isinstance(actual, str)
    return actual


def _require_finite_values(values: Sequence[float], context: str) -> list[float]:
    if not values:
        raise MeasurementError(f"{context}: at least one value is required")
    numbers: list[float] = []
    for index, value in enumerate(values):
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise MeasurementError(f"{context}[{index}] must be numeric, got {value!r}")
        number = float(value)
        if not math.isfinite(number):
            raise MeasurementError(f"{context}[{index}] is non-finite: {value!r}")
        numbers.append(number)
    return numbers


def median(values: Sequence[float]) -> float:
    """Median of a non-empty finite sample; even sets average the central pair."""
    numbers = sorted(_require_finite_values(values, "median"))
    count = len(numbers)
    middle = count // 2
    if count % 2 == 1:
        return numbers[middle]
    return (numbers[middle - 1] + numbers[middle]) / 2.0


def mad(values: Sequence[float]) -> float:
    """Median absolute deviation from the sample median."""
    numbers = _require_finite_values(values, "mad")
    center = median(numbers)
    return median([abs(value - center) for value in numbers])


def _quantile_linear(sorted_values: Sequence[float], quantile: float) -> float:
    if not sorted_values:
        raise MeasurementError("quantile needs at least one value")
    if not 0.0 <= quantile <= 1.0:
        raise MeasurementError(f"quantile must be in [0, 1], got {quantile}")
    position = (len(sorted_values) - 1) * quantile
    lower = math.floor(position)
    upper = math.ceil(position)
    if lower == upper:
        return sorted_values[lower]
    weight = position - lower
    return sorted_values[lower] * (1.0 - weight) + sorted_values[upper] * weight


def iqr(values: Sequence[float]) -> float:
    """Interquartile range with linear-interpolated quartiles."""
    numbers = sorted(_require_finite_values(values, "iqr"))
    return _quantile_linear(numbers, 0.75) - _quantile_linear(numbers, 0.25)


def paired_round_ratios(
    fast_values: Sequence[float],
    accurate_values: Sequence[float],
    *,
    minimum_rounds: int = 1,
    context: str = "paired rounds",
) -> list[float]:
    """Per-round ``fast / accurate`` ratios, failing closed on bad input."""
    fast = _require_finite_values(fast_values, f"{context} fast")
    accurate = _require_finite_values(accurate_values, f"{context} accurate")
    if len(fast) != len(accurate):
        raise MeasurementError(
            f"{context}: fast has {len(fast)} rounds but accurate has {len(accurate)}"
        )
    if len(fast) < minimum_rounds:
        raise MeasurementError(
            f"{context}: need at least {minimum_rounds} paired rounds, got {len(fast)}"
        )
    ratios: list[float] = []
    for index, (fast_value, accurate_value) in enumerate(zip(fast, accurate, strict=True)):
        if fast_value <= 0.0 or accurate_value <= 0.0:
            raise MeasurementError(
                f"{context}[{index}]: measurements must be positive, "
                f"got fast={fast_value!r} accurate={accurate_value!r}"
            )
        ratios.append(fast_value / accurate_value)
    return ratios


def summarize_paired_rounds(
    fast_values: Sequence[float],
    accurate_values: Sequence[float],
    *,
    minimum_rounds: int = 3,
    context: str = "paired rounds",
) -> dict[str, Any]:
    """Median ratio and round-to-round spread for one paired workload."""
    ratios = paired_round_ratios(
        fast_values,
        accurate_values,
        minimum_rounds=minimum_rounds,
        context=context,
    )
    fast = _require_finite_values(fast_values, f"{context} fast")
    accurate = _require_finite_values(accurate_values, f"{context} accurate")
    return {
        "rounds": len(ratios),
        "per_round_ratios": ratios,
        "fast_median": median(fast),
        "accurate_median": median(accurate),
        "ratio_median": median(ratios),
        "ratio_mad": mad(ratios),
        "ratio_iqr": iqr(ratios),
        "fast_mad": mad(fast),
        "fast_iqr": iqr(fast),
        "accurate_mad": mad(accurate),
        "accurate_iqr": iqr(accurate),
    }


def utility_formulas(
    *,
    homes: int,
    simulated_years: float,
    wall_s: float,
    cpu_s: float,
    effective_cores: int,
) -> dict[str, float]:
    """Section 2.7 throughput and million-home-year utility formulas."""
    if isinstance(homes, bool) or homes <= 0:
        raise MeasurementError(f"homes must be positive, got {homes!r}")
    if isinstance(effective_cores, bool) or effective_cores <= 0:
        raise MeasurementError(f"effective_cores must be positive, got {effective_cores!r}")
    for name, value in (
        ("simulated_years", simulated_years),
        ("wall_s", wall_s),
        ("cpu_s", cpu_s),
    ):
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise MeasurementError(f"{name} must be numeric, got {value!r}")
        if not math.isfinite(float(value)) or float(value) <= 0.0:
            raise MeasurementError(f"{name} must be positive and finite, got {value!r}")
    wall_hours = float(wall_s) / 3600.0
    home_years = homes * float(simulated_years)
    seconds_per_home_year_wall = float(wall_s) / home_years
    seconds_per_home_year_cpu = float(cpu_s) / home_years
    cpu_hours_per_million = 1_000_000.0 * seconds_per_home_year_cpu / 3600.0
    wall_hours_per_million = cpu_hours_per_million / effective_cores
    return {
        "homes": float(homes),
        "simulated_years": float(simulated_years),
        "wall_hours": wall_hours,
        "effective_cores": float(effective_cores),
        "home_years": home_years,
        "home_years_per_wall_hour": home_years / wall_hours,
        "seconds_per_home_year_wall": seconds_per_home_year_wall,
        "seconds_per_home_year_cpu": seconds_per_home_year_cpu,
        "cpu_hours_per_million_home_years": cpu_hours_per_million,
        "wall_hours_per_million_home_years": wall_hours_per_million,
    }


def evaluate_retention_trigger(wall_ratio: float, rss_ratio: float) -> dict[str, Any]:
    """Evaluate the informational <10% median throughput improvement trigger."""
    for name, value in (("wall_ratio", wall_ratio), ("rss_ratio", rss_ratio)):
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise MeasurementError(f"{name} must be numeric, got {value!r}")
        if not math.isfinite(float(value)) or float(value) <= 0.0:
            raise MeasurementError(f"{name} must be positive and finite, got {value!r}")
    wall_improvement = 1.0 - float(wall_ratio)
    rss_adjusted_improvement = 1.0 - float(wall_ratio) * float(rss_ratio)
    triggered = wall_improvement < 0.10 or rss_adjusted_improvement < 0.10
    reasons: list[str] = []
    if wall_improvement < 0.10:
        reasons.append(
            f"median wall throughput improvement {wall_improvement * 100.0:.2f}% is below 10%"
        )
    if rss_adjusted_improvement < 0.10:
        reasons.append(
            "wall/RSS-adjusted throughput improvement "
            f"{rss_adjusted_improvement * 100.0:.2f}% is below 10%"
        )
    return {
        "wall_improvement_pct": wall_improvement * 100.0,
        "rss_adjusted_improvement_pct": rss_adjusted_improvement * 100.0,
        "triggered": triggered,
        "reasons": reasons,
    }


def evaluate_j10_acceptance(workloads: Sequence[dict[str, Any]]) -> dict[str, Any]:
    """The J-10 rule: Fast median wall and peak RSS ratios are both <= 1.00."""
    if not workloads:
        raise MeasurementError("J-10 acceptance needs at least one affected workload")
    failures: list[str] = []
    rows: list[dict[str, Any]] = []
    for index, workload in enumerate(workloads):
        name = workload.get("workload")
        if not isinstance(name, str) or not name:
            raise MeasurementError(f"workload[{index}] needs a non-empty workload name")
        wall_ratio = workload.get("wall_ratio")
        rss_ratio = workload.get("rss_ratio")
        if not isinstance(wall_ratio, (int, float)) or isinstance(wall_ratio, bool):
            raise MeasurementError(f"{name}: wall_ratio must be numeric")
        if not isinstance(rss_ratio, (int, float)) or isinstance(rss_ratio, bool):
            raise MeasurementError(f"{name}: rss_ratio must be numeric")
        if (
            not math.isfinite(float(wall_ratio))
            or not math.isfinite(float(rss_ratio))
            or float(wall_ratio) <= 0.0
            or float(rss_ratio) <= 0.0
        ):
            raise MeasurementError(f"{name}: ratios must be positive and finite")
        wall_ok = float(wall_ratio) <= 1.0
        rss_ok = float(rss_ratio) <= 1.0
        if not wall_ok:
            failures.append(f"{name}: Fast/Accurate wall ratio {wall_ratio:.4f} > 1.00")
        if not rss_ok:
            failures.append(f"{name}: Fast/Accurate RSS ratio {rss_ratio:.4f} > 1.00")
        rows.append(
            {
                "workload": name,
                "wall_ratio": float(wall_ratio),
                "rss_ratio": float(rss_ratio),
                "wall_pass": wall_ok,
                "rss_pass": rss_ok,
            }
        )
    return {"passed": not failures, "failures": failures, "workloads": rows}


def _format_load_average(load: Sequence[float]) -> str:
    numbers = _require_finite_values(load, "load average")
    if len(numbers) != 3:
        raise MeasurementError(f"load average must have three values, got {len(numbers)}")
    return " ".join(f"{value:.2f}" for value in numbers)


def parse_build_features(raw: str) -> list[str]:
    """Parse a comma-separated build feature list, rejecting empty entries."""
    if not raw.strip():
        return []
    features = [part.strip() for part in raw.split(",")]
    if any(not feature for feature in features):
        raise MeasurementError(f"build feature list has an empty entry: {raw!r}")
    return features


def _require_environment_root(explicit: str | None, env_name: str, flag: str, label: str) -> Path:
    value = explicit or os.environ.get(env_name)
    if not value:
        raise MeasurementError(f"{label} is required: pass {flag} or set {env_name}")
    return Path(value).expanduser()


def resolve_calibration_root(explicit: str | None = None) -> Path:
    """Resolve the calibration checkout from an explicit flag or HARES_CALIBRATION_SYSTEM."""
    return _require_environment_root(
        explicit,
        "HARES_CALIBRATION_SYSTEM",
        "--calibration-root",
        "calibration root",
    )


def resolve_cache_root(explicit: str | None = None) -> Path:
    """Resolve the cache root from a flag, HARES_CACHE_DIR, or HOME."""
    if explicit:
        return Path(explicit).expanduser()
    configured = os.environ.get("HARES_CACHE_DIR")
    if configured:
        return Path(configured).expanduser()
    home = os.environ.get("HOME")
    if home:
        return Path(home) / ".cache" / "hares"
    raise MeasurementError(
        "cache root is required: pass --cache-root, set HARES_CACHE_DIR, or set HOME"
    )


def host_metadata_lines(metadata: dict[str, Any]) -> list[str]:
    """Deterministic key/value lines for the public host and build metadata."""
    required = (
        "git_sha",
        "git_dirty",
        "rustc",
        "build_profile",
        "build_features",
        "cpu_model",
        "logical_cores",
        "physical_cores",
        "host_load_before",
        "host_load_after",
        "rss_method",
        "measurement_date",
    )
    missing = [key for key in required if key not in metadata]
    if missing:
        raise MeasurementError(f"host metadata missing: {', '.join(missing)}")
    dirty = metadata["git_dirty"]
    if not isinstance(dirty, bool):
        raise MeasurementError(f"host metadata git_dirty must be boolean, got {dirty!r}")
    load_before = metadata["host_load_before"]
    load_after = metadata["host_load_after"]
    features = metadata["build_features"]
    feature_text = ", ".join(str(item) for item in features) if features else "none"
    return [
        f"git_sha: {metadata['git_sha']}",
        f"git_dirty: {str(dirty).lower()}",
        f"rustc: {metadata['rustc']}",
        f"build_profile: {metadata['build_profile']}",
        f"build_features: {feature_text}",
        f"cpu_model: {metadata['cpu_model']}",
        f"logical_cores: {metadata['logical_cores']}",
        f"physical_cores: {metadata['physical_cores']}",
        f"host_load_before: {_format_load_average(load_before)}",
        f"host_load_after: {_format_load_average(load_after)}",
        f"rss_method: {metadata['rss_method']}",
        f"measurement_date: {metadata['measurement_date']}",
    ]


def parse_criterion_estimates_doc(document: object, context: str = "criterion estimates") -> float:
    """Read Criterion's median point estimate from one ``estimates.json`` document."""
    if not isinstance(document, dict):
        raise MeasurementError(f"{context}: expected a JSON object")
    median_doc = document.get("median")
    if not isinstance(median_doc, dict):
        raise MeasurementError(f"{context}: missing median estimate")
    value = median_doc.get("point_estimate")
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise MeasurementError(f"{context}: median point_estimate must be numeric")
    number = float(value)
    if not math.isfinite(number) or number <= 0.0:
        raise MeasurementError(f"{context}: median point_estimate must be positive and finite")
    return number


_PROFILE_SIM_REQUIRED_FIELDS: Final[dict[str, tuple[str, ...]]] = {
    "measure": ("mode", "profile", "homes", "construction_s", "runtime_s", "total_s"),
    "fleet": (
        "mode",
        "profile",
        "homes",
        "folded_homes",
        "construction_s",
        "runtime_s",
        "total_s",
    ),
    "retained": (
        "mode",
        "profile",
        "homes",
        "build_s",
        "per_dwelling_retained_kb",
        "per_1000_live_homes_retained_gib",
    ),
    "allocations": (
        "mode",
        "profile",
        "allocation_calls",
        "allocation_calls_per_step",
        "allocation_bytes_delta",
        "allocation_bytes_per_step",
    ),
    "checkpoint": (
        "mode",
        "profile",
        "checkpoint_json_bytes",
        "checkpoint_postcard_bytes",
        "save_s",
        "deserialize_s",
        "restore_samples_s",
    ),
    "dwelling": ("mode", "profile", "construction_s", "runtime_s", "total_s"),
}
_PROFILE_SIM_NUMERIC_FIELDS: Final[dict[str, tuple[str, ...]]] = {
    "measure": ("construction_s", "runtime_s", "total_s"),
    "fleet": ("construction_s", "runtime_s", "total_s"),
    "retained": (
        "build_s",
        "per_dwelling_retained_kb",
        "per_1000_live_homes_retained_gib",
    ),
    "allocations": (
        "allocation_calls",
        "allocation_calls_per_step",
        "allocation_bytes_delta",
        "allocation_bytes_per_step",
    ),
    "checkpoint": (
        "checkpoint_json_bytes",
        "checkpoint_postcard_bytes",
        "save_s",
        "deserialize_s",
    ),
    "dwelling": ("construction_s", "runtime_s", "total_s"),
}


def _require_protocol_number(payload: dict[str, Any], key: str, context: str) -> None:
    value = payload[key]
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise MeasurementError(f"{context} field {key!r} must be finite numeric, got {value!r}")
    if not math.isfinite(float(value)):
        raise MeasurementError(f"{context} field {key!r} is non-finite: {value!r}")


def parse_profile_sim_output(
    stdout: str, expected_mode: str, expected_profile: str
) -> dict[str, Any]:
    """Parse and validate the single JSON line a profile_sim child prints."""
    lines = [line.strip() for line in stdout.splitlines() if line.strip()]
    if not lines:
        raise MeasurementError("profile_sim child printed no output")
    try:
        payload = json.loads(lines[-1])
    except json.JSONDecodeError as err:
        raise MeasurementError(f"profile_sim child output is not JSON: {err}") from err
    if not isinstance(payload, dict):
        raise MeasurementError("profile_sim child output must be a JSON object")
    if payload.get("mode") != expected_mode:
        raise MeasurementError(
            f"profile_sim child mode {payload.get('mode')!r} does not match {expected_mode!r}"
        )
    required = _PROFILE_SIM_REQUIRED_FIELDS.get(expected_mode)
    if required is None:
        raise MeasurementError(f"unknown profile_sim mode {expected_mode!r}")
    missing = [key for key in required if key not in payload]
    if missing:
        raise MeasurementError(
            f"profile_sim {expected_mode} output is missing field(s): {', '.join(missing)}"
        )
    if payload.get("profile") != expected_profile:
        raise MeasurementError(
            f"profile_sim child profile {payload.get('profile')!r} "
            f"does not match {expected_profile!r}"
        )
    context = f"profile_sim {expected_mode} output"
    for key in _PROFILE_SIM_NUMERIC_FIELDS[expected_mode]:
        _require_protocol_number(payload, key, context)
    if expected_mode == "fleet":
        homes = payload.get("homes")
        folded_homes = payload.get("folded_homes")
        if (
            isinstance(homes, bool)
            or not isinstance(homes, int)
            or homes <= 0
            or isinstance(folded_homes, bool)
            or not isinstance(folded_homes, int)
            or folded_homes < 0
        ):
            raise MeasurementError("profile_sim fleet output has invalid home counts")
        if folded_homes != homes:
            raise MeasurementError(f"fleet completed {folded_homes} of {homes} homes")
    if expected_mode == "checkpoint":
        samples = payload.get("restore_samples_s")
        if not isinstance(samples, list) or not samples:
            raise MeasurementError(
                "profile_sim checkpoint output restore_samples_s must be a nonempty list"
            )
        for index, sample in enumerate(samples):
            if (
                isinstance(sample, bool)
                or not isinstance(sample, (int, float))
                or not math.isfinite(float(sample))
            ):
                raise MeasurementError(
                    f"{context} field 'restore_samples_s[{index}]' must be finite numeric, "
                    f"got {sample!r}"
                )
    for key, value in payload.items():
        if isinstance(value, float) and not math.isfinite(value):
            raise MeasurementError(f"profile_sim child field {key!r} is non-finite")
        if isinstance(value, list):
            for index, item in enumerate(value):
                if isinstance(item, float) and not math.isfinite(item):
                    raise MeasurementError(f"profile_sim child field {key}[{index}] is non-finite")
    return payload


def parse_bench_workloads(raw: str) -> list[BenchWorkload]:
    """Parse ``name=target:fast_id`` workload entries, rejecting malformed rows."""
    workloads: list[BenchWorkload] = []
    for entry in raw.split(","):
        entry = entry.strip()
        if not entry:
            continue
        if "=" not in entry or ":" not in entry:
            raise MeasurementError(
                f"bench workload {entry!r} must be name=target:fast_benchmark_id"
            )
        name, rest = entry.split("=", 1)
        target, fast_id = rest.split(":", 1)
        if not name or not target or not fast_id:
            raise MeasurementError(f"bench workload {entry!r} has an empty name, target, or id")
        workloads.append(BenchWorkload(name=name, target=target, fast_id=fast_id))
    if not workloads:
        raise MeasurementError("bench workload list is empty")
    return workloads


@dataclass(frozen=True, slots=True)
class BenchWorkload:
    name: str
    target: str
    fast_id: str

    @property
    def accurate_id(self) -> str:
        return f"{self.fast_id}/accurate"


DEFAULT_BENCH_WORKLOADS: Final[tuple[BenchWorkload, ...]] = (
    BenchWorkload("single_building/30_day", "single_building", "single_building/30_day"),
    BenchWorkload("single_building/1_year", "single_building", "single_building/1_year"),
    BenchWorkload("fleet_fold/chunk_64/100", "fleet", "fleet_fold/chunk_64/100"),
    BenchWorkload("fleet_fold/chunk_64/1000", "fleet", "fleet_fold/chunk_64/1000"),
    BenchWorkload("rl_step/dwelling_step_single", "rl_step", "rl_step/dwelling_step_single"),
    BenchWorkload(
        "rl_episode/reset/from_toml_config",
        "rl_episode",
        "rl_episode/reset/from_toml_config",
    ),
    BenchWorkload(
        "rl_episode/episode_single/96_steps",
        "rl_episode",
        "rl_episode/episode_single/96_steps",
    ),
    BenchWorkload(
        "rl_episode/episode_single/8760_steps",
        "rl_episode",
        "rl_episode/episode_single/8760_steps",
    ),
    BenchWorkload("checkpoint/save/large", "checkpoint", "checkpoint/save/large"),
    BenchWorkload("checkpoint/restore/large", "checkpoint", "checkpoint/restore/large"),
    BenchWorkload(
        "fleet_snapshot/postcard_snapshot/100",
        "fleet_snapshot",
        "fleet_snapshot/postcard_snapshot/100",
    ),
    BenchWorkload("invariant_cost/on/large", "invariant_cost", "invariant_cost/on/large"),
)

REQUIRED_CAMPAIGN_WORKLOADS: Final[frozenset[str]] = frozenset(
    [workload.name for workload in DEFAULT_BENCH_WORKLOADS]
    + [
        "single_building/30_day@30s",
        "single_building/30_day@60s",
        "single_building/30_day@900s",
        "single_building/1_year@30s",
        "single_building/1_year@60s",
        "single_building/1_year@900s",
        "fleet/10@900s",
        "fleet/100@900s",
        "fleet/1000@900s",
        "checkpoint",
        "corpus_b/nzertf_year1",
        "corpus_b/nzertf_year2",
        "corpus_c/tier1b",
        "corpus_c/tier2",
    ]
)


def _run_command(
    command: Sequence[str],
    *,
    cwd: Path,
    timeout_s: float,
    env: dict[str, str] | None = None,
) -> ProcessMeasurement:
    measurement = run_measured_process(command, cwd=cwd, env=env, timeout_s=timeout_s)
    if measurement.timed_out:
        raise MeasurementError(
            f"command timed out after {timeout_s}s: {' '.join(command)}\n{stderr_tail(measurement)}"
        )
    if measurement.exit_code is None:
        raise MeasurementError(f"command failed to start: {measurement.error}")
    if measurement.exit_code != 0:
        raise MeasurementError(
            f"command exited {measurement.exit_code}: {' '.join(command)}\n"
            f"{stderr_tail(measurement)}"
        )
    return measurement


def _find_baseline_estimates(criterion_root: Path, baseline: str) -> Path:
    matches = sorted(
        path for path in criterion_root.glob(f"**/{baseline}/estimates.json") if path.is_file()
    )
    if len(matches) != 1:
        raise MeasurementError(
            f"expected one criteria estimates file for baseline {baseline!r} under "
            f"{criterion_root}, found {len(matches)}: {[str(path) for path in matches]}"
        )
    return matches[0]


def run_bench_pairs(
    *,
    bench_dir: Path,
    workloads: Sequence[BenchWorkload],
    rounds: int,
    criterion_root: Path,
    timeout_s: float,
    on_result: Callable[[list[dict[str, Any]]], None] | None = None,
) -> list[dict[str, Any]]:
    """Run paired alternating Criterion bench children and summarize each workload."""
    results: list[dict[str, Any]] = []
    run_tag = f"pid{os.getpid()}-{int(time.time())}"
    for workload in workloads:
        binary = bench_dir / workload.target
        if not binary.is_file() or not os.access(binary, os.X_OK):
            raise MeasurementError(f"bench binary missing or not executable: {binary}")
        per_profile: dict[ProfileName, dict[str, list[float]]] = {
            "fast": {"wall_ns": [], "rss_mib": [], "process_wall_s": [], "cpu_s": []},
            "accurate": {"wall_ns": [], "rss_mib": [], "process_wall_s": [], "cpu_s": []},
        }
        for round_index in range(rounds):
            for profile in round_profile_order(round_index):
                slug = workload.name.replace("/", "_")
                baseline = f"profile-{run_tag}-{slug}-r{round_index}-{profile}"
                criterion_id = workload.fast_id if profile == "fast" else workload.accurate_id
                command = [
                    str(binary),
                    "--bench",
                    "--noplot",
                    "--exact",
                    "--save-baseline",
                    baseline,
                    "--sample-size",
                    "10",
                    criterion_id,
                ]
                measurement = _run_command(command, cwd=REPO_ROOT, timeout_s=timeout_s)
                estimates_path = _find_baseline_estimates(criterion_root, baseline)
                estimates = json.loads(estimates_path.read_text(encoding="utf-8"))
                median_ns = parse_criterion_estimates_doc(
                    estimates, f"{workload.name} {profile} r{round_index}"
                )
                per_profile[profile]["wall_ns"].append(median_ns)
                per_profile[profile]["rss_mib"].append(measurement.peak_rss_mib)
                per_profile[profile]["process_wall_s"].append(measurement.wall_s)
                per_profile[profile]["cpu_s"].append(measurement.cpu_total_s)
        wall_summary = summarize_paired_rounds(
            per_profile["fast"]["wall_ns"],
            per_profile["accurate"]["wall_ns"],
            minimum_rounds=3,
            context=f"{workload.name} wall",
        )
        rss_summary = summarize_paired_rounds(
            per_profile["fast"]["rss_mib"],
            per_profile["accurate"]["rss_mib"],
            minimum_rounds=3,
            context=f"{workload.name} rss",
        )
        results.append(
            {
                "workload": workload.name,
                "target": workload.target,
                "fast_id": workload.fast_id,
                "accurate_id": workload.accurate_id,
                "wall_metric": "criterion_median_ns",
                "rss_metric": "wait4_ru_maxrss_mib",
                "wall": wall_summary,
                "rss": rss_summary,
                "per_profile": per_profile,
            }
        )
        if on_result is not None:
            on_result(results)
    return results


def _home_args(
    *,
    profile: ProfileName,
    hpxml: Path,
    schedule: Path | None,
    weather: Path,
    defaults: Path,
    start_time: str,
    duration_s: int,
    time_res_s: int,
    warmup: str,
    warmup_max_days: int | None = None,
    weather_year: str | None = None,
    civil_timezone: str | None = None,
    bldg_id: int = 1,
) -> list[str]:
    args = [
        "--profile",
        profile,
        "--hpxml",
        str(hpxml),
        "--weather",
        str(weather),
        "--defaults",
        str(defaults),
        "--bldg-id",
        str(bldg_id),
        "--start-time",
        start_time,
        "--duration-s",
        str(duration_s),
        "--time-res-s",
        str(time_res_s),
        "--warmup",
        warmup,
    ]
    if schedule is not None:
        args.extend(["--schedule", str(schedule)])
    if warmup_max_days is not None:
        args.extend(["--warmup-max-days", str(warmup_max_days)])
    if weather_year is not None:
        args.extend(["--weather-year", weather_year])
    if civil_timezone is not None:
        args.extend(["--civil-timezone", civil_timezone])
    return args


def _fleet_home(
    *,
    hpxml: Path,
    schedule: Path | None,
    weather: Path,
    bldg_id: int,
    start_time: str,
    duration_s: int,
    time_res_s: int,
    warmup: str,
    warmup_max_days: int | None,
    weather_year: str | None = None,
    civil_timezone: str | None = None,
) -> dict[str, Any]:
    return {
        "hpxml": str(hpxml),
        "schedule": None if schedule is None else str(schedule),
        "weather": str(weather),
        "bldg_id": bldg_id,
        "start_time": start_time,
        "duration_s": duration_s,
        "time_res_s": time_res_s,
        "warmup": warmup,
        "warmup_max_days": warmup_max_days,
        "weather_year": weather_year,
        "civil_timezone": civil_timezone,
    }


def _run_profile_sim_child(
    *,
    binary: Path,
    mode: str,
    profile: ProfileName,
    args: Sequence[str],
    timeout_s: float,
) -> tuple[ProcessMeasurement, dict[str, Any]]:
    measurement = _run_command([str(binary), mode, *args], cwd=REPO_ROOT, timeout_s=timeout_s)
    payload = parse_profile_sim_output(measurement.stdout, mode, profile)
    return measurement, payload


def _paired_child_summaries(
    *,
    workload: str,
    rounds: int,
    timeout_s: float,
    run_child,
) -> dict[str, Any]:
    per_profile: dict[ProfileName, list[dict[str, Any]]] = {"fast": [], "accurate": []}
    for round_index in range(rounds):
        for profile in round_profile_order(round_index):
            per_profile[profile].append(run_child(profile, round_index))
    fast_wall = [item["wall_s"] for item in per_profile["fast"]]
    accurate_wall = [item["wall_s"] for item in per_profile["accurate"]]
    fast_rss = [item["rss_mib"] for item in per_profile["fast"]]
    accurate_rss = [item["rss_mib"] for item in per_profile["accurate"]]
    fast_cpu = [item["cpu_s"] for item in per_profile["fast"]]
    accurate_cpu = [item["cpu_s"] for item in per_profile["accurate"]]
    wall = summarize_paired_rounds(
        fast_wall, accurate_wall, minimum_rounds=3, context=f"{workload} wall"
    )
    rss = summarize_paired_rounds(
        fast_rss, accurate_rss, minimum_rounds=3, context=f"{workload} rss"
    )
    cpu = summarize_paired_rounds(
        fast_cpu, accurate_cpu, minimum_rounds=3, context=f"{workload} cpu"
    )
    return {
        "workload": workload,
        "wall": wall,
        "rss": rss,
        "cpu": cpu,
        "per_profile": per_profile,
    }


def resolve_manifest_path(entry: dict[str, Any], roots: dict[str, Path]) -> Path:
    """Resolve one manifest file reference, refusing absolute or escaping paths."""
    root_name = entry.get("root")
    path = entry.get("path")
    if root_name not in roots or not isinstance(path, str):
        raise MeasurementError(f"corpus manifest file reference is malformed: {entry!r}")
    relative = Path(path)
    if relative.is_absolute() or ".." in relative.parts:
        raise MeasurementError(f"corpus manifest path {path!r} must be relative without '..'")
    root = roots[root_name].resolve()
    candidate = (root / relative).resolve()
    try:
        candidate.relative_to(root)
    except ValueError as err:
        raise MeasurementError(f"corpus manifest path {path!r} escapes corpus root") from err
    return candidate


def _verify_manifest_file(path: Path, entry: dict[str, Any]) -> None:
    """Verify one corpus input against its pinned SHA-256 before measuring it."""
    expected = entry.get("sha256")
    if not isinstance(expected, str):
        raise MeasurementError(f"corpus manifest file reference lacks SHA-256: {entry!r}")
    try:
        expected_digest = bytes.fromhex(expected)
    except ValueError as err:
        raise MeasurementError(f"invalid SHA-256 for {path}: {expected!r}") from err
    if len(expected_digest) != 32:
        raise MeasurementError(f"invalid SHA-256 for {path}: {expected!r}")
    digest = hashlib.sha256()
    try:
        with path.open("rb") as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest.update(chunk)
    except OSError as err:
        raise MeasurementError(f"cannot hash corpus file {path}: {err}") from err
    if digest.digest() != expected_digest:
        raise MeasurementError(
            f"corpus file SHA-256 mismatch for {path}: "
            f"expected {expected}, got {digest.hexdigest()}"
        )


def _resolve_corpus_input(entry: dict[str, Any], roots: dict[str, Path]) -> Path:
    path = resolve_manifest_path(entry, roots)
    if not path.is_file():
        raise MeasurementError(f"corpus file missing: {path}")
    _verify_manifest_file(path, entry)
    return path


def _format_fixed_offset(hours: float) -> str:
    if not math.isfinite(hours):
        raise MeasurementError(f"site UTC offset must be finite, got {hours!r}")
    total_minutes = int(round(abs(hours) * 60.0))
    sign = "+" if hours >= 0.0 else "-"
    return f"{sign}{total_minutes // 60:02d}:{total_minutes % 60:02d}"


def resolve_resstock_start_time(hpxml: Path, weather: Path) -> str:
    """Resolve the actual-year January 1 local start from HPXML site and weather."""
    try:
        tree = ET.parse(hpxml)
    except (OSError, ET.ParseError) as err:
        raise MeasurementError(f"cannot parse HPXML {hpxml}: {err}") from err
    offset_node = tree.find(".//{*}TimeZone/{*}UTCOffset")
    if offset_node is None or offset_node.text is None:
        raise MeasurementError(f"{hpxml} has no Site/TimeZone/UTCOffset")
    try:
        offset_hours = float(offset_node.text.strip())
    except ValueError as err:
        raise MeasurementError(f"{hpxml} has a non-numeric UTCOffset {offset_node.text!r}") from err
    offset = _format_fixed_offset(offset_hours)
    try:
        with weather.open(encoding="utf-8") as handle:
            header = handle.readline()
            first_record = handle.readline()
    except OSError as err:
        raise MeasurementError(f"cannot read weather file {weather}: {err}") from err
    if not header or not first_record:
        raise MeasurementError(f"weather file {weather} has no dated records")
    date_text = first_record.split(",", 1)[0].strip()
    try:
        year = int(date_text[:4])
    except ValueError as err:
        raise MeasurementError(
            f"weather file {weather} first date {date_text!r} has no year"
        ) from err
    return f"{year:04d}-01-01T00:00:00{offset}"


def _validate_bedrooms_override(hpxml: Path, expected: object) -> None:
    """Ensure the raw HPXML and the manifest's bedroom override cannot diverge silently."""
    if expected is None:
        return
    if (
        isinstance(expected, bool)
        or not isinstance(expected, (int, float))
        or not math.isfinite(float(expected))
        or float(expected) <= 0.0
    ):
        raise MeasurementError(f"invalid bedrooms override for {hpxml}: {expected!r}")
    try:
        tree = ET.parse(hpxml)
    except (OSError, ET.ParseError) as err:
        raise MeasurementError(f"cannot parse HPXML {hpxml}: {err}") from err
    nodes = tree.findall(".//{*}BuildingConstruction/{*}NumberofBedrooms")
    if len(nodes) != 1 or nodes[0].text is None:
        raise MeasurementError(
            f"{hpxml} does not carry one NumberofBedrooms value for the manifest override"
        )
    try:
        actual = float(nodes[0].text.strip())
    except ValueError as err:
        raise MeasurementError(
            f"{hpxml} has a non-numeric NumberofBedrooms {nodes[0].text!r}"
        ) from err
    if actual != float(expected):
        raise MeasurementError(
            f"{hpxml} bedrooms {actual} do not match the corpus manifest "
            f"bedrooms override {float(expected)}"
        )


def _corpus_manifest() -> dict[str, Any]:
    if not CORPUS_MANIFEST.is_file():
        raise MeasurementError(f"corpus manifest missing: {CORPUS_MANIFEST}")
    try:
        document = json.loads(CORPUS_MANIFEST.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as err:
        raise MeasurementError(f"corpus manifest unreadable or invalid: {err}") from err
    if not isinstance(document, dict):
        raise MeasurementError(f"corpus manifest is not an object: {CORPUS_MANIFEST}")
    return document


def _corpus_home_entries(manifest: dict[str, Any], kind: str) -> list[dict[str, Any]]:
    corpus_c = manifest.get("corpus_c")
    if not isinstance(corpus_c, dict):
        raise MeasurementError("corpus manifest lacks corpus_c")
    homes = corpus_c.get("homes")
    if not isinstance(homes, dict):
        raise MeasurementError("corpus manifest lacks corpus_c.homes")
    if kind == "tier1b":
        tiers = corpus_c.get("tier1b")
        if not isinstance(tiers, dict) or not isinstance(tiers.get("homes"), list):
            raise MeasurementError("corpus manifest lacks corpus_c.tier1b.homes")
        ids = [entry["bldg_id"] for entry in tiers["homes"]]
    elif kind == "tier2":
        tier2 = corpus_c.get("tier2")
        if not isinstance(tier2, dict) or not isinstance(tier2.get("premises"), list):
            raise MeasurementError("corpus manifest lacks corpus_c.tier2.premises")
        ids = [entry["truth_id"] for entry in tier2["premises"]]
    else:
        raise MeasurementError(f"unknown corpus home kind {kind!r}")
    selected: list[dict[str, Any]] = []
    for bldg_id in ids:
        key = f"bldg{int(bldg_id):07d}"
        if key not in homes:
            raise MeasurementError(f"corpus manifest homes lacks {key}")
        selected.append(homes[key])
    return selected


def build_corpus_specs(
    *,
    manifest: dict[str, Any],
    calibration_root: Path,
    cache_root: Path,
    defaults: Path,
) -> dict[str, Any]:
    """Resolve Corpus B and C file paths from the committed manifest."""
    roots = {"repo": REPO_ROOT, "calibration": calibration_root, "cache": cache_root}
    specs: dict[str, Any] = {"tier1b": [], "tier2": [], "nzertf": []}
    for kind in ("tier1b", "tier2"):
        entries = _corpus_home_entries(manifest, kind)
        for entry in entries:
            hpxml = _resolve_corpus_input(entry["home_xml"], roots)
            schedule = _resolve_corpus_input(entry["schedule"], roots)
            weather = _resolve_corpus_input(entry["weather"], roots)
            _validate_bedrooms_override(hpxml, entry.get("bedrooms"))
            specs[kind].append(
                {
                    "hpxml": hpxml,
                    "schedule": schedule,
                    "weather": weather,
                    "bldg_id": int(entry["bldg_id"]),
                    "defaults": defaults,
                    "start_time": resolve_resstock_start_time(hpxml, weather),
                }
            )
    corpus_b = manifest.get("corpus_b")
    if not isinstance(corpus_b, dict) or not isinstance(corpus_b.get("years"), list):
        raise MeasurementError("corpus manifest lacks corpus_b.years")
    for year in corpus_b["years"]:
        hpxml = _resolve_corpus_input(year["hpxml"], roots)
        schedule = _resolve_corpus_input(year["schedule"], roots)
        weather = _resolve_corpus_input(year["weather"], roots)
        specs["nzertf"].append(
            {
                "study_year": int(year["study_year"]),
                "hpxml": hpxml,
                "schedule": schedule,
                "weather": weather,
                "defaults": defaults,
            }
        )
    if len(specs["tier1b"]) != 42:
        raise MeasurementError(f"expected 42 Tier 1B homes, got {len(specs['tier1b'])}")
    if len(specs["tier2"]) != 12:
        raise MeasurementError(f"expected 12 Tier 2 premises, got {len(specs['tier2'])}")
    if len(specs["nzertf"]) != 2:
        raise MeasurementError(f"expected 2 NZERTF study years, got {len(specs['nzertf'])}")
    return specs


def _run_fleet_workload(
    *,
    profile_sim: Path,
    workload: str,
    homes: Sequence[dict[str, Any]],
    rounds: int,
    timeout_s: float,
    chunk_size: int = 64,
    threads: int = 8,
    report_frequency: str = "hourly",
    alignment: str | None = None,
) -> dict[str, Any]:
    if not homes:
        raise MeasurementError(f"{workload}: at least one home is required")
    durations = {int(home.get("duration_s", 365 * 86_400)) for home in homes}
    if len(durations) != 1:
        raise MeasurementError(f"{workload}: utility accounting needs one shared horizon")
    duration_s = durations.pop()
    if duration_s <= 0:
        raise MeasurementError(f"{workload}: duration must be positive, got {duration_s}")
    simulated_years = duration_s / (365 * 86_400)
    spec_homes = [
        _fleet_home(
            hpxml=home["hpxml"],
            schedule=home.get("schedule"),
            weather=home["weather"],
            bldg_id=int(home["bldg_id"]),
            start_time=home["start_time"],
            duration_s=int(home.get("duration_s", 365 * 86_400)),
            time_res_s=int(home.get("time_res_s", 3600)),
            warmup=home.get("warmup", "converge"),
            warmup_max_days=(
                None if home.get("warmup_max_days") is None else int(home["warmup_max_days"])
            ),
            weather_year=home.get("weather_year"),
            civil_timezone=home.get("civil_timezone"),
        )
        for home in homes
    ]
    spec_payload = {
        "homes": spec_homes,
        "chunk_size": chunk_size,
        "threads": threads,
        "report_frequency": report_frequency,
        "alignment": alignment,
        "defaults": str(homes[0]["defaults"]),
    }

    def run(profile_name: ProfileName, _round_index: int) -> dict[str, Any]:
        with tempfile.TemporaryDirectory(prefix="hares-profile-fleet-") as directory:
            spec_path = Path(directory) / "spec.json"
            spec_path.write_text(json.dumps(spec_payload), encoding="utf-8")
            fleet_args = [
                "--profile",
                profile_name,
                "--spec",
                str(spec_path),
                "--chunk-size",
                str(chunk_size),
                "--threads",
                str(threads),
                "--report-frequency",
                report_frequency,
            ]
            if alignment is not None:
                fleet_args.extend(["--alignment", alignment])
            measurement, payload = _run_profile_sim_child(
                binary=profile_sim,
                mode="fleet",
                profile=profile_name,
                args=fleet_args,
                timeout_s=timeout_s,
            )
        return {
            "wall_s": float(payload["runtime_s"]),
            "total_s": float(payload["total_s"]),
            "construction_s": float(payload["construction_s"]),
            "rss_mib": measurement.peak_rss_mib,
            "process_wall_s": measurement.wall_s,
            "cpu_s": measurement.cpu_total_s,
            "payload": payload,
        }

    summary = _paired_child_summaries(
        workload=workload, rounds=rounds, timeout_s=timeout_s, run_child=run
    )
    summary["threads"] = threads
    summary["chunk_size"] = chunk_size
    summary["report_frequency"] = report_frequency
    summary["simulated_years"] = simulated_years
    if alignment is not None:
        summary["alignment"] = alignment
    return summary


def _python_child(args: argparse.Namespace) -> int:
    """Hidden child mode for the Python wrapper overhead measurement."""
    import hares
    from hares import (
        Alignment,
        Dwelling,
        DwellingConfig,
        Fleet,
        FleetReport,
        Frequency,
        Selection,
        SimulationConfig,
    )

    mode = args.python_mode
    profile = args.profile
    spec = json.loads(Path(args.spec).read_text(encoding="utf-8"))
    if mode == "dwelling":
        toml = (
            f'start_time = "{spec["start_time"]}"\n'
            f"duration = {int(spec['duration_s'])}\n"
            f"time_res = {int(spec['time_res_s'])}\n"
            "master_seed = 0\n"
            f'physics_profile = "{profile}"\n'
            'warmup = "disabled"\n'
        )
        config = SimulationConfig.from_toml(toml)
        started = time.perf_counter()
        dwelling = Dwelling.from_hpxml(
            spec["hpxml"],
            spec.get("schedule"),
            spec["weather"],
            config,
            bldg_id=int(spec.get("bldg_id", 1)),
            defaults=spec["defaults"],
        )
        dwelling.initialize()
        construction_s = time.perf_counter() - started
        resolved = dwelling.resolved_model().get("physics")
        resolved_profile = require_physics_profile(
            resolved.get("profile") if isinstance(resolved, dict) else None,
            profile,
            "Python dwelling child",
        )
        started = time.perf_counter()
        dwelling.simulate()
        runtime_s = time.perf_counter() - started
        print(
            json.dumps(
                {
                    "mode": "dwelling",
                    "profile": resolved_profile,
                    "construction_s": construction_s,
                    "runtime_s": runtime_s,
                    "total_s": construction_s + runtime_s,
                    "hares_file": getattr(hares, "__file__", None),
                }
            )
        )
        return 0
    if mode == "fleet":
        if not spec["homes"]:
            raise SystemExit("Python fleet child needs at least one home")
        configs = []
        first_home: dict[str, Any] | None = None
        first_toml: str | None = None
        for home in spec["homes"]:
            toml = (
                f'start_time = "{home["start_time"]}"\n'
                f"duration = {int(home['duration_s'])}\n"
                f"time_res = {int(home['time_res_s'])}\n"
                "master_seed = 0\n"
                f'physics_profile = "{profile}"\n'
                f'weather_year = "{home.get("weather_year", "actual")}"\n'
                "[warmup]\n"
                f"max_days = {int(home.get('warmup_max_days') or 25)}\n"
            )
            config = DwellingConfig(
                home["hpxml"],
                home.get("schedule"),
                home["weather"],
                SimulationConfig.from_toml(toml),
                bldg_id=int(home["bldg_id"]),
                defaults=home["defaults"],
            )
            require_physics_profile(config.config.physics_profile, profile, "Python fleet child")
            if first_home is None:
                first_home = home
                first_toml = toml
            configs.append(config)
        assert first_home is not None and first_toml is not None
        probe = Dwelling.from_hpxml(
            first_home["hpxml"],
            first_home.get("schedule"),
            first_home["weather"],
            SimulationConfig.from_toml(first_toml),
            bldg_id=int(first_home["bldg_id"]),
            defaults=first_home["defaults"],
        )
        probe.initialize()
        resolved = probe.resolved_model().get("physics")
        resolved_profile = require_physics_profile(
            resolved.get("profile") if isinstance(resolved, dict) else None,
            profile,
            "Python fleet child",
        )
        del probe
        started = time.perf_counter()
        alignment = Alignment.local_clock() if spec.get("alignment") == "local_clock" else None
        fleet = (
            Fleet.from_buildings(configs, alignment=alignment)
            if alignment is not None
            else Fleet.from_buildings(configs)
        )
        construction_s = time.perf_counter() - started
        report = FleetReport(Selection.verbosity(0), Frequency.hourly())
        started = time.perf_counter()
        result = fleet.simulate(
            report,
            n_threads=int(spec.get("threads", 8)),
            chunk_size=int(spec.get("chunk_size", 64)),
            raise_on_failure=True,
        )
        runtime_s = time.perf_counter() - started
        if result.n_succeeded != len(configs):
            raise SystemExit(f"fleet completed {result.n_succeeded} of {len(configs)} homes")
        print(
            json.dumps(
                {
                    "mode": "fleet",
                    "profile": resolved_profile,
                    "homes": len(configs),
                    "folded_homes": result.n_succeeded,
                    "construction_s": construction_s,
                    "runtime_s": runtime_s,
                    "total_s": construction_s + runtime_s,
                    "hares_file": getattr(hares, "__file__", None),
                }
            )
        )
        return 0
    raise SystemExit(f"unknown python child mode {mode!r}")


def collect_host_metadata(*, build_features: Sequence[str]) -> dict[str, Any]:
    """Gather the host and build metadata the protocol requires."""
    for feature in build_features:
        if not isinstance(feature, str) or not feature.strip():
            raise MeasurementError(f"build feature must be a nonempty string, got {feature!r}")
    git_sha = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    git_status = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    rustc = subprocess.run(
        ["rustc", "--version"],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    cpu_model = "unknown"
    physical_cores = 0
    try:
        lscpu = subprocess.run(["lscpu"], check=True, capture_output=True, text=True).stdout
        for line in lscpu.splitlines():
            if line.startswith("Model name:"):
                cpu_model = line.split(":", 1)[1].strip()
            elif line.startswith("Core(s) per socket:"):
                cores_per_socket = int(line.split(":", 1)[1].strip())
                sockets = 1
                for other in lscpu.splitlines():
                    if other.startswith("Socket(s):"):
                        sockets = int(other.split(":", 1)[1].strip())
                physical_cores = cores_per_socket * sockets
    except (OSError, subprocess.CalledProcessError, ValueError):
        pass
    if physical_cores <= 0:
        physical_cores = os.cpu_count() or 0
    return {
        "git_sha": git_sha,
        "git_dirty": bool(git_status.strip()),
        "rustc": rustc,
        "build_profile": "release (bench profile for Criterion binaries)",
        "build_features": list(build_features),
        "cpu_model": cpu_model,
        "logical_cores": os.cpu_count() or 0,
        "physical_cores": physical_cores,
        "host_load_before": list(os.getloadavg()),
        "host_load_after": list(os.getloadavg()),
        "rss_method": (
            "fresh-child wait4 ru_maxrss (KiB on Linux, MiB reported); child also "
            "reads /proc/self/status VmHWM"
        ),
        "measurement_date": time.strftime("%Y-%m-%d", time.gmtime()),
        "kernel": platform.release(),
        "platform": platform.platform(),
    }


def _load_campaign(path: Path) -> dict[str, Any]:
    if not path.is_file():
        raise MeasurementError(f"campaign JSON missing: {path}")
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as err:
        raise MeasurementError(f"campaign JSON unreadable or invalid: {err}") from err
    if not isinstance(document, dict):
        raise MeasurementError(f"campaign JSON is not an object: {path}")
    return document


def _write_json(path: Path, document: dict[str, Any]) -> None:
    write_json_atomic(path, document)


def analyze_campaign(document: dict[str, Any]) -> dict[str, Any]:
    """Derive J-10 acceptance, utility formulas, and retention review from measurements."""
    paired_rows: list[dict[str, Any]] = []
    for section in (
        "bench_pairs",
        "profile_sim_pairs",
        "fleet_pairs",
        "retained_pairs",
        "checkpoint_pairs",
        "corpus",
    ):
        rows = document.get(section, {} if section == "corpus" else [])
        if section == "corpus":
            if not isinstance(rows, dict):
                raise MeasurementError("corpus must be an object")
            iterable: Iterable[dict[str, Any]] = rows.values()
        else:
            if not isinstance(rows, list):
                raise MeasurementError(f"{section} must be a list")
            iterable = rows
        for row in iterable:
            if not isinstance(row, dict):
                raise MeasurementError(f"{section} rows must be objects")
            workload = row.get("workload")
            if not isinstance(workload, str) or not workload:
                raise MeasurementError(f"{section} row needs a non-empty workload name")
            wall = row.get("wall")
            rss = row.get("rss")
            if not isinstance(wall, dict) or not isinstance(rss, dict):
                raise MeasurementError(f"{workload}: missing wall and rss summaries")
            for channel, summary in (("wall", wall), ("rss", rss)):
                rounds = summary.get("rounds")
                if isinstance(rounds, bool) or not isinstance(rounds, int) or rounds < 3:
                    raise MeasurementError(
                        f"{workload} {channel}: at least 3 paired rounds, got {rounds!r}"
                    )
                raw_ratios = summary.get("per_round_ratios")
                if not isinstance(raw_ratios, list):
                    raise MeasurementError(f"{workload} {channel}: per_round_ratios must be a list")
                ratios = _require_finite_values(
                    raw_ratios, f"{workload} {channel} per_round_ratios"
                )
                if len(ratios) != rounds:
                    raise MeasurementError(
                        f"{workload} {channel}: declared {rounds} rounds but "
                        f"per_round_ratios has {len(ratios)} values"
                    )
                if any(value <= 0.0 for value in ratios):
                    raise MeasurementError(
                        f"{workload} {channel}: per-round ratios must be positive"
                    )
                declared_median = summary.get("ratio_median")
                if (
                    isinstance(declared_median, bool)
                    or not isinstance(declared_median, (int, float))
                    or not math.isfinite(float(declared_median))
                ):
                    raise MeasurementError(
                        f"{workload} {channel}: ratio_median must be finite numeric"
                    )
                if median(ratios) != float(declared_median):
                    raise MeasurementError(
                        f"{workload} {channel}: ratio_median does not match per_round_ratios"
                    )
            paired_rows.append(
                {
                    "workload": workload,
                    "wall_ratio": wall["ratio_median"],
                    "rss_ratio": rss["ratio_median"],
                }
            )
    if not paired_rows:
        raise MeasurementError("campaign has no paired workload rows to evaluate")
    affected = [
        row
        for row in paired_rows
        if row["workload"] not in ("thermal_step", "rc_solver", "allocations", "retained_memory")
    ]
    acceptance = evaluate_j10_acceptance(affected)
    measured_workloads = {row["workload"] for row in affected}
    missing_workloads = sorted(REQUIRED_CAMPAIGN_WORKLOADS - measured_workloads)
    acceptance["complete"] = not missing_workloads
    if missing_workloads:
        acceptance["passed"] = False
        acceptance["failures"].append(
            "incomplete campaign; missing affected workloads: " + ", ".join(missing_workloads)
        )
    retention_workloads: dict[str, Any] = {}
    for name in (
        "single_building/1_year",
        "rl_step/dwelling_step_single",
        "single_building/1_year@900s",
    ):
        match = next((row for row in paired_rows if row["workload"] == name), None)
        if match is not None:
            retention_workloads[name] = evaluate_retention_trigger(
                match["wall_ratio"], match["rss_ratio"]
            )
    utility: dict[str, Any] = {}
    utility_rows: list[dict[str, Any]] = []
    for section_name in ("fleet_pairs", "corpus"):
        rows = document.get(section_name, [])
        if isinstance(rows, dict):
            utility_rows.extend(row for row in rows.values() if isinstance(row, dict))
        elif isinstance(rows, list):
            utility_rows.extend(row for row in rows if isinstance(row, dict))
    for row in utility_rows:
        if "homes" not in row or "wall" not in row:
            continue
        homes = int(row["homes"])
        fast_wall = float(row["wall"]["fast_median"])
        accurate_wall = float(row["wall"]["accurate_median"])
        simulated_years = float(row["simulated_years"])
        cpu = row.get("cpu")
        if not isinstance(cpu, dict):
            raise MeasurementError(f"{row.get('workload', 'fleet')}: missing CPU summary")
        fast_cpu = float(cpu["fast_median"])
        accurate_cpu = float(cpu["accurate_median"])
        effective_cores = int(row.get("threads", 8)) if homes > 1 else 1
        utility[row.get("workload", "fleet")] = {
            "fast": utility_formulas(
                homes=homes,
                simulated_years=simulated_years,
                wall_s=fast_wall,
                cpu_s=fast_cpu,
                effective_cores=effective_cores,
            ),
            "accurate": utility_formulas(
                homes=homes,
                simulated_years=simulated_years,
                wall_s=accurate_wall,
                cpu_s=accurate_cpu,
                effective_cores=effective_cores,
            ),
            "threads": effective_cores,
            "chunk_size": row.get("chunk_size"),
            "report_frequency": row.get("report_frequency", "hourly"),
        }
    return {
        "paired_workloads": paired_rows,
        "j10_acceptance": acceptance,
        "retention_review": retention_workloads,
        "utility_formulas": utility,
        "energyplus_comparison": {
            "status": "pending",
            "reason": ENERGYPLUS_PENDING_REASON,
        },
        "neutral_controls": {
            "targets": list(NEUTRAL_CONTROLS),
            "profile_axis": False,
            "threshold_ratio": 1.20,
            "accepted_ratios": {},
            "note": "profile-neutral controls retain THRESHOLD_RATIO=1.20 and ACCEPTED_RATIOS=()",
        },
    }


def run_campaign(args: argparse.Namespace) -> int:
    output = Path(args.output)
    document: dict[str, Any] = _load_campaign(output) if output.is_file() else {}
    phases = set(args.phases.split(",")) if args.phases else set(CAMPAIGN_PHASES)
    unknown_phases = sorted(phases - CAMPAIGN_PHASES)
    if unknown_phases:
        raise MeasurementError(
            f"unknown campaign phase(s): {', '.join(unknown_phases)}; "
            f"expected {', '.join(sorted(CAMPAIGN_PHASES))}"
        )
    rounds = int(args.rounds)
    if rounds < 3:
        raise MeasurementError(f"--rounds must be at least 3, got {rounds}")
    if "retained" in phases and args.retained_homes <= 0:
        raise MeasurementError(f"--retained-homes must be positive, got {args.retained_homes}")
    if phases != {"metadata"}:
        for key in DERIVED_ANALYSIS_KEYS:
            document.pop(key, None)
    build_features = parse_build_features(args.build_features)
    metadata = document.get("metadata") or collect_host_metadata(build_features=build_features)
    metadata["host_load_before"] = list(os.getloadavg())
    document["metadata"] = metadata
    _write_json(output, document)

    if "bench" in phases:
        workloads = (
            parse_bench_workloads(args.bench_workloads)
            if args.bench_workloads
            else list(DEFAULT_BENCH_WORKLOADS)
        )

        def save_bench(rows: list[dict[str, Any]]) -> None:
            document["bench_pairs"] = rows
            _write_json(output, document)

        document["bench_pairs"] = run_bench_pairs(
            bench_dir=Path(args.bench_dir),
            workloads=workloads,
            rounds=rounds,
            criterion_root=REPO_ROOT / "target" / "criterion",
            timeout_s=float(args.timeout_s),
            on_result=save_bench,
        )
        _write_json(output, document)

    profile_sim = Path(args.profile_sim)
    fixture_dir = REPO_ROOT / "tests/fixtures/resstock/2025.1/bldg0000007"
    resstock_weather = REPO_ROOT / "tests/fixtures/resstock/2025.1/weather/G0100590_2018.csv"
    defaults = REPO_ROOT / "python/hares/defaults"

    def single_run(
        profile: ProfileName, duration_s: int = 30 * 86_400, time_res_s: int = 900
    ) -> dict[str, Any]:
        base_args = _home_args(
            profile=profile,
            hpxml=fixture_dir / "home.xml",
            schedule=fixture_dir / "in.schedules.csv",
            weather=resstock_weather,
            defaults=defaults,
            start_time="2018-01-01T00:00:00-07:00",
            duration_s=duration_s,
            time_res_s=time_res_s,
            warmup="disabled",
        )
        measurement, payload = _run_profile_sim_child(
            binary=profile_sim,
            mode="measure",
            profile=profile,
            args=base_args,
            timeout_s=float(args.timeout_s),
        )
        return {
            "wall_s": float(payload["runtime_s"]),
            "total_s": float(payload["total_s"]),
            "construction_s": float(payload["construction_s"]),
            "rss_mib": measurement.peak_rss_mib,
            "process_wall_s": measurement.wall_s,
            "cpu_s": measurement.cpu_total_s,
            "payload": payload,
        }

    if "single" in phases:
        single_rows: list[dict[str, Any]] = []
        for duration_label, duration_s in (("30_day", 30 * 86_400), ("1_year", 365 * 86_400)):
            for time_res_s in (30, 60, 900):
                workload = f"single_building/{duration_label}@{time_res_s}s"

                def run_single(
                    profile: ProfileName,
                    round_index: int,
                    d: int = duration_s,
                    tr: int = time_res_s,
                ) -> dict[str, Any]:
                    return single_run(profile, d, tr)

                summary = _paired_child_summaries(
                    workload=workload,
                    rounds=rounds,
                    timeout_s=float(args.timeout_s),
                    run_child=run_single,
                )
                if duration_label == "1_year" and time_res_s == 900:
                    summary["workload"] = "single_building/1_year@900s"
                single_rows.append(summary)
        document["profile_sim_pairs"] = single_rows
        _write_json(output, document)

    if "fleet" in phases:
        base_home = {
            "hpxml": fixture_dir / "home.xml",
            "schedule": fixture_dir / "in.schedules.csv",
            "weather": resstock_weather,
            "bldg_id": 1,
            "start_time": "2018-01-01T00:00:00-07:00",
            "duration_s": 86_400,
            "time_res_s": 900,
            "warmup": "disabled",
            "warmup_max_days": None,
            "defaults": defaults,
        }
        fleet_rows: list[dict[str, Any]] = []
        for homes_count in (10, 100, 1000):
            homes = [{**base_home, "bldg_id": index + 1} for index in range(homes_count)]
            row = _run_fleet_workload(
                profile_sim=profile_sim,
                workload=f"fleet/{homes_count}@900s",
                homes=homes,
                rounds=rounds,
                timeout_s=float(args.timeout_s),
            )
            row["homes"] = homes_count
            fleet_rows.append(row)
        document["fleet_pairs"] = fleet_rows
        _write_json(output, document)

    if "retained" in phases:

        def retained_run(profile: ProfileName, _round_index: int) -> dict[str, Any]:
            measurement, payload = _run_profile_sim_child(
                binary=profile_sim,
                mode="retained",
                profile=profile,
                args=_home_args(
                    profile=profile,
                    hpxml=fixture_dir / "home.xml",
                    schedule=fixture_dir / "in.schedules.csv",
                    weather=resstock_weather,
                    defaults=defaults,
                    start_time="2018-01-01T00:00:00-07:00",
                    duration_s=30 * 86_400,
                    time_res_s=900,
                    warmup="disabled",
                )
                + ["--homes", str(args.retained_homes)],
                timeout_s=float(args.timeout_s),
            )
            return {
                "wall_s": float(payload["build_s"]),
                "rss_mib": measurement.peak_rss_mib,
                "process_wall_s": measurement.wall_s,
                "cpu_s": measurement.cpu_total_s,
                "payload": payload,
            }

        retained = _paired_child_summaries(
            workload="retained_memory",
            rounds=rounds,
            timeout_s=float(args.timeout_s),
            run_child=retained_run,
        )
        retained["homes"] = int(args.retained_homes)
        retained["per_dwelling_retained_kb"] = {
            profile: [
                float(item["payload"]["per_dwelling_retained_kb"])
                for item in retained["per_profile"][profile]
            ]
            for profile in PROFILES
        }
        retained["per_1000_live_homes_retained_gib"] = {
            profile: [
                float(item["payload"]["per_1000_live_homes_retained_gib"])
                for item in retained["per_profile"][profile]
            ]
            for profile in PROFILES
        }
        document["retained_pairs"] = [retained]
        _write_json(output, document)

    if "allocations" in phases:
        alloc_binary = Path(args.profile_sim_alloc)
        census: dict[str, list[dict[str, Any]]] = {profile: [] for profile in PROFILES}
        for round_index in range(rounds):
            for profile in round_profile_order(round_index):
                measurement, payload = _run_profile_sim_child(
                    binary=alloc_binary,
                    mode="allocations",
                    profile=profile,
                    args=_home_args(
                        profile=profile,
                        hpxml=fixture_dir / "home.xml",
                        schedule=fixture_dir / "in.schedules.csv",
                        weather=resstock_weather,
                        defaults=defaults,
                        start_time="2018-01-01T00:00:00-07:00",
                        duration_s=30 * 86_400,
                        time_res_s=900,
                        warmup="disabled",
                    )
                    + ["--steps", "100", "--settle-steps", "4"],
                    timeout_s=float(args.timeout_s),
                )
                payload["process_wall_s"] = measurement.wall_s
                payload["rss_mib"] = measurement.peak_rss_mib
                census[profile].append(payload)
        document["allocation_census"] = census
        _write_json(output, document)

    if "checkpoint" in phases:

        def checkpoint_run(profile: ProfileName, _round_index: int) -> dict[str, Any]:
            measurement, payload = _run_profile_sim_child(
                binary=profile_sim,
                mode="checkpoint",
                profile=profile,
                args=_home_args(
                    profile=profile,
                    hpxml=fixture_dir / "home.xml",
                    schedule=fixture_dir / "in.schedules.csv",
                    weather=resstock_weather,
                    defaults=defaults,
                    start_time="2018-01-01T00:00:00-07:00",
                    duration_s=48 * 3_600,
                    time_res_s=900,
                    warmup="disabled",
                )
                + ["--prefix-steps", "96", "--reps", "5"],
                timeout_s=float(args.timeout_s),
            )
            restore_median = median(payload["restore_samples_s"])
            return {
                "wall_s": restore_median,
                "rss_mib": measurement.peak_rss_mib,
                "process_wall_s": measurement.wall_s,
                "cpu_s": measurement.cpu_total_s,
                "restore_median_s": restore_median,
                "checkpoint_json_bytes": int(payload["checkpoint_json_bytes"]),
                "checkpoint_postcard_bytes": int(payload["checkpoint_postcard_bytes"]),
                "save_s": float(payload["save_s"]),
                "deserialize_s": float(payload["deserialize_s"]),
            }

        checkpoint = _paired_child_summaries(
            workload="checkpoint",
            rounds=rounds,
            timeout_s=float(args.timeout_s),
            run_child=checkpoint_run,
        )
        document["checkpoint_pairs"] = [checkpoint]
        _write_json(output, document)

    if "corpus" in phases:
        manifest = _corpus_manifest()
        specs = build_corpus_specs(
            manifest=manifest,
            calibration_root=resolve_calibration_root(args.calibration_root),
            cache_root=resolve_cache_root(args.cache_root),
            defaults=defaults,
        )
        corpus_rows: dict[str, dict[str, Any]] = {}
        for kind in ("tier1b", "tier2"):
            homes = [
                {
                    **home,
                    "duration_s": 365 * 86_400,
                    "time_res_s": 3600,
                    "warmup": "converge",
                    "warmup_max_days": 40,
                    "weather_year": "actual",
                }
                for home in specs[kind]
            ]
            corpus_rows[f"resstock_{kind}"] = _run_fleet_workload(
                profile_sim=profile_sim,
                workload=f"corpus_c/{kind}",
                homes=homes,
                rounds=rounds,
                timeout_s=float(args.timeout_s),
                alignment="local_clock",
            )
            corpus_rows[f"resstock_{kind}"]["homes"] = len(homes)
        for year in specs["nzertf"]:
            year_homes = [
                {
                    **year,
                    "bldg_id": int(year["study_year"]),
                    "start_time": "2001-01-01T00:00:00-05:00",
                    "duration_s": 365 * 86_400,
                    "time_res_s": 3600,
                    "warmup": "converge",
                    "warmup_max_days": 40,
                    "weather_year": "typical",
                    "civil_timezone": "America/New_York",
                }
            ]

            def nzertf_run(
                profile: ProfileName, _round_index: int, homes=year_homes
            ) -> dict[str, Any]:
                home = homes[0]
                measurement, payload = _run_profile_sim_child(
                    binary=profile_sim,
                    mode="measure",
                    profile=profile,
                    args=_home_args(
                        profile=profile,
                        hpxml=home["hpxml"],
                        schedule=home["schedule"],
                        weather=home["weather"],
                        defaults=home["defaults"],
                        start_time=home["start_time"],
                        duration_s=home["duration_s"],
                        time_res_s=home["time_res_s"],
                        warmup=home["warmup"],
                        warmup_max_days=home["warmup_max_days"],
                        weather_year=home["weather_year"],
                        civil_timezone=home["civil_timezone"],
                        bldg_id=home["bldg_id"],
                    ),
                    timeout_s=float(args.timeout_s),
                )
                return {
                    "wall_s": float(payload["runtime_s"]),
                    "total_s": float(payload["total_s"]),
                    "construction_s": float(payload["construction_s"]),
                    "rss_mib": measurement.peak_rss_mib,
                    "process_wall_s": measurement.wall_s,
                    "cpu_s": measurement.cpu_total_s,
                }

            nzertf_row = _paired_child_summaries(
                workload=f"corpus_b/nzertf_year{year['study_year']}",
                rounds=rounds,
                timeout_s=float(args.timeout_s),
                run_child=nzertf_run,
            )
            nzertf_row["homes"] = 1
            nzertf_row["simulated_years"] = 1.0
            corpus_rows[f"nzertf_year{year['study_year']}"] = nzertf_row
        document["corpus"] = corpus_rows
        _write_json(output, document)

    if "python" in phases:
        python_rows: dict[str, dict[str, Any]] = {}
        # Single dwelling wrapper overhead on the same 30-day 900 s workload.
        dwelling_spec = {
            "hpxml": str(fixture_dir / "home.xml"),
            "schedule": str(fixture_dir / "in.schedules.csv"),
            "weather": str(resstock_weather),
            "defaults": str(defaults),
            "bldg_id": 1,
            "start_time": "2018-01-01T00:00:00-07:00",
            "duration_s": 30 * 86_400,
            "time_res_s": 900,
        }
        rust_dwelling_row = next(
            (
                row
                for row in document.get("profile_sim_pairs", [])
                if row["workload"] == "single_building/30_day@900s"
            ),
            None,
        )
        if rust_dwelling_row is None:
            rust_dwelling_row = _paired_child_summaries(
                workload="single_building/30_day@900s",
                rounds=rounds,
                timeout_s=float(args.timeout_s),
                run_child=lambda profile, round_index: single_run(profile, 30 * 86_400, 900),
            )
        python_dwelling = _paired_python_child(
            args=args,
            mode="dwelling",
            workload="python_dwelling",
            spec=dwelling_spec,
            rounds=rounds,
        )
        python_rows["dwelling"] = {
            "python": python_dwelling,
            "rust": rust_dwelling_row,
        }
        # Fleet wrapper overhead on the 42-home Tier 1B corpus.
        manifest = _corpus_manifest()
        specs = build_corpus_specs(
            manifest=manifest,
            calibration_root=resolve_calibration_root(args.calibration_root),
            cache_root=resolve_cache_root(args.cache_root),
            defaults=defaults,
        )
        fleet_homes = [
            {
                **home,
                "weather_year": "actual",
                "duration_s": 365 * 86_400,
                "time_res_s": 3600,
                "warmup": "converge",
                "warmup_max_days": 40,
            }
            for home in specs["tier1b"]
        ]
        rust_fleet = document.get("corpus", {}).get("resstock_tier1b")
        if rust_fleet is None:
            rust_fleet = _run_fleet_workload(
                profile_sim=profile_sim,
                workload="corpus_c/tier1b",
                homes=fleet_homes,
                rounds=rounds,
                timeout_s=float(args.timeout_s),
                alignment="local_clock",
            )
        # Shrink to the minimum fleet spec the Python child consumes.
        py_spec = {
            "homes": [
                {
                    "hpxml": str(home["hpxml"]),
                    "schedule": str(home["schedule"]),
                    "weather": str(home["weather"]),
                    "bldg_id": int(home["bldg_id"]),
                    "defaults": str(home["defaults"]),
                    "start_time": home["start_time"],
                    "duration_s": 365 * 86_400,
                    "time_res_s": 3600,
                    "warmup_max_days": 40,
                    "weather_year": "actual",
                }
                for home in fleet_homes
            ],
            "alignment": "local_clock",
            "threads": 8,
            "chunk_size": 64,
        }
        python_fleet = _paired_python_child(
            args=args,
            mode="fleet",
            workload="python_fleet",
            spec=py_spec,
            rounds=rounds,
        )
        python_rows["fleet"] = {"python": python_fleet, "rust": rust_fleet}
        for entry in python_rows.values():
            py_med = entry["python"]["wall"]["accurate_median"]
            rust_med = entry["rust"]["wall"]["accurate_median"]
            entry["wrapper_overhead_s"] = py_med - rust_med
            entry["wrapper_overhead_pct"] = (
                100.0 * (py_med - rust_med) / rust_med if rust_med > 0.0 else 0.0
            )
        document["python_overhead"] = python_rows
        _write_json(output, document)

    metadata["host_load_after"] = list(os.getloadavg())
    document["metadata"] = metadata
    if any(
        document.get(section)
        for section in (
            "bench_pairs",
            "profile_sim_pairs",
            "fleet_pairs",
            "checkpoint_pairs",
            "corpus",
        )
    ):
        document.update(analyze_campaign(document))
    _write_json(output, document)
    print(f"wrote {output}")
    return 0


def _paired_python_child(
    *,
    args: argparse.Namespace,
    mode: str,
    workload: str,
    spec: dict[str, Any],
    rounds: int,
) -> dict[str, Any]:
    script = Path(__file__).resolve()

    def run(profile: ProfileName, _round_index: int) -> dict[str, Any]:
        with tempfile.TemporaryDirectory(prefix="hares-profile-python-") as directory:
            spec_path = Path(directory) / "spec.json"
            spec_path.write_text(json.dumps(spec), encoding="utf-8")
            env = dict(os.environ)
            python_path = str(REPO_ROOT / "python")
            existing = env.get("PYTHONPATH")
            env["PYTHONPATH"] = f"{python_path}{os.pathsep}{existing}" if existing else python_path
            measurement = _run_command(
                [
                    sys.executable,
                    str(script),
                    "_python_child",
                    "--python-mode",
                    mode,
                    "--profile",
                    profile,
                    "--spec",
                    str(spec_path),
                ],
                cwd=REPO_ROOT,
                timeout_s=float(args.timeout_s),
                env=env,
            )
            payload = parse_profile_sim_output(measurement.stdout, mode, profile)
        return {
            "wall_s": float(payload["runtime_s"]),
            "construction_s": float(payload["construction_s"]),
            "total_s": float(payload["total_s"]),
            "rss_mib": measurement.peak_rss_mib,
            "process_wall_s": measurement.wall_s,
            "cpu_s": measurement.cpu_total_s,
            "payload": payload,
        }

    return _paired_child_summaries(
        workload=workload,
        rounds=rounds,
        timeout_s=float(args.timeout_s),
        run_child=run,
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    campaign = subparsers.add_parser("campaign", help="run the paired release campaign")
    campaign.add_argument("--output", required=True)
    campaign.add_argument("--rounds", type=int, default=DEFAULT_ROUNDS)
    campaign.add_argument("--phases", default="")
    campaign.add_argument("--bench-dir", default=str(DEFAULT_BENCH_DIR))
    campaign.add_argument("--bench-workloads", default="")
    campaign.add_argument(
        "--profile-sim", default=str(REPO_ROOT / "target/release/examples/profile_sim")
    )
    campaign.add_argument(
        "--profile-sim-alloc",
        default=str(REPO_ROOT / "target/release/examples/profile_sim-alloc"),
    )
    campaign.add_argument(
        "--calibration-root",
        default=None,
        help="calibration checkout root (defaults to HARES_CALIBRATION_SYSTEM)",
    )
    campaign.add_argument(
        "--cache-root",
        default=None,
        help="cache root (defaults to HARES_CACHE_DIR, then HOME/.cache/hares)",
    )
    campaign.add_argument(
        "--build-features",
        default="",
        help="comma-separated extra Cargo features of the measured engine build",
    )
    campaign.add_argument("--retained-homes", type=int, default=100)
    campaign.add_argument("--timeout-s", type=float, default=DEFAULT_TIMEOUT_S)

    metadata = subparsers.add_parser("metadata", help="print host and build metadata JSON")
    metadata.add_argument("--output", default="")
    metadata.add_argument(
        "--build-features",
        default="",
        help="comma-separated extra Cargo features of the measured engine build",
    )

    analyze = subparsers.add_parser("analyze", help="print derived campaign analysis JSON")
    analyze.add_argument("input")

    python_child = subparsers.add_parser("_python_child", help=argparse.SUPPRESS)
    python_child.add_argument("--python-mode", choices=("dwelling", "fleet"), required=True)
    python_child.add_argument("--profile", choices=PROFILES, required=True)
    python_child.add_argument("--spec", required=True)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.command == "_python_child":
        return _python_child(args)
    saved_handlers: dict[int, Any] = {}
    try:
        install_cancellation_handlers(saved_handlers)
        if args.command == "metadata":
            metadata = collect_host_metadata(
                build_features=parse_build_features(args.build_features)
            )
            if args.output:
                _write_json(Path(args.output), metadata)
            else:
                print(json.dumps(metadata, indent=2, sort_keys=True))
            for line in host_metadata_lines(metadata):
                print(line, file=sys.stderr)
            return 0
        if args.command == "analyze":
            document = _load_campaign(Path(args.input))
            print(json.dumps(analyze_campaign(document), indent=2, sort_keys=True))
            return 0
        if args.command == "campaign":
            return run_campaign(args)
    except MeasurementError as err:
        print(f"bench_physics_profiles: {err}", file=sys.stderr)
        return 2
    finally:
        restore_cancellation_handlers(saved_handlers)
    parser.error(f"unknown command {args.command!r}")
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
