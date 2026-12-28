"""Tests for Python-side dwelling behavior (step, telemetry, error handling)."""

import math
from datetime import datetime
from pathlib import Path
from typing import Any, assert_type, cast

import pytest
from conftest import (
    multizone_hpxml,
    multizone_manifest,
    multizone_manifest_toml,
)

from hares import ElectricalService, ElectricalServiceName, SimulationConfig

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


def _panel_service(
    main_breaker_a: int, busbar_rating_a: int | None = None
) -> ElectricalService:
    service: ElectricalService = {
        "phase": "split_phase",
        "line_to_neutral_v": 120.0,
        "line_to_line_v": 240.0,
        "standard": "nec",
        "busbar_rule": "nec120_percent_opposite_ends",
        "main_breaker_a": main_breaker_a,
    }
    if busbar_rating_a is not None:
        service["busbar_rating_a"] = busbar_rating_a
    return service


def _panel_dwelling(main_breaker_a: int, busbar_rating_a: int | None = None):
    from conftest import make_resstock_dwelling

    from hares import GridServiceConfig

    return make_resstock_dwelling(
        SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=600,
            time_res=60,
            grid=GridServiceConfig(service=_panel_service(main_breaker_a, busbar_rating_a)),
        )
    )


def _resistance_wh_dwelling(
    *, service: ElectricalServiceName | None = None, branch_circuit: dict[str, Any]
):
    from conftest import make_dwelling

    from hares import GridServiceConfig

    config_kwargs: dict[str, Any] = {
        "start_time": "2019-01-01T00:00:00",
        "duration": 600,
        "time_res": 60,
        "master_seed": 0,
    }
    if service is not None:
        config_kwargs["grid"] = GridServiceConfig(service=service)
    return make_dwelling(
        sim_config=SimulationConfig(**config_kwargs),
        overrides={
            "Electric Resistance Water Heater": {
                "element_priority_mode": "Simultaneous",
                "heating_capacity_w": 3000.0,
                "branch_circuit": branch_circuit,
            }
        },
    )


class TestPanelHeadroom:
    def test_headroom_is_nan_before_step_and_matches_observation_bits(self):
        import struct
        from array import array

        dw = _panel_dwelling(100, 100)
        dw.initialize()
        before = dw.telemetry()
        assert math.isnan(before.panel_headroom_w)
        assert math.isnan(before.panel_headroom_va)

        dw.step()
        telemetry = dw.telemetry()
        plan = dw.observation_plan(["panel_headroom_w", "panel_headroom_va"])
        assert plan.field_units == ["W", "VA"]
        observed = array("d", [0.0, 0.0])
        dw.observe_into(plan, observed)
        assert struct.pack("<d", observed[0]) == struct.pack(
            "<d", telemetry.panel_headroom_w
        )
        assert struct.pack("<d", observed[1]) == struct.pack(
            "<d", telemetry.panel_headroom_va
        )
        assert math.isfinite(telemetry.panel_headroom_w)
        assert math.isfinite(telemetry.panel_headroom_va)

    def test_headroom_zeroes_during_a_utility_outage(self):
        import struct
        from array import array

        dw = _panel_dwelling(100, 100)
        dw.initialize()
        dw.set_grid_voltage(0.0)
        dw.step()
        telemetry = dw.telemetry()
        assert telemetry.panel_headroom_w == 0.0
        assert telemetry.panel_headroom_va == 0.0
        plan = dw.observation_plan(["panel_headroom_w", "panel_headroom_va"])
        observed = array("d", [0.0, 0.0])
        dw.observe_into(plan, observed)
        assert struct.pack("<d", observed[0]) == struct.pack("<d", 0.0)
        assert struct.pack("<d", observed[1]) == struct.pack("<d", 0.0)


