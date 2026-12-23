"""Tests for equipment mutation API -- add, remove, replace, update equipment at runtime."""

import json
import math
import struct
from array import array
from collections.abc import Callable
from typing import assert_type

import pytest
from conftest import (
    HARES_DEFAULTS,
    HPXML,
    ROOT,
    SCHEDULE,
    WEATHER,
    make_dwelling,
    make_hybrid_battery,
)

import hares
from hares._hares import HaresConfigError, HaresEquipmentError, HaresSimulationError


def _make_dwelling():
    dw = make_dwelling(duration_s=3600, time_res_s=60)
    dw.initialize()
    return dw


def _zero_solar_override(surface_ids, n_steps=3):
    import numpy as np

    return {
        int(sid): {
            "direct": np.zeros(n_steps),
            "diffuse": np.zeros(n_steps),
            "reflected": np.zeros(n_steps),
            "aoi": np.zeros(n_steps),
        }
        for sid in surface_ids
    }


class TestAddEquipment:
    def test_add_battery_appears_in_equipment_names(self):
        from hares import Battery

        dw = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat)
        assert "TestBat" in dw.equipment_names()

    def test_add_battery_step_succeeds(self):
        from hares import Battery

        dw2 = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000, max_charge_w=5000, max_discharge_w=5000)
        dw2.add_battery(bat)
        result = dw2.step()
        assert "timestamp" in result

        # Battery should appear in telemetry
        tel = dw2.telemetry().equipment()
        assert "TestBat" in tel["names"], "Battery should appear in equipment telemetry"

    def test_add_pv_appears_in_equipment_names(self):
        from hares import PV

        dw = _make_dwelling()
        pv = PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0)
        dw.add_pv(pv)
        assert "TestPV" in dw.equipment_names()

    def test_add_pv_step_succeeds(self):
        from hares import PV

        dw = _make_dwelling()
        pv = PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0)
        dw.add_pv(pv)
        result = dw.step()
        assert "timestamp" in result

        # PV should appear in equipment telemetry after stepping
        tel = dw.telemetry().equipment()
        assert "TestPV" in tel["names"], "PV should appear in equipment telemetry"

    def test_add_ev_appears_in_equipment_names(self):
        from hares import EV

        dw = _make_dwelling()
        ev = EV("TestEV", capacity_j=270000000)
        dw.add_ev(ev)
        assert "TestEV" in dw.equipment_names()

    def test_add_ev_step_succeeds(self):
        from hares import EV

        dw = _make_dwelling()
        ev = EV("TestEV", capacity_j=270000000, max_charging_power_w=7200)
        dw.add_ev(ev)
        result = dw.step()
        assert "timestamp" in result

        # EV should appear in equipment telemetry after stepping
        tel = dw.telemetry().equipment()
        assert "TestEV" in tel["names"], "EV should appear in equipment telemetry"

    def test_add_battery_rejects_duplicate_name(self):
        from hares import Battery

        dw = _make_dwelling()
        bat1 = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat1)
        bat2 = Battery("TestBat", capacity_j=43200000)
        with pytest.raises(ValueError, match="duplicate equipment name"):
            dw.add_battery(bat2)

    def test_add_pv_rejects_duplicate_name(self):
        from hares import PV

        dw = _make_dwelling()
        pv1 = PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0)
        dw.add_pv(pv1)
        pv2 = PV("TestPV", capacity_w=3000, tilt=20.0, azimuth=200.0)
        with pytest.raises(ValueError, match="duplicate equipment name"):
            dw.add_pv(pv2)

    def test_add_ev_rejects_duplicate_name(self):
        from hares import EV

        dw = _make_dwelling()
        ev1 = EV("TestEV", capacity_j=270000000)
        dw.add_ev(ev1)
        ev2 = EV("TestEV", capacity_j=216000000)
        with pytest.raises(ValueError, match="duplicate equipment name"):
            dw.add_ev(ev2)

    def test_add_protocol_bridge_appears_in_equipment_names(self):
        from hares import ProtocolBridge

        dw = _make_dwelling()
        bridge = ProtocolBridge("TestBridge")
        dw.add_protocol_bridge(bridge)
        assert "TestBridge" in dw.equipment_names()

    def test_add_protocol_bridge_step_succeeds(self):
        from hares import ProtocolBridge

        dw = _make_dwelling()
        bridge = ProtocolBridge("TestBridge")
        dw.add_protocol_bridge(bridge)
        result = dw.step()
        assert "timestamp" in result

        tel = dw.telemetry().equipment()
        assert "TestBridge" in tel["names"], (
            "ProtocolBridge should appear in equipment telemetry"
        )

    def test_add_protocol_bridge_with_registered_protocols(self):
        from hares import ProtocolBridge

        dw = _make_dwelling()
        bridge = ProtocolBridge("FilteredBridge", registered_protocols=[1, 42, 99])
        dw.add_protocol_bridge(bridge)
        assert "FilteredBridge" in dw.equipment_names()
        result = dw.step()
        assert "timestamp" in result

    def test_add_protocol_bridge_with_json_handler(self):
        from hares import ProtocolBridge

        dw = _make_dwelling()
        bridge = ProtocolBridge("RoutedBridge", json_handlers=[17])
        dw.add_protocol_bridge(bridge)
        assert "RoutedBridge" in dw.equipment_names()
        result = dw.step()
        assert "timestamp" in result

        tel = dw.telemetry().equipment()
        assert "RoutedBridge" in tel["names"], (
            "ProtocolBridge with JSON handler should appear in equipment telemetry"
        )


    def test_ev_max_charging_kw_config_key_applied(self):
        """Regression: max_charging_kw must map to max_charging_power_kw config key.

        Starts the EV plugged in at home with low SOC so it charges on the first
        step. Configures max_charging_power_w=3600 (below L2 default ~7.7 kW). If the
        config key were wrong, the EV would charge at the default power.
        """
        from hares import EV, EvConnectionState

        dw = _make_dwelling()
        ev = EV(
            "TestEV",
            capacity_j=216000000,
            max_charging_power_w=3600,
            initial_soc=0.2,
            initial_connection_state=EvConnectionState.HomePluggedIn,
        )
        dw.add_ev(ev)

        dw.step()
        tel = dw.telemetry().equipment()
        names = tel["names"]
        powers = tel["power_w"]
        ev_idx = names.index("TestEV")
        ev_power = powers[ev_idx]

        assert ev_power > 0, "EV did not charge despite being plugged in with low SOC"
        assert ev_power <= 3600.0 + 1e-6, (
            f"EV charged at {ev_power:.2f} W, exceeding configured max of 3.6 kW"
        )


class TestAddEvChargingConfiguration:
    """The EV charging level, L1 circuit, and power ceiling reach the charging
    physics through ``Dwelling.add_ev``, and invalid configs fail closed."""

    @staticmethod
    def _first_step_power(dw, name):
        dw.step()
        tel = dw.telemetry().equipment()
        return tel["power_w"][tel["names"].index(name)]

    @pytest.mark.parametrize("power_w", [15000.0, 2300.0])
    def test_charges_at_exact_configured_power(self, power_w):
        from hares import EV

        dw = _make_dwelling()
        # Warm pack and low SOC: the first step draws the configured EVSE
        # ceiling rather than being bounded by the cold-start heater or the
        # taper toward the target.
        dw.add_ev(
            EV(
                "TestEV",
                capacity_j=270000000,
                max_charging_power_w=power_w,
                initial_soc=0.2,
                battery_temp_c=20.0,
            )
        )
        assert self._first_step_power(dw, "TestEV") == pytest.approx(power_w, rel=1e-9)

    def test_l1_circuit_reaches_charging_physics(self):
        from hares import EV, ChargingLevel

        dw = _make_dwelling()
        dw.add_ev(
            EV(
                "L1EV",
                capacity_j=270000000,
                charging_level=ChargingLevel.L1,
                l1_current_a=16.0,
                l1_voltage_v=230.0,
                initial_soc=0.2,
                battery_temp_c=20.0,
            )
        )
        # The 16 A x 230 V = 3,680 W circuit governs the L1 session.
        assert self._first_step_power(dw, "L1EV") == pytest.approx(3680.0, rel=1e-9)

    @pytest.mark.parametrize("capacity_j", [144_000_000.0, 270_000_000.0])
    def test_l1_omitted_power_defaults_to_l1_not_l2(self, capacity_j):
        from hares import EV, ChargingLevel

        dw = _make_dwelling()
        dw.add_ev(
            EV(
                "DefaultL1EV",
                capacity_j=capacity_j,
                charging_level=ChargingLevel.L1,
                initial_soc=0.2,
                battery_temp_c=20.0,
            )
        )
        # Plain L1 without explicit power or circuit defaults to the 1,800 W
        # L1 preset rating rather than an L2 size-tier default (7,200/11,500 W).
        assert self._first_step_power(dw, "DefaultL1EV") == pytest.approx(1800.0, rel=1e-9)

    @pytest.mark.parametrize(
        ("current_a", "voltage_v", "field"),
        [
            (-1.0, 120.0, "l1_current_a"),
            (16.0, float("nan"), "l1_voltage_v"),
            (200.0, 230.0, "l1_current_a"),
        ],
        ids=["negative-current", "non-finite-voltage", "above-ac-envelope"],
    )
    def test_invalid_l1_circuit_with_omitted_power_reports_circuit_error(
        self, current_a, voltage_v, field
    ):
        from hares import EV, ChargingLevel

        dw = _make_dwelling()
        with pytest.raises(ValueError, match=field):
            dw.add_ev(
                EV(
                    "InvalidL1EV",
                    capacity_j=270000000,
                    charging_level=ChargingLevel.L1,
                    l1_current_a=current_a,
                    l1_voltage_v=voltage_v,
                )
            )

    def test_rejects_power_above_ac_envelope(self):
        from hares import EV
        from hares._hares import HaresEquipmentError

        dw = _make_dwelling()
        with pytest.raises(HaresEquipmentError, match="max_charging_power_w"):
            dw.add_ev(EV("TestEV", capacity_j=270000000, max_charging_power_w=50000.0))

    @pytest.mark.parametrize(
        "fuel_economy_j_per_m",
        [0.0, -1.0, float("nan"), float("inf"), float("-inf")],
        ids=["zero", "negative", "nan", "infinite", "negative-infinite"],
    )
    def test_rejects_invalid_fuel_economy(self, fuel_economy_j_per_m):
        from hares import EV

        dw = _make_dwelling()
        with pytest.raises(ValueError, match="fuel_economy_j_per_m"):
            dw.add_ev(
                EV(
                    "TestEV",
                    capacity_j=270000000,
                    fuel_economy_j_per_m=fuel_economy_j_per_m,
                )
            )

    def test_rejects_l1_current_without_voltage(self):
        from hares import EV
        from hares._hares import HaresEquipmentError

        dw = _make_dwelling()
        with pytest.raises(HaresEquipmentError, match="l1_voltage_v"):
            dw.add_ev(EV("TestEV", capacity_j=270000000, l1_current_a=16.0))


class TestRemoveEquipment:
    def test_remove_added_equipment(self):
        from hares import Battery

        dw = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat)
        assert "TestBat" in dw.equipment_names()

        dw.remove_equipment("TestBat")
        assert "TestBat" not in dw.equipment_names()

    def test_remove_nonexistent_raises(self):
        from hares._hares import HaresConfigError

        dw = _make_dwelling()
        # HaresConfigError is a ValueError subclass; catch the specific type.
        with pytest.raises(HaresConfigError, match="not found"):
            dw.remove_equipment("NoSuchEquipment")

    def test_step_after_remove_succeeds(self):
        from hares import Battery

        dw = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat)
        dw.remove_equipment("TestBat")
        result = dw.step()
        assert "timestamp" in result

        # After removal, the battery must not appear in equipment telemetry
        tel = dw.telemetry().equipment()
        assert "TestBat" not in tel["names"], (
            "Removed battery should not appear in equipment telemetry"
        )

    def test_removing_pv_releases_its_surface(self):
        from hares import PV

        dw = _make_dwelling()
        envelope_surfaces = set(dw.surface_ids())
        dw.add_pv(PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0))
        assert len(set(dw.surface_ids()) - envelope_surfaces) == 1

        dw.remove_equipment("TestPV")

        assert set(dw.surface_ids()) == envelope_surfaces

    def test_removing_one_of_two_shared_orientation_panels_keeps_its_surface(self):
        from hares import PV

        dw = _make_dwelling()
        envelope_surfaces = set(dw.surface_ids())
        dw.add_pv(PV("RoofA", capacity_w=5000, tilt=30.0, azimuth=180.0))
        dw.add_pv(PV("RoofB", capacity_w=4000, tilt=30.0, azimuth=180.0))
        shared = set(dw.surface_ids()) - envelope_surfaces
        assert len(shared) == 1

        dw.remove_equipment("RoofA")

        # RoofB still reads the shared orientation surface.
        assert set(dw.surface_ids()) - envelope_surfaces == shared

    def test_clear_equipment_releases_pv_surfaces(self):
        from hares import PV

        dw = _make_dwelling()
        envelope_surfaces = set(dw.surface_ids())
        dw.add_pv(PV("RoofA", capacity_w=5000, tilt=30.0, azimuth=180.0))
        dw.add_pv(PV("RoofB", capacity_w=4000, tilt=45.0, azimuth=90.0))
        assert len(set(dw.surface_ids()) - envelope_surfaces) == 2

        dw.clear_equipment()

        assert set(dw.surface_ids()) == envelope_surfaces

    def test_removing_pv_preserves_surviving_array_output(self):
        """The remaining array reads its own irradiance after cleanup."""
        from pathlib import Path

        from hares import Dwelling, DwellingBlueprint, SimulationConfig

        hpxml = str(Path(HPXML).with_name("base-pv.xml"))

        def config():
            return SimulationConfig(
                start_time="2019-07-01T12:00:00",
                duration=120,
                time_res=60,
                master_seed=0,
            )

        changed = Dwelling.from_hpxml(
            hpxml,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=config(),
        )
        changed.initialize()
        changed.remove_equipment("PV #1")

        blueprint = DwellingBlueprint.from_hpxml(
            hpxml,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=config(),
        )
        blueprint.remove_equipment("PV #1")
        control = blueprint.build()
        control.initialize()

        changed.step()
        control.step()
        changed_telemetry = changed.telemetry().equipment()
        control_telemetry = control.telemetry().equipment()
        changed_power = changed_telemetry["power_w"][
            changed_telemetry["names"].index("PV #2")
        ]
        control_power = control_telemetry["power_w"][
            control_telemetry["names"].index("PV #2")
        ]
        assert changed_power == pytest.approx(control_power, rel=1e-9)


