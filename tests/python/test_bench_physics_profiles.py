"""Pure unit tests for scripts/bench_physics_profiles.py.

The suite covers only the runner's deterministic math and parsing: paired
alternating ratio medians, MAD/IQR spread, utility formulas, the retention
review trigger, J-10 acceptance, metadata formatting, and fail-closed input
handling. It contains no wall-clock assertions and measures no processes.
"""

from __future__ import annotations

import json
import math
import os
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SCRIPTS_DIR = _REPO_ROOT / "scripts"
sys.path.insert(0, str(_SCRIPTS_DIR))
import bench_physics_profiles as _bench  # noqa: E402

sys.path.pop(0)


def test_median_odd_and_even_samples() -> None:
    assert _bench.median([3.0, 1.0, 2.0]) == 2.0
    assert _bench.median([4.0, 1.0, 3.0, 2.0]) == 2.5


@pytest.mark.parametrize(
    "values",
    [(), (1.0, math.nan), (1.0, math.inf), (True, 2.0), (1.0, "2")],
)
def test_median_rejects_empty_nonfinite_and_non_numeric(values: tuple[Any, ...]) -> None:
    with pytest.raises(_bench.MeasurementError):
        _bench.median(values)


def test_mad_is_median_absolute_deviation() -> None:
    assert _bench.mad([1.0, 2.0, 3.0, 4.0, 100.0]) == 1.0
    assert _bench.mad([10.0, 10.0, 10.0]) == 0.0


def test_iqr_uses_linear_interpolated_quartiles() -> None:
    assert _bench.iqr([1.0, 2.0, 3.0, 4.0]) == pytest.approx(1.5)
    assert _bench.iqr([1.0, 2.0, 3.0, 4.0, 5.0]) == pytest.approx(2.0)
    assert _bench.iqr([5.0]) == 0.0


def test_iqr_rejects_empty_and_nonfinite() -> None:
    with pytest.raises(_bench.MeasurementError):
        _bench.iqr([])
    with pytest.raises(_bench.MeasurementError):
        _bench.iqr([1.0, math.inf])


def test_paired_round_ratios_are_fast_over_accurate_per_round() -> None:
    ratios = _bench.paired_round_ratios([2.0, 3.0, 4.0], [4.0, 3.0, 2.0])
    assert ratios == [0.5, 1.0, 2.0]


def test_paired_round_ratios_fail_closed_on_invalid_rounds() -> None:
    with pytest.raises(_bench.MeasurementError):
        _bench.paired_round_ratios([], [])
    with pytest.raises(_bench.MeasurementError):
        _bench.paired_round_ratios([1.0, 2.0], [1.0])
    with pytest.raises(_bench.MeasurementError):
        _bench.paired_round_ratios([1.0, 2.0], [1.0, 2.0], minimum_rounds=3)
    with pytest.raises(_bench.MeasurementError):
        _bench.paired_round_ratios([0.0, 1.0], [1.0, 1.0])
    with pytest.raises(_bench.MeasurementError):
        _bench.paired_round_ratios([1.0, 1.0], [1.0, math.nan])


def test_summarize_paired_rounds_reports_median_and_spread() -> None:
    summary = _bench.summarize_paired_rounds([90.0, 100.0, 110.0], [100.0, 100.0, 100.0])
    assert summary["rounds"] == 3
    assert summary["ratio_median"] == pytest.approx(1.0)
    assert summary["ratio_mad"] == pytest.approx(0.1)
    assert summary["ratio_iqr"] == pytest.approx(0.1)
    assert summary["fast_median"] == 100.0
    assert summary["accurate_median"] == 100.0


def test_round_profile_order_flips_every_round() -> None:
    assert _bench.round_profile_order(0) == ("fast", "accurate")
    assert _bench.round_profile_order(1) == ("accurate", "fast")
    assert _bench.round_profile_order(2) == ("fast", "accurate")
    with pytest.raises(_bench.MeasurementError):
        _bench.round_profile_order(-1)


def test_require_physics_profile_accepts_match_and_fails_closed_on_mismatch() -> None:
    _bench.require_physics_profile("fast", "fast", "child")
    with pytest.raises(SystemExit, match="physics profile mismatch in child"):
        _bench.require_physics_profile("accurate", "fast", "child")
    with pytest.raises(SystemExit):
        _bench.require_physics_profile(None, "fast", "child")


def test_utility_formulas_match_section_2_7() -> None:
    result = _bench.utility_formulas(
        homes=2,
        simulated_years=1.0,
        wall_s=7200.0,
        cpu_s=3600.0,
        effective_cores=4,
    )
    assert result["home_years"] == 2.0
    assert result["wall_hours"] == 2.0
    assert result["home_years_per_wall_hour"] == 1.0
    assert result["seconds_per_home_year_wall"] == 3600.0
    assert result["seconds_per_home_year_cpu"] == 1800.0
    assert result["cpu_hours_per_million_home_years"] == 500_000.0
    assert result["wall_hours_per_million_home_years"] == 125_000.0


@pytest.mark.parametrize(
    "kwargs",
    [
        {"homes": 0, "simulated_years": 1.0, "wall_s": 1.0, "cpu_s": 1.0, "effective_cores": 1},
        {"homes": 1, "simulated_years": 0.0, "wall_s": 1.0, "cpu_s": 1.0, "effective_cores": 1},
        {
            "homes": 1,
            "simulated_years": 1.0,
            "wall_s": math.nan,
            "cpu_s": 1.0,
            "effective_cores": 1,
        },
        {"homes": 1, "simulated_years": 1.0, "wall_s": 1.0, "cpu_s": 0.0, "effective_cores": 1},
        {"homes": 1, "simulated_years": 1.0, "wall_s": 1.0, "cpu_s": 1.0, "effective_cores": 0},
    ],
)
def test_utility_formulas_reject_invalid_inputs(kwargs: dict[str, Any]) -> None:
    with pytest.raises(_bench.MeasurementError):
        _bench.utility_formulas(**kwargs)


def test_retention_trigger_fires_below_ten_percent_improvement() -> None:
    strong = _bench.evaluate_retention_trigger(0.80, 1.00)
    assert strong["triggered"] is False
    assert strong["wall_improvement_pct"] == pytest.approx(20.0)
    assert strong["rss_adjusted_improvement_pct"] == pytest.approx(20.0)

    weak = _bench.evaluate_retention_trigger(0.95, 1.00)
    assert weak["triggered"] is True
    assert any("below 10%" in reason for reason in weak["reasons"])


