"""Integration tests for PyDwelling lifecycle and GIL safety.

Exercises the full dwelling lifecycle: construction → configuration → control
injection → stepping → metrics extraction → checkpoint/restore. Also includes
GIL safety stress tests for batch_step.
"""

import hashlib
import math
import threading
from array import array
from datetime import datetime
from pathlib import Path
from typing import Literal

import polars as pl
import pytest
from conftest import (
    DENVER_ISA_PRESSURE_KPA,
    HARES_DEFAULTS,
    RESSTOCK_HOME,
    RESSTOCK_SCHEDULE,
    RESSTOCK_WEATHER,
    ROOT,
    as_float,
    make_dwelling,
    make_resstock_dwelling,
)

from hares import NaturalVentilationConfig, NaturalVentilationSchedule


def _init_dwelling(**kw):
    dw = make_dwelling(**kw)
    dw.initialize()
    return dw


def _equipment_telemetry(dw, name: str) -> dict:
    """The named equipment's telemetry after the latest step."""
    for equipment in dw.equipment():
        if equipment.name == name:
            return equipment.telemetry()
    raise AssertionError(f"equipment {name!r} not found")


# EV telemetry connection-state codes (crates/hares-equipment/src/ev/telemetry.rs).
_CONNECTION_HOME = 0.0
_CONNECTION_AWAY = 1.0
_CONNECTION_DISCONNECTED = 2.0


def _manual_ev_48h_dwelling():
    """A 48-hour (192 x 900 s) dwelling with warmup disabled.

    The manual-EV suites step a full two days across the Day 1 and Day 2
    08:00/18:00 boundaries the built-in driver would use, so the run must
    not warm up (``warmup=None``)."""
    from hares import SimulationConfig

    return make_dwelling(
        sim_config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=48 * 3600,
            time_res=900,
            master_seed=0,
            warmup=None,
        )
    )


@pytest.fixture(scope="module")
def initialized_dwelling():
    """Single initialized dwelling shared across read-only test classes."""
    return _init_dwelling()


# ---------------------------------------------------------------------------
# Construction round-trip
# ---------------------------------------------------------------------------


class TestConstructionRoundTrip:
    def test_from_hpxml_returns_config(self, initialized_dwelling):
        dw = initialized_dwelling
        cfg = dw.config()
        assert cfg.duration == 300
        assert cfg.time_res == 60
        assert cfg.master_seed == 0

    def test_overrides_none_builds_and_non_object_overrides_raise(self):
        """The overrides channel's Python contract: None is the idiomatic
        "not provided" (must build cleanly — a regression here rejected
        Python None as a misconfigured payload), and a non-object payload
        (a bare string) must fail loudly at the assembly boundary rather
        than silently no-op every override."""

        # None → no overrides → builds.
        dw = make_dwelling(overrides=None)
        assert dw is not None

        # A bare string payload → loud failure naming the overrides.
        with pytest.raises(Exception, match="(?i)override"):
            make_dwelling(overrides="ReproEV1")

    def test_non_finite_override_value_fails_loudly(self):
        """A NaN/±inf float VALUE inside an overrides object must fail
        loudly — never silently become the field's default. The boundary
        converter (`python_to_json_value`) routes non-finite floats through
        `serde_json::json!(f)`, which writes them as `null` (JSON cannot
        represent them); the null is then dropped as absent downstream, so
        the field's documented default applies with no error anywhere —
        the silent-substitution class the typed-config boundary rejects
        through the `from_typed` finite walk. `setpoint_c` is the
        discriminator: a finite out-of-range value (200.0) is rejected by
        the water heater's `check_range` validation, so the field is
        observably validated *when it arrives*; the non-finite value must
        meet the same loud fate instead of vanishing."""
        overrides_key = {"Electric Resistance Water Heater": {}}

        # Control 1: a valid override builds (the channel itself works).
        dw = make_dwelling(
            overrides={"Electric Resistance Water Heater": {"setpoint_c": 60.0}}
        )
        assert dw is not None

        # Control 2: a finite out-of-range value raises — the field is
        # validated when it arrives as a number.
        with pytest.raises(ValueError):
            make_dwelling(
                overrides={"Electric Resistance Water Heater": {"setpoint_c": 200.0}}
            )

        # The defect: non-finite values must raise like any other invalid
        # value, not be nulled into the field's default.
        for bad in (float("nan"), float("inf"), float("-inf")):
            overrides_key["Electric Resistance Water Heater"]["setpoint_c"] = bad
            with pytest.raises(ValueError):
                make_dwelling(overrides=overrides_key)


# ---------------------------------------------------------------------------
# Full simulation
# ---------------------------------------------------------------------------


class TestFullSimulation:
    def test_simulate_returns_nonempty_dataframe(self):
        duration_s = 300
        time_res_s = 60
        dw = _init_dwelling(duration_s=duration_s, time_res_s=time_res_s)
        df = dw.simulate().reports[0].table()
        assert isinstance(df, pl.DataFrame)
        expected_rows = duration_s // time_res_s
        assert df.height == expected_rows, (
            f"Expected {expected_rows} rows, got {df.height}"
        )
        assert "Total Electric Power (kW)" in df.columns
        total_power = df["Total Electric Power (kW)"]
        assert total_power.is_not_nan().all(), "Total electric power has NaN values"
        assert total_power.sum() > 0, (
            "January Denver heating case should have positive total electric power"
        )

    def test_simulate_expected_columns(self, tmp_path):
        dw = _init_dwelling(verbosity=3)
        df = dw.simulate().reports[0].table()
        cols = df.columns
        assert "Total Electric Power (kW)" in cols
        first_power = df["Total Electric Power (kW)"].to_list()[0]
        assert first_power is not None, "First power value should not be None"
        # verbosity >= 2: zone temperature columns with realistic values
        temp_cols = [c for c in cols if c.startswith("Temperature -")]
        assert len(temp_cols) > 0
        for tc in temp_cols:
            col = df[tc].drop_nulls()
            if col.len() > 0:
                assert as_float(col.min()) >= 10.0, (
                    f"{tc} has unrealistically low temp: {col.min()}"
                )
                assert as_float(col.max()) <= 30.0, (
                    f"{tc} has unrealistically high temp: {col.max()}"
                )
                break
        # verbosity >= 3: equipment mode columns
        mode_cols = [c for c in cols if c.endswith("Mode (-)")]
        assert len(mode_cols) > 0

    def test_verbosity_2_includes_outdoor_temp(self, tmp_path):
        dw = _init_dwelling(verbosity=2)
        df = dw.simulate().reports[0].table()
        assert "Outdoor Dry Bulb (C)" in df.columns
        col = df["Outdoor Dry Bulb (C)"]
        assert col.null_count() == 0
        assert as_float(col.min()) > -50.0
        assert as_float(col.max()) < 60.0

    def test_verbosity_1_includes_outdoor_temp(self, tmp_path):
        # Outdoor Dry Bulb (C) is a context column present at every verbosity level.
        dw = _init_dwelling(verbosity=1)
        df = dw.simulate().reports[0].table()
        assert "Outdoor Dry Bulb (C)" in df.columns


# ---------------------------------------------------------------------------
# Step-by-step
# ---------------------------------------------------------------------------


class TestStepByStep:
    def test_step_loop_returns_expected_keys(self):
        dw = _init_dwelling(duration_s=180, time_res_s=60)
        for _ in range(3):
            result = dw.step()
            assert "timestamp" in result
            assert isinstance(result["timestamp"], datetime)
            power_keys = [k for k in result if "net_electric_power" in k]
            assert len(power_keys) > 0
            temp_keys = [k for k in result if "Temperature" in k]
            assert len(temp_keys) > 0


# ---------------------------------------------------------------------------
# Control injection -- all ControlSignal variants
# ---------------------------------------------------------------------------


def _find_thermal_equipment(dw) -> str:
    from hares import ControlCapabilities

    descs = dw.equipment_descriptors()
    for d in descs:
        if ControlCapabilities.THERMAL_SETPOINT in d.control_capabilities:
            return d.name
    raise RuntimeError("No equipment with THERMAL_SETPOINT capability found")


class TestControlInjection:
    def test_thermal_setpoint_applied(self):
        from hares import ControlSignal

        # Run baseline (default setpoints) and capture final zone temperature
        dw_base = _init_dwelling(duration_s=600, time_res_s=60)
        baseline_result = dw_base.step()
        for _ in range(5):
            baseline_result = dw_base.step()
        temp_keys = [k for k in baseline_result if "Temperature" in k]
        assert len(temp_keys) > 0
        baseline_final_temp = baseline_result[temp_keys[0]]

        # Run with a heating setpoint well above default and capture final temperature.
        # January Denver: the zone starts around 20°C; setting heat_c=25 forces the
        # furnace to run harder, which raises the zone temp vs the baseline.
        dw_heat = _init_dwelling(duration_s=600, time_res_s=60)
        name_heat = _find_thermal_equipment(dw_heat)
        signal = ControlSignal.thermal_setpoint(heat_c=25.0, cool_c=30.0)
        dw_heat.apply_control(name_heat, signal)
        heated_result = dw_heat.step()
        for _ in range(5):
            heated_result = dw_heat.step()
        heated_final_temp = heated_result[temp_keys[0]]

        # Zone should be meaningfully warmer when heating setpoint is 25°C vs default
        assert heated_final_temp > baseline_final_temp, (
            f"Zone temp with heat_c=25 ({heated_final_temp:.2f}°C) should exceed "
            f"baseline ({baseline_final_temp:.2f}°C) in January Denver"
        )

    def test_soc_target_charges_battery(self):
        """Applying SOCTarget to a half-charged battery must increase its SOC.

        Uses a July start so the battery cell temperature is above the
        0°C charge lockout threshold (Li-ion safety: no charging below 0°C).
        """
        from hares import Battery, ControlSignal

        dw = _init_dwelling(
            duration_s=600, time_res_s=60, start_time="2019-07-01T12:00:00"
        )
        bat = Battery(
            "Bat", capacity_j=36000000, max_charge_w=5000, max_discharge_w=5000, initial_soc=0.3
        )
        dw.add_battery(bat)
        dw.apply_control("Bat", ControlSignal.soc_target(target=0.9))
        for _ in range(5):
            dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("Bat")
        soc = tel["soc"][idx]
        assert soc > 0.3, (
            f"Battery SOC should increase toward target 0.9, got {soc}. "
            f"If stuck at 0.3, check cell_temp vs min_charge_temp_c lockout."
        )
        power = tel["power_w"][idx]
        assert power > 0, f"Battery should be drawing power to charge, got {power}"

    def test_control_reflected_in_telemetry(self):
        from hares import ControlSignal

        heat_c = 21.0

        dw = _init_dwelling()
        name = _find_thermal_equipment(dw)
        signal = ControlSignal.thermal_setpoint(heat_c=heat_c, cool_c=25.0)
        dw.apply_control(name, signal)
        dw.step()
        t = dw.telemetry()

        equip = t.equipment()
        assert name in equip["names"]
        idx = equip["names"].index(name)
        assert math.isfinite(equip["power_w"][idx])

        zone = t.zone()
        # The furnace (heating-only) writes sp.heating_c into CoreOutput.setpoint_c
        # and reports Heating mode, which updates setpoint_heat_c in zone telemetry.
        # setpoint_cool_c is only populated for equipment in Cooling mode.
        assert any(
            abs(sp - heat_c) < 1e-9 for sp in zone["setpoint_heat_c"]
        ), f"Expected heating setpoint {heat_c} in zone telemetry, got {zone['setpoint_heat_c']}"

    def test_validate_control(self):
        from hares import ControlSignal

        dw = _init_dwelling()
        name = _find_thermal_equipment(dw)
        valid = ControlSignal.thermal_setpoint(heat_c=20.0, cool_c=24.0)
        assert dw.validate_control(name, valid) is True

        # Negative cases
        invalid = ControlSignal.soc_target(target=0.5)
        assert dw.validate_control(name, invalid) is False
        assert dw.validate_control("Nonexistent Equipment", valid) is False

    def test_all_control_signal_variants_construct(self):
        from hares import (
            ControlSignal,
            DRLevel,
            DutyCycleComponent,
            IdealCapacityMode,
            InverterPriority,
            OperatingMode,
        )

        signals = [
            ControlSignal.power_setpoint(active_power_w=1500.0),
            ControlSignal.power_setpoint(active_power_w=1500.0, reactive_power_var=0.5),
            ControlSignal.thermal_setpoint(heat_c=20.0, cool_c=24.0),
            ControlSignal.thermal_setpoint_delta(heating_delta_c=1.0),
            ControlSignal.ideal_capacity(5000.0),
            ControlSignal.load_fraction(0.75),
            ControlSignal.mode_override(OperatingMode.Heating),
            ControlSignal.mode_override_str("Cooling"),
            ControlSignal.mode_override_release(),
            ControlSignal.demand_response(DRLevel.High),
            ControlSignal.demand_response_str("Normal"),
            ControlSignal.soc_target(target=0.8, min=0.2, max=1.0),
            ControlSignal.humidity_setpoint(target_rh=50.0),
            ControlSignal.power_limit(max_power_w=5000.0),
            ControlSignal.duty_cycle(on_fraction=0.5, period_s=300.0),
            ControlSignal.duty_cycle(
                on_fraction=0.5, component=DutyCycleComponent.Compressor
            ),
            ControlSignal.grid_connect(connected=True),
            ControlSignal.self_consumption(enabled=True, solar_only_charging=False),
            ControlSignal.curtailment_percent(50.0),
            ControlSignal.reactive_setpoint(var=1.0),
            ControlSignal.power_factor_setpoint(0.95),
            ControlSignal.inverter_priority_mode(InverterPriority.Watt),
            ControlSignal.protocol_native(42, b"\x01\x02"),
            ControlSignal.ideal_capacity_mode_override(IdealCapacityMode.auto()),
        ]
        for sig in signals:
            d = sig.to_dict()
            assert "type" in d
            rt = ControlSignal.from_dict(d)
            assert rt.to_dict()["type"] == d["type"]


