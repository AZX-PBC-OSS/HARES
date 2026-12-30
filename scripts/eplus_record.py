#!/usr/bin/env python3
"""Benchmark record schema, validation, atomic persistence and Markdown report."""

from __future__ import annotations

import json
import os
import tempfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Final

from eplus_manifest import MODES, FixtureSpec, WarmupCriteria
from eplus_metrics import (
    COMPARABILITY_LABELS,
    RUN_STATUSES,
    OutputComparison,
    PairedSummary,
    RunSample,
    summarize_samples,
)
from eplus_provenance import EngineProvenance, HostProvenance

__all__ = [
    "BenchmarkRecord",
    "FixtureSnapshot",
    "RecordValidationError",
    "build_benchmark_record",
    "load_record",
    "render_markdown_report",
    "validate_record_dict",
    "write_json_atomic",
    "write_text_atomic",
]

RECORD_SCHEMA_VERSION: Final[int] = 1

_RECORD_WARMUP_KEYS: Final[frozenset[str]] = frozenset(
    {"loads_tolerance", "temperature_tolerance_c", "min_days", "max_days"}
)
_RECORD_TOP_KEYS: Final[frozenset[str]] = frozenset(
    {
        "schema_version",
        "generated_utc",
        "harness_git_commit",
        "harness_dirty",
        "host",
        "engines",
        "fixture",
        "run_samples",
        "paired_summary",
        "output_comparison",
    }
)
_HOST_KEYS: Final[frozenset[str]] = frozenset(
    {
        "os_release",
        "kernel",
        "glibc",
        "machine",
        "cpu_model",
        "logical_cpus",
        "physical_cores",
        "memory_gib",
        "wsl2",
        "free_disk_gib",
        "load_avg_start",
        "load_avg_end",
        "power_mode",
    }
)
_ENGINE_KEYS: Final[frozenset[str]] = frozenset(
    {
        "name",
        "version",
        "executable_path",
        "executable_sha256",
        "release_tag",
        "asset_name",
        "asset_sha256",
        "idf_version",
        "details",
    }
)
_FIXTURE_SNAPSHOT_KEYS: Final[frozenset[str]] = frozenset(
    {
        "id",
        "mode",
        "source",
        "hpxml_sha256",
        "schedule_sha256",
        "weather_source_sha256",
        "weather_epw_sha256",
        "idf_sha256",
        "start_time",
        "duration_days",
        "time_res_s",
        "warmup",
        "output_mode",
        "weather_provenance",
        "toolchain",
        "output_bytes",
        "output_write_timed",
    }
)
_RUN_SAMPLE_KEYS: Final[frozenset[str]] = frozenset(
    {
        "engine",
        "fixture",
        "repeat",
        "order",
        "started_utc",
        "wall_s",
        "cpu_user_s",
        "cpu_sys_s",
        "cpu_total_s",
        "peak_rss_mib",
        "peak_rss_source",
        "phase_timings_s",
        "exit_code",
        "status",
        "warmup_days",
        "warmup_converged",
        "error",
        "output_hash",
        "command",
        "thread_environment",
        "vm_hwm_mib",
        "vm_hwm_source",
        "output_bytes",
    }
)
_PAIRED_SUMMARY_KEYS: Final[frozenset[str]] = frozenset(
    {
        "fixture",
        "engine",
        "n",
        "failed_samples",
        "median_wall_s",
        "min_wall_s",
        "max_wall_s",
        "mad_wall_s",
        "median_cpu_s",
        "min_cpu_s",
        "max_cpu_s",
        "mad_cpu_s",
        "median_peak_rss_mib",
        "min_peak_rss_mib",
        "max_peak_rss_mib",
        "mad_peak_rss_mib",
        "paired_wall_ratio_hares_over_eplus",
        "paired_cpu_ratio_hares_over_eplus",
        "effective_cores",
        "cpu_hours_per_million_home_years",
        "wall_hours_per_million_at_effective_cores",
        "memory_gib_per_1000_live_homes",
        "assumptions",
    }
)
_OUTPUT_COMPARISON_KEYS: Final[frozenset[str]] = frozenset(
    {
        "fixture",
        "channel",
        "hares_value",
        "energyplus_value",
        "published_truth_value",
        "abs_diff",
        "rel_diff",
        "comparability",
        "note",
    }
)


class RecordValidationError(ValueError):
    """A benchmark record is malformed or lacks required provenance."""


