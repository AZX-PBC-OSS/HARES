"""The DER grid-code response layer's Python surface: the ``der_1547``
config block on the PV, Battery and EV constructors, the per-DER trip state
end to end (the telemetry's ``der1547_tripped`` channel), and the
unconfigured contract (the pre-1547 behavior, the excursion counted).

The tables' values are pinned at the Rust layer
(``crates/hares-equipment/src/der1547.rs``: the IEEE 1547-2018 Category II
defaults, the EN 50549-1 LFSM subset, the AS/NZS 4777.2:2020 Amd 2 Region A
tables, and the IEC 61727:2004 tables). These tests pin the Python-facing
configuration surface, the fail-closed validation, and the trip state's
end-to-end publication.
"""

from __future__ import annotations

import math
from array import array
from typing import Any

import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER, make_dwelling, reports_for

from hares import (
    EV,
    PV,
    ActionPlan,
    Battery,
    ControlSignal,
    Der1547Settings,
    GridServiceConfig,
    InverterPriority,
    SimulationConfig,
)
from hares._hares import batch_step_with_plan

# The sixteen EN 50549-1 DSO interface-protection fields at a coherent set
# of thresholds (the ordering invariants hold and the LFSM band sits inside
# them).
EN50549_1_OVERRIDES: dict[str, float] = {
    "uv1_v": 0.85,
    "uv1_s": 1.5,
    "uv2_v": 0.50,
    "uv2_s": 0.2,
    "ov1_v": 1.15,
    "ov1_s": 1.5,
    "ov2_v": 1.20,
    "ov2_s": 0.2,
    "uf1_hz": 48.5,
    "uf1_s": 1.5,
    "uf2_hz": 47.5,
    "uf2_s": 0.2,
    "of1_hz": 51.5,
    "of1_s": 1.5,
    "of2_hz": 52.0,
    "of2_s": 0.2,
}

# The twenty-six core fields a ``custom`` profile declares.
CUSTOM_OVERRIDES: dict[str, float | str] = {
    "nominal_freq_hz": 50.0,
    "uv1_v": 0.70,
    "uv1_s": 10.0,
    "uv2_v": 0.45,
    "uv2_s": 0.16,
    "ov1_v": 1.10,
    "ov1_s": 2.0,
    "ov2_v": 1.20,
    "ov2_s": 0.16,
    "uf1_hz": 48.5,
    "uf1_s": 300.0,
    "uf2_hz": 46.5,
    "uf2_s": 0.16,
    "of1_hz": 51.2,
    "of1_s": 300.0,
    "of2_hz": 52.0,
    "of2_s": 0.16,
    "fw_db_of_hz": 0.20,
    "fw_db_uf_hz": 0.20,
    "fw_k_of": 0.05,
    "fw_k_uf": 0.05,
    "es_v_low_pu": 0.85,
    "es_v_high_pu": 1.10,
    "es_f_low_hz": 49.5,
    "es_f_high_hz": 50.1,
    "es_delay_s": 60.0,
    "fw_of_ref": "frozen_power",
}


def fifty_hz_sim(duration_s: int = 300, time_res_s: int = 60) -> SimulationConfig:
    """The run's config on a declared 50 Hz service."""
    return SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=duration_s,
        time_res=time_res_s,
        master_seed=0,
        reports=reports_for(0),
        metrics=True,
        grid=GridServiceConfig(frequency_hz=50.0),
    )


def fifty_hz_dwelling(duration_s: int = 300, time_res_s: int = 60):
    return make_dwelling(sim_config=fifty_hz_sim(duration_s, time_res_s))


def pv_with(der_1547: Any) -> PV:
    return PV(
        "TestPV",
        capacity_w=5000,
        tilt=30.0,
        azimuth=180.0,
        der_1547=der_1547,
    )