# ---------------------------------------------------------------------------
# Price signal and grid voltage
# ---------------------------------------------------------------------------


class TestPriceAndGridVoltage:
    def test_set_price_signal(self):
        dw = _init_dwelling()
        dw.set_price_signal({"electricity_price": 0.15})
        result = dw.step()
        assert "timestamp" in result

    def test_partial_price_update_preserves_the_other_fields(self):
        """The price update is a per-field set: a dict naming one field
        preserves the stored others. The red state at the parent replaced
        the stored signal whole, so an export-only update wiped the import
        price. The environment view's price fields are the consumers':
        the EV driver's V2G and price logic reads the export price from
        this same struct."""
        dw = _init_dwelling()
        dw.set_price_signal({"electricity_price": 0.2, "ghg_intensity": 0.3})
        dw.step()
        env = dw.latest_env()
        assert env["electricity_price"] == pytest.approx(0.2)
        assert env["ghg_intensity"] == pytest.approx(0.3)

        dw.set_price_signal({"export_price": 0.06})
        dw.step()
        env = dw.latest_env()
        assert env["export_price"] == pytest.approx(0.06)
        assert env["electricity_price"] == pytest.approx(0.2), (
            "the export-only update preserves the stored import price"
        )
        assert env["ghg_intensity"] == pytest.approx(0.3), (
            "the export-only update preserves the stored GHG intensity"
        )

    def test_unknown_price_key_is_refused(self):
        """A misspelled key is the silent-drop class: refused, naming it.
        The red state at the parent ignored every unknown key, so a
        typo'd ``ghg`` dropped the carbon intensity silently and a
        wrong-keyed dict stored an all-``None`` signal, clearing the
        active price."""
        dw = _init_dwelling()
        with pytest.raises(ValueError, match="ghg"):
            dw.set_price_signal({"electricity_price": 0.2, "ghg": 0.4})

    def test_empty_price_dict_is_refused(self):
        """A dict naming no field applies nothing; it is refused rather
        than recorded as a no-op application."""
        dw = _init_dwelling()
        with pytest.raises(ValueError, match="no price field"):
            dw.set_price_signal({})

    def test_record_script_lands_in_the_runs_provenance(self):
        """The scenario engine records its driver through the dwelling's
        own surface: the declared name and the SHA-256 digest over the
        script's content. The provenance getter renders the digest as the
        hex the setter accepts, so a run names its driver end to end."""
        dw = _init_dwelling()
        content = b"voltage_pu: 0.6 at t=900\n"
        digest = hashlib.sha256(content).hexdigest()
        dw.record_script("grid-event-study", digest)
        dw.step()
        result = dw.finish()
        assert result.provenance.script == {
            "name": "grid-event-study",
            "sha256": digest,
        }

    def test_record_script_refuses_a_malformed_digest(self):
        dw = _init_dwelling()
        with pytest.raises(ValueError, match="SHA-256 digest"):
            dw.record_script("grid-event-study", "not-a-digest")

    def test_set_grid_voltage(self):
        dw = _init_dwelling()
        dw.set_grid_voltage(1.05)
        result = dw.step()
        assert "timestamp" in result

    @pytest.mark.parametrize("value", [2.0, 0.49, 1.51, -0.1, float("nan"), float("inf")])
    def test_set_grid_voltage_refuses_out_of_band_values(self, value):
        """The boundary shares the engine's per-unit band: exactly 0.0 (an
        outage) or a finite value in [0.5, 1.5]."""
        dw = _init_dwelling()
        with pytest.raises(ValueError, match="grid voltage override"):
            dw.set_grid_voltage(value)


# ---------------------------------------------------------------------------
# Telemetry
# ---------------------------------------------------------------------------


class TestTelemetry:
    def test_telemetry_zone_and_equipment(self):
        dw = _init_dwelling()
        dw.step()
        t = dw.telemetry()

        zone = t.zone()
        assert isinstance(zone, dict)
        for key in ("temperature_c", "setpoint_heat_c", "setpoint_cool_c",
                     "outdoor_temp_c", "outdoor_humidity_ratio"):
            assert key in zone, f"Missing zone key: {key}"

        equip = t.equipment()
        assert isinstance(equip, dict)
        for key in ("names", "modes", "soc", "power_w"):
            assert key in equip, f"Missing equipment key: {key}"

        power = t.total_power_w
        assert isinstance(power, float)
        assert math.isfinite(power)


# ---------------------------------------------------------------------------
# Equipment descriptors
# ---------------------------------------------------------------------------


class TestEquipmentDescriptors:
    def test_equipment_descriptors_have_required_fields(self, initialized_dwelling):
        dw = initialized_dwelling
        descs = dw.equipment_descriptors()
        assert isinstance(descs, list)
        assert len(descs) > 0
        for d in descs:
            assert hasattr(d, "name")
            assert hasattr(d, "end_use")
            assert hasattr(d, "fuel_type")
            assert hasattr(d, "control_capabilities")


# ---------------------------------------------------------------------------
# Metrics
# ---------------------------------------------------------------------------


class TestMetrics:
    def test_metrics_after_simulate(self, tmp_path):
        # Use a 2-hour evening simulation in January -- zone will cool below
        # the thermostat turn-on threshold (19.2°C) forcing the gas furnace
        # to run. Midnight start was too warm from prior internal gains.
        dw = _init_dwelling(
            duration_s=7200,
            time_res_s=60,
            verbosity=1,
            start_time="2019-01-01T05:00:00",
        )
        result = dw.simulate()
        m = result.metrics
        assert m is not None
        assert m.total_energy_kwh is not None
        assert isinstance(m.total_energy_kwh.net_energy_kwh, float)
        assert m.total_energy_kwh.net_energy_kwh > 0, (
            "January Denver simulation must have positive net energy"
        )
        # Check that at least one equipment has nonzero energy
        per_use = m.total_energy_kwh.per_end_use
        assert any(v > 0 for v in per_use.values()), (
            f"At least one equipment should consume energy; got {per_use}"
        )
        assert m.peak_power_kw is not None
        assert m.peak_power_kw.rolling_15min_kw > 0, "Peak power must be positive"


# ---------------------------------------------------------------------------
# Checkpoint save/restore
# ---------------------------------------------------------------------------


class TestCheckpoint:
    def test_save_and_load_state(self):
        dw = _init_dwelling(duration_s=600, time_res_s=60)
        dw.step()
        dw.step()

        state = dw.save_state()
        assert isinstance(state, bytes)
        assert len(state) > 0

        # Step a few more times to change state
        dw.step()

        # Restore
        dw.load_state(state)

        # Next step after restore should succeed
        result = dw.step()
        assert "timestamp" in result


# ---------------------------------------------------------------------------
# Site-resolved barometric pressure
# ---------------------------------------------------------------------------


class TestResStockSitePressure:
    """A ResStock CSV dwelling (weather with no pressure column) evaluates
    at the ISA pressure of its resolved site elevation: before stepping,
    after stepping, and across a checkpoint restore."""

    def _config(self):
        from hares import SimulationConfig

        return SimulationConfig(
            start_time="2018-01-01T00:00:00-08:00",
            duration=24 * 3600,
            time_res=900,
        )

    def _dwelling(self):
        return make_resstock_dwelling(self._config())

    def test_latest_env_pressure_is_resolved_isa_before_and_after_stepping(self):
        dw = self._dwelling()
        assert dw.latest_env()["pressure_kpa"] == DENVER_ISA_PRESSURE_KPA, (
            "the environment carries the resolved site's ISA pressure from "
            "construction on"
        )

        dw.initialize()
        assert dw.latest_env()["pressure_kpa"] == DENVER_ISA_PRESSURE_KPA

        for _ in range(4):
            dw.step()
        assert dw.latest_env()["pressure_kpa"] == DENVER_ISA_PRESSURE_KPA, (
            "the run keeps evaluating the CSV weather at the resolved site's ISA pressure"
        )

    def test_checkpoint_restore_preserves_resolved_pressure(self):
        dw = self._dwelling()
        dw.initialize()
        for _ in range(8):
            dw.step()
        state = bytes(dw.save_state())
        interrupted = dw.latest_env()

        resumed = self._dwelling()
        resumed.load_state(state)
        assert resumed.latest_env()["pressure_kpa"] == DENVER_ISA_PRESSURE_KPA
        assert (
            resumed.latest_env()["outdoor_humidity_ratio"]
            == interrupted["outdoor_humidity_ratio"]
        ), "the restore resumes at the interrupted run's own environment"

    def test_from_hpxml_rejects_out_of_range_site_elevation(self, tmp_path):
        from hares import Dwelling

        hpxml = tmp_path / "home.xml"
        contents = Path(RESSTOCK_HOME).read_text(encoding="utf-8")
        hpxml.write_text(
            contents.replace(
                "<Elevation>26.2</Elevation>",
                "<Elevation units=\"m\">9000.1</Elevation>",
                1,
            ),
            encoding="utf-8",
        )

        with pytest.raises(ValueError, match="Building/Site/Elevation") as exc_info:
            Dwelling.from_hpxml(
                str(hpxml),
                RESSTOCK_SCHEDULE,
                RESSTOCK_WEATHER,
                config=self._config(),
                bldg_id=176227,
            )
        message = str(exc_info.value)
        assert "9000.1" in message
        assert "[-500, 9000] m" in message


# ---------------------------------------------------------------------------
# Deterministic replay via reset_with_seed
# ---------------------------------------------------------------------------


class TestDeterministicReplay:
    def test_reset_with_seed_produces_identical_output(self):
        dw = _init_dwelling(duration_s=300, time_res_s=60)

        dw.reset_with_seed(42)
        r1 = dw.step()

        dw.reset_with_seed(42)
        r2 = dw.step()

        assert r1["timestamp"] == r2["timestamp"]
        p1 = [v for k, v in r1.items() if "net_electric_power" in k]
        p2 = [v for k, v in r2.items() if "net_electric_power" in k]
        assert p1 == p2