class TestPanelUpgrades:
    def test_upgrade_panel_rejects_bool_arguments(self):
        dw = _panel_dwelling(100)
        dw.initialize()
        before = dw.resolved_model()["electrical_service"]
        for bad in (True, False):
            with pytest.raises(TypeError, match="bool"):
                dw.upgrade_panel(bad)
            with pytest.raises(TypeError, match="bool"):
                dw.upgrade_panel(100, busbar_rating_a=bad)
        assert dw.resolved_model()["electrical_service"] == before

    def test_set_electrical_service_rejects_bool_ampacities_atomically(self):
        dw = _panel_dwelling(100, 150)
        dw.initialize()
        before = dw.resolved_model()["electrical_service"]

        for field in ("main_breaker_a", "busbar_rating_a"):
            for bad in (True, False):
                candidate = cast(
                    "ElectricalService", {**_panel_service(100, 150), field: bad}
                )
                with pytest.raises(ValueError, match="boolean"):
                    dw.set_electrical_service(candidate)

        assert dw.resolved_model()["electrical_service"] == before

    def test_invalid_panel_upgrade_rolls_back_atomically(self):
        import struct

        dw = _panel_dwelling(100, 150)
        dw.initialize()
        dw.step()
        before_service = dw.resolved_model()["electrical_service"]
        before_headroom = dw.telemetry()
        before_bits = (
            struct.pack("<d", before_headroom.panel_headroom_w),
            struct.pack("<d", before_headroom.panel_headroom_va),
        )

        with pytest.raises(ValueError, match="main_breaker_a"):
            dw.upgrade_panel(0)
        with pytest.raises(ValueError, match="busbar_rating_a"):
            dw.upgrade_panel(200)
        with pytest.raises(ValueError, match="busbar_rating_a"):
            dw.upgrade_panel(200, busbar_rating_a=150)

        assert dw.resolved_model()["electrical_service"] == before_service
        after = dw.telemetry()
        assert (
            struct.pack("<d", after.panel_headroom_w),
            struct.pack("<d", after.panel_headroom_va),
        ) == before_bits

        dw.upgrade_panel(150)
        upgraded = dw.resolved_model()["electrical_service"]
        assert upgraded["main_breaker_a"] == 150
        assert upgraded["busbar_rating_a"] == 150

    def test_upgrade_panel_updates_headroom_immediately_by_exact_delta(self):
        import struct
        from array import array

        dw = _panel_dwelling(100)
        dw.initialize()
        dw.clear_equipment()
        dw.step()
        before = dw.telemetry()
        assert before.total_power_w == 0.0
        assert before.reactive_power_var == 0.0
        assert before.panel_headroom_w == 24_000.0
        assert before.panel_headroom_va == 24_000.0
        plan = dw.observation_plan(["panel_headroom_w", "panel_headroom_va"])

        dw.upgrade_panel(200)
        assert dw.resolved_model()["electrical_service"] == {
            "phase": "split_phase",
            "line_to_neutral_v": 120.0,
            "line_to_line_v": 240.0,
            "standard": "nec",
            "busbar_rule": "nec120_percent_opposite_ends",
            "main_breaker_a": 200,
            "busbar_rating_a": None,
        }
        after = dw.telemetry()
        assert after.panel_headroom_w == before.panel_headroom_w + 24_000.0
        assert after.panel_headroom_va == before.panel_headroom_va + 24_000.0
        assert after.panel_headroom_w == 48_000.0
        assert after.panel_headroom_va == 48_000.0
        assert after.total_power_w == before.total_power_w
        assert after.reactive_power_var == before.reactive_power_var
        assert after.timestep_index == before.timestep_index

        observed = array("d", [0.0, 0.0])
        dw.observe_into(plan, observed)
        assert struct.pack("<d", observed[0]) == struct.pack("<d", 48_000.0)
        assert struct.pack("<d", observed[1]) == struct.pack("<d", 48_000.0)

    def test_set_electrical_service_validates_atomically_and_updates_live_reads(self):
        dw = _panel_dwelling(200)
        dw.initialize()
        dw.clear_equipment()
        dw.step()
        before_service = dw.resolved_model()["electrical_service"]
        assert before_service["main_breaker_a"] == 200
        assert dw.telemetry().panel_headroom_w == 48_000.0

        invalid: ElectricalService = {
            "phase": "single_phase",
            "line_to_neutral_v": 0.0,
            "standard": "iec",
        }
        with pytest.raises(ValueError, match="line_to_neutral_v"):
            dw.set_electrical_service(invalid)
        assert dw.resolved_model()["electrical_service"] == before_service
        assert dw.telemetry().panel_headroom_w == 48_000.0

        dw.set_electrical_service("iec_single_phase_230v")
        assert dw.resolved_model()["electrical_service"] == {
            "phase": "single_phase",
            "line_to_neutral_v": 230.0,
            "line_to_line_v": None,
            "standard": "iec",
            "busbar_rule": "service_rated",
            "main_breaker_a": None,
            "busbar_rating_a": None,
        }
        assert math.isnan(dw.telemetry().panel_headroom_w)
        assert math.isnan(dw.telemetry().panel_headroom_va)