@dataclass(frozen=True, slots=True)
class FixtureSnapshot:
    """The fixture identity recorded in a benchmark record."""

    id: str
    mode: str
    source: str
    hpxml_sha256: str
    schedule_sha256: str
    weather_source_sha256: str
    weather_epw_sha256: str
    idf_sha256: str | None
    start_time: str
    duration_days: int
    time_res_s: int
    warmup: WarmupCriteria
    output_mode: str
    weather_provenance: str
    toolchain: Mapping[str, str]
    output_bytes: int | None = None
    output_write_timed: bool = True

    def to_dict(self) -> dict[str, object]:
        return {
            "id": self.id,
            "mode": self.mode,
            "source": self.source,
            "hpxml_sha256": self.hpxml_sha256,
            "schedule_sha256": self.schedule_sha256,
            "weather_source_sha256": self.weather_source_sha256,
            "weather_epw_sha256": self.weather_epw_sha256,
            "idf_sha256": self.idf_sha256,
            "start_time": self.start_time,
            "duration_days": self.duration_days,
            "time_res_s": self.time_res_s,
            "warmup": self.warmup.to_dict(),
            "output_mode": self.output_mode,
            "weather_provenance": self.weather_provenance,
            "toolchain": dict(self.toolchain),
            "output_bytes": self.output_bytes,
            "output_write_timed": self.output_write_timed,
        }


@dataclass(frozen=True, slots=True)
class BenchmarkRecord:
    """The versioned JSON record one benchmark run writes."""

    schema_version: int
    generated_utc: str
    harness_git_commit: str | None
    harness_dirty: bool | None
    host: HostProvenance
    engines: Mapping[str, EngineProvenance]
    fixture: FixtureSnapshot
    run_samples: tuple[RunSample, ...]
    paired_summary: tuple[PairedSummary, ...]
    output_comparison: tuple[OutputComparison, ...]

    def to_dict(self) -> dict[str, object]:
        return {
            "schema_version": self.schema_version,
            "generated_utc": self.generated_utc,
            "harness_git_commit": self.harness_git_commit,
            "harness_dirty": self.harness_dirty,
            "host": self.host.to_dict(),
            "engines": {name: engine.to_dict() for name, engine in self.engines.items()},
            "fixture": self.fixture.to_dict(),
            "run_samples": [sample.to_dict() for sample in self.run_samples],
            "paired_summary": [summary.to_dict() for summary in self.paired_summary],
            "output_comparison": [comparison.to_dict() for comparison in self.output_comparison],
        }


def _build_fixture_snapshot(
    fixture: FixtureSpec,
    mode: str,
    *,
    hpxml_sha256: str,
    schedule_sha256: str,
    weather_source_sha256: str,
    weather_epw_sha256: str,
    idf_sha256: str | None,
    output_bytes: int | None,
    output_write_timed: bool = True,
) -> FixtureSnapshot:
    return FixtureSnapshot(
        id=fixture.id,
        mode=mode,
        source=fixture.source,
        hpxml_sha256=hpxml_sha256,
        schedule_sha256=schedule_sha256,
        weather_source_sha256=weather_source_sha256,
        weather_epw_sha256=weather_epw_sha256,
        idf_sha256=idf_sha256,
        start_time=fixture.start_time,
        duration_days=fixture.duration_days,
        time_res_s=fixture.time_res_s,
        warmup=fixture.warmup,
        output_mode=fixture.output_mode,
        weather_provenance=fixture.weather_provenance,
        toolchain=fixture.toolchain_versions,
        output_bytes=output_bytes,
        output_write_timed=output_write_timed,
    )