class TestReplaceEquipment:
    def test_replace_battery_with_new_battery(self):
        from hares import Battery

        dw = _make_dwelling()
        bat1 = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat1)

        bat2 = Battery("TestBat", capacity_j=72000000)
        dw.replace_equipment("TestBat", bat2)

        # Name should still be present
        assert "TestBat" in dw.equipment_names()

        # Verify descriptor shows updated equipment
        descs = {d.name: d for d in dw.equipment_descriptors()}
        assert "TestBat" in descs

    def test_replace_nonexistent_raises(self):
        from hares import Battery
        from hares._hares import HaresConfigError

        dw = _make_dwelling()
        bat = Battery("NoSuch", capacity_j=36000000)
        # HaresConfigError is a ValueError subclass; catch the specific type.
        with pytest.raises(HaresConfigError, match="not found"):
            dw.replace_equipment("NoSuch", bat)

    def test_step_after_replace_succeeds(self):
        from hares import Battery

        dw = _make_dwelling()
        bat1 = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat1)

        bat2 = Battery("TestBat", capacity_j=72000000, max_charge_w=10000, max_discharge_w=10000)
        dw.replace_equipment("TestBat", bat2)

        result = dw.step()
        assert "timestamp" in result

        # After replacement, the battery should still appear in telemetry
        tel = dw.telemetry().equipment()
        assert "TestBat" in tel["names"], (
            "Replaced battery should still appear in equipment telemetry"
        )
        # SOC should be a valid number (not NaN), confirming the new battery is active
        idx = tel["names"].index("TestBat")
        import math
        assert not math.isnan(tel["soc"][idx]), (
            "Replaced battery SOC should not be NaN"
        )

    def test_replacement_battery_uses_its_configuration(self):
        from hares import Battery, ControlSignal

        # Summer noon: the pack is warm enough that its configured 10 kW
        # charge rating, not the cold-start derate, sets the ceiling.
        dw = make_dwelling(
            duration_s=3600,
            time_res_s=60,
            start_time="2019-07-01T12:00:00",
        )
        dw.add_battery(Battery("TestBat", capacity_j=36000000))
        dw.replace_equipment(
            "TestBat",
            Battery(
                "TestBat",
                capacity_j=72000000,
                max_charge_w=10000,
                max_discharge_w=10000,
                initial_soc=0.2,
                standby_power_w=0.0,
            ),
        )
        dw.apply_control("TestBat", ControlSignal.power_setpoint(active_power_w=10000))

        dw.step()

        tel = dw.telemetry().equipment()
        assert tel["power_w"][tel["names"].index("TestBat")] == pytest.approx(10000)

    def test_replacement_battery_preserves_configured_luts(self):
        from hares import Battery, LutType

        dw = _make_dwelling()
        dw.add_battery(Battery("TestBat", capacity_j=36000000))
        dw.replace_equipment(
            "TestBat",
            Battery(
                "TestBat",
                capacity_j=36000000,
                ocv_table=[(0.0, 2.8), (0.5, 3.3), (1.0, 3.6)],
                uneg_table=[(0.0, 1.2), (0.5, 0.12), (1.0, 0.08)],
            ),
        )

        assert dw.has_equipment_lut("TestBat", LutType.Ocv)
        assert dw.has_equipment_lut("TestBat", LutType.UNeg)

    def test_replacement_pv_uses_its_configuration(self):
        from hares import PV

        dw = make_dwelling(
            duration_s=3600,
            time_res_s=60,
            start_time="2019-01-01T12:00:00",
        )
        dw.add_pv(PV("TestPV", capacity_w=1000, tilt=30.0, azimuth=180.0))
        dw.replace_equipment(
            "TestPV",
            PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0),
        )

        dw.step()

        tel = dw.telemetry().equipment()
        power_w = tel["power_w"][tel["names"].index("TestPV")]
        # The old 1 kW panel cannot produce this much power; the configured
        # 5 kW replacement can at solar noon.
        assert power_w < -1000.0

    def test_rejected_pv_replacement_registers_no_surface(self):
        from hares import PV
        from hares._hares import HaresConfigError

        dw = _make_dwelling()
        dw.add_pv(PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0))
        surfaces = dw.surface_ids()

        # A replacement the dwelling refuses (here, a missing target) leaves
        # the registered irradiance surfaces unchanged even though the new
        # panel was built and initialized.
        with pytest.raises(HaresConfigError, match="not found"):
            dw.replace_equipment(
                "No Such PV",
                PV("TestPV", capacity_w=5000, tilt=45.0, azimuth=90.0),
            )

        assert dw.surface_ids() == surfaces

    def test_pv_replacement_releases_superseded_surface(self):
        from hares import PV

        dw = _make_dwelling()
        envelope_surfaces = set(dw.surface_ids())
        dw.add_pv(PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0))
        old_pv_surfaces = set(dw.surface_ids()) - envelope_surfaces
        assert len(old_pv_surfaces) == 1

        dw.replace_equipment(
            "TestPV",
            PV("TestPV", capacity_w=5000, tilt=45.0, azimuth=90.0),
        )

        new_surfaces = set(dw.surface_ids())
        new_pv_surfaces = new_surfaces - envelope_surfaces
        assert len(new_pv_surfaces) == 1
        assert new_pv_surfaces != old_pv_surfaces

    def test_replacement_override_need_not_carry_the_superseded_surface(self):
        from hares import PV

        dw = _make_dwelling()
        envelope_surfaces = set(dw.surface_ids())
        dw.add_pv(PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0))
        superseded = set(dw.surface_ids()) - envelope_surfaces
        dw.replace_equipment(
            "TestPV",
            PV("TestPV", capacity_w=5000, tilt=45.0, azimuth=90.0),
        )
        live = set(dw.surface_ids()) - envelope_surfaces

        # An override carrying only the live surfaces (the envelope plus the
        # replacement's orientation) is accepted: the superseded orientation
        # is no longer required, so a removed panel does not widen the
        # override contract.
        dw.set_solar_override(
            _zero_solar_override((envelope_surfaces | live) - superseded)
        )

        assert dw.has_solar_override()

    def test_pv_replacement_rejected_when_active_override_lacks_new_surface(self):
        from hares import PV
        from hares._hares import HaresConfigError

        dw = _make_dwelling()
        dw.add_pv(PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0))
        surfaces = dw.surface_ids()
        dw.set_solar_override(_zero_solar_override(surfaces))

        with pytest.raises(HaresConfigError, match="PV surface"):
            dw.replace_equipment(
                "TestPV",
                PV("TestPV", capacity_w=5000, tilt=45.0, azimuth=90.0),
            )

        assert dw.surface_ids() == surfaces
        assert dw.equipment_names().count("TestPV") == 1
        dw.step()

    def test_replacement_protocol_bridge_uses_its_handlers(self):
        from hares import EV, ControlSignal, ProtocolBridge

        dw = _make_dwelling()
        dw.add_protocol_bridge(ProtocolBridge("Bridge"))
        dw.add_ev(
            EV(
                "TestEV",
                capacity_j=270000000,
                max_charging_power_w=7200,
                initial_soc=0.2,
                battery_temp_c=20.0,
            )
        )
        dw.replace_equipment("Bridge", ProtocolBridge("Bridge", json_handlers=[17]))
        payload = (
            b'[{"target":"TestEV","signal":{"PowerSetpoint":'
            b'{"active_power_w":1234.0,"reactive_power_var":null}}}]'
        )

        dw.apply_control("Bridge", ControlSignal.protocol_native(17, payload))
        dw.step()

        tel = dw.telemetry().equipment()
        assert tel["power_w"][tel["names"].index("TestEV")] == pytest.approx(1234.0)

    def test_replacement_ev_uses_its_l1_circuit_configuration(self):
        from hares import EV, ChargingLevel

        dw = _make_dwelling()
        dw.add_ev(EV("TestEV", capacity_j=270000000, max_charging_power_w=7200))
        dw.replace_equipment(
            "TestEV",
            EV(
                "TestEV",
                capacity_j=270000000,
                charging_level=ChargingLevel.L1,
                l1_current_a=16.0,
                l1_voltage_v=230.0,
                initial_soc=0.2,
                battery_temp_c=20.0,
            ),
        )

        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestEV")
        assert tel["power_w"][idx] == pytest.approx(3680.0, rel=1e-9)

    def test_replacement_ev_preserves_and_uses_configured_charging_curve_lut(self):
        import numpy as np

        from hares import EV, LutType

        dw = _make_dwelling()
        dw.add_ev(
            EV(
                "TestEV",
                capacity_j=270000000,
                max_charging_power_w=7200,
                initial_soc=0.2,
                battery_temp_c=20.0,
            )
        )
        # A charging curve that halves the configured ceiling at every SOC
        # and temperature: if the replacement loses the LUT, the pack charges
        # at the full 7200 W instead of 3600 W.
        lut = {
            "soc_grid": np.array([0.0, 0.5, 1.0]),
            "temp_grid": np.array([0.0, 40.0]),
            "crate_grid": np.array([1.0]),
            "soh_grid": np.array([1.0]),
            "lut": np.full((3, 2, 1, 1), 0.5, dtype=np.float32),
        }
        dw.replace_equipment(
            "TestEV",
            EV(
                "TestEV",
                capacity_j=270000000,
                max_charging_power_w=7200,
                initial_soc=0.2,
                battery_temp_c=20.0,
                charging_curve_lut=lut,
            ),
        )

        assert dw.has_equipment_lut("TestEV", LutType.ChargingCurve)

        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestEV")
        assert tel["power_w"][idx] == pytest.approx(3600.0, rel=1e-6)

    def test_invalid_ev_replacement_leaves_the_original_unchanged(self):
        from hares import EV
        from hares._hares import HaresEquipmentError

        dw = _make_dwelling()
        dw.add_ev(
            EV(
                "TestEV",
                capacity_j=270000000,
                max_charging_power_w=7200,
                initial_soc=0.2,
                battery_temp_c=20.0,
            )
        )

        with pytest.raises(HaresEquipmentError, match="max_charging_power_w"):
            dw.replace_equipment(
                "TestEV",
                EV("TestEV", capacity_j=270000000, max_charging_power_w=50000),
            )

        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestEV")
        assert tel["power_w"][idx] == pytest.approx(7200.0, rel=1e-9)


class TestUpdateEquipment:
    def test_update_battery_ocv_table(self):
        from hares import Battery

        dw = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat)

        # LFP-style OCV curve (lower voltages than NMC)
        ocv_data = [
            (0.0, 2.8),
            (0.1, 3.1),
            (0.2, 3.2),
            (0.3, 3.22),
            (0.4, 3.24),
            (0.5, 3.26),
            (0.6, 3.28),
            (0.7, 3.30),
            (0.8, 3.32),
            (0.9, 3.35),
            (1.0, 3.60),
        ]
        dw.update_equipment("TestBat", ocv_table=ocv_data)

        result = dw.step()
        assert "timestamp" in result

        # Battery should be present in telemetry with valid SOC after LUT update
        tel = dw.telemetry().equipment()
        assert "TestBat" in tel["names"]
        idx = tel["names"].index("TestBat")
        import math
        assert not math.isnan(tel["soc"][idx]), (
            "Battery SOC should be valid after OCV table update"
        )
        assert not math.isnan(tel["power_w"][idx]), (
            "Battery power should be valid after OCV table update"
        )

    def test_update_battery_uneg_table(self):
        from hares import Battery

        dw = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat)

        uneg_data = [
            (0.0, 1.3),
            (0.1, 0.25),
            (0.2, 0.18),
            (0.3, 0.15),
            (0.4, 0.13),
            (0.5, 0.12),
            (0.6, 0.12),
            (0.7, 0.11),
            (0.8, 0.09),
            (0.9, 0.09),
            (1.0, 0.09),
        ]
        dw.update_equipment("TestBat", uneg_table=uneg_data)
        result = dw.step()
        assert "timestamp" in result

        # Battery should be present in telemetry with valid SOC after Uneg table update
        tel = dw.telemetry().equipment()
        assert "TestBat" in tel["names"]
        idx = tel["names"].index("TestBat")
        import math
        assert not math.isnan(tel["soc"][idx]), (
            "Battery SOC should be valid after Uneg table update"
        )
        assert not math.isnan(tel["power_w"][idx]), (
            "Battery power should be valid after Uneg table update"
        )

    def test_update_nonexistent_raises(self):
        from hares._hares import HaresEquipmentError

        dw = _make_dwelling()
        # HaresEquipmentError is a ValueError subclass; catch the specific type.
        with pytest.raises(HaresEquipmentError, match="not found"):
            dw.update_equipment(
                "NoSuch",
                ocv_table=[(0.0, 3.0), (1.0, 4.2)],
            )

    def test_update_requires_kwargs(self):
        dw = _make_dwelling()
        with pytest.raises(ValueError, match="at least one keyword"):
            dw.update_equipment("anything")


class TestSetEquipmentLut:
    def test_set_ocv_from_dict(self):
        from hares import Battery, LutType

        dw = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat)

        ocv_dict = {
            "soc": [0.0, 0.2, 0.4, 0.6, 0.8, 1.0],
            "voltage": [3.0, 3.3, 3.5, 3.7, 3.9, 4.2],
        }
        dw.set_equipment_lut("TestBat", LutType.ocv(), ocv_dict)
        result = dw.step()
        assert "timestamp" in result

        # Battery should report valid telemetry after LUT injection
        tel = dw.telemetry().equipment()
        assert "TestBat" in tel["names"]
        idx = tel["names"].index("TestBat")
        import math
        assert not math.isnan(tel["soc"][idx]), (
            "Battery SOC should be valid after set_equipment_lut"
        )
        assert not math.isnan(tel["power_w"][idx]), (
            "Battery power should be valid after set_equipment_lut"
        )

    def test_clear_ocv_lut(self):
        from hares import Battery, LutType

        dw = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000)
        dw.add_battery(bat)

        ocv_dict = {
            "soc": [0.0, 0.2, 0.4, 0.6, 0.8, 1.0],
            "voltage": [3.0, 3.3, 3.5, 3.7, 3.9, 4.2],
        }
        dw.set_equipment_lut("TestBat", LutType.ocv(), ocv_dict)
        dw.clear_equipment_lut("TestBat", LutType.ocv())
        result = dw.step()
        assert "timestamp" in result

        # After clearing the custom LUT, the battery should still function
        # with valid telemetry (reverts to default OCV curve)
        tel = dw.telemetry().equipment()
        assert "TestBat" in tel["names"]
        idx = tel["names"].index("TestBat")
        import math
        assert not math.isnan(tel["soc"][idx]), (
            "Battery SOC should be valid after clearing OCV LUT"
        )
        assert not math.isnan(tel["power_w"][idx]), (
            "Battery power should be valid after clearing OCV LUT"
        )

    def test_set_lut_nonexistent_raises(self):
        from hares import LutType
        from hares._hares import HaresEquipmentError

        dw = _make_dwelling()
        # HaresEquipmentError is a ValueError subclass; catch the specific type.
        with pytest.raises(HaresEquipmentError, match="not found"):
            dw.set_equipment_lut(
                "NoSuch",
                LutType.ocv(),
                {"soc": [0.0, 1.0], "voltage": [3.0, 4.2]},
            )


