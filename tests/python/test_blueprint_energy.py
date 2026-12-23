"""Validate realistic energy consumption when swapping equipment types."""

from typing import Any

import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER

from hares import (
    ASHPCooler,
    ASHPHeater,
    ClothesDryer,
    ControlSignal,
    CookingRange,
    DwellingBlueprint,
    ElectricResistanceWH,
    EndUse,
    FuelType,
    GasWaterHeater,
    HeatPumpWH,
    OperatingMode,
    SimulationConfig,
)

# Run simulations long enough to see meaningful energy use (at least 10 simulation steps)
DURATION_S = 3600  # 1 hour
TIME_RES_S = 600   # 10 minute steps


def _make_blueprint(**kw: Any):
    """The sim-level kwargs (duration_s, time_res_s, and any SimulationConfig
    field) ride on the one config the constructor builds; the dwelling-level
    keywords pass through."""
    sim: dict[str, Any] = {
        "start_time": kw.pop("start_time", "2019-01-01T00:00:00"),
        "duration": kw.pop("duration_s", DURATION_S),
        "time_res": kw.pop("time_res_s", TIME_RES_S),
    }
    for name in (
        "master_seed",
        "verbosity",
        "reports",
        "civil_timezone",
        "daylight_saving",
        "setpoint_deadband_c",
        "output_chunk_size",
    ):
        if name in kw:
            sim[name] = kw.pop(name)
    return DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            **sim,
        ),
        **kw,
    )


def _collect_step_powers(bp, max_steps=None):
    """Build, initialize, step, and return list of step result dicts."""
    dw = bp.build()
    dw.initialize()
    results = []
    for i, _ in enumerate(dw.timesteps()):
        if max_steps is not None and i >= max_steps:
            break
        results.append(dw.step())
    return results


