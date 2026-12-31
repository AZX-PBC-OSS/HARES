"""Pure unit tests for scripts/bench_physics_profiles.py.

The suite covers only the runner's deterministic math and parsing: paired
alternating ratio medians, MAD/IQR spread, utility formulas, the retention
review trigger, J-10 acceptance, metadata formatting, and fail-closed input
handling. It contains no wall-clock assertions and measures no processes.
"""

from __future__ import annotations

import math
import sys
from pathlib import Path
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


def test_parse_profile_sim_output_reads_last_json_line() -> None:
    payload = _bench.parse_profile_sim_output(
        'noise\n{"mode":"measure","profile":"fast","runtime_s":1.5}\n', "measure"
    )
    assert payload["profile"] == "fast"
    assert payload["runtime_s"] == 1.5


def test_parse_profile_sim_output_fails_closed_on_bad_output() -> None:
    with pytest.raises(_bench.MeasurementError):
        _bench.parse_profile_sim_output("", "measure")
    with pytest.raises(_bench.MeasurementError):
        _bench.parse_profile_sim_output("not json", "measure")
    with pytest.raises(_bench.MeasurementError):
        _bench.parse_profile_sim_output('{"mode":"fleet"}', "measure")
    with pytest.raises(_bench.MeasurementError):
        _bench.parse_profile_sim_output('{"mode":"measure","runtime_s":NaN}', "measure")
    with pytest.raises(_bench.MeasurementError):
        _bench.parse_profile_sim_output('{"mode":"measure","samples":[1.0,Infinity]}', "measure")


def test_parse_profile_sim_output_rejects_incomplete_fleet() -> None:
    with pytest.raises(_bench.MeasurementError, match="completed 41 of 42 homes"):
        _bench.parse_profile_sim_output('{"mode":"fleet","homes":42,"folded_homes":41}', "fleet")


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
    assert "build_features: profiling" in lines
    assert "host_load_before: 0.10 0.20 0.30" in lines
    assert "host_load_after: 0.40 0.50 0.60" in lines
    assert "physical_cores: 8" in lines


def test_host_metadata_lines_require_every_field() -> None:
    metadata = _metadata_fixture()
    del metadata["rss_method"]
    with pytest.raises(_bench.MeasurementError):
        _bench.host_metadata_lines(metadata)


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