class TestMultipleMutations:
    def test_unrelated_roster_change_preserves_assembled_pv_surfaces(self):
        from pathlib import Path

        from hares import Battery, Dwelling, SimulationConfig

        dw = Dwelling.from_hpxml(
            str(Path(HPXML).with_name("base-pv.xml")),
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
        assert any(eq.name.startswith("PV") for eq in dw.equipment())
        surfaces = dw.surface_ids()

        dw.add_battery(Battery("TestBat", capacity_j=36000000))

        assert dw.surface_ids() == surfaces
        dw.step()

    def test_add_battery_and_pv_then_step(self):
        from hares import PV, Battery

        dw = _make_dwelling()
        dw.add_battery(Battery("Bat1", capacity_j=36000000))
        dw.add_pv(PV("PV1", capacity_w=5000, tilt=30.0, azimuth=180.0))

        names = dw.equipment_names()
        assert "Bat1" in names
        assert "PV1" in names

        result = dw.step()
        assert "timestamp" in result

    def test_add_then_remove_then_add_different(self):
        from hares import PV, Battery

        dw = _make_dwelling()
        dw.add_battery(Battery("Bat1", capacity_j=36000000))
        dw.remove_equipment("Bat1")
        dw.add_pv(PV("PV1", capacity_w=5000, tilt=30.0, azimuth=180.0))

        names = dw.equipment_names()
        assert "Bat1" not in names
        assert "PV1" in names

        result = dw.step()
        assert "timestamp" in result


class TestBatteryConfigParams:
    def test_soc_limits_add_and_step(self):
        from hares import Battery

        dw = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000, initial_soc=0.8, min_soc=0.15, max_soc=0.95)
        dw.add_battery(bat)
        result = dw.step()
        assert "timestamp" in result

    def test_soc_limits_round_trip_via_getters(self):
        from hares import Battery

        bat = Battery("B", capacity_j=36000000, initial_soc=0.8, min_soc=0.15, max_soc=0.95)
        assert bat.initial_soc == 0.8
        assert bat.min_soc == 0.15
        assert bat.max_soc == 0.95

    def test_chemistry_lfp_add_and_step(self):
        from hares import Battery, BatteryChemistry

        dw = _make_dwelling()
        bat = Battery("TestBat", capacity_j=36000000, chemistry=BatteryChemistry.Lfp)
        dw.add_battery(bat)
        result = dw.step()
        assert "timestamp" in result

    def test_chemistry_getter_round_trips(self):
        from hares import Battery, BatteryChemistry

        bat = Battery("B", capacity_j=36000000, chemistry=BatteryChemistry.Lfp)
        assert bat.chemistry == BatteryChemistry.Lfp

    def test_standby_and_self_discharge_add_and_step(self):
        from hares import Battery

        dw = _make_dwelling()
        bat = Battery(
            "TestBat",
            capacity_j=36000000,
            standby_power_w=10.0,
            self_discharge_pct_per_day=0.05,
        )
        dw.add_battery(bat)
        result = dw.step()
        assert "timestamp" in result

    def test_standby_and_self_discharge_getters(self):
        from hares import Battery

        bat = Battery(
            "B",
            capacity_j=36000000,
            standby_power_w=10.0,
            self_discharge_pct_per_day=0.05,
        )
        assert bat.standby_power_w == 10.0
        assert bat.self_discharge_pct_per_day == 0.05

    def test_repr_defaults_only(self):
        from hares import Battery

        bat = Battery("MyBat", capacity_j=18000000)
        r = repr(bat)
        assert "MyBat" in r
        assert "capacity_j=18000000" in r
        assert "initial_soc" not in r
        assert "chemistry" not in r

    def test_repr_with_params(self):
        from hares import Battery, BatteryChemistry

        bat = Battery(
            "MyBat",
            capacity_j=18000000,
            chemistry=BatteryChemistry.Nmc,
            initial_soc=0.5,
            standby_power_w=5.0,
        )
        r = repr(bat)
        assert "initial_soc=0.5" in r
        assert "standby_power_w=5" in r
        assert "Nmc" in r

    def test_min_soc_prevents_deep_discharge(self):
        """Battery with min_soc=0.2 should never discharge below 0.2."""
        from hares import Battery, ControlSignal

        dw = _make_dwelling()
        bat = Battery("Bat", capacity_j=36000000, max_charge_w=5000, max_discharge_w=5000,
                      initial_soc=0.3, min_soc=0.2)
        dw.add_battery(bat)
        dw.apply_control("Bat", ControlSignal.power_setpoint(active_power_w=-5000.0))
        for _ in range(20):
            dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("Bat")
        soc = tel["soc"][idx]
        assert soc >= 0.19, f"SOC {soc} dropped below min_soc=0.2"

    def test_initial_soc_applied_in_telemetry(self):
        """Battery with initial_soc=0.8 must report SOC=0.8 on first step."""
        from hares import Battery

        dw = _make_dwelling()
        bat = Battery("Bat", capacity_j=36000000, initial_soc=0.8)
        dw.add_battery(bat)
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("Bat")
        assert abs(tel["soc"][idx] - 0.8) < 0.05, (
            f"Initial SOC should be ~0.8, got {tel['soc'][idx]}"
        )

    def test_inverted_thermal_params_rejected_at_construction(self):
        """Inverted min_charge_temp_c > full_power_temp_c fails closed at construction."""
        from hares import Battery

        with pytest.raises(ValueError, match="min_charge_temp_c"):
            Battery(
                "TestBat",
                capacity_j=36000000,
                min_charge_temp_c=5.0,
                full_power_temp_c=0.0,
            )


class TestCheckpointRoundTrip:
    def test_added_equipment_persists_through_checkpoint(self):
        from hares import Battery

        dw = _make_dwelling()
        dw.add_battery(Battery("TestBat", capacity_j=36000000))
        dw.step()

        state = dw.save_state()
        dw.load_state(state)

        assert "TestBat" in dw.equipment_names()
        result = dw.step()
        assert "timestamp" in result


class TestPvSoilingConfig:
    def test_soiling_config_produces_non_unity_soiling_ratio(self):
        from hares import PV, PvSoilingConfig

        sc = PvSoilingConfig(
            grace_period_days=0.0,
            loss_rate_per_day=0.0015,
            max_loss=0.9,
            initial_loss=0.0,
        )
        pv = PV("SoiledPV", capacity_w=5000, tilt=30.0, azimuth=180.0, soiling=sc)

        num_days = 2
        step_s = 1800
        steps_per_day = 86400 // step_s
        dw = make_dwelling(
            duration_s=num_days * 86400,
            time_res_s=step_s,
        )
        dw.initialize()
        dw.add_pv(pv)

        for _ in range(num_days * steps_per_day):
            dw.step()

        for eq in dw.equipment():
            if eq.name == "SoiledPV":
                tel = eq.telemetry()
                ratio = tel["soiling_ratio"]
                assert ratio < 1.0, (
                    f"Soiling ratio should be < 1.0 with active soiling model, got {ratio}"
                )
                assert ratio > 0.0, f"Soiling ratio should be > 0.0, got {ratio}"
                expected = 1.0 - num_days * sc.loss_rate_per_day
                assert abs(ratio - expected) < 1e-3, (
                    f"Soiling ratio {ratio} deviates from expected {expected} "
                    f"after {num_days} dry days"
                )
                break
        else:
            pytest.fail("SoiledPV not found in equipment list")


class TestPvShadingComposition:
    """Typed PV shading, DC:AC warning, and sub-2 kW sizing through a Dwelling."""

    @staticmethod
    def _irradiance(dw, name):
        for eq in dw.equipment():
            if eq.name == name:
                return eq.telemetry()["irradiance_w_m2"]
        raise AssertionError(f"{name} not found in {dw.equipment_names()}")

    @staticmethod
    def _panel(name, tilt, azimuth, shading=None):
        from hares import PV

        return PV(
            name,
            capacity_w=400.0,
            tilt=tilt,
            azimuth=azimuth,
            inverter_capacity_w=800.0,
            shading=shading,
        )

    @pytest.mark.parametrize(
        "inverter_capacity_w",
        [0.0, -1.0, float("nan"), float("inf")],
        ids=["zero", "negative", "nan", "infinite"],
    )
    def test_invalid_inverter_capacity_is_rejected_without_adding_the_panel(
        self, inverter_capacity_w
    ):
        from hares import PV

        dw = _make_dwelling()
        pv = PV(
            "Invalid PV",
            capacity_w=400.0,
            tilt=30.0,
            azimuth=180.0,
            inverter_capacity_w=inverter_capacity_w,
        )

        with pytest.raises(ValueError, match="inverter_capacity_w"):
            dw.add_pv(pv)

        assert "Invalid PV" not in dw.equipment_names()

    def test_sized_shaded_pv_blocks_the_beam_and_keeps_diffuse_production(self):
        import numpy as np

        # 06:00 local on a July day in Denver: the sun sits below a 30 degree
        # horizon while the injected beam is nonzero.
        dw = make_dwelling(
            duration_s=3600,
            time_res_s=3600,
            start_time="2019-07-15T06:00:00",
        )

        # Sub-2,000 W sizing with the default min_w=0.0.
        sized = dw.estimate_pv_capacity(
            target_w=400.0, panel_watts=200, panel_area_m2=1.6
        )
        assert sized.capacity_w == pytest.approx(400.0)
        assert sized.num_panels == 2

        envelope = set(dw.surface_ids())
        tilt = sized.array_tilt_deg
        azimuth = sized.array_azimuth_deg
        horizon = {"model": "horizon", "points": [[180.0, 30.0]]}
        dw.add_pv(self._panel("PV Unshaded", tilt, azimuth))
        dw.add_pv(self._panel("PV Horizon", tilt, azimuth, shading=horizon))
        dw.add_pv(
            self._panel(
                "PV Horizon Full View",
                tilt,
                azimuth,
                shading={
                    **horizon,
                    "sky_view_factor": 1.0,
                    "ground_view_factor": 1.0,
                },
            )
        )

        ratio_warnings = [w for w in dw.take_warnings() if "DC/AC ratio" in w]
        assert len(ratio_warnings) == 3, ratio_warnings
        assert all("0.50" in warning for warning in ratio_warnings), ratio_warnings

        pv_surfaces = set(dw.surface_ids()) - envelope
        assert pv_surfaces, "the added panels must register an irradiance surface"
        data = {}
        for sid in dw.surface_ids():
            if sid in pv_surfaces:
                data[int(sid)] = {
                    "direct": np.full(1, 500.0),
                    "diffuse": np.full(1, 120.0),
                    "reflected": np.full(1, 40.0),
                    "aoi": np.zeros(1),
                }
            else:
                data[int(sid)] = {
                    "direct": np.zeros(1),
                    "diffuse": np.zeros(1),
                    "reflected": np.zeros(1),
                    "aoi": np.zeros(1),
                }
        dw.set_solar_override(data)
        dw.step()

        unshaded = self._irradiance(dw, "PV Unshaded")
        horizon_default = self._irradiance(dw, "PV Horizon")
        horizon_full_view = self._irradiance(dw, "PV Horizon Full View")

        # The unshaded array sees the whole 500 + 120 + 40 W/m2.
        assert unshaded == pytest.approx(660.0)
        # Explicit unit view factors isolate beam blocking: only the beam is
        # lost, leaving the full diffuse plus ground-reflected irradiance.
        assert horizon_full_view == pytest.approx(160.0)
        # The derived Dozier-Frew sky view additionally attenuates the diffuse
        # component, while every shaded array still produces above zero.
        assert 0.0 < horizon_default < horizon_full_view < unshaded

    def test_horizon_shading_accepts_tuple_points_and_rejects_invalid_elements(self):
        from hares import PV

        pv = PV(
            "PV Tuple Horizon",
            capacity_w=400.0,
            tilt=30.0,
            azimuth=180.0,
            shading={"model": "horizon", "points": [(90.0, 20.0), (180.0, 30.0)]},
        )
        assert pv.shading == {
            "model": "horizon",
            "points": [[90.0, 20.0], [180.0, 30.0]],
        }

        pv_nested_tuples = PV(
            "PV Nested Tuple Horizon",
            capacity_w=400.0,
            tilt=30.0,
            azimuth=180.0,
            shading={"model": "horizon", "points": ((180.0, 30.0),)},
        )
        assert pv_nested_tuples.shading == {
            "model": "horizon",
            "points": [[180.0, 30.0]],
        }

        with pytest.raises(ValueError, match="non-finite"):
            PV(
                "PV Invalid Non-Finite Tuple Element",
                capacity_w=400.0,
                tilt=30.0,
                azimuth=180.0,
                shading={"model": "horizon", "points": [(180.0, float("nan"))]},
            )

        with pytest.raises(ValueError, match="cannot convert Python object"):
            PV(
                "PV Invalid Unsupported Tuple Element",
                capacity_w=400.0,
                tilt=30.0,
                azimuth=180.0,
                shading={"model": "horizon", "points": [(180.0, object())]},
            )


class TestPvOpticsLifecycle:
    """A dynamic bifacial PV registers its opposite-facing rear Perez surface
    through `prepare_pv`, and every roster mutation reclaims or restores it."""

    @staticmethod
    def _added_surfaces(dw, envelope):
        return set(dw.surface_ids()) - envelope

    def test_add_bifacial_pv_registers_front_and_rear_surfaces(self):
        from hares import PV

        dw = _make_dwelling()
        envelope = set(dw.surface_ids())
        dw.add_pv(
            PV(
                "Bifacial",
                capacity_w=5000,
                tilt=30.0,
                azimuth=180.0,
                bifacial={"model": "opposite_surface", "bifaciality_factor": 0.8},
            )
        )
        assert len(self._added_surfaces(dw, envelope)) == 2

    def test_removing_bifacial_pv_releases_its_rear_surface(self):
        from hares import PV

        dw = _make_dwelling()
        envelope = set(dw.surface_ids())
        dw.add_pv(
            PV(
                "Bifacial",
                capacity_w=5000,
                tilt=30.0,
                azimuth=180.0,
                bifacial={"model": "opposite_surface", "bifaciality_factor": 0.8},
            )
        )
        dw.remove_equipment("Bifacial")
        assert self._added_surfaces(dw, envelope) == set()

    def test_shared_bifacial_surfaces_live_until_the_last_panel_is_removed(self):
        from hares import PV

        dw = _make_dwelling()
        envelope = set(dw.surface_ids())
        bifacial = {"model": "opposite_surface", "bifaciality_factor": 0.8}
        for name in ("First", "Second"):
            dw.add_pv(
                PV(
                    name,
                    capacity_w=5000,
                    tilt=30.0,
                    azimuth=180.0,
                    bifacial=bifacial,
                )
            )
        assert len(self._added_surfaces(dw, envelope)) == 2

        dw.remove_equipment("First")
        assert len(self._added_surfaces(dw, envelope)) == 2
        dw.step()
        panel = next(eq for eq in dw.equipment() if eq.name == "Second")
        assert "rear_irradiance_w_m2" in panel.telemetry()

        dw.remove_equipment("Second")
        assert self._added_surfaces(dw, envelope) == set()

    def test_replacing_monofacial_pv_with_bifacial_registers_the_rear_surface(self):
        from hares import PV

        dw = _make_dwelling()
        envelope = set(dw.surface_ids())
        dw.add_pv(PV("Panel", capacity_w=5000, tilt=30.0, azimuth=180.0))
        front = self._added_surfaces(dw, envelope)
        assert len(front) == 1

        dw.replace_equipment(
            "Panel",
            PV(
                "Panel",
                capacity_w=5000,
                tilt=30.0,
                azimuth=180.0,
                bifacial={"model": "opposite_surface", "bifaciality_factor": 0.8},
            ),
        )
        assert len(self._added_surfaces(dw, envelope)) == 2
        assert front <= self._added_surfaces(dw, envelope)

    def test_bifacial_replacement_requires_the_rear_surface_without_mutating(self):
        from hares import PV
        from hares._hares import HaresConfigError

        dw = _make_dwelling()
        dw.add_pv(PV("Panel", capacity_w=5000, tilt=30.0, azimuth=180.0))
        surfaces = dw.surface_ids()
        dw.set_solar_override(_zero_solar_override(surfaces))

        with pytest.raises(HaresConfigError, match="PV surface"):
            dw.replace_equipment(
                "Panel",
                PV(
                    "Panel",
                    capacity_w=5000,
                    tilt=30.0,
                    azimuth=180.0,
                    bifacial={"model": "opposite_surface", "bifaciality_factor": 0.8},
                ),
            )

        assert dw.surface_ids() == surfaces
        dw.step()
        panel = next(eq for eq in dw.equipment() if eq.name == "Panel")
        assert "rear_irradiance_w_m2" not in panel.telemetry()

    def test_replacing_pv_with_iam_optics_publishes_iam_factor(self):
        from hares import PV

        dw = _make_dwelling()
        dw.add_pv(PV("Panel", capacity_w=5000, tilt=30.0, azimuth=180.0))
        dw.replace_equipment(
            "Panel",
            PV(
                "Panel",
                capacity_w=5000,
                tilt=30.0,
                azimuth=180.0,
                iam={"model": "martin_ruiz"},
            ),
        )
        dw.step()

        for equipment in dw.equipment():
            if equipment.name == "Panel":
                assert "iam_factor" in equipment.telemetry()
                return
        pytest.fail("Panel not found in equipment list")


class TestTypedHvacMutationIsolation:
    """A typed DX wrapper's declared inputs are read-only and are not mutated
    by ``DwellingBlueprint.add_equipment``.

    The spec builder clones the wrapper's payload into a fresh
    ``EquipmentSpec``; the wrapper's own properties must keep reporting the
    caller's declaration, so a later reuse of the same object cannot see the
    blueprint's resolution.
    """

    def test_add_equipment_leaves_the_wrapper_unchanged(self) -> None:
        from hares import (
            AirConditioner,
            DwellingBlueprint,
            EndUse,
            HvacCurveSet,
            HvacRating,
            SimulationConfig,
        )

        curves: HvacCurveSet = {
            "stages": [
                {
                    "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "eir_ft": [0.25, 0.0, 0.0, 0.0, 0.0, 0.0],
                }
            ]
        }
        rating: HvacRating = {"kind": "SEER", "value": 16.0}
        ac = AirConditioner(
            "Custom AC",
            autosize=True,
            curves=curves,
            rating=rating,
            stage_eirs=[0.2],
            stage_shrs=[0.8],
            speed_control_mode="single_speed",
            plf_cd=0.25,
        )
        declared = (
            ac.curves,
            ac.rating,
            ac.stage_eirs,
            ac.stage_shrs,
            ac.speed_control_mode,
            ac.plf_cd,
        )

        bp = DwellingBlueprint.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                duration=300,
                time_res=60,
                start_time="2019-01-01T00:00:00",
            ),
        )
        bp.remove_equipment_by_end_use([EndUse.HVAC_COOLING])
        bp.add_equipment(ac)

        after = (
            ac.curves,
            ac.rating,
            ac.stage_eirs,
            ac.stage_shrs,
            ac.speed_control_mode,
            ac.plf_cd,
        )
        assert after == declared
        assert ac.curves == curves

    def test_declared_properties_are_read_only(self) -> None:
        from hares import AirConditioner

        ac = AirConditioner("AC", autosize=True, stage_eirs=[0.2])
        # A dynamic name keeps the read-only contract the point of the test
        # rather than the literal assignment the type checker would flag.
        attribute = "stage_eirs"
        with pytest.raises(AttributeError):
            setattr(ac, attribute, [0.9])
        attribute = "curves"
        with pytest.raises(AttributeError):
            setattr(ac, attribute, {"stages": []})