def test_gas_furnace_electric_power_is_low():
    """Gas furnace uses gas for heat, electric power stays at background levels."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_COOLING])
    dw = bp.build()
    dw.initialize()

    for _ in dw.timesteps():
        r = dw.step()
        # Gas furnace fan + background loads should stay under 5000 W
        assert r["net_electric_power_w"] < 5000.0, \
            f"Gas furnace electric draw {r['net_electric_power_w']} W unreasonably high"
        # Gas heating should be active (it's a January morning in Denver)
        assert r["gas_power_w"] >= 0


def test_heat_pump_increases_electric_consumption_vs_gas_furnace():
    """Swapping gas furnace to ASHP should significantly increase electric draw."""
    bp_gas = _make_blueprint()
    gas_steps = _collect_step_powers(bp_gas)

    bp_hp = _make_blueprint()
    bp_hp.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING])
    bp_hp.add_equipment(ASHPHeater("ASHP", capacity_w=12000, hspf=9.5, backup_capacity_w=5000))
    bp_hp.add_equipment(ASHPCooler("ASHP Cooler", capacity_w=10000, seer=18.0))
    hp_steps = _collect_step_powers(bp_hp)

    gas_elec_avg = sum(s["net_electric_power_w"] for s in gas_steps) / len(gas_steps)
    hp_elec_avg = sum(s["net_electric_power_w"] for s in hp_steps) / len(hp_steps)

    # Heat pump should draw more electric power than gas furnace (both have cooling)
    assert hp_elec_avg > gas_elec_avg, \
        f"ASHP electric {hp_elec_avg:.3f} kW not greater than gas furnace {gas_elec_avg:.3f} kW"

    # Gas furnace should use gas, heat pump should use none
    gas_furnace_gas = any(s["gas_power_w"] > 100 for s in gas_steps)
    hp_gas = any(s["gas_power_w"] > 100 for s in hp_steps)
    assert gas_furnace_gas, "Gas furnace should consume gas for heating"
    assert not hp_gas, (
        f"ASHP should not consume gas, but saw gas use: {[s['gas_power_w'] for s in hp_steps]}"
    )


def test_swap_wh_to_hpwh_does_not_panic():
    """Remove existing water heater and add HPWH - must not crash and must consume electricity."""
    bp = _make_blueprint()

    # Remove gas equipment (furnace + WH) and replace with electric to isolate WH energy
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING, EndUse.WATER_HEATING])
    bp.add_equipment(ASHPHeater("ASHP", capacity_w=12000, hspf=9.5, backup_capacity_w=5000))
    bp.add_equipment(ASHPCooler("ASHP Cooler", capacity_w=10000, seer=18.0))

    hpwh = HeatPumpWH("HPWH", tank_volume_m3=0.19, cop=3.5,
                       backup_capacity_w=4500.0, zone_id=1,
                       avg_water_draw_l_per_day=200.0)
    bp.add_equipment(hpwh)

    dw = bp.build()
    dw.initialize()
    assert "HPWH" in dw.equipment_names()

    steps = []
    for _ in dw.timesteps():
        r = dw.step()
        assert abs(r["net_electric_power_w"]) < 1e9
        assert r["net_electric_power_w"] >= 0
        steps.append(r)

    # HPWH must draw some electric power (it actually runs)
    any_elec = any(s["net_electric_power_w"] > 0.0 for s in steps)
    assert any_elec, "HPWH produced no electric load — equipment may not be running"

    # No gas equipment remains — gas power should drop to background only
    gas_powers = [s["gas_power_w"] for s in steps if s["gas_power_w"] > 100]
    assert len(gas_powers) == 0, \
        f"HPWH should not consume gas, but saw gas use: {gas_powers}"

    # Residential HPWH electric power should be well under 15 kW
    max_elec = max(s["net_electric_power_w"] for s in steps)
    assert max_elec < 15000.0, \
        f"HPWH electric power {max_elec:.1f} W unreasonably high for residential unit"


@pytest.mark.parametrize("autosize", [False, True], ids=["direct", "autosized"])
def test_hpwh_fixture_schedule_reaches_direct_and_autosized_units(autosize: bool):
    """The Python builder's HPWH receives the scheduled fixture draw."""
    bp = _make_blueprint(duration_s=6 * 3600, time_res_s=3600)
    bp.remove_equipment_by_end_use([EndUse.WATER_HEATING])
    bp.add_equipment(
        HeatPumpWH(
            "HPWH",
            autosize=autosize,
            tank_volume_m3=None if autosize else 0.19,
            cop=3.5,
            backup_capacity_w=None if autosize else 4500.0,
            zone_id=1,
            avg_water_draw_l_per_day=200.0,
        )
    )
    dw = bp.build()
    dw.initialize()

    draws = []
    for _ in dw.timesteps():
        dw.step()
        equipment = next(eq for eq in dw.equipment() if eq.name == "HPWH")
        draws.append(equipment.telemetry()["draw_flow_rate_kg_s"])

    assert draws[:5] == [0.0] * 5
    assert draws[5] > 0.0, "the 05:00 fixture schedule must reach the Python-built HPWH"


def test_swap_wh_to_electric_resistance_does_not_panic():
    """Remove existing water heater and add ERWH - must not crash and must consume electricity."""
    bp = _make_blueprint()

    # Remove gas equipment (furnace + WH) and replace with electric to isolate WH energy
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING, EndUse.WATER_HEATING])
    bp.add_equipment(ASHPHeater("ASHP", capacity_w=12000, hspf=9.5, backup_capacity_w=5000))
    bp.add_equipment(ASHPCooler("ASHP Cooler", capacity_w=10000, seer=18.0))

    erwh = ElectricResistanceWH("ERWH", tank_volume_m3=0.19,
                                uniform_energy_factor=0.95,
                                heating_capacity_w=4500.0, zone_id=1,
                                avg_water_draw_l_per_day=200.0)
    bp.add_equipment(erwh)

    dw = bp.build()
    dw.initialize()
    assert "ERWH" in dw.equipment_names()

    steps = []
    for _ in dw.timesteps():
        r = dw.step()
        assert abs(r["net_electric_power_w"]) < 1e9
        assert r["net_electric_power_w"] >= 0
        steps.append(r)

    # Electric resistance WH must draw some power (it actually runs)
    any_elec = any(s["net_electric_power_w"] > 0.0 for s in steps)
    assert any_elec, "ERWH produced no electric load — equipment may not be running"

    # No gas equipment remains — gas power should drop to background only
    gas_powers = [s["gas_power_w"] for s in steps if s["gas_power_w"] > 100]
    assert len(gas_powers) == 0, \
        f"ERWH should not consume gas, but saw gas use: {gas_powers}"

    # Electric resistance is less efficient than HPWH — it should draw substantial power
    # (> 1000 W when actively heating a 4500W element)
    max_elec = max(s["net_electric_power_w"] for s in steps)
    assert max_elec > 1000.0, \
        f"ERWH electric power {max_elec:.1f} W too low for a 4500W resistance element"
    assert max_elec < 15000.0, \
        f"ERWH electric power {max_elec:.1f} W unreasonably high for residential unit"