# ---------------------------------------------------------------------------
# Timesteps iterator
# ---------------------------------------------------------------------------


class TestTimesteps:
    def test_timesteps_iterator(self):
        dw = _init_dwelling(duration_s=300, time_res_s=60)
        steps = list(dw.timesteps())
        assert len(steps) == 5  # 300 / 60

    def test_timesteps_monotonic(self):
        dw = _init_dwelling(duration_s=600, time_res_s=60)
        steps = list(dw.timesteps())
        for i in range(1, len(steps)):
            assert steps[i] > steps[i - 1], f"Timestamps not monotonic at index {i}"


# ---------------------------------------------------------------------------
# GIL safety stress test -- batch_step
# ---------------------------------------------------------------------------


class TestBatchStep:
    def test_batch_step_basic(self):
        from hares import batch_step

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        plan = dw.observation_plan(["total_power_w"])
        buf = array("d", bytes(8))
        results = batch_step([dw], None, [plan], [], {}, [], buf, True)
        assert isinstance(results, list)
        assert len(results) == 1
        r = results[0]
        assert "step" in r
        assert "terminated" in r
        assert "truncated" in r
        assert "info" in r

    def test_batch_step_concurrent_stress(self):
        """Verify no segfault or deadlock under concurrent batch_step calls."""
        from hares import batch_step

        n_dwellings = 4
        dwellings = [
            _init_dwelling(duration_s=600, time_res_s=60, seed=i)
            for i in range(n_dwellings)
        ]

        errors = []

        def worker(dw_list):
            try:
                plans = [d.observation_plan(["total_power_w"]) for d in dw_list]
                buf = array("d", bytes(8 * len(dw_list)))
                for _ in range(5):
                    results = batch_step(
                        dw_list,
                        None,
                        plans,
                        [],
                        {},
                        [],
                        buf,
                    )
                    for r in results:
                        assert isinstance(r, dict)
            except Exception as e:
                errors.append(e)

        # Split dwellings into two groups and step concurrently
        threads = [
            threading.Thread(target=worker, args=(dwellings[:2],)),
            threading.Thread(target=worker, args=(dwellings[2:],)),
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=30)
            assert not t.is_alive(), "Thread deadlocked"

        assert len(errors) == 0, f"Errors in threads: {errors}"

    def test_batch_step_empty_dwellings(self):
        """batch_step with empty dwellings list returns empty results."""
        from hares import batch_step

        results = batch_step([], None, [], [], {}, [], array("d"))
        assert isinstance(results, list)
        assert len(results) == 0

    def test_batch_step_8_dwellings_4_threads(self):
        """Stress test with 8 dwellings across 4 threads."""
        from hares import batch_step

        dwellings = [
            _init_dwelling(duration_s=600, time_res_s=60, seed=i)
            for i in range(8)
        ]

        errors = []

        def worker(dw_list):
            try:
                plans = [d.observation_plan(["total_power_w"]) for d in dw_list]
                buf = array("d", bytes(8 * len(dw_list)))
                for _ in range(3):
                    results = batch_step(
                        dw_list,
                        None,
                        plans,
                        [],
                        {},
                        [],
                        buf,
                    )
                    assert len(results) == len(dw_list)
                    for r in results:
                        assert isinstance(r, dict)
            except Exception as e:
                errors.append(e)

        groups = [dwellings[i : i + 2] for i in range(0, 8, 2)]
        threads = [threading.Thread(target=worker, args=(g,)) for g in groups]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=30)
            assert not t.is_alive(), "Thread deadlocked"

        assert len(errors) == 0, f"Errors in threads: {errors}"


# ---------------------------------------------------------------------------
# Solar override lifecycle
# ---------------------------------------------------------------------------


class TestSolarOverride:
    def test_solar_override_lifecycle(self):
        from hares import PV

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        dw.add_pv(PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0))

        surface_ids = dw.surface_ids()
        assert isinstance(surface_ids, list)

        # Step once without override
        dw.step()
        assert not dw.has_solar_override()

        # Build synthetic POA data as a dict keyed by surface ID
        # Requires keys: direct, diffuse, reflected, aoi per surface
        n_steps = 9  # remaining steps
        poa_data = {
            sid: {
                "direct": [400.0] * n_steps,
                "diffuse": [80.0] * n_steps,
                "reflected": [20.0] * n_steps,
                "aoi": [0.5] * n_steps,
            }
            for sid in surface_ids
        }
        dw.set_solar_override(poa_data)
        assert dw.has_solar_override()

        dw.step()

        dw.clear_solar_override()
        assert not dw.has_solar_override()

        dw.step()


# ---------------------------------------------------------------------------
# Active PV optics, part-load inverter, export cap and bifacial rear
# ---------------------------------------------------------------------------


class TestPvActiveOptics:
    """The active PV optics, part-load inverter, export cap and bifacial rear
    irradiance reach the step pipeline through the Python `add_pv` path."""

    @staticmethod
    def _telemetry(dw, name):
        for equipment in dw.equipment():
            if equipment.name == name:
                return equipment.telemetry()
        raise AssertionError(f"{name} not found in {dw.equipment_names()}")

    @staticmethod
    def _override(dw, per_surface):
        import numpy as np

        data = {}
        for sid in dw.surface_ids():
            direct, diffuse, reflected, aoi = per_surface.get(
                int(sid), (0.0, 0.0, 0.0, 0.0)
            )
            data[int(sid)] = {
                "direct": np.array([direct]),
                "diffuse": np.array([diffuse]),
                "reflected": np.array([reflected]),
                "aoi": np.array([aoi]),
            }
        return data

    def test_opposite_surface_registers_the_rear_plane_and_publishes_it(self):
        from hares import PV

        dw = _init_dwelling(duration_s=3600, time_res_s=3600)
        envelope = set(dw.surface_ids())
        dw.add_pv(PV("PV Mono", capacity_w=5000, tilt=30.0, azimuth=180.0))
        front_ids = [sid for sid in dw.surface_ids() if sid not in envelope]
        assert len(front_ids) == 1, f"expected one front surface, got {front_ids}"
        front = front_ids[0]
        dw.add_pv(
            PV(
                "PV Bifacial",
                capacity_w=5000,
                tilt=30.0,
                azimuth=180.0,
                bifacial={"model": "opposite_surface", "bifaciality_factor": 0.8},
            )
        )
        rear_ids = [sid for sid in dw.surface_ids() if sid not in envelope and sid != front]
        assert len(rear_ids) == 1, f"expected one rear surface, got {rear_ids}"
        rear = rear_ids[0]
        assert rear != front

        dw.set_solar_override(
            self._override(
                dw,
                {front: (600.0, 100.0, 50.0, 0.0), rear: (200.0, 40.0, 10.0, 0.0)},
            )
        )
        dw.step()

        mono = self._telemetry(dw, "PV Mono")
        bifacial = self._telemetry(dw, "PV Bifacial")
        # The monofacial array reads the front plane only.
        assert mono["irradiance_w_m2"] == pytest.approx(750.0)
        assert "rear_irradiance_w_m2" not in mono
        # The bifacial rear plane is the registered opposite surface, and the
        # electrical plane couples it through the bifaciality factor.
        assert bifacial["rear_irradiance_w_m2"] == pytest.approx(250.0)
        assert bifacial["irradiance_w_m2"] == pytest.approx(950.0)

    def test_incidence_angle_modifier_attenuates_and_publishes_iam_factor(self):
        from hares import PV

        dw = _init_dwelling(duration_s=3600, time_res_s=3600)
        envelope = set(dw.surface_ids())
        dw.add_pv(PV("PV Plain", capacity_w=5000, tilt=30.0, azimuth=180.0))
        dw.add_pv(
            PV(
                "PV Iam",
                capacity_w=5000,
                tilt=30.0,
                azimuth=180.0,
                iam={"model": "martin_ruiz"},
            )
        )
        front_ids = [sid for sid in dw.surface_ids() if sid not in envelope]
        assert len(front_ids) == 1, f"expected one front surface, got {front_ids}"
        front = front_ids[0]
        dw.set_solar_override(self._override(dw, {front: (800.0, 100.0, 20.0, 1.0)}))
        dw.step()

        plain = self._telemetry(dw, "PV Plain")
        iam = self._telemetry(dw, "PV Iam")
        assert plain["irradiance_w_m2"] == pytest.approx(920.0)
        assert "iam_factor" not in plain
        assert 0.0 < iam["iam_factor"] < 1.0
        assert iam["irradiance_w_m2"] == pytest.approx(920.0 * iam["iam_factor"])
        assert iam["ac_power_kw"] < plain["ac_power_kw"]

    def test_ground_view_factor_harvests_rear_irradiance_from_the_weather(self):
        from hares import PV

        dw = _init_dwelling(
            duration_s=3600, time_res_s=3600, start_time="2019-07-15T12:00:00"
        )
        envelope = set(dw.surface_ids())
        dw.add_pv(
            PV(
                "PV Ground",
                capacity_w=5000,
                tilt=30.0,
                azimuth=180.0,
                bifacial={
                    "model": "ground_view_factor",
                    "bifaciality_factor": 0.8,
                    "ground_clearance_m": 1.0,
                },
            )
        )
        # GroundViewFactor reads horizontal weather, so it registers no extra
        # Perez surface.
        assert len(set(dw.surface_ids()) - envelope) == 1
        dw.step()

        ground = self._telemetry(dw, "PV Ground")
        assert ground["rear_irradiance_w_m2"] > 0.0
        assert ground["irradiance_w_m2"] > 0.0

    def test_part_load_inverter_reports_the_realised_efficiency(self):
        from hares import PV

        dw = _init_dwelling(duration_s=3600, time_res_s=3600)
        envelope = set(dw.surface_ids())
        dw.add_pv(
            PV(
                "PV Part Load",
                capacity_w=6000,
                tilt=30.0,
                azimuth=180.0,
                inverter_capacity_w=4000.0,
                inverter_model={
                    "model": "sandia",
                    "p_dc0_w": 4200.0,
                    "p_s0_w": 50.0,
                    "c0_per_w": -2e-6,
                },
            )
        )
        front_ids = [sid for sid in dw.surface_ids() if sid not in envelope]
        assert len(front_ids) == 1, f"expected one front surface, got {front_ids}"
        front = front_ids[0]
        dw.set_solar_override(self._override(dw, {front: (1000.0, 0.0, 0.0, 0.0)}))
        dw.step()

        part_load = self._telemetry(dw, "PV Part Load")
        assert part_load["ac_power_kw"] == pytest.approx(4000.0)
        assert part_load["inverter_clipping_kw"] > 0.0
        assert part_load["inverter_efficiency"] == pytest.approx(
            part_load["ac_power_kw"] / part_load["dc_power_kw"]
        )
        assert part_load["inverter_efficiency"] < 0.96

    def test_pvwatts_derives_the_ac_rating_through_add_pv(self):
        from hares import PV

        dw = _init_dwelling(duration_s=3600, time_res_s=3600)
        envelope = set(dw.surface_ids())
        dw.add_pv(
            PV(
                "PV Watts",
                capacity_w=5500.0,
                tilt=30.0,
                azimuth=180.0,
                inverter_model={"model": "pv_watts"},
            )
        )
        front_ids = [sid for sid in dw.surface_ids() if sid not in envelope]
        assert len(front_ids) == 1, f"expected one front surface, got {front_ids}"
        front = front_ids[0]
        dw.set_solar_override(self._override(dw, {front: (1600.0, 150.0, 50.0, 0.5)}))
        dw.step()

        telemetry = self._telemetry(dw, "PV Watts")
        assert telemetry["ac_power_kw"] == pytest.approx(5000.0)
        assert telemetry["inverter_clipping_kw"] > 0.0

    @pytest.mark.parametrize(
        "inverter_capacity_w",
        [4000.0, None],
        ids=["explicit-hardware-rating", "default-hardware-rating"],
    )
    def test_export_cap_binds_and_energy_is_conserved(self, inverter_capacity_w):
        from hares import PV

        dw = _init_dwelling(duration_s=3600, time_res_s=3600)
        envelope = set(dw.surface_ids())
        dw.add_pv(
            PV(
                "PV Capped",
                capacity_w=6000,
                tilt=30.0,
                azimuth=180.0,
                inverter_capacity_w=inverter_capacity_w,
                export_limit_w=1000.0,
            )
        )
        front_ids = [sid for sid in dw.surface_ids() if sid not in envelope]
        assert len(front_ids) == 1, f"expected one front surface, got {front_ids}"
        front = front_ids[0]
        dw.set_solar_override(self._override(dw, {front: (1000.0, 0.0, 0.0, 0.0)}))
        dw.step()

        capped = self._telemetry(dw, "PV Capped")
        assert capped["ac_power_kw"] == pytest.approx(1000.0)
        assert capped["curtailment_kw"] > 0.0
        if inverter_capacity_w is None:
            assert capped["inverter_clipping_kw"] == pytest.approx(0.0)
        else:
            assert capped["inverter_clipping_kw"] > 0.0
        # pre-clip AC = final AC + hardware clipping + device/power curtailment
        assert (
            capped["ac_power_kw"]
            + capped["inverter_clipping_kw"]
            + capped["curtailment_kw"]
            == pytest.approx(capped["dc_power_kw"] * capped["inverter_efficiency"])
        )