_BIFACIAL = {"model": "opposite_surface", "bifaciality_factor": 0.8}


def _make_zero_export_dwelling():
    """A dwelling on a strict zero-export site limit, initialized but with no
    PV or battery: the equipment the tests add at runtime is what turns the
    coordinated pipeline on."""
    from conftest import reports_for

    from hares import GridServiceConfig, SimulationConfig

    cfg = SimulationConfig(
        start_time="2019-07-01T00:00:00",
        duration=86400,
        time_res=3600,
        master_seed=0,
        metrics=True,
        reports=reports_for(0),
        grid=GridServiceConfig(site_export_limit_w=0.0),
    )
    return make_dwelling(sim_config=cfg)


class TestHybridBatteryLifecycle:
    """A dynamic DC-coupled hybrid battery registers its nested array's
    irradiance surfaces through `prepare_battery`, and every roster mutation
    reclaims or restores them while the coordinated pipeline stays active."""

    @staticmethod
    def _added_surfaces(dw, envelope):
        return set(dw.surface_ids()) - envelope

    def test_add_hybrid_battery_registers_front_and_rear_surfaces(self):
        dw = _make_dwelling()
        envelope = set(dw.surface_ids())
        dw.add_battery(make_hybrid_battery(bifacial=_BIFACIAL))
        assert len(self._added_surfaces(dw, envelope)) == 2

    def test_add_monofacial_hybrid_registers_one_surface(self):
        dw = _make_dwelling()
        envelope = set(dw.surface_ids())
        dw.add_battery(make_hybrid_battery())
        assert len(self._added_surfaces(dw, envelope)) == 1

    def test_removing_hybrid_battery_releases_its_surfaces(self):
        dw = _make_dwelling()
        envelope = set(dw.surface_ids())
        dw.add_battery(make_hybrid_battery(bifacial=_BIFACIAL))
        dw.remove_equipment("Hybrid")
        assert self._added_surfaces(dw, envelope) == set()

    def test_replacing_ac_battery_with_bifacial_hybrid_registers_the_rear_surface(self):
        from hares import Battery

        dw = _make_dwelling()
        envelope = set(dw.surface_ids())
        dw.add_battery(Battery("Hybrid", capacity_j=36000000))
        assert self._added_surfaces(dw, envelope) == set()

        dw.replace_equipment("Hybrid", make_hybrid_battery(bifacial=_BIFACIAL))
        assert len(self._added_surfaces(dw, envelope)) == 2

    def test_replacing_hybrid_with_ac_battery_releases_the_surfaces(self):
        from hares import Battery

        dw = _make_dwelling()
        envelope = set(dw.surface_ids())
        dw.add_battery(make_hybrid_battery(bifacial=_BIFACIAL))
        assert len(self._added_surfaces(dw, envelope)) == 2

        dw.replace_equipment("Hybrid", Battery("Hybrid", capacity_j=36000000))
        assert self._added_surfaces(dw, envelope) == set()

    def test_hybrid_with_iam_optics_publishes_iam_factor_after_replacement(self):
        dw = _make_dwelling()
        dw.add_battery(make_hybrid_battery())
        dw.replace_equipment(
            "Hybrid",
            make_hybrid_battery(
                iam={"model": "martin_ruiz"},
                shading={"model": "fixed", "annual_fraction": 0.2},
            ),
        )
        result = dw.step()
        assert "timestamp" in result
        hybrid = next(eq for eq in dw.equipment() if eq.name == "Hybrid")
        assert "iam_factor" in hybrid.telemetry()

    def test_hybrid_added_to_a_zero_export_site_holds_the_limit(self):
        dw = _make_zero_export_dwelling()
        dw.add_battery(make_hybrid_battery(bifacial=_BIFACIAL, iam={"model": "martin_ruiz"}))
        for step in range(24):
            result = dw.step()
            assert result["net_electric_power_w"] >= -1e-6, (
                f"step {step}: {result['net_electric_power_w']} W exported after a "
                "runtime hybrid add on a strict zero-export site"
            )

    def test_replacing_ac_battery_with_hybrid_holds_zero_export(self):
        from hares import Battery

        dw = _make_zero_export_dwelling()
        dw.add_battery(Battery("Hybrid", capacity_j=36000000))
        dw.replace_equipment("Hybrid", make_hybrid_battery())
        for step in range(24):
            result = dw.step()
            assert result["net_electric_power_w"] >= -1e-6, (
                f"step {step}: {result['net_electric_power_w']} W exported after a "
                "runtime AC-to-hybrid replacement"
            )

    def test_invalid_typed_bms_mode_fails_at_construction(self):
        with pytest.raises(ValueError, match="bms_mode"):
            make_hybrid_battery(bms_mode={"NotAMode": {}})

    def test_hybrid_add_rejected_when_active_override_lacks_the_rear_surface(self):
        from hares._hares import HaresConfigError

        dw = _make_dwelling()
        surfaces = dw.surface_ids()
        dw.set_solar_override(_zero_solar_override(surfaces))
        with pytest.raises(HaresConfigError, match="PV surface"):
            dw.add_battery(make_hybrid_battery(bifacial=_BIFACIAL))
        assert "Hybrid" not in dw.equipment_names()
        assert dw.surface_ids() == surfaces

    def test_rejected_bifacial_hybrid_replacement_preserves_the_existing_battery(self):
        from hares._hares import HaresConfigError

        dw = _make_dwelling()
        dw.add_battery(make_hybrid_battery())
        surfaces = dw.surface_ids()
        dw.set_solar_override(_zero_solar_override(surfaces))

        with pytest.raises(HaresConfigError, match="PV surface"):
            dw.replace_equipment("Hybrid", make_hybrid_battery(bifacial=_BIFACIAL))

        assert dw.equipment_names().count("Hybrid") == 1
        assert dw.surface_ids() == surfaces
        dw.step()
        hybrid = next(eq for eq in dw.equipment() if eq.name == "Hybrid")
        assert "rear_irradiance_w_m2" not in hybrid.telemetry()


def _der_dwelling():
    """An initialized dwelling with a configured PV and Battery, on a sunny
    July midday so both operate in their nominal temperature band."""
    from hares import PV, Battery

    dw = make_dwelling(
        duration_s=7200, time_res_s=900, start_time="2019-07-15T12:00:00"
    )
    dw.add_pv(
        PV(
            "TestPV",
            capacity_w=5000,
            tilt=30.0,
            azimuth=180.0,
            inverter_capacity_va=5550,
            der_1547={"category": "III", "volt_var": {}},
        )
    )
    dw.add_battery(
        Battery(
            "TestBattery",
            capacity_j=36_000_000,
            max_charge_w=5000,
            max_discharge_w=5000,
            inverter_capacity_va=7000,
            bms_mode="Manual",
            der_1547={
                "category": "III",
                "volt_var": {},
                "volt_watt": {"open_loop_response_time_s": 0.0},
            },
        )
    )
    return dw


def _equipment_entry(dw, name: str) -> dict:
    return next(
        entry for entry in dw.resolved_model()["equipment"] if entry["name"] == name
    )


def _equipment_telemetry(dw, name: str) -> dict:
    return next(eq.telemetry() for eq in dw.equipment() if eq.name == name)


class TestUpdateDer:
    def test_single_combined_and_disable_updates_refresh_the_readback(self):
        dw = _der_dwelling()
        pv_before = _equipment_entry(dw, "TestPV")
        assert pv_before["inverter_capacity_va"] == 5550.0
        der_before = pv_before["der_1547"]
        assert der_before is not None
        assert der_before["grid_code"] == "ieee_1547_cat_iii"

        changed = dw.update_der("TestPV", inverter_capacity_va=6000.0)
        assert_type(changed, bool)
        assert changed is True
        pv_after = _equipment_entry(dw, "TestPV")
        assert pv_after["inverter_capacity_va"] == 6000.0
        assert pv_after["der_1547"] == der_before
        assert dw.update_der("TestPV", inverter_capacity_va=6000.0) is False

        changed = dw.update_der(
            "TestPV",
            der_1547={
                "category": "III",
                "volt_watt": {"open_loop_response_time_s": 0.0},
            },
        )
        assert_type(changed, bool)
        assert changed is True
        pv_after = _equipment_entry(dw, "TestPV")
        assert pv_after["inverter_capacity_va"] == 6000.0
        der_after = pv_after["der_1547"]
        assert der_after is not None
        assert der_after["grid_code"] == "ieee_1547_cat_iii"
        assert der_after["inverter_priority"] == "Watt"
        assert der_after["volt_var"] is None
        assert der_after["volt_watt"] is not None

        changed = dw.update_der("TestPV", inverter_capacity_va=6400.0, der_1547=None)
        assert_type(changed, bool)
        assert changed is True
        pv_after = _equipment_entry(dw, "TestPV")
        assert pv_after["inverter_capacity_va"] == 6400.0
        assert pv_after["der_1547"] is None
        assert dw.update_der("TestPV", der_1547=None) is False

    def test_invalid_updates_fail_closed_without_mutating_state(self):
        dw = _der_dwelling()
        before = dw.resolved_model()

        with pytest.raises(ValueError, match="at least one keyword"):
            dw.update_der("TestPV")  # pyright: ignore[reportCallIssue]  # rejects an empty keyword set at runtime
        with pytest.raises(TypeError, match="unexpected keyword argument 'unknown'"):
            dw.update_der("TestPV", unknown=1.0)  # pyright: ignore[reportCallIssue]  # rejects an unknown keyword at runtime
        with pytest.raises(TypeError, match="bool"):
            dw.update_der("TestPV", inverter_capacity_va=True)
        with pytest.raises(TypeError, match="must be a number"):
            dw.update_der("TestPV", inverter_capacity_va=None)  # pyright: ignore[reportArgumentType]  # rejects an explicit None rating at runtime
        with pytest.raises(ValueError, match="inverter_capacity_va"):
            dw.update_der("TestPV", inverter_capacity_va=1.0)
        with pytest.raises(ValueError, match="inverter_capacity_va"):
            dw.update_der("TestPV", inverter_capacity_va=float("nan"))
        with pytest.raises(ValueError, match="not found"):
            dw.update_der("NoSuch", inverter_capacity_va=6000.0)
        with pytest.raises(ValueError, match="no live DER"):
            dw.update_der("Gas Furnace", inverter_capacity_va=6000.0)
        with pytest.raises(ValueError, match="en_50549_1"):
            dw.update_der(
                "TestPV",
                inverter_capacity_va=6000.0,
                der_1547={
                    "grid_code": "en_50549_1",
                    "volt_var": {"open_loop_response_time_s": 0.0},
                },
            )

        assert dw.resolved_model() == before

    def test_disabling_a_tripped_der_is_rejected_atomically(self):
        dw = _der_dwelling()
        dw.step()
        dw.set_grid_voltage(0.6)
        dw.step()
        tel = _equipment_telemetry(dw, "TestPV")
        assert tel["der1547_tripped"] == 1.0, "the sag trips the configured PV"
        before = dw.resolved_model()

        with pytest.raises(ValueError, match="tripped"):
            dw.update_der("TestPV", der_1547=None)

        assert dw.resolved_model() == before

    def test_update_der_preserves_live_state_and_clock(self):
        dw = make_dwelling(
            duration_s=3600, time_res_s=60, start_time="2019-07-15T12:00:00"
        )
        from hares import Battery

        dw.add_battery(
            Battery(
                "TestBattery",
                capacity_j=36_000_000,
                max_charge_w=5000,
                max_discharge_w=5000,
                inverter_capacity_va=7000,
                bms_mode="Manual",
                der_1547={
                    "category": "III",
                    "volt_var": {"open_loop_response_time_s": 0.0},
                },
            )
        )
        dw.step()
        before_tel = _equipment_telemetry(dw, "TestBattery")
        before_params = _equipment_entry(dw, "TestBattery")["parameters"]
        before_step = dw.telemetry().timestep_index

        changed = dw.update_der(
            "TestBattery",
            inverter_capacity_va=6500.0,
            der_1547={
                "category": "III",
                "volt_watt": {"open_loop_response_time_s": 0.0},
            },
        )
        assert changed is True

        after_tel = _equipment_telemetry(dw, "TestBattery")
        for key in (
            "soc",
            "active_power_kw",
            "cell_temp_c",
            "cycle_count",
            "capacity_fade_pct",
            "der1547_tripped",
        ):
            assert after_tel[key] == before_tel[key], (
                f"a live DER update must not perturb {key}"
            )
        entry = _equipment_entry(dw, "TestBattery")
        assert entry["inverter_capacity_va"] == 6500.0
        assert entry["der_1547"] is not None
        assert entry["der_1547"]["volt_var"] is None
        assert entry["der_1547"]["volt_watt"] is not None
        assert entry["parameters"] == before_params
        assert dw.telemetry().timestep_index == before_step


class TestUpdateDerCheckpointRoundTrip:
    def _updated_dwelling(self):
        dw = _der_dwelling()
        dw.step()
        assert dw.update_der(
            "TestPV",
            inverter_capacity_va=6000.0,
            der_1547={
                "category": "III",
                "volt_watt": {"open_loop_response_time_s": 0.0},
            },
        )
        assert dw.update_der(
            "TestBattery",
            inverter_capacity_va=6200.0,
            der_1547={
                "category": "III",
                "volt_var": {"open_loop_response_time_s": 0.0},
                "volt_watt": {"open_loop_response_time_s": 0.0},
                "priority": "Var",
            },
        )
        return dw

    def test_checkpoint_restore_reproduces_the_post_update_readback_and_trajectory(self):
        source = self._updated_dwelling()
        state = source.save_state()
        before_readback = source.resolved_model()

        source.set_grid_voltage(1.08)
        source.step()
        source_tel = {
            name: _equipment_telemetry(source, name)
            for name in ("TestPV", "TestBattery")
        }

        twin = _der_dwelling()
        twin.load_state(state)
        assert twin.resolved_model() == before_readback
        twin.set_grid_voltage(1.08)
        twin.step()
        twin_tel = {
            name: _equipment_telemetry(twin, name)
            for name in ("TestPV", "TestBattery")
        }
        assert twin_tel == source_tel, (
            "the restored dwelling resumes the post-update DER state bitwise"
        )


def _mixed_support_hvac_dwelling():
    """A Gas Furnace plus an Ideal HVAC sharing the zone's loads: the
    furnace declares DEMAND_RESPONSE, the ideal unit does not, so a
    fleet-wide addressability update must reject atomically."""
    from hares import DwellingBlueprint, EndUse, GasFurnace, IdealHVAC, SimulationConfig

    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=300,
            time_res=60,
            master_seed=0,
        ),
        overrides={
            "Ideal HVAC": {
                "fraction_heating_load_served": 0.5,
                "fraction_cooling_load_served": 0.5,
            },
            "Gas Furnace": {"fraction_load_served": 0.5},
        },
    )
    blueprint.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING])
    blueprint.add_equipment(GasFurnace("Gas Furnace", autosize=True, afue=0.92))
    blueprint.add_equipment(IdealHVAC("Ideal HVAC", autosize=True))
    dwelling = blueprint.build()
    dwelling.initialize()
    return dwelling