class TestDer1547Surface:
    def test_configured_pv_trips_on_a_06pu_sag(self):
        """A 0.6 pu sag sits inside UV1's 0.70 pu band; the Category II
        default clearing time (10 s) is reached within the first 60 s
        step, so the configured inverter is tripped for the step and the
        trip state reads on the Python telemetry surface."""
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.add_pv(
            PV(
                "TestPV",
                capacity_w=5000,
                tilt=30.0,
                azimuth=180.0,
                der_1547={"category": "II"},
            )
        )
        dw.set_grid_voltage(0.6)
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestPV")
        assert tel["der1547_tripped"][idx] == 1.0, (
            "the 0.6 pu sag must trip the configured inverter on the first "
            "step, got der1547_tripped="
            f"{tel['der1547_tripped'][idx]}"
        )

    def test_unconfigured_pv_rides_the_sag_with_the_trip_state_offline(self):
        """Without a ``der_1547`` block the layer is unconfigured: the
        pre-1547 contract (the inverter rides the excursion as a pinned
        source) with the trip state 0: the explicit-configuration
        surface, never a silent default."""
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.add_pv(PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0))
        dw.set_grid_voltage(0.6)
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestPV")
        assert tel["der1547_tripped"][idx] == 0.0, (
            "unconfigured: the inverter must ride the sag as the pre-1547 "
            "model did, got der1547_tripped="
            f"{tel['der1547_tripped'][idx]}"
        )

    def test_der_1547_dict_rejects_unknown_keys(self):
        """An unknown key in the ``der_1547`` dict is a configuration
        error naming the parameter (the config discipline: unknown keys
        are errors), not a silent drop."""
        dw = make_dwelling(duration_s=300, time_res_s=60)
        invalid: Any = {"category": "II", "uv3_s": 5.0}
        with pytest.raises(ValueError, match="uv3_s"):
            dw.add_pv(pv_with(invalid))

    def test_der_1547_rejects_an_unknown_category(self):
        dw = make_dwelling(duration_s=300, time_res_s=60)
        invalid: Any = {"category": "IV"}
        with pytest.raises(ValueError, match="IV"):
            dw.add_pv(pv_with(invalid))


