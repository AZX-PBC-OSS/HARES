#!/usr/bin/env python3
"""Run samples, paired summary statistics, throughput formulas and comparisons."""

from __future__ import annotations

import json
import math
import statistics
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Final, Literal

from eplus_manifest import sha256_text

__all__ = [
    "COMPARABILITY_LABELS",
    "RUN_STATUSES",
    "OutputComparison",
    "PairedSummary",
    "RunSample",
    "compare_annual_outputs",
    "output_hash",
    "paired_order",
    "paired_ratio",
    "rss_to_mib",
    "summarize_samples",
]

RUN_STATUSES: Final[tuple[str, ...]] = ("ok", "failed", "timeout")
COMPARABILITY_LABELS: Final[tuple[str, ...]] = (
    "comparable",
    "known-difference",
    "not-comparable",
)

_DEFAULT_KNOWN_DIFFERENCE_CHANNELS: Final[dict[str, str]] = {
    "annual_heating_delivered_kwh": (
        "HARES post-DSE delivered load differs from EnergyPlus pre-DSE equipment delivery"
    ),
    "annual_cooling_delivered_kwh": (
        "HARES post-DSE delivered load differs from EnergyPlus pre-DSE equipment delivery"
    ),
}
_COMPARABLE_CHANNELS: Final[frozenset[str]] = frozenset(
    {
        "annual_total_electricity_kwh",
        "annual_net_electricity_kwh",
        "annual_pv_kwh",
        "annual_natural_gas_kwh",
        "annual_dhw_kwh",
        "mean_indoor_temperature_c",
    }
)
_ASSUMPTIONS: Final[tuple[str, ...]] = (
    "one isolated home-year per sample",
    "homes are independent",
    "throughput scales linearly with effective cores and no contention or shared I/O",
    "peak RSS is the whole process high-water mark; no baseline subtraction",
)


@dataclass(frozen=True, slots=True)
class RunSample:
    """One fresh-process execution sample."""

    engine: str
    fixture: str
    repeat: int
    order: int
    started_utc: str
    wall_s: float
    cpu_user_s: float
    cpu_sys_s: float
    cpu_total_s: float
    peak_rss_mib: float
    peak_rss_source: str
    phase_timings_s: Mapping[str, float]
    exit_code: int | None
    status: str
    warmup_days: int | None
    warmup_converged: bool | None
    error: str | None
    output_hash: str | None
    command: tuple[str, ...]
    thread_environment: Mapping[str, str]
    vm_hwm_mib: float | None = None
    vm_hwm_source: str | None = None
    output_bytes: int | None = None

    def to_dict(self) -> dict[str, object]:
        return {
            "engine": self.engine,
            "fixture": self.fixture,
            "repeat": self.repeat,
            "order": self.order,
            "started_utc": self.started_utc,
            "wall_s": self.wall_s,
            "cpu_user_s": self.cpu_user_s,
            "cpu_sys_s": self.cpu_sys_s,
            "cpu_total_s": self.cpu_total_s,
            "peak_rss_mib": self.peak_rss_mib,
            "peak_rss_source": self.peak_rss_source,
            "phase_timings_s": dict(self.phase_timings_s),
            "exit_code": self.exit_code,
            "status": self.status,
            "warmup_days": self.warmup_days,
            "warmup_converged": self.warmup_converged,
            "error": self.error,
            "output_hash": self.output_hash,
            "command": list(self.command),
            "thread_environment": dict(self.thread_environment),
            "vm_hwm_mib": self.vm_hwm_mib,
            "vm_hwm_source": self.vm_hwm_source,
            "output_bytes": self.output_bytes,
        }