class TestHvacControllerMutation:
    def test_single_unit_update_returns_change_and_refreshes_readbacks(self):
        from hares import ResolvedHvacControllerDict

        dw = make_dwelling(duration_s=300, time_res_s=60)
        furnace_before = dw.hvac_controller("Gas Furnace")
        assert_type(furnace_before, ResolvedHvacControllerDict | None)
        assert furnace_before == {
            "smart_thermostat": None,
            "line_voltage_controller": None,
            "deadband_precision_c": 1.0,
            "remote_dr_addressable": None,
        }
        assert dw.hvac_controller("Electric Resistance Water Heater") is None
        before_params = _equipment_entry(dw, "Gas Furnace")["parameters"]
        before_step = dw.telemetry().timestep_index

        changed = dw.update_hvac_controller(
            "Gas Furnace",
            smart_thermostat=True,
            line_voltage_controller=True,
            deadband_precision_c=1.5,
            remote_dr_addressable=True,
        )
        assert_type(changed, bool)
        assert changed is True
        expected = {
            "smart_thermostat": True,
            "line_voltage_controller": True,
            "deadband_precision_c": 1.5,
            "remote_dr_addressable": True,
        }
        assert dw.hvac_controller("Gas Furnace") == expected
        assert _equipment_entry(dw, "Gas Furnace")["hvac_controller"] == expected
        assert _equipment_entry(dw, "Gas Furnace")["parameters"] == before_params
        assert dw.telemetry().timestep_index == before_step

        assert dw.update_hvac_controller("Gas Furnace", smart_thermostat=True) is False
        assert (
            dw.update_hvac_controller("Gas Furnace", deadband_precision_c=2)
            is True
        )
        updated = dw.hvac_controller("Gas Furnace")
        assert updated is not None
        assert updated["deadband_precision_c"] == 2.0

    def test_update_all_hvac_controllers_returns_changed_count_and_is_atomic(self):
        dw = _mixed_support_hvac_dwelling()
        names = [name for name in dw.equipment_names() if dw.hvac_controller(name) is not None]
        assert names == ["Gas Furnace", "Ideal HVAC"]

        count = dw.update_all_hvac_controllers(
            smart_thermostat=True, line_voltage_controller=True
        )
        assert_type(count, int)
        assert count == 2
        for name in names:
            assert dw.hvac_controller(name) == {
                "smart_thermostat": True,
                "line_voltage_controller": True,
                "deadband_precision_c": 1.0,
                "remote_dr_addressable": None,
            }
        assert (
            dw.update_all_hvac_controllers(
                smart_thermostat=True, line_voltage_controller=True
            )
            == 0
        )

        before_controllers = {name: dw.hvac_controller(name) for name in names}
        before_entries = {
            entry["name"]: entry["hvac_controller"]
            for entry in dw.resolved_model()["equipment"]
        }
        with pytest.raises(RuntimeError, match="DEMAND_RESPONSE"):
            dw.update_all_hvac_controllers(remote_dr_addressable=True)
        for name in names:
            assert dw.hvac_controller(name) == before_controllers[name]
        assert {
            entry["name"]: entry["hvac_controller"]
            for entry in dw.resolved_model()["equipment"]
        } == before_entries

        assert dw.update_all_hvac_controllers(remote_dr_addressable=False) == 2
        for name in names:
            controller = dw.hvac_controller(name)
            assert controller is not None
            assert controller["remote_dr_addressable"] is False

    def test_invalid_controller_updates_fail_closed_without_mutating(self):
        dw = make_dwelling(duration_s=300, time_res_s=60)
        before = dw.resolved_model()

        with pytest.raises(RuntimeError, match="at least one capability"):
            dw.update_hvac_controller("Gas Furnace")
        with pytest.raises(RuntimeError, match="at least one capability"):
            dw.update_all_hvac_controllers()
        with pytest.raises(TypeError, match="unexpected keyword argument 'unknown'"):
            dw.update_hvac_controller("Gas Furnace", unknown=True)  # pyright: ignore[reportCallIssue]
        for bad in (True, False):
            with pytest.raises(TypeError, match="deadband_precision_c.*bool"):
                dw.update_hvac_controller("Gas Furnace", deadband_precision_c=bad)
        for bad_bool in (1, "true"):
            with pytest.raises(TypeError, match="smart_thermostat.*bool"):
                dw.update_hvac_controller(
                    "Gas Furnace",
                    smart_thermostat=bad_bool,  # pyright: ignore[reportArgumentType]
                )
        with pytest.raises(TypeError, match="deadband_precision_c must be a number"):
            dw.update_hvac_controller(
                "Gas Furnace", deadband_precision_c="hot"  # pyright: ignore[reportArgumentType]
            )
        with pytest.raises(RuntimeError, match="conventional thermostat"):
            dw.update_hvac_controller(
                "Gas Furnace",
                smart_thermostat=False,
                remote_dr_addressable=True,
            )
        with pytest.raises(RuntimeError, match="finite and non-negative"):
            dw.update_hvac_controller(
                "Gas Furnace", deadband_precision_c=float("nan")
            )
        with pytest.raises(ValueError, match="hysteresis_c"):
            dw.update_hvac_controller("Gas Furnace", deadband_precision_c=100.0)
        with pytest.raises(ValueError, match="not found"):
            dw.update_hvac_controller("NoSuch", smart_thermostat=True)
        with pytest.raises(RuntimeError, match="no HVAC controller"):
            dw.update_hvac_controller(
                "Electric Resistance Water Heater", smart_thermostat=True
            )
        assert dw.resolved_model() == before

    def test_invalid_remote_addressability_on_ideal_hvac_fails_closed(self):
        dw = _mixed_support_hvac_dwelling()
        before = dw.hvac_controller("Ideal HVAC")
        with pytest.raises(RuntimeError, match="DEMAND_RESPONSE"):
            dw.update_hvac_controller("Ideal HVAC", remote_dr_addressable=True)
        assert dw.hvac_controller("Ideal HVAC") == before
        assert (
            dw.update_hvac_controller(
                "Ideal HVAC",
                smart_thermostat=True,
                remote_dr_addressable=False,
            )
            is True
        )
        assert dw.hvac_controller("Ideal HVAC") == {
            "smart_thermostat": True,
            "line_voltage_controller": None,
            "deadband_precision_c": 1.0,
            "remote_dr_addressable": False,
        }


# ---------------------------------------------------------------------------
# Live spec-backed equipment mutation matrix
# ---------------------------------------------------------------------------

DX_STAGE_TABLE_LABELS = frozenset(
    {
        "AirConditioner",
        "RoomAC",
        "ASHPHeater",
        "ASHPCooler",
        "MSHPHeater",
        "MSHPCooler",
    }
)

AUTOSIZABLE_LABELS = frozenset(
    {
        "GasFurnace",
        "ElectricFurnace",
        "AirConditioner",
        "RoomAC",
        "ASHPHeater",
        "ASHPCooler",
        "MSHPHeater",
        "MSHPCooler",
        "GSHPHeater",
        "GSHPCooler",
        "IdealHVAC",
        "ElectricBaseboard",
        "GasBoiler",
        "ElectricBoiler",
        "GasWaterHeater",
        "ElectricResistanceWH",
        "HeatPumpWH",
        "TanklessWaterHeater",
        "IndirectTank",
    }
)

STORAGE_WATER_HEATER_LABELS = frozenset(
    {
        "GasWaterHeater",
        "ElectricResistanceWH",
        "HeatPumpWH",
        "IndirectTank",
    }
)


def _autosizable_spec_cases(
    autosized: bool,
) -> list[tuple[str, Callable[[str], hares.BlueprintEquipmentInput]]]:
    """Every autosizable typed spec wrapper in fixed or autosized mode."""

    def capacity(value: float) -> float | None:
        return None if autosized else value

    return [
        (
            "GasFurnace",
            lambda n: hares.GasFurnace(
                n, autosize=autosized, capacity_w=capacity(15000.0), afue=0.92, zone_id=1
            ),
        ),
        (
            "ElectricFurnace",
            lambda n: hares.ElectricFurnace(
                n, autosize=autosized, capacity_w=capacity(15000.0), eir=1.0, zone_id=1
            ),
        ),
        (
            "AirConditioner",
            lambda n: hares.AirConditioner(
                n, autosize=autosized, capacity_w=capacity(12000.0), seer=16.0, zone_id=1
            ),
        ),
        (
            "RoomAC",
            lambda n: hares.RoomAC(
                n, autosize=autosized, capacity_w=capacity(5000.0), eer=12.0, zone_id=1
            ),
        ),
        (
            "ASHPHeater",
            lambda n: hares.ASHPHeater(
                n,
                autosize=autosized,
                capacity_w=capacity(12000.0),
                cop=4.0,
                hp_lockout_temp_c=-5.0,
                er_lockout_temp_c=3.5,
                backup_capacity_w=5000.0,
                zone_id=1,
            ),
        ),
        (
            "ASHPCooler",
            lambda n: hares.ASHPCooler(
                n, autosize=autosized, capacity_w=capacity(10000.0), seer=18.0, zone_id=1
            ),
        ),
        (
            "MSHPHeater",
            lambda n: hares.MSHPHeater(
                n,
                autosize=autosized,
                capacity_w=capacity(12000.0),
                cop=4.0,
                hp_lockout_temp_c=-5.0,
                er_lockout_temp_c=3.5,
                zone_id=1,
            ),
        ),
        (
            "MSHPCooler",
            lambda n: hares.MSHPCooler(
                n, autosize=autosized, capacity_w=capacity(10000.0), seer=18.0, zone_id=1
            ),
        ),
        (
            "GSHPHeater",
            lambda n: hares.GSHPHeater(
                n, autosize=autosized, capacity_w=capacity(12000.0), cop=3.6, zone_id=1
            ),
        ),
        (
            "GSHPCooler",
            lambda n: hares.GSHPCooler(
                n, autosize=autosized, capacity_w=capacity(10000.0), eer=20.0, zone_id=1
            ),
        ),
        (
            "IdealHVAC",
            lambda n: hares.IdealHVAC(
                n,
                autosize=autosized,
                heating_capacity_w=capacity(10000.0),
                cooling_capacity_w=capacity(10000.0),
                zone_id=1,
            ),
        ),
        (
            "ElectricBaseboard",
            lambda n: hares.ElectricBaseboard(
                n, autosize=autosized, capacity_w=capacity(10000.0), eir=1.0, zone_id=1
            ),
        ),
        (
            "GasBoiler",
            lambda n: hares.GasBoiler(
                n, autosize=autosized, capacity_w=capacity(20000.0), afue=0.92, zone_id=1
            ),
        ),
        (
            "ElectricBoiler",
            lambda n: hares.ElectricBoiler(
                n, autosize=autosized, capacity_w=capacity(20000.0), eir=1.0, zone_id=1
            ),
        ),
        (
            "GasWaterHeater",
            lambda n: hares.GasWaterHeater(
                n,
                autosize=autosized,
                tank_volume_m3=None if autosized else 0.19,
                uniform_energy_factor=0.65,
                heating_capacity_w=capacity(18000.0),
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
            ),
        ),
        (
            "ElectricResistanceWH",
            lambda n: hares.ElectricResistanceWH(
                n,
                autosize=autosized,
                tank_volume_m3=None if autosized else 0.19,
                uniform_energy_factor=0.95,
                heating_capacity_w=capacity(4500.0),
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
            ),
        ),
        (
            "HeatPumpWH",
            lambda n: hares.HeatPumpWH(
                n,
                autosize=autosized,
                tank_volume_m3=None if autosized else 0.19,
                cop=3.5,
                backup_capacity_w=capacity(4500.0),
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
            ),
        ),
        (
            "TanklessWaterHeater",
            lambda n: hares.TanklessWaterHeater(
                n,
                autosize=autosized,
                heating_capacity_w=capacity(20000.0),
                uniform_energy_factor=0.82,
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
            ),
        ),
        (
            "IndirectTank",
            lambda n: hares.IndirectTank(
                n,
                autosize=autosized,
                tank_volume_m3=None if autosized else 0.19,
                hx_ua_w_per_k=150.0,
                zone_id=1,
                boiler_loop_id=1,
                avg_water_draw_l_per_day=150.0,
            ),
        ),
    ]


def _appliance_cases() -> list[
    tuple[str, Callable[[str], hares.BlueprintEquipmentInput]]
]:
    return [
        (
            "CookingRange-gas",
            lambda n: hares.CookingRange(
                n,
                fuel_type=hares.FuelType.Gas,
                annual_electric_j=30.0 * 3.6e6,
                annual_gas_j=25.0 * 105_505_600.0,
            ),
        ),
        (
            "CookingRange-electric",
            lambda n: hares.CookingRange(
                n,
                fuel_type=hares.FuelType.Electric,
                annual_electric_j=500.0 * 3.6e6,
            ),
        ),
        (
            "CookingRange-induction",
            lambda n: hares.CookingRange(
                n,
                fuel_type=hares.FuelType.Electric,
                is_induction=True,
                annual_electric_j=400.0 * 3.6e6,
            ),
        ),
        (
            "ClothesDryer-gas",
            lambda n: hares.ClothesDryer(
                n,
                fuel_type=hares.FuelType.Gas,
                annual_electric_j=40.0 * 3.6e6,
                annual_gas_j=30.0 * 105_505_600.0,
            ),
        ),
        (
            "ClothesDryer-electric",
            lambda n: hares.ClothesDryer(
                n,
                fuel_type=hares.FuelType.Electric,
                annual_electric_j=600.0 * 3.6e6,
            ),
        ),
        (
            "ClothesDryer-heatpump",
            lambda n: hares.ClothesDryer(
                n,
                fuel_type=hares.FuelType.Electric,
                vented=False,
                combined_energy_factor=5.2,
                annual_electric_j=200.0 * 3.6e6,
            ),
        ),
        (
            "PortableHeater",
            lambda n: hares.PortableHeater(
                n,
                rated_power_w=1500.0,
                radiant_fraction=0.25,
                zone_id=1,
            ),
        ),
    ]


def _der_cases() -> list[tuple[str, Callable[[str], hares.EquipmentInput]]]:
    return [
        (
            "Battery",
            lambda n: hares.Battery(n, capacity_j=36_000_000.0),
        ),
        (
            "PV",
            lambda n: hares.PV(n, capacity_w=5000.0, tilt=30.0, azimuth=180.0),
        ),
        (
            "EV",
            lambda n: hares.EV(
                n, capacity_j=270_000_000.0, max_charging_power_w=7200.0
            ),
        ),
        (
            "ProtocolBridge",
            lambda n: hares.ProtocolBridge(n),
        ),
    ]


def _assert_live_candidate(
    dw,
    label: str,
    display_name: str,
    autosized: bool,
    *,
    do_step: bool,
) -> None:
    assert display_name in dw.equipment_names(), label
    assert dw.equipment_names().count(display_name) == 1, label
    entries = [
        entry
        for entry in dw.resolved_model()["equipment"]
        if entry["name"] == display_name
    ]
    assert len(entries) == 1, label
    table = dw.hvac_stage_table(display_name)
    if label in DX_STAGE_TABLE_LABELS:
        assert table is not None, f"{label}: DX stage table refreshed"
        capacities = table["stage_capacities_w"]
        assert capacities is not None and capacities, label
        assert all(math.isfinite(value) and value > 0.0 for value in capacities), label
    else:
        assert table is None, f"{label}: non-DX stage table is None"
    if autosized and label in AUTOSIZABLE_LABELS:
        parameters = {param["name"]: param["value"] for param in entries[0]["parameters"]}
        capacity_names = (
            "rated_capacity_w",
            "heating_capacity_w",
            "cooling_capacity_w",
        )
        if label != "IndirectTank":
            assert any(
                parameters.get(name, 0.0) > 0.0 for name in capacity_names
            ), f"{label}: autosized capacity resolves positive"
        if label in STORAGE_WATER_HEATER_LABELS:
            assert parameters["tank_volume_m3"] > 0.0, label
    if do_step:
        result = dw.step()
        assert math.isfinite(result["net_electric_power_w"]), label


