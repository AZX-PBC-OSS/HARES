"""Final type stub audit for the hares public API."""

from __future__ import annotations

import pytest

import hares
import hares._hares as _hares

# ---------------------------------------------------------------------------
# __all__ consistency
# ---------------------------------------------------------------------------


class TestAllConsistency:
    """__all__ matches actual module exports -- no missing, no extra."""

    def test_all_names_are_importable(self) -> None:
        for name in hares.__all__:
            assert hasattr(hares, name), f"{name!r} in __all__ but not importable"

    def test_no_py_prefixed_names_in_all(self) -> None:
        leaked = [n for n in hares.__all__ if n.startswith("Py")]
        assert leaked == [], f"Py-prefixed names leaked into __all__: {leaked}"

    def test_all_matches_module_exports(self) -> None:
        """Every name in __all__ resolves and every re-export is listed."""
        declared = set(hares.__all__)
        # Verify declared names actually exist
        for name in declared:
            assert hasattr(hares, name), f"{name!r} declared but missing"

        # Verify public names imported from _hares are in __all__
        # (guards against silent re-exports that were forgotten)
        imported_from_hares = {
            name
            for name in vars(hares)
            if not name.startswith("_") and hasattr(_hares, name)
        }
        missing_from_all = imported_from_hares - declared
        assert missing_from_all == set(), (
            f"Names imported from _hares but absent from __all__: {missing_from_all}"
        )


# ---------------------------------------------------------------------------
# Spot-check: Dwelling interface
# ---------------------------------------------------------------------------


class TestDwellingInterface:
    def test_has_expected_classmethods(self) -> None:
        assert callable(hares.Dwelling.from_hpxml)

    def test_has_expected_instance_methods(self) -> None:
        expected = [
            "initialize",
            "timesteps",
            "simulate",
            "finish",
            "health",
            "step",
            "apply_control",
            "add_actor",
            "add_actor_by_name",
            "set_price_signal",
            "set_grid_voltage",
            "telemetry",
            "equipment_descriptors",
            "equipment_names",
            "add_battery",
            "add_pv",
            "add_ev",
            "remove_equipment",
            "replace_equipment",
            "update_equipment",
            "validate_control",
            "reset_with_seed",
            "save_state",
            "load_state",
            "snapshot_state",
            "restore_state",
            "surface_ids",
            "roof_planes",
            "pv_candidates",
            "set_electric_tariff",
            "set_gas_tariff",
            "billing_summaries",
            "tariff_telemetry",
        ]
        for method in expected:
            assert hasattr(hares.Dwelling, method), (
                f"Dwelling missing expected method: {method!r}"
            )


# ---------------------------------------------------------------------------
# Spot-check: Battery interface
# ---------------------------------------------------------------------------


class TestBatteryInterface:
    def test_is_constructable_with_required_args(self) -> None:
        b = hares.Battery(name="test-battery", capacity_j=36000000)
        assert b.name == "test-battery"
        assert b.capacity_j == 36000000

    def test_optional_limits_default_to_none(self) -> None:
        b = hares.Battery(name="b", capacity_j=18000000)
        assert b.max_charge_w is None
        assert b.max_discharge_w is None

    def test_limits_round_trip_when_provided(self) -> None:
        b = hares.Battery(
            name="b", capacity_j=18000000, max_charge_w=2500, max_discharge_w=3000
        )
        assert b.max_charge_w == 2500
        assert b.max_discharge_w == 3000

    def test_repr_is_non_empty_string(self) -> None:
        b = hares.Battery(name="b", capacity_j=18000000)
        assert isinstance(repr(b), str) and repr(b)


# ---------------------------------------------------------------------------
# Spot-check: PV interface
# ---------------------------------------------------------------------------