def build_benchmark_record(
    *,
    generated_utc: str,
    harness_git_commit: str | None,
    harness_dirty: bool | None,
    host: HostProvenance,
    engines: Mapping[str, EngineProvenance],
    fixture: FixtureSpec,
    mode: str,
    prepared_hashes: Mapping[str, str | None],
    run_samples: Sequence[RunSample],
    output_comparisons: Sequence[OutputComparison] = (),
    effective_cores: float = 1.0,
) -> BenchmarkRecord:
    """Assemble a validated benchmark record from prepared inputs and samples."""
    samples = tuple(run_samples)
    if mode == "published_idf_replay" and any(sample.engine != "energyplus" for sample in samples):
        raise RecordValidationError(
            "published_idf_replay records may contain only EnergyPlus samples; "
            "HARES comparison runs must use matched_hpxml"
        )
    output_bytes = next(
        (
            sample.output_bytes
            for sample in samples
            if sample.status == "ok" and sample.output_bytes is not None
        ),
        None,
    )
    snapshot = _build_fixture_snapshot(
        fixture,
        mode,
        hpxml_sha256=str(prepared_hashes["hpxml"]),
        schedule_sha256=str(prepared_hashes["schedule"]),
        weather_source_sha256=str(prepared_hashes["weather_source"]),
        weather_epw_sha256=str(prepared_hashes["weather_epw"]),
        idf_sha256=(None if prepared_hashes.get("idf") is None else str(prepared_hashes["idf"])),
        output_bytes=output_bytes,
        output_write_timed=True,
    )
    summaries = summarize_samples(fixture.id, samples, effective_cores=effective_cores)
    return BenchmarkRecord(
        schema_version=RECORD_SCHEMA_VERSION,
        generated_utc=generated_utc,
        harness_git_commit=harness_git_commit,
        harness_dirty=harness_dirty,
        host=host,
        engines=dict(engines),
        fixture=snapshot,
        run_samples=samples,
        paired_summary=summaries,
        output_comparison=tuple(output_comparisons),
    )


def _expect_keys_in_schema(data: Mapping[str, Any], required: frozenset[str], where: str) -> None:
    missing = sorted(required - set(data))
    if missing:
        raise RecordValidationError(f"{where} is missing required key(s): {', '.join(missing)}")
    unknown = sorted(set(data) - required)
    if unknown:
        raise RecordValidationError(f"{where} has unknown key(s): {', '.join(unknown)}")


def _schema_mapping(value: object, where: str) -> Mapping[str, Any]:
    if not isinstance(value, dict):
        raise RecordValidationError(f"{where} must be an object, got {type(value).__name__}")
    return value