def _exercise_live_case(
    dw,
    phase: str,
    op: str,
    label: str,
    maker: Callable[[str], hares.EquipmentInput],
    autosized: bool,
) -> None:
    dw.clear_equipment()
    if op == "add":
        display_name = "Matrix Candidate"
        dw.add_equipment(maker(display_name))
    else:
        display_name = "Target"
        dw.add_equipment(
            hares.ElectricBaseboard("Target", autosize=True, eir=1.0, zone_id=1)
        )
        dw.replace_equipment("Target", maker("Target"))
    _assert_live_candidate(
        dw, label, display_name, autosized, do_step=(phase == "mid-run")
    )


def _exercise_indirect_tank_live_case(
    phase: str, op: str, autosized: bool
) -> None:
    dw = make_dwelling(
        duration_s=7200, time_res_s=900, metrics=False, verbosity=-1
    )
    dw.clear_equipment()
    dw.add_equipment(hares.ElectricBoiler("Indirect Boiler", autosize=True, eir=1.0))
    if op == "replace":
        dw.add_equipment(hares.ProtocolBridge("Target"))
    if phase == "mid-run":
        dw.step()
    tank = hares.IndirectTank(
        "Target" if op == "replace" else "Indirect Candidate",
        autosize=autosized,
        tank_volume_m3=None if autosized else 0.19,
        hx_ua_w_per_k=150.0,
        zone_id=1,
        boiler_loop_id=1,
        avg_water_draw_l_per_day=150.0,
    )
    display_name = tank.name
    if op == "replace":
        dw.replace_equipment("Target", tank)
    else:
        dw.add_equipment(tank)
    _assert_live_candidate(
        dw, "IndirectTank", display_name, autosized, do_step=True
    )


def test_blueprint_add_equipment_accepts_every_blueprint_input_class():
    import typing

    expected = {
        cls.__name__
        for cls in typing.get_args(hares.BlueprintEquipmentInput.__value__)
    }
    bp = hares.DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=hares.SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=300,
            time_res=60,
            master_seed=0,
        ),
    )
    seen: set[str] = set()
    for label, maker in _autosizable_spec_cases(True) + _appliance_cases():
        for name in list(bp.equipment_names()):
            bp.remove_equipment(name)
        candidate = maker("Blueprint Candidate")
        bp.add_equipment(candidate)
        assert "Blueprint Candidate" in bp.equipment_names(), label
        resolved = bp.validate()
        assert any(
            entry["name"] == "Blueprint Candidate"
            for entry in resolved["equipment"]
        ), label
        seen.add(type(candidate).__name__)
    assert seen == expected


def test_live_add_and_replace_cover_every_equipment_input_class():
    for phase in ("pre-step", "mid-run"):
        dw = make_dwelling(
            duration_s=30 * 86400,
            time_res_s=3600,
            metrics=False,
            verbosity=-1,
        )
        if phase == "mid-run":
            dw.step()
        for op in ("add", "replace"):
            for autosized in (False, True):
                for label, maker in _autosizable_spec_cases(autosized):
                    if label == "IndirectTank":
                        _exercise_indirect_tank_live_case(phase, op, autosized)
                        continue
                    _exercise_live_case(
                        dw, phase, op, label, maker, autosized
                    )
            for label, maker in _appliance_cases():
                _exercise_live_case(
                    dw, phase, op, label, maker, autosized=False
                )
            for label, maker in _der_cases():
                _exercise_live_case(
                    dw, phase, op, label, maker, autosized=False
                )


def test_live_spec_mutations_refresh_resolved_metadata_and_stage_tables():
    dw = make_dwelling(duration_s=3600, time_res_s=60)
    before = dw.resolved_model()
    dw.add_equipment(
        hares.PV(
            "Live PV",
            capacity_w=4500.0,
            tilt=30.0,
            azimuth=180.0,
            inverter_capacity_va=5400.0,
            der_1547={"category": "II"},
        )
    )
    added = next(
        entry
        for entry in dw.resolved_model()["equipment"]
        if entry["name"] == "Live PV"
    )
    assert added["inverter_capacity_va"] == 5400.0
    assert added["der_1547"] is not None
    assert added["der_1547"]["grid_code"] == "ieee_1547_cat_ii"

    dw.replace_equipment(
        "Live PV",
        hares.PV(
            "Live PV",
            capacity_w=6000.0,
            tilt=30.0,
            azimuth=180.0,
            inverter_capacity_va=6500.0,
            der_1547={"category": "III"},
        ),
    )
    replaced = next(
        entry
        for entry in dw.resolved_model()["equipment"]
        if entry["name"] == "Live PV"
    )
    assert replaced["inverter_capacity_va"] == 6500.0
    assert replaced["der_1547"] is not None
    assert replaced["der_1547"]["grid_code"] == "ieee_1547_cat_iii"

    assert dw.update_hvac_controller(
        "Air Conditioner",
        smart_thermostat=True,
        line_voltage_controller=True,
        deadband_precision_c=1.5,
    )
    old_furnace = next(
        entry
        for entry in dw.resolved_model()["equipment"]
        if entry["name"] == "Gas Furnace"
    )
    dw.replace_equipment(
        "Gas Furnace",
        hares.GasFurnace(
            "Gas Furnace", autosize=True, afue=0.9, zone_id=1
        ),
    )
    new_furnace = next(
        entry
        for entry in dw.resolved_model()["equipment"]
        if entry["name"] == "Gas Furnace"
    )
    assert new_furnace["heating_setpoint"] != old_furnace["heating_setpoint"]
    assert new_furnace["heating_setpoint"] is not None
    assert new_furnace["hvac_controller"] == dw.hvac_controller("Gas Furnace")
    ac_entry = next(
        entry
        for entry in dw.resolved_model()["equipment"]
        if entry["name"] == "Air Conditioner"
    )
    assert ac_entry["hvac_controller"] == dw.hvac_controller("Air Conditioner")
    assert ac_entry["hvac_controller"] == {
        "smart_thermostat": True,
        "line_voltage_controller": True,
        "deadband_precision_c": 1.5,
        "remote_dr_addressable": None,
    }
    after = dw.resolved_model()
    for section in (
        "electrical_service",
        "zones",
        "boundaries",
        "windows",
        "infiltration",
        "natural_ventilation",
        "site",
        "clock",
        "warnings",
    ):
        assert after[section] == before[section], section

    dx = make_dwelling(duration_s=3600, time_res_s=60)
    dx.clear_equipment()
    dx.add_equipment(
        hares.ASHPCooler("Live Cooler", autosize=True, seer=18.0, zone_id=1)
    )
    table = dx.hvac_stage_table("Live Cooler")
    assert table is not None
    capacities = table["stage_capacities_w"]
    assert capacities is not None and capacities
    resolved = next(
        entry
        for entry in dx.resolved_model()["equipment"]
        if entry["name"] == "Live Cooler"
    )
    rated = next(
        parameter["value"]
        for parameter in resolved["parameters"]
        if parameter["name"] == "rated_capacity_w"
    )
    assert rated == capacities[-1]
    dx.replace_equipment(
        "Live Cooler",
        hares.ElectricBaseboard("Live Cooler", autosize=True, eir=1.0, zone_id=1),
    )
    assert dx.hvac_stage_table("Live Cooler") is None
    assert math.isfinite(dx.step()["net_electric_power_w"])


def _bitwise_value(value):
    if isinstance(value, float):
        return struct.pack("<d", value)
    if isinstance(value, dict):
        return tuple(sorted((key, _bitwise_value(item)) for key, item in value.items()))
    if isinstance(value, (list, tuple)):
        return tuple(_bitwise_value(item) for item in value)
    return value


def _checkpoint_state(dw) -> object:
    return json.loads(bytes(dw.save_checkpoint()), parse_float=str)


def test_failed_live_spec_mutations_roll_back_atomically():
    source = make_dwelling(duration_s=3600, time_res_s=60)
    twin = make_dwelling(duration_s=3600, time_res_s=60)
    source.step()
    twin.step()
    checkpoint = _checkpoint_state(source)
    resolved = source.resolved_model()
    names = source.equipment_names()

    failures = [
        (
            lambda: source.add_equipment(
                hares.GasFurnace("Gas Furnace", autosize=True, afue=0.9, zone_id=1)
            ),
            HaresEquipmentError,
            "duplicate equipment name",
        ),
        (
            lambda: source.add_equipment(
                hares.ElectricBaseboard(
                    "Bad Zone", autosize=True, eir=1.0, zone_id=99
                )
            ),
            HaresConfigError,
            "zone",
        ),
        (
            lambda: source.add_equipment(
                hares.IndirectTank(
                    "Uncoupled Tank",
                    autosize=True,
                    hx_ua_w_per_k=150.0,
                    zone_id=1,
                    avg_water_draw_l_per_day=150.0,
                )
            ),
            HaresConfigError,
            "never invents",
        ),
        (
            lambda: source.add_equipment(
                hares.IndirectTank(
                    "Conflict Tank",
                    autosize=True,
                    hx_ua_w_per_k=150.0,
                    zone_id=1,
                    boiler_loop_id=1,
                    avg_water_draw_l_per_day=150.0,
                )
            ),
            HaresConfigError,
            "no live boiler",
        ),
        (
            lambda: source.add_equipment(
                hares.ElectricResistanceWH(
                    "Sub Bus WH",
                    tank_volume_m3=0.19,
                    uniform_energy_factor=0.95,
                    heating_capacity_w=4500.0,
                    zone_id=1,
                    avg_water_draw_l_per_day=150.0,
                    electrical_bus_id=2,
                )
            ),
            HaresEquipmentError,
            "Sub Bus WH",
        ),
        (
            lambda: source.replace_equipment(
                "No Such Equipment",
                hares.GasFurnace("No Such Equipment", autosize=True, afue=0.9),
            ),
            HaresConfigError,
            "not found",
        ),
        (
            lambda: source.replace_equipment(
                "Gas Furnace",
                hares.AirConditioner("Air Conditioner", autosize=True, seer=16.0),
            ),
            HaresEquipmentError,
            "duplicate equipment name",
        ),
    ]
    for operation, error, message in failures:
        with pytest.raises(error, match=message):
            operation()
        assert _checkpoint_state(source) == checkpoint, message
        assert source.resolved_model() == resolved, message
        assert source.equipment_names() == names, message

    for _ in range(2):
        assert _bitwise_value(source.step()) == _bitwise_value(twin.step())


def test_mid_run_end_use_evolution_keeps_reports_frozen_and_metrics_exact():
    from hares import Destination, EndUse, ReportSpec, Selection

    fields = ["equipment_power[Electric Resistance Water Heater]"]

    def build():
        blueprint = hares.DwellingBlueprint.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=hares.SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=2 * 3600,
                time_res=600,
                master_seed=0,
                metrics=True,
                reports=[
                    ReportSpec(
                        "frame", Selection.verbosity(3), Destination.memory()
                    )
                ],
            ),
        )
        blueprint.remove_equipment_by_end_use([EndUse.EV])
        dwelling = blueprint.build()
        dwelling.initialize()
        return dwelling

    source = build()
    reference = build()
    source.step()
    reference.step()
    stale_plan = source.observation_plan(fields)
    before_observation = array("d", [0.0])
    source.observe_into(stale_plan, before_observation)

    source.add_equipment(
        hares.EV(
            "MidRun EV",
            capacity_j=270_000_000.0,
            max_charging_power_w=7200.0,
            initial_soc=0.2,
            battery_temp_c=20.0,
            initial_connection_state=hares.EvConnectionState.HomePluggedIn,
        )
    )
    water_heater = "Electric Resistance Water Heater"
    source.replace_equipment(
        water_heater,
        hares.GasWaterHeater(
            water_heater,
            autosize=True,
            uniform_energy_factor=0.65,
            zone_id=1,
            avg_water_draw_l_per_day=150.0,
        ),
    )
    with pytest.raises(HaresSimulationError, match="no longer in the dwelling"):
        source.observe_into(stale_plan, before_observation)
    source.step()
    fresh_plan = source.observation_plan(fields)
    fresh_observation = array("d", [0.0])
    source.observe_into(fresh_plan, fresh_observation)
    assert math.isfinite(fresh_observation[0])

    source_result = source.simulate()
    reference_result = reference.simulate()
    source_table = source_result.reports[0].table()
    reference_table = reference_result.reports[0].table()
    assert source_table.columns == reference_table.columns
    assert source_table.height == reference_table.height
    assert not any("EV End Use" in column for column in source_table.columns)
    source_metrics = source_result.metrics
    reference_metrics = reference_result.metrics
    assert source_metrics is not None and reference_metrics is not None
    ev_energy = source_metrics.total_energy_kwh.per_end_use["ev"]
    assert ev_energy > 0.0
    assert "ev" not in reference_metrics.total_energy_kwh.per_end_use
    energy_sum = sum(source_metrics.total_energy_kwh.per_end_use.values())
    net = source_metrics.total_energy_kwh.net_energy_kwh
    assert abs(energy_sum - net) <= 1e-9 * max(abs(net), 1.0)


def test_mid_run_additions_extend_duct_humidity_and_fluid_ports():
    duct = {
        "duct_zone_id": 2,
        "duct_zone_type": "attic_vented",
        "duct_house_volume_m3": 500.0,
        "duct_supply_leakage_frac": 0.05,
        "duct_return_leakage_frac": 0.03,
        "duct_supply_ua_w_k": 30.0,
        "duct_return_ua_w_k": 12.0,
        "duct_supply_area_m2": 20.0,
        "duct_return_area_m2": 10.0,
        "duct_supply_r_m2_k_w": 1.0,
        "duct_return_r_m2_k_w": 1.0,
    }
    fixture = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
    dwelling = hares.Dwelling.from_hpxml(
        str(fixture / "building.xml"),
        str(fixture / "schedule.csv"),
        str(fixture / "weather.epw"),
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        overrides={"ASHP Heater": {"duct": duct}},
        config=hares.SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=3 * 3600,
            time_res=900,
            master_seed=0,
            metrics=False,
            reports=[],
        ),
    )
    dwelling.initialize()
    dwelling.clear_equipment()
    dwelling.step()
    dwelling.add_equipment(
        hares.ASHPHeater(
            "MidRun Dynamic Heater",
            autosize=True,
            cop=4.0,
            hp_lockout_temp_c=-5.0,
            er_lockout_temp_c=3.5,
            backup_capacity_w=5000.0,
            zone_id=1,
        )
    )
    for water_heater_name in ("MidRun Fluid WH", "MidRun Second WH"):
        dwelling.add_equipment(
            hares.ElectricResistanceWH(
                water_heater_name,
                tank_volume_m3=0.19,
                uniform_energy_factor=0.95,
                heating_capacity_w=4500.0,
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
            )
        )
    assert "MidRun Dynamic Heater" in dwelling.equipment_names()
    assert "MidRun Fluid WH" in dwelling.equipment_names()
    assert "MidRun Second WH" in dwelling.equipment_names()
    for _ in range(3):
        result = dwelling.step()
        assert math.isfinite(result["net_electric_power_w"])
    heater = next(
        equipment
        for equipment in dwelling.equipment()
        if equipment.name == "MidRun Dynamic Heater"
    )
    assert heater.telemetry()["duct_infiltration_w"] != 0.0, (
        "the live-added heater runs the dynamic duct model that declares "
        "the mid-run humidity ports"
    )

def _resolved_parameters_by_name(model, name: str) -> dict[str, object]:
    entry = next(item for item in model["equipment"] if item["name"] == name)
    return {
        parameter["name"]: (
            struct.pack("<d", parameter["value"])
            if isinstance(parameter["value"], float)
            else parameter["value"]
        )
        for parameter in entry["parameters"]
    }


