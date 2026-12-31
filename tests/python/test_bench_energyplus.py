"""Behavioural tests for the benchmark CLIs and their domain modules.

Covers manifest validation and path resolution, paired summary statistics and
throughput formulas, process failure/timeout cleanup, descriptive output
comparison, provenance/schema round-tripping and atomic writes, prepare
normalization, and check-tools diagnostics. Every test is hermetic: no
EnergyPlus/OpenStudio binary and no network are required.
"""

from __future__ import annotations

import csv
import dataclasses
import hashlib
import json
import math
import os
import shutil
import signal
import subprocess
import sys
import time
import weakref
import xml.etree.ElementTree as ET
from collections.abc import Callable, Sequence
from datetime import datetime, timedelta
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import Any, Literal

import pytest
import tomli_w

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SCRIPTS_DIR = _REPO_ROOT / "scripts"
sys.path.insert(0, str(_SCRIPTS_DIR))
import bench_energyplus as _bench  # noqa: E402
import bench_physics_profiles as _profile  # noqa: E402
import eplus_benchmark as _core  # noqa: E402
import eplus_hares_child as _hares_child  # noqa: E402
import eplus_outputs as _outputs  # noqa: E402
import eplus_prepare as _prepare_module  # noqa: E402
import eplus_process as _proc  # noqa: E402
import eplus_provenance as _provenance_module  # noqa: E402
import eplus_record as _record_module  # noqa: E402
import eplus_run as _run_module  # noqa: E402
import eplus_weather as _weather  # noqa: E402

sys.path.pop(0)

_GIT_SHA = hashlib.sha256(b"synthetic").hexdigest()
_MINIMAL_IDF = (
    "Version,\n  24.2;\n\nTimestep,\n  4;\n\n"
    "Building,\n  Building 1,\n  0,\n  Suburbs,\n  ,\n  ,\n  FullExterior,\n  ,\n  ;\n\n"
    "RunPeriod,\n  Run Period 1,\n  1,\n  1,\n  2001,\n  12,\n  31,\n  2001,\n"
    "  Monday,\n  No,\n  No,\n  No,\n  Yes,\n  Yes;\n"
)
_SCHEDULE_IDF = (
    _MINIMAL_IDF + "\nSchedule:File,\n  lighting_interior,\n  Fractional,\n  in.schedules.csv,\n"
    "  5,\n  1,\n  8760,\n  Comma,\n  Yes,\n  15,\n  Yes;\n"
)
_SYNTHETIC_SCHEDULE_HEADER = (
    "occupants",
    "lighting_interior",
    "cooking_range",
    "dishwasher",
    "clothes_washer",
)
_SYNTHETIC_SCHEDULE_TEXT = (
    ",".join(_SYNTHETIC_SCHEDULE_HEADER)
    + "\n"
    + ",".join(["0.5"] * len(_SYNTHETIC_SCHEDULE_HEADER))
    + "\n"
)
_VALID_EIO = (
    "Environment:WarmupDays, 1\n"
    "! <Warmup Convergence Information>,Zone Name,Environment Type/Name,Average Warmup "
    "Temperature Difference {deltaC},Std Dev Warmup Temperature Difference {deltaC},Max "
    "Temperature Pass/Fail Convergence,Min Temperature Pass/Fail Convergence,Average "
    "Warmup Load Difference {W},Std Dev Warmup Load Difference {W},Heating Load Pass/Fail "
    "Convergence,Cooling Load Pass/Fail Convergence\n"
    " Warmup Convergence Information,zone,RunPeriod: X,0,0,Pass,Pass,0,0,Pass,Pass\n"
)


def _sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _write_weather_csv(path: Path) -> None:
    lines = [",".join(_weather.MEASURED_COLUMNS)]
    start = datetime(2001, 1, 1, 1, 0, 0)
    for index in range(8760):
        stamp = start + timedelta(hours=index)
        hour = stamp.hour if stamp.hour != 0 else 24
        daytime = 8 <= hour <= 18
        ghi = 500.0 if daytime else 0.0
        dni = 350.0 if daytime else 0.0
        dhi = 120.0 if daytime else 0.0
        lines.append(f"{stamp:%Y-%m-%d %H:%M:%S},10.0,50.0,1.0,90.0,{ghi},{dni},{dhi}")
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def _write_hpxml(path: Path) -> None:
    path.write_text(
        "<?xml version='1.0'?>"
        "<HPXML xmlns='http://hpxmlonline.com/2019/10' schemaVersion='4.0'>"
        "<SoftwareInfo><extension><SimulationControl>"
        "<Timestep>60</Timestep><BeginMonth>1</BeginMonth><BeginDayOfMonth>1</BeginDayOfMonth>"
        "<EndMonth>12</EndMonth><EndDayOfMonth>31</EndDayOfMonth>"
        "<CalendarYear>2001</CalendarYear></SimulationControl>"
        "<SchedulesFilePath>/old/schedules.csv</SchedulesFilePath>"
        "</extension></SoftwareInfo>"
        "<Building><BuildingDetails><BuildingSummary><extension>"
        "<DSTObserved>true</DSTObserved>"
        "</extension></BuildingSummary></BuildingDetails></Building>"
        "<ClimateandRiskZones><WeatherStation><extension>"
        "<EPWFilePath>../../../weather/old.epw</EPWFilePath>"
        "</extension></WeatherStation></ClimateandRiskZones>"
        "</HPXML>",
        encoding="utf-8",
    )


def _fixture_files(root: Path) -> dict[str, Path]:
    directory = root / "inputs"
    directory.mkdir(parents=True, exist_ok=True)
    files = {
        "hpxml": directory / "home.xml",
        "schedule": directory / "in.schedules.csv",
        "weather": directory / "weather.csv",
        "idf": directory / "in.idf",
        "published_truth": directory / "truth.parquet",
    }
    _write_hpxml(files["hpxml"])
    files["schedule"].write_text(_SYNTHETIC_SCHEDULE_TEXT, encoding="utf-8")
    _write_weather_csv(files["weather"])
    files["idf"].write_text(_SCHEDULE_IDF, encoding="utf-8")
    files["published_truth"].write_bytes(b"truth")
    return files


def _manifest_data(
    files: dict[str, Path],
    *,
    fixture_id: str = "synthetic_fixture",
    modes: list[str] | None = None,
    include_idf: bool = True,
) -> dict[str, Any]:
    mode_list = ["published_idf_replay"] if modes is None else modes
    file_entries: dict[str, dict[str, str]] = {}
    for key, path in files.items():
        if key == "idf" and not include_idf:
            continue
        file_entries[key] = {"path": str(path), "sha256": _sha(path)}
    return {
        "schema_version": 1,
        "toolchains": {
            "pinned": {
                "energyplus_version": "24.2.0",
                "openstudio_version": "3.9.0",
                "openstudio_hpxml_version": "1.9.1",
            }
        },
        "fixtures": [
            {
                "id": fixture_id,
                "source": "synthetic",
                "modes": mode_list,
                "toolchain": "pinned",
                "files": file_entries,
                "site": {
                    "name": "Test Station",
                    "state_province": "MD",
                    "country": "USA",
                    "source": "synthetic weather",
                    "wmo": "",
                    "latitude_deg": 39.13,
                    "longitude_deg": -77.22,
                    "utc_offset_h": -5.0,
                    "elevation_m": 439.63,
                },
                "start_time": "2001-01-01T00:00:00-05:00",
                "duration_days": 365,
                "time_res_s": 900,
                "weather_year": "typical",
                "warmup": {
                    "loads_tolerance": 0.04,
                    "temperature_tolerance_c": 0.4,
                    "min_days": 1,
                    "max_days": 40,
                },
                "output_mode": "annual_and_timestep",
                "weather_provenance": "reconstructed_nzertf_hybrid_epw",
            }
        ],
    }


def _write_manifest(root: Path, data: dict[str, Any]) -> Path:
    path = root / "fixtures.toml"
    path.write_text(tomli_w.dumps(data), encoding="utf-8")
    return path


def _make_fixture(tmp_path: Path, **kwargs: Any) -> tuple[Path, _core.FixtureSpec]:
    files = _fixture_files(tmp_path)
    modes = kwargs.get("modes")
    if modes is not None and "matched_hpxml" in modes:
        _write_annual_schedule_csv(files["schedule"], _SYNTHETIC_SCHEDULE_HEADER)
    data = _manifest_data(files, **kwargs)
    manifest_path = _write_manifest(tmp_path, data)
    manifest = _core.load_manifest(manifest_path)
    return manifest_path, manifest.fixture("synthetic_fixture")


def _stub_git_commands(monkeypatch: pytest.MonkeyPatch) -> None:
    real_run = _run_module.run_measured_process

    def run(command: Sequence[str], **kwargs: Any) -> _proc.ProcessMeasurement:
        if list(command[:2]) == ["git", "-C"]:
            return _proc.ProcessMeasurement(
                wall_s=0.001,
                cpu_user_s=0.0,
                cpu_sys_s=0.0,
                cpu_total_s=0.0,
                peak_rss_mib=0.0,
                peak_rss_source="unavailable",
                exit_code=0,
                timed_out=False,
                error=None,
                stdout="abc123\n" if "rev-parse" in command else "",
                stderr="",
            )
        return real_run(command, **kwargs)

    monkeypatch.setattr(_run_module, "run_measured_process", run)


def _sample(
    engine: str,
    repeat: int,
    wall_s: float,
    cpu_s: float = 1.0,
    rss_mib: float = 512.0,
    *,
    status: str = "ok",
    order: int = 0,
) -> _core.RunSample:
    return _core.RunSample(
        engine=engine,
        fixture="synthetic_fixture",
        repeat=repeat,
        order=order,
        started_utc="2026-01-01T00:00:00Z",
        wall_s=wall_s,
        cpu_user_s=cpu_s * 0.8,
        cpu_sys_s=cpu_s * 0.2,
        cpu_total_s=cpu_s,
        peak_rss_mib=rss_mib,
        peak_rss_source="wait4_ru_maxrss_kib",
        phase_timings_s={},
        exit_code=0 if status == "ok" else 1,
        status=status,
        warmup_days=12,
        warmup_converged=True,
        error=None if status == "ok" else "failed",
        output_hash=None,
        command=("engine",),
        thread_environment={"OMP_NUM_THREADS": "1"},
    )


def _write_fake_hares_package(root: Path, import_counter: Path | None = None) -> Path:
    package = root / "fake_python" / "hares"
    package.mkdir(parents=True)
    (package / "_hares.py").write_text("# fake measured extension\n", encoding="utf-8")
    (package / "defaults").mkdir()
    (package / "defaults" / "identity.txt").write_text("fake", encoding="utf-8")
    counter_code = ""
    if import_counter is not None:
        counter_code = (
            f"with open({str(import_counter)!r}, 'a', encoding='utf-8') as handle:\n"
            "    handle.write('import\\n')\n"
        )
    (package / "__init__.py").write_text(
        "import os\n"
        "from types import SimpleNamespace\n"
        "from . import _hares\n" + counter_code + "def build_info():\n"
        "    return SimpleNamespace(version='9.9.9', commit='fake', dirty=False, "
        "profile='test', features=[], rustc='fake')\n"
        "def defaults_dir():\n"
        "    return os.path.join(os.path.dirname(__file__), 'defaults')\n",
        encoding="utf-8",
    )
    return package.parent


def _write_fake_openstudio(tmp_path: Path) -> tuple[Path, Path]:
    hpxml_dir = tmp_path / "os_hpxml"
    workflow = hpxml_dir / "workflow" / "run_simulation.rb"
    workflow.parent.mkdir(parents=True)
    workflow.write_text("# fake OpenStudio-HPXML workflow\n", encoding="utf-8")
    meta_measure = hpxml_dir / "HPXMLtoOpenStudio" / "resources" / "meta_measure.rb"
    meta_measure.parent.mkdir(parents=True)
    meta_measure.write_text("# fake OpenStudio-HPXML meta measure\n", encoding="utf-8")
    script = tmp_path / "fake-openstudio"
    idf_path_literal = repr(str(_SCHEDULE_IDF))
    script.write_text(
        "#!/usr/bin/env python3\n"
        "import shutil, sys\n"
        "from pathlib import Path\n"
        "args = sys.argv[1:]\n"
        "if args == ['--version']:\n"
        "    print('3.9.0')\n"
        "    raise SystemExit(0)\n"
        "if len(args) >= 2 and args[-1] == '--version':\n"
        "    print('OpenStudio-HPXML 1.9.1')\n"
        "    raise SystemExit(0)\n"
        "workflow = " + repr(str(workflow.resolve())) + "\n"
        "if args and str(Path(args[0]).resolve()) == workflow:\n"
        "    if '--skip-simulation' in args:\n"
        "        raise SystemExit(0)\n"
        "    print('would run EnergyPlus simulation', file=sys.stderr)\n"
        "    raise SystemExit(1)\n"
        "if len(args) >= 4 and args[0].endswith('.rb'):\n"
        "    run_dir = Path(args[3])\n"
        "    run_dir.mkdir(parents=True, exist_ok=True)\n"
        f"    idf = Path({idf_path_literal}).read_text(encoding='utf-8')\n"
        "    (run_dir / 'in.idf').write_text(idf, encoding='utf-8')\n"
        "    staged_schedule = Path(args[2]).parent / 'in.schedules.csv'\n"
        "    shutil.copyfile(staged_schedule, run_dir / 'in.schedules.csv')\n"
        "    raise SystemExit(0)\n"
        "print('unexpected invocation: ' + repr(args), file=sys.stderr)\n"
        "raise SystemExit(2)\n",
        encoding="utf-8",
    )
    script.chmod(0o755)
    return script, hpxml_dir


def _fake_matched_commands(
    openstudio: Path,
    hpxml_dir: Path,
    *,
    generated_idf: str = _SCHEDULE_IDF,
) -> Callable[..., _proc.ProcessMeasurement]:
    real_run = _prepare_module.run_measured_process

    def fake_commands(command: Sequence[str], **kwargs: Any) -> _proc.ProcessMeasurement:
        if command and command[0] == str(openstudio.resolve()):
            args = list(command[1:])
            if args == ["--version"]:
                stdout = "3.9.0\n"
            elif args and args[-1] == "--version":
                stdout = "OpenStudio-HPXML 1.9.1\n"
            else:
                driver = Path(args[0])
                if driver.resolve() == (
                    hpxml_dir / "workflow" / "run_simulation.rb"
                ).resolve():
                    raise AssertionError(
                        "prepare must not invoke workflow/run_simulation.rb for simulation"
                    )
                driver_text = driver.read_text(encoding="utf-8")
                assert "run_hpxml_workflow" in driver_text
                assert "skip_simulation: true" in driver_text
                run_dir = Path(args[-1])
                run_dir.mkdir(parents=True, exist_ok=True)
                (run_dir / "in.idf").write_text(generated_idf, encoding="utf-8")
                staged_schedule = Path(args[2]).parent / "in.schedules.csv"
                shutil.copyfile(staged_schedule, run_dir / "in.schedules.csv")
                stdout = ""
            return _proc.ProcessMeasurement(
                wall_s=0.01,
                cpu_user_s=0.0,
                cpu_sys_s=0.0,
                cpu_total_s=0.0,
                peak_rss_mib=1.0,
                peak_rss_source="wait4_ru_maxrss_kib",
                exit_code=0,
                timed_out=False,
                error=None,
                stdout=stdout,
                stderr="",
            )
        return real_run(command, **kwargs)

    return fake_commands


def _prepare_matched(
    tmp_path: Path,
    fixture: _core.FixtureSpec,
    monkeypatch: pytest.MonkeyPatch,
    *,
    generated_idf: str = _SCHEDULE_IDF,
) -> tuple[Path, Path, Path]:
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)
    monkeypatch.setattr(
        _prepare_module,
        "run_measured_process",
        _fake_matched_commands(openstudio, hpxml_dir, generated_idf=generated_idf),
    )
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(
        fixture,
        "matched_hpxml",
        prepared_dir,
        openstudio=openstudio,
        openstudio_hpxml=hpxml_dir,
    )
    return prepared_dir, openstudio, hpxml_dir


def _host() -> _core.HostProvenance:
    return _core.HostProvenance(
        os_release="Linux test",
        kernel="6.0",
        glibc="2.39",
        machine="x86_64",
        cpu_model="test cpu",
        logical_cpus=8,
        physical_cores=4,
        memory_gib=16.0,
        wsl2=False,
        free_disk_gib=100.0,
        load_avg_start=(0.1, 0.2, 0.3),
        load_avg_end=(0.2, 0.2, 0.3),
        power_mode="unknown",
    )


def _record(tmp_path: Path) -> _core.BenchmarkRecord:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    hash_keys = ("hpxml", "schedule", "weather_source", "weather_epw", "idf")
    hashes = {key: _GIT_SHA for key in hash_keys}
    comparison = _core.compare_annual_outputs(
        fixture.id,
        {"annual_total_electricity_kwh": 100.0},
        {"annual_total_electricity_kwh": 120.0},
    )
    return _core.build_benchmark_record(
        generated_utc="2026-01-01T00:00:00Z",
        harness_git_commit="abc123",
        harness_dirty=False,
        host=_host(),
        engines={
            "hares": _core.EngineProvenance(name="hares", version="0.1.0"),
        },
        fixture=fixture,
        mode="matched_hpxml",
        prepared_hashes=hashes,
        run_samples=[_sample("hares", 1, 10.0)],
        output_comparisons=comparison,
    )


# --- Manifest validation and resolution ------------------------------------


def test_manifest_loads_fixtures_and_verifies_hashes(tmp_path: Path) -> None:
    manifest_path, fixture = _make_fixture(tmp_path)

    assert manifest_path.is_file()
    assert fixture.id == "synthetic_fixture"
    assert fixture.modes == ("published_idf_replay",)
    assert fixture.toolchain_versions["energyplus_version"] == "24.2.0"
    checks = _core.check_fixture_files(fixture)
    assert all(check.ok for check in checks)
    resolved = _core.require_fixture_files(fixture)
    assert resolved["hpxml"] == Path(fixture.files["hpxml"].path)


def test_xdg_cache_and_calibration_root_resolution(tmp_path: Path) -> None:
    cache_root = tmp_path / "xdg"
    relative_path = Path("2025.1/weather/station.csv")
    weather_file = cache_root / "hares" / "resstock" / relative_path
    weather_file.parent.mkdir(parents=True)
    weather_file.write_text("data", encoding="utf-8")
    env = {"XDG_CACHE_HOME": str(cache_root), "HOME": str(tmp_path / "home")}
    ref = _core.FileRef(
        root="resstock_cache", path=relative_path.as_posix(), sha256=_sha(weather_file)
    )
    assert _core.resolve_file_ref(ref, env) == weather_file

    calibration_file = tmp_path / "calibration" / "data" / "nzertf.xml"
    calibration_file.parent.mkdir(parents=True)
    calibration_file.write_text("xml", encoding="utf-8")
    calibration_ref = _core.FileRef(
        root="calibration",
        path="data/nzertf.xml",
        sha256=_sha(calibration_file),
    )
    with pytest.raises(_core.ManifestError, match="HARES_CALIBRATION_SYSTEM"):
        _core.resolve_file_ref(calibration_ref, env)
    resolved = _core.resolve_file_ref(
        calibration_ref,
        {**env, "HARES_CALIBRATION_SYSTEM": str(tmp_path / "calibration")},
    )
    assert resolved == calibration_file

    outside = tmp_path / "outside.csv"
    outside.write_text("outside", encoding="utf-8")
    link = cache_root / "hares" / "resstock" / "2025.1" / "escape.csv"
    link.symlink_to(outside)
    escape_ref = _core.FileRef(
        root="resstock_cache", path="2025.1/escape.csv", sha256=_sha(outside)
    )
    with pytest.raises(_core.ManifestError, match="resolves outside root"):
        _core.resolve_file_ref(escape_ref, env)


@pytest.mark.parametrize(
    ("mutate", "pattern"),
    [
        (
            lambda data: data.__setitem__("unknown", 1),
            "unknown key\\(s\\): unknown",
        ),
        (
            lambda data: data["fixtures"][0].__setitem__("extra", True),
            "unknown key\\(s\\): extra",
        ),
        (
            lambda data: data["fixtures"][0].pop("start_time"),
            "missing required key\\(s\\): start_time",
        ),
        (
            lambda data: data["fixtures"][0]["warmup"].__setitem__("cap", 1),
            "unknown key\\(s\\): cap",
        ),
        (
            lambda data: data["fixtures"][0]["site"].__setitem__("city", "x"),
            "unknown key\\(s\\): city",
        ),
        (
            lambda data: data["fixtures"][0]["files"]["hpxml"].__setitem__("extra", 1),
            "unknown key\\(s\\): extra",
        ),
        (
            lambda data: data["toolchains"]["pinned"].__setitem__("extra", "1"),
            "unknown key\\(s\\): extra",
        ),
        (
            lambda data: data["fixtures"][0]["files"]["hpxml"].__setitem__(
                "root", "resstock_cache"
            ),
            "must be a relative path|has no root alias",
        ),
        (
            lambda data: data["fixtures"][0].__setitem__("time_res_s", 1000),
            "must be between 60 and 3600",
        ),
    ],
    ids=[
        "unknown-top-key",
        "unknown-fixture-key",
        "missing-fixture-key",
        "unknown-warmup-key",
        "unknown-site-key",
        "unknown-file-ref-key",
        "unknown-toolchain-key",
        "root-with-absolute-path",
        "invalid-timestep",
    ],
)
def test_manifest_rejects_unknown_or_missing_keys(
    tmp_path: Path, mutate: Any, pattern: str
) -> None:
    files = _fixture_files(tmp_path)
    data = _manifest_data(files)
    mutate(data)
    manifest_path = _write_manifest(tmp_path, data)
    with pytest.raises(_core.ManifestError, match=pattern):
        _core.load_manifest(manifest_path)