def validate_record_dict(data: object) -> None:
    """Strictly validate a decoded benchmark record mapping."""
    record = _schema_mapping(data, "record")
    _expect_keys_in_schema(record, _RECORD_TOP_KEYS, "record")
    if record["schema_version"] != RECORD_SCHEMA_VERSION:
        raise RecordValidationError(
            f"record schema_version must be {RECORD_SCHEMA_VERSION}, "
            f"got {record['schema_version']!r}"
        )
    for key in ("generated_utc", "harness_git_commit", "harness_dirty"):
        value = record[key]
        if key == "generated_utc" and (not isinstance(value, str) or not value):
            raise RecordValidationError("record.generated_utc must be a non-empty string")
    host = _schema_mapping(record["host"], "record.host")
    _expect_keys_in_schema(host, _HOST_KEYS, "record.host")
    if not isinstance(host["wsl2"], bool):
        raise RecordValidationError("record.host.wsl2 must be a boolean")
    engines = _schema_mapping(record["engines"], "record.engines")
    if not engines:
        raise RecordValidationError("record.engines must name at least one engine")
    for name, value in engines.items():
        engine = _schema_mapping(value, f"record.engines.{name}")
        _expect_keys_in_schema(engine, _ENGINE_KEYS, f"record.engines.{name}")
        if not isinstance(engine["name"], str) or not engine["name"]:
            raise RecordValidationError(f"record.engines.{name}.name must be non-empty")
        if not isinstance(engine["version"], str) or not engine["version"]:
            raise RecordValidationError(f"record.engines.{name}.version must be non-empty")
        _schema_mapping(engine["details"], f"record.engines.{name}.details")
    fixture = _schema_mapping(record["fixture"], "record.fixture")
    _expect_keys_in_schema(fixture, _FIXTURE_SNAPSHOT_KEYS, "record.fixture")
    if not isinstance(fixture["id"], str) or not fixture["id"]:
        raise RecordValidationError("record.fixture.id must be non-empty")
    if fixture["mode"] not in MODES:
        raise RecordValidationError(f"record.fixture.mode is invalid: {fixture['mode']!r}")
    warmup = _schema_mapping(fixture["warmup"], "record.fixture.warmup")
    _expect_keys_in_schema(warmup, _RECORD_WARMUP_KEYS, "record.fixture.warmup")
    _schema_mapping(fixture["toolchain"], "record.fixture.toolchain")
    output_bytes = fixture["output_bytes"]
    if output_bytes is not None and (
        isinstance(output_bytes, bool) or not isinstance(output_bytes, int) or output_bytes < 0
    ):
        raise RecordValidationError(
            "record.fixture.output_bytes must be a non-negative integer or null"
        )
    if not isinstance(fixture["output_write_timed"], bool):
        raise RecordValidationError("record.fixture.output_write_timed must be a boolean")
    samples = record["run_samples"]
    if not isinstance(samples, list):
        raise RecordValidationError("record.run_samples must be an array")
    for index, value in enumerate(samples):
        sample = _schema_mapping(value, f"record.run_samples[{index}]")
        _expect_keys_in_schema(sample, _RUN_SAMPLE_KEYS, f"record.run_samples[{index}]")
        if sample["status"] not in RUN_STATUSES:
            raise RecordValidationError(
                f"record.run_samples[{index}].status is invalid: {sample['status']!r}"
            )
        _schema_mapping(sample["phase_timings_s"], f"record.run_samples[{index}].phase_timings_s")
        _schema_mapping(
            sample["thread_environment"], f"record.run_samples[{index}].thread_environment"
        )
        if not isinstance(sample["command"], list):
            raise RecordValidationError(f"record.run_samples[{index}].command must be an array")
        if fixture["mode"] == "published_idf_replay" and sample["engine"] != "energyplus":
            raise RecordValidationError(
                f"record.run_samples[{index}] uses {sample['engine']!r} in "
                "published_idf_replay; replay records are EnergyPlus-only"
            )
        vm_hwm = sample["vm_hwm_mib"]
        if vm_hwm is not None and (
            isinstance(vm_hwm, bool) or not isinstance(vm_hwm, (int, float)) or vm_hwm < 0
        ):
            raise RecordValidationError(
                f"record.run_samples[{index}].vm_hwm_mib must be a non-negative number or null"
            )
        for optional_key in ("vm_hwm_source", "output_bytes"):
            optional_value = sample[optional_key]
            if optional_key == "vm_hwm_source":
                if optional_value is not None and not isinstance(optional_value, str):
                    raise RecordValidationError(
                        f"record.run_samples[{index}].vm_hwm_source must be a string or null"
                    )
            elif optional_value is not None and (
                isinstance(optional_value, bool)
                or not isinstance(optional_value, int)
                or optional_value < 0
            ):
                raise RecordValidationError(
                    f"record.run_samples[{index}].output_bytes must be a non-negative integer "
                    "or null"
                )
    summaries = record["paired_summary"]
    if not isinstance(summaries, list):
        raise RecordValidationError("record.paired_summary must be an array")
    for index, value in enumerate(summaries):
        summary = _schema_mapping(value, f"record.paired_summary[{index}]")
        _expect_keys_in_schema(summary, _PAIRED_SUMMARY_KEYS, f"record.paired_summary[{index}]")
        if not isinstance(summary["assumptions"], list):
            raise RecordValidationError(
                f"record.paired_summary[{index}].assumptions must be an array"
            )
    comparisons = record["output_comparison"]
    if not isinstance(comparisons, list):
        raise RecordValidationError("record.output_comparison must be an array")
    for index, value in enumerate(comparisons):
        comparison = _schema_mapping(value, f"record.output_comparison[{index}]")
        _expect_keys_in_schema(
            comparison, _OUTPUT_COMPARISON_KEYS, f"record.output_comparison[{index}]"
        )
        if comparison["comparability"] not in COMPARABILITY_LABELS:
            raise RecordValidationError(
                f"record.output_comparison[{index}].comparability is invalid: "
                f"{comparison['comparability']!r}"
            )