def test_live_autosized_hvac_matches_blueprint_assembly_bitwise():
    from hares import (
        AirConditioner,
        Dwelling,
        DwellingBlueprint,
        EndUse,
        GasFurnace,
        SimulationConfig,
        WarmupConfig,
    )

    cases = [
        (
            "Auto Furnace",
            EndUse.HVAC_HEATING,
            lambda name: GasFurnace(name, autosize=True, afue=0.9, zone_id=1),
        ),
        (
            "Auto AC",
            EndUse.HVAC_COOLING,
            lambda name: AirConditioner(name, autosize=True, seer=16.0, zone_id=1),
        ),
    ]

    def config() -> SimulationConfig:
        return SimulationConfig(
            start_time="2023-01-01T00:00:00-07:00",
            duration=6 * 3600,
            time_res=900,
            master_seed=0,
            metrics=False,
            reports=[],
            warmup=WarmupConfig(min_days=1, max_days=1),
        )

    def build_live():
        dwelling = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=config(),
        )
        dwelling.initialize()
        return dwelling

    for name, end_use, maker in cases:
        blueprint = DwellingBlueprint.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=config(),
        )
        blueprint.remove_equipment_by_end_use([end_use])
        blueprint.add_equipment(maker(name))
        reference = _resolved_parameters_by_name(blueprint.validate(), name)

        pre_step = build_live()
        pre_step.remove_equipment_by_end_use([end_use])
        pre_step.add_equipment(maker(name))
        assert _resolved_parameters_by_name(pre_step.resolved_model(), name) == reference, (
            f"{name}: pre-step live autosizing must match blueprint assembly bitwise"
        )

        post_step = build_live()
        post_step.remove_equipment_by_end_use([end_use])
        for _ in range(8):
            post_step.step()
        post_step.add_equipment(maker(name))
        assert _resolved_parameters_by_name(post_step.resolved_model(), name) == reference, (
            f"{name}: post-step live autosizing must match blueprint assembly bitwise"
        )


def test_live_added_heat_pump_preserves_configured_telemetry():
    from hares import ASHPHeater

    dw = make_dwelling(duration_s=3600, time_res_s=900, metrics=False)
    dw.clear_equipment()
    dw.add_equipment(
        ASHPHeater(
            "Live Heater",
            capacity_w=12000.0,
            cop=4.0,
            zone_id=1,
            backup_capacity_w=5000.0,
            hp_lockout_temp_c=-5.0,
            er_lockout_temp_c=3.5,
            min_compressor_fraction=0.5,
        )
    )
    expected = {
        "hp_lockout_temp_c": -5.0,
        "er_lockout_temp_c": 3.5,
        "backup_capacity_w": 5000.0,
        "min_compressor_fraction": 0.5,
    }

    def assert_configured(phase: str) -> None:
        telemetry = _equipment_telemetry(dw, "Live Heater")
        for key, value in expected.items():
            assert telemetry[key] == value, (
                f"{phase}: {key} telemetry must keep the configured value {value}, "
                f"got {telemetry[key]}"
            )

    assert_configured("after init")
    dw.step()
    assert_configured("after step")


def test_replace_water_heater_preserve_transfers_state_and_fresh_stays_cold():
    dw = make_dwelling(duration_s=7200, time_res_s=900, metrics=False, verbosity=-1)
    target = "Electric Resistance Water Heater"
    dw.replace_equipment(
        target,
        hares.ElectricResistanceWH(
            target,
            autosize=True,
            uniform_energy_factor=0.95,
            setpoint_c=65.0,
            zone_id=1,
            avg_water_draw_l_per_day=150.0,
        ),
    )
    donor = next(eq for eq in dw.equipment() if eq.name == target)
    donor_temp = donor.telemetry()["tank_node_0_c"]
    assert math.isclose(donor_temp, 65.0, abs_tol=1e-9)

    dw.replace_equipment(
        target,
        hares.GasWaterHeater(
            target,
            autosize=True,
            uniform_energy_factor=0.65,
            setpoint_c=45.0,
            zone_id=1,
            avg_water_draw_l_per_day=150.0,
        ),
        transfer_state=True,
    )
    preserved = next(eq for eq in dw.equipment() if eq.name == target)
    assert math.isclose(
        preserved.telemetry()["tank_node_0_c"], donor_temp, abs_tol=1e-12
    )
    assert math.isclose(
        preserved.telemetry()["tank_avg_temp_c"], donor_temp, abs_tol=1e-12
    )

    dw.replace_equipment(
        target,
        hares.GasWaterHeater(
            target,
            autosize=True,
            uniform_energy_factor=0.65,
            setpoint_c=45.0,
            zone_id=1,
            avg_water_draw_l_per_day=150.0,
        ),
    )
    fresh = next(eq for eq in dw.equipment() if eq.name == target)
    assert fresh.telemetry()["tank_node_0_c"] < donor_temp - 5.0


def test_replace_water_heater_preserve_fails_closed_atomically():
    dw = make_dwelling(duration_s=7200, time_res_s=900, metrics=False, verbosity=-1)
    target = "Electric Resistance Water Heater"
    before = dw.save_state()

    class UnsupportedCustom(hares.CustomEquipment):
        def descriptor(self):
            return hares.EquipmentDescriptor(
                name=target,
                end_use=hares.EndUse.OTHER,
                equipment_type="UnsupportedCustom",
            )

        def step(self, env, dt_s, ports):
            return hares.CoreOutput()

    with pytest.raises(HaresEquipmentError, match="does not support water heater"):
        dw.replace_equipment(
            target,
            hares.TanklessWaterHeater(
                target,
                autosize=True,
                uniform_energy_factor=0.82,
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
            ),
            transfer_state=True,
        )
    assert dw.save_state() == before
    assert target in dw.equipment_names()

    with pytest.raises(HaresEquipmentError, match="does not support water heater"):
        dw.replace_equipment(target, UnsupportedCustom(), transfer_state=True)
    assert dw.save_state() == before
    assert target in dw.equipment_names()

    dw.replace_equipment(
        target,
        hares.TanklessWaterHeater(
            target,
            autosize=True,
            uniform_energy_factor=0.82,
            zone_id=1,
            avg_water_draw_l_per_day=150.0,
        ),
    )
    tankless_before = dw.save_state()
    with pytest.raises(HaresEquipmentError, match="does not support state continuity"):
        dw.replace_equipment(
            target,
            hares.GasWaterHeater(
                target,
                autosize=True,
                uniform_energy_factor=0.65,
                setpoint_c=45.0,
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
            ),
            transfer_state=True,
        )
    assert dw.save_state() == tankless_before
    with pytest.raises(TypeError):
        dw.replace_equipment(
            target,
            hares.GasWaterHeater(
                target,
                autosize=True,
                uniform_energy_factor=0.65,
                setpoint_c=45.0,
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
            ),
            # Intentional positional call checks keyword-only enforcement.
            True,  # type: ignore[reportCallIssue]
        )


def test_replace_battery_preserve_transfers_state_and_conserves_capacity_change():
    from hares import Battery

    dw = make_dwelling(duration_s=7200, time_res_s=900, metrics=False, verbosity=-1)
    target = "TestBat"
    dw.add_battery(
        Battery(
            target,
            capacity_j=36_000_000,
            initial_soc=0.6,
            bms_mode="Manual",
            standby_power_w=0.0,
            self_discharge_pct_per_day=0.0,
        )
    )
    dw.step()
    donor = _equipment_telemetry(dw, target)
    donor_soc = donor["soc"]
    donor_fade = donor["capacity_fade_pct"]

    dw.replace_equipment(
        target,
        Battery(
            target,
            capacity_j=36_000_000,
            initial_soc=0.2,
            bms_mode="Manual",
            standby_power_w=0.0,
            self_discharge_pct_per_day=0.0,
        ),
        transfer_state=True,
    )
    preserved = _equipment_telemetry(dw, target)
    assert preserved["soc"] == donor_soc
    assert preserved["capacity_fade_pct"] == donor_fade

    dw.replace_equipment(
        target,
        Battery(
            target,
            capacity_j=36_000_000,
            initial_soc=0.2,
            bms_mode="Manual",
            standby_power_w=0.0,
            self_discharge_pct_per_day=0.0,
        )
    )
    fresh = _equipment_telemetry(dw, target)
    assert fresh["soc"] == pytest.approx(0.2, abs=1e-9)


def test_replace_battery_preserve_expansion_conserves_stored_joules():
    from hares import Battery

    dw = make_dwelling(duration_s=7200, time_res_s=900, metrics=False, verbosity=-1)
    target = "GrowBat"
    old_capacity_j = 36_000_000.0
    new_capacity_j = 54_000_000.0
    dw.add_battery(
        Battery(
            target,
            capacity_j=old_capacity_j,
            initial_soc=0.5,
            bms_mode="Manual",
        )
    )
    dw.replace_equipment(
        target,
        Battery(
            target,
            capacity_j=new_capacity_j,
            initial_soc=0.4,
            max_charge_w=6000.0,
            bms_mode="Manual",
        ),
        transfer_state=True,
    )
    expected_soc = (0.5 * old_capacity_j + 0.4 * (new_capacity_j - old_capacity_j)) / new_capacity_j
    preserved = _equipment_telemetry(dw, target)
    assert preserved["soc"] == pytest.approx(expected_soc, rel=1e-12, abs=1e-12)
    assert preserved["capacity_fade_pct"] == 0.0


def test_replace_battery_preserve_feasible_shrink_conserves_stored_joules():
    from hares import Battery

    dw = make_dwelling(duration_s=7200, time_res_s=900, metrics=False, verbosity=-1)
    target = "ShrinkBat"
    old_capacity_j = 36_000_000.0
    new_capacity_j = 24_000_000.0
    dw.add_battery(
        Battery(target, capacity_j=old_capacity_j, initial_soc=0.5, bms_mode="Manual")
    )

    dw.replace_equipment(
        target,
        Battery(target, capacity_j=new_capacity_j, initial_soc=0.4, bms_mode="Manual"),
        transfer_state=True,
    )

    preserved = _equipment_telemetry(dw, target)
    assert preserved["soc"] == pytest.approx(0.75, abs=1e-12)
    assert preserved["soc"] * new_capacity_j == pytest.approx(
        0.5 * old_capacity_j, abs=1e-6
    )
    assert preserved["capacity_fade_pct"] == 0.0


def test_replace_battery_preserve_rejects_infeasible_shrink_and_chemistry_change():
    from hares import Battery, BatteryChemistry

    dw = make_dwelling(duration_s=7200, time_res_s=900, metrics=False, verbosity=-1)
    target = "BadBat"
    dw.add_battery(
        Battery(target, capacity_j=36_000_000, initial_soc=0.9, bms_mode="Manual")
    )
    before = dw.save_state()
    with pytest.raises(HaresEquipmentError, match="SOC"):
        dw.replace_equipment(
            target,
            Battery(target, capacity_j=18_000_000, initial_soc=0.5, bms_mode="Manual"),
            transfer_state=True,
        )
    assert dw.save_state() == before

    with pytest.raises(HaresEquipmentError, match="chemistry"):
        dw.replace_equipment(
            target,
            Battery(
                target,
                capacity_j=36_000_000,
                initial_soc=0.5,
                chemistry=BatteryChemistry.Lfp,
                bms_mode="Manual",
            ),
            transfer_state=True,
        )
    assert dw.save_state() == before


def test_replace_ev_preserve_l1_to_l2_transfers_state_and_adopts_l2_rating():
    from hares import EV, ChargingLevel, EvDriverMode

    dw = make_dwelling(
        duration_s=7200,
        time_res_s=900,
        metrics=False,
        verbosity=-1,
        start_time="2019-07-01T12:00:00",
    )
    target = "TestEV"
    common = {
        "capacity_j": 270_000_000,
        "initial_soc": 0.9,
        "heater_power_w": 0.0,
        "driver_mode": EvDriverMode.Manual,
    }
    dw.add_ev(
        EV(
            target,
            capacity_j=270_000_000,
            max_charging_power_w=1800.0,
            charging_level=ChargingLevel.L1,
            charger_capacity_va=1800.0,
            initial_soc=0.35,
            battery_temp_c=20.0,
            heater_power_w=0.0,
            driver_mode=EvDriverMode.Manual,
        )
    )
    dw.step()
    donor = _equipment_telemetry(dw, target)
    donor_soc = donor["soc"]
    donor_temp = donor["battery_temp_c"]
    donor_connection = donor["connection_state"]

    dw.replace_equipment(
        target,
        EV(
            target,
            capacity_j=270_000_000,
            max_charging_power_w=7200.0,
            charging_level=ChargingLevel.L2,
            charger_capacity_va=7200.0,
            initial_soc=0.9,
            battery_temp_c=5.0,
            heater_power_w=0.0,
            driver_mode=EvDriverMode.Manual,
        ),
        transfer_state=True,
    )
    preserved = _equipment_telemetry(dw, target)
    assert preserved["soc"] == donor_soc
    assert preserved["battery_temp_c"] == donor_temp
    assert preserved["connection_state"] == donor_connection

    dw.step()
    tel = dw.telemetry().equipment()
    idx = tel["names"].index(target)
    assert tel["power_w"][idx] > 5000.0, (
        f"the L2 upgrade must charge near the 7.2 kW rating, got {tel['power_w'][idx]} W"
    )

    dw.replace_equipment(
        target,
        EV(
            target,
            **{**common, "capacity_j": 270_000_000, "initial_soc": 0.2},
            max_charging_power_w=7200.0,
            charging_level=ChargingLevel.L2,
            charger_capacity_va=7200.0,
            battery_temp_c=5.0,
        ),
    )
    fresh = _equipment_telemetry(dw, target)
    assert fresh["soc"] == pytest.approx(0.2, abs=0.02)


def test_replace_ev_preserve_rejects_infeasible_capacity_and_chemistry_change():
    from hares import EV, BatteryChemistry, EvDriverMode

    dw = make_dwelling(duration_s=7200, time_res_s=900, metrics=False, verbosity=-1)
    target = "BadEV"
    dw.add_ev(
        EV(
            target,
            capacity_j=270_000_000,
            initial_soc=0.9,
            chemistry=BatteryChemistry.Nmc,
            driver_mode=EvDriverMode.Manual,
        )
    )
    before = dw.save_state()
    with pytest.raises(HaresEquipmentError, match="SOC"):
        dw.replace_equipment(
            target,
            EV(
                target,
                capacity_j=135_000_000,
                initial_soc=0.5,
                chemistry=BatteryChemistry.Nmc,
                driver_mode=EvDriverMode.Manual,
            ),
            transfer_state=True,
        )
    assert dw.save_state() == before

    with pytest.raises(HaresEquipmentError, match="chemistry"):
        dw.replace_equipment(
            target,
            EV(
                target,
                capacity_j=270_000_000,
                initial_soc=0.5,
                chemistry=BatteryChemistry.Lfp,
                driver_mode=EvDriverMode.Manual,
            ),
            transfer_state=True,
        )
    assert dw.save_state() == before


def test_replace_hvac_preserve_transfers_thermostat_state_and_resets_timers():
    dw = make_dwelling(duration_s=7200, time_res_s=900, metrics=False, verbosity=-1)
    target = "Gas Furnace"
    dw.apply_control(
        target,
        hares.ControlSignal.thermal_setpoint(heat_c=21.0, cool_c=25.0, deadband_c=0.5),
    )
    dw.step()
    dw.step()
    donor = _equipment_telemetry(dw, target)
    assert donor["heating_setpoint_c"] == pytest.approx(21.0, abs=1e-9)
    assert donor["runtime_heating_setpoint_c"] == pytest.approx(21.0, abs=1e-9)
    assert math.isfinite(donor["mode_duration_s"])

    dw.replace_equipment(
        target,
        hares.ASHPHeater(
            target,
            autosize=True,
            capacity_w=8000.0,
            cop=4.0,
            hp_lockout_temp_c=-5.0,
            er_lockout_temp_c=3.5,
            backup_capacity_w=5000.0,
            zone_id=1,
        ),
        transfer_state=True,
    )
    preserved = _equipment_telemetry(dw, target)
    assert preserved["heating_setpoint_c"] == pytest.approx(21.0, abs=1e-9)
    assert preserved["runtime_heating_setpoint_c"] == pytest.approx(21.0, abs=1e-9)
    assert preserved["cooling_setpoint_c"] == pytest.approx(24.0, abs=1e-9), (
        "the heating-only donor does not transfer its runtime cooling partner; "
        "the replacement keeps its configured cooling setpoint"
    )
    for key in (
        "min_on_time_s",
        "min_off_time_s",
        "mode_duration_s",
        "time_since_start_min",
        "startup_multiplier",
        "defrost_accumulated_frost_s",
        "defrost_elapsed_s",
    ):
        assert math.isfinite(preserved[key]), f"{key} must be finite immediately"
    assert preserved["mode_duration_s"] == 0.0
    assert preserved["time_since_start_min"] == 0.0
    assert preserved["defrost_accumulated_frost_s"] == 0.0
    assert preserved["defrost_elapsed_s"] == 0.0
    assert preserved["startup_multiplier"] == 1.0

    result = dw.step()
    assert math.isfinite(result["net_electric_power_w"])

    dw.replace_equipment(
        target,
        hares.ASHPHeater(
            target,
            autosize=True,
            capacity_w=8000.0,
            cop=4.0,
            hp_lockout_temp_c=-5.0,
            er_lockout_temp_c=3.5,
            backup_capacity_w=5000.0,
            zone_id=1,
        ),
    )
    dw.step()
    fresh = _equipment_telemetry(dw, target)
    assert fresh["runtime_heating_setpoint_c"] == 0.0, (
        "the default Fresh policy must not carry the donor runtime override"
    )