class TestDer1547GridCodes:
    def test_as_nzs_generation_trips_on_a_50hz_service(self):
        """AS/NZS 4777.2 Region A's single-stage under-frequency protection
        (47.0 Hz) fires on a 50 Hz service; the stage-1 label is pinned at
        the Rust layer and by the Rust end-to-end test."""
        dw = fifty_hz_dwelling()
        dw.add_pv(pv_with({"grid_code": "as_nzs_4777_2_2020_a2_region_a"}))
        dw.set_frequency(46.5)
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestPV")
        assert tel["der1547_tripped"][idx] == 1.0

    def test_iec_61727_trips_on_a_50hz_service(self):
        """IEC 61727:2004's single-stage 49.0 Hz under-frequency protection
        fires on a 50 Hz service."""
        dw = fifty_hz_dwelling()
        dw.add_pv(pv_with({"grid_code": "iec_61727"}))
        dw.set_frequency(48.5)
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestPV")
        assert tel["der1547_tripped"][idx] == 1.0

    def test_en50549_1_requires_every_interface_protection_field(self):
        """EN 50549-1 has no built-in interface protection: an incomplete
        profile fails in one error naming every absent field."""
        dw = fifty_hz_dwelling()
        with pytest.raises(ValueError, match="of2_s"):
            dw.add_pv(pv_with({"grid_code": "en_50549_1"}))

    def test_en50549_1_with_all_fields_resolves_on_a_50hz_service(self):
        dw = fifty_hz_dwelling()
        dw.add_pv(
            pv_with(
                {
                    "grid_code": "en_50549_1",
                    "overrides": EN50549_1_OVERRIDES,
                }
            )
        )
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestPV")
        assert tel["der1547_tripped"][idx] == 0.0

    def test_custom_profile_with_frozen_power_resolves(self):
        """A ``custom`` profile declares every core field, and ``fw_of_ref``
        is accepted through the Python surface."""
        dw = fifty_hz_dwelling()
        dw.add_pv(pv_with({"grid_code": "custom", "overrides": CUSTOM_OVERRIDES}))
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestPV")
        assert tel["der1547_tripped"][idx] == 0.0

    def test_named_grid_code_rejects_the_pinned_nominal_override(self):
        dw = fifty_hz_dwelling()
        overrides: Any = {**EN50549_1_OVERRIDES, "nominal_freq_hz": 50.0}
        with pytest.raises(ValueError, match="nominal_freq_hz"):
            dw.add_pv(pv_with({"grid_code": "en_50549_1", "overrides": overrides}))

    def test_grid_code_and_category_are_mutually_exclusive(self):
        dw = fifty_hz_dwelling()
        invalid: Any = {"category": "II", "grid_code": "custom"}
        with pytest.raises(ValueError, match="exactly one"):
            dw.add_pv(pv_with(invalid))

    def test_iec_61727_rejects_energy_storage(self):
        """IEC 61727 is a non-synchronous-generation profile: attaching it
        to the battery's energy-storage inverter fails closed."""
        dw = fifty_hz_dwelling()
        with pytest.raises(ValueError, match="iec_61727"):
            dw.add_battery(
                Battery(
                    "TestBattery",
                    capacity_j=36_000_000,
                    max_charge_w=5000,
                    max_discharge_w=5000,
                    der_1547={"grid_code": "iec_61727"},
                )
            )

    def test_battery_accepts_an_as_nzs_grid_code(self):
        dw = fifty_hz_dwelling()
        dw.add_battery(
            Battery(
                "TestBattery",
                capacity_j=36_000_000,
                max_charge_w=5000,
                max_discharge_w=5000,
                der_1547={"grid_code": "as_nzs_4777_2_2020_a2_region_a"},
            )
        )
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestBattery")
        assert tel["der1547_tripped"][idx] == 0.0

    def test_ev_constructor_parses_the_grid_code_settings(self):
        """The Python ``EV(...)`` constructor validates the ``der_1547`` dict
        at construction time (rejecting unknown grid codes) without attaching
        the EV to a dwelling. Python ``EV(...)`` does not expose
        ``v2g_enabled`` or ``v2l_enabled``; dwelling-level export enablement
        goes through the config override map and is exercised end to end in
        ``TestDwellingVoltageResponse`` and the Rust DER tests."""
        ev = EV(
            "TestEV",
            capacity_j=270_000_000,
            max_charging_power_w=11500,
            der_1547={"grid_code": "as_nzs_4777_2_2020_a2_region_a"},
        )
        assert ev.name == "TestEV"
        invalid: Any = {"grid_code": "not_a_grid_code"}
        with pytest.raises(ValueError, match="not_a_grid_code"):
            EV("BadEV", capacity_j=270_000_000, der_1547=invalid)

    def test_unconfigured_50hz_pv_rides_the_excursion(self):
        """An unconfigured DER on a 50 Hz service keeps the pre-1547
        contract at a frequency outside the 50 Hz watch band (48.0 Hz);
        the band itself is pinned by the Rust excursion-detector and
        end-to-end tests."""
        dw = fifty_hz_dwelling()
        dw.add_pv(PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0))
        dw.set_frequency(48.0)
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("TestPV")
        assert tel["der1547_tripped"][idx] == 0.0, (
            "unconfigured: the inverter rides the 50 Hz excursion"
        )


# A July midday start: the added array sees real Denver sun, so the PV
# inverter is delivering active power the voltage response shapes.
SUNNY_START = "2019-07-15T12:00:00"

# The Cat B Volt-VAR request at 1.05 pu is 0.22 of the apparent rating,
# absorbing (IEEE 1547-2018 Table 8, injection-positive).
VOLT_VAR_Q_AT_105_PU = 0.22


def sunny_pv(**kwargs: Any) -> PV:
    return PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0, **kwargs)


def equipment_telemetry(dw, name: str) -> dict[str, Any]:
    """The named equipment's own telemetry after the latest step."""
    for eq in dw.equipment():
        if eq.name == name:
            return eq.telemetry()
    raise KeyError(name)


