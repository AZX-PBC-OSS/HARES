"""Tests for Python-side dwelling behavior (step, telemetry, error handling)."""

import math
from datetime import datetime
from pathlib import Path
from typing import Any, cast

import pytest

from hares import SimulationConfig

ROOT = Path(__file__).resolve().parents[2]
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"

HPXML = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml")
WEATHER = str(ROOT / "data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw")
SCHEDULE = str(ROOT / "data/examples/BEopt_example_schedule.csv")


def assert_core_output_semantics(co):
    if co.electric_w is not None:
        assert isinstance(co.electric_w, (int, float))
        assert math.isfinite(co.electric_w)
        assert co.electric_convention in {"consumption", "generation", "bidirectional"}
        if co.electric_convention == "consumption":
            assert co.electric_w >= 0.0
        elif co.electric_convention == "generation":
            assert co.electric_w <= 0.0
        else:
            assert co.electric_convention == "bidirectional"
    else:
        assert co.electric_convention is None

    if co.reactive_power_var is not None:
        assert isinstance(co.reactive_power_var, (int, float))
        assert math.isfinite(co.reactive_power_var)

    if co.fuel_w is not None:
        assert isinstance(co.fuel_w, (int, float))
        assert math.isfinite(co.fuel_w)
        assert co.fuel_type in {"Electric", "Gas", "Propane", "Oil", "NoFuel"}
    else:
        assert co.fuel_type is None

    if co.operating_mode is not None:
        assert isinstance(co.operating_mode, str)
        assert len(co.operating_mode) > 0

    if co.soc is not None:
        assert isinstance(co.soc, (int, float))
        assert math.isfinite(co.soc)
        assert 0.0 <= co.soc <= 1.0


def assert_core_output_matches_telemetry(dw):
    equipment_diag = dw.telemetry().equipment()
    names = equipment_diag["names"]
    power_w = equipment_diag["power_w"]
    soc = equipment_diag["soc"]
    by_name = {name: idx for idx, name in enumerate(names)}

    equipment = dw.equipment()
    assert len(equipment) > 0, "dw.equipment() should return active equipment"

    for eq in equipment:
        assert eq.name in by_name, f"missing telemetry index for equipment {eq.name!r}"
        idx = by_name[eq.name]
        co = eq.core_output

        assert_core_output_semantics(co)

        if co.electric_w is None:
            assert power_w[idx] == 0.0
        else:
            assert math.isclose(co.electric_w, power_w[idx], rel_tol=0.0, abs_tol=1e-9)

        if co.soc is None:
            assert soc[idx] == 0.0
        else:
            assert math.isclose(co.soc, soc[idx], rel_tol=0.0, abs_tol=1e-9)


class TestStep:
    def test_step_returns_correct_keys_and_types(self):
        from hares import Dwelling

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                master_seed=0,
            ),
        )
        dw.initialize()

        result = dw.step()

        assert "timestamp" in result, "step() result should have 'timestamp' key"
        assert isinstance(result["timestamp"], datetime), "timestamp should be a datetime"
        assert result["timestamp"].year == 2019, "timestamp year should be 2019"

        net_electric_power_w_keys = [
            k for k in result.keys() if "net_electric_power" in k
        ]
        assert len(net_electric_power_w_keys) > 0, (
            "should have net_electric_power_w key"
        )
        for key in net_electric_power_w_keys:
            value = result[key]
            assert isinstance(value, (int, float)), f"{key} should be a number"
            assert math.isfinite(value), f"{key} must be finite, got {value}"
            assert -1000.0 <= value <= 1000.0, (
                f"{key} out of reasonable range [-1000, 1000] kW: {value}"
            )


class TestTelemetry:
    def test_telemetry_zone_returns_correct_data(self):
        from hares import Dwelling

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                master_seed=0,
            ),
        )
        dw.initialize()
        dw.step()

        t = dw.telemetry()
        zone = t.zone()

        assert "temperature_c" in zone, "zone should have temperature_c"
        temps = zone["temperature_c"]
        assert isinstance(temps, list), "temperature_c should be a list"
        assert len(temps) > 0, "temperature_c list should be non-empty"
        for temp in temps:
            assert math.isfinite(temp), f"temperature_c value must be finite, got {temp}"
            assert -50.0 <= temp <= 80.0, (
                f"temperature_c out of reasonable range [-50, 80] C: {temp}"
            )

    def test_equipment_core_output_matches_telemetry_vectors(self):
        from hares import Dwelling

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                master_seed=0,
            ),
        )
        dw.initialize()
        for _ in range(3):
            dw.step()
            assert_core_output_matches_telemetry(dw)