class TestPvInterface:
    def test_inverter_capacity_and_shading_default_to_none(self) -> None:
        pv = hares.PV(name="pv", capacity_w=4000, tilt=30.0, azimuth=180.0)
        assert pv.inverter_capacity_w is None
        assert pv.shading is None

    def test_inverter_capacity_round_trips(self) -> None:
        pv = hares.PV(
            name="pv",
            capacity_w=400.0,
            tilt=30.0,
            azimuth=180.0,
            inverter_capacity_w=800.0,
        )
        assert pv.inverter_capacity_w == 800.0

    @pytest.mark.parametrize(
        ("shading", "expected"),
        [
            ({"model": "none"}, {"model": "none"}),
            (
                {"model": "fixed", "annual_fraction": 0.15},
                {"model": "fixed", "annual_fraction": 0.15},
            ),
            (
                {"model": "monthly", "fractions": [0.1] * 12},
                {"model": "monthly", "fractions": [0.1] * 12},
            ),
            (
                {
                    "model": "obstruction",
                    "azimuth_deg": 90.0,
                    "elevation_deg": 20.0,
                    "width_deg": 60.0,
                },
                {
                    "model": "obstruction",
                    "azimuth_deg": 90.0,
                    "elevation_deg": 20.0,
                    "width_deg": 60.0,
                },
            ),
            (
                {"model": "horizon", "points": [[180.0, 30.0]]},
                {"model": "horizon", "points": [[180.0, 30.0]]},
            ),
        ],
        ids=["none", "fixed", "monthly", "obstruction", "horizon"],
    )
    def test_shading_variants_round_trip(
        self, shading: dict[str, object], expected: dict[str, object]
    ) -> None:
        pv = hares.PV(
            name="pv",
            capacity_w=4000,
            tilt=30.0,
            azimuth=180.0,
            shading=shading,
        )
        assert pv.shading == expected

    def test_geometric_view_factor_overrides_round_trip(self) -> None:
        pv = hares.PV(
            name="pv",
            capacity_w=4000,
            tilt=90.0,
            azimuth=180.0,
            shading={
                "model": "horizon",
                "points": [[180.0, 30.0]],
                "sky_view_factor": 0.5,
                "ground_view_factor": 0.25,
            },
        )
        assert pv.shading == {
            "model": "horizon",
            "points": [[180.0, 30.0]],
            "sky_view_factor": 0.5,
            "ground_view_factor": 0.25,
        }

    def test_new_fields_are_read_only_and_shading_getter_returns_a_copy(self) -> None:
        pv = hares.PV(
            name="pv",
            capacity_w=400.0,
            tilt=90.0,
            azimuth=180.0,
            inverter_capacity_w=800.0,
            shading={"model": "horizon", "points": [[180.0, 30.0]]},
        )

        with pytest.raises(AttributeError):
            pv.inverter_capacity_w = 1600.0  # pyright: ignore[reportAttributeAccessIssue]  # verify read-only runtime contract
        with pytest.raises(AttributeError):
            pv.shading = {"model": "none"}  # pyright: ignore[reportAttributeAccessIssue]  # verify read-only runtime contract

        shading = pv.shading
        assert shading is not None
        points = shading["points"]
        assert isinstance(points, list)
        point = points[0]
        assert isinstance(point, list)
        point[1] = 45.0
        assert pv.shading == {"model": "horizon", "points": [[180.0, 30.0]]}

    @pytest.mark.parametrize(
        "shading",
        [
            {"model": "none", "extra": 1},
            {"model": "dormer"},
            {"model": "fixed", "annual_fraction": 1.5},
            {"model": "fixed", "annual_fraction": float("nan")},
            {"model": "monthly", "fractions": [0.0] * 11},
            {
                "model": "obstruction",
                "azimuth_deg": 400.0,
                "elevation_deg": 20.0,
                "width_deg": 60.0,
            },
            {
                "model": "obstruction",
                "azimuth_deg": 90.0,
                "elevation_deg": 20.0,
                "width_deg": 60.0,
                "sky_view_factor": 1.5,
            },
            {"model": "horizon", "points": []},
            {"model": "horizon", "points": [[90.0, 10.0], [45.0, 20.0]]},
        ],
        ids=[
            "unknown-key",
            "unknown-model",
            "fraction-out-of-range",
            "fraction-non-finite",
            "monthly-length",
            "azimuth-out-of-range",
            "view-factor-out-of-range",
            "empty-points",
            "unsorted-points",
        ],
    )
    def test_invalid_shading_raises_value_error_at_construction(
        self, shading: dict[str, object]
    ) -> None:
        with pytest.raises(ValueError):
            hares.PV(
                name="pv",
                capacity_w=4000,
                tilt=30.0,
                azimuth=180.0,
                shading=shading,
            )