# ---------------------------------------------------------------------------
# Battery LUT injection
# ---------------------------------------------------------------------------


class TestBatteryLutInjection:
    def test_add_battery_with_ocv_table(self):
        from hares import Battery

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        bat = Battery("B1", capacity_j=36000000, max_charge_w=5000, max_discharge_w=5000)
        dw.add_battery(bat)

        # Set an OCV table (simpler than 4D charging curve LUT)
        ocv_data = [
            (0.0, 3.0), (0.2, 3.3), (0.4, 3.5),
            (0.6, 3.7), (0.8, 3.9), (1.0, 4.2),
        ]
        dw.update_equipment("B1", ocv_table=ocv_data)

        # Step should succeed
        for _ in range(5):
            result = dw.step()
            assert "timestamp" in result


# ---------------------------------------------------------------------------
# EV with charging curve
# ---------------------------------------------------------------------------


class TestEvLifecycle:
    def test_add_ev_and_step(self):
        from hares import EV

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        ev = EV("EV1", capacity_j=270000000, max_charging_power_w=7680)
        dw.add_ev(ev)
        assert "EV1" in dw.equipment_names()

        for _ in range(3):
            result = dw.step()
            assert "timestamp" in result

    def test_add_ev_with_charging_curve_lut(self):
        import numpy as np

        from hares import EV, LutType

        # Build a minimal 4D LUT: soc × temp × c_rate × soh → power_fraction
        soc_grid = np.array([0.0, 0.5, 1.0])
        temp_grid = np.array([25.0])
        crate_grid = np.array([0.5, 1.0])
        soh_grid = np.array([1.0])
        # Shape: (3, 1, 2, 1) = 6 values -- taper at high SoC
        lut = np.array([1.0, 1.0, 0.8, 0.8, 0.1, 0.1], dtype=np.float32).reshape(
            (3, 1, 2, 1)
        )

        cc_cv_lut = {
            "soc_grid": soc_grid,
            "temp_grid": temp_grid,
            "crate_grid": crate_grid,
            "soh_grid": soh_grid,
            "lut": lut,
        }

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        ev = EV(
            "EV1", capacity_j=270000000, max_charging_power_w=7680, charging_curve_lut=cc_cv_lut
        )
        dw.add_ev(ev)
        assert "EV1" in dw.equipment_names()
        assert dw.has_equipment_lut("EV1", LutType.charging_curve())

        for _ in range(5):
            result = dw.step()
            assert "timestamp" in result


# ---------------------------------------------------------------------------
# Equipment mutation round-trip
# ---------------------------------------------------------------------------


class TestEvControlSignals:
    def test_ev_plug_in_disconnected_zero_power(self):
        from hares import EV, ControlSignal, EvConnectionState, EvDriverMode

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        ev = EV(
            "EV1",
            capacity_j=216000000,
            max_charging_power_w=7200,
            initial_soc=0.3,
            driver_mode=EvDriverMode.Manual,
        )
        dw.add_ev(ev)
        dw.apply_control("EV1", ControlSignal.ev_plug_in(EvConnectionState.Disconnected))
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("EV1")
        assert tel["power_w"][idx] == 0.0

    def test_ev_drive_deducts_soc(self):
        from hares import EV, ControlSignal, EvConnectionState, EvDriverMode

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        # Pack temperature pinned (see test_ev_away_charge_no_residential_power):
        # the subject is the SOC debit arithmetic. Unpinned, the pack
        # initializes at the (Denver, January, -18 C) outdoor ambient and
        # the usable capacity carries the reversible cold-temperature
        # contraction, shifting the debit.
        ev = EV(
            "EV1",
            capacity_j=270000000,
            initial_soc=0.5,
            battery_temp_c=20.0,
            driver_mode=EvDriverMode.Manual,
        )
        dw.add_ev(ev)
        # Disconnect then drive
        dw.apply_control("EV1", ControlSignal.ev_plug_in(EvConnectionState.Disconnected))
        dw.apply_control("EV1", ControlSignal.ev_drive(energy_j=3.6e7))
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("EV1")
        soc = tel["soc"][idx]
        # SOC drops by 10 / usable-capacity; at the pinned 20 C the
        # reversible derate is ~0.97, so ~10/72.7 = ~0.137.
        assert soc < 0.5, f"SOC should decrease after driving, got {soc}"
        assert abs(soc - (0.5 - 10.0 / 72.7)) < 0.02

    def test_ev_away_charge_no_residential_power(self):
        from hares import EV, ControlSignal, EvConnectionState, EvDriverMode

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        # Pack temperature pinned: the subject is away charging's
        # residential-power and SOC behavior. Unpinned, the pack now
        # initializes at the (Denver, January) outdoor ambient and the
        # first steps are preconditioning, not charging.
        ev = EV(
            "EV1",
            capacity_j=216000000,
            initial_soc=0.3,
            battery_temp_c=20.0,
            driver_mode=EvDriverMode.Manual,
        )
        dw.add_ev(ev)
        dw.apply_control("EV1", ControlSignal.ev_plug_in(EvConnectionState.Disconnected))
        dw.step()
        dw.apply_control("EV1", ControlSignal.ev_plug_in(EvConnectionState.AwayPluggedIn))
        dw.apply_control("EV1", ControlSignal.ev_away_charge(power_w=11_500.0))
        dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("EV1")
        # Residential power should be 0 (away charging)
        assert tel["power_w"][idx] == 0.0
        # SOC should increase
        assert tel["soc"][idx] > 0.3
        # No built-in driver competes for the away-charge command.
        assert dw.health().rejected_control_signals == 0

    def test_ev_l1_omitted_power_bounds_home_and_away_charging(self):
        """An L1 EV that omits max_charging_power_w takes its rating from
        the stated circuit, and that rating bounds both home and away
        charging. An explicit max_charging_power_w keeps the home circuit
        limit while allowing away charging up to the onboard rating."""
        from hares import EV, ChargingLevel, ControlSignal, EvConnectionState, EvDriverMode

        def add_l1_ev(dw, name, explicit_power_w):
            dw.add_ev(
                EV(
                    name,
                    capacity_j=216000000,
                    max_charging_power_w=explicit_power_w,
                    charging_level=ChargingLevel.L1,
                    l1_current_a=16.0,
                    l1_voltage_v=230.0,
                    initial_soc=0.3,
                    battery_temp_c=20.0,
                    driver_mode=EvDriverMode.Manual,
                )
            )

        def charge_away(dw, name):
            dw.apply_control(name, ControlSignal.ev_plug_in(EvConnectionState.Disconnected))
            dw.step()
            dw.apply_control(name, ControlSignal.ev_plug_in(EvConnectionState.AwayPluggedIn))
            dw.apply_control(name, ControlSignal.ev_away_charge(power_w=11_500.0))
            dw.step()

        # Omitted power: the stated 16 A x 230 V circuit is the rating, so
        # both home charging and the away EVSE cap at 3,680 W.
        omitted = _init_dwelling(duration_s=600, time_res_s=60)
        add_l1_ev(omitted, "OmittedL1", None)
        omitted.step()
        assert _equipment_telemetry(omitted, "OmittedL1")[
            "active_power_kw"
        ] == pytest.approx(3680.0, rel=1e-6)
        charge_away(omitted, "OmittedL1")
        assert _equipment_telemetry(omitted, "OmittedL1")[
            "away_charge_power_kw"
        ] == pytest.approx(3680.0, rel=1e-6)

        # Explicit 7,200 W onboard rating: the home circuit still caps home
        # charging at 3,680 W, while away charging reaches 7,200 W.
        explicit = _init_dwelling(duration_s=600, time_res_s=60)
        add_l1_ev(explicit, "ExplicitL1", 7200.0)
        explicit.step()
        assert _equipment_telemetry(explicit, "ExplicitL1")[
            "active_power_kw"
        ] == pytest.approx(3680.0, rel=1e-6)
        charge_away(explicit, "ExplicitL1")
        assert _equipment_telemetry(explicit, "ExplicitL1")[
            "away_charge_power_kw"
        ] == pytest.approx(7200.0, rel=1e-6)

    def test_ev_home_plugged_in_charges_by_default(self):
        """EV defaults to HomePluggedIn and charges to soc_max without any actor."""
        from hares import EV, EvDriverMode

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        # Pack temperature pinned (see test_ev_away_charge_no_residential_power):
        # the subject is default home charging, not ambient-aware thermal init.
        ev = EV(
            "EV1",
            capacity_j=216000000,
            max_charging_power_w=7200,
            initial_soc=0.3,
            battery_temp_c=20.0,
            driver_mode=EvDriverMode.Manual,
        )
        dw.add_ev(ev)
        for _ in range(5):
            dw.step()
        tel = dw.telemetry().equipment()
        idx = tel["names"].index("EV1")
        assert tel["soc"][idx] > 0.3, "EV should charge when plugged in at home"

    def test_ev_drive_while_home_plugged_in_raises(self):
        """EvDrive must be rejected when not Disconnected."""
        from hares import EV, ControlSignal, EvConnectionState, EvDriverMode

        dw = _init_dwelling(duration_s=300, time_res_s=60)
        ev = EV("EV1", capacity_j=216000000, initial_soc=0.5,
                initial_connection_state=EvConnectionState.HomePluggedIn,
                driver_mode=EvDriverMode.Manual)
        dw.add_ev(ev)
        with pytest.raises((ValueError, RuntimeError)):
            dw.apply_control("EV1", ControlSignal.ev_drive(energy_j=1.8e7))

    def test_ev_away_charge_while_home_raises(self):
        """EvAwayCharge must be rejected when not AwayPluggedIn."""
        from hares import EV, ControlSignal, EvConnectionState, EvDriverMode

        dw = _init_dwelling(duration_s=300, time_res_s=60)
        ev = EV("EV1", capacity_j=216000000, initial_soc=0.3,
                initial_connection_state=EvConnectionState.HomePluggedIn,
                driver_mode=EvDriverMode.Manual)
        dw.add_ev(ev)
        with pytest.raises((ValueError, RuntimeError)):
            dw.apply_control("EV1", ControlSignal.ev_away_charge(power_w=7200.0))