class TestPvVoltageResponse:
    """The autonomous IEEE 1547-2018 voltage response on the PV inverter: the
    Volt-VAR droop a ``volt_var`` block configures, the internal channel that
    reports its request, and the release that hands reactive control back to
    it."""

    def test_volt_var_absorbs_vars_on_an_over_voltage(self):
        """The Category B curve asks the oversized inverter to absorb
        0.22 of its apparent rating at 1.05 pu. The request reads back both on
        the bus reactive power (positive = absorbing) and on the internal
        per-unit channel."""
        dw = make_dwelling(duration_s=600, time_res_s=60, start_time=SUNNY_START)
        settings: Der1547Settings = {
            "category": "III",
            "volt_var": {},
            "volt_watt": {},
            "priority": "Var",
        }
        dw.add_pv(
            sunny_pv(
                inverter_capacity_w=5000,
                inverter_capacity_va=5550,
                der_1547=settings,
            )
        )
        dw.set_grid_voltage(1.05)
        dw.step()

        tel = equipment_telemetry(dw, "TestPV")
        assert tel["ac_power_kw"] > 0.0, "the array generates at noon"
        expected_var = VOLT_VAR_Q_AT_105_PU * 5550
        assert math.isclose(tel["reactive_power_kvar"], expected_var, rel_tol=1e-6), (
            "the over-voltage must absorb 0.22 of the apparent rating: "
            f"expected {expected_var} var, got {tel['reactive_power_kvar']}"
        )
        assert math.isclose(tel["der1547_vv_q_pu"], -VOLT_VAR_Q_AT_105_PU, rel_tol=1e-6), (
            "the request channel is injection-positive: an absorption is negative, "
            f"got {tel['der1547_vv_q_pu']}"
        )
        assert tel["q_source"] == 4.0, "the autonomous response is the volt_var source"

    def test_a_release_returns_to_the_autonomous_curve(self):
        """An external reactive setpoint replaces the curve; the
        ``ReactiveModeRelease`` signal hands control back to it."""
        from hares import ControlSignal

        dw = make_dwelling(duration_s=600, time_res_s=60, start_time=SUNNY_START)
        dw.add_pv(
            sunny_pv(
                inverter_capacity_w=5000,
                inverter_capacity_va=5550,
                der_1547={"category": "III", "volt_var": {}},
            )
        )
        dw.set_grid_voltage(1.05)
        dw.apply_control("TestPV", ControlSignal.reactive_setpoint(var=600.0))
        dw.step()
        tel = equipment_telemetry(dw, "TestPV")
        assert math.isclose(tel["reactive_power_kvar"], 600.0, rel_tol=1e-6), (
            f"the external setpoint governs, got {tel['reactive_power_kvar']}"
        )

        dw.apply_control("TestPV", ControlSignal.reactive_mode_release())
        dw.step()
        tel = equipment_telemetry(dw, "TestPV")
        expected_var = VOLT_VAR_Q_AT_105_PU * 5550
        assert math.isclose(tel["reactive_power_kvar"], expected_var, rel_tol=1e-6), (
            "the release must hand reactive control back to the curve: "
            f"expected {expected_var} var, got {tel['reactive_power_kvar']}"
        )

    def test_a_va_rating_reaches_the_configured_pv(self):
        """``inverter_capacity_va`` is the apparent-power rating: it reads back
        from the constructed PV and reaches the configured equipment."""
        pv = sunny_pv(inverter_capacity_w=5000, inverter_capacity_va=5550)
        assert pv.inverter_capacity_va == 5550
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.add_pv(pv)
        dw.step()

    def test_a_va_rating_below_the_active_rating_is_rejected(self):
        """A VA rating below the active-power rating cannot describe an
        inverter, so the boundary rejects it instead of clamping."""
        dw = make_dwelling(duration_s=300, time_res_s=60)
        with pytest.raises(ValueError, match="inverter_capacity_va"):
            dw.add_pv(sunny_pv(inverter_capacity_w=5000, inverter_capacity_va=4000))


# ---------------------------------------------------------------------------
# Multi-DER assembled voltage response, overrides, release and priority
# ---------------------------------------------------------------------------

# The Cat B Volt-VAR request at 1.08 pu is 0.44 of the apparent rating,
# absorbing (IEEE 1547-2018 Table 8, injection-positive); Volt-Watt caps
# active power at 0.5 of the active-power rating (Table 10).
VOLT_VAR_Q_AT_108_PU = 0.44
VOLT_WATT_LIMIT_AT_108_PU = 0.5