@dataclass(frozen=True, slots=True)
class PairedSummary:
    """Summary statistics and throughput formulas for one engine."""

    fixture: str
    engine: str
    n: int
    failed_samples: int
    median_wall_s: float | None
    min_wall_s: float | None
    max_wall_s: float | None
    mad_wall_s: float | None
    median_cpu_s: float | None
    min_cpu_s: float | None
    max_cpu_s: float | None
    mad_cpu_s: float | None
    median_peak_rss_mib: float | None
    min_peak_rss_mib: float | None
    max_peak_rss_mib: float | None
    mad_peak_rss_mib: float | None
    paired_wall_ratio_hares_over_eplus: float | None
    paired_cpu_ratio_hares_over_eplus: float | None
    effective_cores: float
    cpu_hours_per_million_home_years: float | None
    wall_hours_per_million_at_effective_cores: float | None
    memory_gib_per_1000_live_homes: float | None
    assumptions: tuple[str, ...]

    def to_dict(self) -> dict[str, object]:
        return {
            "fixture": self.fixture,
            "engine": self.engine,
            "n": self.n,
            "failed_samples": self.failed_samples,
            "median_wall_s": self.median_wall_s,
            "min_wall_s": self.min_wall_s,
            "max_wall_s": self.max_wall_s,
            "mad_wall_s": self.mad_wall_s,
            "median_cpu_s": self.median_cpu_s,
            "min_cpu_s": self.min_cpu_s,
            "max_cpu_s": self.max_cpu_s,
            "mad_cpu_s": self.mad_cpu_s,
            "median_peak_rss_mib": self.median_peak_rss_mib,
            "min_peak_rss_mib": self.min_peak_rss_mib,
            "max_peak_rss_mib": self.max_peak_rss_mib,
            "mad_peak_rss_mib": self.mad_peak_rss_mib,
            "paired_wall_ratio_hares_over_eplus": self.paired_wall_ratio_hares_over_eplus,
            "paired_cpu_ratio_hares_over_eplus": self.paired_cpu_ratio_hares_over_eplus,
            "effective_cores": self.effective_cores,
            "cpu_hours_per_million_home_years": self.cpu_hours_per_million_home_years,
            "wall_hours_per_million_at_effective_cores": (
                self.wall_hours_per_million_at_effective_cores
            ),
            "memory_gib_per_1000_live_homes": self.memory_gib_per_1000_live_homes,
            "assumptions": list(self.assumptions),
        }


@dataclass(frozen=True, slots=True)
class OutputComparison:
    """One descriptive annual output comparison row."""

    fixture: str
    channel: str
    hares_value: float | None
    energyplus_value: float | None
    published_truth_value: float | None
    abs_diff: float | None
    rel_diff: float | None
    comparability: str
    note: str

    def to_dict(self) -> dict[str, object]:
        return {
            "fixture": self.fixture,
            "channel": self.channel,
            "hares_value": self.hares_value,
            "energyplus_value": self.energyplus_value,
            "published_truth_value": self.published_truth_value,
            "abs_diff": self.abs_diff,
            "rel_diff": self.rel_diff,
            "comparability": self.comparability,
            "note": self.note,
        }


def rss_to_mib(value: float, *, unit: Literal["kib", "bytes"]) -> float:
    """Convert a peak-RSS reading to MiB from Linux KiB or macOS bytes."""
    if not math.isfinite(value) or value < 0.0:
        raise ValueError(f"peak RSS must be finite and non-negative, got {value!r}")
    if unit == "kib":
        return value / 1024.0
    return value / (1024.0 * 1024.0)


def _median_absolute_deviation(values: Sequence[float]) -> float:
    center = statistics.median(values)
    return statistics.median(abs(value - center) for value in values)


def _stats(
    values: Sequence[float],
) -> tuple[float | None, float | None, float | None, float | None]:
    if not values:
        return (None, None, None, None)
    return (
        float(statistics.median(values)),
        float(min(values)),
        float(max(values)),
        float(_median_absolute_deviation(values)),
    )


def paired_order(repeat: int, engine_a: str, engine_b: str) -> tuple[str, str]:
    """Alternate AB on odd repeats and BA on even repeats (repeats start at 1)."""
    if repeat < 1:
        raise ValueError(f"repeat must be >= 1, got {repeat}")
    return (engine_a, engine_b) if repeat % 2 == 1 else (engine_b, engine_a)