class TestManualEv48HourControl:
    """48-hour (192 x 900 s) manual EV control with no built-in driver.

    Every case drives the real ``Dwelling`` across both days and the Day 1
    and Day 2 08:00/18:00 boundaries. In ``EvDriverMode.Manual`` no
    ``EvDriver:<name>`` actor exists, so the external ``ControlSignal`` is
    the only writer: the commanded power must land exactly and every step
    must report zero rejected control signals.
    """

    def test_disconnected_ev_drive_debits_soc_exactly_once(self):
        from hares import EV, ControlSignal, EvConnectionState, EvDriverMode

        dw = _manual_ev_48h_dwelling()
        ev = EV(
            "EV1",
            capacity_j=270000000,
            max_charging_power_w=7200,
            initial_soc=0.5,
            battery_temp_c=20.0,
            driver_mode=EvDriverMode.Manual,
        )
        dw.add_ev(ev)
        dw.apply_control("EV1", ControlSignal.ev_plug_in(EvConnectionState.Disconnected))

        # Park Disconnected through Day 1's 08:00 departure boundary. The
        # remaining run crosses both days' arrival and departure boundaries.
        for _ in range(48):
            dw.step()
        before = _equipment_telemetry(dw, "EV1")
        assert before["connection_state"] == _CONNECTION_DISCONNECTED

        # One EvDrive debits SOC by exactly energy / the pre-step usable
        # capacity (the legacy `capacity_kwh` telemetry key carries Joules).
        drive_energy_j = 3.6e7
        dw.apply_control("EV1", ControlSignal.ev_drive(energy_j=drive_energy_j))
        dw.step()
        after = _equipment_telemetry(dw, "EV1")
        expected_soc = before["soc"] - drive_energy_j / before["capacity_kwh"]
        assert after["soc"] == expected_soc

        # The debit lands once: the rest of the 48 h stays Disconnected and
        # parked, with no second debit and no re-plug.
        for _ in range(192 - 49):
            dw.step()
        final = _equipment_telemetry(dw, "EV1")
        assert final["connection_state"] == _CONNECTION_DISCONNECTED
        assert final["soc"] == after["soc"]
        assert not [
            name for name in dw.telemetry().actors() if name.startswith("EvDriver:")
        ]
        assert dw.health().rejected_control_signals == 0

    def test_home_power_setpoint_holds_zero_w_across_both_days(self):
        from hares import EV, ControlSignal, EvDriverMode

        dw = _manual_ev_48h_dwelling()
        ev = EV(
            "EV1",
            capacity_j=270000000,
            max_charging_power_w=7200,
            initial_soc=0.5,
            battery_temp_c=20.0,
            driver_mode=EvDriverMode.Manual,
        )
        dw.add_ev(ev)
        dw.apply_control("EV1", ControlSignal.power_setpoint(active_power_w=0.0))

        for _ in range(192):
            dw.step()
            tel = _equipment_telemetry(dw, "EV1")
            assert tel["connection_state"] == _CONNECTION_HOME
            assert tel["active_power_kw"] == 0.0

        assert dw.health().rejected_control_signals == 0

    def test_home_power_setpoint_pulses_2000_w_at_both_day_boundaries(self):
        from hares import EV, ControlSignal, EvDriverMode

        dw = _manual_ev_48h_dwelling()
        ev = EV(
            "EV1",
            capacity_j=270000000,
            max_charging_power_w=7200,
            initial_soc=0.5,
            battery_temp_c=20.0,
            driver_mode=EvDriverMode.Manual,
        )
        dw.add_ev(ev)

        # 900 s steps from midnight: steps 32/128 are 08:00 and 72/168 are
        # 18:00 on Day 1 and Day 2. Hold 0 W between boundaries and pulse
        # 2000 W on each one; the commanded power must land exactly and the
        # EV must never leave the home plug.
        boundaries = {32, 72, 128, 168}
        for step in range(192):
            commanded = 2000.0 if step in boundaries else 0.0
            dw.apply_control("EV1", ControlSignal.power_setpoint(active_power_w=commanded))
            dw.step()
            tel = _equipment_telemetry(dw, "EV1")
            assert tel["connection_state"] == _CONNECTION_HOME
            assert tel["active_power_kw"] == commanded

        assert dw.health().rejected_control_signals == 0

    def test_away_charging_survives_both_days_and_mid_run_tariff(self):
        from hares import EV, ControlSignal, ElectricTariff, EvConnectionState, EvDriverMode

        dw = _manual_ev_48h_dwelling()
        ev = EV(
            "EV1",
            capacity_j=270000000,
            max_charging_power_w=7200,
            initial_soc=0.2,
            battery_temp_c=20.0,
            driver_mode=EvDriverMode.Manual,
        )
        dw.add_ev(ev)
        dw.apply_control("EV1", ControlSignal.ev_plug_in(EvConnectionState.Disconnected))
        dw.apply_control("EV1", ControlSignal.ev_plug_in(EvConnectionState.AwayPluggedIn))
        dw.apply_control("EV1", ControlSignal.ev_away_charge(power_w=700.0))
        start_soc = _equipment_telemetry(dw, "EV1")["soc"]

        tariff = (
            ElectricTariff.builder()
            .set_name("Flat")
            .add_tou_period(
                "all", [{"day": "any", "start_hour": 0, "end_hour": 24}], "all"
            )
            .add_energy_rate("all", "all", 0.15)
            .set_fixed_charges(0.0, 0.0)
            .build()
        )
        for step in range(192):
            if step == 96:
                # Re-runs actor auto-registration mid-run: it must neither
                # resurrect a driver nor clear the active away-charge command.
                dw.set_electric_tariff(tariff)
            dw.step()
            tel = _equipment_telemetry(dw, "EV1")
            assert tel["connection_state"] == _CONNECTION_AWAY
            # The telemetry is actual intake after thermal derating and taper,
            # not the charger rating; it must remain positive and bounded by
            # the command on every step, including immediately after the tariff.
            assert 0.0 < tel["away_charge_power_kw"] <= 700.0, (
                f"away charging stopped or exceeded its command at step {step}: "
                f"{tel['away_charge_power_kw']} W"
            )

        final = _equipment_telemetry(dw, "EV1")
        assert final["soc"] > start_soc
        assert not [
            name for name in dw.telemetry().actors() if name.startswith("EvDriver:")
        ]
        assert dw.health().rejected_control_signals == 0


class TestAutoEvDriverCharacterization:
    """A default ``Auto`` EV and an explicit ``EvDriverMode.Auto`` EV are
    the same equipment: the built-in driver keeps its 08:00 departure and
    18:00 arrival rhythm and still honours a dispatched ``PowerLimit``."""

    def _auto_soc_trajectory(self, driver_mode):
        from hares import EV

        dw = make_dwelling(duration_s=24 * 3600, time_res_s=900, seed=0)
        if driver_mode is None:
            ev = EV(
                "EV1",
                capacity_j=270000000,
                max_charging_power_w=7200,
                initial_soc=0.5,
                battery_temp_c=20.0,
            )
        else:
            ev = EV(
                "EV1",
                capacity_j=270000000,
                max_charging_power_w=7200,
                initial_soc=0.5,
                battery_temp_c=20.0,
                driver_mode=driver_mode,
            )
        dw.add_ev(ev)
        trajectory = []
        for _ in range(96):
            dw.step()
            trajectory.append(_equipment_telemetry(dw, "EV1")["soc"])
        return trajectory

    def test_default_and_explicit_auto_are_bitwise_identical(self):
        from hares import EvDriverMode

        assert self._auto_soc_trajectory(None) == self._auto_soc_trajectory(
            EvDriverMode.Auto
        )

    def test_builtin_driver_departs_at_0800_and_returns_at_1800(self):
        from hares import EV

        dw = make_dwelling(duration_s=24 * 3600, time_res_s=900, seed=0)
        dw.add_ev(
            EV(
                "EV1",
                capacity_j=270000000,
                max_charging_power_w=7200,
                initial_soc=0.5,
                battery_temp_c=20.0,
            )
        )
        connections = []
        for _ in range(96):
            dw.step()
            connections.append(_equipment_telemetry(dw, "EV1")["connection_state"])

        # 900 s steps from midnight: step 32 is 08:00 and step 72 is 18:00.
        assert connections[31] == _CONNECTION_HOME
        assert connections[32] == _CONNECTION_DISCONNECTED
        assert connections[71] == _CONNECTION_DISCONNECTED
        assert connections[72] == _CONNECTION_HOME

    def test_power_limit_caps_builtin_driver_charging_after_arrival(self):
        from hares import EV, ControlSignal

        dw = make_dwelling(duration_s=24 * 3600, time_res_s=900, seed=0)
        dw.add_ev(
            EV(
                "EV1",
                capacity_j=270000000,
                max_charging_power_w=7200,
                initial_soc=0.5,
                battery_temp_c=20.0,
            )
        )

        # The driver returns home and starts charging at 18:00 (step 72).
        # Dispatch the cap on the following step so the arrival plug-in is
        # not arbitrated against it in the same step.
        for step in range(96):
            if step == 73:
                dw.apply_control("EV1", ControlSignal.power_limit(max_power_w=1000.0))
            dw.step()
            tel = _equipment_telemetry(dw, "EV1")
            if step == 73:
                # The cap binds the driver's own charging command, which
                # would otherwise draw 7200 W here.
                assert tel["active_power_kw"] == 1000.0
            if step >= 73:
                assert tel["connection_state"] == _CONNECTION_HOME
                assert tel["active_power_kw"] <= 1000.0
        assert _equipment_telemetry(dw, "EV1")["soc"] > 0.5


class TestEquipmentMutationRoundTrip:
    def test_add_battery_set_lut_save_load_remove(self):
        from hares import Battery

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        bat = Battery("B1", capacity_j=36000000, max_charge_w=5000, max_discharge_w=5000)
        dw.add_battery(bat)
        assert "B1" in dw.equipment_names()

        # Set a LUT
        ocv_data = [(0.0, 3.0), (0.5, 3.5), (1.0, 4.2)]
        dw.update_equipment("B1", ocv_table=ocv_data)

        dw.step()

        # Remove battery
        dw.remove_equipment("B1")
        assert "B1" not in dw.equipment_names()

        # Step after removal should still work
        result = dw.step()
        assert "timestamp" in result

    def test_lut_persists_through_checkpoint(self):
        from hares import Battery

        dw = _init_dwelling(duration_s=600, time_res_s=60)
        bat = Battery("B1", capacity_j=36000000)
        dw.add_battery(bat)
        dw.update_equipment("B1", ocv_table=[(0.0, 3.0), (1.0, 4.2)])

        state = dw.save_state()
        dw.load_state(state)

        assert "B1" in dw.equipment_names()


# ---------------------------------------------------------------------------
# Actor system -- Python subclass
# ---------------------------------------------------------------------------


class TestActorSystem:
    def test_python_actor_subclass(self):
        from hares import Actor, DispatchRequest

        dw = _init_dwelling(duration_s=300, time_res_s=60)
        thermal_target = _find_thermal_equipment(dw)

        class MyThermostat(Actor):
            def __init__(self):
                super().__init__()
                self.name = "MyThermostat"
                self._target = thermal_target

            def decide(self, env):
                return [
                    DispatchRequest.thermal_setpoint(
                        target=self._target,
                        heating_c=20.0,
                        cooling_c=24.0,
                    )
                ]

        actor = MyThermostat()
        dw.add_actor(actor)

        for _ in range(3):
            result = dw.step()
            assert "timestamp" in result

    def test_builtin_actor_by_name(self):
        dw = _init_dwelling(duration_s=300, time_res_s=60)
        dw.add_actor_by_name("IdealThermostat", "thermo1", {"target": "Gas Furnace"})

        for _ in range(3):
            result = dw.step()
            assert "timestamp" in result


# ---------------------------------------------------------------------------
# DER simulation explorer workflow (end-to-end)
# ---------------------------------------------------------------------------