def test_replace_hvac_preserve_rejects_incompatible_runtime_event_band_atomically():
    dw = make_dwelling(duration_s=3600, time_res_s=900, metrics=False, verbosity=-1)
    dw.clear_equipment()
    target = "Ideal Donor"
    dw.add_equipment(
        hares.IdealHVAC(target, autosize=True, deadband_c=1.0, zone_id=1)
    )
    dw.apply_control(
        target,
        hares.ControlSignal.thermal_setpoint(heat_c=20.0, cool_c=26.0, deadband_c=0.0),
    )
    dw.step()
    before_state = dw.save_state()
    before_model = dw.resolved_model()

    with pytest.raises(HaresEquipmentError, match="Cycling"):
        dw.replace_equipment(
            target,
            hares.GasFurnace(target, autosize=True, afue=0.9, zone_id=1),
            transfer_state=True,
        )
    assert dw.save_state() == before_state
    assert dw.resolved_model() == before_model
    survivor = next(eq for eq in dw.equipment() if eq.name == target)
    assert survivor.descriptor.equipment_type == "Ideal HVAC"


def _cooking_range(
    name: str,
    *,
    fuel_type,
    active_power_w: float,
    active_duration_s: float,
    is_induction: bool = False,
):
    return hares.CookingRange(
        name,
        fuel_type=fuel_type,
        is_induction=is_induction,
        active_power_w=active_power_w,
        active_duration_s=active_duration_s,
        cooldown_duration_s=900.0,
        sensible_gain_fraction=0.0,
        latent_gain_fraction=0.0,
    )


def _clothes_dryer(
    name: str,
    *,
    fuel_type,
    active_power_w: float,
    active_duration_s: float,
    vented: bool = True,
):
    return hares.ClothesDryer(
        name,
        fuel_type=fuel_type,
        vented=vented,
        active_power_w=active_power_w,
        active_duration_s=active_duration_s,
        sensible_gain_fraction=0.0,
        latent_gain_fraction=0.0,
    )


def _active_gas_cooking_range_dwelling():
    dw = make_dwelling(
        duration_s=6 * 3600, time_res_s=900, metrics=False, verbosity=-1
    )
    target = "Cooking Range"
    dw.replace_equipment(
        target,
        _cooking_range(
            target,
            fuel_type=hares.FuelType.Gas,
            active_power_w=1500.0,
            active_duration_s=3600.0,
        ),
    )
    dw.apply_control(
        target, hares.ControlSignal.mode_override(hares.OperatingMode.On)
    )
    dw.step()
    dw.apply_control(target, hares.ControlSignal.mode_override_release())
    dw.step()
    assert _equipment_telemetry(dw, target)["state"] == 1.0
    return dw


def _active_gas_clothes_dryer_dwelling():
    dw = make_dwelling(
        duration_s=6 * 3600, time_res_s=900, metrics=False, verbosity=-1
    )
    target = "Clothes Dryer"
    dw.replace_equipment(
        target,
        _clothes_dryer(
            target,
            fuel_type=hares.FuelType.Gas,
            active_power_w=2500.0,
            active_duration_s=3600.0,
        ),
    )
    dw.apply_control(
        target, hares.ControlSignal.mode_override(hares.OperatingMode.On)
    )
    dw.step()
    dw.apply_control(target, hares.ControlSignal.mode_override_release())
    dw.step()
    assert _equipment_telemetry(dw, target)["cycle_phase"] == 1.0
    return dw


def test_replace_cooking_range_preserve_transfers_cycle_and_scales_phase_clock():
    dw = _active_gas_cooking_range_dwelling()
    target = "Cooking Range"
    donor = _equipment_telemetry(dw, target)

    dw.replace_equipment(
        target,
        _cooking_range(
            target,
            fuel_type=hares.FuelType.Electric,
            active_power_w=1800.0,
            active_duration_s=1800.0,
            is_induction=True,
        ),
        transfer_state=True,
    )
    preserved = _equipment_telemetry(dw, target)
    assert preserved["state"] == donor["state"] == 1.0, (
        "the induction range immediately reports the preserved active phase"
    )

    # The donor carries 2700 of 3600 s (75%) remaining; on the 1800 s
    # replacement that is 1350 s: two 900 s steps stay inside the active
    # phase (the second crossing into cooldown after it), and the third step
    # publishes the cooldown phase.
    for _ in range(2):
        step = dw.step()
        assert math.isfinite(step["net_electric_power_w"])
        assert _equipment_telemetry(dw, target)["state"] == 1.0
    dw.step()
    assert _equipment_telemetry(dw, target)["state"] == 2.0, (
        "the proportional cycle clock reaches cooldown by the third step"
    )

    fresh_dw = _active_gas_cooking_range_dwelling()
    fresh_dw.replace_equipment(
        target,
        _cooking_range(
            target,
            fuel_type=hares.FuelType.Electric,
            active_power_w=1800.0,
            active_duration_s=1800.0,
            is_induction=True,
        ),
    )
    fresh = _equipment_telemetry(fresh_dw, target)
    assert fresh["state"] == 0.0, (
        "the default Fresh replacement starts idle instead of carrying the cycle"
    )


def test_replace_cooking_range_preserve_keeps_rng_event_continuation():
    dw_control = make_dwelling(
        duration_s=24 * 3600,
        time_res_s=3600,
        metrics=False,
        verbosity=-1,
        start_time="2019-01-01T00:00:00",
    )
    dw_preserved = make_dwelling(
        duration_s=24 * 3600,
        time_res_s=3600,
        metrics=False,
        verbosity=-1,
        start_time="2019-01-01T00:00:00",
    )
    target = "Cooking Range"
    donor = _cooking_range(
        target,
        fuel_type=hares.FuelType.Gas,
        active_power_w=1500.0,
        active_duration_s=900.0,
    )
    for dw in (dw_control, dw_preserved):
        dw.replace_equipment(target, donor)
        for _ in range(8):
            dw.step()

    dw_preserved.replace_equipment(target, donor, transfer_state=True)
    for step in range(16):
        control_step = dw_control.step()
        preserved_step = dw_preserved.step()
        assert preserved_step == control_step, (
            f"step {step}: the preserved range must continue the donor's stochastic "
            "event sequence and draws identically"
        )


def test_replace_clothes_dryer_preserve_transfers_cycle_and_scales_clock():
    dw = _active_gas_clothes_dryer_dwelling()
    target = "Clothes Dryer"
    donor = _equipment_telemetry(dw, target)

    dw.replace_equipment(
        target,
        _clothes_dryer(
            target,
            fuel_type=hares.FuelType.Electric,
            active_power_w=1000.0,
            active_duration_s=1800.0,
            vented=False,
        ),
        transfer_state=True,
    )
    preserved = _equipment_telemetry(dw, target)
    assert preserved["cycle_phase"] == donor["cycle_phase"] == 1.0, (
        "the heat-pump dryer immediately reports the preserved cycle phase"
    )

    # The donor carries 900 of 3600 s (25%) elapsed; on the 1800 s
    # replacement that is 450 s: the first 900 s step stays in phase 1, the
    # second runs out the phase, and the third publishes the idle cycle.
    for _ in range(2):
        step = dw.step()
        assert math.isfinite(step["net_electric_power_w"])
        assert _equipment_telemetry(dw, target)["cycle_phase"] == 1.0
    dw.step()
    assert _equipment_telemetry(dw, target)["cycle_phase"] == 0.0, (
        "the proportional cycle clock finishes the 1800 s phase by the third step"
    )

    fresh_dw = _active_gas_clothes_dryer_dwelling()
    fresh_dw.replace_equipment(
        target,
        _clothes_dryer(
            target,
            fuel_type=hares.FuelType.Electric,
            active_power_w=1000.0,
            active_duration_s=1800.0,
            vented=False,
        ),
    )
    fresh = _equipment_telemetry(fresh_dw, target)
    assert fresh["cycle_phase"] == 0.0, (
        "the default Fresh replacement starts idle instead of carrying the cycle"
    )


def test_replace_appliance_preserve_rejects_cross_appliance_mismatch_atomically():
    range_dw = _active_gas_cooking_range_dwelling()
    range_before = range_dw.save_state()
    range_model = range_dw.resolved_model()
    with pytest.raises(HaresEquipmentError, match="appliance"):
        range_dw.replace_equipment(
            "Cooking Range",
            _clothes_dryer(
                "Cooking Range",
                fuel_type=hares.FuelType.Electric,
                active_power_w=1000.0,
                active_duration_s=3600.0,
            ),
            transfer_state=True,
        )
    assert range_dw.save_state() == range_before
    assert range_dw.resolved_model() == range_model
    assert "Cooking Range" in range_dw.equipment_names()

    dryer_dw = _active_gas_clothes_dryer_dwelling()
    dryer_before = dryer_dw.save_state()
    dryer_model = dryer_dw.resolved_model()
    with pytest.raises(HaresEquipmentError, match="appliance"):
        dryer_dw.replace_equipment(
            "Clothes Dryer",
            _cooking_range(
                "Clothes Dryer",
                fuel_type=hares.FuelType.Electric,
                active_power_w=1800.0,
                active_duration_s=3600.0,
                is_induction=True,
            ),
            transfer_state=True,
        )
    assert dryer_dw.save_state() == dryer_before
    assert dryer_dw.resolved_model() == dryer_model
    assert "Clothes Dryer" in dryer_dw.equipment_names()


def test_live_portable_heater_preserves_configured_electrical_bus():
    dw = make_dwelling(duration_s=600, time_res_s=60, metrics=False, verbosity=-1)
    dw.clear_equipment()
    dw.add_equipment(
        hares.PortableHeater(
            "Portable Heater",
            rated_power_w=1500.0,
            initial_on=True,
            zone_id=1,
            electrical_bus_id=1,
        )
    )

    heater = next(eq for eq in dw.equipment() if eq.name == "Portable Heater")
    assert heater.electrical_bus_id == 1
    assert [bus["bus_id"] for bus in dw.latest_env()["grid_buses"]] == [0, 1]
    dw.step()
    heater = next(eq for eq in dw.equipment() if eq.name == "Portable Heater")
    assert heater.core_output.electric_w == pytest.approx(1500.0)


def test_live_portable_heater_first_law_controls_replace_and_checkpoint():
    dw = make_dwelling(duration_s=6 * 3600, time_res_s=900, metrics=False, verbosity=-1)
    dw.clear_equipment()
    dw.add_equipment(
        hares.PortableHeater(
            "Portable Heater",
            rated_power_w=1500.0,
            radiant_fraction=0.25,
            initial_on=True,
            zone_id=1,
        )
    )
    heater = next(eq for eq in dw.equipment() if eq.name == "Portable Heater")
    descriptor = heater.descriptor
    assert descriptor.end_use == hares.EndUse.PLUG_LOADS
    assert descriptor.stage == hares.ExecutionStage.Independent
    assert hares.CoreCapabilities.THERMAL not in descriptor.core_capabilities
    assert hares.ControlCapabilities.THERMAL_SETPOINT not in descriptor.control_capabilities
    assert hares.ControlCapabilities.POWER_SETPOINT in descriptor.control_capabilities
    assert hares.ControlCapabilities.POWER_LIMIT in descriptor.control_capabilities
    assert hares.ControlCapabilities.LOAD_FRACTION in descriptor.control_capabilities
    assert hares.ControlCapabilities.MODE_OVERRIDE in descriptor.control_capabilities
    assert dw.thermostat_axes("Portable Heater") is None
    assert dw.usage_group_targets("@plug_loads") == []
    assert dw.equipment_zip("Portable Heater") == {
        "zp": 1.0,
        "ip": 0.0,
        "pp": 0.0,
        "zq": 0.0,
        "iq": 0.0,
        "pq": 0.0,
        "pf": 1.0,
        "v0": 1.0,
        "real_power_zip_applies": True,
    }

    step = dw.step()
    assert step["net_electric_power_w"] == pytest.approx(1500.0, abs=1e-6)
    heater = next(eq for eq in dw.equipment() if eq.name == "Portable Heater")
    assert heater.core_output.electric_w == pytest.approx(1500.0)
    assert heater.core_output.reactive_power_var == 0.0
    assert heater.core_output.operating_mode == "Heating"
    assert heater.core_output.thermal_output_w is None
    telemetry = heater.telemetry()
    assert telemetry["total_sensible_gain_w"] == pytest.approx(1500.0)
    assert telemetry["latent_gain_w"] == 0.0
    assert not dw.validate_control(
        "Portable Heater", hares.ControlSignal.thermal_setpoint(heat_c=21.0)
    )
    assert not dw.validate_control(
        "Portable Heater", hares.ControlSignal.mode_override(hares.Mode.Standby)
    )
    assert dw.validate_control(
        "Portable Heater", hares.ControlSignal.mode_override(hares.Mode.Heating)
    )

    dw.apply_control(
        "Portable Heater", hares.ControlSignal.mode_override(hares.Mode.Off)
    )
    dw.step()
    assert (
        next(eq for eq in dw.equipment() if eq.name == "Portable Heater")
        .core_output.electric_w
        == 0.0
    )
    dw.apply_control(
        "Portable Heater", hares.ControlSignal.mode_override_release()
    )
    dw.apply_control(
        "Portable Heater", hares.ControlSignal.load_fraction(0.5)
    )
    dw.apply_control(
        "Portable Heater",
        hares.ControlSignal.power_limit(max_power_w=600.0),
    )
    dw.step()
    heater = next(eq for eq in dw.equipment() if eq.name == "Portable Heater")
    assert heater.core_output.electric_w == pytest.approx(600.0)
    dw.apply_control(
        "Portable Heater",
        hares.ControlSignal.power_setpoint(active_power_w=800.0),
    )
    dw.step()
    heater = next(eq for eq in dw.equipment() if eq.name == "Portable Heater")
    assert heater.core_output.electric_w == pytest.approx(600.0)

    dw.replace_equipment(
        "Portable Heater",
        hares.PortableHeater(
            "Portable Heater",
            rated_power_w=1000.0,
            initial_on=True,
            zone_id=1,
        ),
    )
    dw.apply_control(
        "Portable Heater", hares.ControlSignal.load_fraction(0.8)
    )
    dw.step()
    heater = next(eq for eq in dw.equipment() if eq.name == "Portable Heater")
    assert heater.core_output.electric_w == pytest.approx(800.0)

    before_preserve = dw.save_state()
    with pytest.raises(HaresEquipmentError, match="continuity"):
        dw.replace_equipment(
            "Portable Heater",
            hares.PortableHeater(
                "Portable Heater",
                rated_power_w=900.0,
                initial_on=True,
                zone_id=1,
            ),
            transfer_state=True,
        )
    assert dw.save_state() == before_preserve

    saved = dw.save_state()
    restored = make_dwelling(
        duration_s=6 * 3600, time_res_s=900, metrics=False, verbosity=-1
    )
    restored.clear_equipment()
    restored.add_equipment(
        hares.PortableHeater(
            "Portable Heater",
            rated_power_w=1500.0,
            radiant_fraction=0.25,
            initial_on=True,
            zone_id=1,
        )
    )
    restored.replace_equipment(
        "Portable Heater",
        hares.PortableHeater(
            "Portable Heater",
            rated_power_w=1000.0,
            initial_on=True,
            zone_id=1,
        ),
    )
    restored.load_state(saved)
    expected_step = dw.step()
    restored_step = restored.step()
    assert restored_step == expected_step
    assert json.loads(restored.save_state()) == json.loads(dw.save_state())