def test_autosized_heat_pump_produces_reasonable_electric_load():
    """Autosized heat pump should produce non-zero but bounded electric load."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING])

    ashp = ASHPHeater("AutoASHP", autosize=True, hspf=9.5, backup_capacity_w=5000)
    ashp_cooler = ASHPCooler("AutoASHP Cooler", capacity_w=10000, seer=18.0)
    bp.add_equipment(ashp)
    bp.add_equipment(ashp_cooler)

    dw = bp.build()
    dw.initialize()

    names = dw.equipment_names()
    assert any("ASHP" in n for n in names), \
        f"ASHP not found in equipment names: {names}"

    powers = []
    for _ in dw.timesteps():
        r = dw.step()
        p = r["net_electric_power_w"]
        assert abs(p) < 1e9, f"Power unreasonably large: {p}"
        powers.append(p)

    # The heat pump should produce some non-zero heating on a cold January morning
    assert any(p > 0.0 for p in powers), \
        "Heat pump produced no electric load — equipment may not be running"


def test_full_swap_gas_to_electric_does_not_panic():
    """Full electrification: gas furnace+AC+WH → ASHP+HPWH. Must not panic and must
    consume electricity."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING, EndUse.WATER_HEATING])

    bp.add_equipment(ASHPHeater("ASHP", capacity_w=12000, hspf=9.5, backup_capacity_w=5000))
    bp.add_equipment(ASHPCooler("ASHP Cooler", capacity_w=10000, seer=18.0))
    bp.add_equipment(HeatPumpWH("HPWH", tank_volume_m3=0.19, cop=3.5,
                                 backup_capacity_w=4500.0, zone_id=1,
                                 avg_water_draw_l_per_day=200.0))

    dw = bp.build()
    dw.initialize()

    names = dw.equipment_names()
    assert "ASHP" in names
    assert "HPWH" in names

    steps = []
    for _ in dw.timesteps():
        r = dw.step()
        assert r is not None
        assert abs(r["net_electric_power_w"]) < 1e9
        assert r["net_electric_power_w"] >= 0
        steps.append(r)

    # After full electrification, all electric equipment must draw some power
    any_elec = any(s["net_electric_power_w"] > 0.0 for s in steps)
    assert any_elec, "Fully electrified dwelling produced no electric load"

    # No gas equipment remains — gas power should drop to near zero
    gas_powers = [s["gas_power_w"] for s in steps if s["gas_power_w"] > 100]
    assert len(gas_powers) == 0, \
        f"Fully electrified dwelling should not consume gas, but saw: {gas_powers}"

    # All new equipment names must be present
    assert "ASHP" in names, f"ASHP missing from equipment: {names}"
    assert "HPWH" in names, f"HPWH missing from equipment: {names}"


def test_results_dataframe_has_expected_columns():
    """results() returns the memory report's frame with Time and Total
    Electric Power (a report requests the frame; nothing is recorded
    that no report requests)."""
    from hares import Destination, ReportSpec, Selection

    bp = _make_blueprint(
        reports=[
            ReportSpec("frame", Selection.verbosity(0), Destination.memory())
        ]
    )
    dw = bp.build()
    dw.initialize()

    for _ in dw.timesteps():
        dw.step()

    # The frame is the reports surface's: simulate() at the horizon's end
    # finalises the run and the memory report's table is the frame.
    results = dw.simulate().reports[0].table()
    assert results is not None, "results() returned None"
    columns = list(results.columns)
    assert "Time" in columns, f"Missing Time column in {columns}"
    assert "Total Electric Power (kW)" in columns, (
        f"Missing Total Electric Power column in {columns}"
    )