class TestElectricalServiceValidation:
    """Built-in equipment participates in the same atomic electrical-service
    pre-flight as Python custom equipment, and a rejected service leaves the
    dwelling, its state and its warnings untouched."""

    def test_set_electrical_service_rejects_incompatible_resistance_wh_branch(self):
        from hares._hares import HaresEquipmentError

        dw = _resistance_wh_dwelling(
            branch_circuit={"breaker_a": 30, "voltage_v": 240.0}
        )
        dw.step()
        dw.take_warnings()
        before_model = dw.resolved_model()
        before_state = bytes(dw.save_state())

        with pytest.raises(HaresEquipmentError, match="voltage_v"):
            dw.set_electrical_service("north_america_three_phase_208v")

        assert dw.resolved_model() == before_model
        assert dw.take_warnings() == []
        assert bytes(dw.save_state()) == before_state
        dw.step()

    def test_load_state_rejects_checkpoint_service_incompatible_with_resistance_wh_branch(
        self,
    ):
        from hares._hares import HaresEquipmentError

        donor = _resistance_wh_dwelling(
            service="north_america_three_phase_208v",
            branch_circuit={"breaker_a": 30, "voltage_v": 208.0},
        )
        donor.step()
        snapshot = bytes(donor.save_state())

        resumed = _resistance_wh_dwelling(
            branch_circuit={"breaker_a": 30, "voltage_v": 240.0}
        )
        resumed.step()
        resumed.take_warnings()
        before_model = resumed.resolved_model()
        before_state = bytes(resumed.save_state())

        with pytest.raises(HaresEquipmentError, match="voltage_v"):
            resumed.load_state(snapshot)

        assert resumed.resolved_model() == before_model
        assert resumed.take_warnings() == []
        assert bytes(resumed.save_state()) == before_state
        resumed.step()


