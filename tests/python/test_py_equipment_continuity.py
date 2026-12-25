"""Live equipment state continuity through the Python equipment replacement entrance."""

import json
import math

import pytest
from conftest import equipment_telemetry, make_dwelling

import hares
from hares._hares import HaresEquipmentError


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
    donor = equipment_telemetry(dw, target)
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
    preserved = equipment_telemetry(dw, target)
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
    fresh = equipment_telemetry(dw, target)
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
    preserved = equipment_telemetry(dw, target)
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

    preserved = equipment_telemetry(dw, target)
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
    donor = equipment_telemetry(dw, target)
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
    preserved = equipment_telemetry(dw, target)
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
    fresh = equipment_telemetry(dw, target)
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
    donor = equipment_telemetry(dw, target)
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
    preserved = equipment_telemetry(dw, target)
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
    fresh = equipment_telemetry(dw, target)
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
    assert equipment_telemetry(dw, target)["state"] == 1.0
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
    assert equipment_telemetry(dw, target)["cycle_phase"] == 1.0
    return dw


def test_replace_cooking_range_preserve_transfers_cycle_and_scales_phase_clock():
    dw = _active_gas_cooking_range_dwelling()
    target = "Cooking Range"
    donor = equipment_telemetry(dw, target)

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
    preserved = equipment_telemetry(dw, target)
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
        assert equipment_telemetry(dw, target)["state"] == 1.0
    dw.step()
    assert equipment_telemetry(dw, target)["state"] == 2.0, (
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
    fresh = equipment_telemetry(fresh_dw, target)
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
    donor = equipment_telemetry(dw, target)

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
    preserved = equipment_telemetry(dw, target)
    assert preserved["cycle_phase"] == donor["cycle_phase"] == 1.0, (
        "the heat-pump dryer immediately reports the preserved cycle phase"
    )

    # The donor carries 900 of 3600 s (25%) elapsed; on the 1800 s
    # replacement that is 450 s: the first 900 s step stays in phase 1, the
    # second runs out the phase, and the third publishes the idle cycle.
    for _ in range(2):
        step = dw.step()
        assert math.isfinite(step["net_electric_power_w"])
        assert equipment_telemetry(dw, target)["cycle_phase"] == 1.0
    dw.step()
    assert equipment_telemetry(dw, target)["cycle_phase"] == 0.0, (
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
    fresh = equipment_telemetry(fresh_dw, target)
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
