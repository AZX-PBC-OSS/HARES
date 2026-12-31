"""Behavioral tests for the OCHRE parity reference generator.

Covers the cold-start tank temperature validator, the HVAC ideal-capacity
control-law override, and the `_run_ochre_for_fixture` /
`_ensure_ochre_importable` boundaries by doubling only the external OCHRE
and pandas imports.
"""

from __future__ import annotations

import sys
import types
from pathlib import Path

import generate_parity_reference
import pytest
from generate_parity_reference import (
    _ensure_ochre_importable,
    _hpwh_initial_tank_temp_c,
    _run_ochre_for_fixture,
)
from parity_paths import SHARED_WEATHER_EPW, WEATHER_OVERRIDE_FILENAME


def _write_minimal_fixture(fixture_dir: Path, extra_toml: str = "") -> Path:
    fixture_dir.mkdir(parents=True, exist_ok=True)
    config_text = (
        "bldg_id = 1\n"
        "\n"
        "[simulation]\n"
        'start_time = "2023-01-01T00:00:00-07:00"\n'
        "duration = 3600\n"
        "time_res = 60\n"
        "master_seed = 0\n"
        "\n"
        "[[simulation.reports]]\n"
        'name = "frame"\n'
        "selection = { verbosity = 7 }\n"
        'destination = "memory"\n'
    )
    if extra_toml:
        config_text = f"{config_text}\n{extra_toml}\n"
    (fixture_dir / "config.toml").write_text(config_text)
    (fixture_dir / "building.xml").write_text("<HPXML/>")
    (fixture_dir / "schedule.csv").write_text("Time\n")
    return fixture_dir


def _install_ochre_boundary_double(
    monkeypatch: pytest.MonkeyPatch,
) -> tuple[list[dict[str, object]], object]:
    class _FakeDataFrame:
        pass

    expected_df = _FakeDataFrame()
    captured_calls: list[dict[str, object]] = []

    class _FakeDwelling:
        def __init__(self, **kwargs: object) -> None:
            captured_calls.append(kwargs)

        def simulate(self) -> tuple[_FakeDataFrame, dict[str, object], dict[str, object]]:
            return (expected_df, {}, {})

    class _FakeOchreModule(types.ModuleType):
        Dwelling = _FakeDwelling

    class _FakePandasModule(types.ModuleType):
        DataFrame = _FakeDataFrame

    monkeypatch.setitem(sys.modules, "ochre", _FakeOchreModule("ochre"))
    monkeypatch.setitem(sys.modules, "pandas", _FakePandasModule("pandas"))
    return captured_calls, expected_df


def test_absent_override_returns_none() -> None:
    assert _hpwh_initial_tank_temp_c({}, "fixture") is None
    assert _hpwh_initial_tank_temp_c({"Heat Pump Water Heater": {}}, "fixture") is None


def test_valid_temperature_is_returned_as_a_float() -> None:
    overrides = {"Heat Pump Water Heater": {"initial_tank_temp_c": 40}}
    assert _hpwh_initial_tank_temp_c(overrides, "fixture") == 40.0
    assert isinstance(_hpwh_initial_tank_temp_c(overrides, "fixture"), float)


@pytest.mark.parametrize(
    "value",
    [True, False, float("nan"), float("inf"), float("-inf"), "40.0"],
)
def test_invalid_temperature_fails_closed_naming_the_fixture_and_key(value: object) -> None:
    overrides = {"Heat Pump Water Heater": {"initial_tank_temp_c": value}}
    with pytest.raises(ValueError) as excinfo:
        _hpwh_initial_tank_temp_c(overrides, "cz4a_ashp_hpwh_active")
    message = str(excinfo.value)
    assert "cz4a_ashp_hpwh_active" in message
    assert "initial_tank_temp_c" in message
    # The invalid value itself is named, not swallowed.
    assert repr(value) in message