class TestDerSimulationExplorer:
    @pytest.mark.slow
    def test_pv_battery_ev_end_to_end(self, tmp_path):
        """End-to-end DER simulation matching the simulation_explorer.py workflow."""
        from hares import EV, PV, Battery, ControlSignal

        # 2-week simulation at 15-min resolution
        two_weeks_s = 14 * 24 * 3600
        dw = make_dwelling(
            duration_s=two_weeks_s,
            time_res_s=900,  # 15 minutes
            seed=0,    verbosity=3,
        )
        dw.initialize()

        # Add PV
        dw.add_pv(PV("PV", capacity_w=6000, tilt=26.0, azimuth=180.0))

        # Add Battery
        bat = Battery("Battery", capacity_j=48600000, max_charge_w=5000, max_discharge_w=5000)
        dw.add_battery(bat)

        # Self-consumption control
        dw.apply_control(
            "Battery",
            ControlSignal.self_consumption(True, False),
        )

        # Add EV
        ev = EV("EV", capacity_j=270000000, max_charging_power_w=7680)
        dw.add_ev(ev)

        # Run simulation: the return value is the run's RunResult; the
        # frame comes from the memory report's delivered batches.
        result = dw.simulate()
        df = result.reports[0].table()
        assert isinstance(df, pl.DataFrame)

        cols = df.columns
        # Check expected columns exist
        assert "Total Electric Power (kW)" in cols
        assert "PV Electric Power (kW)" in cols
        assert "Battery Electric Power (kW)" in cols
        assert "Battery SOC (-)" in cols
        assert "EV Electric Power (kW)" in cols
        assert "EV SOC (-)" in cols

        # PV generation is negative in the telemetry convention (matching
        # OCHRE: negative = generating power, same as battery discharge)
        pv_col = df["PV Electric Power (kW)"]
        assert as_float(pv_col.min()) < 0, "PV should produce power during daylight"

        # Battery SOC should be in [0, 1]
        bat_soc = df["Battery SOC (-)"]
        assert as_float(bat_soc.min()) >= 0.0
        assert as_float(bat_soc.max()) <= 1.0

        # Total electric power should have negative values (export from PV)
        total = df["Total Electric Power (kW)"]
        assert as_float(total.min()) < 0, "Should have export (negative) power from PV"
        assert as_float(total.max()) > 0, "Should have import (positive) power"
        assert total.is_not_nan().all(), "Net import must be finite (no NaN)"

        # Battery SOC should have variance -- it charged/discharged at least once
        bat_soc_std = bat_soc.std()
        assert as_float(bat_soc_std) > 0, (
            "Battery SOC should vary over 2-week simulation (charged/discharged)"
        )

        # PV total generation sum should be negative (producing power)
        pv_sum = pv_col.sum()
        assert pv_sum < 0, (
            f"PV total generation should be negative (producing), got {pv_sum}"
        )

        # Expected row count: 2 weeks × 96 steps/day = 1344
        expected_rows = 14 * 96
        assert df.height == expected_rows, (
            f"Expected {expected_rows} rows, got {df.height}"
        )


# ---------------------------------------------------------------------------
# apply_control priority override
# ---------------------------------------------------------------------------


class TestApplyControlPriority:
    def test_apply_control_backward_compatible_without_priority(self):
        """Omitting `priority` parameter preserves backwards-compatible behaviour
        and the signal is dispatched at its default (signal-derived) tier."""
        from hares import ControlSignal

        dw = _init_dwelling()
        name = _find_thermal_equipment(dw)
        signal = ControlSignal.thermal_setpoint(heat_c=20.0, cool_c=24.0)
        dw.apply_control(name, signal)
        step = dw.step()
        assert isinstance(step, dict)
        assert "hvac_heating_w" in step
        assert isinstance(step["hvac_heating_w"], (int, float))

    def test_safety_priority_overrides_lower_priority_in_same_step(self):
        """Queues two conflicting ThermalSetpoints with different priorities
        and verifies the Safety-tier signal wins arbitration.

        A UserOverride ThermalSetpoint (tier 1) suppresses heating to -50 C,
        then a Safety ThermalSetpoint (tier 3) forces heating at 50 C.
        The Safety signal must win — hvac_heating_w is non-zero.
        """
        from hares import ControlSignal, Priority

        dw = _init_dwelling(duration_s=900, time_res_s=60)
        name = _find_thermal_equipment(dw)

        for _ in range(3):
            dw.step()

        # Safety override signal — forces heating; queued first so
        # only correct tier arbitration (not same-tier FIFO) can make it win
        dw.apply_control(
            name,
            ControlSignal.thermal_setpoint(heat_c=50.0),
            priority=Priority.safety(),
        )
        # UserOverride suppress signal — queued second; must be rejected
        # by the dispatcher's cross-tier priority-inversion protection
        dw.apply_control(
            name,
            ControlSignal.thermal_setpoint(heat_c=-50.0),
        )

        step = dw.step()
        assert step["hvac_heating_w"] > 0, (
            f"Safety-priority signal must win arbitration: "
            f"hvac_heating_w={step['hvac_heating_w']}"
        )


class TestHybridBatterySimulation:
    """The DC-coupled hybrid battery end to end through the Python entry
    points: a strict zero-export site, a standalone PV array, a hybrid array
    with shading, IAM and OppositeSurface bifacial optics, the dwelling's HVAC
    load, and an external BMS control."""

    @staticmethod
    def _build(bms_mode, *, with_standalone_pv=True):
        from conftest import make_hybrid_battery, reports_for

        from hares import PV, GridServiceConfig, SimulationConfig

        cfg = SimulationConfig(
            start_time="2019-07-01T00:00:00",
            duration=86400,
            time_res=3600,
            master_seed=0,
            metrics=True,
            reports=reports_for(8),
            grid=GridServiceConfig(site_export_limit_w=0.0),
        )
        dw = _init_dwelling(sim_config=cfg)
        if with_standalone_pv:
            dw.add_pv(
                PV(
                    "Roof PV",
                    capacity_w=5000,
                    tilt=30.0,
                    azimuth=180.0,
                    iam={"model": "martin_ruiz"},
                )
            )
        dw.add_battery(
            make_hybrid_battery(
                "Hybrid",
                capacity_w=8000.0,
                bms_mode=bms_mode,
                shading={"model": "fixed", "annual_fraction": 0.1},
                iam={"model": "martin_ruiz"},
                bifacial={"model": "opposite_surface", "bifaciality_factor": 0.8},
                initial_soc=0.0,
                min_soc=0.0,
            )
        )
        return dw

    @pytest.mark.parametrize(
        "bms_mode",
        [
            "Manual",
            {
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 1.0,
                    "solar_only_charging": False,
                }
            },
            {
                "TimeOfUseOptimization": {
                    "reserve_soc": 0.2,
                    "charge_threshold_percentile": 0.25,
                    "discharge_threshold_percentile": 0.75,
                    "solar_only_charging": False,
                }
            },
        ],
        ids=["manual", "self-consumption", "time-of-use"],
    )
    def test_hybrid_site_zero_export_populates_pv_end_use(self, bms_mode):
        dw = self._build(bms_mode)
        result = dw.simulate()
        table = result.reports[0].table()

        net = table["Total Electric Power (kW)"].to_list()
        assert min(net) >= -1e-6, (
            f"strict zero-export violated: minimum net {min(net)} kW"
        )

        pv_end_use = table["PV End Use Electric Power (kW)"].to_list()
        assert min(pv_end_use) < -1e-9, (
            "the PV end-use column must carry the arrays' utilized solar"
        )

        metrics = result.metrics
        assert metrics is not None, "the run requested metrics"
        rte = metrics.efficiency.battery_round_trip_efficiency
        assert rte is not None, "the pack charged and discharged across the solar day"
        assert 0.0 < rte <= 1.0, f"round-trip efficiency {rte} must be physical"

        hybrid = next(eq for eq in dw.equipment() if eq.name == "Hybrid")
        telemetry = hybrid.telemetry()
        assert "iam_factor" in telemetry
        assert "rear_irradiance_w_m2" in telemetry

    def test_hybrid_only_dwelling_emits_and_populates_pv_end_use(self):
        """A hybrid with no standalone PV still emits the PV end-use column
        and books its utilized solar there, and the site limit holds."""
        dw = self._build(
            {"SelfConsumption": {"min_soc": 0.1, "max_soc": 1.0, "solar_only_charging": False}},
            with_standalone_pv=False,
        )
        result = dw.simulate()
        table = result.reports[0].table()

        assert "PV End Use Electric Power (kW)" in table.columns
        assert min(table["PV End Use Electric Power (kW)"].to_list()) < -1e-9
        assert min(table["Total Electric Power (kW)"].to_list()) >= -1e-6

    def test_dc_dc_efficiency_reaches_solar_charging(self):
        """At identical solar conditions, the configured PV-to-cell
        efficiency changes the stored charge rather than only the getter."""
        from conftest import make_hybrid_battery

        def charged_soc(efficiency):
            dw = make_dwelling(
                duration_s=60,
                time_res_s=60,
                start_time="2019-07-01T12:00:00",
            )
            dw.add_battery(
                make_hybrid_battery(
                    bms_mode={
                        "SelfConsumption": {
                            "min_soc": 0.0,
                            "max_soc": 1.0,
                            "solar_only_charging": True,
                        }
                    },
                    initial_soc=0.0,
                    min_soc=0.0,
                    dc_dc_efficiency=efficiency,
                )
            )
            dw.step()
            equipment = dw.telemetry().equipment()
            return equipment["soc"][equipment["names"].index("Hybrid")]

        full_efficiency_soc = charged_soc(1.0)
        half_efficiency_soc = charged_soc(0.5)
        assert full_efficiency_soc > 0.0, "the noon fixture must charge the pack"
        assert half_efficiency_soc < full_efficiency_soc

    def test_inverter_ac_limit_reaches_hybrid_dispatch(self):
        """The Python shared-inverter ceiling bounds a real pack discharge,
        rather than only appearing in the constructor and getter."""
        from conftest import make_hybrid_battery

        from hares import ControlSignal

        def net_with_limit(inverter_ac_limit_w):
            dw = make_dwelling(
                duration_s=60,
                time_res_s=60,
                start_time="2019-07-01T00:00:00",
            )
            dw.add_battery(
                make_hybrid_battery(
                    max_discharge_w=5000.0,
                    inverter_ac_limit_w=inverter_ac_limit_w,
                    initial_soc=0.8,
                    min_soc=0.0,
                    grid_export_rule="Unrestricted",
                )
            )
            dw.apply_control("Hybrid", ControlSignal.power_setpoint(active_power_w=-5000.0))
            return dw.step()["net_electric_power_w"]

        low_cap_net_w = net_with_limit(100.0)
        high_cap_net_w = net_with_limit(1000.0)
        assert high_cap_net_w == pytest.approx(low_cap_net_w - 900.0, abs=1e-6), (
            "raising the shared-inverter ceiling from 100 W to 1 kW must increase "
            f"export by 900 W, got {low_cap_net_w} W and {high_cap_net_w} W"
        )

    def test_grid_export_rule_reaches_hybrid_dispatch(self):
        """The Python rule, not just its getter, disables pack export while
        leaving an explicitly unrestricted control able to export."""
        from conftest import make_hybrid_battery

        from hares import ControlSignal

        def run(rule):
            dw = make_dwelling(
                duration_s=60,
                time_res_s=60,
                start_time="2019-07-01T00:00:00",
            )
            dw.add_battery(
                make_hybrid_battery(
                    initial_soc=0.8,
                    min_soc=0.0,
                    # Clear the fixture's home load so the unrestricted arm
                    # exercises export rather than only partial load coverage.
                    max_discharge_w=10_000.0,
                    inverter_ac_limit_w=10_000.0,
                    grid_export_rule=rule,
                )
            )
            dw.apply_control(
                "Hybrid", ControlSignal.power_setpoint(active_power_w=-10_000.0)
            )
            return dw.step()["net_electric_power_w"]

        assert run("Unrestricted") < -100.0, (
            "the nighttime fixture must be capable of exporting before the rule can bind it"
        )
        assert run("Disabled") >= -1e-6

    @pytest.mark.parametrize(
        ("grid_forming", "should_island"),
        [(False, False), (True, True)],
        ids=["grid-following", "grid-forming"],
    )
    def test_grid_forming_reaches_outage_dispatch(self, grid_forming, should_island):
        """The Python flag controls whether the hybrid can hold an island;
        the grid-forming control proves that the outage fixture can island."""
        from conftest import make_hybrid_battery

        dw = make_dwelling(
            duration_s=180,
            time_res_s=60,
            start_time="2019-07-01T12:00:00",
        )
        dw.add_battery(
            make_hybrid_battery(
                initial_soc=0.8,
                min_soc=0.0,
                grid_forming=grid_forming,
            )
        )
        dw.step()
        dw.set_grid_voltage(0.0)
        dw.step()
        dw.step()

        assert dw.telemetry().islanded is should_island
        if not should_island:
            equipment = dw.telemetry().equipment()
            index = equipment["names"].index("Hybrid")
            assert equipment["power_w"][index] == pytest.approx(0.0, abs=1e-9)