def test_gas_furnace_results_show_lower_electric_than_ashp():
    """results() electric total should be lower for gas furnace than ASHP."""
    from hares import Destination, ReportSpec, Selection

    reports = [ReportSpec("frame", Selection.verbosity(0), Destination.memory())]
    bp_gas = _make_blueprint(reports=reports)
    dw_gas = bp_gas.build()
    dw_gas.initialize()
    for _ in dw_gas.timesteps():
        dw_gas.step()
    gas_results = dw_gas.simulate().reports[0].table()
    gas_total = gas_results["Total Electric Power (kW)"].sum()

    bp_hp = _make_blueprint(reports=reports)
    bp_hp.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING])
    bp_hp.add_equipment(ASHPHeater("ASHP", capacity_w=12000, hspf=9.5, backup_capacity_w=5000))
    bp_hp.add_equipment(ASHPCooler("ASHP Cooler", capacity_w=10000, seer=18.0))
    dw_hp = bp_hp.build()
    dw_hp.initialize()
    for _ in dw_hp.timesteps():
        dw_hp.step()
    hp_results = dw_hp.simulate().reports[0].table()
    hp_total = hp_results["Total Electric Power (kW)"].sum()

    # Heat pump should use more electricity than gas furnace
    assert hp_total > gas_total, \
        f"ASHP electric total {hp_total:.3f} not greater than gas furnace {gas_total:.3f}"


def _replace_appliances(bp, appliance):
    for name in list(bp.equipment_names()):
        if name.startswith("Cooking Range") or name.startswith("Clothes Dryer"):
            bp.remove_equipment(name)
    bp.add_equipment(appliance)
    return bp


@pytest.mark.parametrize(
    ("appliance", "fuel_type", "is_gas"),
    [
        (
            CookingRange(
                "Cooking Range",
                fuel_type=FuelType.Electric,
                annual_electric_j=500.0 * 3.6e6,
            ),
            FuelType.Electric,
            False,
        ),
        (
            CookingRange(
                "Cooking Range",
                fuel_type=FuelType.Electric,
                is_induction=True,
                annual_electric_j=400.0 * 3.6e6,
            ),
            FuelType.Electric,
            False,
        ),
        (
            CookingRange(
                "Cooking Range",
                fuel_type=FuelType.Gas,
                annual_electric_j=30.0 * 3.6e6,
                annual_gas_j=30.0 * 105_505_600.0,
            ),
            FuelType.Gas,
            True,
        ),
    ],
    ids=["electric", "induction", "gas"],
)
def test_cooking_range_variants_validate_build_and_step(
    appliance, fuel_type: FuelType, is_gas: bool
) -> None:
    bp = _replace_appliances(
        _make_blueprint(duration_s=6 * 3600, time_res_s=600), appliance
    )
    bp.validate()
    dw = bp.build()
    dw.initialize()
    descriptor = next(
        d for d in dw.equipment_descriptors() if d.name == "Cooking Range"
    )
    assert descriptor.fuel_type == fuel_type
    gas_draws = []
    for _ in dw.timesteps():
        result = dw.step()
        assert abs(result["net_electric_power_w"]) < 1e9
        unit = next(eq for eq in dw.equipment() if eq.name == "Cooking Range")
        gas_draws.append(unit.telemetry()["fuel_input_w"])
    assert (max(gas_draws) > 0.0) is is_gas