def _record_from_dict(data: object) -> BenchmarkRecord:
    validate_record_dict(data)
    assert isinstance(data, dict)
    host_data = data["host"]
    assert isinstance(host_data, dict)
    host = HostProvenance(
        os_release=str(host_data["os_release"]),
        kernel=str(host_data["kernel"]),
        glibc=str(host_data["glibc"]),
        machine=str(host_data["machine"]),
        cpu_model=str(host_data["cpu_model"]),
        logical_cpus=int(host_data["logical_cpus"]),
        physical_cores=(
            None if host_data["physical_cores"] is None else int(host_data["physical_cores"])
        ),
        memory_gib=float(host_data["memory_gib"]),
        wsl2=host_data["wsl2"],
        free_disk_gib=float(host_data["free_disk_gib"]),
        load_avg_start=_float_triple(host_data["load_avg_start"]),
        load_avg_end=_float_triple(host_data["load_avg_end"]),
        power_mode=str(host_data["power_mode"]),
    )
    engines_data = data["engines"]
    assert isinstance(engines_data, dict)
    engines: dict[str, EngineProvenance] = {}
    for name, value in engines_data.items():
        assert isinstance(value, dict)
        details = value["details"]
        assert isinstance(details, dict)
        engines[str(name)] = EngineProvenance(
            name=str(value["name"]),
            version=str(value["version"]),
            executable_path=_optional_str(value["executable_path"]),
            executable_sha256=_optional_str(value["executable_sha256"]),
            release_tag=_optional_str(value["release_tag"]),
            asset_name=_optional_str(value["asset_name"]),
            asset_sha256=_optional_str(value["asset_sha256"]),
            idf_version=_optional_str(value["idf_version"]),
            details={str(k): str(v) for k, v in details.items()},
        )
    fixture_data = data["fixture"]
    assert isinstance(fixture_data, dict)
    warmup_data = fixture_data["warmup"]
    assert isinstance(warmup_data, dict)
    toolchain_data = fixture_data["toolchain"]
    assert isinstance(toolchain_data, dict)
    fixture = FixtureSnapshot(
        id=str(fixture_data["id"]),
        mode=str(fixture_data["mode"]),
        source=str(fixture_data["source"]),
        hpxml_sha256=str(fixture_data["hpxml_sha256"]),
        schedule_sha256=str(fixture_data["schedule_sha256"]),
        weather_source_sha256=str(fixture_data["weather_source_sha256"]),
        weather_epw_sha256=str(fixture_data["weather_epw_sha256"]),
        idf_sha256=_optional_str(fixture_data["idf_sha256"]),
        start_time=str(fixture_data["start_time"]),
        duration_days=int(fixture_data["duration_days"]),
        time_res_s=int(fixture_data["time_res_s"]),
        warmup=WarmupCriteria(
            loads_tolerance=float(warmup_data["loads_tolerance"]),
            temperature_tolerance_c=float(warmup_data["temperature_tolerance_c"]),
            min_days=int(warmup_data["min_days"]),
            max_days=int(warmup_data["max_days"]),
        ),
        output_mode=str(fixture_data["output_mode"]),
        weather_provenance=str(fixture_data["weather_provenance"]),
        toolchain={str(k): str(v) for k, v in toolchain_data.items()},
        output_bytes=fixture_data["output_bytes"],
        output_write_timed=fixture_data["output_write_timed"],
    )
    samples = tuple(_run_sample_from_dict(item) for item in data["run_samples"])
    summaries = tuple(_paired_summary_from_dict(item) for item in data["paired_summary"])
    comparisons = tuple(_comparison_from_dict(item) for item in data["output_comparison"])
    return BenchmarkRecord(
        schema_version=int(data["schema_version"]),
        generated_utc=str(data["generated_utc"]),
        harness_git_commit=_optional_str(data["harness_git_commit"]),
        harness_dirty=_optional_bool(data["harness_dirty"]),
        host=host,
        engines=engines,
        fixture=fixture,
        run_samples=samples,
        paired_summary=summaries,
        output_comparison=comparisons,
    )


def _optional_str(value: object) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str):
        raise RecordValidationError(f"expected string or null, got {type(value).__name__}")
    return value


def _optional_bool(value: object) -> bool | None:
    if value is None:
        return None
    if not isinstance(value, bool):
        raise RecordValidationError(f"expected boolean or null, got {type(value).__name__}")
    return value


def _optional_float(value: object, where: str) -> float | None:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise RecordValidationError(f"{where} must be numeric or null")
    return float(value)


def _float_triple(value: object) -> tuple[float, float, float]:
    if not isinstance(value, list) or len(value) != 3:
        raise RecordValidationError("load average must be a three-element array")
    numbers = [float(item) for item in value]
    return (numbers[0], numbers[1], numbers[2])