# ---------------------------------------------------------------------------
# Daylight-saving time domains
# ---------------------------------------------------------------------------


class TestDaylightSavingTimeDomains:
    """A DST-observing home's civil schedules shift while the weather stays on
    local standard time, proved through the real ``Dwelling.from_hpxml`` entry
    point. The cz4a parity fixture declares ``<DSTObserved>true</DSTObserved>``
    with explicit dates inside the US window, so a June run is inside DST."""

    @staticmethod
    def _dwelling(daylight_saving: Literal["hpxml", "off"]):
        from conftest import HARES_DEFAULTS, ROOT, reports_for

        from hares import Dwelling, SimulationConfig

        fixture = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
        sim_config = SimulationConfig(
            start_time="2024-06-01T00:00:00-07:00",
            duration=86400,
            time_res=3600,
            master_seed=0,
            warmup=None,
            daylight_saving=daylight_saving,
            reports=reports_for(2),
        )
        dwelling = Dwelling.from_hpxml(
            str(fixture / "building.xml"),
            str(fixture / "schedule.csv"),
            str(ROOT / "data/examples/USA_CO_Denver.epw"),
            config=sim_config,
            defaults=str(HARES_DEFAULTS),
            bldg_id=1,
        )
        dwelling.initialize()
        return dwelling

    @staticmethod
    def _telemetry(dwelling, equipment_name: str, key: str) -> float:
        equipment = next(eq for eq in dwelling.equipment() if eq.name == equipment_name)
        return equipment.telemetry()[key]

    def test_dst_observing_home_shifts_schedules_but_not_weather(self):
        observing = self._dwelling("hpxml")
        standard = self._dwelling("off")
        channels = (
            ("MELs", "electric_kw"),
            ("TV", "electric_kw"),
            ("ASHP Heater", "schedule_heating_setpoint_c"),
            ("Heat Pump Water Heater", "draw_flow_rate_kg_s"),
        )
        observing_values = {channel: [] for channel in channels}
        standard_values = {channel: [] for channel in channels}

        for step in range(24):
            observing.step()
            standard.step()
            env_observing = observing.latest_env()
            env_standard = standard.latest_env()
            assert env_observing["schedule_row"] == (
                env_standard["schedule_row"] + 1
            ), f"step {step}: the synthetic CSV must advance one civil hour"
            assert env_observing["current_time"] == env_standard["current_time"]
            for field in ("outdoor_temp_c", "mains_temp_c", "ghi_w_m2"):
                assert env_observing[field] == env_standard[field], (
                    f"step {step}: {field} must stay on local standard time"
                )
            for channel in channels:
                equipment_name, key = channel
                observing_values[channel].append(
                    self._telemetry(observing, equipment_name, key)
                )
                standard_values[channel].append(
                    self._telemetry(standard, equipment_name, key)
                )

        for channel, values in observing_values.items():
            baseline = standard_values[channel]
            assert values[:-1] == baseline[1:], (
                f"{channel} must read the standard run's next civil hour"
            )
            assert values != baseline, f"{channel} must materially shift in this fixture"

        df_observing = observing.finish().reports[0].table()
        df_standard = standard.finish().reports[0].table()
        assert df_observing.columns == df_standard.columns
        assert df_observing["Time"].to_list() == df_standard["Time"].to_list()
        outdoor = "Outdoor Dry Bulb (C)"
        assert df_observing[outdoor].to_list() == df_standard[outdoor].to_list()


def _daily_profile_schedule(fraction: float = 1.0) -> NaturalVentilationSchedule:
    return {
        "kind": "daily_profile",
        "weekday": [fraction] * 24,
        "weekend": [fraction] * 24,
    }


class TestNaturalVentilationModes:
    """The four operable-window modes run through the real HPXML dwelling.

    The ``cz4a`` fixture's heat pump calls on a January day, so the default
    ``close_on_hvac`` interlock closes the windows whenever the unit runs;
    opting out isolates the mode's own opening behaviour. The ventilation
    load (which sums forced and natural ventilation) is the observable:
    a closed window matches the ``no_vent`` baseline, an open one does not.
    """

    FIXTURE = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
    HPXML = str(FIXTURE / "building.xml")
    SCHEDULE = str(FIXTURE / "schedule.csv")
    WEATHER = str(ROOT / "data/examples/USA_CO_Denver.epw")

    def _ventilation_kwh(self, config) -> float:
        from hares import Dwelling, SimulationConfig

        dwelling = Dwelling.from_hpxml(
            self.HPXML,
            self.SCHEDULE,
            self.WEATHER,
            config=SimulationConfig(
                start_time="2023-01-01T00:00:00-07:00",
                duration=24 * 3600,
                time_res=3600,
                metrics=True,
            ),
            defaults=str(HARES_DEFAULTS),
            bldg_id=1,
            natural_ventilation=config,
        )
        dwelling.initialize()
        metrics = dwelling.simulate().metrics
        assert metrics is not None, "metrics=True records the run metrics"
        loads = metrics.envelope_loads_kwh
        assert loads is not None, "metrics=True records the envelope loads"
        return loads.ventilation_kwh

    @pytest.mark.parametrize(
        "config",
        [
            pytest.param(NaturalVentilationConfig(mode="automatic_comfort"), id="automatic"),
            pytest.param(NaturalVentilationConfig(mode="no_vent"), id="no_vent"),
            pytest.param(
                NaturalVentilationConfig(mode="forced_open", open_fraction=1.0),
                id="forced_open",
            ),
            pytest.param(
                NaturalVentilationConfig(
                    mode="scheduled", schedule=_daily_profile_schedule()
                ),
                id="scheduled",
            ),
        ],
    )
    def test_every_mode_runs_through_the_real_dwelling(self, config) -> None:
        from hares import Dwelling, SimulationConfig

        dwelling = Dwelling.from_hpxml(
            self.HPXML,
            self.SCHEDULE,
            self.WEATHER,
            config=SimulationConfig(
                start_time="2023-01-01T00:00:00-07:00",
                duration=6 * 3600,
                time_res=3600,
            ),
            defaults=str(HARES_DEFAULTS),
            bldg_id=1,
            natural_ventilation=config,
        )
        assert dwelling.resolved_model()["natural_ventilation"]["mode"] == config.mode
        dwelling.initialize()
        dwelling.step()

    def test_forced_open_bypasses_the_comfort_gate_and_no_vent_suppresses_flow(self) -> None:
        forced = self._ventilation_kwh(
            NaturalVentilationConfig(mode="forced_open", open_fraction=1.0, close_on_hvac=False)
        )
        no_vent = self._ventilation_kwh(NaturalVentilationConfig(mode="no_vent"))
        assert forced < no_vent - 100.0, (
            "forced-open windows must add a large ventilation load over the "
            f"closed baseline, got {forced} against {no_vent}"
        )

    def test_hvac_interlock_closes_the_forced_open_windows(self) -> None:
        open_windows = self._ventilation_kwh(
            NaturalVentilationConfig(mode="forced_open", open_fraction=1.0, close_on_hvac=False)
        )
        interlocked = self._ventilation_kwh(
            NaturalVentilationConfig(mode="forced_open", open_fraction=1.0, close_on_hvac=True)
        )
        no_vent = self._ventilation_kwh(NaturalVentilationConfig(mode="no_vent"))
        assert interlocked == pytest.approx(no_vent), (
            "the interlock must close the windows while the heat pump calls, "
            f"matching the no-vent baseline, got {interlocked} against {no_vent}"
        )
        assert open_windows < interlocked - 100.0

    def test_scheduled_mode_opens_on_its_profile_and_the_interlock_closes_it(self) -> None:
        profile = _daily_profile_schedule()
        scheduled_open = self._ventilation_kwh(
            NaturalVentilationConfig(mode="scheduled", schedule=profile, close_on_hvac=False)
        )
        scheduled_interlocked = self._ventilation_kwh(
            NaturalVentilationConfig(mode="scheduled", schedule=profile, close_on_hvac=True)
        )
        no_vent = self._ventilation_kwh(NaturalVentilationConfig(mode="no_vent"))
        assert scheduled_open < no_vent - 100.0
        assert scheduled_interlocked == pytest.approx(no_vent)

    def test_blueprint_set_natural_ventilation_drives_the_keyword_physics(self) -> None:
        """The blueprint path runs the same physics as the keyword path: a
        dwelling built after ``set_natural_ventilation`` matches the
        equivalent ``from_hpxml`` dwelling's ventilation load bit for bit and
        sits well below the no-vent baseline."""
        from hares import DwellingBlueprint, SimulationConfig

        blueprint = DwellingBlueprint.from_hpxml(
            self.HPXML,
            self.SCHEDULE,
            self.WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=1,
            config=SimulationConfig(
                start_time="2023-01-01T00:00:00-07:00",
                duration=24 * 3600,
                time_res=3600,
                metrics=True,
            ),
        )
        blueprint.set_natural_ventilation(
            NaturalVentilationConfig(
                mode="forced_open", open_fraction=1.0, close_on_hvac=False
            )
        )
        built_dwelling = blueprint.build()
        built_dwelling.initialize()
        built = built_dwelling.simulate().metrics
        assert built is not None and built.envelope_loads_kwh is not None
        built_kwh = built.envelope_loads_kwh.ventilation_kwh

        keyword = self._ventilation_kwh(
            NaturalVentilationConfig(
                mode="forced_open", open_fraction=1.0, close_on_hvac=False
            )
        )
        assert built_kwh == keyword, (
            "the blueprint-built dwelling must run the keyword path's physics "
            f"bit for bit, got {built_kwh} against {keyword} kWh"
        )
        no_vent = self._ventilation_kwh(NaturalVentilationConfig(mode="no_vent"))
        assert built_kwh < no_vent - 100.0, (
            f"the blueprint's open windows must add ventilation load against "
            f"the {no_vent} kWh no-vent baseline, got {built_kwh}"
        )

    def test_pickle_preserves_a_blueprint_natural_ventilation_mutation(self):
        """The settings read back at blueprint build reach the pickle rebuild."""
        import pickle

        from hares import DwellingBlueprint, SimulationConfig

        blueprint = DwellingBlueprint.from_hpxml(
            self.HPXML,
            self.SCHEDULE,
            self.WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=SimulationConfig(
                start_time="2023-01-01T00:00:00-07:00",
                duration=3600,
                time_res=3600,
            ),
        )
        blueprint.set_natural_ventilation(
            NaturalVentilationConfig(
                mode="forced_open", open_fraction=1.0, close_on_hvac=False
            )
        )
        dwelling = blueprint.build()
        dwelling.initialize()

        resumed = pickle.loads(pickle.dumps(dwelling))

        natural_ventilation = resumed.resolved_model()["natural_ventilation"]
        assert natural_ventilation is not None
        assert natural_ventilation["mode"] == "forced_open"
        assert natural_ventilation["open_fraction"] == 1.0
        assert natural_ventilation["close_on_hvac"] is False

    def test_observe_only_natural_ventilation_report_selection_does_not_panic(self):
        """Observe-only natural-ventilation columns return a catchable error
        (or are excluded from patterns) in default builds rather than panicking."""
        from hares import Destination, Dwelling, ReportSpec, Selection, SimulationConfig

        observe_col = "Natural Ventilation Effective Open Fraction"

        with pytest.raises(Exception, match="observe") as named_exc:
            Dwelling.from_hpxml(
                self.HPXML,
                self.SCHEDULE,
                self.WEATHER,
                defaults=str(HARES_DEFAULTS),
                config=SimulationConfig(
                    start_time="2023-01-01T00:00:00-07:00",
                    duration=3600,
                    time_res=3600,
                    reports=[
                        ReportSpec(
                            "nv_named",
                            Selection.named([observe_col]),
                            Destination.memory(),
                        )
                    ],
                ),
            )
        assert isinstance(named_exc.value, Exception)

        with pytest.raises(Exception, match="matches no variable"):
            Dwelling.from_hpxml(
                self.HPXML,
                self.SCHEDULE,
                self.WEATHER,
                defaults=str(HARES_DEFAULTS),
                config=SimulationConfig(
                    start_time="2023-01-01T00:00:00-07:00",
                    duration=3600,
                    time_res=3600,
                    reports=[
                        ReportSpec(
                            "nv_pattern",
                            Selection.pattern("Natural Ventilation Effective*"),
                            Destination.memory(),
                        )
                    ],
                ),
            )

        dw = Dwelling.from_hpxml(
            self.HPXML,
            self.SCHEDULE,
            self.WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=SimulationConfig(
                start_time="2023-01-01T00:00:00-07:00",
                duration=3600,
                time_res=3600,
                reports=[
                    ReportSpec(
                        "all",
                        Selection.pattern("*"),
                        Destination.memory(),
                    )
                ],
            ),
        )
        dw.initialize()
        result = dw.simulate()
        table = result.reports[0].table()
        assert observe_col not in table.columns