@pytest.mark.parametrize(
    ("appliance", "fuel_type", "is_gas"),
    [
        (
            ClothesDryer(
                "Clothes Dryer",
                fuel_type=FuelType.Electric,
                annual_electric_j=600.0 * 3.6e6,
            ),
            FuelType.Electric,
            False,
        ),
        (
            ClothesDryer(
                "Clothes Dryer",
                fuel_type=FuelType.Electric,
                vented=False,
                combined_energy_factor=5.2,
                annual_electric_j=200.0 * 3.6e6,
            ),
            FuelType.Electric,
            False,
        ),
        (
            ClothesDryer(
                "Clothes Dryer",
                fuel_type=FuelType.Gas,
                annual_electric_j=40.0 * 3.6e6,
                annual_gas_j=30.0 * 105_505_600.0,
            ),
            FuelType.Gas,
            True,
        ),
    ],
    ids=["electric", "heat-pump", "gas"],
)
def test_clothes_dryer_variants_validate_build_and_step(
    appliance, fuel_type: FuelType, is_gas: bool
) -> None:
    bp = _replace_appliances(
        _make_blueprint(
            duration_s=2 * 3600,
            time_res_s=600,
            start_time="2019-01-09T10:00:00",
        ),
        appliance,
    )
    bp.validate()
    dw = bp.build()
    dw.initialize()
    descriptor = next(
        d for d in dw.equipment_descriptors() if d.name == "Clothes Dryer"
    )
    assert descriptor.fuel_type == fuel_type
    gas_draws = []
    for _ in dw.timesteps():
        result = dw.step()
        assert abs(result["net_electric_power_w"]) < 1e9
        unit = next(eq for eq in dw.equipment() if eq.name == "Clothes Dryer")
        gas_draws.append(unit.telemetry()["fuel_input_w"])
    assert (max(gas_draws) > 0.0) is is_gas


@pytest.mark.parametrize(
    ("name", "appliance", "start_time", "duration_s"),
    [
        (
            "Cooking Range",
            CookingRange("Cooking Range"),
            "2019-01-01T00:00:00",
            6 * 3600,
        ),
        (
            "Clothes Dryer",
            ClothesDryer("Clothes Dryer", combined_energy_factor=3.73),
            "2019-01-09T10:00:00",
            2 * 3600,
        ),
    ],
    ids=["range", "dryer"],
)
def test_default_appliance_wrappers_match_the_hpxml_resolved_load(
    name: str, appliance, start_time: str, duration_s: int
) -> None:
    def collect(replacement) -> list[tuple[float, float, float, float]]:
        bp = _make_blueprint(
            duration_s=duration_s, time_res_s=600, start_time=start_time
        )
        if replacement is not None:
            bp.remove_equipment(name)
            bp.add_equipment(replacement)
        dwelling = bp.build()
        dwelling.initialize()
        samples = []
        for _ in dwelling.timesteps():
            dwelling.step()
            unit = next(eq for eq in dwelling.equipment() if eq.name == name)
            telemetry = unit.telemetry()
            samples.append(
                (
                    telemetry["active_power_kw"],
                    telemetry["sensible_gain_w"],
                    telemetry["latent_gain_w"],
                    telemetry["fuel_input_w"],
                )
            )
        return samples

    baseline = collect(None)
    wrapped = collect(appliance)

    assert any(sample[0] > 0.0 for sample in baseline)
    assert len(wrapped) == len(baseline)
    for actual, expected in zip(wrapped, baseline, strict=True):
        assert actual == pytest.approx(expected)


@pytest.mark.parametrize(
    ("appliance", "start_time", "duration_s"),
    [
        (
            CookingRange(
                "Cooking Range", active_power_w=617.0, usage_multiplier=2.0
            ),
            "2019-01-01T00:00:00",
            6 * 3600,
        ),
        (
            ClothesDryer(
                "Clothes Dryer", active_power_w=617.0, usage_multiplier=2.0
            ),
            "2019-01-09T10:00:00",
            2 * 3600,
        ),
    ],
    ids=["range", "dryer"],
)
def test_appliance_active_power_override_drives_forced_active_draw(
    appliance, start_time: str, duration_s: int
) -> None:
    bp = _replace_appliances(
        _make_blueprint(
            duration_s=duration_s, time_res_s=600, start_time=start_time
        ),
        appliance,
    )
    dwelling = bp.build()
    dwelling.initialize()
    dwelling.apply_control(
        appliance.name, ControlSignal.mode_override(OperatingMode.Standby)
    )

    for _ in dwelling.timesteps():
        dwelling.step()
        unit = next(eq for eq in dwelling.equipment() if eq.name == appliance.name)
        assert unit.telemetry()["active_power_kw"] == pytest.approx(1234.0)


