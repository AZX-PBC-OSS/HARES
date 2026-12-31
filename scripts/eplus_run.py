#!/usr/bin/env python3
"""Fresh-process engine sample execution and paired benchmark orchestration."""

from __future__ import annotations

import dataclasses
import json
import math
import re
import shutil
import sys
import tempfile
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Final

from eplus_manifest import BenchmarkManifest, FixtureSpec, require_fixture_files, sha256_file
from eplus_metrics import RunSample, paired_order, rss_to_mib
from eplus_outputs import output_mode_spec
from eplus_prepare import HarnessError, PreparedFixture, idf_facts, load_prepared
from eplus_process import (
    THREAD_ENV_KEYS,
    ProcessMeasurement,
    discover_tool,
    run_measured_process,
    stderr_tail,
    thread_environment,
)
from eplus_provenance import EngineProvenance, collect_host_provenance, utc_now_iso
from eplus_record import BenchmarkRecord, build_benchmark_record, write_json_atomic
from eplus_warmup import WarmupParseError, parse_warmup
from eplus_weather import WeatherConversionError, validate_epw_alignment

__all__ = [
    "DEFAULT_REPEATS",
    "DEFAULT_TIMEOUT_S",
    "REPO_ROOT",
    "TOOL_PROBE_TIMEOUT_S",
    "SampleExtras",
    "execute_sample",
    "read_tool_version",
    "run_benchmark",
    "verify_energyplus_output",
]

REPO_ROOT: Final[Path] = Path(__file__).resolve().parents[1]
HARES_CHILD_SCRIPT: Final[Path] = Path(__file__).resolve().parent / "eplus_hares_child.py"
DEFAULT_REPEATS: Final[int] = 3
DEFAULT_TIMEOUT_S: Final[float] = 86_400.0
TOOL_PROBE_TIMEOUT_S: Final[float] = 30.0
_GIT_TIMEOUT_S: Final[float] = 10.0
_MAX_SINGLE_THREAD_CPU_RATIO: Final[float] = 1.5
_REQUIRED_HARES_PHASES: Final[tuple[str, ...]] = (
    "construct",
    "initialize",
    "simulate",
    "report_table",
    "total",
)


@dataclass(frozen=True, slots=True)
class SampleExtras:
    """Optional fields a sample verifier extracts from a completed run."""

    phase_timings_s: Mapping[str, float] = field(default_factory=dict)
    warmup_days: int | None = None
    warmup_converged: bool | None = None
    output_hash: str | None = None
    vm_hwm_mib: float | None = None
    vm_hwm_source: str | None = None
    output_bytes: int | None = None


_STDERR_TAIL_CHARS: Final[int] = 1_000


def _err_diagnostics(path: Path) -> str:
    """Extract a bounded diagnostic excerpt from an EnergyPlus .err file."""
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    selected: list[str] = []
    for index, line in enumerate(lines):
        if "** Severe" in line or "** Fatal" in line or "**  Fatal" in line:
            selected.append(line)
            for follow in lines[index + 1 : index + 4]:
                if "~~~" in follow:
                    selected.append(follow)
                else:
                    break
    if selected:
        selected = selected[:8]
    else:
        selected = lines[-5:]
    return "\n".join(selected)[-_STDERR_TAIL_CHARS:]