def test_tank_temp_under_unrecognized_override_key_fails_closed() -> None:
    overrides = {"Heat Pump Water Heatr": {"initial_tank_temp_c": 40.0}}
    with pytest.raises(ValueError, match="Heat Pump Water Heatr") as excinfo:
        _hpwh_initial_tank_temp_c(overrides, "cz4a_typo")
    assert "cz4a_typo" in str(excinfo.value)
    assert "initial_tank_temp_c" in str(excinfo.value)


def test_discover_fixtures_accepts_a_fixture_without_a_local_weather_file(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    fixture_dir = _write_minimal_fixture(tmp_path / "cz4a_ashp_hpwh")
    monkeypatch.setattr(generate_parity_reference, "FIXTURE_ROOT", tmp_path)

    assert generate_parity_reference._discover_fixtures() == [fixture_dir]


def test_run_ochre_for_fixture_passes_water_tank_kwarg_when_configured(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    captured_calls, expected_df = _install_ochre_boundary_double(monkeypatch)
    fixture_dir = _write_minimal_fixture(
        tmp_path / "cz4a_ashp_hpwh_active",
        '[overrides."Heat Pump Water Heater"]\ninitial_tank_temp_c = 40.0\n',
    )

    result = _run_ochre_for_fixture(fixture_dir)

    assert result is expected_df
    assert len(captured_calls) == 1
    assert captured_calls[0]["Water Tank"] == {"Initial Temperature (C)": 40.0}
    assert captured_calls[0]["verbosity"] == 7


def test_run_ochre_for_fixture_runs_hvac_on_the_ideal_capacity_path(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    captured_calls, expected_df = _install_ochre_boundary_double(monkeypatch)
    fixture_dir = _write_minimal_fixture(tmp_path / "cz4a_ashp_hpwh")

    result = _run_ochre_for_fixture(fixture_dir)

    assert result is expected_df
    assert len(captured_calls) == 1
    assert captured_calls[0]["weather_file"] == str(SHARED_WEATHER_EPW.resolve())
    equipment = captured_calls[0]["Equipment"]
    assert isinstance(equipment, dict)
    assert equipment == {
        "HVAC Heating": {"use_ideal_capacity": True},
        "HVAC Cooling": {"use_ideal_capacity": True},
    }
    # Water heaters keep OCHRE's default non-ideal path; only HVAC changes.
    assert "Water Heating" not in equipment
    assert "Heat Pump Water Heater" not in equipment


def test_run_ochre_for_fixture_uses_a_case_local_weather_override(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    captured_calls, expected_df = _install_ochre_boundary_double(monkeypatch)
    fixture_dir = _write_minimal_fixture(tmp_path / "cz4a_local_weather")
    override = fixture_dir / WEATHER_OVERRIDE_FILENAME
    override.write_text("")

    result = _run_ochre_for_fixture(fixture_dir)

    assert result is expected_df
    assert len(captured_calls) == 1
    assert captured_calls[0]["weather_file"] == str(override.resolve())


def test_run_ochre_for_fixture_omits_water_tank_kwarg_when_absent(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    captured_calls, expected_df = _install_ochre_boundary_double(monkeypatch)
    fixture_dir = _write_minimal_fixture(tmp_path / "cz4a_ashp_hpwh")

    result = _run_ochre_for_fixture(fixture_dir)

    assert result is expected_df
    assert len(captured_calls) == 1
    assert "Water Tank" not in captured_calls[0]


def test_run_ochre_for_fixture_rejects_malformed_tank_temp_before_dwelling_init(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    captured_calls, _ = _install_ochre_boundary_double(monkeypatch)
    fixture_dir = _write_minimal_fixture(
        tmp_path / "cz4a_bad_tank",
        '[overrides."Heat Pump Water Heater"]\ninitial_tank_temp_c = "40.0"\n',
    )

    with pytest.raises(ValueError, match="cz4a_bad_tank"):
        _run_ochre_for_fixture(fixture_dir)
    assert captured_calls == []


def test_ensure_ochre_importable_reports_ochre_group_when_ochre_units_cannot_import(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setitem(sys.modules, "ochre_units", None)
    with pytest.raises(SystemExit, match="uv run --group ochre"):
        _ensure_ochre_importable()