def _run_sample_from_dict(value: object) -> RunSample:
    assert isinstance(value, dict)
    phase_data = value["phase_timings_s"]
    assert isinstance(phase_data, dict)
    env_data = value["thread_environment"]
    assert isinstance(env_data, dict)
    command_data = value["command"]
    assert isinstance(command_data, list)
    return RunSample(
        engine=str(value["engine"]),
        fixture=str(value["fixture"]),
        repeat=int(value["repeat"]),
        order=int(value["order"]),
        started_utc=str(value["started_utc"]),
        wall_s=float(value["wall_s"]),
        cpu_user_s=float(value["cpu_user_s"]),
        cpu_sys_s=float(value["cpu_sys_s"]),
        cpu_total_s=float(value["cpu_total_s"]),
        peak_rss_mib=float(value["peak_rss_mib"]),
        peak_rss_source=str(value["peak_rss_source"]),
        phase_timings_s={str(k): float(v) for k, v in phase_data.items()},
        exit_code=None if value["exit_code"] is None else int(value["exit_code"]),
        status=str(value["status"]),
        warmup_days=None if value["warmup_days"] is None else int(value["warmup_days"]),
        warmup_converged=_optional_bool(value["warmup_converged"]),
        error=_optional_str(value["error"]),
        output_hash=_optional_str(value["output_hash"]),
        command=tuple(str(item) for item in command_data),
        thread_environment={str(k): str(v) for k, v in env_data.items()},
        vm_hwm_mib=_optional_float(value["vm_hwm_mib"], "vm_hwm_mib"),
        vm_hwm_source=_optional_str(value["vm_hwm_source"]),
        output_bytes=value["output_bytes"],
    )


def _paired_summary_from_dict(value: object) -> PairedSummary:
    assert isinstance(value, dict)
    assumptions = value["assumptions"]
    assert isinstance(assumptions, list)
    return PairedSummary(
        fixture=str(value["fixture"]),
        engine=str(value["engine"]),
        n=int(value["n"]),
        failed_samples=int(value["failed_samples"]),
        median_wall_s=_optional_float(value["median_wall_s"], "median_wall_s"),
        min_wall_s=_optional_float(value["min_wall_s"], "min_wall_s"),
        max_wall_s=_optional_float(value["max_wall_s"], "max_wall_s"),
        mad_wall_s=_optional_float(value["mad_wall_s"], "mad_wall_s"),
        median_cpu_s=_optional_float(value["median_cpu_s"], "median_cpu_s"),
        min_cpu_s=_optional_float(value["min_cpu_s"], "min_cpu_s"),
        max_cpu_s=_optional_float(value["max_cpu_s"], "max_cpu_s"),
        mad_cpu_s=_optional_float(value["mad_cpu_s"], "mad_cpu_s"),
        median_peak_rss_mib=_optional_float(value["median_peak_rss_mib"], "median_peak_rss_mib"),
        min_peak_rss_mib=_optional_float(value["min_peak_rss_mib"], "min_peak_rss_mib"),
        max_peak_rss_mib=_optional_float(value["max_peak_rss_mib"], "max_peak_rss_mib"),
        mad_peak_rss_mib=_optional_float(value["mad_peak_rss_mib"], "mad_peak_rss_mib"),
        paired_wall_ratio_hares_over_eplus=_optional_float(
            value["paired_wall_ratio_hares_over_eplus"], "paired_wall_ratio"
        ),
        paired_cpu_ratio_hares_over_eplus=_optional_float(
            value["paired_cpu_ratio_hares_over_eplus"], "paired_cpu_ratio"
        ),
        effective_cores=float(value["effective_cores"]),
        cpu_hours_per_million_home_years=_optional_float(
            value["cpu_hours_per_million_home_years"], "cpu_hours_per_million_home_years"
        ),
        wall_hours_per_million_at_effective_cores=_optional_float(
            value["wall_hours_per_million_at_effective_cores"],
            "wall_hours_per_million_at_effective_cores",
        ),
        memory_gib_per_1000_live_homes=_optional_float(
            value["memory_gib_per_1000_live_homes"], "memory_gib_per_1000_live_homes"
        ),
        assumptions=tuple(str(item) for item in assumptions),
    )


def _comparison_from_dict(value: object) -> OutputComparison:
    assert isinstance(value, dict)
    return OutputComparison(
        fixture=str(value["fixture"]),
        channel=str(value["channel"]),
        hares_value=_optional_float(value["hares_value"], "hares_value"),
        energyplus_value=_optional_float(value["energyplus_value"], "energyplus_value"),
        published_truth_value=_optional_float(
            value["published_truth_value"], "published_truth_value"
        ),
        abs_diff=_optional_float(value["abs_diff"], "abs_diff"),
        rel_diff=_optional_float(value["rel_diff"], "rel_diff"),
        comparability=str(value["comparability"]),
        note=str(value["note"]),
    )