def execute_sample(
    *,
    engine: str,
    fixture_id: str,
    repeat: int,
    order: int,
    command: Sequence[str],
    cwd: Path | None,
    env: Mapping[str, str],
    timeout_s: float,
    verify: Callable[[ProcessMeasurement], tuple[str | None, SampleExtras]] | None = None,
    diagnose: Callable[[], str] | None = None,
    work_dir: Path | None = None,
    cleanup_work_dir: bool = False,
) -> RunSample:
    """Run one fresh measured process and turn its outcome into a sample."""
    if cleanup_work_dir and work_dir is None:
        raise ValueError("cleanup_work_dir requires work_dir")
    started_utc = utc_now_iso()
    error: str | None = None
    caught: BaseException | None = None
    try:
        measurement = run_measured_process(
            command,
            cwd=cwd,
            env=env,
            timeout_s=timeout_s,
        )
        extras = SampleExtras()
        status = "ok"
        if measurement.timed_out:
            status = "timeout"
            base_error = measurement.error or f"timed out after {timeout_s} s"
            tail = stderr_tail(measurement)
            error = base_error if not tail else f"{base_error}: {tail}"
        elif measurement.error is not None:
            status = "failed"
            tail = stderr_tail(measurement)
            error = measurement.error if not tail else f"{measurement.error}: {tail}"
        elif verify is not None:
            verify_error, extras = verify(measurement)
            if verify_error is not None:
                status = "failed"
                tail = stderr_tail(measurement)
                error = verify_error if not tail else f"{verify_error}: {tail}"
        if status == "ok" and measurement.wall_s > 0.0:
            cpu_ratio = measurement.cpu_total_s / measurement.wall_s
            if cpu_ratio > _MAX_SINGLE_THREAD_CPU_RATIO:
                status = "failed"
                error = (
                    f"process used {cpu_ratio:.2f} CPU seconds per wall second, "
                    f"exceeding the {_MAX_SINGLE_THREAD_CPU_RATIO:.2f} "
                    "single-thread bound"
                )
        if status != "ok" and diagnose is not None:
            detail = diagnose()
            if detail:
                error = detail if not error else f"{error}; {detail}"
    except BaseException as caught_error:
        caught = caught_error
        raise
    finally:
        if cleanup_work_dir and work_dir is not None and work_dir.exists():
            try:
                shutil.rmtree(work_dir)
            except OSError as cleanup_error:
                if caught is not None:
                    caught.add_note(f"failed to clean {work_dir}: {cleanup_error}")
                elif error is not None:
                    error = f"{error}; failed to clean {work_dir}: {cleanup_error}"
                else:
                    raise

    thread_env = {key: env[key] for key in THREAD_ENV_KEYS if key in env}
    return RunSample(
        engine=engine,
        fixture=fixture_id,
        repeat=repeat,
        order=order,
        started_utc=started_utc,
        wall_s=measurement.wall_s,
        cpu_user_s=measurement.cpu_user_s,
        cpu_sys_s=measurement.cpu_sys_s,
        cpu_total_s=measurement.cpu_total_s,
        peak_rss_mib=measurement.peak_rss_mib,
        peak_rss_source=measurement.peak_rss_source,
        phase_timings_s=dict(extras.phase_timings_s),
        exit_code=measurement.exit_code,
        status=status,
        warmup_days=extras.warmup_days,
        warmup_converged=extras.warmup_converged,
        error=error,
        output_hash=extras.output_hash,
        command=tuple(str(item) for item in command),
        thread_environment=thread_env,
        vm_hwm_mib=extras.vm_hwm_mib,
        vm_hwm_source=extras.vm_hwm_source,
        output_bytes=extras.output_bytes,
    )


def read_tool_version(executable: Path, args: Sequence[str], timeout_s: float) -> str:
    measurement = run_measured_process([str(executable), *args], timeout_s=timeout_s)
    if measurement.timed_out:
        tail = stderr_tail(measurement)
        raise HarnessError(
            f"{executable} {' '.join(args)} timed out after {timeout_s} s"
            + (f": {tail}" if tail else "")
        )
    if measurement.error is not None:
        tail = stderr_tail(measurement)
        raise HarnessError(
            f"{executable} {' '.join(args)} failed: {measurement.error}"
            + (f": {tail}" if tail else "")
        )
    output = "\n".join(
        part.strip() for part in (measurement.stdout, measurement.stderr) if part.strip()
    )
    if not output:
        raise HarnessError(f"{executable} {' '.join(args)} printed no version string")
    return output.splitlines()[0].strip()