def test_manifest_rejects_time_resolution_not_whole_minutes(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    data = _manifest_data(files)
    data["fixtures"][0]["time_res_s"] = 200
    manifest_path = _write_manifest(tmp_path, data)

    with pytest.raises(_core.ManifestError, match="whole number of minutes"):
        _core.load_manifest(manifest_path)


def test_manifest_rejects_published_mode_without_idf(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    data = _manifest_data(files, include_idf=False)
    manifest_path = _write_manifest(tmp_path, data)
    with pytest.raises(_core.ManifestError, match="has no idf file"):
        _core.load_manifest(manifest_path)


def test_manifest_hash_mismatch_and_missing_file_are_reported(tmp_path: Path) -> None:
    _, fixture = _make_fixture(tmp_path)
    weather = Path(fixture.files["weather"].path)
    weather.write_text("changed", encoding="utf-8")
    with pytest.raises(_core.ManifestError, match="sha256 mismatch"):
        _core.require_fixture_files(fixture)
    checks = _core.check_fixture_files(fixture)
    weather_check = next(check for check in checks if check.key == "weather")
    assert weather_check.error is not None and "sha256 mismatch" in weather_check.error

    weather.unlink()
    checks = _core.check_fixture_files(fixture)
    weather_check = next(check for check in checks if check.key == "weather")
    assert weather_check.error is not None and "missing file" in weather_check.error


# --- Summary statistics, ordering and throughput formulas ------------------


def test_summary_statistics_ratios_and_throughput_formulas(tmp_path: Path) -> None:
    samples = [
        _sample("hares", 1, 10.0, 20.0, 1024.0),
        _sample("energyplus", 1, 5.0, 10.0, 512.0, order=1),
        _sample("hares", 2, 12.0, 24.0, 2048.0, order=1),
        _sample("energyplus", 2, 6.0, 12.0, 1024.0),
        _sample("hares", 3, 14.0, 28.0, 3072.0),
        _sample("energyplus", 3, 7.0, 14.0, 1536.0, order=1),
    ]
    summaries = _core.summarize_samples("synthetic_fixture", samples, effective_cores=4.0)
    by_engine = {summary.engine: summary for summary in summaries}

    hares = by_engine["hares"]
    assert hares.n == 3
    assert hares.failed_samples == 0
    assert hares.median_wall_s == pytest.approx(12.0)
    assert hares.min_wall_s == pytest.approx(10.0)
    assert hares.max_wall_s == pytest.approx(14.0)
    assert hares.mad_wall_s == pytest.approx(2.0)
    assert hares.median_cpu_s == pytest.approx(24.0)
    assert hares.median_peak_rss_mib == pytest.approx(2048.0)
    assert hares.paired_wall_ratio_hares_over_eplus == pytest.approx(2.0)
    assert hares.paired_cpu_ratio_hares_over_eplus == pytest.approx(2.0)
    assert hares.cpu_hours_per_million_home_years == pytest.approx(1_000_000.0 * 24.0 / 3600.0)
    assert hares.wall_hours_per_million_at_effective_cores == pytest.approx(
        1_000_000.0 * 24.0 / 3600.0 / 4.0
    )
    assert hares.memory_gib_per_1000_live_homes == pytest.approx(2048.0 * 1000.0 / 1024.0)
    assert hares.effective_cores == pytest.approx(4.0)
    assert len(hares.assumptions) > 0


def test_paired_order_alternates_and_rejects_zero_repeat() -> None:
    assert [_core.paired_order(repeat, "hares", "energyplus") for repeat in range(1, 5)] == [
        ("hares", "energyplus"),
        ("energyplus", "hares"),
        ("hares", "energyplus"),
        ("energyplus", "hares"),
    ]
    with pytest.raises(ValueError, match="repeat"):
        _core.paired_order(0, "hares", "energyplus")


@pytest.mark.parametrize(
    ("value", "unit", "expected"),
    [(1024.0, "kib", 1.0), (1048576.0, "bytes", 1.0), (512.0, "kib", 0.5)],
)
def test_peak_rss_unit_conversion(
    value: float, unit: Literal["kib", "bytes"], expected: float
) -> None:
    assert _core.rss_to_mib(value, unit=unit) == pytest.approx(expected)


def test_peak_rss_rejects_invalid_values() -> None:
    with pytest.raises(ValueError, match="non-negative"):
        _core.rss_to_mib(-1.0, unit="kib")
    with pytest.raises(ValueError, match="finite"):
        _core.rss_to_mib(float("nan"), unit="bytes")


def test_failed_samples_are_recorded_but_excluded_from_success_statistics() -> None:
    samples = [
        _sample("hares", 1, 10.0, 20.0),
        _sample("hares", 2, 999.0, 1000.0, status="failed"),
        _sample("energyplus", 1, 5.0, 10.0),
        _sample("energyplus", 2, 6.0, 12.0),
    ]
    summaries = {item.engine: item for item in _core.summarize_samples("f", samples)}

    assert summaries["hares"].n == 1
    assert summaries["hares"].failed_samples == 1
    assert summaries["hares"].median_wall_s == pytest.approx(10.0)
    assert summaries["energyplus"].n == 2
    assert summaries["energyplus"].median_wall_s == pytest.approx(5.5)
    assert summaries["hares"].paired_wall_ratio_hares_over_eplus == pytest.approx(2.0)

    all_failed = _core.summarize_samples("f", [_sample("hares", 1, 2.0, status="failed")])
    assert all_failed[0].n == 0
    assert all_failed[0].failed_samples == 1
    assert all_failed[0].median_wall_s is None
    assert all_failed[0].cpu_hours_per_million_home_years is None


# --- Process execution, failures and timeout cleanup -----------------------


def test_execute_sample_measures_a_successful_python_child(tmp_path: Path) -> None:
    env = _proc.thread_environment()
    busy = (
        "import time\n"
        "deadline = time.process_time() + 0.2\n"
        "while time.process_time() < deadline:\n"
        "    pass\n"
    )
    sample = _bench.execute_sample(
        engine="hares",
        fixture_id="f",
        repeat=1,
        order=0,
        command=[sys.executable, "-c", busy],
        cwd=tmp_path,
        env={**env, "SECRET_TOKEN": "must-not-be-recorded"},
        timeout_s=10.0,
    )
    assert sample.status == "ok"
    assert sample.exit_code == 0
    assert sample.wall_s > 0.0
    assert sample.cpu_total_s > 0.0
    assert sample.cpu_total_s == pytest.approx(sample.cpu_user_s + sample.cpu_sys_s)
    assert sample.peak_rss_mib > 0.0
    assert sample.peak_rss_source == (
        "wait4_ru_maxrss_bytes" if sys.platform == "darwin" else "wait4_ru_maxrss_kib"
    )
    assert sample.thread_environment["OMP_NUM_THREADS"] == "1"
    assert "SECRET_TOKEN" not in sample.thread_environment
    assert sample.warmup_days is None


def test_execute_sample_rejects_cpu_use_above_single_thread_bound(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    measurement = _proc.ProcessMeasurement(
        wall_s=1.0,
        cpu_user_s=2.0,
        cpu_sys_s=0.0,
        cpu_total_s=2.0,
        peak_rss_mib=1.0,
        peak_rss_source="wait4_ru_maxrss_kib",
        exit_code=0,
        timed_out=False,
        error=None,
        stdout="",
        stderr="",
    )
    monkeypatch.setattr(_run_module, "run_measured_process", lambda *_args, **_kwargs: measurement)

    sample = _bench.execute_sample(
        engine="hares",
        fixture_id="f",
        repeat=1,
        order=0,
        command=["engine"],
        cwd=None,
        env=_proc.thread_environment(),
        timeout_s=1.0,
    )

    assert sample.status == "failed"
    assert sample.error is not None and "single-thread" in sample.error
    assert _core.summarize_samples("f", [sample])[0].n == 0


def test_nonzero_exit_is_recorded_as_failed_and_never_summarized(tmp_path: Path) -> None:
    sample = _bench.execute_sample(
        engine="hares",
        fixture_id="f",
        repeat=1,
        order=0,
        command=[
            sys.executable,
            "-c",
            "import sys; sys.stderr.write('boom\\n'); sys.exit(3)",
        ],
        cwd=tmp_path,
        env=_proc.thread_environment(),
        timeout_s=10.0,
    )
    assert sample.status == "failed"
    assert sample.exit_code == 3
    assert sample.error is not None
    assert "status 3" in sample.error and "boom" in sample.error
    summary = _core.summarize_samples("f", [sample])[0]
    assert summary.n == 0
    assert summary.median_wall_s is None


def test_missing_expected_output_is_recorded_as_failed(tmp_path: Path) -> None:
    def verify(
        _measurement: _proc.ProcessMeasurement,
    ) -> tuple[str | None, _bench.SampleExtras]:
        return ("missing output file: eplusout.end", _bench.SampleExtras())

    sample = _bench.execute_sample(
        engine="energyplus",
        fixture_id="f",
        repeat=1,
        order=0,
        command=[sys.executable, "-c", "pass"],
        cwd=tmp_path,
        env=_proc.thread_environment(),
        timeout_s=10.0,
        verify=verify,
    )
    assert sample.status == "failed"
    assert sample.error is not None
    assert "missing output file" in sample.error


def test_measured_process_rejects_non_finite_timeout() -> None:
    with pytest.raises(ValueError, match="positive and finite"):
        _proc.run_measured_process(
            [sys.executable, "-c", "pass"],
            timeout_s=float("nan"),
        )


def test_execute_sample_preserves_cancellation_when_cleanup_fails(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    work_dir = tmp_path / "work"
    work_dir.mkdir()

    def cancel(*_args: Any, **_kwargs: Any) -> _proc.ProcessMeasurement:
        raise KeyboardInterrupt

    def fail_cleanup(_path: Path) -> None:
        raise OSError("cleanup failed")

    monkeypatch.setattr(_run_module, "run_measured_process", cancel)
    monkeypatch.setattr(_run_module.shutil, "rmtree", fail_cleanup)

    with pytest.raises(KeyboardInterrupt) as exc_info:
        _bench.execute_sample(
            engine="hares",
            fixture_id="f",
            repeat=1,
            order=0,
            command=["engine"],
            cwd=None,
            env=_proc.thread_environment(),
            timeout_s=1.0,
            work_dir=work_dir,
            cleanup_work_dir=True,
        )

    assert any("cleanup failed" in note for note in exc_info.value.__notes__)


def test_measured_process_preserves_spawn_error_when_capture_cleanup_fails(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    attempted: list[Path] = []
    real_unlink = Path.unlink

    def fail_unlink(path: Path, *_args: Any, **_kwargs: Any) -> None:
        attempted.append(path)
        raise OSError("capture cleanup failed")

    monkeypatch.setattr(Path, "unlink", fail_unlink)
    try:
        measurement = _proc.run_measured_process(
            [sys.executable, "-c", "pass"],
            cwd=tmp_path / "missing-working-directory",
            timeout_s=1.0,
        )
    finally:
        for path in attempted:
            real_unlink(path, missing_ok=True)

    assert measurement.error is not None
    assert "failed to start" in measurement.error
    assert "capture cleanup failed" in measurement.error
    assert len(attempted) == 2


def test_execute_sample_preserves_process_error_when_work_cleanup_fails(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    work_dir = tmp_path / "work"
    work_dir.mkdir()
    measurement = _proc.ProcessMeasurement(
        wall_s=1.0,
        cpu_user_s=0.5,
        cpu_sys_s=0.1,
        cpu_total_s=0.6,
        peak_rss_mib=1.0,
        peak_rss_source="wait4_ru_maxrss_kib",
        exit_code=3,
        timed_out=False,
        error="process exited with status 3",
        stdout="",
        stderr="",
    )
    monkeypatch.setattr(_run_module, "run_measured_process", lambda *_args, **_kwargs: measurement)

    def fail_cleanup(_path: Path) -> None:
        raise OSError("work cleanup failed")

    monkeypatch.setattr(_run_module.shutil, "rmtree", fail_cleanup)

    sample = _bench.execute_sample(
        engine="energyplus",
        fixture_id="f",
        repeat=1,
        order=0,
        command=["engine"],
        cwd=None,
        env=_proc.thread_environment(),
        timeout_s=1.0,
        work_dir=work_dir,
        cleanup_work_dir=True,
    )

    assert sample.status == "failed"
    assert sample.error is not None
    assert "status 3" in sample.error
    assert "work cleanup failed" in sample.error


def test_timeout_kills_child_and_removes_work_directory(tmp_path: Path) -> None:
    work_dir = tmp_path / "work"
    work_dir.mkdir()
    (work_dir / "partial.txt").write_text("partial", encoding="utf-8")
    marker = tmp_path / "child_pids.json"
    child_code = (
        "import json, os, signal, subprocess, sys\n"
        "from pathlib import Path\n"
        "grandchild = subprocess.Popen([sys.executable, '-c', 'import signal; signal.pause()'])\n"
        f"marker = Path({str(marker)!r})\n"
        "tmp = marker.with_suffix('.tmp')\n"
        "tmp.write_text(json.dumps({'child': os.getpid(), 'grandchild': grandchild.pid}), "
        "encoding='utf-8')\n"
        "os.replace(tmp, marker)\n"
        "signal.pause()\n"
    )
    child_pid: int | None = None
    grandchild_pid: int | None = None
    try:
        sample = _bench.execute_sample(
            engine="energyplus",
            fixture_id="f",
            repeat=1,
            order=0,
            command=[sys.executable, "-c", child_code],
            cwd=tmp_path,
            env=_proc.thread_environment(),
            timeout_s=1.0,
            work_dir=work_dir,
            cleanup_work_dir=True,
        )
        assert sample.status == "timeout"
        assert sample.error is not None and "timed out" in sample.error
        assert not work_dir.exists()
        pids = json.loads(marker.read_text(encoding="utf-8"))
        child_pid = int(pids["child"])
        grandchild_pid = int(pids["grandchild"])
        deadline = time.monotonic() + 1.0
        while time.monotonic() < deadline and (
            _pid_is_alive(child_pid) or _pid_is_alive(grandchild_pid)
        ):
            time.sleep(0.01)
        assert not _pid_is_alive(child_pid)
        assert not _pid_is_alive(grandchild_pid)
    finally:
        if marker.is_file() and child_pid is None:
            try:
                pids = json.loads(marker.read_text(encoding="utf-8"))
                child_pid = int(pids["child"])
                grandchild_pid = int(pids["grandchild"])
            except (OSError, ValueError, KeyError, TypeError):
                pass
        for pid in (grandchild_pid, child_pid):
            if pid is not None:
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass


# --- Output comparison -----------------------------------------------------


def test_output_comparison_labels_and_missing_values() -> None:
    comparisons = _core.compare_annual_outputs(
        "fixture",
        hares_values={
            "annual_total_electricity_kwh": 100.0,
            "annual_heating_delivered_kwh": 40.0,
            "annual_pv_kwh": 1.0,
            "unknown_channel": 3.0,
            "hares_only": 5.0,
        },
        energyplus_values={
            "annual_total_electricity_kwh": 120.0,
            "annual_heating_delivered_kwh": 45.0,
            "annual_pv_kwh": 1_000_000.0,
            "unknown_channel": 4.0,
            "energyplus_only": 7.0,
        },
        published_truth_values={"annual_total_electricity_kwh": 110.0},
    )
    rows = {comparison.channel: comparison for comparison in comparisons}

    total = rows["annual_total_electricity_kwh"]
    assert total.comparability == "comparable"
    assert total.abs_diff == pytest.approx(-20.0)
    assert total.rel_diff == pytest.approx(-20.0 / 120.0)
    assert total.published_truth_value == pytest.approx(110.0)
    assert total.note == "same definition and matched inputs"

    heating = rows["annual_heating_delivered_kwh"]
    assert heating.comparability == "known-difference"
    assert "post-DSE" in heating.note

    assert rows["annual_pv_kwh"].comparability == "comparable"
    assert rows["annual_pv_kwh"].abs_diff == pytest.approx(1.0 - 1_000_000.0)
    assert rows["unknown_channel"].comparability == "not-comparable"
    assert "unknown channel" in rows["unknown_channel"].note

    energyplus_only = rows["energyplus_only"]
    assert energyplus_only.comparability == "not-comparable"
    assert energyplus_only.hares_value is None
    assert energyplus_only.energyplus_value == pytest.approx(7.0)
    assert energyplus_only.abs_diff is None
    assert energyplus_only.rel_diff is None
    assert "missing channel on hares" in energyplus_only.note

    hares_only = rows["hares_only"]
    assert hares_only.comparability == "not-comparable"
    assert hares_only.energyplus_value is None
    assert "missing channel on energyplus" in hares_only.note


def test_replay_output_comparison_uses_published_truth_baseline() -> None:
    (row,) = _core.compare_annual_outputs(
        "fixture",
        hares_values={},
        energyplus_values={"annual_total_electricity_kwh": 120.0},
        published_truth_values={"annual_total_electricity_kwh": 110.0},
        published_replay=True,
    )

    assert row.comparability == "known-difference"
    assert row.hares_value is None
    assert row.abs_diff == pytest.approx(10.0)
    assert row.rel_diff == pytest.approx(10.0 / 110.0)
    assert "EnergyPlus minus published truth" in row.note


def test_matched_output_comparison_does_not_infer_replay_from_missing_hares() -> None:
    (row,) = _core.compare_annual_outputs(
        "fixture",
        hares_values={},
        energyplus_values={"annual_total_electricity_kwh": 120.0},
        published_truth_values={"annual_total_electricity_kwh": 110.0},
    )

    assert row.comparability == "not-comparable"
    assert row.abs_diff is None
    assert "missing channel on hares" in row.note


def test_output_comparison_accepts_explicit_known_differences() -> None:
    (row,) = _core.compare_annual_outputs(
        "fixture",
        {"annual_total_electricity_kwh": 100.0},
        {"annual_total_electricity_kwh": 101.0},
        known_differences={"annual_total_electricity_kwh": "reconstructed weather"},
    )
    assert row.comparability == "known-difference"
    assert row.note == "reconstructed weather"


def test_output_hash_is_stable_and_changes_with_values() -> None:
    first = _core.output_hash({"b": 2.0, "a": 1.0})
    second = _core.output_hash({"a": 1.0, "b": 2.0})
    changed = _core.output_hash({"a": 1.0, "b": 2.0001})
    assert first == second
    assert changed != first
    with pytest.raises(ValueError, match="finite"):
        _core.output_hash({"a": float("nan")})


# --- Provenance, record schema and atomic writes ---------------------------


def test_record_round_trips_json_and_renders_markdown(tmp_path: Path) -> None:
    record = _record(tmp_path)
    path = tmp_path / "record.json"
    _core.write_json_atomic(path, record.to_dict())

    loaded = _core.load_record(path)
    assert loaded == record
    assert loaded.run_samples[0].engine == "hares"
    assert loaded.output_comparison[0].channel == "annual_total_electricity_kwh"
    assert len(list(tmp_path.glob(".*.tmp"))) == 0
    assert {item.name for item in tmp_path.iterdir()} >= {"record.json"}

    markdown = _core.render_markdown_report(loaded)
    assert "synthetic_fixture" in markdown
    assert "Paired summary" in markdown
    assert "annual_total_electricity_kwh" in markdown


@pytest.mark.parametrize(
    ("mutate", "pattern"),
    [
        (lambda data: data.pop("host"), "missing required key\\(s\\): host"),
        (lambda data: data.pop("engines"), "missing required key\\(s\\): engines"),
        (
            lambda data: data["engines"]["hares"].pop("version"),
            "missing required key\\(s\\): version",
        ),
        (
            lambda data: data["engines"].__setitem__("hares", {}),
            "missing required key\\(s\\)",
        ),
        (
            lambda data: data.__setitem__("schema_version", 2),
            "schema_version must be 1",
        ),
        (
            lambda data: data["run_samples"][0].__setitem__("status", "maybe"),
            "status is invalid",
        ),
    ],
    ids=[
        "missing-host",
        "missing-engines",
        "missing-version",
        "empty-engine",
        "bad-schema",
        "bad-status",
    ],
)
def test_record_validation_rejects_missing_or_invalid_provenance(
    tmp_path: Path, mutate: Any, pattern: str
) -> None:
    data = _record(tmp_path).to_dict()
    mutate(data)
    with pytest.raises(_core.RecordValidationError, match=pattern):
        _core.validate_record_dict(data)


@pytest.mark.parametrize(
    "mutate",
    [
        lambda data: data["host"].__setitem__("wsl2", "false"),
        lambda data: data["engines"]["hares"].__setitem__("details", []),
        lambda data: data["run_samples"][0].__setitem__("phase_timings_s", []),
        lambda data: data["fixture"].__setitem__("duration_days", True),
        lambda data: data["run_samples"][0].__setitem__("repeat", True),
        lambda data: data["run_samples"][0].__setitem__("wall_s", True),
        lambda data: data["host"].__setitem__("memory_gib", True),
    ],
    ids=[
        "boolean-as-string",
        "engine-details-as-array",
        "phase-timings-as-array",
        "boolean-duration-days",
        "boolean-repeat",
        "boolean-wall-s",
        "boolean-memory-gib",
    ],
)
def test_load_record_rejects_invalid_nested_field_types(tmp_path: Path, mutate: Any) -> None:
    data = _record(tmp_path).to_dict()
    mutate(data)
    path = tmp_path / "record.json"
    _core.write_json_atomic(path, data)

    with pytest.raises(_core.RecordValidationError):
        _core.load_record(path)


def test_load_record_rejects_malformed_json(tmp_path: Path) -> None:
    path = tmp_path / "bad.json"
    path.write_text("{not json", encoding="utf-8")
    with pytest.raises(_core.RecordValidationError, match="cannot read benchmark record"):
        _core.load_record(path)


def test_atomic_write_preserves_existing_file_and_cleans_temp_on_failure(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    path = tmp_path / "record.json"
    path.write_text('{"old": true}\n', encoding="utf-8")

    def fail_replace(_source: object, _destination: object) -> None:
        raise OSError("replace failed")

    monkeypatch.setattr(_record_module.os, "replace", fail_replace)
    with pytest.raises(OSError, match="replace failed"):
        _core.write_json_atomic(path, {"new": True})
    assert json.loads(path.read_text(encoding="utf-8")) == {"old": True}
    assert list(tmp_path.glob(".*.tmp")) == []


def test_collect_host_and_hares_provenance_report_live_identity(tmp_path: Path) -> None:
    host = _core.collect_host_provenance(tmp_path)
    assert host.os_release
    assert host.kernel
    assert host.machine
    if host.logical_cpus is not None:
        assert host.logical_cpus >= 1
    if host.load_avg_start is not None:
        assert len(host.load_avg_start) == 3
        assert all(math.isfinite(value) for value in host.load_avg_start)
    if Path("/proc/meminfo").is_file():
        assert host.memory_gib is not None
    if host.memory_gib is not None:
        assert math.isfinite(host.memory_gib) and host.memory_gib >= 0.0

    hares = _core.collect_hares_provenance()
    assert hares.name == "hares"
    assert hares.version
    assert hares.executable_sha256 is not None
    assert len(hares.executable_sha256) == 64
    assert hares.details["python_version"]


def test_energyplus_sample_accepts_valid_completed_output(tmp_path: Path) -> None:
    (tmp_path / "eplusout.end").write_text("EnergyPlus Completed Successfully\n", encoding="utf-8")
    (tmp_path / "eplusout.eio").write_text(_VALID_EIO, encoding="utf-8")
    (tmp_path / "eplusout.err").write_text("   ** Warning ** model notice\n", encoding="utf-8")

    error, extras = _run_module.verify_energyplus_output(tmp_path)

    assert error is None
    assert extras.warmup_days == 1
    assert extras.warmup_converged is True
    assert extras.output_bytes is not None and extras.output_bytes > 0
    assert extras.vm_hwm_mib is None


def test_energyplus_sample_rejects_unmeasurable_output_volume(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "eplusout.end").write_text("EnergyPlus Completed Successfully\n", encoding="utf-8")
    (tmp_path / "eplusout.eio").write_text(_VALID_EIO, encoding="utf-8")
    (tmp_path / "eplusout.err").write_text("   ** Warning ** model notice\n", encoding="utf-8")

    def fail_output_listing(_path: Path, _pattern: str) -> Any:
        raise OSError("output listing failed")

    monkeypatch.setattr(Path, "rglob", fail_output_listing)

    error, extras = _run_module.verify_energyplus_output(tmp_path)

    assert error is not None and "output" in error and "listing failed" in error
    assert extras.output_bytes is None


def test_energyplus_sample_rejects_unrelated_severe_errors(tmp_path: Path) -> None:
    (tmp_path / "eplusout.end").write_text("EnergyPlus Completed Successfully\n", encoding="utf-8")
    (tmp_path / "eplusout.eio").write_text(_VALID_EIO, encoding="utf-8")
    (tmp_path / "eplusout.err").write_text(
        "   ** Severe  ** An unrelated model failure\n", encoding="utf-8"
    )

    error, extras = _run_module.verify_energyplus_output(tmp_path)

    assert error is not None and "unrelated severe" in error
    assert extras.warmup_days is None


def test_hares_sample_reads_valid_telemetry_and_cleans_work_directory(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    prepared_dir, _, _ = _prepare_matched(tmp_path, fixture, monkeypatch)
    prepared = _run_module.load_prepared(prepared_dir)
    seen_commands: list[list[str]] = []

    def succeed(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        seen_commands.append([str(part) for part in command])
        output_json = Path(command[command.index("--output-json") + 1])
        output_json.write_text(
            json.dumps(
                {
                    "phase_timings_s": {
                        "construct": 1.0,
                        "initialize": 0.5,
                        "simulate": 2.0,
                        "report_table": 0.25,
                        "total": 3.75,
                    },
                    "warmup_days": 12,
                    "warmup_converged": True,
                    "output_mode": "annual_and_timestep",
                    "report_verbosity": 4,
                    "report_columns": [
                        "Time",
                        "Total Electric Power (kW)",
                        "Total Gas Power (therms/hour)",
                        "Outdoor Dry Bulb (C)",
                        "Temperature - Indoor (C)",
                        "HVAC Heating Delivered (W)",
                        "HVAC Cooling Delivered (W)",
                    ],
                    "vm_hwm_kib": 32768,
                    "output_bytes": 4096,
                }
            ),
            encoding="utf-8",
        )
        return _proc.ProcessMeasurement(
            wall_s=4.0,
            cpu_user_s=2.0,
            cpu_sys_s=1.0,
            cpu_total_s=3.0,
            peak_rss_mib=128.0,
            peak_rss_source="wait4_ru_maxrss_kib",
            exit_code=0,
            timed_out=False,
            error=None,
            stdout="",
            stderr="",
        )

    monkeypatch.setattr(_run_module, "run_measured_process", succeed)
    scratch_root = tmp_path / "scratch"

    sample = _run_module._run_hares_sample(
        fixture=fixture,
        prepared=prepared,
        prepared_dir=prepared_dir,
        python_executable=Path(sys.executable),
        repeat=1,
        order=0,
        timeout_s=10.0,
        scratch_root=scratch_root,
    )

    assert sample.status == "ok"
    assert sample.phase_timings_s == {
        "construct": 1.0,
        "initialize": 0.5,
        "simulate": 2.0,
        "report_table": 0.25,
        "total": 3.75,
    }
    assert sample.warmup_days == 12
    assert sample.warmup_converged is True
    assert sample.vm_hwm_mib == pytest.approx(32.0)
    assert sample.vm_hwm_source == "proc_self_status_vmhwm_kib"
    assert sample.output_bytes == 4096
    assert scratch_root.is_dir() and not any(scratch_root.iterdir())
    assert len(seen_commands) == 1
    command = seen_commands[0]
    assert command[:2] == [str(sys.executable), str(_run_module.HARES_CHILD_SCRIPT)]
    flags = command[2::2]
    values = command[3::2]
    assert len(flags) == len(values)
    mapping = dict(zip(flags, values, strict=True))
    output_json_value = mapping.pop("--output-json")
    expected_mapping = {
        "--hpxml": str(prepared.hpxml),
        "--schedule": str(prepared.schedule),
        "--weather": str(prepared.weather_source),
        "--start-time": fixture.start_time,
        "--duration-days": str(fixture.duration_days),
        "--time-res-s": str(fixture.time_res_s),
        "--weather-year": fixture.weather_year,
        "--site-latitude-deg": str(fixture.site.latitude_deg),
        "--site-longitude-deg": str(fixture.site.longitude_deg),
        "--site-elevation-m": str(fixture.site.elevation_m),
        "--site-utc-offset-h": str(fixture.site.utc_offset_h),
        "--warmup-max-days": str(fixture.warmup.max_days),
        "--warmup-min-days": str(fixture.warmup.min_days),
        "--warmup-temperature-tolerance-c": str(fixture.warmup.temperature_tolerance_c),
        "--warmup-loads-tolerance": str(fixture.warmup.loads_tolerance),
        "--output-mode": fixture.output_mode,
        "--report-verbosity": str(
            _outputs.output_mode_spec(fixture.output_mode).hares_verbosity
        ),
    }
    assert mapping == expected_mapping
    telemetry_path = Path(output_json_value)
    assert telemetry_path.name == "telemetry.json"
    assert telemetry_path.parent.is_relative_to(scratch_root.resolve())


def test_run_record_uses_provenance_from_selected_hares_python(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import hares  # noqa: F401  # Keep the parent's real module distinct from the child's.

    fake_python = _write_fake_hares_package(tmp_path)
    monkeypatch.setenv(
        "PYTHONPATH",
        os.pathsep.join([str(fake_python), os.environ.get("PYTHONPATH", "")]),
    )
    _stub_git_commands(monkeypatch)
    manifest_path, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    prepared_dir, openstudio, hpxml_dir = _prepare_matched(tmp_path, fixture, monkeypatch)
    manifest = _core.load_manifest(manifest_path)

    record = _run_module.run_benchmark(
        manifest=manifest,
        fixture_id=fixture.id,
        mode="matched_hpxml",
        prepared_dir=prepared_dir,
        engines=["hares"],
        repeats=1,
        timeout_s=10.0,
        record_out=tmp_path / "record.json",
        hares_python=Path(sys.executable),
        scratch_root=tmp_path / "scratch",
    )

    assert record.engines["hares"].version == "9.9.9"
    assert record.engines["hares"].details["commit"] == "fake"
    assert record.engines["openstudio"].version == "3.9.0"
    assert record.engines["openstudio"].executable_sha256 == _sha(openstudio)
    assert record.engines["openstudio_hpxml"].version == "OpenStudio-HPXML 1.9.1"
    assert record.engines["openstudio_hpxml"].details["source_dir"] == str(hpxml_dir.resolve())
    assert record.engines["openstudio_hpxml"].executable_sha256 == _sha(
        hpxml_dir / "workflow" / "run_simulation.rb"
    )
    assert record.run_samples[0].status == "failed"


def test_run_warms_up_once_before_timed_repeats(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import hares  # noqa: F401  # Keep the parent's real module distinct from the child's.

    import_counter = tmp_path / "imports.txt"
    fake_python = _write_fake_hares_package(tmp_path, import_counter)
    monkeypatch.setenv(
        "PYTHONPATH",
        os.pathsep.join([str(fake_python), os.environ.get("PYTHONPATH", "")]),
    )
    _stub_git_commands(monkeypatch)
    manifest_path, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    prepared_dir, _, _ = _prepare_matched(tmp_path, fixture, monkeypatch)

    record = _run_module.run_benchmark(
        manifest=_core.load_manifest(manifest_path),
        fixture_id=fixture.id,
        mode="matched_hpxml",
        prepared_dir=prepared_dir,
        engines=["hares"],
        repeats=3,
        timeout_s=10.0,
        record_out=tmp_path / "record.json",
        hares_python=Path(sys.executable),
        scratch_root=tmp_path / "scratch",
    )

    assert len(record.run_samples) == 3
    assert [sample.repeat for sample in record.run_samples] == [1, 2, 3]
    assert len(import_counter.read_text(encoding="utf-8").splitlines()) == 5


def test_run_alternates_hares_first_for_reversed_engine_selection(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import hares  # noqa: F401  # Keep the parent's real module distinct from the child's.

    fake_python = _write_fake_hares_package(tmp_path)
    monkeypatch.setenv(
        "PYTHONPATH",
        os.pathsep.join([str(fake_python), os.environ.get("PYTHONPATH", "")]),
    )
    _stub_git_commands(monkeypatch)
    manifest_path, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    prepared_dir, _, _ = _prepare_matched(tmp_path, fixture, monkeypatch)
    monkeypatch.setattr(
        _run_module,
        "_energyplus_provenance",
        lambda *_args, **_kwargs: _core.EngineProvenance(
            name="energyplus", version="EnergyPlus, Version 24.2.0"
        ),
    )
    record = _run_module.run_benchmark(
        manifest=_core.load_manifest(manifest_path),
        fixture_id=fixture.id,
        mode="matched_hpxml",
        prepared_dir=prepared_dir,
        engines=["energyplus", "hares"],
        repeats=2,
        timeout_s=10.0,
        record_out=tmp_path / "record.json",
        energyplus=Path(sys.executable),
        hares_python=Path(sys.executable),
        scratch_root=tmp_path / "scratch",
    )

    assert [(sample.repeat, sample.engine) for sample in record.run_samples] == [
        (1, "hares"),
        (1, "energyplus"),
        (2, "energyplus"),
        (2, "hares"),
    ]


@pytest.mark.parametrize("escape", ["relative", "symlink"])
def test_run_rejects_prepared_file_outside_prepared_directory(
    tmp_path: Path, escape: Literal["relative", "symlink"]
) -> None:
    _, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    outside = tmp_path / "outside.idf"
    outside.write_bytes((prepared_dir / "in.idf").read_bytes())
    metadata_path = prepared_dir / "prepared.json"
    metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
    if escape == "relative":
        metadata["files"]["idf"] = "../outside.idf"
    else:
        (prepared_dir / "linked.idf").symlink_to(outside)
        metadata["files"]["idf"] = "linked.idf"
    metadata_path.write_text(json.dumps(metadata), encoding="utf-8")

    with pytest.raises(_bench.HarnessError, match="outside prepared directory"):
        _run_module.load_prepared(prepared_dir)


def test_load_prepared_rejects_unsupported_schema_version(tmp_path: Path) -> None:
    _, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    metadata_path = prepared_dir / "prepared.json"
    metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
    metadata["schema_version"] = 1
    metadata_path.write_text(json.dumps(metadata), encoding="utf-8")

    with pytest.raises(_bench.HarnessError, match="unsupported schema_version"):
        _run_module.load_prepared(prepared_dir)


def test_run_rejects_prepared_settings_from_a_different_manifest(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    original_data = _manifest_data(files)
    original_manifest = _core.load_manifest(_write_manifest(tmp_path, original_data))
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(
        original_manifest.fixture("synthetic_fixture"),
        "published_idf_replay",
        prepared_dir,
    )
    changed_data = _manifest_data(files)
    changed_data["fixtures"][0]["warmup"]["max_days"] = 25
    (tmp_path / "changed").mkdir()
    changed_manifest = _core.load_manifest(_write_manifest(tmp_path / "changed", changed_data))

    with pytest.raises(_bench.HarnessError, match="settings do not match.*warmup"):
        _run_module.run_benchmark(
            manifest=changed_manifest,
            fixture_id="synthetic_fixture",
            mode="published_idf_replay",
            prepared_dir=prepared_dir,
            engines=["energyplus"],
            repeats=1,
            timeout_s=10.0,
            record_out=tmp_path / "record.json",
            scratch_root=tmp_path / "scratch",
        )


# --- CLI: check-tools, fixtures, prepare, warmup and report ----------------


def test_check_tools_reports_missing_binaries_with_exact_paths(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    missing_energyplus = tmp_path / "missing-energyplus"
    missing_openstudio = tmp_path / "missing-openstudio"
    exit_code = _bench.main(
        [
            "check-tools",
            "--energyplus",
            str(missing_energyplus),
            "--openstudio",
            str(missing_openstudio),
        ]
    )
    captured = capsys.readouterr()
    assert exit_code == 1
    assert "EnergyPlus: not found" in captured.out
    assert str(missing_energyplus) in captured.out
    assert "OpenStudio: not found" in captured.out
    assert str(missing_openstudio) in captured.out
    assert "Traceback" not in captured.err


def test_cli_fixtures_check_accepts_valid_and_rejects_mismatched_hash(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    manifest_path, fixture = _make_fixture(tmp_path)
    assert _bench.main(["fixtures", "--manifest", str(manifest_path), "--check"]) == 0
    assert "synthetic_fixture" in capsys.readouterr().out

    weather = Path(fixture.files["weather"].path)
    weather.write_text("tampered", encoding="utf-8")
    assert _bench.main(["fixtures", "--manifest", str(manifest_path), "--check"]) == 1
    captured = capsys.readouterr()
    assert "FAIL" in captured.out
    assert "sha256 mismatch" in captured.out


def test_nzertf_manifest_uses_weather_station_elevation() -> None:
    manifest = _core.load_manifest(_bench.DEFAULT_MANIFEST)

    fixture = manifest.fixture("nzertf_y1")

    assert fixture.site.elevation_m == pytest.approx(134.0)
    assert fixture.site.pressure_pa == 99726


def test_prepare_replay_normalizes_hpxml_weather_and_idf(tmp_path: Path) -> None:
    manifest_path, fixture = _make_fixture(tmp_path)
    work_dir = tmp_path / "prepared"
    exit_code = _bench.main(
        [
            "prepare",
            "--manifest",
            str(manifest_path),
            "--fixture",
            fixture.id,
            "--mode",
            "published_idf_replay",
            "--work-dir",
            str(work_dir),
        ]
    )
    assert exit_code == 0
    prepared = json.loads((work_dir / "prepared.json").read_text(encoding="utf-8"))
    assert prepared["fixture_id"] == fixture.id
    assert prepared["mode"] == "published_idf_replay"
    assert prepared["hashes"]["hpxml"] == _sha(work_dir / "home.xml")
    assert prepared["hashes"]["weather_epw"] == _sha(work_dir / "weather.epw")
    assert prepared["weather_conversion"]["row_count"] == 8760

    hpxml_text = (work_dir / "home.xml").read_text(encoding="utf-8")
    assert "<Timestep>15</Timestep>" in hpxml_text
    assert "<CalendarYear>2001</CalendarYear>" in hpxml_text
    assert "<SchedulesFilePath>in.schedules.csv</SchedulesFilePath>" in hpxml_text
    assert "<EPWFilePath>weather.epw</EPWFilePath>" in hpxml_text
    assert hpxml_text.count("xmlns=") == 1

    weather_lines = (work_dir / "weather.epw").read_text(encoding="utf-8").splitlines()
    assert len(weather_lines) == 8 + 8760
    assert weather_lines[0].startswith("LOCATION,Test Station,MD,USA,synthetic weather,,")

    idf_text = (work_dir / "in.idf").read_text(encoding="utf-8")
    assert "Version,\n  24.2;" in idf_text
    assert "Output:SQLite" in idf_text
    assert "Zone Mean Air Temperature" in idf_text


def test_prepare_replay_preserves_cached_model_controls(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    files["idf"].write_text(_SCHEDULE_IDF, encoding="utf-8")
    manifest_data = _manifest_data(files)
    manifest_data["fixtures"][0]["weather_year"] = "actual"
    manifest_path = _write_manifest(tmp_path, manifest_data)
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    work_dir = tmp_path / "prepared"

    _bench.prepare_fixture(fixture, "published_idf_replay", work_dir)

    objects = [
        [field.strip() for field in chunk.split(",")]
        for chunk in (work_dir / "in.idf").read_text(encoding="utf-8").split(";")
        if chunk.strip()
    ]
    building = next(obj for obj in objects if obj[0].strip() == "Building")
    assert building[4:6] == ["", ""]
    assert building[7:9] == ["", ""]
    run_period = next(obj for obj in objects if obj[0].strip() == "RunPeriod")
    assert run_period[2:8] == ["1", "1", "2001", "12", "31", "2001"]
    assert run_period[8] == "Monday"
    assert len(run_period) <= 14


def test_prepare_replay_adds_missing_timestep_output_frequencies(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    files["idf"].write_text(
        _SCHEDULE_IDF + "\nOutput:Meter,\n  Electricity:Facility,\n  Hourly;\n\n"
        "Output:Variable,\n  *,\n  Zone Mean Air Temperature,\n  Hourly;\n\n"
        "Output:SQLite,\n  Simple;\n",
        encoding="utf-8",
    )
    manifest_path = _write_manifest(tmp_path, _manifest_data(files))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    work_dir = tmp_path / "prepared"

    _bench.prepare_fixture(fixture, "published_idf_replay", work_dir)

    idf_text = (work_dir / "in.idf").read_text(encoding="utf-8")
    assert "Electricity:Facility,\n  Timestep;" in idf_text
    assert "Zone Mean Air Temperature,\n  Timestep;" in idf_text
    assert "Output:SQLite,\n  SimpleAndTabular;" in idf_text
    assert idf_text.count("Output:SQLite") == 1


def test_prepare_matched_does_not_require_replay_only_files(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    _write_annual_schedule_csv(files["schedule"], _SYNTHETIC_SCHEDULE_HEADER)
    files["osm"] = files["idf"].with_name("in.osm")
    files["osm"].write_text(
        "OS:Version,\n  {handle},\n  3.9.0;\n",
        encoding="utf-8",
    )
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    files["idf"].unlink()
    files["osm"].unlink()
    files["published_truth"].unlink()

    with pytest.raises(_bench.HarnessError, match="requires OpenStudio"):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=tmp_path / "missing-openstudio",
        )


@pytest.mark.parametrize(
    "preexisting", [False, True], ids=["new-directory", "existing-empty-directory"]
)
def test_prepare_failure_cleans_partial_work_directory(tmp_path: Path, preexisting: bool) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    missing = tmp_path / "missing-openstudio"
    work_dir = tmp_path / "prepared"
    if preexisting:
        work_dir.mkdir()
    with pytest.raises(_bench.HarnessError, match="requires OpenStudio"):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            work_dir,
            openstudio=missing,
        )
    if preexisting:
        assert work_dir.is_dir()
        assert not any(work_dir.iterdir())
    else:
        assert not work_dir.exists()


def test_warmup_cli_prints_json_summary(tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    eio = tmp_path / "eplusout.eio"
    err = tmp_path / "eplusout.err"
    eio.write_text(
        "Environment:WarmupDays, 12\n"
        "! <Warmup Convergence Information>,Zone Name,Environment Type/Name,Average Warmup "
        "Temperature Difference {deltaC},Std Dev Warmup Temperature Difference {deltaC},Max "
        "Temperature Pass/Fail Convergence,Min Temperature Pass/Fail Convergence,Average Warmup "
        "Load Difference {W},Std Dev Warmup Load Difference {W},Heating Load Pass/Fail "
        "Convergence,Cooling Load Pass/Fail Convergence\n"
        " Warmup Convergence Information, conditioned space, RunPeriod: Run Period 1, "
        "0.1, 0.02, Pass, Pass, 0.01, 0.002, Pass, Pass\n",
        encoding="utf-8",
    )
    err.write_text("   ** Warning ** nothing relevant\n", encoding="utf-8")
    assert _bench.main(["warmup", "--eio", str(eio), "--err", str(err), "--json"]) == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload["days_run"] == 12
    assert payload["converged"] is True
    assert payload["zones"][0]["zone_name"] == "conditioned space"


def test_report_cli_writes_markdown(tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    record = _record(tmp_path)
    record_path = tmp_path / "record.json"
    markdown_path = tmp_path / "record.md"
    _core.write_json_atomic(record_path, record.to_dict())
    assert (
        _bench.main(
            [
                "report",
                "--record",
                str(record_path),
                "--markdown-out",
                str(markdown_path),
            ]
        )
        == 0
    )
    captured = capsys.readouterr()
    assert "EnergyPlus benchmark record summary" in captured.out
    assert markdown_path.read_text(encoding="utf-8") == captured.out


# --- Output mode contract, replay staging and preflight regressions --------


def test_output_mode_specs_pair_hares_verbosity_and_energyplus_requests() -> None:
    native = _outputs.output_mode_spec("native_default")
    minimal = _outputs.output_mode_spec("minimal_annual")
    full = _outputs.output_mode_spec("annual_and_timestep")

    assert native.hares_verbosity == 0
    assert native.sqlite is False and native.energyplus_requests == ()
    assert minimal.hares_verbosity == 4
    assert minimal.sqlite is True
    assert minimal.annual_channels == _outputs.ANNUAL_CHANNELS
    assert minimal.timestep_channels == ()
    assert full.hares_verbosity == 4
    assert full.annual_channels == _outputs.ANNUAL_CHANNELS
    assert full.timestep_channels == _outputs.TIMESTEP_CHANNELS
    minimal_requests = "\n".join(minimal.energyplus_requests)
    full_requests = "\n".join(full.energyplus_requests)
    for required in (
        "Electricity:Facility",
        "ElectricityProduced:Facility",
        "NaturalGas:Facility",
        "WaterSystems:Electricity",
        "WaterSystems:NaturalGas",
        "Zone Air System Sensible Heating Energy",
        "Zone Air System Sensible Cooling Energy",
    ):
        assert required in minimal_requests
        assert required in full_requests
    assert "RunPeriod;" in minimal_requests
    assert "Timestep;" not in minimal_requests
    assert "Zone Air System Sensible Heating Rate,\n  Timestep;" in full_requests
    assert "Zone Mean Air Temperature,\n  Timestep;" in full_requests


def test_prepare_output_modes_stage_the_declared_requests(tmp_path: Path) -> None:
    for mode in ("native_default", "minimal_annual", "annual_and_timestep"):
        files = _fixture_files(tmp_path / mode)
        manifest_data = _manifest_data(files)
        manifest_data["fixtures"][0]["output_mode"] = mode
        manifest_path = _write_manifest(tmp_path / mode, manifest_data)
        fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
        work_dir = tmp_path / mode / "prepared"
        _bench.prepare_fixture(fixture, "published_idf_replay", work_dir)
        idf_text = (work_dir / "in.idf").read_text(encoding="utf-8")
        if mode == "native_default":
            assert "Output:SQLite" not in idf_text
            assert "Output:Meter" not in idf_text
        else:
            assert "Output:SQLite,\n  SimpleAndTabular;" in idf_text
            assert "ElectricityProduced:Facility,\n  RunPeriod;" in idf_text
            assert "WaterSystems:NaturalGas,\n  RunPeriod;" in idf_text
        if mode == "minimal_annual":
            assert "Timestep;" not in idf_text
        if mode == "annual_and_timestep":
            assert "Zone Air System Sensible Heating Rate,\n  Timestep;" in idf_text
            assert "Zone Mean Air Temperature,\n  RunPeriod;" in idf_text


def test_hares_child_disables_hpxml_daylight_saving_for_epw_match(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    expected_columns = [
        "Time",
        "Total Electric Power (kW)",
        "Total Gas Power (therms/hour)",
        "Outdoor Dry Bulb (C)",
        "Temperature - Indoor (C)",
        "HVAC Heating Delivered (W)",
        "HVAC Cooling Delivered (W)",
    ]

    class FakeReportTable:
        columns = expected_columns

        def __len__(self) -> int:
            return 1

        def estimated_size(self, unit: str) -> int:
            assert unit == "b"
            return 4096

    class FakeSimulationConfig:
        def __init__(self, **kwargs: object) -> None:
            self.kwargs = kwargs
            captured["config"] = self

    captured: dict[str, object] = {}

    class FakeDwelling:
        @classmethod
        def from_hpxml(cls, **kwargs: object) -> FakeDwelling:
            captured["from_hpxml"] = kwargs
            return cls()

        def initialize(self) -> None:
            pass

        def simulate(self) -> Any:
            warmup = SimpleNamespace(days_run=12, converged=True, outcome="ran")
            report = SimpleNamespace(table=lambda: FakeReportTable())
            return SimpleNamespace(reports=[report], health=SimpleNamespace(warmup=warmup))

    class FakeReportSpec:
        def __init__(self, *args: object) -> None:
            self.args = args

    class FakeHaresModule(ModuleType):
        Destination = SimpleNamespace(memory=lambda: "memory-destination")
        Dwelling = FakeDwelling
        ReportSpec = FakeReportSpec
        Selection = SimpleNamespace(verbosity=lambda level: ("verbosity", level))
        SimulationConfig = FakeSimulationConfig
        SiteLocationOverride = staticmethod(lambda **kwargs: SimpleNamespace(**kwargs))
        WarmupConfig = staticmethod(lambda **kwargs: SimpleNamespace(**kwargs))

    monkeypatch.setitem(sys.modules, "hares", FakeHaresModule("hares"))
    output_path = tmp_path / "telemetry.json"
    hpxml_path = tmp_path / "home.xml"
    schedule_path = tmp_path / "schedule.csv"
    weather_path = tmp_path / "weather.epw"

    exit_code = _hares_child.main(
        [
            "--hpxml",
            str(hpxml_path),
            "--schedule",
            str(schedule_path),
            "--weather",
            str(weather_path),
            "--start-time",
            "2018-07-01T00:00:00-05:00",
            "--duration-days",
            "1",
            "--time-res-s",
            "900",
            "--weather-year",
            "actual",
            "--site-latitude-deg",
            "33.44",
            "--site-longitude-deg",
            "-111.99",
            "--site-elevation-m",
            "346.0",
            "--site-utc-offset-h",
            "-7.0",
            "--warmup-max-days",
            "40",
            "--warmup-min-days",
            "1",
            "--warmup-temperature-tolerance-c",
            "0.4",
            "--warmup-loads-tolerance",
            "0.04",
            "--output-mode",
            "annual_and_timestep",
            "--report-verbosity",
            "4",
            "--output-json",
            str(output_path),
        ]
    )

    assert exit_code == 0
    assert output_path.is_file()
    config = captured["config"]
    assert isinstance(config, FakeSimulationConfig)
    assert config.kwargs["start_time"] == "2018-07-01T00:00:00-05:00"
    assert config.kwargs["duration"] == timedelta(days=1)
    assert config.kwargs["time_res"] == 900
    assert config.kwargs["weather_year"] == "actual"
    assert config.kwargs["daylight_saving"] == "off"
    assert config.kwargs["site_location"] == SimpleNamespace(
        latitude_deg=33.44,
        longitude_deg=-111.99,
        elevation_m=346.0,
        utc_offset_h=-7.0,
    )
    assert config.kwargs["warmup"] == SimpleNamespace(
        temperature_tolerance_c=0.4,
        loads_tolerance=0.04,
        min_days=1,
        max_days=40,
    )
    reports = config.kwargs["reports"]
    assert isinstance(reports, list) and len(reports) == 1
    report_spec = reports[0]
    assert isinstance(report_spec, FakeReportSpec)
    assert report_spec.args == ("frame", ("verbosity", 4), "memory-destination")
    forwarded = captured["from_hpxml"]
    assert isinstance(forwarded, dict)
    assert forwarded["hpxml"] == str(hpxml_path)
    assert forwarded["schedule"] == str(schedule_path)
    assert forwarded["weather"] == str(weather_path)
    assert forwarded["config"] is config

    payload = json.loads(output_path.read_text(encoding="utf-8"))
    assert payload["output_mode"] == "annual_and_timestep"
    assert payload["report_verbosity"] == 4
    assert payload["report_columns"] == expected_columns
    assert payload["report_rows"] == 1
    assert payload["warmup_days"] == 12
    assert payload["warmup_converged"] is True
    assert payload["warmup_outcome"] == "ran"
    assert payload["output_bytes"] == 4096
    assert set(payload["phase_timings_s"]) == {
        "construct",
        "initialize",
        "simulate",
        "report_table",
        "total",
    }

    # Feed the child's real artifact through the parent verifier.
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    prepared_dir, _, _ = _prepare_matched(tmp_path, fixture, monkeypatch)
    prepared = _run_module.load_prepared(prepared_dir)
    artifact_text = output_path.read_text(encoding="utf-8")

    def deliver_artifact(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        telemetry = Path(command[command.index("--output-json") + 1])
        telemetry.write_text(artifact_text, encoding="utf-8")
        return _proc.ProcessMeasurement(
            wall_s=1.0,
            cpu_user_s=0.5,
            cpu_sys_s=0.1,
            cpu_total_s=0.6,
            peak_rss_mib=8.0,
            peak_rss_source="wait4_ru_maxrss_kib",
            exit_code=0,
            timed_out=False,
            error=None,
            stdout="",
            stderr="",
        )

    monkeypatch.setattr(_run_module, "run_measured_process", deliver_artifact)
    sample = _run_module._run_hares_sample(
        fixture=fixture,
        prepared=prepared,
        prepared_dir=prepared_dir,
        python_executable=Path(sys.executable),
        repeat=1,
        order=0,
        timeout_s=10.0,
        scratch_root=tmp_path / "scratch",
    )
    assert sample.status == "ok"
    assert sample.warmup_days == 12
    assert sample.warmup_converged is True
    assert sample.output_bytes == 4096


_VALID_HARES_REPORT_COLUMNS: tuple[str, ...] = (
    "Time",
    "Total Electric Power (kW)",
    "Total Gas Power (therms/hour)",
    "Outdoor Dry Bulb (C)",
    "Temperature - Indoor (C)",
    "HVAC Heating Delivered (W)",
    "HVAC Cooling Delivered (W)",
)


def _valid_hares_telemetry() -> dict[str, Any]:
    return {
        "phase_timings_s": {
            "construct": 1.0,
            "initialize": 0.5,
            "simulate": 2.0,
            "report_table": 0.25,
            "total": 3.75,
        },
        "warmup_days": 1,
        "warmup_converged": True,
        "output_mode": "annual_and_timestep",
        "report_verbosity": 4,
        "report_columns": list(_VALID_HARES_REPORT_COLUMNS),
        "vm_hwm_kib": 1024,
        "output_bytes": 0,
    }


def _telemetry_mutation(
    mutate: Callable[[dict[str, Any]], None],
) -> Callable[[Path], None]:
    def write(path: Path) -> None:
        payload = _valid_hares_telemetry()
        mutate(payload)
        path.write_text(json.dumps(payload), encoding="utf-8")

    return write


def _missing_telemetry(_path: Path) -> None:
    return


def _malformed_telemetry(path: Path) -> None:
    path.write_text("{not json", encoding="utf-8")


def _non_object_telemetry(path: Path) -> None:
    path.write_text("[]", encoding="utf-8")


@pytest.fixture(scope="module")
def _prepared_matched_hares(
    tmp_path_factory: pytest.TempPathFactory,
) -> tuple[_core.FixtureSpec, Path, _run_module.PreparedFixture]:
    root = tmp_path_factory.mktemp("hares-verifier")
    _, fixture = _make_fixture(root, modes=["matched_hpxml"])
    openstudio, hpxml_dir = _write_fake_openstudio(root)
    prepared_dir = root / "prepared"
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(
            _prepare_module,
            "run_measured_process",
            _fake_matched_commands(openstudio, hpxml_dir),
        )
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            prepared_dir,
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
            timeout_s=10.0,
        )
    return fixture, prepared_dir, _run_module.load_prepared(prepared_dir)


@pytest.mark.parametrize(
    ("mutate", "expected_error"),
    [
        (_missing_telemetry, "missing HARES telemetry file"),
        (_malformed_telemetry, "cannot read HARES telemetry"),
        (_non_object_telemetry, "HARES telemetry is not a JSON object"),
        (
            _telemetry_mutation(lambda payload: payload.__setitem__("output_mode", "annual")),
            "does not match fixture output_mode",
        ),
        (
            _telemetry_mutation(
                lambda payload: payload.__setitem__("report_verbosity", 2)
            ),
            "does not match output mode",
        ),
        (
            _telemetry_mutation(
                lambda payload: payload.__setitem__("report_columns", "not-a-list")
            ),
            "valid report_columns list",
        ),
        (
            _telemetry_mutation(lambda payload: payload["report_columns"].append(7)),
            "valid report_columns list",
        ),
        (
            _telemetry_mutation(
                lambda payload: payload.__setitem__(
                    "report_columns", ["Time", "Total Electric Power (kW)"]
                )
            ),
            "missing required columns",
        ),
        (
            _telemetry_mutation(
                lambda payload: payload.__setitem__("phase_timings_s", [])
            ),
            "valid phase_timings_s object",
        ),
        (
            _telemetry_mutation(
                lambda payload: payload["phase_timings_s"].__setitem__(
                    "simulate", -1.0
                )
            ),
            "invalid phase timing for 'simulate'",
        ),
        (
            _telemetry_mutation(
                lambda payload: payload["phase_timings_s"].__setitem__(
                    "simulate", float("nan")
                )
            ),
            "invalid phase timing for 'simulate'",
        ),
        (
            _telemetry_mutation(
                lambda payload: payload.__setitem__(
                    "phase_timings_s", {"construct": 1.0}
                )
            ),
            "missing phase timings",
        ),
        (
            _telemetry_mutation(lambda payload: payload.__setitem__("warmup_days", 0)),
            "valid warmup_days reading",
        ),
        (
            _telemetry_mutation(
                lambda payload: payload.__setitem__("warmup_days", "1")
            ),
            "valid warmup_days reading",
        ),
        (
            _telemetry_mutation(
                lambda payload: payload.__setitem__("warmup_converged", "true")
            ),
            "valid warmup_converged reading",
        ),
        (
            _telemetry_mutation(lambda payload: payload.pop("vm_hwm_kib")),
            "lacks a vm_hwm_kib reading",
        ),
        (
            _telemetry_mutation(lambda payload: payload.__setitem__("vm_hwm_kib", -1)),
            "invalid vm_hwm_kib reading",
        ),
        (
            _telemetry_mutation(lambda payload: payload.__setitem__("vm_hwm_kib", True)),
            "invalid vm_hwm_kib reading",
        ),
        (
            _telemetry_mutation(lambda payload: payload.pop("output_bytes")),
            "valid output_bytes reading",
        ),
        (
            _telemetry_mutation(lambda payload: payload.__setitem__("output_bytes", -1)),
            "valid output_bytes reading",
        ),
    ],
    ids=[
        "missing-file",
        "malformed-json",
        "non-object-json",
        "output-mode-mismatch",
        "verbosity-mismatch",
        "columns-not-list",
        "columns-non-string",
        "missing-required-column",
        "phases-not-object",
        "phase-negative",
        "phase-non-finite",
        "missing-phase-timings",
        "warmup-days-zero",
        "warmup-days-string",
        "warmup-converged-string",
        "missing-vm-hwm-kib",
        "negative-vm-hwm-kib",
        "boolean-vm-hwm-kib",
        "missing-output-bytes",
        "negative-output-bytes",
    ],
)
def test_hares_verifier_rejects_invalid_telemetry(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    _prepared_matched_hares: tuple[_core.FixtureSpec, Path, _run_module.PreparedFixture],
    mutate: Callable[[Path], None],
    expected_error: str,
) -> None:
    fixture, prepared_dir, prepared = _prepared_matched_hares

    def succeed(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        output_json = Path(command[command.index("--output-json") + 1])
        mutate(output_json)
        return _proc.ProcessMeasurement(
            wall_s=1.0,
            cpu_user_s=0.5,
            cpu_sys_s=0.1,
            cpu_total_s=0.6,
            peak_rss_mib=8.0,
            peak_rss_source="wait4_ru_maxrss_kib",
            exit_code=0,
            timed_out=False,
            error=None,
            stdout="",
            stderr="",
        )

    monkeypatch.setattr(_run_module, "run_measured_process", succeed)
    sample = _run_module._run_hares_sample(
        fixture=fixture,
        prepared=prepared,
        prepared_dir=prepared_dir,
        python_executable=Path(sys.executable),
        repeat=1,
        order=0,
        timeout_s=10.0,
        scratch_root=tmp_path / "scratch",
    )
    assert sample.status == "failed"
    assert sample.error is not None and expected_error in sample.error


def test_matched_prepare_applies_controls_and_records_generator_provenance(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    prepared_dir, openstudio, hpxml_dir = _prepare_matched(tmp_path, fixture, monkeypatch)

    idf_text = (prepared_dir / "in.idf").read_text(encoding="utf-8")
    objects = [
        [field.strip() for field in chunk.split(",")]
        for chunk in idf_text.split(";")
        if chunk.strip()
    ]
    building = next(obj for obj in objects if obj[0].strip() == "Building")
    assert building[4:6] == ["0.04", "0.4"]
    assert building[7:9] == ["40", "1"]
    run_period = next(obj for obj in objects if obj[0].strip() == "RunPeriod")
    assert run_period[10] == "No"
    assert run_period[14] == "No"
    assert "<DSTObserved>false</DSTObserved>" in (prepared_dir / "home.xml").read_text(
        encoding="utf-8"
    )
    prepared = json.loads((prepared_dir / "prepared.json").read_text(encoding="utf-8"))
    assert prepared["weather_alignment"]["max_abs_dry_bulb_diff_c"] == 0.0
    assert prepared["provenance"]["openstudio"]["version"] == "3.9.0"
    assert prepared["provenance"]["openstudio"]["executable_sha256"] == _sha(openstudio)
    generator_details = prepared["provenance"]["openstudio_hpxml"]["details"]
    assert generator_details["workflow_sha256"] == _sha(
        hpxml_dir / "workflow" / "run_simulation.rb"
    )
    initial_tree_hash = generator_details["source_tree_sha256"]
    auxiliary = hpxml_dir / "measures" / "HPXMLtoOpenStudio" / "measure.rb"
    auxiliary.parent.mkdir(parents=True)
    auxiliary.write_text("# generation behavior changed\n", encoding="utf-8")

    _bench.prepare_fixture(
        fixture,
        "matched_hpxml",
        tmp_path / "prepared-after-source-change",
        openstudio=openstudio,
        openstudio_hpxml=hpxml_dir,
    )

    changed = json.loads(
        (tmp_path / "prepared-after-source-change" / "prepared.json").read_text(encoding="utf-8")
    )
    assert (
        changed["provenance"]["openstudio_hpxml"]["details"]["source_tree_sha256"]
        != initial_tree_hash
    )


def test_prepare_replay_requires_cached_run_period_to_match_manifest(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    manifest_data = _manifest_data(files)
    manifest_data["fixtures"][0]["duration_days"] = 1
    manifest_path = _write_manifest(tmp_path, manifest_data)
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")

    with pytest.raises(_bench.HarnessError, match="RunPeriod is 2001-01-01.*2001-12-31"):
        _bench.prepare_fixture(fixture, "published_idf_replay", tmp_path / "prepared")


def test_prepare_replay_records_resstock_osm_and_metadata_identity(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    osm = files["idf"].parent / "in.osm"
    osm.write_text(
        "OS:Version,\n  {handle}, !- Handle\n  3.9.0; !- Version Identifier\n",
        encoding="utf-8",
    )
    files["osm"] = osm
    manifest_data = _manifest_data(files)
    manifest_data["fixtures"][0]["source"] = "resstock_2025_1"
    manifest_data["fixtures"][0]["id"] = "resstock_2025_1_bldg0008590"
    manifest_data["fixtures"][0]["files"]["hpxml"]["path"] = files["hpxml"].as_posix()
    manifest_path = _write_manifest(tmp_path, manifest_data)
    fixture = _core.load_manifest(manifest_path).fixture(manifest_data["fixtures"][0]["id"])
    prepared_dir = tmp_path / "prepared"

    prepared: Any = _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)

    provenance = prepared["provenance"]
    assert provenance["openstudio"]["version"] == "3.9.0"
    assert provenance["openstudio"]["details"]["source"] == "cached OSM OS:Version"
    assert provenance["resstock"]["name"] == "resstock"
    assert provenance["resstock"]["version"] == "2025.1"
    assert provenance["resstock"]["details"]["osm_version"] == "3.9.0"
    assert len(provenance["resstock"]["details"]["metadata_row_hash"]) == 64
    consumed = _run_module._prepared_provenance(prepared)
    assert (
        consumed["resstock"].details["metadata_row_hash"]
        == (provenance["resstock"]["details"]["metadata_row_hash"])
    )
    assert consumed["openstudio"].version == "3.9.0"


def test_matched_prepare_requires_the_staged_schedule_to_be_consumed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])

    with pytest.raises(_bench.HarnessError, match="at least one Schedule:File"):
        _prepare_matched(
            tmp_path,
            fixture,
            monkeypatch,
            generated_idf=_MINIMAL_IDF,
        )


def test_prepare_replay_resolves_schedule_reference_against_prepared_copy(
    tmp_path: Path,
) -> None:
    files = _fixture_files(tmp_path)
    files["idf"].write_text(_SCHEDULE_IDF, encoding="utf-8")
    manifest_path = _write_manifest(tmp_path, _manifest_data(files))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    work_dir = tmp_path / "prepared"

    _bench.prepare_fixture(fixture, "published_idf_replay", work_dir)

    prepared_idf = (work_dir / "in.idf").read_text(encoding="utf-8")
    assert "in.schedules.csv" in prepared_idf
    assert (work_dir / "in.schedules.csv").is_file()

    # Pointing at a different file inside the prepared directory must fail
    # closed; removing the schedule-reference validator lets it through.
    files["idf"].write_text(
        _SCHEDULE_IDF.replace("in.schedules.csv", "home.xml"), encoding="utf-8"
    )
    (tmp_path / "other").mkdir()
    changed_manifest = _core.load_manifest(
        _write_manifest(tmp_path / "other", _manifest_data(files))
    )
    with pytest.raises(_bench.HarnessError, match="does not point to prepared schedule"):
        _bench.prepare_fixture(
            changed_manifest.fixture("synthetic_fixture"),
            "published_idf_replay",
            tmp_path / "prepared-other",
        )


def test_prepare_rejects_schedule_reference_outside_prepared_directory(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    outside = tmp_path / "outside.csv"
    outside.write_text("outside\n", encoding="utf-8")
    files["idf"].write_text(
        _MINIMAL_IDF + "\nSchedule:File,\n  s,\n  Fractional,\n  ../outside.csv,\n"
        "  1,\n  1,\n  8760,\n  Comma,\n  Yes,\n  15,\n  Yes;\n",
        encoding="utf-8",
    )
    manifest_path = _write_manifest(tmp_path, _manifest_data(files))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")

    with pytest.raises(_bench.HarnessError, match="outside prepared directory"):
        _bench.prepare_fixture(fixture, "published_idf_replay", tmp_path / "prepared")


def test_run_preflight_rejects_misaligned_prepared_weather(tmp_path: Path) -> None:
    manifest_path, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    epw_path = prepared_dir / "weather.epw"
    lines = epw_path.read_text(encoding="utf-8").splitlines()
    fields = lines[8].split(",")
    fields[6] = "25.0"
    lines[8] = ",".join(fields)
    epw_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    metadata_path = prepared_dir / "prepared.json"
    metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
    metadata["hashes"]["weather_epw"] = _sha(epw_path)
    metadata_path.write_text(json.dumps(metadata), encoding="utf-8")

    with pytest.raises(_bench.HarnessError, match="failed alignment preflight"):
        _run_module.run_benchmark(
            manifest=_core.load_manifest(manifest_path),
            fixture_id=fixture.id,
            mode="published_idf_replay",
            prepared_dir=prepared_dir,
            engines=["energyplus"],
            repeats=1,
            timeout_s=10.0,
            record_out=tmp_path / "record.json",
            scratch_root=tmp_path / "scratch",
        )


def test_replay_is_energyplus_only_and_rejects_hares(tmp_path: Path) -> None:
    manifest_path, fixture = _make_fixture(tmp_path)

    with pytest.raises(_bench.HarnessError, match="EnergyPlus-only"):
        _run_module.run_benchmark(
            manifest=_core.load_manifest(manifest_path),
            fixture_id=fixture.id,
            mode="published_idf_replay",
            prepared_dir=tmp_path / "prepared",
            engines=["hares"],
            repeats=1,
            timeout_s=10.0,
            record_out=tmp_path / "record.json",
            scratch_root=tmp_path / "scratch",
        )
    args = _bench._parse_args(
        [
            "run",
            "--fixture",
            fixture.id,
            "--mode",
            "published_idf_replay",
            "--prepared-dir",
            str(tmp_path / "prepared"),
            "--record-out",
            str(tmp_path / "record.json"),
        ]
    )
    assert args.engines is None


def test_record_round_trips_measurement_evidence_and_output_volume(tmp_path: Path) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    sample = dataclasses.replace(
        _sample("hares", 1, 10.0),
        vm_hwm_mib=32.0,
        vm_hwm_source="proc_self_status_vmhwm_kib",
        output_bytes=4096,
    )
    hashes = {
        key: _GIT_SHA for key in ("hpxml", "schedule", "weather_source", "weather_epw", "idf")
    }
    record = _core.build_benchmark_record(
        generated_utc="2026-01-01T00:00:00Z",
        harness_git_commit="abc123",
        harness_dirty=False,
        host=_host(),
        engines={"hares": _core.EngineProvenance(name="hares", version="0.1.0")},
        fixture=fixture,
        mode="matched_hpxml",
        prepared_hashes=hashes,
        run_samples=[sample],
    )
    path = tmp_path / "record.json"
    _core.write_json_atomic(path, record.to_dict())

    loaded = _core.load_record(path)
    assert loaded.fixture.output_bytes == 4096
    assert loaded.fixture.output_write_timed is True
    assert loaded.run_samples[0].vm_hwm_mib == pytest.approx(32.0)
    assert loaded.run_samples[0].vm_hwm_source == "proc_self_status_vmhwm_kib"
    assert loaded.run_samples[0].output_bytes == 4096

    invalid: Any = record.to_dict()
    invalid["fixture"]["output_bytes"] = -1
    with pytest.raises(_core.RecordValidationError, match="output_bytes"):
        _core.validate_record_dict(invalid)


def test_run_benchmark_rejects_invalid_record_before_writing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    manifest_path, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    _stub_git_commands(monkeypatch)
    monkeypatch.setattr(
        _run_module,
        "discover_tool",
        lambda *_args, **_kwargs: _proc.ToolLookup(
            name="EnergyPlus", path=Path(sys.executable), searched=("fake",)
        ),
    )
    monkeypatch.setattr(
        _run_module,
        "_energyplus_provenance",
        lambda *_args, **_kwargs: _core.EngineProvenance(
            name="energyplus", version="EnergyPlus, Version 24.2.0"
        ),
    )
    monkeypatch.setattr(
        _run_module,
        "_run_energyplus_sample",
        lambda **kwargs: dataclasses.replace(
            _sample("energyplus", kwargs["repeat"], 1.0), order=kwargs["order"]
        ),
    )
    invalid_host = dataclasses.replace(_host(), cpu_model="")
    monkeypatch.setattr(
        _run_module, "collect_host_provenance", lambda _path=None: invalid_host
    )
    record_out = tmp_path / "record.json"

    with pytest.raises(_core.RecordValidationError, match="cpu_model"):
        _run_module.run_benchmark(
            manifest=_core.load_manifest(manifest_path),
            fixture_id=fixture.id,
            mode="published_idf_replay",
            prepared_dir=prepared_dir,
            repeats=1,
            timeout_s=10.0,
            record_out=record_out,
            scratch_root=tmp_path / "scratch",
        )

    assert not record_out.exists()


def test_run_replay_default_selects_only_energyplus(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    manifest_path, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    calls: list[str] = []
    _stub_git_commands(monkeypatch)
    monkeypatch.setattr(
        _run_module,
        "discover_tool",
        lambda *_args, **_kwargs: _proc.ToolLookup(
            name="EnergyPlus", path=Path(sys.executable), searched=("fake",)
        ),
    )
    monkeypatch.setattr(
        _run_module,
        "_energyplus_provenance",
        lambda *_args, **_kwargs: _core.EngineProvenance(
            name="energyplus", version="EnergyPlus, Version 24.2.0"
        ),
    )

    def fake_energyplus(**kwargs: Any) -> _core.RunSample:
        calls.append("energyplus")
        return dataclasses.replace(
            _sample("energyplus", kwargs["repeat"], 1.0), order=kwargs["order"]
        )

    monkeypatch.setattr(_run_module, "_run_energyplus_sample", fake_energyplus)

    record = _run_module.run_benchmark(
        manifest=_core.load_manifest(manifest_path),
        fixture_id=fixture.id,
        mode="published_idf_replay",
        prepared_dir=prepared_dir,
        repeats=1,
        timeout_s=10.0,
        record_out=tmp_path / "record.json",
        scratch_root=tmp_path / "scratch",
    )

    assert calls == ["energyplus", "energyplus"]
    assert {sample.engine for sample in record.run_samples} == {"energyplus"}
    assert "hares" not in record.engines


# --- Prepared fixture, verifier and report boundary coverage ---------------

_IDF_WITH_DST = (
    "Version,\n  24.2;\n\nTimestep,\n  4;\n\n"
    "Building,\n  Building 1,\n  0,\n  Suburbs,\n  ,\n  ,\n  FullExterior,\n  ,\n  ;\n\n"
    "RunPeriod,\n  Run Period 1,\n  1,\n  1,\n  2001,\n  12,\n  31,\n  2001,\n"
    "  Monday,\n  No,\n  No,\n  No,\n  Yes,\n  Yes,\n  No;\n\n"
    "RunPeriodControl:DaylightSavingTime,\n  Mar 11,\n  Nov 4;\n\n"
    "Schedule:File,\n  lighting_interior,\n  Fractional,\n  in.schedules.csv,\n"
    "  5,\n  1,\n  8760,\n  Comma,\n  Yes,\n  15,\n  Yes;\n"
)

_IDF_WITH_CONTROLS_AND_DST = (
    "Version,\n  24.2;\n\nTimestep,\n  4;\n\n"
    "Building,\n  Building 1,\n  0,\n  Suburbs,\n  0.04,\n  0.4,\n  FullExterior,\n  40,\n  1;\n\n"
    "RunPeriod,\n  Run Period 1,\n  1,\n  1,\n  2001,\n  12,\n  31,\n  2001,\n"
    "  Monday,\n  No,\n  No,\n  No,\n  Yes,\n  Yes,\n  No;\n\n"
    "RunPeriodControl:DaylightSavingTime,\n  Mar 11,\n  Nov 4;\n\n"
    "Schedule:File,\n  lighting_interior,\n  Fractional,\n  in.schedules.csv,\n"
    "  5,\n  1,\n  8760,\n  Comma,\n  Yes,\n  15,\n  Yes;\n"
)


def test_matched_controls_remove_daylight_saving_control_object(tmp_path: Path) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    updated = _prepare_module._idf_with_benchmark_controls(_IDF_WITH_DST, fixture)

    assert "RunPeriodControl:DaylightSavingTime" not in updated


def test_matched_validation_rejects_active_daylight_saving_control_object(
    tmp_path: Path,
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    schedule = tmp_path / "in.schedules.csv"
    schedule.write_text(_SYNTHETIC_SCHEDULE_TEXT, encoding="utf-8")
    idf_path = tmp_path / "in.idf"
    idf_path.write_text(_IDF_WITH_CONTROLS_AND_DST, encoding="utf-8")

    with pytest.raises(_prepare_module.HarnessError, match="(?i)daylight"):
        _prepare_module._validate_idf_against_fixture(
            _IDF_WITH_CONTROLS_AND_DST,
            idf_path,
            fixture,
            work_dir=tmp_path,
            schedule_path=schedule,
            require_controls=True,
        )


def test_energyplus_verifier_fails_non_converged_warmup(tmp_path: Path) -> None:
    non_converged_eio = (
        "Environment:WarmupDays, 40\n"
        "! <Warmup Convergence Information>,Zone Name,Environment Type/Name,Average Warmup "
        "Temperature Difference {deltaC},Std Dev Warmup Temperature Difference {deltaC},Max "
        "Temperature Pass/Fail Convergence,Min Temperature Pass/Fail Convergence,Average "
        "Warmup Load Difference {W},Std Dev Warmup Load Difference {W},Heating Load Pass/Fail "
        "Convergence,Cooling Load Pass/Fail Convergence\n"
        " Warmup Convergence Information,attic - vented,RunPeriod: Run Period 1,"
        "0.5,0.1,Fail,Pass,0.09,0.01,Fail,Pass\n"
    )
    (tmp_path / "eplusout.end").write_text("EnergyPlus Completed Successfully\n", encoding="utf-8")
    (tmp_path / "eplusout.eio").write_text(non_converged_eio, encoding="utf-8")
    (tmp_path / "eplusout.err").write_text("   ** Warning ** notice\n", encoding="utf-8")

    error, extras = _run_module.verify_energyplus_output(tmp_path)

    assert error is not None
    assert "attic - vented" in error
    assert "max_temperature" in error
    assert "heating_load" in error
    assert extras.warmup_converged is False


def test_energyplus_verifier_reports_insufficient_warmup_cap(tmp_path: Path) -> None:
    (tmp_path / "eplusout.end").write_text("EnergyPlus Completed Successfully\n", encoding="utf-8")
    (tmp_path / "eplusout.eio").write_text(_VALID_EIO, encoding="utf-8")
    (tmp_path / "eplusout.err").write_text(
        "   ** Severe  ** CheckWarmupConvergence: User supplied maximum warmup days=30 "
        "is insufficient.\n"
        "   **   ~~~   ** Suggest setting maximum number of warmup days to at least 25.\n",
        encoding="utf-8",
    )

    error, extras = _run_module.verify_energyplus_output(tmp_path)

    assert error is not None
    assert "maximum warm-up days cap 30 is insufficient" in error
    assert extras.warmup_converged is False


def test_hares_verifier_fails_non_converged_warmup(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    prepared_dir, _, _ = _prepare_matched(tmp_path, fixture, monkeypatch)
    prepared = _run_module.load_prepared(prepared_dir)

    def non_converged(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        output_json = Path(command[command.index("--output-json") + 1])
        output_json.write_text(
            json.dumps(
                {
                    "phase_timings_s": {
                        "construct": 1.0,
                        "initialize": 0.5,
                        "simulate": 2.0,
                        "report_table": 0.25,
                        "total": 3.75,
                    },
                    "warmup_days": 40,
                    "warmup_converged": False,
                    "warmup_outcome": "max_days_reached",
                    "output_mode": "annual_and_timestep",
                    "report_verbosity": 4,
                    "report_columns": [
                        "Time",
                        "Total Electric Power (kW)",
                        "Total Gas Power (therms/hour)",
                        "Outdoor Dry Bulb (C)",
                        "Temperature - Indoor (C)",
                        "HVAC Heating Delivered (W)",
                        "HVAC Cooling Delivered (W)",
                    ],
                    "vm_hwm_kib": 32768,
                    "output_bytes": 4096,
                }
            ),
            encoding="utf-8",
        )
        return _proc.ProcessMeasurement(
            wall_s=4.0,
            cpu_user_s=2.0,
            cpu_sys_s=1.0,
            cpu_total_s=3.0,
            peak_rss_mib=128.0,
            peak_rss_source="wait4_ru_maxrss_kib",
            exit_code=0,
            timed_out=False,
            error=None,
            stdout="",
            stderr="",
        )

    monkeypatch.setattr(_run_module, "run_measured_process", non_converged)
    sample = _run_module._run_hares_sample(
        fixture=fixture,
        prepared=prepared,
        prepared_dir=prepared_dir,
        python_executable=Path(sys.executable),
        repeat=1,
        order=0,
        timeout_s=10.0,
        scratch_root=tmp_path / "scratch",
    )

    assert sample.status == "failed"
    assert sample.warmup_converged is False
    assert sample.error is not None and "warm" in sample.error.lower()
    assert "max_days_reached" in sample.error


def test_markdown_report_states_when_annual_output_comparison_not_computed(
    tmp_path: Path,
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    hashes = {
        key: _GIT_SHA for key in ("hpxml", "schedule", "weather_source", "weather_epw", "idf")
    }
    record = _core.build_benchmark_record(
        generated_utc="2026-01-01T00:00:00Z",
        harness_git_commit="abc123",
        harness_dirty=False,
        host=_host(),
        engines={"hares": _core.EngineProvenance(name="hares", version="0.1.0")},
        fixture=fixture,
        mode="matched_hpxml",
        prepared_hashes=hashes,
        run_samples=[_sample("hares", 1, 10.0)],
        output_comparisons=(),
    )

    markdown = _core.render_markdown_report(record)

    assert "Output comparison" in markdown
    assert "not yet computed" in markdown.lower() or "not computed" in markdown.lower()


def test_load_prepared_rejects_null_idf_hash(tmp_path: Path) -> None:
    _, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    metadata_path = prepared_dir / "prepared.json"
    metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
    metadata["hashes"]["idf"] = None
    metadata_path.write_text(json.dumps(metadata), encoding="utf-8")

    with pytest.raises(_bench.HarnessError, match="hashes\\.idf"):
        _run_module.load_prepared(prepared_dir)


def test_run_rejects_manifest_site_change_after_prepare(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    original_data = _manifest_data(files)
    original_manifest = _core.load_manifest(_write_manifest(tmp_path, original_data))
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(
        original_manifest.fixture("synthetic_fixture"),
        "published_idf_replay",
        prepared_dir,
    )
    changed_data = _manifest_data(files)
    changed_data["fixtures"][0]["site"]["elevation_m"] = 999.0
    (tmp_path / "changed").mkdir()
    changed_manifest = _core.load_manifest(_write_manifest(tmp_path / "changed", changed_data))

    with pytest.raises(
        _bench.HarnessError, match=r"do(?:es)? not match(?: the)?(?: fixture)? manifest"
    ):
        _run_module.run_benchmark(
            manifest=changed_manifest,
            fixture_id="synthetic_fixture",
            mode="published_idf_replay",
            prepared_dir=prepared_dir,
            engines=["energyplus"],
            repeats=1,
            timeout_s=10.0,
            record_out=tmp_path / "record.json",
            energyplus=tmp_path / "missing-energyplus",
            scratch_root=tmp_path / "scratch",
        )


@pytest.mark.parametrize(
    "reported_version",
    [
        "EnergyPlus, Version 25.2.0-deadbeef",
        "EnergyPlus, Version 24.2.01-deadbeef",
    ],
    ids=["different-release", "longer-numeric-suffix"],
)
def test_energyplus_provenance_rejects_mismatched_version(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, reported_version: str
) -> None:
    _, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    prepared = _run_module.load_prepared(prepared_dir)
    fake_exe = tmp_path / "energyplus"
    fake_exe.write_text("#!/bin/sh\n", encoding="utf-8")
    fake_exe.chmod(0o755)
    monkeypatch.setattr(
        _run_module,
        "read_tool_version",
        lambda *_args, **_kwargs: reported_version,
    )

    with pytest.raises(_bench.HarnessError, match="24\\.2\\.0"):
        _run_module._energyplus_provenance(fake_exe, fixture, prepared)


@pytest.mark.parametrize(
    ("reported_openstudio", "reported_hpxml", "pattern"),
    [
        ("3.9.10\n", "OpenStudio-HPXML 1.9.1\n", "OpenStudio version"),
        ("3.9.01\n", "OpenStudio-HPXML 1.9.1\n", "OpenStudio version"),
        ("3.9.0\n", "OpenStudio-HPXML 1.9.10\n", "OpenStudio-HPXML version"),
    ],
    ids=[
        "openstudio-different-release",
        "openstudio-longer-patch",
        "hpxml-longer-patch",
    ],
)
def test_matched_prepare_rejects_superset_tool_versions(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    reported_openstudio: str,
    reported_hpxml: str,
    pattern: str,
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)

    def fake_versions(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        args = list(command[1:])
        if args == ["--version"]:
            return _matched_measurement(stdout=reported_openstudio)
        if args and args[-1] == "--version":
            return _matched_measurement(stdout=reported_hpxml)
        raise AssertionError("version pin mismatch must fail before generation")

    monkeypatch.setattr(_prepare_module, "run_measured_process", fake_versions)

    with pytest.raises(_bench.HarnessError, match=pattern):
        _prepare_module._prepare_matched_idf(
            fixture,
            tmp_path / "work",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
            timeout_s=10.0,
        )


def test_run_energyplus_sample_retains_err_diagnostics_before_cleanup(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    prepared = _run_module.load_prepared(prepared_dir)
    scratch_root = tmp_path / "scratch"

    def fail_with_err(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        output_dir = Path(command[command.index("-d") + 1])
        (output_dir / "eplusout.err").write_text(
            "   ** Severe  ** Missing schedule column in eplusout.err\n",
            encoding="utf-8",
        )
        return _proc.ProcessMeasurement(
            wall_s=0.5,
            cpu_user_s=0.2,
            cpu_sys_s=0.1,
            cpu_total_s=0.3,
            peak_rss_mib=16.0,
            peak_rss_source="wait4_ru_maxrss_kib",
            exit_code=1,
            timed_out=False,
            error="process exited with status 1",
            stdout="",
            stderr="EnergyPlus Terminated--Error(s) Detected.\n",
        )

    monkeypatch.setattr(_run_module, "run_measured_process", fail_with_err)

    sample = _run_module._run_energyplus_sample(
        fixture=fixture,
        prepared=prepared,
        prepared_dir=prepared_dir,
        executable=Path(sys.executable),
        repeat=1,
        order=0,
        timeout_s=10.0,
        scratch_root=scratch_root,
    )

    assert sample.status == "failed"
    assert sample.error is not None and "Missing schedule column" in sample.error
    assert scratch_root.is_dir() and not any(scratch_root.iterdir())


def test_collect_host_provenance_returns_none_when_host_facts_unavailable(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    def fail_oserror(*_args: Any, **_kwargs: Any) -> Any:
        raise OSError("unavailable")

    monkeypatch.setattr(_provenance_module, "_read_optional_text", lambda _path: None)
    monkeypatch.setattr(_provenance_module.os, "getloadavg", fail_oserror)
    monkeypatch.setattr(_provenance_module.shutil, "disk_usage", fail_oserror)

    host = _core.collect_host_provenance(tmp_path)

    assert host.memory_gib is None
    assert host.free_disk_gib is None
    assert host.load_avg_start is None
    assert host.load_avg_end is None


def test_collect_host_provenance_ignores_empty_proc_cpu_model(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    def fake_read(path: Path) -> str | None:
        if path == Path("/proc/cpuinfo"):
            return "processor\t: 0\nmodel name\t: \n"
        return None

    monkeypatch.setattr(_provenance_module, "_read_optional_text", fake_read)
    monkeypatch.setattr(_provenance_module.platform, "processor", lambda: "")

    host = _core.collect_host_provenance(tmp_path)
    record = dataclasses.replace(_record(tmp_path), host=host)

    assert host.cpu_model == "unknown"
    _core.validate_record_dict(record.to_dict())


@pytest.mark.parametrize(
    "mutate",
    [
        lambda data: data.__setitem__("harness_dirty", "yes"),
        lambda data: data["run_samples"][0].__setitem__("wall_s", float("inf")),
        lambda data: data["fixture"].__setitem__("duration_days", True),
        lambda data: data["run_samples"][0].__setitem__("repeat", True),
        lambda data: data["run_samples"][0].__setitem__("wall_s", True),
        lambda data: data["host"].__setitem__("memory_gib", True),
    ],
    ids=[
        "harness-dirty-string",
        "non-finite-wall-s",
        "boolean-duration-days",
        "boolean-repeat",
        "boolean-wall-s",
        "boolean-memory-gib",
    ],
)
def test_validate_record_dict_rejects_invalid_types_and_non_finite_numbers(
    tmp_path: Path, mutate: Any
) -> None:
    data = _record(tmp_path).to_dict()
    mutate(data)

    with pytest.raises(_core.RecordValidationError):
        _core.validate_record_dict(data)


def test_load_record_converts_numeric_overflow_to_record_validation_error(
    tmp_path: Path,
) -> None:
    data: dict[str, Any] = _record(tmp_path).to_dict()
    data["run_samples"][0]["wall_s"] = 10**400
    path = tmp_path / "overflow.json"
    path.write_text(json.dumps(data), encoding="utf-8")

    with pytest.raises(_core.RecordValidationError, match="wall_s"):
        _core.load_record(path)


def test_markdown_report_includes_ratios_normalized_metrics_harness_and_errors(
    tmp_path: Path,
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    hashes = {
        key: _GIT_SHA for key in ("hpxml", "schedule", "weather_source", "weather_epw", "idf")
    }
    failed_sample = dataclasses.replace(
        _sample("hares", 2, 1.0, status="failed"),
        error="line one | piped\nline two",
    )
    record = _core.build_benchmark_record(
        generated_utc="2026-01-01T00:00:00Z",
        harness_git_commit="abc123",
        harness_dirty=True,
        host=_host(),
        engines={
            "hares": _core.EngineProvenance(name="hares", version="0.1.0"),
            "energyplus": _core.EngineProvenance(name="energyplus", version="24.2.0"),
        },
        fixture=fixture,
        mode="matched_hpxml",
        prepared_hashes=hashes,
        run_samples=[
            _sample("hares", 1, 2.5, 2.5, 512.0),
            _sample("energyplus", 1, 10.0, 10.0, 1024.0, order=1),
            failed_sample,
        ],
        effective_cores=4.0,
    )

    markdown = _core.render_markdown_report(record)

    assert "abc123" in markdown
    assert "Harness dirty: true" in markdown
    assert "line one \\| piped line two" in markdown
    assert "Effective cores" in markdown
    assert "173.6" in markdown
    assert "0.25" in markdown
    assert "500.0" in markdown
    assert "homes are independent" in markdown


def test_schedule_file_blank_minutes_rejected_for_subhourly_fixture(tmp_path: Path) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    schedule = tmp_path / "in.schedules.csv"
    schedule.write_text(_SYNTHETIC_SCHEDULE_TEXT, encoding="utf-8")
    idf = (
        "Version,\n  24.2;\n\nTimestep,\n  4;\n\n"
        "Building,\n  Building 1,\n  0,\n  Suburbs,\n  ,\n  ,\n  FullExterior,\n  ,\n  ;\n\n"
        "RunPeriod,\n  Run Period 1,\n  1,\n  1,\n  2001,\n  12,\n  31,\n  2001,\n"
        "  Monday,\n  No,\n  No,\n  No,\n  Yes,\n  Yes,\n  No;\n\n"
        "Schedule:File,\n  lighting_interior,\n  Fractional,\n  in.schedules.csv,\n"
        "  5,\n  1,\n  8760,\n  Comma,\n  Yes,\n  ,\n  No;\n"
    )
    idf_path = tmp_path / "in.idf"
    idf_path.write_text(idf, encoding="utf-8")
    updated = _prepare_module._idf_with_benchmark_controls(idf, fixture)

    with pytest.raises(_prepare_module.HarnessError, match="minutes per item"):
        _prepare_module._validate_idf_against_fixture(
            updated,
            idf_path,
            fixture,
            work_dir=tmp_path,
            schedule_path=schedule,
            require_controls=True,
        )


def test_normalize_hpxml_adds_missing_schedule_path_under_building_summary(
    tmp_path: Path,
) -> None:
    source = tmp_path / "source.xml"
    source.write_text(
        "<?xml version='1.0'?>"
        "<HPXML xmlns='http://hpxmlonline.com/2019/10' schemaVersion='4.0'>"
        "<SoftwareInfo><extension><SimulationControl>"
        "<Timestep>60</Timestep><BeginMonth>1</BeginMonth><BeginDayOfMonth>1</BeginDayOfMonth>"
        "<EndMonth>12</EndMonth><EndDayOfMonth>31</EndDayOfMonth>"
        "<CalendarYear>2001</CalendarYear></SimulationControl>"
        "</extension></SoftwareInfo>"
        "<Building><BuildingDetails><BuildingSummary>"
        "<extension/></BuildingSummary></BuildingDetails></Building>"
        "<ClimateandRiskZones><WeatherStation><extension/></WeatherStation>"
        "</ClimateandRiskZones></HPXML>",
        encoding="utf-8",
    )
    destination = tmp_path / "normalized.xml"

    _prepare_module._normalize_hpxml(
        source,
        destination,
        schedule_filename="in.schedules.csv",
        weather_filename="weather.epw",
        start_time="2001-01-01T00:00:00-05:00",
        duration_days=365,
        time_res_s=900,
    )

    root = ET.parse(destination).getroot()
    namespace = {"h": "http://hpxmlonline.com/2019/10"}
    schedule_path = root.find(
        "h:Building/h:BuildingDetails/h:BuildingSummary/h:extension/h:SchedulesFilePath",
        namespace,
    )
    assert schedule_path is not None and schedule_path.text == "in.schedules.csv"


@pytest.mark.parametrize(
    "bad_start_time",
    [
        "2001-01-01T12:00:00-05:00",
        "2001-01-01T00:00:00-06:00",
    ],
    ids=["non-midnight", "mismatched-utc-offset"],
)
def test_manifest_rejects_non_midnight_or_mismatched_offset_start_time(
    tmp_path: Path, bad_start_time: str
) -> None:
    files = _fixture_files(tmp_path)
    data = _manifest_data(files)
    data["fixtures"][0]["start_time"] = bad_start_time
    manifest_path = _write_manifest(tmp_path, data)

    with pytest.raises(_core.ManifestError, match="start_time"):
        _core.load_manifest(manifest_path)


def test_run_creates_scratch_root_before_probing_host_provenance(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    manifest_path, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    probed: list[tuple[Path | None, bool]] = []
    _stub_git_commands(monkeypatch)
    monkeypatch.setattr(
        _run_module,
        "discover_tool",
        lambda *_args, **_kwargs: _proc.ToolLookup(
            name="EnergyPlus", path=Path(sys.executable), searched=("fake",)
        ),
    )
    monkeypatch.setattr(
        _run_module,
        "_energyplus_provenance",
        lambda *_args, **_kwargs: _core.EngineProvenance(
            name="energyplus", version="EnergyPlus, Version 24.2.0"
        ),
    )
    monkeypatch.setattr(
        _run_module,
        "_run_energyplus_sample",
        lambda **kwargs: dataclasses.replace(
            _sample("energyplus", kwargs["repeat"], 1.0), order=kwargs["order"]
        ),
    )

    def record_probe(path: Path | None = None) -> _core.HostProvenance:
        probed.append((path, path is not None and path.is_dir()))
        return _host()

    monkeypatch.setattr(_run_module, "collect_host_provenance", record_probe)
    scratch_root = tmp_path / "new-scratch"

    _run_module.run_benchmark(
        manifest=_core.load_manifest(manifest_path),
        fixture_id=fixture.id,
        mode="published_idf_replay",
        prepared_dir=prepared_dir,
        repeats=1,
        timeout_s=10.0,
        record_out=tmp_path / "record.json",
        scratch_root=scratch_root,
    )

    assert probed[0] == (scratch_root.resolve(), True)


def test_normalize_hpxml_restores_schedule_path_under_building_summary(
    tmp_path: Path,
) -> None:
    source = tmp_path / "source.xml"
    source.write_text(
        "<?xml version='1.0'?>"
        "<HPXML xmlns='http://hpxmlonline.com/2019/10' schemaVersion='4.0'>"
        "<SoftwareInfo><extension><SimulationControl>"
        "<Timestep>60</Timestep><BeginMonth>1</BeginMonth><BeginDayOfMonth>1</BeginDayOfMonth>"
        "<EndMonth>12</EndMonth><EndDayOfMonth>31</EndDayOfMonth>"
        "<CalendarYear>2001</CalendarYear></SimulationControl>"
        "<SchedulesFilePath>/old/schedules.csv</SchedulesFilePath>"
        "</extension></SoftwareInfo>"
        "<Building><BuildingDetails><BuildingSummary>"
        "<extension/></BuildingSummary></BuildingDetails></Building>"
        "<ClimateandRiskZones><WeatherStation><extension/></WeatherStation>"
        "</ClimateandRiskZones></HPXML>",
        encoding="utf-8",
    )
    destination = tmp_path / "normalized.xml"

    _prepare_module._normalize_hpxml(
        source,
        destination,
        schedule_filename="in.schedules.csv",
        weather_filename="weather.epw",
        start_time="2001-01-01T00:00:00-05:00",
        duration_days=365,
        time_res_s=900,
    )

    root = ET.parse(destination).getroot()
    namespace = {"h": "http://hpxmlonline.com/2019/10"}
    schedule_path = root.find(
        "h:Building/h:BuildingDetails/h:BuildingSummary/h:extension/h:SchedulesFilePath",
        namespace,
    )
    assert schedule_path is not None and schedule_path.text == "in.schedules.csv"


def test_normalize_hpxml_disables_dst_observed_for_matched_mode(tmp_path: Path) -> None:
    source = tmp_path / "source.xml"
    source.write_text(
        "<?xml version='1.0'?>"
        "<HPXML xmlns='http://hpxmlonline.com/2019/10' schemaVersion='4.0'>"
        "<SoftwareInfo><extension><SimulationControl>"
        "<Timestep>60</Timestep><BeginMonth>1</BeginMonth><BeginDayOfMonth>1</BeginDayOfMonth>"
        "<EndMonth>12</EndMonth><EndDayOfMonth>31</EndDayOfMonth>"
        "<CalendarYear>2001</CalendarYear></SimulationControl>"
        "</extension></SoftwareInfo>"
        "<Building><BuildingDetails><BuildingSummary>"
        "<extension><DSTObserved>true</DSTObserved></extension>"
        "</BuildingSummary></BuildingDetails></Building>"
        "<ClimateandRiskZones><WeatherStation><extension/></WeatherStation>"
        "</ClimateandRiskZones></HPXML>",
        encoding="utf-8",
    )
    destination = tmp_path / "normalized.xml"

    _prepare_module._normalize_hpxml(
        source,
        destination,
        schedule_filename="in.schedules.csv",
        weather_filename="weather.epw",
        start_time="2001-01-01T00:00:00-05:00",
        duration_days=365,
        time_res_s=900,
        disable_dst=True,
    )

    normalized = destination.read_text(encoding="utf-8")
    assert "<DSTObserved>false</DSTObserved>" in normalized
    assert "true</DSTObserved>" not in normalized


def test_run_rejects_manifest_source_pin_change_after_prepare(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    original_data = _manifest_data(files)
    original_manifest = _core.load_manifest(_write_manifest(tmp_path, original_data))
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(
        original_manifest.fixture("synthetic_fixture"),
        "published_idf_replay",
        prepared_dir,
    )
    changed_data = _manifest_data(files)
    changed_data["fixtures"][0]["files"]["schedule"]["sha256"] = "0" * 64
    (tmp_path / "changed").mkdir()
    changed_manifest = _core.load_manifest(_write_manifest(tmp_path / "changed", changed_data))

    with pytest.raises(
        _bench.HarnessError,
        match=r"do(?:es)? not match(?: the)?(?: fixture)? manifest.*source_hashes",
    ):
        _run_module.run_benchmark(
            manifest=changed_manifest,
            fixture_id="synthetic_fixture",
            mode="published_idf_replay",
            prepared_dir=prepared_dir,
            engines=["energyplus"],
            repeats=1,
            timeout_s=10.0,
            record_out=tmp_path / "record.json",
            energyplus=tmp_path / "missing-energyplus",
            scratch_root=tmp_path / "scratch",
        )


def test_load_prepared_rejects_tampered_idf_hash(tmp_path: Path) -> None:
    _, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    (prepared_dir / "in.idf").write_text(
        _SCHEDULE_IDF + "\n! tampered after prepare\n", encoding="utf-8"
    )

    with pytest.raises(_bench.HarnessError, match="no longer matches prepared.json hash"):
        _run_module.load_prepared(prepared_dir)


def test_record_with_unavailable_host_facts_round_trips_and_renders(tmp_path: Path) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    hashes = {
        key: _GIT_SHA for key in ("hpxml", "schedule", "weather_source", "weather_epw", "idf")
    }
    host = dataclasses.replace(
        _host(),
        logical_cpus=None,
        memory_gib=None,
        free_disk_gib=None,
        load_avg_start=None,
        load_avg_end=None,
    )
    record = _core.build_benchmark_record(
        generated_utc="2026-01-01T00:00:00Z",
        harness_git_commit="abc123",
        harness_dirty=False,
        host=host,
        engines={"hares": _core.EngineProvenance(name="hares", version="0.1.0")},
        fixture=fixture,
        mode="matched_hpxml",
        prepared_hashes=hashes,
        run_samples=[_sample("hares", 1, 10.0)],
    )

    _core.validate_record_dict(record.to_dict())
    path = tmp_path / "record.json"
    _core.write_json_atomic(path, record.to_dict())
    loaded = _core.load_record(path)

    assert loaded.host.logical_cpus is None
    assert loaded.host.memory_gib is None
    assert loaded.host.free_disk_gib is None
    assert loaded.host.load_avg_start is None
    assert loaded.host.load_avg_end is None
    markdown = _core.render_markdown_report(loaded)
    assert "unavailable logical CPUs" in markdown
    assert "- GiB RAM" in markdown


@pytest.mark.parametrize(
    "mutate",
    [
        lambda data: data.__setitem__("harness_git_commit", ""),
        lambda data: data["host"].__setitem__("memory_gib", float("nan")),
        lambda data: data["fixture"].__setitem__("duration_days", 365.0),
        lambda data: data["run_samples"][0].__setitem__("engine", "unknown"),
        lambda data: data["run_samples"][0].__setitem__("fixture", "other"),
        lambda data: data["run_samples"][0].__setitem__("wall_s", float("nan")),
        lambda data: data["paired_summary"][0].__setitem__("n", 2),
        lambda data: data["paired_summary"][0].__setitem__("failed_samples", 1),
        lambda data: data["paired_summary"][0].__setitem__("fixture", "other"),
        lambda data: data.__setitem__("paired_summary", []),
        lambda data: data["output_comparison"][0].__setitem__("fixture", "other"),
        lambda data: data["run_samples"][0].__setitem__("warmup_converged", False),
        lambda data: data["run_samples"][0].__setitem__("error", "unexpected"),
        lambda data: data["run_samples"][0].update(status="failed", error=None),
        lambda data: data["paired_summary"][0].__setitem__("median_wall_s", 999.0),
        lambda data: data["paired_summary"][0].__setitem__("mad_wall_s", 123.0),
    ],
    ids=[
        "empty-harness-commit",
        "nan-host-memory",
        "float-as-int",
        "unknown-sample-engine",
        "mismatched-sample-fixture",
        "nan-sample-wall",
        "summary-n-mismatch",
        "summary-failed-mismatch",
        "mismatched-summary-fixture",
        "missing-sample-summary",
        "mismatched-comparison-fixture",
        "ok-sample-nonconverged-warmup",
        "ok-sample-with-error",
        "failed-sample-without-error",
        "summary-median-wall-mismatch",
        "summary-mad-wall-mismatch",
    ],
)
def test_validate_record_dict_rejects_inconsistent_fields(
    tmp_path: Path, mutate: Any
) -> None:
    data = _record(tmp_path).to_dict()
    mutate(data)

    with pytest.raises(_core.RecordValidationError):
        _core.validate_record_dict(data)


def test_report_cli_rejects_overflow_record_with_validation_error(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    data: dict[str, Any] = _record(tmp_path).to_dict()
    data["run_samples"][0]["wall_s"] = 10**400
    path = tmp_path / "overflow.json"
    path.write_text(json.dumps(data), encoding="utf-8")

    exit_code = _bench.main(["report", "--record", str(path)])

    assert exit_code == 1
    assert "record" in capsys.readouterr().err


@pytest.mark.parametrize(
    ("mutate", "pattern"),
    [
        (
            lambda data: data["paired_summary"][0].__setitem__("median_wall_s", 999.0),
            "median_wall_s",
        ),
        (
            lambda data: data["paired_summary"][0].__setitem__("mad_wall_s", 123.0),
            "mad_wall_s",
        ),
        (
            lambda data: data["paired_summary"][0].__setitem__("min_cpu_s", 0.0),
            "min_cpu_s",
        ),
        (
            lambda data: data["paired_summary"][0].__setitem__(
                "cpu_hours_per_million_home_years", 1.0
            ),
            "cpu_hours_per_million_home_years",
        ),
        (
            lambda data: data["paired_summary"][0].__setitem__(
                "wall_hours_per_million_at_effective_cores", 1.0
            ),
            "wall_hours_per_million_at_effective_cores",
        ),
        (
            lambda data: data["paired_summary"][0].__setitem__(
                "memory_gib_per_1000_live_homes", 1.0
            ),
            "memory_gib_per_1000_live_homes",
        ),
        (
            lambda data: data["paired_summary"][0].__setitem__(
                "paired_wall_ratio_hares_over_eplus", 7.0
            ),
            "paired_wall_ratio_hares_over_eplus",
        ),
        (
            lambda data: data["paired_summary"][0].__setitem__(
                "paired_cpu_ratio_hares_over_eplus", 7.0
            ),
            "paired_cpu_ratio_hares_over_eplus",
        ),
    ],
    ids=[
        "median-wall",
        "mad-wall",
        "min-cpu",
        "cpu-hours-normalized",
        "wall-hours-normalized",
        "memory-normalized",
        "paired-wall-ratio",
        "paired-cpu-ratio",
    ],
)
def test_validate_record_dict_rejects_tampered_summary_statistics(
    tmp_path: Path, mutate: Any, pattern: str
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    hashes = {
        key: _GIT_SHA for key in ("hpxml", "schedule", "weather_source", "weather_epw", "idf")
    }
    record = _core.build_benchmark_record(
        generated_utc="2026-01-01T00:00:00Z",
        harness_git_commit="abc123",
        harness_dirty=False,
        host=_host(),
        engines={
            "hares": _core.EngineProvenance(name="hares", version="0.1.0"),
            "energyplus": _core.EngineProvenance(name="energyplus", version="24.2.0"),
        },
        fixture=fixture,
        mode="matched_hpxml",
        prepared_hashes=hashes,
        run_samples=[
            _sample("hares", 1, 10.0, 20.0, 1024.0),
            _sample("energyplus", 1, 5.0, 10.0, 512.0, order=1),
        ],
        effective_cores=4.0,
    )
    data = record.to_dict()
    mutate(data)

    with pytest.raises(_core.RecordValidationError, match=pattern):
        _core.validate_record_dict(data)


def test_prepare_rejects_schedule_file_minutes_that_disagree_with_timestep(
    tmp_path: Path,
) -> None:
    files = _fixture_files(tmp_path)
    files["idf"].write_text(
        _SCHEDULE_IDF.replace("  15,\n  Yes;", "  10,\n  Yes;"),
        encoding="utf-8",
    )
    manifest_path = _write_manifest(tmp_path, _manifest_data(files))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")

    with pytest.raises(_bench.HarnessError, match="minutes per item"):
        _bench.prepare_fixture(fixture, "published_idf_replay", tmp_path / "prepared")


_CONVERGENCE_HEADER = _VALID_EIO.splitlines()[1]
_MULTI_ENVIRONMENT_EIO = (
    "\n".join(
        [
            "Environment,Winter Design Day,SizingPeriod:DesignDay,"
            "01/21,01/21,WinterDesignDay,1",
            "Environment:WarmupDays,  6",
            _CONVERGENCE_HEADER,
            " Warmup Convergence Information,conditioned space,"
            "SizingPeriod: Winter Design Day,0.9,0.1,Fail,Pass,0.09,0.01,Fail,Pass",
            "Environment,Run Period 1,WeatherFileRunPeriod,"
            "01/01/2001,12/31/2001,Monday,365",
            "Environment:WarmupDays, 12",
            " Warmup Convergence Information,conditioned space,"
            "RunPeriod: Run Period 1,0.1,0.02,Pass,Pass,0.01,0.002,Pass,Pass",
        ]
    )
    + "\n"
)


def _write_fake_energyplus(tmp_path: Path, *, fail: bool, log_path: Path) -> Path:
    # The offline test guard allows spawning Python-named interpreters only.
    script = tmp_path / ("python-fake-energyplus-fail" if fail else "python-fake-energyplus-ok")
    if fail:
        behavior = (
            "(out / 'eplusout.err').write_text(\n"
            "    '   ** Severe  ** Missing schedule column in fake run\\n', encoding='utf-8'\n"
            ")\n"
            "print('EnergyPlus Terminated--Error(s) Detected.', file=sys.stderr)\n"
            "raise SystemExit(1)\n"
        )
    else:
        behavior = (
            "(out / 'eplusout.end').write_text("
            "'EnergyPlus Completed Successfully\\n', encoding='utf-8')\n"
            f"(out / 'eplusout.eio').write_text({_MULTI_ENVIRONMENT_EIO!r}, encoding='utf-8')\n"
            "(out / 'eplusout.err').write_text("
            "'   ** Warning ** model notice\\n', encoding='utf-8')\n"
            "raise SystemExit(0)\n"
        )
    script.write_text(
        "#!/usr/bin/env python3\n"
        "import json\n"
        "import sys\n"
        "from pathlib import Path\n"
        "args = sys.argv[1:]\n"
        "if args == ['-v']:\n"
        "    print('EnergyPlus, Version 24.2.0-deadbeef')\n"
        "    raise SystemExit(0)\n"
        f"log_path = Path({str(log_path)!r})\n"
        "out = Path(args[args.index('-d') + 1])\n"
        "with log_path.open('a', encoding='utf-8') as handle:\n"
        "    handle.write(json.dumps({'argv': args, 'cwd': str(Path.cwd()), "
        "'out_exists': out.is_dir()}) + '\\n')\n"
        "out.mkdir(parents=True, exist_ok=True)\n" + behavior,
        encoding="utf-8",
    )
    script.chmod(0o755)
    return script


def test_cli_run_with_fake_energyplus_executes_boundary_and_cleans_scratch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    manifest_path, fixture = _make_fixture(tmp_path)
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)
    _stub_git_commands(monkeypatch)
    log_path = tmp_path / "energyplus-calls.jsonl"
    ok_executable = _write_fake_energyplus(tmp_path, fail=False, log_path=log_path)
    scratch_root = tmp_path / "scratch-ok"
    record_path = tmp_path / "record-ok.json"

    exit_code = _bench.main(
        [
            "run",
            "--manifest",
            str(manifest_path),
            "--fixture",
            fixture.id,
            "--mode",
            "published_idf_replay",
            "--prepared-dir",
            str(prepared_dir),
            "--engines",
            "energyplus",
            "--repeats",
            "1",
            "--record-out",
            str(record_path),
            "--energyplus",
            str(ok_executable),
            "--scratch-root",
            str(scratch_root),
        ]
    )

    assert exit_code == 0
    record = _core.load_record(record_path)
    assert [sample.status for sample in record.run_samples] == ["ok"]
    sample = record.run_samples[0]
    assert sample.warmup_days == 12
    assert sample.warmup_converged is True
    assert sample.output_bytes is not None and sample.output_bytes > 0
    calls = [
        json.loads(line)
        for line in log_path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    assert len(calls) == 2  # untimed warm-up run plus one timed repeat
    for call in calls:
        assert call["cwd"] == str(prepared_dir.resolve())
        assert call["out_exists"] is True
        assert call["argv"][:2] == ["-w", str(prepared_dir / "weather.epw")]
        assert "-j" in call["argv"]
        assert call["argv"][-1] == str(prepared_dir / "in.idf")
    assert scratch_root.is_dir() and not any(scratch_root.iterdir())

    fail_executable = _write_fake_energyplus(tmp_path, fail=True, log_path=log_path)
    fail_scratch = tmp_path / "scratch-fail"
    fail_record_path = tmp_path / "record-fail.json"
    exit_code = _bench.main(
        [
            "run",
            "--manifest",
            str(manifest_path),
            "--fixture",
            fixture.id,
            "--mode",
            "published_idf_replay",
            "--prepared-dir",
            str(prepared_dir),
            "--engines",
            "energyplus",
            "--repeats",
            "1",
            "--record-out",
            str(fail_record_path),
            "--energyplus",
            str(fail_executable),
            "--scratch-root",
            str(fail_scratch),
        ]
    )

    assert exit_code == 0
    failed_record = _core.load_record(fail_record_path)
    failed_sample = failed_record.run_samples[0]
    assert failed_sample.status == "failed"
    assert failed_sample.error is not None
    assert "Missing schedule column" in failed_sample.error
    assert fail_scratch.is_dir() and not any(fail_scratch.iterdir())
    capsys.readouterr()


def test_warmup_cli_renders_run_period_and_sizing_evidence(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    eio = tmp_path / "eplusout.eio"
    err = tmp_path / "eplusout.err"
    eio.write_text(_MULTI_ENVIRONMENT_EIO, encoding="utf-8")
    err.write_text("   ** Warning ** nothing relevant\n", encoding="utf-8")

    assert _bench.main(["warmup", "--eio", str(eio), "--err", str(err)]) == 0
    output = capsys.readouterr().out
    assert "run-period environment: RunPeriod: Run Period 1" in output
    assert "warmup days: 12" in output
    assert "converged: true" in output
    assert "sizing-period warm-up" in output
    assert "SizingPeriod: Winter Design Day" in output


_RESSTOCK_HEADER: tuple[str, ...] = (
    "occupants",
    "plug_loads_other",
    "plug_loads_tv",
    "ceiling_fan",
    "lighting_interior",
    "lighting_garage",
    "hot_water_dishwasher",
    "dishwasher",
    "hot_water_clothes_washer",
    "clothes_washer",
    "clothes_dryer",
    "cooking_range",
    "hot_water_fixtures",
    "Vacancy",
    "Power Outage",
    "No Space Heating",
    "No Space Cooling",
)
_NZERTF_HEADER: tuple[str, ...] = (
    "occupants",
    "lighting_interior",
    "cooking_range",
    "dishwasher",
    "clothes_washer",
    "clothes_dryer",
    "plug_loads_other",
    "plug_loads_tv",
    "hot_water_dishwasher",
    "hot_water_clothes_washer",
    "hot_water_fixtures",
    "Vacancy",
    "Power Outage",
)
_UNSUPPORTED_V191_COLUMNS: frozenset[str] = frozenset(
    {"Vacancy", "Power Outage", "No Space Heating", "No Space Cooling"}
)


def _write_annual_schedule_csv(
    path: Path,
    header: Sequence[str],
    *,
    active_ranges: dict[str, tuple[int, int]] | None = None,
) -> None:
    ranges = active_ranges or {}
    base_row = ["0" if col in _UNSUPPORTED_V191_COLUMNS else "0.5" for col in header]
    col_indices = {col: header.index(col) for col in ranges}
    lines = [",".join(header)]
    default_line = ",".join(base_row)
    for row_index in range(35_040):
        active = [
            col for col, (start, end) in ranges.items() if start <= row_index < end
        ]
        if not active:
            lines.append(default_line)
            continue
        row = list(base_row)
        for col in active:
            row[col_indices[col]] = "1"
        lines.append(",".join(row))
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def _write_hpxml_with_unavailable_periods(
    path: Path,
    periods: Sequence[tuple[str, int, int, int, int, int, int]],
) -> None:
    periods_xml = ""
    if periods:
        blocks = [
            "<UnavailablePeriod>"
            f"<ColumnName>{name}</ColumnName>"
            f"<BeginMonth>{bm}</BeginMonth>"
            f"<BeginDayOfMonth>{bd}</BeginDayOfMonth>"
            f"<BeginHourOfDay>{bh}</BeginHourOfDay>"
            f"<EndMonth>{em}</EndMonth>"
            f"<EndDayOfMonth>{ed}</EndDayOfMonth>"
            f"<EndHourOfDay>{eh}</EndHourOfDay>"
            "<NaturalVentilation>regular schedule</NaturalVentilation>"
            "</UnavailablePeriod>"
            for name, bm, bd, bh, em, ed, eh in periods
        ]
        periods_xml = "<UnavailablePeriods>" + "".join(blocks) + "</UnavailablePeriods>"
    path.write_text(
        "<?xml version='1.0'?>"
        "<HPXML xmlns='http://hpxmlonline.com/2019/10' schemaVersion='4.0'>"
        "<SoftwareInfo><extension><SimulationControl>"
        "<Timestep>60</Timestep><BeginMonth>1</BeginMonth><BeginDayOfMonth>1</BeginDayOfMonth>"
        "<EndMonth>12</EndMonth><EndDayOfMonth>31</EndDayOfMonth>"
        "<CalendarYear>2001</CalendarYear></SimulationControl>"
        f"{periods_xml}"
        "</extension></SoftwareInfo>"
        "<Building><BuildingDetails><BuildingSummary><extension>"
        "<DSTObserved>true</DSTObserved>"
        "<SchedulesFilePath>/old/schedules.csv</SchedulesFilePath>"
        "</extension></BuildingSummary></BuildingDetails></Building>"
        "<ClimateandRiskZones><WeatherStation><extension>"
        "<EPWFilePath>../../../weather/old.epw</EPWFilePath>"
        "</extension></WeatherStation></ClimateandRiskZones>"
        "</HPXML>",
        encoding="utf-8",
    )


def _extract_hpxml_schedule_path(hpxml_path: Path) -> Path:
    root = ET.parse(hpxml_path).getroot()
    for element in root.iter():
        if element.tag.rsplit("}", 1)[-1] == "SchedulesFilePath" and element.text:
            candidate = Path(element.text.strip())
            return candidate if candidate.is_absolute() else (hpxml_path.parent / candidate)
    raise AssertionError(f"missing SchedulesFilePath in {hpxml_path}")


@pytest.mark.parametrize(
    ("header", "periods", "active_ranges"),
    [
        (
            _RESSTOCK_HEADER,
            [
                ("No Space Heating", 6, 24, 0, 7, 7, 24),
                ("No Space Cooling", 8, 30, 0, 9, 28, 24),
            ],
            {
                "No Space Heating": (16_704, 18_048),
                "No Space Cooling": (23_136, 26_016),
            },
        ),
        (_NZERTF_HEADER, [], {}),
    ],
    ids=["resstock-active-unavailable-periods", "nzertf-unavailable-columns"],
)
def test_matched_prepare_stages_v191_compatible_schedule_and_preserves_processed_output(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    header: tuple[str, ...],
    periods: list[tuple[str, int, int, int, int, int, int]],
    active_ranges: dict[str, tuple[int, int]],
) -> None:
    files = _fixture_files(tmp_path)
    _write_hpxml_with_unavailable_periods(files["hpxml"], periods)
    _write_annual_schedule_csv(files["schedule"], header, active_ranges=active_ranges)
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)
    processed_content: list[str] = []

    def fake_v191_generator(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        args = list(command[1:])
        if args == ["--version"]:
            stdout, stderr, exit_code, error = "3.9.0\n", "", 0, None
        elif args and args[-1] == "--version":
            stdout, stderr, exit_code, error = "OpenStudio-HPXML 1.9.1\n", "", 0, None
        else:
            driver = Path(args[0])
            assert driver.resolve() != (
                hpxml_dir / "workflow" / "run_simulation.rb"
            ).resolve()
            hpxml_path = Path(args[2])
            run_dir = Path(args[3])
            staged_schedule = _extract_hpxml_schedule_path(hpxml_path)
            with staged_schedule.open(encoding="utf-8", newline="") as handle:
                rows = list(csv.reader(handle))
            staged_header = rows[0]
            unsupported = [col for col in staged_header if col in _UNSUPPORTED_V191_COLUMNS]
            if unsupported:
                stdout = ""
                stderr = (
                    "SchedulesFile#import: undefined method 'type' for nil:NilClass "
                    f"(unsupported columns: {', '.join(unsupported)})\n"
                )
                exit_code = 1
                error = "process exited with status 1"
            else:
                run_dir.mkdir(parents=True, exist_ok=True)
                processed_rows = [",".join(staged_header)]
                processed_rows.extend(
                    ",".join("0.5000" for _ in staged_header) for _ in range(len(rows) - 1)
                )
                processed_text = "\n".join(processed_rows) + "\n"
                processed_content.append(processed_text)
                (run_dir / "in.schedules.csv").write_text(processed_text, encoding="utf-8")
                col_num = staged_header.index("lighting_interior") + 1
                generated_idf = (
                    _MINIMAL_IDF
                    + "\nSchedule:File,\n"
                    + "  lighting_interior,\n"
                    + "  Fractional,\n"
                    + "  in.schedules.csv,\n"
                    + f"  {col_num},\n"
                    + "  1,\n"
                    + "  8760,\n"
                    + "  Comma,\n"
                    + "  Yes,\n"
                    + "  15,\n"
                    + "  Yes;\n"
                )
                (run_dir / "in.idf").write_text(generated_idf, encoding="utf-8")
                stdout, stderr, exit_code, error = "", "", 0, None
        return _proc.ProcessMeasurement(
            wall_s=0.01,
            cpu_user_s=0.0,
            cpu_sys_s=0.0,
            cpu_total_s=0.0,
            peak_rss_mib=1.0,
            peak_rss_source="wait4_ru_maxrss_kib",
            exit_code=exit_code,
            timed_out=False,
            error=error,
            stdout=stdout,
            stderr=stderr,
        )

    monkeypatch.setattr(_prepare_module, "run_measured_process", fake_v191_generator)
    work_dir = tmp_path / "prepared"
    prepared = _bench.prepare_fixture(
        fixture,
        "matched_hpxml",
        work_dir,
        openstudio=openstudio,
        openstudio_hpxml=hpxml_dir,
        timeout_s=10.0,
    )

    assert len(processed_content) == 1
    idf_text = (work_dir / "in.idf").read_text(encoding="utf-8")
    schedule_refs = _prepare_module._idf_objects_of_type(idf_text, "Schedule:File")
    assert schedule_refs
    idf_schedule_path = (work_dir / schedule_refs[0][3]).resolve()
    assert idf_schedule_path.read_text(encoding="utf-8") == processed_content[0]

    loaded = _prepare_module.load_prepared(work_dir)
    assert loaded.schedule.read_text(encoding="utf-8") == processed_content[0]
    hashes = prepared["hashes"]
    assert isinstance(hashes, dict)
    assert hashes["schedule"] == _sha(loaded.schedule)


def test_matched_prepare_rejects_active_unavailable_flags_without_hpxml_period(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    files = _fixture_files(tmp_path)
    _write_hpxml_with_unavailable_periods(files["hpxml"], [])
    _write_annual_schedule_csv(
        files["schedule"],
        _RESSTOCK_HEADER,
        active_ranges={"No Space Heating": (0, 96)},
    )
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)
    translation_called = False

    def permissive_generator(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        nonlocal translation_called
        args = list(command[1:])
        if args == ["--version"]:
            stdout = "3.9.0\n"
        elif args and args[-1] == "--version":
            stdout = "OpenStudio-HPXML 1.9.1\n"
        else:
            translation_called = True
            run_dir = Path(args[3])
            run_dir.mkdir(parents=True, exist_ok=True)
            (run_dir / "in.idf").write_text(_SCHEDULE_IDF, encoding="utf-8")
            (run_dir / "in.schedules.csv").write_text("occupants\n0.5\n", encoding="utf-8")
            stdout = ""
        return _proc.ProcessMeasurement(
            wall_s=0.01,
            cpu_user_s=0.0,
            cpu_sys_s=0.0,
            cpu_total_s=0.0,
            peak_rss_mib=1.0,
            peak_rss_source="wait4_ru_maxrss_kib",
            exit_code=0,
            timed_out=False,
            error=None,
            stdout=stdout,
            stderr="",
        )

    monkeypatch.setattr(_prepare_module, "run_measured_process", permissive_generator)

    with pytest.raises(_prepare_module.HarnessError):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
            timeout_s=10.0,
        )
    assert not translation_called


def _pid_is_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def test_cli_sigterm_kills_measured_child_group_and_cleans_scratch(tmp_path: Path) -> None:
    manifest_path, fixture = _make_fixture(tmp_path, modes=["published_idf_replay"])
    prepared_dir = tmp_path / "prepared"
    _bench.prepare_fixture(fixture, "published_idf_replay", prepared_dir)

    pid_marker = tmp_path / "child_pids.json"
    fake_ep = tmp_path / "python-fake-energyplus-hang"
    fake_ep.write_text(
        "#!/usr/bin/env python3\n"
        "import json, os, signal, subprocess, sys\n"
        "from pathlib import Path\n"
        "if sys.argv[1:] == ['-v']:\n"
        "    print('EnergyPlus, Version 24.2.0-test')\n"
        "    raise SystemExit(0)\n"
        "grandchild = subprocess.Popen([sys.executable, '-c', 'import signal; signal.pause()'])\n"
        f"marker = Path({str(pid_marker)!r})\n"
        "tmp = marker.with_suffix('.tmp')\n"
        "tmp.write_text(json.dumps({'child': os.getpid(), 'grandchild': grandchild.pid}), "
        "encoding='utf-8')\n"
        "os.replace(tmp, marker)\n"
        "signal.pause()\n",
        encoding="utf-8",
    )
    fake_ep.chmod(0o755)
    scratch_root = tmp_path / "scratch"
    record_out = tmp_path / "record.json"

    child_pid: int | None = None
    grandchild_pid: int | None = None
    with subprocess.Popen(
        [
            sys.executable,
            str(_SCRIPTS_DIR / "bench_energyplus.py"),
            "run",
            "--manifest",
            str(manifest_path),
            "--fixture",
            fixture.id,
            "--mode",
            "published_idf_replay",
            "--prepared-dir",
            str(prepared_dir),
            "--engines",
            "energyplus",
            "--repeats",
            "1",
            "--timeout-s",
            "30",
            "--record-out",
            str(record_out),
            "--energyplus",
            str(fake_ep),
            "--scratch-root",
            str(scratch_root),
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    ) as cli_proc:
        try:
            deadline = time.monotonic() + 10.0
            while not pid_marker.is_file():
                if cli_proc.poll() is not None:
                    _, stderr_bytes = cli_proc.communicate()
                    raise AssertionError(
                        f"CLI exited early with {cli_proc.returncode}: "
                        f"{stderr_bytes.decode('utf-8', errors='replace')}"
                    )
                if time.monotonic() >= deadline:
                    raise AssertionError("timed out waiting for fake EnergyPlus child to start")
                time.sleep(0.01)
            pids = json.loads(pid_marker.read_text(encoding="utf-8"))
            child_pid = int(pids["child"])
            grandchild_pid = int(pids["grandchild"])

            cli_proc.send_signal(signal.SIGTERM)
            exit_code = cli_proc.wait(timeout=5.0)

            reap_deadline = time.monotonic() + 1.0
            while time.monotonic() < reap_deadline and (
                _pid_is_alive(child_pid) or _pid_is_alive(grandchild_pid)
            ):
                time.sleep(0.01)

            assert exit_code == 128 + int(signal.SIGTERM)
            assert not _pid_is_alive(child_pid)
            assert not _pid_is_alive(grandchild_pid)
            assert scratch_root.is_dir() and not any(scratch_root.iterdir())
        finally:
            if cli_proc.poll() is None:
                cli_proc.kill()
                cli_proc.wait(timeout=5.0)
            if child_pid is None and pid_marker.is_file():
                try:
                    late_pids = json.loads(pid_marker.read_text(encoding="utf-8"))
                    child_pid = int(late_pids["child"])
                    grandchild_pid = int(late_pids["grandchild"])
                except (OSError, ValueError, KeyError, TypeError):
                    pass
            for pid in (grandchild_pid, child_pid):
                if pid is not None:
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass


def test_profile_campaign_json_write_preserves_previous_record_on_failure(
    tmp_path: Path,
) -> None:
    output = tmp_path / "campaign.json"
    output.write_text("previous valid campaign\n", encoding="utf-8")

    with pytest.raises(ValueError, match="Out of range float values"):
        _profile._write_json(output, {"invalid": math.nan})

    assert output.read_text(encoding="utf-8") == "previous valid campaign\n"


def test_profile_campaign_metadata_only_writes_record(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        _profile,
        "collect_host_metadata",
        lambda **_kwargs: {
            "git_sha": "test",
            "host_load_before": [0.0, 0.0, 0.0],
            "host_load_after": [0.0, 0.0, 0.0],
        },
    )
    output = tmp_path / "campaign.json"

    args = _profile.build_parser().parse_args(
        ["campaign", "--output", str(output), "--phases", "metadata"]
    )
    exit_code = _profile.run_campaign(args)

    assert exit_code == 0
    document = json.loads(output.read_text(encoding="utf-8"))
    assert document["metadata"]["git_sha"] == "test"
    assert "j10_acceptance" not in document


def test_profile_campaign_failure_removes_stale_acceptance(tmp_path: Path) -> None:
    output = tmp_path / "campaign.json"
    output.write_text(
        json.dumps(
            {
                "metadata": {"git_sha": "previous"},
                "paired_workloads": [{"workload": "previous"}],
                "j10_acceptance": {"passed": True},
                "utility_formulas": {"previous": {}},
            }
        ),
        encoding="utf-8",
    )
    args = _profile.build_parser().parse_args(
        [
            "campaign",
            "--phases",
            "bench",
            "--bench-dir",
            str(tmp_path),
            "--bench-workloads",
            "single=missing-bench:group/id",
            "--output",
            str(output),
        ]
    )

    with pytest.raises(_profile.MeasurementError, match="bench binary missing"):
        _profile.run_campaign(args)

    document = json.loads(output.read_text(encoding="utf-8"))
    assert "j10_acceptance" not in document
    assert "paired_workloads" not in document
    assert "utility_formulas" not in document


def test_profile_campaign_rejects_unknown_phase(tmp_path: Path) -> None:
    with pytest.raises(_profile.MeasurementError, match="unknown campaign phase"):
        args = _profile.build_parser().parse_args(
            [
                "campaign",
                "--output",
                str(tmp_path / "campaign.json"),
                "--phases",
                "metadata,unknown",
            ]
        )
        _profile.run_campaign(args)


def test_profile_command_spawn_failure_preserves_cause(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    missing = tmp_path / "missing-bench"

    def fail_spawn(*_args: Any, **_kwargs: Any) -> object:
        raise OSError(2, "No such file or directory", str(missing))

    monkeypatch.setattr(_proc.subprocess, "Popen", fail_spawn)
    with pytest.raises(_profile.MeasurementError, match="failed to start") as exc_info:
        _profile._run_command([str(missing)], cwd=tmp_path, timeout_s=1.0)

    assert str(missing) in str(exc_info.value)


def test_profile_campaign_sigterm_kills_measured_child(tmp_path: Path) -> None:
    pid_marker = tmp_path / "child_pid.json"
    fake_bench = tmp_path / "python-hanging-bench"
    fake_bench.write_text(
        "#!/usr/bin/env python3\n"
        "import json, os, signal\n"
        "from pathlib import Path\n"
        f"marker = Path({str(pid_marker)!r})\n"
        "tmp = marker.with_suffix('.tmp')\n"
        "tmp.write_text(json.dumps({'child': os.getpid()}), encoding='utf-8')\n"
        "os.replace(tmp, marker)\n"
        "signal.pause()\n",
        encoding="utf-8",
    )
    fake_bench.chmod(0o755)
    campaign_output = tmp_path / "campaign.json"
    campaign_output.write_text('{"metadata":{"git_sha":"test"}}', encoding="utf-8")

    child_pid: int | None = None
    with subprocess.Popen(
        [
            sys.executable,
            str(_SCRIPTS_DIR / "bench_physics_profiles.py"),
            "campaign",
            "--phases",
            "bench",
            "--bench-dir",
            str(tmp_path),
            "--bench-workloads",
            "single=python-hanging-bench:group/id",
            "--output",
            str(campaign_output),
            "--timeout-s",
            "30",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    ) as cli_proc:
        try:
            deadline = time.monotonic() + 10.0
            while not pid_marker.is_file():
                if cli_proc.poll() is not None:
                    _, stderr_bytes = cli_proc.communicate()
                    raise AssertionError(
                        f"campaign exited early with {cli_proc.returncode}: "
                        f"{stderr_bytes.decode('utf-8', errors='replace')}"
                    )
                if time.monotonic() >= deadline:
                    raise AssertionError("timed out waiting for hanging bench child")
                time.sleep(0.01)
            child_pid = int(json.loads(pid_marker.read_text(encoding="utf-8"))["child"])

            cli_proc.send_signal(signal.SIGTERM)
            exit_code = cli_proc.wait(timeout=5.0)
            reap_deadline = time.monotonic() + 1.0
            while time.monotonic() < reap_deadline and _pid_is_alive(child_pid):
                time.sleep(0.01)

            assert exit_code == 128 + int(signal.SIGTERM)
            assert not _pid_is_alive(child_pid)
        finally:
            if cli_proc.poll() is None:
                cli_proc.kill()
                cli_proc.wait(timeout=5.0)
            if child_pid is not None:
                try:
                    os.kill(child_pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass


def test_matched_prepare_accepts_relative_work_dir(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    files = _fixture_files(tmp_path)
    _write_annual_schedule_csv(files["schedule"], ("occupants", "lighting_interior"))
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")

    hpxml_dir = tmp_path / "os_hpxml"
    workflow = hpxml_dir / "workflow" / "run_simulation.rb"
    workflow.parent.mkdir(parents=True)
    workflow.write_text("# fake workflow\n", encoding="utf-8")
    meta_measure = hpxml_dir / "HPXMLtoOpenStudio" / "resources" / "meta_measure.rb"
    meta_measure.parent.mkdir(parents=True)
    meta_measure.write_text("# fake meta measure\n", encoding="utf-8")

    generated_idf = (
        _MINIMAL_IDF
        + "\nSchedule:File,\n"
        + "  lighting_interior,\n"
        + "  Fractional,\n"
        + "  in.schedules.csv,\n"
        + "  2,\n"
        + "  1,\n"
        + "  8760,\n"
        + "  Comma,\n"
        + "  Yes,\n"
        + "  15,\n"
        + "  Yes;\n"
    )
    openstudio = tmp_path / "python-fake-openstudio-real"
    openstudio.write_text(
        "#!/usr/bin/env python3\n"
        "import shutil, sys\n"
        "from pathlib import Path\n"
        "args = sys.argv[1:]\n"
        "if args == ['--version']:\n"
        "    print('3.9.0')\n"
        "    raise SystemExit(0)\n"
        "if len(args) >= 2 and args[-1] == '--version':\n"
        "    print('OpenStudio-HPXML 1.9.1')\n"
        "    raise SystemExit(0)\n"
        "driver = Path(args[0])\n"
        "hpxml_path = Path(args[2])\n"
        "run_dir = Path(args[3])\n"
        "if not driver.is_file():\n"
        "    print(f'driver not found: {driver}', file=sys.stderr)\n"
        "    raise SystemExit(1)\n"
        "if not hpxml_path.is_file():\n"
        "    print(f'hpxml not found: {hpxml_path}', file=sys.stderr)\n"
        "    raise SystemExit(1)\n"
        "sched_src = hpxml_path.parent / 'in.schedules.csv'\n"
        "run_dir.mkdir(parents=True, exist_ok=True)\n"
        f"(run_dir / 'in.idf').write_text({generated_idf!r}, encoding='utf-8')\n"
        "shutil.copyfile(sched_src, run_dir / 'in.schedules.csv')\n",
        encoding="utf-8",
    )
    openstudio.chmod(0o755)

    monkeypatch.chdir(tmp_path)
    prepared = _bench.prepare_fixture(
        fixture,
        "matched_hpxml",
        Path("relwork"),
        openstudio=openstudio,
        openstudio_hpxml=hpxml_dir,
        timeout_s=10.0,
    )

    assert prepared["mode"] == "matched_hpxml"
    assert (tmp_path / "relwork" / "in.idf").is_file()


def test_timeout_sample_appends_captured_stderr_tail(tmp_path: Path) -> None:
    sample = _bench.execute_sample(
        engine="hares",
        fixture_id="f",
        repeat=1,
        order=0,
        command=[
            sys.executable,
            "-c",
            "import signal, sys; sys.stderr.write('hang diagnostic\\n'); "
            "sys.stderr.flush(); signal.pause()",
        ],
        cwd=tmp_path,
        env=_proc.thread_environment(),
        timeout_s=0.3,
    )

    assert sample.status == "timeout"
    assert sample.error is not None
    assert "timed out" in sample.error
    assert "hang diagnostic" in sample.error


def test_version_probe_timeouts_append_captured_stderr_tail(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    measurement = _proc.ProcessMeasurement(
        wall_s=1.0,
        cpu_user_s=0.0,
        cpu_sys_s=0.0,
        cpu_total_s=0.0,
        peak_rss_mib=0.0,
        peak_rss_source="unavailable",
        exit_code=None,
        timed_out=True,
        error="timed out after 0.001 s",
        stdout="",
        stderr="probe diagnostic\n",
    )
    monkeypatch.setattr(
        _run_module, "run_measured_process", lambda *_args, **_kwargs: measurement
    )
    with pytest.raises(_bench.HarnessError, match="probe diagnostic"):
        _run_module.read_tool_version(Path("tool"), ["--version"], 1.0)
    with pytest.raises(_bench.HarnessError, match="probe diagnostic"):
        _run_module._selected_hares_provenance(Path(sys.executable))

    monkeypatch.setattr(
        _prepare_module, "run_measured_process", lambda *_args, **_kwargs: measurement
    )
    with pytest.raises(_bench.HarnessError, match="probe diagnostic"):
        _prepare_module._read_version_command(["tool", "--version"])


def test_main_restores_cancellation_signal_handlers(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    original_term = signal.getsignal(signal.SIGTERM)
    original_hup = signal.getsignal(signal.SIGHUP) if hasattr(signal, "SIGHUP") else None

    exit_code = _bench.main(["report", "--record", str(tmp_path / "missing.json")])

    assert exit_code == 1
    assert "error" in capsys.readouterr().err
    assert signal.getsignal(signal.SIGTERM) is original_term
    if hasattr(signal, "SIGHUP"):
        assert signal.getsignal(signal.SIGHUP) is original_hup


def test_repeated_cancellation_signal_does_not_interrupt_cleanup() -> None:
    saved = _proc.install_cancellation_handlers()
    try:
        for signum in _proc.CANCELLATION_SIGNALS:
            assert callable(signal.getsignal(signum))
        cancel = signal.getsignal(signal.SIGTERM)
        assert callable(cancel)
        with pytest.raises(SystemExit) as exc_info:
            cancel(signal.SIGTERM, None)
        assert exc_info.value.code == 128 + int(signal.SIGTERM)

        # The first signal starts cleanup; later ones must not replace that
        # exception or restore the default disposition mid-teardown.
        assert signal.getsignal(signal.SIGTERM) is cancel
        cancel(signal.SIGTERM, None)
    finally:
        _proc.restore_cancellation_handlers(saved)


def test_cancellation_during_spawn_kills_and_reaps_child_group(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    spawned_pids: list[int] = []
    real_popen = subprocess.Popen

    def popen_then_signal(*args: Any, **kwargs: Any) -> object:
        process = real_popen(*args, **kwargs)
        spawned_pids.append(process.pid)
        cancel = signal.getsignal(signal.SIGTERM)
        assert callable(cancel)
        # Run the installed handler synchronously inside spawn, as happens when
        # a background thread receives SIGTERM while the main thread is blocked
        # around Popen: the child must still be recorded and killed, not leaked.
        cancel(signal.SIGTERM, None)
        return process

    monkeypatch.setattr(_proc.subprocess, "Popen", popen_then_signal)
    saved = _proc.install_cancellation_handlers()
    try:
        with pytest.raises(SystemExit) as exc_info:
            _proc.run_measured_process(
                [sys.executable, "-c", "import time; time.sleep(5)"],
                timeout_s=10.0,
            )
        assert exc_info.value.code == 128 + int(signal.SIGTERM)
    finally:
        _proc.restore_cancellation_handlers(saved)

    assert len(spawned_pids) == 1
    assert not _pid_is_alive(spawned_pids[0])


def test_cancellation_during_failed_spawn_preserves_cancellation_and_spawn_error(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def fail_spawn(*_args: Any, **_kwargs: Any) -> object:
        cancel = signal.getsignal(signal.SIGTERM)
        assert callable(cancel)
        cancel(signal.SIGTERM, None)
        raise OSError(2, "No such file or directory")

    monkeypatch.setattr(_proc.subprocess, "Popen", fail_spawn)
    saved = _proc.install_cancellation_handlers()
    try:
        with pytest.raises(SystemExit) as exc_info:
            _proc.run_measured_process(["missing-bench"], timeout_s=1.0)
        assert exc_info.value.code == 128 + int(signal.SIGTERM)
        notes = getattr(exc_info.value, "__notes__", [])
        assert any(
            "failed to start missing-bench: [Errno 2] No such file or directory" in note
            for note in notes
        )
    finally:
        _proc.restore_cancellation_handlers(saved)


def test_measured_child_restores_unblocked_cancellation_signals() -> None:
    probe = (
        "import signal\n"
        "print(signal.SIGTERM in signal.pthread_sigmask(signal.SIG_BLOCK, []))\n"
    )
    measurement = _proc.run_measured_process(
        [sys.executable, "-c", probe],
        timeout_s=10.0,
    )

    assert measurement.error is None
    assert measurement.stdout.strip() == "False"


def test_swallowed_cancellation_exception_is_observed_by_wait_path(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    captured: list[BaseException] = []

    def capture_unraisable(args: object) -> None:
        exc_value = getattr(args, "exc_value", None)
        if isinstance(exc_value, BaseException):
            captured.append(exc_value)

    monkeypatch.setattr(sys, "unraisablehook", capture_unraisable)
    saved = _proc.install_cancellation_handlers()
    triggered = False
    try:
        cancel = signal.getsignal(signal.SIGTERM)
        assert callable(cancel)
        real_sleep = _proc.time.sleep

        class Target:
            pass

        def swallow_system_exit() -> None:
            target = Target()
            finalizer = weakref.finalize(target, cancel, signal.SIGTERM, None)
            del target
            assert not finalizer.alive

        def trigger_once(seconds: float) -> None:
            nonlocal triggered
            if not triggered:
                triggered = True
                swallow_system_exit()
            real_sleep(seconds)

        monkeypatch.setattr(_proc.time, "sleep", trigger_once)
        with pytest.raises(SystemExit) as exc_info:
            _proc.run_measured_process(
                [sys.executable, "-c", "import time; time.sleep(5)"],
                timeout_s=10.0,
            )
        assert exc_info.value.code == 128 + int(signal.SIGTERM)
    finally:
        _proc.restore_cancellation_handlers(saved)

    assert triggered
    assert any(isinstance(error, SystemExit) for error in captured)


def test_generation_diagnostics_ignores_run_log_outside_generation_dir(
    tmp_path: Path,
) -> None:
    outside = tmp_path / "outside.log"
    outside.write_text("outside diagnostic log\n", encoding="utf-8")
    generation_dir = tmp_path / "os_hpxml_generation"
    run_dir = generation_dir / "run"
    run_dir.mkdir(parents=True)
    (run_dir / "run.log").symlink_to(outside)

    assert _prepare_module._generation_diagnostics(generation_dir, "") == ""

    (run_dir / "run.log").unlink()
    (run_dir / "run.log").write_text("inside generation log\n", encoding="utf-8")
    diagnostics = _prepare_module._generation_diagnostics(generation_dir, "")
    assert "inside generation log" in diagnostics


def test_validate_record_dict_rejects_huge_integer_overflow(tmp_path: Path) -> None:
    data: dict[str, Any] = _record(tmp_path).to_dict()
    data["run_samples"][0]["wall_s"] = 10**400

    with pytest.raises(_core.RecordValidationError):
        _core.validate_record_dict(data)


def _matched_measurement(
    *, stdout: str = "", exit_code: int = 0, error: str | None = None
) -> _proc.ProcessMeasurement:
    return _proc.ProcessMeasurement(
        wall_s=0.01,
        cpu_user_s=0.0,
        cpu_sys_s=0.0,
        cpu_total_s=0.0,
        peak_rss_mib=1.0,
        peak_rss_source="wait4_ru_maxrss_kib",
        exit_code=exit_code,
        timed_out=False,
        error=error,
        stdout=stdout,
        stderr="",
    )


def _forbid_generator_calls(monkeypatch: pytest.MonkeyPatch) -> None:
    def forbidden(*_args: Any, **_kwargs: Any) -> _proc.ProcessMeasurement:
        raise AssertionError("schedule validation must fail before invoking the generator")

    monkeypatch.setattr(_prepare_module, "run_measured_process", forbidden)


def _write_schedule_columns(path: Path, header: Sequence[str]) -> None:
    path.write_text(
        ",".join(header) + "\n" + ",".join(["0.5"] * len(header)) + "\n",
        encoding="utf-8",
    )


def test_matched_prepare_rejects_unknown_schedule_column(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    files = _fixture_files(tmp_path)
    header = (*_SYNTHETIC_SCHEDULE_HEADER, "not_a_v191_column")
    _write_schedule_columns(files["schedule"], header)
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)
    _forbid_generator_calls(monkeypatch)

    with pytest.raises(_bench.HarnessError, match="not_a_v191_column"):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
        )


@pytest.mark.parametrize(
    "column",
    ["heating_setpoint", "cooling_setpoint", "water_heater_setpoint"],
)
def test_matched_prepare_rejects_detailed_setpoint_schedule_columns(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, column: str
) -> None:
    files = _fixture_files(tmp_path)
    header = (*_SYNTHETIC_SCHEDULE_HEADER, column)
    _write_schedule_columns(files["schedule"], header)
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)
    _forbid_generator_calls(monkeypatch)

    with pytest.raises(_bench.HarnessError, match=f"setpoint column '{column}'"):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
        )


def test_matched_prepare_rejects_non_binary_unavailable_period_flag(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    files = _fixture_files(tmp_path)
    _write_hpxml_with_unavailable_periods(files["hpxml"], [])
    _write_annual_schedule_csv(
        files["schedule"],
        _RESSTOCK_HEADER,
        active_ranges={"No Space Heating": (0, 96)},
    )
    lines = files["schedule"].read_text(encoding="utf-8").splitlines()
    fields = lines[1].split(",")
    fields[_RESSTOCK_HEADER.index("No Space Heating")] = "0.5"
    lines[1] = ",".join(fields)
    files["schedule"].write_text("\n".join(lines) + "\n", encoding="utf-8")
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)
    _forbid_generator_calls(monkeypatch)

    with pytest.raises(_bench.HarnessError, match="must be 0 or 1"):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
        )


def test_matched_prepare_rejects_unmarked_hpxml_unavailable_period(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    files = _fixture_files(tmp_path)
    _write_hpxml_with_unavailable_periods(
        files["hpxml"], [("No Space Heating", 1, 1, 0, 1, 1, 1)]
    )
    _write_annual_schedule_csv(files["schedule"], _RESSTOCK_HEADER)
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)
    _forbid_generator_calls(monkeypatch)

    with pytest.raises(_bench.HarnessError, match="No Space Heating.*flag is 0"):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
        )


def test_matched_prepare_rejects_generator_modified_load_columns(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    files = _fixture_files(tmp_path)
    _write_hpxml_with_unavailable_periods(files["hpxml"], [("Vacancy", 1, 1, 0, 1, 1, 24)])
    _write_annual_schedule_csv(
        files["schedule"],
        _RESSTOCK_HEADER,
        active_ranges={"Vacancy": (0, 96)},
    )
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)

    def zeroing_generator(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        args = list(command[1:])
        if args == ["--version"]:
            return _matched_measurement(stdout="3.9.0\n")
        if args and args[-1] == "--version":
            return _matched_measurement(stdout="OpenStudio-HPXML 1.9.1\n")
        hpxml_path = Path(args[2])
        run_dir = Path(args[3])
        staged_path = hpxml_path.parent / "in.schedules.csv"
        with staged_path.open(encoding="utf-8", newline="") as handle:
            rows = list(csv.reader(handle))
        header = rows[0]
        processed_rows = [",".join(header)]
        for row_index, row in enumerate(rows[1:]):
            processed_rows.append(
                ",".join(["0.0"] * len(header) if row_index < 96 else row)
            )
        run_dir.mkdir(parents=True, exist_ok=True)
        (run_dir / "in.schedules.csv").write_text(
            "\n".join(processed_rows) + "\n", encoding="utf-8"
        )
        column_number = header.index("lighting_interior") + 1
        generated_idf = (
            _MINIMAL_IDF
            + "\nSchedule:File,\n"
            + "  lighting_interior,\n"
            + "  Fractional,\n"
            + "  in.schedules.csv,\n"
            + f"  {column_number},\n"
            + "  1,\n"
            + "  8760,\n"
            + "  Comma,\n"
            + "  Yes,\n"
            + "  15,\n"
            + "  Yes;\n"
        )
        (run_dir / "in.idf").write_text(generated_idf, encoding="utf-8")
        return _matched_measurement()

    monkeypatch.setattr(_prepare_module, "run_measured_process", zeroing_generator)

    with pytest.raises(
        _bench.HarnessError, match="column 'occupants' row 0.*single-schedule"
    ):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
            timeout_s=10.0,
        )


@pytest.mark.parametrize(
    ("case", "pattern"),
    [
        ("detailed_setpoint", "detailed setpoint column 'heating_setpoint'"),
        ("unknown_column", "unknown column 'not_a_v191_column'"),
        ("row_count", "35039 data rows, expected 35040"),
        ("dropped_column", "missing staged column 'occupants'"),
    ],
    ids=[
        "detailed-setpoint-column",
        "unknown-column",
        "row-count-mismatch",
        "dropped-staged-column",
    ],
)
def test_matched_prepare_rejects_invalid_processed_schedule(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    case: str,
    pattern: str,
) -> None:
    files = _fixture_files(tmp_path)
    _write_annual_schedule_csv(files["schedule"], _SYNTHETIC_SCHEDULE_HEADER)
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)

    def invalid_generator(
        command: Sequence[str], **_kwargs: Any
    ) -> _proc.ProcessMeasurement:
        args = list(command[1:])
        if args == ["--version"]:
            return _matched_measurement(stdout="3.9.0\n")
        if args and args[-1] == "--version":
            return _matched_measurement(stdout="OpenStudio-HPXML 1.9.1\n")
        hpxml_path = Path(args[2])
        run_dir = Path(args[3])
        staged = hpxml_path.parent / "in.schedules.csv"
        with staged.open(encoding="utf-8", newline="") as handle:
            rows = list(csv.reader(handle))
        header = rows[0]
        data_rows = rows[1:]
        if case == "detailed_setpoint":
            header = [*header, "heating_setpoint"]
            data_rows = [[*row, "20.0"] for row in data_rows]
        elif case == "unknown_column":
            header = [*header, "not_a_v191_column"]
            data_rows = [[*row, "0.5"] for row in data_rows]
        elif case == "row_count":
            data_rows = data_rows[:-1]
        else:
            dropped = header.index("occupants")
            header = header[:dropped] + header[dropped + 1 :]
            data_rows = [row[:dropped] + row[dropped + 1 :] for row in data_rows]
        run_dir.mkdir(parents=True, exist_ok=True)
        with (run_dir / "in.schedules.csv").open(
            "w", encoding="utf-8", newline=""
        ) as handle:
            writer = csv.writer(handle, lineterminator="\n")
            writer.writerow(header)
            writer.writerows(data_rows)
        col_num = header.index("lighting_interior") + 1
        generated_idf = (
            _MINIMAL_IDF
            + "\nSchedule:File,\n"
            + "  lighting_interior,\n"
            + "  Fractional,\n"
            + "  in.schedules.csv,\n"
            + f"  {col_num},\n"
            + "  1,\n"
            + "  8760,\n"
            + "  Comma,\n"
            + "  Yes,\n"
            + "  15,\n"
            + "  Yes;\n"
        )
        (run_dir / "in.idf").write_text(generated_idf, encoding="utf-8")
        return _matched_measurement()

    monkeypatch.setattr(_prepare_module, "run_measured_process", invalid_generator)

    with pytest.raises(_bench.HarnessError, match=pattern):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
            timeout_s=10.0,
        )


def test_matched_prepare_rejects_wrong_cadence_without_indicator_columns(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    files = _fixture_files(tmp_path)
    header = ",".join(_SYNTHETIC_SCHEDULE_HEADER)
    row = ",".join(["0.5"] * len(_SYNTHETIC_SCHEDULE_HEADER))
    files["schedule"].write_text(
        "\n".join([header, *([row] * 8760)]) + "\n", encoding="utf-8"
    )
    manifest_path = _write_manifest(tmp_path, _manifest_data(files, modes=["matched_hpxml"]))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)
    _forbid_generator_calls(monkeypatch)

    with pytest.raises(_bench.HarnessError, match="8760 data rows, expected 35040"):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
        )


@pytest.mark.parametrize("generated", ["missing", "symlink-escape"])
def test_matched_prepare_rejects_missing_or_escaping_generated_schedule(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, generated: str
) -> None:
    _, fixture = _make_fixture(tmp_path, modes=["matched_hpxml"])
    openstudio, hpxml_dir = _write_fake_openstudio(tmp_path)
    outside = tmp_path / "outside.csv"
    outside.write_text(_SYNTHETIC_SCHEDULE_TEXT, encoding="utf-8")

    def generator(command: Sequence[str], **_kwargs: Any) -> _proc.ProcessMeasurement:
        args = list(command[1:])
        if args == ["--version"]:
            return _matched_measurement(stdout="3.9.0\n")
        if args and args[-1] == "--version":
            return _matched_measurement(stdout="OpenStudio-HPXML 1.9.1\n")
        run_dir = Path(args[3])
        run_dir.mkdir(parents=True, exist_ok=True)
        (run_dir / "in.idf").write_text(_SCHEDULE_IDF, encoding="utf-8")
        if generated == "symlink-escape":
            (run_dir / "in.schedules.csv").symlink_to(outside)
        return _matched_measurement()

    monkeypatch.setattr(_prepare_module, "run_measured_process", generator)
    pattern = (
        "did not produce.*in.schedules.csv"
        if generated == "missing"
        else "resolving outside run directory"
    )
    with pytest.raises(_bench.HarnessError, match=pattern):
        _bench.prepare_fixture(
            fixture,
            "matched_hpxml",
            tmp_path / "prepared",
            openstudio=openstudio,
            openstudio_hpxml=hpxml_dir,
            timeout_s=10.0,
        )


def test_prepare_rejects_out_of_range_schedule_file_column(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    files["idf"].write_text(
        _SCHEDULE_IDF.replace("  5,\n  1,\n", "  6,\n  1,\n"),
        encoding="utf-8",
    )
    manifest_path = _write_manifest(tmp_path, _manifest_data(files))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")

    with pytest.raises(_bench.HarnessError, match="column number 6"):
        _bench.prepare_fixture(fixture, "published_idf_replay", tmp_path / "prepared")


def test_prepare_replay_validates_schedule_shape_after_skipped_metadata(tmp_path: Path) -> None:
    files = _fixture_files(tmp_path)
    data_row = ",".join(["0.5"] * len(_SYNTHETIC_SCHEDULE_HEADER)) + "\n"
    files["schedule"].write_text(
        "generation metadata\nignored,metadata,with,another,width\n" + data_row * 35_040,
        encoding="utf-8",
    )
    files["idf"].write_text(
        _SCHEDULE_IDF.replace("  5,\n  1,\n", "  5,\n  2,\n"),
        encoding="utf-8",
    )
    manifest_path = _write_manifest(tmp_path, _manifest_data(files))
    fixture = _core.load_manifest(manifest_path).fixture("synthetic_fixture")
    work_dir = tmp_path / "prepared"

    _bench.prepare_fixture(fixture, "published_idf_replay", work_dir)

    assert (work_dir / "in.schedules.csv").read_bytes() == files["schedule"].read_bytes()