# ---------------------------------------------------------------------------
# Spot-check: EV interface
# ---------------------------------------------------------------------------


class TestEvInterface:
    def test_charging_fields_default_to_none(self) -> None:
        ev = hares.EV(name="ev", capacity_j=270000000)
        assert ev.charging_level is None
        assert ev.l1_current_a is None
        assert ev.l1_voltage_v is None

    def test_charging_fields_round_trip_when_provided(self) -> None:
        ev = hares.EV(
            name="ev",
            capacity_j=270000000,
            charging_level=hares.ChargingLevel.L1,
            l1_current_a=16.0,
            l1_voltage_v=230.0,
        )
        assert ev.charging_level == hares.ChargingLevel.L1
        assert ev.l1_current_a == 16.0
        assert ev.l1_voltage_v == 230.0

    def test_chemistry_and_fuel_economy_round_trip_when_provided(self) -> None:
        ev = hares.EV(
            name="ev",
            capacity_j=270000000,
            chemistry=hares.BatteryChemistry.lfp(),
            fuel_economy_j_per_m=671.08,
        )
        assert ev.chemistry == hares.BatteryChemistry.lfp()
        assert ev.fuel_economy_j_per_m == 671.08

    def test_from_vehicle_with_archetype_accepts_power_override(self) -> None:
        ev = hares.EV.from_vehicle_with_archetype(
            hares.VehicleId.tesla_model_y_lr(),
            hares.EvArchetypeId.daily_commuter_l1(),
            max_charging_power_w=3680.0,
        )
        assert ev.max_charging_power_w == 3680.0
        assert ev.charging_level == hares.ChargingLevel.L1


# ---------------------------------------------------------------------------
# Spot-check: ControlSignal interface
# ---------------------------------------------------------------------------


class TestControlSignalInterface:
    def test_thermal_setpoint_smoke(self) -> None:
        sig = hares.ControlSignal.thermal_setpoint(heat_c=20.0, cool_c=24.0)
        assert sig is not None

    def test_power_setpoint_smoke(self) -> None:
        sig = hares.ControlSignal.power_setpoint(active_power_w=3000.0)
        assert sig is not None

    def test_to_dict_returns_dict(self) -> None:
        sig = hares.ControlSignal.thermal_setpoint(heat_c=20.0)
        d = sig.to_dict()
        assert isinstance(d, dict)
        assert d  # non-empty

    def test_from_dict_round_trip(self) -> None:
        sig = hares.ControlSignal.power_setpoint(active_power_w=2000.0)
        d = sig.to_dict()
        sig2 = hares.ControlSignal.from_dict(d)
        assert sig2.to_dict() == d

    def test_repr_is_non_empty_string(self) -> None:
        sig = hares.ControlSignal.thermal_setpoint(heat_c=18.0)
        assert isinstance(repr(sig), str) and repr(sig)

    def test_has_expected_factory_methods(self) -> None:
        factories = [
            "power_setpoint",
            "thermal_setpoint",
            "thermal_setpoint_delta",
            "soc_target",
            "humidity_setpoint",
            "power_limit",
            "duty_cycle",
            "grid_connect",
            "self_consumption",
            "curtailment_percent",
            "reactive_setpoint",
            "load_fraction",
            "mode_override",
            "mode_override_str",
            "mode_override_release",
            "demand_response",
            "demand_response_str",
            "inverter_priority_mode",
            "protocol_native",
            "power_factor_setpoint",
            "ideal_capacity_mode_override",
        ]
        for name in factories:
            assert hasattr(hares.ControlSignal, name), (
                f"ControlSignal missing factory: {name!r}"
            )


# ---------------------------------------------------------------------------
# Spot-check: EndUse enum
# ---------------------------------------------------------------------------