DER_VOLTAGE_SETTINGS: Der1547Settings = {
    "category": "III",
    "volt_var": {"open_loop_response_time_s": 0.0},
    "volt_watt": {"open_loop_response_time_s": 0.0},
}


def _hpxml_with_ev(tmp_path) -> str:
    """The base HPXML with one Level 2 EV charger and a 75 kWh vehicle."""
    with open(HPXML) as base:
        xml = base.read().replace(
            "</Systems>",
            "<Vehicles><Vehicle><SystemIdentifier id='ev1-vehicle'/>"
            "<VehicleType><BatteryElectricVehicle><Battery><NominalCapacity>"
            "<Units>kWh</Units><Value>75</Value></NominalCapacity></Battery>"
            "<ConnectedCharger idref='ev1'/></BatteryElectricVehicle></VehicleType>"
            "</Vehicle></Vehicles><ElectricVehicleChargers><ElectricVehicleCharger>"
            "<SystemIdentifier id='ev1'/><ChargingLevel>2</ChargingLevel>"
            "<ChargingPower>11500</ChargingPower></ElectricVehicleCharger>"
            "</ElectricVehicleChargers></Systems>",
        )
    path = tmp_path / "with_ev.xml"
    path.write_text(xml)
    return str(path)


def _multi_der_dwelling(tmp_path):
    """PV, Battery and EV each configured with IEEE 1547-2018 Cat B
    Volt-VAR and Volt-Watt through the real Python constructors and HPXML
    override boundary."""
    from hares import Dwelling

    dw = Dwelling.from_hpxml(
        _hpxml_with_ev(tmp_path),
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            start_time=SUNNY_START,
            duration=7200,
            time_res=900,
            master_seed=0,
            reports=reports_for(0),
            metrics=True,
        ),
        overrides={
            "EV": {
                "v2g_enabled": True,
                "v2g_max_discharge_w": 5000.0,
                "v2l_enabled": True,
                "v2l_max_discharge_w": 5000.0,
                "charger_capacity_va": 6500.0,
                "driver_mode": "Manual",
                "der_1547": DER_VOLTAGE_SETTINGS,
            }
        },
    )
    dw.add_pv(
        sunny_pv(
            inverter_capacity_w=5000,
            inverter_capacity_va=5550,
            der_1547=DER_VOLTAGE_SETTINGS,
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
            der_1547=DER_VOLTAGE_SETTINGS,
        )
    )
    dw.initialize()
    return dw