class TestStepError:
    def test_step_without_initialize_raises_runtime_error(self):
        from hares import Dwelling

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                master_seed=0,
            ),
        )

        with pytest.raises(RuntimeError, match=r"step\(\) called before initialize"):
            dw.step()

    def test_simulate_without_initialize_raises_runtime_error(self):
        from hares import Dwelling

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                master_seed=0,
            ),
        )

        with pytest.raises(RuntimeError, match=r"simulate\(\) called before initialize"):
            dw.simulate()

    def test_step_after_initialize_succeeds(self):
        from hares import Dwelling

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                master_seed=0,
            ),
        )
        dw.initialize()
        result = dw.step()
        assert "timestamp" in result

    def test_step_past_end_raises_runtime_error(self):
        from hares import Dwelling

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=180,
                time_res=60,
                master_seed=0,
            ),
        )
        dw.initialize()

        for _ in range(3):
            dw.step()

        with pytest.raises(RuntimeError):
            dw.step()

        t = dw.telemetry()
        zone = t.zone()

        assert "temperature_c" in zone, "zone should have temperature_c"
        temps = zone["temperature_c"]
        assert isinstance(temps, list), "temperature_c should be a list"
        for temp in temps:
            assert math.isfinite(temp), f"temperature_c value must be finite, got {temp}"
            assert -50.0 <= temp <= 80.0, (
                f"temperature_c out of reasonable range [-50, 80] C: {temp}"
            )

    def test_telemetry_equipment_returns_correct_data(self):
        from hares import Dwelling

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                master_seed=0,
            ),
        )
        dw.initialize()
        dw.step()

        t = dw.telemetry()
        equipment = t.equipment()

        assert isinstance(equipment, dict), "equipment() should return a dict"
        assert len(equipment) > 0, "equipment dict should be non-empty"
        for name in equipment:
            assert isinstance(name, str), f"equipment key should be a string, got {type(name)}"
            assert len(name) > 0, "equipment name should be non-empty"

    def test_telemetry_gas_power_w_follows_step_and_restore_validity(self):
        from hares import Dwelling

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                master_seed=0,
            ),
        )
        dw.initialize()

        # Before the first step the step-derived diagnostics fail closed:
        # never a plausible stale zero.
        assert math.isnan(dw.telemetry().gas_power_w)

        result = dw.step()
        # The base fixture burns gas, so the completed step reports a
        # finite, non-negative fuel power in watts.
        gas_w = dw.telemetry().gas_power_w
        assert math.isfinite(gas_w), f"gas_power_w must be finite, got {gas_w}"
        assert gas_w >= 0.0, f"gas_power_w must be non-negative, got {gas_w}"
        assert gas_w == result["gas_power_w"]

        checkpoint = dw.save_checkpoint()
        dw.step()
        dw.restore_state(checkpoint)
        assert math.isnan(dw.telemetry().gas_power_w), (
            "a restore invalidates the previous run's fuel diagnostic"
        )

        result = dw.step()
        assert math.isfinite(dw.telemetry().gas_power_w), (
            "the next completed step makes the fuel diagnostic valid again"
        )
        assert dw.telemetry().gas_power_w == result["gas_power_w"]

        dw.restore_building_state(checkpoint)
        assert math.isnan(dw.telemetry().gas_power_w), (
            "a building-state restore also invalidates the fuel diagnostic"
        )
        result = dw.step()
        assert dw.telemetry().gas_power_w == result["gas_power_w"]


class TestDurationValidation:
    def test_duration_inf_raises_type_error(self):
        from hares import Dwelling

        # A float is not int seconds nor a timedelta: the two duration forms
        # the config accepts, so the extraction refuses it as a TypeError.
        with pytest.raises(TypeError, match=r"expected int seconds or a datetime.timedelta"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=cast(Any, float("inf")),
                    time_res=60,
                    master_seed=0,
                ),
            )

    def test_duration_neg_inf_raises_type_error(self):
        from hares import Dwelling

        with pytest.raises(TypeError, match=r"expected int seconds or a datetime.timedelta"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=cast(Any, float("-inf")),
                    time_res=60,
                    master_seed=0,
                ),
            )

    def test_time_res_inf_raises_type_error(self):
        from hares import Dwelling

        with pytest.raises(TypeError, match=r"expected int seconds or a datetime.timedelta"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=3600,
                    time_res=cast(Any, float("inf")),
                    master_seed=0,
                ),
            )

    def test_duration_zero_raises_value_error(self):
        from hares import Dwelling

        with pytest.raises(ValueError, match=r"duration must be positive"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=0,
                    time_res=60,
                    master_seed=0,
                ),
            )

    def test_time_res_zero_raises_value_error(self):
        from hares import Dwelling

        with pytest.raises(ValueError, match=r"time_res must be positive"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=3600,
                    time_res=0,
                    master_seed=0,
                ),
            )

    def test_duration_float_above_chrono_bound_raises_type_error(self):
        from hares import Dwelling

        # 1e17 is a float, not int seconds nor a timedelta.
        with pytest.raises(TypeError, match="expected int seconds or a datetime.timedelta"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=cast(Any, 1e17),
                    time_res=60,
                    master_seed=0,
                ),
            )

    def test_time_res_float_above_chrono_bound_raises_type_error(self):
        from hares import Dwelling

        with pytest.raises(TypeError, match="expected int seconds or a datetime.timedelta"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=3600,
                    time_res=cast(Any, 1e17),
                    master_seed=0,
                ),
            )

    def test_duration_int_above_chrono_bound_raises_value_error(self):
        from hares import Dwelling

        # Plain int (10**17): an int is accepted as seconds, and chrono's
        # bound (i64::MAX / 1000 ~ 9.22e15) rejects it as too large.
        with pytest.raises(ValueError, match="too large for chrono Duration"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=10**17,
                    time_res=60,
                    master_seed=0,
                ),
            )

    def test_time_res_int_above_chrono_bound_raises_value_error(self):
        from hares import Dwelling

        with pytest.raises(ValueError, match="too large for chrono Duration"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=3600,
                    time_res=10**17,
                    master_seed=0,
                ),
            )