class TestAssembledLiveRetrofits:
    """Combined mid-run state-preserving retrofits beside central HVAC, open
    operable windows, a mid-run EV and portable heater, and evolving metrics."""

    @staticmethod
    def _active_range(name: str, fuel_type):
        from hares import CookingRange

        return CookingRange(
            name,
            fuel_type=fuel_type,
            active_power_w=1_500.0,
            active_duration_s=12.0 * 3600.0,
            cooldown_duration_s=900.0,
            sensible_gain_fraction=0.0,
            latent_gain_fraction=0.0,
        )

    @staticmethod
    def _active_dryer(name: str, fuel_type):
        from hares import ClothesDryer

        return ClothesDryer(
            name,
            fuel_type=fuel_type,
            active_power_w=2_500.0,
            active_duration_s=12.0 * 3600.0,
            sensible_gain_fraction=0.0,
            latent_gain_fraction=0.0,
        )

    @staticmethod
    def _activate(dw, name: str):
        from hares import ControlSignal, OperatingMode

        dw.apply_control(name, ControlSignal.mode_override(OperatingMode.On))
        dw.step()
        dw.apply_control(name, ControlSignal.mode_override_release())
        dw.step()

    def test_preserved_retrofits_portable_heater_windows_and_evolving_metrics(self):
        from conftest import reports_for

        import hares
        from hares import (
            EV,
            Battery,
            ChargingLevel,
            EvDriverMode,
            FuelType,
            HeatPumpWH,
            PortableHeater,
            SimulationConfig,
        )

        cfg = SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=12 * 3600,
            time_res=900,
            master_seed=0,
            metrics=True,
            reports=reports_for(8),
            warmup=None,
        )
        dw = make_dwelling(
            sim_config=cfg,
            natural_ventilation=NaturalVentilationConfig(
                mode="forced_open", open_fraction=1.0, close_on_hvac=False
            ),
        )

        range_name = "Cooking Range"
        dryer_name = "Clothes Dryer"
        dw.replace_equipment(
            range_name, self._active_range(range_name, FuelType.Gas)
        )
        self._activate(dw, range_name)
        dw.replace_equipment(
            dryer_name, self._active_dryer(dryer_name, FuelType.Gas)
        )
        self._activate(dw, dryer_name)

        water_heater = next(
            eq.name for eq in dw.equipment() if eq.descriptor.end_use == hares.EndUse.WATER_HEATING
        )
        battery_capacity_j = 10.0 * 3.6e6
        ev_capacity_j = 60.0 * 3.6e6
        dw.add_battery(
            Battery(
                "Assembled Battery",
                capacity_j=battery_capacity_j,
                initial_soc=0.6,
                bms_mode="Manual",
                standby_power_w=0.0,
                self_discharge_pct_per_day=0.0,
            )
        )
        dw.add_ev(
            EV(
                "Assembled EV",
                capacity_j=ev_capacity_j,
                max_charging_power_w=1_800.0,
                charging_level=ChargingLevel.L1,
                charger_capacity_va=1_800.0,
                initial_soc=0.35,
                battery_temp_c=20.0,
                heater_power_w=0.0,
                driver_mode=EvDriverMode.Manual,
            )
        )
        for _ in range(2):
            dw.step()

        water_heater_donor = _equipment_telemetry(dw, water_heater)["tank_avg_temp_c"]
        battery_donor = _equipment_telemetry(dw, "Assembled Battery")
        ev_donor = _equipment_telemetry(dw, "Assembled EV")
        range_state = _equipment_telemetry(dw, range_name)["state"]
        dryer_phase = _equipment_telemetry(dw, dryer_name)["cycle_phase"]
        assert range_state == 1.0
        assert dryer_phase > 0.0
        battery_energy_donor = battery_donor["soc"] * battery_capacity_j

        dw.replace_equipment(
            water_heater,
            HeatPumpWH(
                water_heater,
                autosize=True,
                cop=2.5,
                setpoint_c=45.0,
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
            ),
            transfer_state=True,
        )
        assert _equipment_telemetry(dw, water_heater)["tank_avg_temp_c"] == pytest.approx(
            water_heater_donor, abs=1e-12
        )

        expanded_capacity_j = 15.0 * 3.6e6
        dw.replace_equipment(
            "Assembled Battery",
            Battery(
                "Assembled Battery",
                capacity_j=expanded_capacity_j,
                initial_soc=0.4,
                bms_mode="Manual",
            ),
            transfer_state=True,
        )
        expected_soc = (
            battery_energy_donor + 0.4 * (expanded_capacity_j - battery_capacity_j)
        ) / expanded_capacity_j
        battery_after = _equipment_telemetry(dw, "Assembled Battery")
        assert battery_after["soc"] == pytest.approx(expected_soc, rel=1e-12, abs=1e-12)
        assert battery_after["capacity_fade_pct"] == 0.0

        dw.replace_equipment(
            "Assembled EV",
            EV(
                "Assembled EV",
                capacity_j=ev_capacity_j,
                max_charging_power_w=7_200.0,
                charging_level=ChargingLevel.L2,
                charger_capacity_va=7_200.0,
                initial_soc=0.9,
                battery_temp_c=5.0,
                heater_power_w=0.0,
                driver_mode=EvDriverMode.Manual,
            ),
            transfer_state=True,
        )
        ev_after = _equipment_telemetry(dw, "Assembled EV")
        assert ev_after["soc"] == ev_donor["soc"]
        assert ev_after["battery_temp_c"] == ev_donor["battery_temp_c"]

        dw.replace_equipment(
            range_name,
            self._active_range(range_name, FuelType.Electric),
            transfer_state=True,
        )
        assert _equipment_telemetry(dw, range_name)["state"] == range_state
        dw.replace_equipment(
            dryer_name,
            self._active_dryer(dryer_name, FuelType.Electric),
            transfer_state=True,
        )
        assert _equipment_telemetry(dw, dryer_name)["cycle_phase"] == dryer_phase

        dw.add_ev(
            EV(
                "Joining EV",
                capacity_j=ev_capacity_j,
                initial_soc=0.5,
                charging_level=ChargingLevel.L2,
                max_charging_power_w=7_200.0,
                charger_capacity_va=7_200.0,
                battery_temp_c=20.0,
                heater_power_w=0.0,
            )
        )
        dw.add_equipment(
            PortableHeater(
                "Assembled Portable",
                rated_power_w=1_500.0,
                radiant_fraction=0.25,
                initial_on=True,
                zone_id=1,
            )
        )
        furnace = next(
            eq.name
            for eq in dw.equipment()
            if eq.descriptor.end_use == hares.EndUse.HVAC_HEATING
            and eq.descriptor.equipment_type == "Gas Furnace"
        )
        dw.apply_control(
            furnace, hares.ControlSignal.thermal_setpoint(heat_c=22.0, cool_c=30.0)
        )

        saw_hvac_heat = False
        for _ in range(3):
            step = dw.step()
            saw_hvac_heat = saw_hvac_heat or step["hvac_heating_w"] > 0.0
            heater = next(
                eq for eq in dw.equipment() if eq.name == "Assembled Portable"
            )
            assert heater.core_output.electric_w == pytest.approx(1_500.0)
            assert heater.core_output.operating_mode == "Heating"
        assert saw_hvac_heat, "central HVAC runs beside the portable heater"
        assert "Joining EV" in dw.equipment_names()

        result = dw.simulate()
        table = result.reports[0].table()
        assert "Assembled Portable Electric Power (kW)" not in table.columns
        assert not any(
            column.startswith("Assembled Portable ") for column in table.columns
        ), "the report schema stays frozen at step zero while the roster evolves"
        nv_gain = table["Natural Ventilation Heat Gain - Indoor (W)"].to_list()
        plug_loads = table["Plug Loads End Use Electric Power (kW)"].to_list()
        hvac_electric = table["HVAC Heating End Use Electric Power (kW)"].to_list()
        hvac_delivered = table["HVAC Heating Delivered (W)"].to_list()
        # Six production steps ran before the portable heater joined: two for
        # each active appliance setup and two for the joining battery and EV.
        joined_after_step = 6
        active_rows = [
            i
            for i, value in enumerate(plug_loads)
            if i >= joined_after_step and value >= 1.5 - 1e-9
        ]
        assert active_rows, "the portable heater's 1.5 kW load reaches plug loads"
        assert any(abs(nv_gain[i]) > 0.0 for i in active_rows), (
            "operable windows stay open while the portable heater runs"
        )
        assert any(value > 0.0 for value in hvac_delivered)

        metrics = result.metrics
        assert metrics is not None, "metrics=True records the run metrics"
        per_end_use = metrics.total_energy_kwh.per_end_use
        for end_use in ("battery", "ev", "plug_loads", "hvac_heating"):
            assert end_use in per_end_use, f"evolved metrics carry {end_use}: {per_end_use}"
        per_end_use_sum = sum(per_end_use.values())
        net = metrics.total_energy_kwh.net_energy_kwh
        assert per_end_use_sum == pytest.approx(net, rel=1e-9, abs=1e-9)
        portable_kwh_floor = len(active_rows) * 1.5 * (900.0 / 3600.0)
        assert per_end_use["plug_loads"] >= portable_kwh_floor - 1e-9

        hvac_electric_kwh = sum(hvac_electric) * (900.0 / 3600.0)
        hvac_delivered_kwh = sum(hvac_delivered) * (900.0 / 3600.0) / 1_000.0
        if hvac_electric_kwh > 0.0:
            assert metrics.efficiency.hvac_heating_cop == pytest.approx(
                hvac_delivered_kwh / hvac_electric_kwh, rel=1e-9, abs=1e-12
            )
        else:
            assert metrics.efficiency.hvac_heating_cop is None