class TestRuntimeMultipliers:
    """The runtime occupancy multiplier and operable-window override setters
    validate at the Python boundary, canonicalize signed zero, and leave the
    previous state untouched on a refusal."""

    def _dwelling(self):
        from hares import Dwelling

        return Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=60,
                master_seed=0,
            ),
        )

    def test_occupancy_multiplier_getter_setter_and_boundaries(self):
        import struct

        dw = self._dwelling()
        assert dw.occupancy_multiplier == 1.0

        dw.set_occupancy_multiplier(2.5)
        assert dw.occupancy_multiplier == 2.5

        for bad in (-0.001, -1.0, float("nan"), float("inf"), float("-inf")):
            with pytest.raises(ValueError, match="occupancy_multiplier"):
                dw.set_occupancy_multiplier(bad)
            assert dw.occupancy_multiplier == 2.5

        dw.set_occupancy_multiplier(-0.0)
        assert struct.pack("<d", dw.occupancy_multiplier) == struct.pack("<d", 0.0)

    def test_natural_ventilation_override_getter_setter_and_boundaries(self):
        import struct

        dw = self._dwelling()
        assert dw.natural_ventilation_open_fraction_override is None

        for accepted in (0.0, 0.25, 1.0):
            dw.set_natural_ventilation_open_fraction_override(accepted)
            assert dw.natural_ventilation_open_fraction_override == accepted

        for bad in (-0.001, -1.0, 1.001, float("nan"), float("inf")):
            with pytest.raises(ValueError, match="natural.ventilation open.fraction override"):
                dw.set_natural_ventilation_open_fraction_override(bad)
            assert dw.natural_ventilation_open_fraction_override == 1.0

        dw.set_natural_ventilation_open_fraction_override(-0.0)
        zero_override = dw.natural_ventilation_open_fraction_override
        assert zero_override is not None
        assert struct.pack("<d", zero_override) == struct.pack("<d", 0.0)

        dw.set_natural_ventilation_open_fraction_override(None)
        assert dw.natural_ventilation_open_fraction_override is None

    def test_usage_group_targets_cover_indirect_tank_and_exclude_protocol_bridge(self):
        from hares import (
            DwellingBlueprint,
            EndUse,
            IndirectTank,
            ProtocolBridge,
        )

        bp = DwellingBlueprint.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=60,
            ),
        )
        bp.remove_equipment_by_end_use([EndUse.WATER_HEATING])
        bp.add_equipment(
            IndirectTank(
                "AutoIndirect",
                autosize=True,
                zone_id=1,
                hx_ua_w_per_k=150.0,
                avg_water_draw_l_per_day=200.0,
            )
        )
        dw = bp.build()
        dw.initialize()
        dw.add_protocol_bridge(ProtocolBridge("Bridge"))

        assert dw.usage_group_targets("@water_heaters") == ["AutoIndirect"]
        assert dw.usage_group_targets("@plug_loads") == ["MELs", "TV"]
        assert "Bridge" not in dw.usage_group_targets("@appliances")
        for group in ("@plug_loads", "@appliances", "@water_heaters"):
            assert "Bridge" not in dw.usage_group_targets(group)
        with pytest.raises(ValueError, match="not a reserved equipment-group"):
            dw.usage_group_targets("@occupancy")

    def test_usage_group_targets_returns_empty_for_an_absent_group(self):
        from hares import DwellingBlueprint, EndUse, SimulationConfig

        bp = DwellingBlueprint.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=60,
            ),
        )
        bp.remove_equipment_by_end_use([EndUse.PLUG_LOADS])
        dw = bp.build()
        dw.initialize()
        assert dw.usage_group_targets("@plug_loads") == []


class TestHvacControllerTelemetry:
    def test_telemetry_equipment_reports_remote_dr_addressability(self):
        from typing import get_type_hints

        from conftest import make_dwelling

        from hares._hares_types import TelemetryEquipmentDict

        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.update_hvac_controller("Gas Furnace", remote_dr_addressable=True)
        dw.update_hvac_controller("Air Conditioner", remote_dr_addressable=False)
        dw.step()

        telemetry = dw.telemetry()
        assert isinstance(telemetry.dr_non_addressable_signals, float)
        assert telemetry.dr_non_addressable_signals == 0.0
        equipment = telemetry.equipment()
        assert set(equipment) == set(get_type_hints(TelemetryEquipmentDict))
        remote = equipment["remote_dr_addressable"]
        assert len(remote) == len(equipment["names"])
        by_name = dict(zip(equipment["names"], remote, strict=True))
        assert by_name["Gas Furnace"] == 1.0
        assert by_name["Air Conditioner"] == 0.0
        assert math.isnan(by_name["Electric Resistance Water Heater"])

    def test_observation_plan_parity_for_dr_addressability_channels(self):
        import struct
        from array import array

        from conftest import make_dwelling

        from hares import ControlSignal, DRLevel, EndUse

        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.update_hvac_controller("Gas Furnace", remote_dr_addressable=True)
        dw.update_hvac_controller("Air Conditioner", remote_dr_addressable=False)
        dw.queue_end_use_control(
            EndUse.HVAC_COOLING,
            ControlSignal.demand_response(DRLevel.High, duration_s=3600.0),
        )
        dw.step()

        telemetry = dw.telemetry()
        equipment = telemetry.equipment()
        names = equipment["names"]
        remote = equipment["remote_dr_addressable"]
        fields = ["dr_non_addressable_signals"] + [
            f"remote_dr_addressable[{name}]" for name in names
        ]
        plan = dw.observation_plan(fields)
        observed = array("d", [0.0] * len(fields))
        dw.observe_into(plan, observed)

        expected = [telemetry.dr_non_addressable_signals, *remote]
        assert expected[0] == 1.0
        for field, observed_value, expected_value in zip(
            fields, observed, expected, strict=True
        ):
            assert struct.pack("<d", observed_value) == struct.pack(
                "<d", expected_value
            ), field