def test_retention_trigger_accounts_for_rss_adjusted_throughput() -> None:
    wall_only_good_memory_bad = _bench.evaluate_retention_trigger(0.88, 1.10)
    assert wall_only_good_memory_bad["triggered"] is True
    assert wall_only_good_memory_bad["rss_adjusted_improvement_pct"] == pytest.approx(
        (1.0 - 0.88 * 1.10) * 100.0
    )

    memory_helps = _bench.evaluate_retention_trigger(0.88, 0.80)
    assert memory_helps["triggered"] is False
    assert memory_helps["rss_adjusted_improvement_pct"] == pytest.approx(29.6)


def test_retention_trigger_rejects_nonfinite_ratios() -> None:
    with pytest.raises(_bench.MeasurementError):
        _bench.evaluate_retention_trigger(math.nan, 1.0)
    with pytest.raises(_bench.MeasurementError):
        _bench.evaluate_retention_trigger(1.0, 0.0)


def test_j10_acceptance_requires_both_ratios_at_most_one() -> None:
    passing = _bench.evaluate_j10_acceptance(
        [
            {"workload": "a", "wall_ratio": 0.80, "rss_ratio": 1.00},
            {"workload": "b", "wall_ratio": 1.00, "rss_ratio": 0.90},
        ]
    )
    assert passing["passed"] is True
    assert passing["failures"] == []

    failing = _bench.evaluate_j10_acceptance(
        [
            {"workload": "a", "wall_ratio": 1.01, "rss_ratio": 1.00},
            {"workload": "b", "wall_ratio": 0.90, "rss_ratio": 1.02},
        ]
    )
    assert failing["passed"] is False
    assert any("a: Fast/Accurate wall ratio" in item for item in failing["failures"])
    assert any("b: Fast/Accurate RSS ratio" in item for item in failing["failures"])


def test_j10_acceptance_rejects_empty_and_invalid_rows() -> None:
    with pytest.raises(_bench.MeasurementError):
        _bench.evaluate_j10_acceptance([])
    with pytest.raises(_bench.MeasurementError):
        _bench.evaluate_j10_acceptance(
            [{"workload": "a", "wall_ratio": math.inf, "rss_ratio": 1.0}]
        )
    with pytest.raises(_bench.MeasurementError):
        _bench.evaluate_j10_acceptance([{"wall_ratio": 1.0, "rss_ratio": 1.0}])


def test_parse_criterion_estimates_reads_median_point_estimate() -> None:
    value = _bench.parse_criterion_estimates_doc({"median": {"point_estimate": 1234.5}})
    assert value == 1234.5


@pytest.mark.parametrize(
    "document",
    [
        None,
        {},
        {"median": []},
        {"median": {"point_estimate": 0.0}},
        {"median": {"point_estimate": -1.0}},
        {"median": {"point_estimate": math.inf}},
        {"median": {"point_estimate": True}},
    ],
)
def test_parse_criterion_estimates_rejects_malformed_documents(document: object) -> None:
    with pytest.raises(_bench.MeasurementError):
        _bench.parse_criterion_estimates_doc(document)


def _measure_payload(profile: str = "fast", **overrides: Any) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "mode": "measure",
        "profile": profile,
        "homes": 1,
        "steps": 10,
        "duration_s": 3600,
        "time_res_s": 900,
        "construction_s": 0.1,
        "runtime_s": 1.5,
        "total_s": 1.6,
        "peak_rss_kb": 1234,
    }
    payload.update(overrides)
    return payload


def test_parse_profile_sim_output_reads_last_json_line() -> None:
    payload = _bench.parse_profile_sim_output(
        "noise\n" + json.dumps(_measure_payload()) + "\n", "measure", "fast"
    )
    assert payload["profile"] == "fast"
    assert payload["runtime_s"] == 1.5


def test_parse_profile_sim_output_fails_closed_on_bad_output() -> None:
    with pytest.raises(_bench.MeasurementError, match="printed no output"):
        _bench.parse_profile_sim_output("", "measure", "fast")
    with pytest.raises(_bench.MeasurementError, match="not JSON"):
        _bench.parse_profile_sim_output("not json", "measure", "fast")
    with pytest.raises(_bench.MeasurementError, match="mode"):
        _bench.parse_profile_sim_output('{"mode":"fleet"}', "measure", "fast")
    with pytest.raises(_bench.MeasurementError, match="missing field"):
        _bench.parse_profile_sim_output('{"mode":"measure","profile":"fast"}', "measure", "fast")
    with pytest.raises(_bench.MeasurementError, match="non-finite"):
        _bench.parse_profile_sim_output(
            json.dumps(_measure_payload(runtime_s=math.nan)), "measure", "fast"
        )
    with pytest.raises(_bench.MeasurementError, match="non-finite"):
        _bench.parse_profile_sim_output(
            json.dumps({**_measure_payload(), "samples": [1.0, math.inf]}),
            "measure",
            "fast",
        )
    with pytest.raises(_bench.MeasurementError, match="profile"):
        _bench.parse_profile_sim_output(
            json.dumps(_measure_payload(profile="accurate")), "measure", "fast"
        )
    with pytest.raises(_bench.MeasurementError, match="finite numeric"):
        _bench.parse_profile_sim_output(
            json.dumps(_measure_payload(runtime_s="slow")), "measure", "fast"
        )


def test_parse_profile_sim_output_rejects_incomplete_fleet() -> None:
    payload = {
        "mode": "fleet",
        "profile": "fast",
        "homes": 42,
        "folded_homes": 41,
        "construction_s": 0.1,
        "runtime_s": 1.0,
        "total_s": 1.1,
    }
    with pytest.raises(_bench.MeasurementError, match="completed 41 of 42 homes"):
        _bench.parse_profile_sim_output(json.dumps(payload), "fleet", "fast")


def test_parse_bench_workloads_builds_accurate_ids_and_rejects_malformed() -> None:
    workloads = _bench.parse_bench_workloads(
        "single=target:group/id,fleet=fleet:fleet_fold/chunk_64/10"
    )
    assert workloads[0].name == "single"
    assert workloads[0].accurate_id == "group/id/accurate"
    assert workloads[1].fast_id == "fleet_fold/chunk_64/10"
    with pytest.raises(_bench.MeasurementError):
        _bench.parse_bench_workloads("")
    with pytest.raises(_bench.MeasurementError):
        _bench.parse_bench_workloads("single=target")
    with pytest.raises(_bench.MeasurementError):
        _bench.parse_bench_workloads("single=target: ")