def _selected_hares_provenance(python_executable: Path) -> EngineProvenance:
    command = [
        str(python_executable),
        "-c",
        "import json; from eplus_provenance import collect_hares_provenance; "
        "print(json.dumps(collect_hares_provenance().to_dict()))",
    ]
    measurement = run_measured_process(
        command,
        cwd=REPO_ROOT / "scripts",
        env=thread_environment(),
        timeout_s=TOOL_PROBE_TIMEOUT_S,
    )
    if measurement.timed_out:
        tail = stderr_tail(measurement)
        raise HarnessError(
            f"HARES provenance collection timed out after {TOOL_PROBE_TIMEOUT_S} s"
            + (f": {tail}" if tail else "")
        )
    if measurement.error is not None:
        tail = stderr_tail(measurement)
        raise HarnessError(
            f"HARES provenance collection failed: {measurement.error}"
            + (f": {tail}" if tail else "")
        )
    try:
        data: object = json.loads(measurement.stdout)
    except json.JSONDecodeError as error:
        raise HarnessError(f"HARES provenance was not valid JSON: {error}") from error
    if not isinstance(data, dict):
        raise HarnessError("HARES provenance must be a JSON object")
    name = data.get("name")
    version = data.get("version")
    details = data.get("details")
    if not isinstance(name, str) or not name or not isinstance(version, str) or not version:
        raise HarnessError("HARES provenance lacks a name or version")
    if not isinstance(details, dict) or not all(
        isinstance(key, str) and isinstance(value, str) for key, value in details.items()
    ):
        raise HarnessError("HARES provenance details must be a string mapping")

    def optional_text(key: str) -> str | None:
        value = data.get(key)
        if value is not None and not isinstance(value, str):
            raise HarnessError(f"HARES provenance {key} must be a string or null")
        return value

    return EngineProvenance(
        name=name,
        version=version,
        executable_path=optional_text("executable_path"),
        executable_sha256=optional_text("executable_sha256"),
        release_tag=optional_text("release_tag"),
        asset_name=optional_text("asset_name"),
        asset_sha256=optional_text("asset_sha256"),
        idf_version=optional_text("idf_version"),
        details=details,
    )


def _energyplus_provenance(
    executable: Path,
    fixture: FixtureSpec,
    prepared: PreparedFixture,
    *,
    release_tag: str | None = None,
    asset_name: str | None = None,
    asset_sha256: str | None = None,
) -> EngineProvenance:
    if asset_sha256 is not None and not re.fullmatch(r"[0-9a-f]{64}", asset_sha256):
        raise HarnessError("EnergyPlus asset SHA-256 must be 64 lowercase hex characters")
    version = read_tool_version(executable, ["-v"], TOOL_PROBE_TIMEOUT_S)
    expected_version = fixture.toolchain_versions["energyplus_version"]
    if not re.search(rf"(?<![0-9.]){re.escape(expected_version)}(?![0-9])", version):
        raise HarnessError(
            f"EnergyPlus version {version!r} does not match toolchain "
            f"{fixture.toolchain_name} expected {expected_version!r}"
        )
    idf_version: str | None = None
    try:
        idf_text = prepared.idf.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise HarnessError(f"cannot read IDF {prepared.idf}: {error}") from error
    idf_version, _ = idf_facts(idf_text, prepared.idf)
    return EngineProvenance(
        name="energyplus",
        version=version,
        executable_path=str(executable.resolve()),
        executable_sha256=sha256_file(executable.resolve()),
        release_tag=release_tag,
        asset_name=asset_name,
        asset_sha256=asset_sha256,
        idf_version=idf_version,
        details={
            "toolchain": fixture.toolchain_name,
            "energyplus_expected_version": expected_version,
        },
    )