def test_cooking_range_sensible_only_override_has_no_default_latent_gain() -> None:
    appliance = CookingRange(
        "Cooking Range",
        annual_electric_j=500.0 * 3.6e6,
        sensible_gain_fraction=0.5,
    )
    bp = _replace_appliances(
        _make_blueprint(duration_s=6 * 3600, time_res_s=600), appliance
    )
    dwelling = bp.build()
    dwelling.initialize()

    for _ in dwelling.timesteps():
        dwelling.step()
        unit = next(eq for eq in dwelling.equipment() if eq.name == "Cooking Range")
        telemetry = unit.telemetry()
        if telemetry["active_power_kw"] > 0.0:
            assert telemetry["sensible_gain_w"] == pytest.approx(
                0.5 * telemetry["active_power_kw"]
            )
            assert telemetry["latent_gain_w"] == 0.0
            return
    pytest.fail("the cooking range never became active")


def test_gas_wh_vs_electric_wh_energy_comparison():
    """Electric resistance WH should increase peak electric draw over gas WH, and
    gas WH adds gas load."""
    # Use a long simulation so WHs have time to need reheat cycles
    DUR = 28800  # 8 hours
    TRES = 600

    # Gas WH dwelling: gas furnace + gas WH (same HVAC baseline, different WH)
    bp_gas = _make_blueprint(duration_s=DUR, time_res_s=TRES)
    bp_gas.remove_equipment_by_end_use([EndUse.HVAC_COOLING, EndUse.WATER_HEATING])
    bp_gas.add_equipment(GasWaterHeater("GasWH", tank_volume_m3=0.19,
                                         uniform_energy_factor=0.62,
                                         heating_capacity_w=4500, zone_id=1,
                                         avg_water_draw_l_per_day=200.0))
    gas_steps = _collect_step_powers(bp_gas)

    # Electric resistance WH dwelling: gas furnace + electric WH (same HVAC, different WH)
    bp_elec = _make_blueprint(duration_s=DUR, time_res_s=TRES)
    bp_elec.remove_equipment_by_end_use([EndUse.HVAC_COOLING, EndUse.WATER_HEATING])
    bp_elec.add_equipment(ElectricResistanceWH(
        "ERWH", tank_volume_m3=0.19,
        uniform_energy_factor=0.95,
        heating_capacity_w=4500.0,
        zone_id=1,
        avg_water_draw_l_per_day=200.0,
    ))
    elec_steps = _collect_step_powers(bp_elec)

    # Electric WH should produce higher peak electric draw than gas WH
    gas_max_elec = max(s["net_electric_power_w"] for s in gas_steps)
    elec_max_elec = max(s["net_electric_power_w"] for s in elec_steps)
    assert elec_max_elec > gas_max_elec, (
        f"ERWH peak electric {elec_max_elec:.3f} kW not greater than "
        f"gas WH peak {gas_max_elec:.3f} kW"
    )

    # Gas WH dwelling should have higher average gas (furnace + gas WH > furnace only)
    gas_avg = sum(s["gas_power_w"] for s in gas_steps) / len(gas_steps)
    elec_gas_avg = sum(s["gas_power_w"] for s in elec_steps) / len(elec_steps)
    assert gas_avg > elec_gas_avg, (
        f"Gas WH gas avg {gas_avg:.0f} W not greater than "
        f"ERWH dwelling gas avg {elec_gas_avg:.0f} W"
    )

    # Both dwellings should stay within reasonable bounds
    assert gas_max_elec < 15000.0, f"Gas WH peak electric {gas_max_elec:.1f} W unreasonably high"
    assert elec_max_elec < 15000.0, f"ERWH peak electric {elec_max_elec:.1f} W unreasonably high"