class TestDuctSealingMutation:
    def test_duct_distribution_readback_and_single_update(self):
        from typing import get_type_hints

        from conftest import make_dwelling

        from hares import DuctDistributionDict
        from hares._hares import HaresEquipmentError

        dw = make_dwelling(duration_s=300, time_res_s=60)
        before = dw.duct_distribution("Gas Furnace")
        assert before is not None
        assert set(before) == set(get_type_hints(DuctDistributionDict))
        assert before["mode"] in {"static", "dynamic", "legacy"}
        assert dw.duct_distribution("Electric Resistance Water Heater") is None
        with pytest.raises(HaresEquipmentError, match="not found"):
            dw.duct_distribution("NoSuch")

        before_params = next(
            entry["parameters"]
            for entry in dw.resolved_model()["equipment"]
            if entry["name"] == "Gas Furnace"
        )
        dse = dw.update_duct_sealing(
            "Gas Furnace",
            supply_leakage_frac=0.04,
            return_leakage_frac=0.02,
            dse=0.8,
        )
        assert dse == 0.8
        after = dw.duct_distribution("Gas Furnace")
        assert after is not None
        assert after["mode"] == "static"
        assert after["effective_duct_dse"] == 0.8
        assert after["served_fraction"] == 0.8
        assert after["duct_loss_fraction"] == 0.0
        assert after["supply_leakage_frac"] == 0.04
        assert after["return_leakage_frac"] == 0.02
        assert after["fallback_served_fraction"] is None
        after_params = next(
            entry["parameters"]
            for entry in dw.resolved_model()["equipment"]
            if entry["name"] == "Gas Furnace"
        )
        assert after_params == before_params
        assert (
            dw.update_duct_sealing(
                "Gas Furnace",
                supply_leakage_frac=0.04,
                return_leakage_frac=0.02,
                dse=0.8,
            )
            == 0.8
        )

    def test_invalid_duct_sealing_updates_fail_closed_without_mutating(self):
        from conftest import make_dwelling

        from hares._hares import HaresEquipmentError

        dw = make_dwelling(duration_s=300, time_res_s=60)
        before_model = dw.resolved_model()
        before = {
            name: dw.duct_distribution(name)
            for name in ("Gas Furnace", "Air Conditioner")
        }

        with pytest.raises(HaresEquipmentError, match="at least one"):
            dw.update_duct_sealing("Gas Furnace")
        with pytest.raises(HaresEquipmentError, match="at least one"):
            dw.seal_all_ducts()
        with pytest.raises(TypeError, match="unexpected keyword argument 'unknown'"):
            dw.update_duct_sealing("Gas Furnace", unknown=1.0)  # pyright: ignore[reportCallIssue]

        numeric_fields = (
            "supply_leakage_frac",
            "return_leakage_frac",
            "supply_r_m2_k_w",
            "return_r_m2_k_w",
            "dse",
        )
        for field in numeric_fields:
            with pytest.raises(TypeError, match=f"{field} must be a number, got bool"):
                dw.update_duct_sealing("Gas Furnace", **{field: True})
            with pytest.raises(TypeError, match=f"{field} must be a number, got bool"):
                dw.seal_all_ducts(**{field: False})
            with pytest.raises(TypeError, match=f"{field} must be a number"):
                dw.update_duct_sealing(
                    "Gas Furnace",
                    **{field: "bad"},  # pyright: ignore[reportArgumentType]
                )

        bad_values = {
            "supply_leakage_frac": (-0.01, 1.0, float("nan"), float("inf")),
            "return_leakage_frac": (-0.01, 1.0, float("nan"), float("inf")),
            "supply_r_m2_k_w": (0.0, -1.0, float("nan"), float("inf")),
            "return_r_m2_k_w": (0.0, -1.0, float("nan"), float("inf")),
            "dse": (0.0, -0.1, 1.01, float("nan"), float("inf")),
        }
        for field, values in bad_values.items():
            for value in values:
                with pytest.raises(HaresEquipmentError, match=field):
                    dw.update_duct_sealing("Gas Furnace", **{field: value})

        with pytest.raises(HaresEquipmentError, match="not found"):
            dw.update_duct_sealing("NoSuch", dse=0.8)
        with pytest.raises(HaresEquipmentError, match="no duct distribution"):
            dw.update_duct_sealing(
                "Electric Resistance Water Heater", dse=0.8
            )

        assert dw.resolved_model() == before_model
        for name, distribution in before.items():
            assert dw.duct_distribution(name) == distribution

    def test_seal_all_ducts_is_atomic_and_counts_only_effective_changes(self):
        from conftest import make_dwelling

        from hares._hares import HaresEquipmentError

        dw = make_dwelling(duration_s=300, time_res_s=60)
        ducted = [
            name
            for name in dw.equipment_names()
            if dw.duct_distribution(name) is not None
        ]
        assert "Gas Furnace" in ducted
        assert "Air Conditioner" in ducted
        before = {name: dw.duct_distribution(name) for name in ducted}

        with pytest.raises(HaresEquipmentError, match="dse"):
            dw.seal_all_ducts(dse=1.5)
        for name in ducted:
            assert dw.duct_distribution(name) == before[name]

        count = dw.seal_all_ducts(dse=0.75)
        assert count == len(ducted)
        for name in ducted:
            distribution = dw.duct_distribution(name)
            assert distribution is not None
            assert distribution["effective_duct_dse"] == 0.75
        assert dw.seal_all_ducts(dse=0.75) == 0


