"""Behavioural tests for scripts/eplus_warmup.py.

The parsers must read the exact EnergyPlus .eio/.err warm-up formats, fail
closed on malformed or missing evidence, and report the combined convergence
verdict without letting a Pass table mask a severe non-convergence warning.
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SCRIPTS_DIR = _REPO_ROOT / "scripts"
sys.path.insert(0, str(_SCRIPTS_DIR))
import eplus_warmup as _sut  # noqa: E402

sys.path.pop(0)

_CONVERGENCE_HEADER = (
    "! <Warmup Convergence Information>,Zone Name,Environment Type/Name,Average Warmup "
    "Temperature Difference {deltaC},Std Dev Warmup Temperature Difference {deltaC},Max "
    "Temperature Pass/Fail Convergence,Min Temperature Pass/Fail Convergence,Average Warmup "
    "Load Difference {W},Std Dev Warmup Load Difference {W},Heating Load Pass/Fail "
    "Convergence,Cooling Load Pass/Fail Convergence"
)
_DETAILED_HEADER = (
    "! <Warmup Convergence Information - Detailed>,Zone Name,Time Step,Hour of Day,Warmup "
    "Temperature Difference {deltaC},Warmup Load Difference {W}"
)


def _row(
    zone: str,
    environment: str = "RunPeriod: Run Period 1",
    max_temp: str = "Pass",
    min_temp: str = "Pass",
    heating: str = "Pass",
    cooling: str = "Pass",
    avg_temp: str = "0.12",
    std_temp: str = "0.03",
    avg_load: str = "0.01",
    std_load: str = "0.002",
) -> str:
    return (
        f" Warmup Convergence Information,{zone},{environment},{avg_temp},{std_temp},"
        f"{max_temp},{min_temp},{avg_load},{std_load},{heating},{cooling}"
    )


def _eio(
    days: int = 12,
    rows: list[str] | None = None,
    *,
    details: list[str] | None = None,
) -> str:
    if rows is None:
        rows = [_row("conditioned space"), _row("attic - vented")]
    lines = [f"Environment:WarmupDays,{days:3d}", _CONVERGENCE_HEADER, *rows]
    if details is not None:
        lines = [_DETAILED_HEADER, *details, *lines]
    return "\n".join(lines) + "\n"


def _severe_block(
    zone: str,
    days: int = 25,
    *,
    max_temp: tuple[float, float, str] = (0.61, 0.4, "Fail"),
    min_temp: tuple[float, float, str] = (0.21, 0.4, "Pass"),
    heat: tuple[float, float, str] = (0.09, 0.04, "Fail"),
    cool: tuple[float, float, str] = (0.01, 0.04, "Pass"),
) -> str:
    return "\n".join(
        [
            '   ** Severe  ** CheckWarmupConvergence: Loads Initialization, Zone="'
            f'{zone}" did not converge after {days} warmup days.',
            "   **   ~~~   ** See Warmup Convergence Information in .eio file for details.",
            '   **   ~~~   ** ...Environment(RunPeriod)="Run Period 1"',
            f"   **   ~~~   ** ..Max Temp Comparison = {max_temp[0]} vs Temperature "
            f"Convergence Tolerance={max_temp[1]} - {max_temp[2]} Convergence",
            f"   **   ~~~   ** ..Min Temp Comparison = {min_temp[0]} vs Temperature "
            f"Convergence Tolerance={min_temp[1]} - {min_temp[2]} Convergence",
            f"   **   ~~~   ** ..Max Heat Load Comparison = {heat[0]} vs Loads "
            f"Convergence Tolerance={heat[1]} - {heat[2]} Convergence",
            f"   **   ~~~   ** ..Max Cool Load Comparison = {cool[0]} vs Loads "
            f"Convergence Tolerance={cool[1]} - {cool[2]} Convergence",
        ]
    )


def test_parse_converged_eio_rows() -> None:
    eio = _sut.parse_eio_text(_eio(days=12), source="converged.eio")

    assert eio.days_run == 12
    assert len(eio.zones) == 2
    assert eio.zones[0].zone_name == "conditioned space"
    assert eio.zones[0].environment == "RunPeriod: Run Period 1"
    assert eio.zones[0].average_temperature_diff_c == pytest.approx(0.12)
    assert eio.zones[0].max_temperature_converged is True
    assert eio.zones[0].min_temperature_converged is True
    assert eio.zones[0].heating_load_converged is True
    assert eio.zones[0].cooling_load_converged is True
    assert eio.zones[0].passed is True
    assert eio.zones[0].failing_checks == ()


def test_nonconverged_table_marks_failing_zone_and_check(tmp_path: Path) -> None:
    eio_text = _eio(
        days=31,
        rows=[
            _row("conditioned space"),
            _row("attic - vented", heating="Fail"),
        ],
    )
    eio_path = tmp_path / "eplusout.eio"
    err_path = tmp_path / "eplusout.err"
    eio_path.write_text(eio_text, encoding="utf-8")
    err_path.write_text("   ** Warning ** unrelated warning\n", encoding="utf-8")

    summary = _sut.parse_warmup(eio_path, err_path)

    assert summary.days_run == 31
    assert summary.converged is False
    assert summary.failing_zones == ("attic - vented",)
    assert summary.failing_checks == ("heating_load",)


def test_severe_err_extracts_zone_cap_and_four_comparisons(tmp_path: Path) -> None:
    eio_path = tmp_path / "eplusout.eio"
    err_path = tmp_path / "eplusout.err"
    eio_path.write_text(
        _eio(days=30, rows=[_row("conditioned space", heating="Fail")]), encoding="utf-8"
    )
    err_text = (
        _severe_block("conditioned space", 30)
        + "\n   ** Severe  ** CheckWarmupConvergence: User supplied maximum warmup days=30 "
        "is insufficient.\n"
        + "   **   ~~~   ** Suggest setting maximum number of warmup days to at least 25.\n"
    )
    err_path.write_text(err_text, encoding="utf-8")

    err = _sut.parse_err_text(err_text, source="eplusout.err")

    assert err.severe_message_count == 2
    assert err.cap_insufficient is True
    assert err.cap_insufficient_days == 30
    assert len(err.severe_warnings) == 1
    warning = err.severe_warnings[0]
    assert warning.zone_name == "conditioned space"
    assert warning.warmup_days == 30
    assert len(warning.comparisons) == 4
    assert [item.name for item in warning.comparisons] == [
        "max_temperature",
        "min_temperature",
        "max_heat_load",
        "max_cool_load",
    ]
    max_temp = warning.comparison("max_temperature")
    assert max_temp is not None
    assert max_temp.value == pytest.approx(0.61)
    assert max_temp.tolerance == pytest.approx(0.4)
    assert max_temp.converged is False
    assert warning.comparison("min_temperature") == _sut.SevereWarmupComparison(
        "min_temperature", 0.21, 0.4, True
    )
    assert [item.name for item in warning.failed_comparisons] == [
        "max_temperature",
        "max_heat_load",
    ]

    summary = _sut.parse_warmup(eio_path, err_path)
    assert summary.converged is False
    assert summary.cap_insufficient is True
    assert summary.severe_message_count == 2
    assert summary.severe_warnings == (warning,)


def test_severe_warning_overrides_an_all_pass_eio_table(tmp_path: Path) -> None:
    eio_path = tmp_path / "eplusout.eio"
    err_path = tmp_path / "eplusout.err"
    eio_path.write_text(_eio(days=25, rows=[_row("conditioned space")]), encoding="utf-8")
    err_path.write_text(_severe_block("conditioned space", 25), encoding="utf-8")

    summary = _sut.parse_warmup(eio_path, err_path)

    assert summary.converged is False
    assert summary.failing_zones == ("conditioned space",)
    assert "max_heat_load" in summary.failing_checks


def test_detailed_rows_are_parsed_without_changing_summary() -> None:
    plain = _sut.parse_eio_text(_eio(days=12), source="plain.eio")
    detail_rows = [
        " Warmup Convergence Information - Detailed, conditioned space, 1, 1, 0.25, 5.0",
        " Warmup Convergence Information - Detailed, attic - vented, 4, 24, 0.15, 2.0",
    ]
    detailed = _sut.parse_eio_text(_eio(days=12, details=detail_rows), source="detail.eio")

    assert detailed.days_run == plain.days_run
    assert detailed.zones == plain.zones
    assert len(detailed.detailed_rows) == 2
    assert detailed.detailed_rows[0].zone_name == "conditioned space"
    assert detailed.detailed_rows[0].time_step == 1
    assert detailed.detailed_rows[0].hour_of_day == 1
    assert detailed.detailed_rows[0].temperature_difference_c == pytest.approx(0.25)
    assert detailed.detailed_rows[0].load_difference_w == pytest.approx(5.0)
    assert detailed.detailed_rows[1].hour_of_day == 24


@pytest.mark.parametrize(
    ("eio_text", "pattern"),
    [
        (
            _CONVERGENCE_HEADER + "\n" + _row("conditioned space") + "\n",
            "missing Environment:WarmupDays",
        ),
        (
            "Environment:WarmupDays, 12\n",
            "missing Warmup Convergence Information header",
        ),
        (
            "Environment:WarmupDays, 12\n! <Warmup Convergence Information>,Zone Name\n"
            + _row("conditioned space"),
            "unexpected warm-up convergence header columns",
        ),
        (
            "Environment:WarmupDays, 12\n"
            + _CONVERGENCE_HEADER
            + "\n Warmup Convergence Information,conditioned space,RunPeriod: X,"
            "0.1,0.2,Pass,Pass\n",
            "must have 11 fields",
        ),
        (
            "Environment:WarmupDays, 12\n"
            + _CONVERGENCE_HEADER
            + "\n"
            + _row("conditioned space", max_temp="pass")
            + "\n",
            "must be Pass or Fail",
        ),
        (
            "Environment:WarmupDays, 12\nEnvironment:WarmupDays, 13\n"
            + _CONVERGENCE_HEADER
            + "\n"
            + _row("conditioned space")
            + "\n",
            "duplicate Environment:WarmupDays",
        ),
        (
            "Environment:WarmupDays, 12\n"
            + _CONVERGENCE_HEADER
            + "\n"
            + _row("conditioned space")
            + "\n"
            + _row("conditioned space")
            + "\n",
            "duplicate warm-up convergence row",
        ),
        (
            " Warmup Convergence Information,conditioned space,RunPeriod: X,"
            "0.1,0.2,Pass,Pass,0.1,0.2,Pass,Pass\n" + _CONVERGENCE_HEADER + "\n",
            "row before its header",
        ),
        (
            " Warmup Convergence Information - Detailed, conditioned space, 1, 1, 0.1, 1.0\n"
            + _eio(),
            "detailed warm-up row before its header",
        ),
    ],
    ids=[
        "missing-days",
        "missing-header",
        "bad-header",
        "bad-row-width",
        "bad-pass-fail",
        "duplicate-days",
        "duplicate-zone",
        "row-before-header",
        "detailed-row-before-header",
    ],
)
def test_malformed_eio_fails_closed(eio_text: str, pattern: str) -> None:
    with pytest.raises(_sut.WarmupParseError, match=pattern):
        _sut.parse_eio_text(eio_text, source="bad.eio")


@pytest.mark.parametrize(
    ("err_text", "pattern"),
    [
        (
            "   **   ~~~   ** ..Max Temp Comparison = 0.5 vs Temperature Convergence "
            "Tolerance=0.4 - Fail Convergence\n",
            "without a preceding",
        ),
        (
            _severe_block("zone").replace(
                "   **   ~~~   ** ..Max Cool Load Comparison = 0.01 vs Loads "
                "Convergence Tolerance=0.04 - Pass Convergence",
                "",
            ),
            "missing comparisons: max_cool_load",
        ),
        (
            _severe_block("zone").replace(
                "..Max Temp Comparison = 0.61 vs Temperature Convergence "
                "Tolerance=0.4 - Fail Convergence",
                "..Max Temp Comparison = not-a-number vs Temperature Convergence "
                "Tolerance=0.4 - Fail Convergence",
            ),
            "not a number",
        ),
        (
            _severe_block("zone")
            + "\n   **   ~~~   ** ..Max Temp Comparison = 0.5 vs Temperature Convergence "
            "Tolerance=0.4 - Fail Convergence",
            "duplicate max_temperature",
        ),
    ],
    ids=["orphan-comparison", "missing-comparison", "bad-value", "duplicate-comparison"],
)
def test_malformed_err_fails_closed(err_text: str, pattern: str) -> None:
    with pytest.raises(_sut.WarmupParseError, match=pattern):
        _sut.parse_err_text(err_text, source="bad.err")


def test_unrelated_warning_continuations_are_not_warmup_comparisons() -> None:
    err_text = (
        "   ** Warning ** CheckGeometry: surface height mismatch\n"
        "   **   ~~~   ** ..which does not match its construction height.\n"
        + _severe_block("conditioned space")
        + "\n   ** Warning ** SurfaceGeometry: unrelated notice\n"
        "   **   ~~~   ** ..which does not match its construction height.\n"
        "   **   ~~~   ** ..Geometry Comparison is not a warm-up value.\n"
    )

    err = _sut.parse_err_text(err_text, source="eplusout.err")

    assert err.severe_message_count == 1
    assert len(err.severe_warnings) == 1
    assert [item.name for item in err.severe_warnings[0].comparisons] == [
        "max_temperature",
        "min_temperature",
        "max_heat_load",
        "max_cool_load",
    ]


def test_missing_files_fail_closed(tmp_path: Path) -> None:
    with pytest.raises(_sut.WarmupParseError, match="cannot read .eio"):
        _sut.parse_eio(tmp_path / "absent.eio")
    with pytest.raises(_sut.WarmupParseError, match="cannot read .err"):
        _sut.parse_err(tmp_path / "absent.err")


def test_parse_warmup_selects_run_period_from_multi_environment_output(tmp_path: Path) -> None:
    eio_text = (
        "\n".join(
            [
                (
                    "Environment,Winter Design Day,SizingPeriod:DesignDay,"
                    "01/21,01/21,WinterDesignDay,1"
                ),
                "Environment:WarmupDays,  6",
                _CONVERGENCE_HEADER,
                _row(
                    "conditioned space",
                    environment="SizingPeriod: Winter Design Day",
                    max_temp="Fail",
                ),
                _row("attic - vented", environment="SizingPeriod: Winter Design Day"),
                "Environment,Run Period 1,WeatherFileRunPeriod,01/01/2018,12/31/2018,Monday,365",
                "Environment:WarmupDays, 12",
                _row("conditioned space", environment="RunPeriod: Run Period 1"),
                _row("attic - vented", environment="RunPeriod: Run Period 1"),
            ]
        )
        + "\n"
    )
    err_text = (
        _severe_block("conditioned space", days=25).replace(
            '...Environment(RunPeriod)="Run Period 1"',
            '...Environment(SizingPeriod)="Winter Design Day"',
        )
        + "\n"
    )
    eio_path = tmp_path / "eplusout.eio"
    err_path = tmp_path / "eplusout.err"
    eio_path.write_text(eio_text, encoding="utf-8")
    err_path.write_text(err_text, encoding="utf-8")

    summary = _sut.parse_warmup(eio_path, err_path)

    assert summary.days_run == 12
    assert summary.converged is True
    run_period_zones = [
        zone for zone in summary.zones if zone.environment == "RunPeriod: Run Period 1"
    ]
    assert {zone.zone_name for zone in run_period_zones} == {
        "conditioned space",
        "attic - vented",
    }
    assert all(zone.passed for zone in run_period_zones)


_MULTI_ENVIRONMENT_EIO = (
    "\n".join(
        [
            "Environment,Winter Design Day,SizingPeriod:DesignDay,"
            "01/21,01/21,WinterDesignDay,1",
            "Environment:WarmupDays,  6",
            _CONVERGENCE_HEADER,
            _row(
                "conditioned space",
                environment="SizingPeriod: Winter Design Day",
                max_temp="Fail",
            ),
            "Environment,Run Period 1,WeatherFileRunPeriod,01/01/2018,12/31/2018,Monday,365",
            "Environment:WarmupDays, 12",
            _row("conditioned space", environment="RunPeriod: Run Period 1"),
        ]
    )
    + "\n"
)


def test_sizing_only_eio_without_run_period_fails_closed() -> None:
    eio_text = (
        "\n".join(
            [
                "Environment,Winter Design Day,SizingPeriod:DesignDay,"
                "01/21,01/21,WinterDesignDay,1",
                "Environment:WarmupDays,  6",
                _CONVERGENCE_HEADER,
                _row("conditioned space", environment="SizingPeriod: Winter Design Day"),
            ]
        )
        + "\n"
    )

    with pytest.raises(_sut.WarmupParseError, match="no RunPeriod"):
        _sut.parse_eio_text(eio_text, source="sizing-only.eio")


def test_sizing_period_severe_warning_not_counted_as_unrelated(tmp_path: Path) -> None:
    eio_path = tmp_path / "eplusout.eio"
    err_path = tmp_path / "eplusout.err"
    eio_path.write_text(_MULTI_ENVIRONMENT_EIO, encoding="utf-8")
    err_path.write_text(
        _severe_block("conditioned space", days=25).replace(
            '...Environment(RunPeriod)="Run Period 1"',
            '...Environment(SizingPeriod)="Winter Design Day"',
        )
        + "\n",
        encoding="utf-8",
    )

    summary = _sut.parse_warmup(eio_path, err_path)

    assert summary.converged is True
    assert summary.severe_warnings == ()
    assert len(summary.sizing_severe_warnings) == 1
    assert summary.severe_message_count == 1
    assert summary.warmup_severe_count == 1
    assert summary.unrelated_severe_count == 0


def test_multiple_sizing_cap_messages_are_not_counted_as_unrelated(tmp_path: Path) -> None:
    eio_path = tmp_path / "eplusout.eio"
    err_path = tmp_path / "eplusout.err"
    eio_path.write_text(
        "\n".join(
            [
                "Environment,Winter Design Day,SizingPeriod:DesignDay,01/21,01/21,Winter,1",
                "Environment:WarmupDays, 10",
                _CONVERGENCE_HEADER,
                _row("conditioned space", environment="SizingPeriod: Winter Design Day"),
                "Environment,Summer Design Day,SizingPeriod:DesignDay,07/21,07/21,Summer,1",
                "Environment:WarmupDays, 10",
                _row("conditioned space", environment="SizingPeriod: Summer Design Day"),
                "Environment,Run Period 1,WeatherFileRunPeriod,01/01/2018,12/31/2018,Monday,365",
                "Environment:WarmupDays, 12",
                _row("conditioned space", environment="RunPeriod: Run Period 1"),
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    cap = (
        "   ** Severe  ** CheckWarmupConvergence: User supplied maximum warmup days=10 "
        "is insufficient.\n"
    )
    err_path.write_text(
        _severe_block("conditioned space", days=10).replace(
            '...Environment(RunPeriod)="Run Period 1"',
            '...Environment(SizingPeriod)="Winter Design Day"',
        )
        + "\n"
        + cap
        + _severe_block("conditioned space", days=10).replace(
            '...Environment(RunPeriod)="Run Period 1"',
            '...Environment(SizingPeriod)="Summer Design Day"',
        )
        + "\n"
        + cap,
        encoding="utf-8",
    )

    summary = _sut.parse_warmup(eio_path, err_path)

    assert summary.converged is True
    assert summary.sizing_cap_insufficient is True
    assert summary.sizing_cap_insufficient_count == 2
    assert summary.severe_message_count == 4
    assert summary.warmup_severe_count == 4
    assert summary.unrelated_severe_count == 0


def test_duplicate_warmup_days_in_one_environment_fails_closed() -> None:
    eio_text = (
        "Environment,Run Period 1,WeatherFileRunPeriod,01/01/2001,12/31/2001,Monday,365\n"
        "Environment:WarmupDays, 12\n"
        "Environment:WarmupDays, 13\n"
        + _CONVERGENCE_HEADER
        + "\n"
        + _row("conditioned space")
        + "\n"
    )

    with pytest.raises(_sut.WarmupParseError, match="duplicate Environment:WarmupDays"):
        _sut.parse_eio_text(eio_text, source="duplicate.eio")