def verify_energyplus_output(output_dir: Path) -> tuple[str | None, SampleExtras]:
    """Validate completion and warm-up evidence from one EnergyPlus output directory."""
    end_file = output_dir / "eplusout.end"
    if not end_file.is_file():
        return (f"missing EnergyPlus output file: {end_file}", SampleExtras())
    try:
        end_text = end_file.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        return (f"cannot read {end_file}: {error}", SampleExtras())
    if "EnergyPlus Completed Successfully" not in end_text:
        return (
            "EnergyPlus did not report successful completion in eplusout.end",
            SampleExtras(),
        )
    eio_path = output_dir / "eplusout.eio"
    err_path = output_dir / "eplusout.err"
    if not eio_path.is_file():
        return (f"missing EnergyPlus output file: {eio_path}", SampleExtras())
    if not err_path.is_file():
        return (f"missing EnergyPlus output file: {err_path}", SampleExtras())
    try:
        warmup = parse_warmup(eio_path, err_path)
    except WarmupParseError as error:
        return (f"invalid warm-up evidence: {error}", SampleExtras())
    if warmup.unrelated_severe_count > 0:
        return (
            f"EnergyPlus reported {warmup.unrelated_severe_count} unrelated severe error(s)",
            SampleExtras(),
        )
    try:
        output_bytes = sum(item.stat().st_size for item in output_dir.rglob("*") if item.is_file())
    except OSError as error:
        return (
            f"cannot measure EnergyPlus output bytes in {output_dir}: {error}",
            SampleExtras(),
        )
    extras = SampleExtras(
        phase_timings_s={},
        warmup_days=warmup.days_run,
        warmup_converged=warmup.converged,
        output_hash=None,
        output_bytes=output_bytes,
    )
    if not warmup.converged:
        reasons = [f"warm-up did not converge after {warmup.days_run} day(s)"]
        if warmup.failing_zones:
            reasons.append("failing zones: " + ", ".join(warmup.failing_zones))
        if warmup.failing_checks:
            reasons.append("failing checks: " + ", ".join(warmup.failing_checks))
        if warmup.cap_insufficient:
            reasons.append(
                f"maximum warm-up days cap {warmup.cap_insufficient_days} is insufficient"
            )
        return ("; ".join(reasons), extras)
    return (None, extras)


def _run_energyplus_sample(
    *,
    fixture: FixtureSpec,
    prepared: PreparedFixture,
    prepared_dir: Path,
    executable: Path,
    repeat: int,
    order: int,
    timeout_s: float,
    scratch_root: Path,
) -> RunSample:
    scratch_root.mkdir(parents=True, exist_ok=True)
    output_dir = Path(tempfile.mkdtemp(prefix=f"eplus-{fixture.id}-", dir=scratch_root))
    command = [
        str(executable),
        "-w",
        str(prepared.weather),
        "-d",
        str(output_dir),
        "-j",
        "1",
        str(prepared.idf),
    ]

    def verify(_measurement: ProcessMeasurement) -> tuple[str | None, SampleExtras]:
        return verify_energyplus_output(output_dir)

    return execute_sample(
        engine="energyplus",
        fixture_id=fixture.id,
        repeat=repeat,
        order=order,
        command=command,
        cwd=prepared_dir,
        env=thread_environment(),
        timeout_s=timeout_s,
        verify=verify,
        diagnose=lambda: _err_diagnostics(output_dir / "eplusout.err"),
        work_dir=output_dir,
        cleanup_work_dir=True,
    )