def paired_ratio(
    samples: Sequence[RunSample],
    numerator_engine: str,
    denominator_engine: str,
    field: Literal["wall_s", "cpu_total_s"],
) -> float | None:
    """Median of per-repeat ratios over repeats where both engines succeeded."""
    numerator = {
        sample.repeat: getattr(sample, field)
        for sample in samples
        if sample.engine == numerator_engine and sample.status == "ok"
    }
    denominator = {
        sample.repeat: getattr(sample, field)
        for sample in samples
        if sample.engine == denominator_engine and sample.status == "ok"
    }
    ratios = [
        numerator[repeat] / denominator[repeat]
        for repeat in sorted(set(numerator) & set(denominator))
        if denominator[repeat] > 0.0
    ]
    if not ratios:
        return None
    return float(statistics.median(ratios))


def summarize_samples(
    fixture_id: str,
    samples: Sequence[RunSample],
    *,
    effective_cores: float = 1.0,
) -> tuple[PairedSummary, ...]:
    """Summarize successful samples per engine; failed samples never enter stats."""
    if not math.isfinite(effective_cores) or effective_cores <= 0.0:
        raise ValueError(f"effective_cores must be positive and finite, got {effective_cores}")
    engines: list[str] = []
    for sample in samples:
        if sample.engine not in engines:
            engines.append(sample.engine)
    wall_ratio = paired_ratio(samples, "hares", "energyplus", "wall_s")
    cpu_ratio = paired_ratio(samples, "hares", "energyplus", "cpu_total_s")
    summaries: list[PairedSummary] = []
    for engine in engines:
        group = [sample for sample in samples if sample.engine == engine]
        successful = [sample for sample in group if sample.status == "ok"]
        failed = len(group) - len(successful)
        wall = [sample.wall_s for sample in successful]
        cpu = [sample.cpu_total_s for sample in successful]
        rss = [sample.peak_rss_mib for sample in successful]
        median_wall, min_wall, max_wall, mad_wall = _stats(wall)
        median_cpu, min_cpu, max_cpu, mad_cpu = _stats(cpu)
        median_rss, min_rss, max_rss, mad_rss = _stats(rss)
        cpu_hours = None if median_cpu is None else 1_000_000.0 * median_cpu / 3600.0
        wall_hours = None if cpu_hours is None else cpu_hours / effective_cores
        memory_gib = None if median_rss is None else median_rss * 1000.0 / 1024.0
        summaries.append(
            PairedSummary(
                fixture=fixture_id,
                engine=engine,
                n=len(successful),
                failed_samples=failed,
                median_wall_s=median_wall,
                min_wall_s=min_wall,
                max_wall_s=max_wall,
                mad_wall_s=mad_wall,
                median_cpu_s=median_cpu,
                min_cpu_s=min_cpu,
                max_cpu_s=max_cpu,
                mad_cpu_s=mad_cpu,
                median_peak_rss_mib=median_rss,
                min_peak_rss_mib=min_rss,
                max_peak_rss_mib=max_rss,
                mad_peak_rss_mib=mad_rss,
                paired_wall_ratio_hares_over_eplus=wall_ratio,
                paired_cpu_ratio_hares_over_eplus=cpu_ratio,
                effective_cores=effective_cores,
                cpu_hours_per_million_home_years=cpu_hours,
                wall_hours_per_million_at_effective_cores=wall_hours,
                memory_gib_per_1000_live_homes=memory_gib,
                assumptions=_ASSUMPTIONS,
            )
        )
    return tuple(summaries)


def _finite_or_none(value: object, channel: str, field_name: str) -> float | None:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"channel {channel!r} {field_name} must be numeric or None")
    number = float(value)
    if not math.isfinite(number):
        raise ValueError(f"channel {channel!r} {field_name} must be finite, got {value!r}")
    return number