def _metadata_fixture() -> dict[str, Any]:
    return {
        "git_sha": "abc123",
        "git_dirty": True,
        "rustc": "rustc 1.99.0",
        "build_profile": "release",
        "build_features": ["profiling"],
        "cpu_model": "Test CPU",
        "logical_cores": 16,
        "physical_cores": 8,
        "host_load_before": [0.1, 0.2, 0.3],
        "host_load_after": [0.4, 0.5, 0.6],
        "rss_method": "wait4 ru_maxrss",
        "measurement_date": "2026-12-31",
    }


def test_host_metadata_lines_format_stable_key_values() -> None:
    lines = _bench.host_metadata_lines(_metadata_fixture())
    assert "git_sha: abc123" in lines
    assert "git_dirty: true" in lines
    assert "build_features: profiling" in lines
    assert "host_load_before: 0.10 0.20 0.30" in lines
    assert "host_load_after: 0.40 0.50 0.60" in lines
    assert "physical_cores: 8" in lines


def test_host_metadata_lines_require_every_field() -> None:
    metadata = _metadata_fixture()
    del metadata["rss_method"]
    with pytest.raises(_bench.MeasurementError):
        _bench.host_metadata_lines(metadata)
    bad_dirty = _metadata_fixture()
    bad_dirty["git_dirty"] = "yes"
    with pytest.raises(_bench.MeasurementError, match="git_dirty"):
        _bench.host_metadata_lines(bad_dirty)


