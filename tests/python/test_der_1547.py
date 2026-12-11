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

from typing import Any

import pytest
from conftest import make_dwelling, reports_for

from hares import (
    EV,
    PV,
    Battery,
    GridServiceConfig,
    SimulationConfig,
)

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
        """The EV constructor routes ``der_1547`` through the typed settings
        parser; the EV's export function is enabled at the dwelling level,
        so the grid code's resolution is covered by the Rust end-to-end
        test that builds a V2G-capable EV."""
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