class TestEndUseEnum:
    def test_standard_variants_are_accessible(self) -> None:
        variants = [
            "HVAC_HEATING",
            "HVAC_COOLING",
            "WATER_HEATING",
            "LIGHTING",
            "PLUG_LOADS",
            "REFRIGERATION",
            "VENTILATION",
            "BATTERY",
            "PV",
            "EV",
            "GENERATOR",
            "DEHUMIDIFIER",
            "OTHER",
        ]
        for v in variants:
            assert hasattr(hares.EndUse, v), f"EndUse missing variant: {v!r}"

    def test_hvac_heating_is_standard(self) -> None:
        assert hares.EndUse.HVAC_HEATING.is_standard()

    def test_custom_is_not_standard(self) -> None:
        custom = hares.EndUse.custom("my_load")
        assert not custom.is_standard()

    def test_as_str_returns_string(self) -> None:
        result = hares.EndUse.HVAC_HEATING.as_str()
        assert isinstance(result, str) and result

    def test_equality_and_hash(self) -> None:
        a = hares.EndUse.HVAC_HEATING
        b = hares.EndUse.HVAC_HEATING
        assert a == b
        assert hash(a) == hash(b)

    def test_different_variants_not_equal(self) -> None:
        assert hares.EndUse.HVAC_HEATING != hares.EndUse.HVAC_COOLING


# ---------------------------------------------------------------------------
# Spot-check: FuelType enum
# ---------------------------------------------------------------------------


class TestFuelTypeEnum:
    def test_factory_constructors(self) -> None:
        assert hares.FuelType.electric() is not None
        assert hares.FuelType.gas() is not None
        assert hares.FuelType.propane() is not None
        assert hares.FuelType.oil() is not None
        assert hares.FuelType.no_fuel() is not None

    def test_equality(self) -> None:
        assert hares.FuelType.electric() == hares.FuelType.electric()
        assert hares.FuelType.electric() != hares.FuelType.gas()

    def test_from_str(self) -> None:
        ft = hares.FuelType.from_str("Electric")
        assert ft == hares.FuelType.electric()

    def test_repr_and_str_are_strings(self) -> None:
        ft = hares.FuelType.electric()
        assert isinstance(repr(ft), str)
        assert isinstance(str(ft), str)


# ---------------------------------------------------------------------------
# Spot-check: Mode enum
# ---------------------------------------------------------------------------


class TestModeEnum:
    def test_off_factory(self) -> None:
        m = hares.Mode.off()
        assert m is not None

    def test_equality(self) -> None:
        assert hares.Mode.off() == hares.Mode.off()
        assert hares.Mode.off() != hares.Mode.heating()

    def test_operating_mode_alias(self) -> None:
        # OperatingMode must be the same class as Mode
        assert hares.OperatingMode is hares.Mode

    def test_factory_methods_present(self) -> None:
        factories = [
            "off", "heating", "cooling", "standby", "defrost",
            "charging", "discharging", "heating_hp", "heating_er",
            "heating_hp_and_er", "heat_pump_wh", "backup_element",
        ]
        for name in factories:
            assert hasattr(hares.Mode, name), f"Mode missing factory: {name!r}"


# ---------------------------------------------------------------------------
# Spot-check: SimulationConfig interface
# ---------------------------------------------------------------------------


class TestSimulationConfigInterface:
    def test_construction(self) -> None:
        cfg = hares.SimulationConfig(start_time="2024-01-01T00:00:00Z", duration=3600)
        assert cfg is not None

    def test_properties_readable_after_construction(self) -> None:
        cfg = hares.SimulationConfig(start_time="2024-01-01T00:00:00Z", duration=3600, time_res=60)
        assert cfg.duration == 3600
        assert cfg.time_res == 60

    def test_mutable_properties_are_settable(self) -> None:
        cfg = hares.SimulationConfig(start_time="2024-01-01T00:00:00Z", duration=3600)
        cfg.duration = 7200
        assert cfg.duration == 7200

    def test_repr_is_non_empty_string(self) -> None:
        cfg = hares.SimulationConfig(start_time="2024-01-01T00:00:00Z", duration=3600)
        assert isinstance(repr(cfg), str) and repr(cfg)

    def test_optional_properties_accept_none(self) -> None:
        cfg = hares.SimulationConfig(
            start_time="2024-01-01T00:00:00Z", duration=3600, civil_timezone=None
        )
        assert cfg.civil_timezone is None