def test_collect_host_metadata_records_dirty_state_and_supplied_features(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def fake_run(command: list[str], **_kwargs: Any) -> SimpleNamespace:
        if command[:2] == ["git", "rev-parse"]:
            return SimpleNamespace(stdout="deadbeef\n")
        if command[:2] == ["git", "status"]:
            return SimpleNamespace(stdout=" M modified.py\n")
        if command[0] == "rustc":
            return SimpleNamespace(stdout="rustc 1.99.0\n")
        if command[0] == "lscpu":
            return SimpleNamespace(
                stdout=("Model name: Test CPU\nCore(s) per socket: 8\nSocket(s): 1\n")
            )
        raise AssertionError(f"unexpected command {command!r}")

    monkeypatch.setattr(_bench.subprocess, "run", fake_run)

    metadata = _bench.collect_host_metadata(build_features=["profiling", "observe"])

    assert metadata["git_sha"] == "deadbeef"
    assert metadata["git_dirty"] is True
    assert metadata["build_features"] == ["profiling", "observe"]
    assert metadata["physical_cores"] == 8


def test_parse_build_features_and_metadata_command_output(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    assert _bench.parse_build_features("") == []
    assert _bench.parse_build_features("profiling, observe") == ["profiling", "observe"]
    with pytest.raises(_bench.MeasurementError, match="empty entry"):
        _bench.parse_build_features("profiling,,observe")

    captured_features: list[list[str]] = []

    def fake_collect(*, build_features: list[str]) -> dict[str, Any]:
        captured_features.append(list(build_features))
        return {**_metadata_fixture(), "build_features": list(build_features)}

    monkeypatch.setattr(_bench, "collect_host_metadata", fake_collect)

    assert _bench.main(["metadata", "--build-features", "profiling"]) == 0
    captured = capsys.readouterr()
    assert captured_features == [["profiling"]]
    assert json.loads(captured.out)["build_features"] == ["profiling"]
    assert "build_features: profiling" in captured.err
    assert "git_dirty: true" in captured.err


def test_resolve_performance_roots_from_environment_and_flags(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("HARES_CALIBRATION_SYSTEM", "/tmp/env-calibration")
    monkeypatch.setenv("HARES_CACHE_DIR", "/tmp/env-cache")
    assert _bench.resolve_calibration_root() == Path("/tmp/env-calibration")
    assert _bench.resolve_calibration_root("/tmp/flag-calibration") == Path("/tmp/flag-calibration")
    assert _bench.resolve_cache_root() == Path("/tmp/env-cache")
    assert _bench.resolve_cache_root("/tmp/flag-cache") == Path("/tmp/flag-cache")

    monkeypatch.setenv("HOME", "/tmp/home")
    monkeypatch.delenv("HARES_CACHE_DIR")
    assert _bench.resolve_cache_root() == Path("/tmp/home/.cache/hares")
    monkeypatch.delenv("HARES_CALIBRATION_SYSTEM")
    with pytest.raises(_bench.MeasurementError, match="HARES_CALIBRATION_SYSTEM"):
        _bench.resolve_calibration_root()
    monkeypatch.delenv("HOME")
    with pytest.raises(_bench.MeasurementError, match="--cache-root"):
        _bench.resolve_cache_root()


def test_resolve_resstock_start_time_reads_site_offset_and_weather_year(
    tmp_path: Path,
) -> None:
    hpxml = tmp_path / "home.xml"
    hpxml.write_text(
        '<HPXML xmlns="http://hpxmlonline.com/2023/09"><Building><Site><TimeZone>'
        "<UTCOffset>-7.0</UTCOffset></TimeZone></Site></Building></HPXML>",
        encoding="utf-8",
    )
    weather = tmp_path / "weather.csv"
    weather.write_text(
        "date_time,Dry Bulb Temperature [C]\n2018-01-01 01:00:00,1.0\n",
        encoding="utf-8",
    )
    assert _bench.resolve_resstock_start_time(hpxml, weather) == "2018-01-01T00:00:00-07:00"
    hpxml.write_text(
        "<HPXML><Site><TimeZone><UTCOffset>5.5</UTCOffset></TimeZone></Site></HPXML>",
        encoding="utf-8",
    )
    assert _bench.resolve_resstock_start_time(hpxml, weather) == "2018-01-01T00:00:00+05:30"


def test_resolve_resstock_start_time_rejects_missing_offset_and_empty_weather(
    tmp_path: Path,
) -> None:
    hpxml = tmp_path / "home.xml"
    hpxml.write_text("<HPXML><Site/></HPXML>", encoding="utf-8")
    weather = tmp_path / "weather.csv"
    weather.write_text("date_time,temp\n", encoding="utf-8")
    with pytest.raises(_bench.MeasurementError):
        _bench.resolve_resstock_start_time(hpxml, weather)
    hpxml.write_text(
        "<HPXML><Site><TimeZone><UTCOffset>-5.0</UTCOffset></TimeZone></Site></HPXML>",
        encoding="utf-8",
    )
    with pytest.raises(_bench.MeasurementError):
        _bench.resolve_resstock_start_time(hpxml, weather)


def test_analyze_campaign_derives_verdict_formulas_and_pending_status() -> None:
    document = {
        "bench_pairs": [
            {
                "workload": "single_building/1_year",
                "wall": {
                    "ratio_median": 0.80,
                    "per_round_ratios": [0.80, 0.80, 0.80],
                    "fast_median": 8.0,
                    "accurate_median": 10.0,
                    "rounds": 3,
                },
                "rss": {
                    "ratio_median": 0.95,
                    "per_round_ratios": [0.95, 0.95, 0.95],
                    "fast_median": 95.0,
                    "accurate_median": 100.0,
                    "rounds": 3,
                },
            },
            {
                "workload": "rl_step/dwelling_step_single",
                "wall": {
                    "ratio_median": 0.92,
                    "per_round_ratios": [0.92, 0.92, 0.92],
                    "fast_median": 92.0,
                    "accurate_median": 100.0,
                    "rounds": 3,
                },
                "rss": {
                    "ratio_median": 1.00,
                    "per_round_ratios": [1.00, 1.00, 1.00],
                    "fast_median": 100.0,
                    "accurate_median": 100.0,
                    "rounds": 3,
                },
            },
        ],
        "fleet_pairs": [
            {
                "workload": "fleet/42@900s",
                "homes": 42,
                "threads": 8,
                "chunk_size": 64,
                "report_frequency": "hourly",
                "simulated_years": 1.0,
                "wall": {
                    "ratio_median": 0.90,
                    "per_round_ratios": [0.90, 0.90, 0.90],
                    "fast_median": 360.0,
                    "accurate_median": 400.0,
                    "rounds": 3,
                },
                "rss": {
                    "ratio_median": 1.0,
                    "per_round_ratios": [1.0, 1.0, 1.0],
                    "rounds": 3,
                },
                "cpu": {"fast_median": 320.0, "accurate_median": 360.0},
            }
        ],
    }
    analysis = _bench.analyze_campaign(document)
    assert analysis["j10_acceptance"]["complete"] is False
    assert analysis["retention_review"]["single_building/1_year"]["triggered"] is False
    assert analysis["retention_review"]["rl_step/dwelling_step_single"]["triggered"] is True
    formulas = analysis["utility_formulas"]["fleet/42@900s"]
    assert formulas["accurate"]["home_years_per_wall_hour"] == pytest.approx(
        42.0 / (400.0 / 3600.0)
    )
    assert analysis["energyplus_comparison"]["status"] == "pending"
    assert analysis["neutral_controls"]["threshold_ratio"] == 1.20
    assert analysis["neutral_controls"]["accepted_ratios"] == {}


def test_analyze_campaign_fails_on_empty_paired_rows() -> None:
    with pytest.raises(_bench.MeasurementError):
        _bench.analyze_campaign({})


def test_analyze_campaign_uses_simulated_horizon_and_measured_cpu() -> None:
    document = {
        "fleet_pairs": [
            {
                "workload": "fleet/10@900s",
                "homes": 10,
                "threads": 8,
                "simulated_years": 1.0 / 365.0,
                "wall": {
                    "ratio_median": 0.5,
                    "per_round_ratios": [0.5, 0.5, 0.5],
                    "fast_median": 36.5,
                    "accurate_median": 73.0,
                    "rounds": 3,
                },
                "rss": {
                    "ratio_median": 1.0,
                    "per_round_ratios": [1.0, 1.0, 1.0],
                    "rounds": 3,
                },
                "cpu": {"fast_median": 18.25, "accurate_median": 36.5},
            }
        ]
    }

    formulas = _bench.analyze_campaign(document)["utility_formulas"]["fleet/10@900s"]

    assert formulas["fast"]["home_years_per_wall_hour"] == pytest.approx(
        10.0 * 3600.0 / (365.0 * 36.5)
    )
    assert formulas["fast"]["cpu_hours_per_million_home_years"] == pytest.approx(
        1_000_000.0 * 18.25 / (10.0 / 365.0) / 3600.0
    )


def test_analyze_campaign_rejects_incomplete_round_summaries() -> None:
    document = {
        "bench_pairs": [
            {
                "workload": "single_building/1_year",
                "wall": {"ratio_median": 0.8, "rounds": 1},
                "rss": {"ratio_median": 0.9, "rounds": 3},
            }
        ]
    }

    with pytest.raises(_bench.MeasurementError, match="at least 3 paired rounds"):
        _bench.analyze_campaign(document)


def test_analyze_campaign_rejects_missing_per_round_ratios() -> None:
    document = {
        "bench_pairs": [
            {
                "workload": "single_building/1_year",
                "wall": {"ratio_median": 0.8, "rounds": 3},
                "rss": {"ratio_median": 0.9, "rounds": 3},
            }
        ]
    }

    with pytest.raises(_bench.MeasurementError, match="per_round_ratios"):
        _bench.analyze_campaign(document)


def test_analyze_campaign_rejects_ratio_median_that_disagrees_with_round_evidence() -> None:
    document = {
        "bench_pairs": [
            {
                "workload": "single_building/1_year",
                "wall": {
                    "ratio_median": 0.75,
                    "per_round_ratios": [0.7, 0.8, 0.9],
                    "rounds": 3,
                },
                "rss": {
                    "ratio_median": 0.9,
                    "per_round_ratios": [0.9, 0.9, 0.9],
                    "rounds": 3,
                },
            }
        ]
    }

    with pytest.raises(_bench.MeasurementError, match="ratio_median does not match"):
        _bench.analyze_campaign(document)


def test_analyze_campaign_does_not_accept_an_incomplete_workload_set() -> None:
    document = {
        "bench_pairs": [
            {
                "workload": "single_building/1_year",
                "wall": {
                    "ratio_median": 0.8,
                    "per_round_ratios": [0.8, 0.8, 0.8],
                    "rounds": 3,
                },
                "rss": {
                    "ratio_median": 0.9,
                    "per_round_ratios": [0.9, 0.9, 0.9],
                    "rounds": 3,
                },
            }
        ]
    }

    acceptance = _bench.analyze_campaign(document)["j10_acceptance"]

    assert acceptance["complete"] is False
    assert acceptance["passed"] is False
    assert any("missing affected workloads" in failure for failure in acceptance["failures"])


def test_analyze_campaign_rejects_malformed_paired_row() -> None:
    document = {
        "bench_pairs": [
            {
                "workload": "single_building/1_year",
                "wall": {
                    "ratio_median": 0.8,
                    "per_round_ratios": [0.8, 0.8, 0.8],
                    "rounds": 3,
                },
                "rss": {
                    "ratio_median": 0.9,
                    "per_round_ratios": [0.9, 0.9, 0.9],
                    "rounds": 3,
                },
            },
            {
                "workload": "rl_step/dwelling_step_single",
                "wall": {"ratio_median": 0.7, "rounds": 3},
            },
        ]
    }

    with pytest.raises(_bench.MeasurementError, match="wall and rss summaries"):
        _bench.analyze_campaign(document)


def test_analyze_campaign_rejects_missing_workload_name() -> None:
    document = {
        "bench_pairs": [
            {
                "wall": {"ratio_median": 0.8, "rounds": 3},
                "rss": {"ratio_median": 0.9, "rounds": 3},
            }
        ]
    }

    with pytest.raises(_bench.MeasurementError, match="workload name"):
        _bench.analyze_campaign(document)


def test_analyze_campaign_rejects_malformed_paired_section() -> None:
    document = {
        "bench_pairs": {
            "single_building/1_year": {
                "workload": "single_building/1_year",
                "wall": {"ratio_median": 0.8, "rounds": 3},
                "rss": {"ratio_median": 0.9, "rounds": 3},
            }
        },
        "corpus": {
            "nzertf_year1": {
                "workload": "corpus_b/nzertf_year1",
                "homes": 1,
                "simulated_years": 1.0,
                "wall": {
                    "ratio_median": 0.8,
                    "fast_median": 8.0,
                    "accurate_median": 10.0,
                    "rounds": 3,
                },
                "rss": {"ratio_median": 0.9, "rounds": 3},
                "cpu": {"fast_median": 7.0, "accurate_median": 9.0},
            }
        },
    }

    with pytest.raises(_bench.MeasurementError, match="bench_pairs must be a list"):
        _bench.analyze_campaign(document)


def test_j10_acceptance_rejects_nonpositive_ratios() -> None:
    with pytest.raises(_bench.MeasurementError, match="positive"):
        _bench.evaluate_j10_acceptance(
            [{"workload": "invalid", "wall_ratio": -0.5, "rss_ratio": 1.0}]
        )


def test_resolve_manifest_path_rejects_unknown_root_and_escaping_paths(
    tmp_path: Path,
) -> None:
    roots = {"cache": tmp_path}
    assert _bench.resolve_manifest_path({"root": "cache", "path": "a/b.csv"}, roots) == (
        tmp_path / "a/b.csv"
    )
    for entry in (
        {"root": "elsewhere", "path": "a/b.csv"},
        {"root": "cache", "path": "/etc/passwd"},
        {"root": "cache", "path": "../escape.csv"},
        {"root": "cache", "path": "a/../../escape.csv"},
        {"root": "cache"},
    ):
        with pytest.raises(_bench.MeasurementError):
            _bench.resolve_manifest_path(entry, roots)


def test_verify_manifest_file_rejects_corpus_drift(tmp_path: Path) -> None:
    path = tmp_path / "home.xml"
    path.write_text("canonical", encoding="utf-8")
    entry = {"sha256": "0deeb8fa1dbbee4c0dbe7f5e3c9183940139f26d22797ee8ab07c00557a4c2ff"}

    _bench._verify_manifest_file(path, entry)

    path.write_text("drifted", encoding="utf-8")
    with pytest.raises(_bench.MeasurementError, match="SHA-256 mismatch"):
        _bench._verify_manifest_file(path, entry)


def test_validate_bedrooms_override_rejects_hpxml_mismatch(tmp_path: Path) -> None:
    hpxml = tmp_path / "home.xml"
    hpxml.write_text(
        "<HPXML><BuildingSummary><BuildingConstruction>"
        "<NumberofBedrooms>3</NumberofBedrooms>"
        "</BuildingConstruction></BuildingSummary></HPXML>",
        encoding="utf-8",
    )

    _bench._validate_bedrooms_override(hpxml, 3.0)

    with pytest.raises(_bench.MeasurementError, match="bedrooms override"):
        _bench._validate_bedrooms_override(hpxml, 4.0)


def test_resolve_manifest_path_rejects_symlink_escape(tmp_path: Path) -> None:
    root = tmp_path / "cache"
    root.mkdir()
    outside = tmp_path / "outside.csv"
    outside.write_text("outside", encoding="utf-8")
    (root / "linked.csv").symlink_to(outside)

    with pytest.raises(_bench.MeasurementError, match="escapes corpus root"):
        _bench.resolve_manifest_path({"root": "cache", "path": "linked.csv"}, {"cache": root})


def _protocol_measurement(
    stdout: str,
    *,
    exit_code: int | None = 0,
    timed_out: bool = False,
    error: str | None = None,
    stderr: str = "",
    peak_rss_mib: float = 10.0,
) -> Any:
    return _bench.ProcessMeasurement(
        wall_s=1.0,
        cpu_user_s=0.1,
        cpu_sys_s=0.0,
        cpu_total_s=0.1,
        peak_rss_mib=peak_rss_mib,
        peak_rss_source="wait4_ru_maxrss_kib",
        exit_code=exit_code,
        timed_out=timed_out,
        error=error,
        stdout=stdout,
        stderr=stderr,
    )


def _command_options(command: list[str]) -> dict[str, str]:
    options: dict[str, str] = {}
    for index, token in enumerate(command):
        if token.startswith("--") and index + 1 < len(command):
            value = command[index + 1]
            if not value.startswith("--"):
                options[token[2:]] = value
    return options


def _protocol_payload(kind: str, mode: str, profile: str, command: list[str]) -> dict[str, Any]:
    options = _command_options(command)
    fast = profile == "fast"
    runtime_s = 9.0 if fast else 10.0
    construction_s = 0.1
    if kind == "python_child" and mode == "dwelling":
        return {
            "mode": "dwelling",
            "profile": profile,
            "construction_s": construction_s,
            "runtime_s": runtime_s,
            "total_s": construction_s + runtime_s,
            "hares_file": "fake-hares",
        }
    if mode == "measure":
        return {
            "mode": "measure",
            "profile": profile,
            "homes": 1,
            "steps": 100,
            "duration_s": 86_400,
            "time_res_s": 900,
            "construction_s": construction_s,
            "runtime_s": runtime_s,
            "total_s": construction_s + runtime_s,
            "peak_rss_kb": 1234,
        }
    if mode == "fleet":
        homes = 1
        spec_path = options.get("spec")
        if spec_path is not None and Path(spec_path).is_file():
            homes = len(json.loads(Path(spec_path).read_text(encoding="utf-8"))["homes"])
        payload: dict[str, Any] = {
            "mode": "fleet",
            "profile": profile,
            "homes": homes,
            "folded_homes": homes,
            "construction_s": construction_s,
            "runtime_s": runtime_s,
            "total_s": construction_s + runtime_s,
            "hares_file": "fake-hares",
        }
        if kind == "profile_sim":
            payload.update(
                {
                    "threads": int(options.get("threads", "8")),
                    "chunk_size": int(options.get("chunk-size", "64")),
                    "report_frequency": options.get("report-frequency", "hourly"),
                    "peak_rss_kb": 1234,
                }
            )
        return payload
    if mode == "retained":
        return {
            "mode": "retained",
            "profile": profile,
            "homes": int(options.get("homes", "1")),
            "build_s": 0.5,
            "baseline_rss_kb": 1000,
            "rss_kb": 1500,
            "peak_rss_kb": 1600,
            "per_dwelling_retained_kb": 250.0,
            "per_1000_live_homes_retained_gib": 0.25,
        }
    if mode == "allocations":
        return {
            "mode": "allocations",
            "profile": profile,
            "steps": int(options.get("steps", "100")),
            "settle_steps": int(options.get("settle-steps", "4")),
            "allocation_calls": 0,
            "allocation_calls_per_step": 0.0,
            "allocation_bytes_delta": 0,
            "allocation_bytes_per_step": 0.0,
            "peak_rss_kb": 1234,
        }
    if mode == "checkpoint":
        return {
            "mode": "checkpoint",
            "profile": profile,
            "prefix_steps": int(options.get("prefix-steps", "96")),
            "checkpoint_json_bytes": 15416,
            "checkpoint_postcard_bytes": 6012,
            "save_s": 0.0001,
            "deserialize_s": 0.0002,
            "restore_samples_s": [0.00005, 0.00006, 0.00004],
            "peak_rss_kb": 1234,
        }
    raise AssertionError(f"unexpected fake child mode {mode!r}")


def _fake_protocol_runner(recorded: list[dict[str, Any]]) -> Any:
    def runner(
        command: list[str],
        *,
        cwd: Path,
        timeout_s: float,
        env: dict[str, str] | None = None,
    ) -> Any:
        del cwd, timeout_s, env
        tokens = [str(part) for part in command]
        if "_python_child" in tokens:
            kind = "python_child"
            mode = tokens[tokens.index("--python-mode") + 1]
            profile = tokens[tokens.index("--profile") + 1]
        else:
            kind = "profile_sim"
            mode = tokens[1]
            profile = _command_options(tokens)["profile"]
        recorded.append(
            {
                "kind": kind,
                "mode": mode,
                "profile": profile,
                "command": tokens,
            }
        )
        payload = _protocol_payload(kind, mode, profile, tokens)
        return _protocol_measurement(
            json.dumps(payload),
            peak_rss_mib=5.0 if profile == "fast" else 10.0,
        )

    return runner


_EXPECTED_ROUND_PROFILES = ["fast", "accurate", "accurate", "fast", "fast", "accurate"]


def _assert_alternating_chunks(records: list[dict[str, Any]], context: str) -> None:
    assert len(records) % 6 == 0, f"{context}: {len(records)} calls"
    for offset in range(0, len(records), 6):
        assert [
            record["profile"] for record in records[offset : offset + 6]
        ] == _EXPECTED_ROUND_PROFILES, f"{context} chunk {offset // 6}"


def test_campaign_composes_paired_sections_and_alternating_round_order(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    recorded: list[dict[str, Any]] = []
    monkeypatch.setattr(_bench, "_run_command", _fake_protocol_runner(recorded))
    captured_features: list[list[str]] = []

    def fake_collect(*, build_features: list[str]) -> dict[str, Any]:
        captured_features.append(list(build_features))
        return {
            **_metadata_fixture(),
            "git_dirty": True,
            "build_features": list(build_features),
        }

    monkeypatch.setattr(_bench, "collect_host_metadata", fake_collect)
    output = tmp_path / "campaign.json"
    args = _bench.build_parser().parse_args(
        [
            "campaign",
            "--output",
            str(output),
            "--rounds",
            "3",
            "--phases",
            "single,fleet,retained,allocations,checkpoint",
            "--profile-sim",
            str(tmp_path / "profile_sim"),
            "--profile-sim-alloc",
            str(tmp_path / "profile_sim-alloc"),
            "--retained-homes",
            "2",
            "--build-features",
            "profiling,observe",
        ]
    )

    assert _bench.run_campaign(args) == 0
    document = json.loads(output.read_text(encoding="utf-8"))

    assert captured_features == [["profiling", "observe"]]
    assert document["metadata"]["git_dirty"] is True
    assert document["metadata"]["build_features"] == ["profiling", "observe"]
    assert [row["workload"] for row in document["profile_sim_pairs"]] == [
        "single_building/30_day@30s",
        "single_building/30_day@60s",
        "single_building/30_day@900s",
        "single_building/1_year@30s",
        "single_building/1_year@60s",
        "single_building/1_year@900s",
    ]
    assert [row["workload"] for row in document["fleet_pairs"]] == [
        "fleet/10@900s",
        "fleet/100@900s",
        "fleet/1000@900s",
    ]
    assert [row["homes"] for row in document["fleet_pairs"]] == [10, 100, 1000]
    for row in document["fleet_pairs"]:
        for profile in ("fast", "accurate"):
            payload = row["per_profile"][profile][0]["payload"]
            assert payload["mode"] == "fleet"
            assert payload["profile"] == profile
            assert payload["homes"] == row["homes"]
            assert payload["folded_homes"] == row["homes"]
    assert document["retained_pairs"][0]["workload"] == "retained_memory"
    assert document["retained_pairs"][0]["homes"] == 2
    assert document["retained_pairs"][0]["per_dwelling_retained_kb"] == {
        "fast": [250.0, 250.0, 250.0],
        "accurate": [250.0, 250.0, 250.0],
    }
    assert set(document["allocation_census"]) == {"accurate", "fast"}
    for profile, rows in document["allocation_census"].items():
        assert len(rows) == 3
        assert all(row["profile"] == profile for row in rows)
        assert all(row["allocation_calls_per_step"] == 0.0 for row in rows)
    checkpoint = document["checkpoint_pairs"][0]
    assert checkpoint["workload"] == "checkpoint"
    for profile in ("fast", "accurate"):
        item = checkpoint["per_profile"][profile][0]
        assert item["checkpoint_json_bytes"] == 15416
        assert item["checkpoint_postcard_bytes"] == 6012
        assert item["save_s"] == 0.0001
        assert item["deserialize_s"] == 0.0002
        assert item["restore_median_s"] == 0.00005
    assert document["neutral_controls"]["threshold_ratio"] == 1.20
    assert document["neutral_controls"]["accepted_ratios"] == {}

    by_mode: dict[str, list[dict[str, Any]]] = {}
    for record in recorded:
        by_mode.setdefault(record["mode"], []).append(record)
    assert len(by_mode["measure"]) == 36
    assert len(by_mode["fleet"]) == 18
    assert len(by_mode["retained"]) == 6
    assert len(by_mode["allocations"]) == 6
    assert len(by_mode["checkpoint"]) == 6
    for mode, records in by_mode.items():
        _assert_alternating_chunks(records, mode)
    for record in recorded:
        options = _command_options(record["command"])
        assert options["profile"] == record["profile"]
        assert record["kind"] == "profile_sim"


def test_paired_python_child_uses_protocol_payload_and_alternating_order(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    recorded: list[dict[str, Any]] = []
    monkeypatch.setattr(_bench, "_run_command", _fake_protocol_runner(recorded))
    output = tmp_path / "campaign.json"
    args = _bench.build_parser().parse_args(
        ["campaign", "--output", str(output), "--timeout-s", "5"]
    )
    spec = {
        "homes": [
            {
                "hpxml": "home.xml",
                "schedule": None,
                "weather": "weather.csv",
                "bldg_id": 1,
                "defaults": "defaults",
                "start_time": "2018-01-01T00:00:00-07:00",
                "duration_s": 86_400,
                "time_res_s": 900,
                "warmup_max_days": 25,
                "weather_year": "actual",
            },
            {
                "hpxml": "home2.xml",
                "schedule": None,
                "weather": "weather.csv",
                "bldg_id": 2,
                "defaults": "defaults",
                "start_time": "2018-01-01T00:00:00-07:00",
                "duration_s": 86_400,
                "time_res_s": 900,
                "warmup_max_days": 25,
                "weather_year": "actual",
            },
        ],
        "alignment": "local_clock",
        "threads": 8,
        "chunk_size": 64,
    }

    summary = _bench._paired_python_child(
        args=args,
        mode="fleet",
        workload="python_fleet",
        spec=spec,
        rounds=3,
    )

    assert summary["workload"] == "python_fleet"
    assert len(recorded) == 6
    assert all(record["kind"] == "python_child" for record in recorded)
    assert all(record["mode"] == "fleet" for record in recorded)
    _assert_alternating_chunks(recorded, "python_child")
    for profile in ("fast", "accurate"):
        for item in summary["per_profile"][profile]:
            payload = item["payload"]
            assert payload["mode"] == "fleet"
            assert payload["profile"] == profile
            assert payload["homes"] == 2
            assert payload["folded_homes"] == 2
            assert item["wall_s"] == (9.0 if profile == "fast" else 10.0)
    expected_command = [
        sys.executable,
        str(_SCRIPTS_DIR / "bench_physics_profiles.py"),
    ]
    for record in recorded:
        assert record["command"][:2] == expected_command


def test_profile_sim_child_protocol_round_trips_across_a_process_boundary(
    tmp_path: Path,
) -> None:
    script = tmp_path / "python-fake-profile-sim"
    script.write_text(
        "#!/usr/bin/env python3\n"
        "import json, sys\n"
        "from pathlib import Path\n"
        "mode = sys.argv[1]\n"
        "args = sys.argv[2:]\n"
        "options = {}\n"
        "for index, token in enumerate(args):\n"
        "    if token in ('--profile', '--resolved-profile', '--spec'):\n"
        "        options[token[2:]] = args[index + 1]\n"
        "profile = options.get('resolved-profile', options.get('profile', 'accurate'))\n"
        "if mode == 'measure':\n"
        "    payload = {'mode': 'measure', 'profile': profile, 'homes': 1,"
        " 'steps': 10, 'duration_s': 3600, 'time_res_s': 900,"
        " 'construction_s': 0.1, 'runtime_s': 1.0, 'total_s': 1.1,"
        " 'peak_rss_kb': 1}\n"
        "elif mode == 'fleet':\n"
        "    homes = len(json.loads(Path(options['spec']).read_text())['homes'])\n"
        "    payload = {'mode': 'fleet', 'profile': profile, 'homes': homes,"
        " 'folded_homes': homes, 'threads': 8, 'chunk_size': 64,"
        " 'report_frequency': 'hourly', 'construction_s': 0.1,"
        " 'runtime_s': 1.0, 'total_s': 1.1, 'peak_rss_kb': 1}\n"
        "else:\n"
        "    raise SystemExit('unexpected mode')\n"
        "print(json.dumps(payload))\n",
        encoding="utf-8",
    )
    script.chmod(0o755)
    spec = tmp_path / "spec.json"
    spec.write_text(
        json.dumps({"homes": [{"hpxml": "a.xml"}, {"hpxml": "b.xml"}]}),
        encoding="utf-8",
    )

    measurement, payload = _bench._run_profile_sim_child(
        binary=script,
        mode="fleet",
        profile="fast",
        args=["--profile", "fast", "--spec", str(spec)],
        timeout_s=5.0,
    )
    assert measurement.exit_code == 0
    assert payload["mode"] == "fleet"
    assert payload["profile"] == "fast"
    assert payload["homes"] == 2
    assert payload["folded_homes"] == 2

    with pytest.raises(_bench.MeasurementError, match="does not match 'fast'"):
        _bench._run_profile_sim_child(
            binary=script,
            mode="fleet",
            profile="fast",
            args=[
                "--profile",
                "fast",
                "--resolved-profile",
                "accurate",
                "--spec",
                str(spec),
            ],
            timeout_s=5.0,
        )


_FAKE_HARES_MODULE = (
    "import os, re\n"
    "class SimulationConfig:\n"
    "    def __init__(self, profile):\n"
    "        self.physics_profile = profile\n"
    "    @classmethod\n"
    "    def from_toml(cls, text):\n"
    '        match = re.search(r\'physics_profile = "([^"]+)"\', text)\n'
    "        return cls(match.group(1) if match else 'accurate')\n"
    "class DwellingConfig:\n"
    "    def __init__(self, hpxml, schedule, weather, config, *, bldg_id=1,"
    " defaults=None, **extra):\n"
    "        self.config = config\n"
    "class Dwelling:\n"
    "    @classmethod\n"
    "    def from_hpxml(cls, hpxml, schedule, weather, config, *, bldg_id=1,"
    " defaults=None, **extra):\n"
    "        return cls(config)\n"
    "    def __init__(self, config):\n"
    "        self._config = config\n"
    "    def initialize(self):\n"
    "        pass\n"
    "    def resolved_model(self):\n"
    "        profile = os.environ.get('FAKE_RESOLVED_PROFILE') or self._config.physics_profile\n"
    "        return {'physics': {'profile': profile}}\n"
    "    def simulate(self):\n"
    "        pass\n"
    "class Fleet:\n"
    "    @classmethod\n"
    "    def from_buildings(cls, configs, *, alignment=None):\n"
    "        return cls(configs)\n"
    "    def __init__(self, configs):\n"
    "        self._configs = configs\n"
    "    def simulate(self, report, *, n_threads=8, chunk_size=64, raise_on_failure=None):\n"
    "        return type('Result', (), {'n_succeeded': len(self._configs)})()\n"
    "class FleetReport:\n"
    "    def __init__(self, *args, **kwargs):\n"
    "        pass\n"
    "class Selection:\n"
    "    @staticmethod\n"
    "    def verbosity(value):\n"
    "        return value\n"
    "class Frequency:\n"
    "    @staticmethod\n"
    "    def hourly():\n"
    "        return 'hourly'\n"
    "class Alignment:\n"
    "    @staticmethod\n"
    "    def local_clock():\n"
    "        return 'local_clock'\n"
)


def test_python_child_protocol_round_trips_across_processes_with_resolved_profile(
    tmp_path: Path,
) -> None:
    fake_site = tmp_path / "fake_site"
    hares_package = fake_site / "hares"
    hares_package.mkdir(parents=True)
    (hares_package / "__init__.py").write_text(_FAKE_HARES_MODULE, encoding="utf-8")
    script = _SCRIPTS_DIR / "bench_physics_profiles.py"
    existing_pythonpath = os.environ.get("PYTHONPATH", "")
    base_env = {
        **os.environ,
        "PYTHONPATH": os.pathsep.join(
            part for part in (str(fake_site), existing_pythonpath) if part
        ),
    }

    def run_child(
        mode: str,
        profile: str,
        spec: dict[str, Any],
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        spec_path = tmp_path / f"{mode}-{profile}-spec.json"
        spec_path.write_text(json.dumps(spec), encoding="utf-8")
        env = {**base_env, **(extra_env or {})}
        return subprocess.run(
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
            cwd=_REPO_ROOT,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    dwelling_spec = {
        "hpxml": "home.xml",
        "schedule": None,
        "weather": "weather.csv",
        "defaults": "defaults",
        "bldg_id": 1,
        "start_time": "2018-01-01T00:00:00-07:00",
        "duration_s": 86_400,
        "time_res_s": 900,
    }
    dwelling = run_child("dwelling", "fast", dwelling_spec)
    assert dwelling.returncode == 0, dwelling.stderr
    dwelling_payload = _bench.parse_profile_sim_output(dwelling.stdout, "dwelling", "fast")
    assert dwelling_payload["profile"] == "fast"
    assert dwelling_payload["runtime_s"] >= 0.0

    fleet_spec = {
        "homes": [
            {
                "hpxml": "home.xml",
                "schedule": None,
                "weather": "weather.csv",
                "defaults": "defaults",
                "bldg_id": 1,
                "start_time": "2018-01-01T00:00:00-07:00",
                "duration_s": 86_400,
                "time_res_s": 900,
                "warmup_max_days": 25,
                "weather_year": "actual",
            },
            {
                "hpxml": "home2.xml",
                "schedule": None,
                "weather": "weather.csv",
                "defaults": "defaults",
                "bldg_id": 2,
                "start_time": "2018-01-01T00:00:00-07:00",
                "duration_s": 86_400,
                "time_res_s": 900,
                "warmup_max_days": 25,
                "weather_year": "actual",
            },
        ],
        "alignment": "local_clock",
        "threads": 8,
        "chunk_size": 64,
    }
    fleet = run_child("fleet", "accurate", fleet_spec)
    assert fleet.returncode == 0, fleet.stderr
    fleet_payload = _bench.parse_profile_sim_output(fleet.stdout, "fleet", "accurate")
    assert fleet_payload["profile"] == "accurate"
    assert fleet_payload["homes"] == 2
    assert fleet_payload["folded_homes"] == 2

    mismatch = run_child(
        "fleet",
        "fast",
        fleet_spec,
        {"FAKE_RESOLVED_PROFILE": "accurate"},
    )
    assert mismatch.returncode != 0
    assert "physics profile mismatch in Python fleet child" in mismatch.stderr
    assert "requested 'fast', got 'accurate'" in mismatch.stderr


def test_run_command_names_timeout_nonzero_and_spawn_failures(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        _bench,
        "run_measured_process",
        lambda *_args, **_kwargs: _protocol_measurement("", exit_code=None, timed_out=True),
    )
    with pytest.raises(_bench.MeasurementError, match="command timed out after 7.5s"):
        _bench._run_command(["fake"], cwd=tmp_path, timeout_s=7.5)

    monkeypatch.setattr(
        _bench,
        "run_measured_process",
        lambda *_args, **_kwargs: _protocol_measurement(
            "", exit_code=3, stderr="engine fragment\nboom\n"
        ),
    )
    with pytest.raises(_bench.MeasurementError, match="command exited 3: fake") as excinfo:
        _bench._run_command(["fake"], cwd=tmp_path, timeout_s=7.5)
    assert "boom" in str(excinfo.value)

    monkeypatch.setattr(
        _bench,
        "run_measured_process",
        lambda *_args, **_kwargs: _protocol_measurement(
            "", exit_code=None, error="No such file or directory"
        ),
    )
    with pytest.raises(_bench.MeasurementError, match="failed to start"):
        _bench._run_command(["fake"], cwd=tmp_path, timeout_s=7.5)