class TestMultiZoneDwelling:
    @pytest.mark.parametrize("form", ["path", "inline", "dict"])
    def test_zone_manifest_forms_build_identical_multi_zone_dwelling(
        self, form: str, tmp_path: Path
    ) -> None:
        """File paths, inline TOML strings, and dicts reach the same canonical
        ZoneManifest schema on ``Dwelling.from_hpxml``: every form builds the
        same zones, labels, and step keys."""
        import json

        from hares import Dwelling

        if form == "path":
            path = tmp_path / "manifest.json"
            path.write_text(json.dumps(multizone_manifest()))
            source: object = str(path)
        elif form == "inline":
            source = multizone_manifest_toml()
        else:
            source = multizone_manifest()
        dw = Dwelling.from_hpxml(
            multizone_hpxml(),
            SCHEDULE,
            WEATHER,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=600,
                warmup=None,
            ),
            defaults=str(HARES_DEFAULTS),
            bldg_id=3,
            zone_manifest=source,  # pyright: ignore[reportArgumentType]  # per-form runtime input
        )

        manifest = multizone_manifest()
        zones = manifest.get("zones")
        assert zones is not None
        manifest_zones = {zone["key"]: zone for zone in zones}
        living = manifest_zones["living"]
        sunroom = manifest_zones["sunroom"]
        living_area = living.get("floor_area_m2")
        living_volume = living.get("volume_m3")
        sunroom_area = sunroom.get("floor_area_m2")
        sunroom_volume = sunroom.get("volume_m3")
        assert living_area is not None and living_volume is not None
        assert sunroom_area is not None and sunroom_volume is not None
        assert dw.zones == [
            {
                "id": 1,
                "key": "living",
                "display_name": "Living",
                "kind": "indoor",
                "conditioning": "conditioned",
                "floor_area_m2": living_area,
                "volume_m3": living_volume,
                "legacy_alias": "Indoor",
            },
            {
                "id": 2,
                "key": "sunroom",
                "display_name": "Sunroom",
                "kind": "indoor",
                "conditioning": "unconditioned",
                "floor_area_m2": sunroom_area,
                "volume_m3": sunroom_volume,
                "legacy_alias": None,
            },
            {
                "id": 3,
                "key": "attic",
                "display_name": "attic",
                "kind": "attic",
                "conditioning": "unconditioned",
                "floor_area_m2": 111.483648,
                "volume_m3": 127.425816075048,
                "legacy_alias": "Attic",
            },
        ]

        dw.initialize()
        step = dw.step()
        assert [key for key in step if key.startswith("Temperature - ")] == [
            "Temperature - Living (C)",
            "Temperature - Sunroom (C)",
            "Temperature - attic (C)",
        ]
        assert "Temperature - Zone_1 (C)" not in step

    def test_doorway_only_multi_zone_uses_declared_zone_labels(self) -> None:
        """A doorway to an unconditioned non-indoor zone activates the
        multi-zone solver even with one indoor zone; its labels must not fall
        back to the legacy single-zone naming rule."""
        from hares import Dwelling, ParsedHpxml

        hpxml_text = (ROOT / "tests/fixtures/hpxml/zones_spaces_v42.xml").read_text()
        hpxml_text = hpxml_text.replace(
            "<SiteType>suburban</SiteType>",
            "<SiteType>suburban</SiteType><ShieldingofHome>normal</ShieldingofHome>",
        )
        hpxml = ParsedHpxml.from_text(
            hpxml_text.replace(
                "      <Enclosure>",
                """      <Enclosure>
        <AirInfiltration>
          <AirInfiltrationMeasurement>
            <SystemIdentifier id="AirInfiltrationMeasurement"/>
            <HousePressure>50.0</HousePressure>
            <BuildingAirLeakage>
              <UnitofMeasure>ACH</UnitofMeasure>
              <AirLeakage>3.0</AirLeakage>
            </BuildingAirLeakage>
            <InfiltrationVolume>3531.47</InfiltrationVolume>
          </AirInfiltrationMeasurement>
        </AirInfiltration>""",
            )
        )
        dw = Dwelling.from_hpxml(
            hpxml,
            SCHEDULE,
            WEATHER,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=600,
                warmup=None,
            ),
            defaults=str(HARES_DEFAULTS),
            zone_manifest={
                "schema_version": 1,
                "zones": [
                    {
                        "key": "living",
                        "kind": "indoor",
                        "conditioning": "conditioned",
                        "display_name": "Living",
                        "floor_area_m2": 40.0,
                        "volume_m3": 100.0,
                    },
                    {
                        "key": "attic",
                        "kind": "attic",
                        "conditioning": "unconditioned",
                        "display_name": "Attic",
                        "floor_area_m2": 20.0,
                        "volume_m3": 50.0,
                    },
                ],
                "doorways": [
                    {
                        "connection_id": "living-attic-door",
                        "zone_a": "living",
                        "zone_b": "attic",
                        "width_m": 0.9,
                        "height_m": 2.1,
                        "open_fraction": 1.0,
                    }
                ],
                "occupancy": [{"zone_key": "living", "share": 1.0}],
            },
        )

        assert [zone["display_name"] for zone in dw.zones] == ["Living", "Attic"]
        dw.initialize()
        assert [key for key in dw.step() if key.startswith("Temperature - ")] == [
            "Temperature - Living (C)",
            "Temperature - Attic (C)",
        ]

    def test_single_zone_step_keys_use_canonical_labels(self) -> None:
        """A legacy single-zone home emits the canonical ``Indoor`` and
        ``Attic`` temperature keys, never the legacy ``Zone_1`` fallback."""
        from hares import Dwelling, ZoneInfoDict

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=600,
                warmup=None,
            ),
            defaults=str(HARES_DEFAULTS),
            bldg_id=4,
        )
        zones = dw.zones
        assert_type(zones, list[ZoneInfoDict])
        assert [(zone["id"], zone["key"], zone["display_name"]) for zone in zones] == [
            (1, "conditioned", "Indoor"),
            (2, "attic", "Attic"),
        ]
        dw.initialize()
        step = dw.step()
        assert [key for key in step if key.startswith("Temperature - ")] == [
            "Temperature - Indoor (C)",
            "Temperature - Attic (C)",
        ]
        assert "Temperature - Zone_1 (C)" not in step