def compare_annual_outputs(
    fixture_id: str,
    hares_values: Mapping[str, float | None],
    energyplus_values: Mapping[str, float | None],
    published_truth_values: Mapping[str, float | None] | None = None,
    *,
    known_differences: Mapping[str, str] | None = None,
    published_replay: bool = False,
) -> tuple[OutputComparison, ...]:
    """Classify annual channels without applying any acceptance threshold."""
    truth = {} if published_truth_values is None else published_truth_values
    differences = {} if known_differences is None else known_differences
    channels = sorted(set(hares_values) | set(energyplus_values) | set(truth))
    replay_mode = published_replay
    comparisons: list[OutputComparison] = []
    for channel in channels:
        hares = _finite_or_none(hares_values.get(channel), channel, "hares_value")
        eplus = _finite_or_none(energyplus_values.get(channel), channel, "energyplus_value")
        truth_value = _finite_or_none(truth.get(channel), channel, "published_truth_value")
        abs_diff: float | None = None
        rel_diff: float | None = None
        missing: list[str] = []

        if replay_mode:
            if eplus is None:
                missing.append("energyplus")
            if truth_value is None:
                missing.append("published_truth")
            known_channel = (
                channel in _COMPARABLE_CHANNELS
                or channel in _DEFAULT_KNOWN_DIFFERENCE_CHANNELS
                or channel in differences
            )
            if missing:
                comparability = "not-comparable"
                note = f"missing channel on {', '.join(missing)}; missing value is not zero"
            elif not known_channel:
                comparability = "not-comparable"
                note = "unknown channel definition"
            else:
                assert eplus is not None and truth_value is not None
                comparability = "known-difference"
                reason = differences.get(channel, "reconstructed weather is a known difference")
                note = f"EnergyPlus minus published truth; {reason}"
                abs_diff = eplus - truth_value
                rel_diff = None if truth_value == 0.0 else abs_diff / abs(truth_value)
            comparisons.append(
                OutputComparison(
                    fixture=fixture_id,
                    channel=channel,
                    hares_value=hares,
                    energyplus_value=eplus,
                    published_truth_value=truth_value,
                    abs_diff=abs_diff,
                    rel_diff=rel_diff,
                    comparability=comparability,
                    note=note,
                )
            )
            continue

        if channel not in hares_values or hares is None:
            missing.append("hares")
        if channel not in energyplus_values or eplus is None:
            missing.append("energyplus")

        if channel in differences:
            comparability = "known-difference"
            note = differences[channel]
        elif channel in _DEFAULT_KNOWN_DIFFERENCE_CHANNELS:
            comparability = "known-difference"
            note = _DEFAULT_KNOWN_DIFFERENCE_CHANNELS[channel]
        elif channel in _COMPARABLE_CHANNELS:
            comparability = "comparable"
            note = "same definition and matched inputs"
        else:
            comparability = "not-comparable"
            note = "unknown channel definition"

        if missing:
            comparability = "not-comparable"
            note = f"missing channel on {', '.join(missing)}; missing value is not zero"
        elif hares is not None and eplus is not None:
            abs_diff = hares - eplus
            rel_diff = None if eplus == 0.0 else abs_diff / abs(eplus)

        comparisons.append(
            OutputComparison(
                fixture=fixture_id,
                channel=channel,
                hares_value=hares,
                energyplus_value=eplus,
                published_truth_value=truth_value,
                abs_diff=abs_diff,
                rel_diff=rel_diff,
                comparability=comparability,
                note=note,
            )
        )
    return tuple(comparisons)


def output_hash(values: Mapping[str, float]) -> str:
    """Canonical SHA-256 of selected annual output values."""
    for key, value in values.items():
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise ValueError(f"output value {key!r} must be numeric")
        if not math.isfinite(float(value)):
            raise ValueError(f"output value {key!r} must be finite, got {value!r}")
    canonical = json.dumps(
        {key: float(values[key]) for key in sorted(values)},
        separators=(",", ":"),
        sort_keys=True,
        allow_nan=False,
    )
    return sha256_text(canonical)