class TestMultiDerVoltageResponse:
    """The assembled PV, Battery and EV system under the Python API:
    autonomous Volt-VAR/Volt-Watt, external reactive overrides, direct and
    ActionPlan release, and runtime inverter priority."""

    def test_voltage_excursion_drives_all_three_der_classes(self, tmp_path):
        dw = _multi_der_dwelling(tmp_path)
        capacities = {"TestPV": 5550.0, "TestBattery": 7000.0, "EV": 6500.0}
        dw.set_grid_voltage(1.08)
        dw.apply_control(
            "TestBattery", ControlSignal.power_setpoint(active_power_w=-3000.0)
        )
        dw.apply_control("EV", ControlSignal.power_setpoint(active_power_w=-3000.0))
        dw.step()

        for name, capacity_va in capacities.items():
            tel = equipment_telemetry(dw, name)
            assert tel["q_source"] == 4.0, f"{name}: autonomous Volt-VAR governs"
            assert tel["der1547_vw_limit_pu"] == pytest.approx(
                VOLT_WATT_LIMIT_AT_108_PU
            ), f"{name}: Volt-Watt resolves the 1.08 pu ceiling"
            assert tel["der1547_vv_q_pu"] == pytest.approx(-VOLT_VAR_Q_AT_108_PU), (
                f"{name}: the injection-positive request absorbs vars"
            )
            expected_var = VOLT_VAR_Q_AT_108_PU * capacity_va
            assert tel["reactive_power_kvar"] == pytest.approx(
                expected_var, rel=1e-6
            ), f"{name}: delivered reactive power is 0.44 of the apparent rating"

        for name in capacities:
            dw.apply_control(name, ControlSignal.reactive_setpoint(var=1000.0))
        dw.step()
        for name in capacities:
            tel = equipment_telemetry(dw, name)
            assert tel["q_source"] == 1.0, f"{name}: external Q outranks the curve"
            assert tel["reactive_power_kvar"] == pytest.approx(1000.0, rel=1e-6)
            assert tel["der1547_vw_limit_pu"] == pytest.approx(
                VOLT_WATT_LIMIT_AT_108_PU
            ), f"{name}: Volt-Watt stays active during external Q"

        for name in capacities:
            dw.apply_control(
                name, ControlSignal.power_factor_setpoint(0.8)
            )
        dw.step()
        for name in capacities:
            tel = equipment_telemetry(dw, name)
            assert tel["q_source"] == 2.0, f"{name}: explicit power factor governs"
            assert tel["reactive_power_kvar"] < 0.0, (
                f"{name}: an exporting inverter at 0.8 pf supplies vars"
            )
            assert tel["der1547_vw_limit_pu"] == pytest.approx(
                VOLT_WATT_LIMIT_AT_108_PU
            ), f"{name}: Volt-Watt stays active during the power factor"

        for name in capacities:
            dw.apply_control(name, ControlSignal.reactive_mode_release())
        dw.step()
        for name, capacity_va in capacities.items():
            tel = equipment_telemetry(dw, name)
            assert tel["q_source"] == 4.0, f"{name}: release returns to Volt-VAR"
            assert tel["reactive_power_kvar"] == pytest.approx(
                VOLT_VAR_Q_AT_108_PU * capacity_va, rel=1e-6
            )

    def test_update_der_refreshes_the_ev_rating_and_profile(self, tmp_path):
        """The unified Python mutation and read-back reach the EV's
        charger rating and energy-storage grid-code metadata."""
        dw = _multi_der_dwelling(tmp_path)
        initial = equipment_telemetry(dw, "EV")
        assert initial["soc"] >= 0.0
        initial_entry = next(
            entry
            for entry in dw.resolved_model()["equipment"]
            if entry["name"] == "EV"
        )
        assert initial_entry["inverter_capacity_va"] == 6500.0
        assert initial_entry["der_1547"]["technology"] == "energy_storage"

        changed = dw.update_der(
            "EV",
            inverter_capacity_va=7000.0,
            der_1547={"category": "III", "volt_var": {}},
        )

        assert changed is True
        updated = next(
            entry
            for entry in dw.resolved_model()["equipment"]
            if entry["name"] == "EV"
        )
        assert updated["inverter_capacity_va"] == 7000.0
        assert updated["der_1547"]["technology"] == "energy_storage"
        assert updated["der_1547"]["volt_var"] is not None
        assert updated["der_1547"]["volt_watt"] is None
        assert equipment_telemetry(dw, "EV")["soc"] == initial["soc"]

    def test_action_plan_release_column_returns_pv_to_the_curve(self, tmp_path):
        dw = _multi_der_dwelling(tmp_path)
        dw.set_grid_voltage(1.08)
        plan = ActionPlan(
            [("TestPV", "var"), ("TestPV", "release")],
            {"TestPV": "ReactiveSetpoint"},
            [(-6000.0, 6000.0), (0.0, 1.0)],
        )
        obs_plan = dw.observation_plan(["total_power_w"])
        buffer = array("d", [0.0])

        rows = batch_step_with_plan(
            [dw], array("d", [1200.0, 0.0]), [obs_plan], plan, buffer
        )
        assert rows[0]["terminated"] is False
        assert rows[0]["info"]["warning_count"] == 0
        tel = equipment_telemetry(dw, "TestPV")
        assert tel["q_source"] == 1.0
        assert tel["reactive_power_kvar"] == pytest.approx(1200.0, rel=1e-6)

        rows = batch_step_with_plan(
            [dw], array("d", [1200.0, 1.0]), [obs_plan], plan, buffer
        )
        assert rows[0]["terminated"] is False
        assert rows[0]["info"]["warning_count"] == 0
        tel = equipment_telemetry(dw, "TestPV")
        assert tel["q_source"] == 4.0, "release == 1 emits ReactiveModeRelease"
        assert tel["reactive_power_kvar"] == pytest.approx(
            VOLT_VAR_Q_AT_108_PU * 5550.0, rel=1e-6
        )

    def test_inverter_priority_mode_switches_which_component_yields(self):
        dw = make_dwelling(
            duration_s=3600, time_res_s=60, start_time=SUNNY_START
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
                    "volt_var": {"open_loop_response_time_s": 0.0},
                    "priority": "Var",
                },
            )
        )
        dw.set_grid_voltage(1.0)
        dw.apply_control(
            "TestBattery", ControlSignal.power_setpoint(active_power_w=-4000.0)
        )
        dw.apply_control(
            "TestBattery", ControlSignal.reactive_setpoint(var=6500.0)
        )
        dw.apply_control(
            "TestBattery",
            ControlSignal.inverter_priority_mode(InverterPriority.Watt),
        )
        dw.step()
        tel = equipment_telemetry(dw, "TestBattery")
        assert abs(tel["active_power_kw"]) == pytest.approx(4000.0, abs=10.0), (
            "Watt priority holds the requested export"
        )
        watt_headroom = math.sqrt(7000.0**2 - 4000.0**2)
        assert abs(tel["reactive_power_kvar"]) == pytest.approx(
            watt_headroom, abs=5.0
        ), "Watt priority clips Q to the VA-circle headroom"

        dw.apply_control(
            "TestBattery",
            ControlSignal.inverter_priority_mode(InverterPriority.Var),
        )
        dw.step()
        tel = equipment_telemetry(dw, "TestBattery")
        assert abs(tel["reactive_power_kvar"]) == pytest.approx(6500.0, rel=1e-6), (
            "Var priority holds the reactive request"
        )
        var_headroom = math.sqrt(7000.0**2 - 6500.0**2)
        assert abs(tel["active_power_kw"]) <= var_headroom + 10.0
        assert abs(tel["active_power_kw"]) < 3000.0, (
            "Var priority yields active power to the reactive request"
        )

    def test_hybrid_inverter_volt_var_override_and_release(self):
        dw = make_dwelling(
            duration_s=3600, time_res_s=900, start_time=SUNNY_START
        )
        dw.add_battery(
            Battery(
                "Hybrid",
                capacity_j=48_600_000,
                max_charge_w=5000,
                max_discharge_w=5000,
                inverter_ac_limit_w=5000,
                inverter_capacity_va=7000,
                dc_pv={
                    "capacity_w": 6000,
                    "tilt_deg": 20.0,
                    "azimuth_deg": 180.0,
                },
                bms_mode="Manual",
                der_1547={
                    "category": "III",
                    "volt_var": {"open_loop_response_time_s": 0.0},
                    "volt_watt": {"open_loop_response_time_s": 0.0},
                    "priority": "Var",
                },
            )
        )
        dw.set_grid_voltage(1.08)
        dw.step()
        tel = equipment_telemetry(dw, "Hybrid")
        assert tel["q_source"] == 4.0
        assert tel["der1547_vw_limit_pu"] == pytest.approx(
            VOLT_WATT_LIMIT_AT_108_PU
        )
        assert tel["reactive_power_kvar"] == pytest.approx(
            VOLT_VAR_Q_AT_108_PU * 7000.0, rel=1e-6
        )

        dw.apply_control("Hybrid", ControlSignal.reactive_setpoint(var=800.0))
        dw.step()
        tel = equipment_telemetry(dw, "Hybrid")
        assert tel["q_source"] == 1.0
        assert tel["reactive_power_kvar"] == pytest.approx(800.0, rel=1e-6)

        dw.apply_control("Hybrid", ControlSignal.reactive_mode_release())
        dw.step()
        tel = equipment_telemetry(dw, "Hybrid")
        assert tel["q_source"] == 4.0
        assert tel["reactive_power_kvar"] == pytest.approx(
            VOLT_VAR_Q_AT_108_PU * 7000.0, rel=1e-6
        )