def _run_hares_sample(
    *,
    fixture: FixtureSpec,
    prepared: PreparedFixture,
    prepared_dir: Path,
    python_executable: Path,
    repeat: int,
    order: int,
    timeout_s: float,
    scratch_root: Path,
) -> RunSample:
    scratch_root.mkdir(parents=True, exist_ok=True)
    telemetry_dir = Path(tempfile.mkdtemp(prefix=f"hares-{fixture.id}-", dir=scratch_root))
    telemetry_path = telemetry_dir / "telemetry.json"
    command = [
        str(python_executable),
        str(HARES_CHILD_SCRIPT),
        "--hpxml",
        str(prepared.hpxml),
        "--schedule",
        str(prepared.schedule),
        "--weather",
        str(prepared.weather_source),
        "--start-time",
        fixture.start_time,
        "--duration-days",
        str(fixture.duration_days),
        "--time-res-s",
        str(fixture.time_res_s),
        "--weather-year",
        fixture.weather_year,
        "--site-latitude-deg",
        str(fixture.site.latitude_deg),
        "--site-longitude-deg",
        str(fixture.site.longitude_deg),
        "--site-elevation-m",
        str(fixture.site.elevation_m),
        "--site-utc-offset-h",
        str(fixture.site.utc_offset_h),
        "--warmup-max-days",
        str(fixture.warmup.max_days),
        "--warmup-min-days",
        str(fixture.warmup.min_days),
        "--warmup-temperature-tolerance-c",
        str(fixture.warmup.temperature_tolerance_c),
        "--warmup-loads-tolerance",
        str(fixture.warmup.loads_tolerance),
        "--output-mode",
        fixture.output_mode,
        "--report-verbosity",
        str(output_mode_spec(fixture.output_mode).hares_verbosity),
        "--output-json",
        str(telemetry_path),
    ]

    def verify(_measurement: ProcessMeasurement) -> tuple[str | None, SampleExtras]:
        if not telemetry_path.is_file():
            return (f"missing HARES telemetry file: {telemetry_path}", SampleExtras())
        try:
            raw: object = json.loads(telemetry_path.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
            return (f"cannot read HARES telemetry: {error}", SampleExtras())
        if not isinstance(raw, dict):
            return ("HARES telemetry is not a JSON object", SampleExtras())
        if raw.get("output_mode") != fixture.output_mode:
            return (
                f"HARES telemetry output_mode {raw.get('output_mode')!r} does not match "
                f"fixture output_mode {fixture.output_mode!r}",
                SampleExtras(),
            )
        spec = output_mode_spec(fixture.output_mode)
        if raw.get("report_verbosity") != spec.hares_verbosity:
            return (
                f"HARES telemetry report_verbosity {raw.get('report_verbosity')!r} does not "
                f"match output mode {fixture.output_mode!r} verbosity {spec.hares_verbosity}",
                SampleExtras(),
            )
        columns_raw = raw.get("report_columns")
        if not isinstance(columns_raw, list) or not all(
            isinstance(column, str) for column in columns_raw
        ):
            return ("HARES telemetry lacks a valid report_columns list", SampleExtras())
        missing_columns = [
            column for column in spec.required_hares_columns if column not in columns_raw
        ]
        if missing_columns:
            return (
                "HARES report is missing required columns for output mode "
                f"{fixture.output_mode!r}: {', '.join(missing_columns)}",
                SampleExtras(),
            )
        phases_raw = raw.get("phase_timings_s")
        phases: dict[str, float] = {}
        if not isinstance(phases_raw, dict):
            return ("HARES telemetry lacks a valid phase_timings_s object", SampleExtras())
        for key, value in phases_raw.items():
            if (
                not isinstance(key, str)
                or isinstance(value, bool)
                or not isinstance(value, (int, float))
                or not math.isfinite(value)
                or value < 0.0
            ):
                return (f"HARES telemetry has an invalid phase timing for {key!r}", SampleExtras())
            phases[key] = float(value)
        missing_phases = [key for key in _REQUIRED_HARES_PHASES if key not in phases]
        if missing_phases:
            return (
                f"HARES telemetry is missing phase timings: {', '.join(missing_phases)}",
                SampleExtras(),
            )
        warmup_days = raw.get("warmup_days")
        if isinstance(warmup_days, bool) or not isinstance(warmup_days, int) or warmup_days < 1:
            return ("HARES telemetry lacks a valid warmup_days reading", SampleExtras())
        warmup_converged = raw.get("warmup_converged")
        if not isinstance(warmup_converged, bool):
            return ("HARES telemetry lacks a valid warmup_converged reading", SampleExtras())
        if "vm_hwm_kib" not in raw:
            return ("HARES telemetry lacks a vm_hwm_kib reading", SampleExtras())
        vm_hwm_kib = raw["vm_hwm_kib"]
        if vm_hwm_kib is not None and (
            isinstance(vm_hwm_kib, bool) or not isinstance(vm_hwm_kib, int) or vm_hwm_kib < 0
        ):
            return ("HARES telemetry has an invalid vm_hwm_kib reading", SampleExtras())
        output_bytes = raw.get("output_bytes")
        if isinstance(output_bytes, bool) or not isinstance(output_bytes, int) or output_bytes < 0:
            return ("HARES telemetry lacks a valid output_bytes reading", SampleExtras())
        extras = SampleExtras(
            phase_timings_s=phases,
            warmup_days=warmup_days,
            warmup_converged=warmup_converged,
            output_hash=None,
            vm_hwm_mib=(
                None if vm_hwm_kib is None else rss_to_mib(float(vm_hwm_kib), unit="kib")
            ),
            vm_hwm_source=(None if vm_hwm_kib is None else "proc_self_status_vmhwm_kib"),
            output_bytes=output_bytes,
        )
        if not warmup_converged:
            outcome = raw.get("warmup_outcome")
            outcome_text = f" ({outcome})" if isinstance(outcome, str) and outcome else ""
            return (
                f"HARES warm-up did not converge after {warmup_days} day(s){outcome_text}",
                extras,
            )
        return (None, extras)

    return execute_sample(
        engine="hares",
        fixture_id=fixture.id,
        repeat=repeat,
        order=order,
        command=command,
        cwd=prepared_dir,
        env=thread_environment(),
        timeout_s=timeout_s,
        verify=verify,
        work_dir=telemetry_dir,
        cleanup_work_dir=True,
    )


def _prepared_provenance(settings: Mapping[str, object]) -> dict[str, EngineProvenance]:
    raw = settings.get("provenance", {})
    if not isinstance(raw, dict):
        raise HarnessError("prepared fixture provenance must be an object")
    provenance: dict[str, EngineProvenance] = {}
    for name, value in raw.items():
        if not isinstance(name, str) or not isinstance(value, dict):
            raise HarnessError("prepared fixture provenance entries must be objects")
        engine_name = value.get("name")
        version = value.get("version")
        details = value.get("details")
        if not isinstance(engine_name, str) or not engine_name:
            raise HarnessError(f"prepared provenance {name} lacks a name")
        if not isinstance(version, str) or not version:
            raise HarnessError(f"prepared provenance {name} lacks a version")
        if not isinstance(details, dict) or not all(
            isinstance(key, str) and isinstance(item, str) for key, item in details.items()
        ):
            raise HarnessError(f"prepared provenance {name} details must be a string mapping")

        optional_fields: dict[str, str | None] = {}
        for key in (
            "executable_path",
            "executable_sha256",
            "release_tag",
            "asset_name",
            "asset_sha256",
            "idf_version",
        ):
            item = value.get(key)
            if item is not None and not isinstance(item, str):
                raise HarnessError(f"prepared provenance {name}.{key} must be a string or null")
            optional_fields[key] = item
        provenance[name] = EngineProvenance(
            name=engine_name,
            version=version,
            executable_path=optional_fields["executable_path"],
            executable_sha256=optional_fields["executable_sha256"],
            release_tag=optional_fields["release_tag"],
            asset_name=optional_fields["asset_name"],
            asset_sha256=optional_fields["asset_sha256"],
            idf_version=optional_fields["idf_version"],
            details={str(k): str(v) for k, v in details.items()},
        )
    return provenance


def _harness_git_identity() -> tuple[str | None, bool | None]:
    head = run_measured_process(
        ["git", "-C", str(REPO_ROOT), "rev-parse", "HEAD"], timeout_s=_GIT_TIMEOUT_S
    )
    if head.error is not None or head.timed_out:
        return None, None
    commit = head.stdout.strip() or None
    status = run_measured_process(
        ["git", "-C", str(REPO_ROOT), "status", "--porcelain"], timeout_s=_GIT_TIMEOUT_S
    )
    if status.error is not None or status.timed_out:
        return commit, None
    return commit, bool(status.stdout.strip())


def run_benchmark(
    *,
    manifest: BenchmarkManifest,
    fixture_id: str,
    mode: str,
    prepared_dir: Path,
    engines: Sequence[str] | None = None,
    repeats: int,
    timeout_s: float,
    record_out: Path,
    energyplus: str | Path | None = None,
    energyplus_release_tag: str | None = None,
    energyplus_asset_name: str | None = None,
    energyplus_asset_sha256: str | None = None,
    hares_python: str | Path | None = None,
    scratch_root: Path | None = None,
    effective_cores: float = 1.0,
) -> BenchmarkRecord:
    """Run the requested fresh-process engines and write a benchmark record."""
    if repeats < 1:
        raise HarnessError(f"repeats must be >= 1, got {repeats}")
    if not math.isfinite(timeout_s) or timeout_s <= 0.0:
        raise HarnessError(f"timeout_s must be positive and finite, got {timeout_s}")
    if not math.isfinite(effective_cores) or effective_cores <= 0.0:
        raise HarnessError(f"effective_cores must be positive and finite, got {effective_cores}")
    if engines is None:
        engines = ["energyplus"] if mode == "published_idf_replay" else ["hares", "energyplus"]
    if not engines:
        raise HarnessError("at least one engine must be selected")
    allowed_engines = {"hares", "energyplus"}
    unknown = [engine for engine in engines if engine not in allowed_engines]
    if unknown:
        raise HarnessError(f"unknown engine(s): {', '.join(unknown)}")
    if len(set(engines)) != len(engines):
        raise HarnessError("engine list must not repeat an engine")
    if mode == "published_idf_replay" and any(engine != "energyplus" for engine in engines):
        raise HarnessError(
            "published_idf_replay is an EnergyPlus-only model/weather replay; "
            "HARES comparison runs must use matched_hpxml"
        )
    fixture = manifest.fixture(fixture_id)
    if mode not in fixture.modes:
        raise HarnessError(
            f"fixture {fixture.id!r} does not support mode {mode!r}; "
            f"supported modes: {', '.join(fixture.modes)}"
        )
    prepared = load_prepared(prepared_dir)
    if prepared.fixture_id != fixture.id:
        raise HarnessError(
            f"prepared directory is for fixture {prepared.fixture_id!r}, not {fixture.id!r}"
        )
    if prepared.mode != mode:
        raise HarnessError(f"prepared directory is for mode {prepared.mode!r}, not {mode!r}")
    expected_settings: dict[str, object] = {
        "source": fixture.source,
        "start_time": fixture.start_time,
        "duration_days": fixture.duration_days,
        "time_res_s": fixture.time_res_s,
        "weather_year": fixture.weather_year,
        "output_mode": fixture.output_mode,
        "weather_provenance": fixture.weather_provenance,
        "site": fixture.site.to_dict(),
        "source_hashes": {
            key: ref.sha256 for key, ref in fixture.files.items()
        },
        "warmup": fixture.warmup.to_dict(),
        "toolchain": dict(fixture.toolchain_versions),
    }
    mismatched_settings = [
        key for key, expected in expected_settings.items() if prepared.settings.get(key) != expected
    ]
    if mismatched_settings:
        raise HarnessError(
            "prepared fixture settings do not match manifest: " + ", ".join(mismatched_settings)
        )
    require_fixture_files(fixture, keys=["weather"])
    if prepared.hashes["weather_source"] != fixture.files["weather"].sha256:
        raise HarnessError(
            "prepared source weather hash does not match the fixture manifest; "
            "prepare the fixture again with the selected manifest"
        )
    try:
        validate_epw_alignment(
            prepared.weather_source,
            prepared.weather,
            requested_start=fixture.start_time,
            duration_days=fixture.duration_days,
        )
    except WeatherConversionError as error:
        raise HarnessError(f"prepared weather failed alignment preflight: {error}") from error

    engine_provenance: dict[str, EngineProvenance] = _prepared_provenance(prepared.settings)
    energyplus_path: Path | None = None
    if "energyplus" in engines:
        tool = discover_tool(
            "EnergyPlus",
            explicit=energyplus,
            env_var="ENERGYPLUS_EXE",
            candidate_names=("energyplus", "EnergyPlus"),
        )
        if not tool.found or tool.path is None:
            raise HarnessError("EnergyPlus is required for this run\n" + tool.diagnostic())
        energyplus_path = tool.path
        engine_provenance["energyplus"] = _energyplus_provenance(
            energyplus_path,
            fixture,
            prepared,
            release_tag=energyplus_release_tag,
            asset_name=energyplus_asset_name,
            asset_sha256=energyplus_asset_sha256,
        )
    python_executable = (
        Path(sys.executable) if hares_python is None else Path(hares_python).expanduser().resolve()
    )
    if "hares" in engines:
        if not python_executable.is_file():
            raise HarnessError(f"HARES Python interpreter not found: {python_executable}")
        engine_provenance["hares"] = _selected_hares_provenance(python_executable)

    scratch_dir = (Path(tempfile.gettempdir()) if scratch_root is None else scratch_root).resolve()
    try:
        scratch_dir.mkdir(parents=True, exist_ok=True)
    except OSError as error:
        raise HarnessError(f"cannot create scratch root {scratch_dir}: {error}") from error
    host = collect_host_provenance(scratch_dir)
    samples: list[RunSample] = []
    ordered_engines = [engine for engine in ("hares", "energyplus") if engine in engines]

    def run_one(engine: str, repeat: int, order: int) -> RunSample:
        if engine == "energyplus":
            assert energyplus_path is not None
            return _run_energyplus_sample(
                fixture=fixture,
                prepared=prepared,
                prepared_dir=prepared_dir,
                executable=energyplus_path,
                repeat=repeat,
                order=order,
                timeout_s=timeout_s,
                scratch_root=scratch_dir,
            )
        return _run_hares_sample(
            fixture=fixture,
            prepared=prepared,
            prepared_dir=prepared_dir,
            python_executable=python_executable,
            repeat=repeat,
            order=order,
            timeout_s=timeout_s,
            scratch_root=scratch_dir,
        )

    for position, engine in enumerate(ordered_engines):
        run_one(engine, repeat=0, order=position)

    for repeat in range(1, repeats + 1):
        order = (
            paired_order(repeat, ordered_engines[0], ordered_engines[1])
            if len(ordered_engines) == 2
            else (ordered_engines[0],)
        )
        for position, engine in enumerate(order):
            samples.append(run_one(engine, repeat=repeat, order=position))

    end_host = collect_host_provenance(scratch_dir)
    host = dataclasses.replace(host, load_avg_end=end_host.load_avg_start)
    commit, dirty = _harness_git_identity()
    record = build_benchmark_record(
        generated_utc=utc_now_iso(),
        harness_git_commit=commit,
        harness_dirty=dirty,
        host=host,
        engines=engine_provenance,
        fixture=fixture,
        mode=mode,
        prepared_hashes=prepared.hashes,
        run_samples=samples,
        effective_cores=effective_cores,
    )
    payload = record.to_dict()
    write_json_atomic(record_out, payload)
    return record