def write_text_atomic(path: Path, text: str) -> None:
    """Atomically write text, preserving any existing file on failure."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=path.parent)
    temporary = Path(temporary_name)
    replaced = False
    caught: BaseException | None = None
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary, path)
        replaced = True
    except BaseException as error:
        caught = error
        raise
    finally:
        if not replaced:
            try:
                temporary.unlink(missing_ok=True)
            except OSError as cleanup_error:
                if caught is not None:
                    caught.add_note(f"failed to remove {temporary}: {cleanup_error}")
                else:
                    raise


def write_json_atomic(path: Path, payload: object) -> None:
    """Atomically write JSON, preserving any existing file on failure."""
    text = json.dumps(payload, indent=2, sort_keys=True, allow_nan=False) + "\n"
    write_text_atomic(path, text)


def load_record(path: Path) -> BenchmarkRecord:
    """Read, validate and decode a benchmark record JSON file."""
    try:
        text = path.read_text(encoding="utf-8")
        data = json.loads(text)
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise RecordValidationError(f"cannot read benchmark record {path}: {error}") from error
    try:
        return _record_from_dict(data)
    except (ValueError, TypeError, KeyError) as error:
        raise RecordValidationError(f"invalid benchmark record {path}: {error}") from error


def _format_optional(value: float | None, digits: int = 3) -> str:
    return "-" if value is None else f"{value:.{digits}f}"


def render_markdown_report(record: BenchmarkRecord) -> str:
    """Render a concise Markdown summary of a benchmark record."""
    lines = [
        "# EnergyPlus benchmark record summary",
        "",
        f"- Generated: {record.generated_utc}",
        f"- Fixture: `{record.fixture.id}` ({record.fixture.mode})",
        f"- Host: {record.host.os_release}; {record.host.machine}; "
        f"{record.host.logical_cpus} logical CPUs; {record.host.memory_gib:.1f} GiB RAM",
        "",
        "## Engines",
        "",
        "| Engine | Version | Executable SHA-256 |",
        "|---|---|---|",
    ]
    for name, engine in sorted(record.engines.items()):
        lines.append(f"| {name} | {engine.version} | {engine.executable_sha256 or '-'} |")
    lines.extend(
        [
            "",
            "## Samples",
            "",
            "| Engine | Repeat | Status | Wall (s) | CPU (s) | Peak RSS (MiB) | Warm-up |",
            "|---|---:|---|---:|---:|---:|---|",
        ]
    )
    for sample in record.run_samples:
        warmup = (
            "-"
            if sample.warmup_days is None
            else f"{sample.warmup_days}d/{sample.warmup_converged}"
        )
        lines.append(
            f"| {sample.engine} | {sample.repeat} | {sample.status} | "
            f"{sample.wall_s:.3f} | {sample.cpu_total_s:.3f} | "
            f"{sample.peak_rss_mib:.1f} | {warmup} |"
        )
    lines.extend(
        [
            "",
            "## Paired summary",
            "",
            "| Fixture | Engine | n | Failed | Median wall (s) | MAD wall (s) | "
            "Median CPU (s) | Median RSS (MiB) | CPU h / 1M home-years |",
            "|---|---|---:|---:|---:|---:|---:|---:|---:|",
        ]
    )
    for summary in record.paired_summary:
        lines.append(
            f"| {summary.fixture} | {summary.engine} | {summary.n} | "
            f"{summary.failed_samples} | "
            f"{_format_optional(summary.median_wall_s)} | "
            f"{_format_optional(summary.mad_wall_s)} | "
            f"{_format_optional(summary.median_cpu_s)} | "
            f"{_format_optional(summary.median_peak_rss_mib, 1)} | "
            f"{_format_optional(summary.cpu_hours_per_million_home_years, 1)} |"
        )
    if record.output_comparison:
        lines.extend(
            [
                "",
                "## Output comparison",
                "",
                "| Channel | HARES | EnergyPlus | Published truth | Abs diff | Rel diff | "
                "Comparability | Note |",
                "|---|---:|---:|---:|---:|---:|---|---|",
            ]
        )
        for comparison in record.output_comparison:
            lines.append(
                f"| {comparison.channel} | {comparison.hares_value} | "
                f"{comparison.energyplus_value} | {comparison.published_truth_value} | "
                f"{comparison.abs_diff} | {comparison.rel_diff} | "
                f"{comparison.comparability} | {comparison.note} |"
            )
    return "\n".join(lines) + "\n"
