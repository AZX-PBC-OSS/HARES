"""Tests for EV archetype presets (DER-010)."""

import pytest
from conftest import make_dwelling

from hares import EV, ChargingLevel, EvArchetypeId, VehicleId

ARCHETYPE_IDS = EvArchetypeId.archetype_catalog()


class TestEvArchetypeId:
    def test_catalog_has_12_archetypes(self):
        assert len(ARCHETYPE_IDS) == 12

    @pytest.mark.parametrize("aid", ARCHETYPE_IDS)
    def test_from_str_round_trips(self, aid):
        assert EvArchetypeId.from_str(str(aid)) == aid

    def test_from_str_case_insensitive(self):
        assert EvArchetypeId.from_str("daily_commuter_l2") == EvArchetypeId.daily_commuter_l2()
        assert EvArchetypeId.from_str("DAILY_COMMUTER_L2") == EvArchetypeId.daily_commuter_l2()

    def test_repr(self):
        assert "DailyCommuterL2" in repr(EvArchetypeId.daily_commuter_l2())

    def test_from_str_invalid_raises(self):
        with pytest.raises(ValueError):
            EvArchetypeId.from_str("nonexistent_archetype")


class TestFromVehicleWithArchetype:
    @pytest.mark.parametrize("aid", ARCHETYPE_IDS)
    def test_all_archetypes_create_valid_ev(self, aid):
        ev = EV.from_vehicle_with_archetype(VehicleId.tesla_model_y_lr(), aid)
        assert ev.capacity_j is not None and ev.capacity_j > 0
        assert ev.max_charging_power_w is not None and ev.max_charging_power_w > 0

    def test_l1_archetype_preserves_level_and_caps_power(self):
        ev = EV.from_vehicle_with_archetype(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l1(),
        )
        assert ev.charging_level == ChargingLevel.L1
        assert ev.max_charging_power_w == 1800

    def test_l1_archetype_explicit_power_override_preserves_level(self):
        ev = EV.from_vehicle_with_archetype(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l1(),
            max_charging_power_w=3680.0,
        )
        assert ev.charging_level == ChargingLevel.L1
        assert ev.max_charging_power_w == 3680.0

    def test_l2_archetype_preserves_level_and_vehicle_power(self):
        ev = EV.from_vehicle_with_archetype(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l2(),
        )
        assert ev.charging_level == ChargingLevel.L2
        assert ev.max_charging_power_w == 11500


class TestAddEvWithDriver:
    def test_creates_both_ev_and_actor(self):
        dw = make_dwelling()
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l2(),
            seed=42,
        )
        names = dw.equipment_names()
        assert any("Tesla Model Y" in n for n in names)

    def test_l1_archetype_sets_runtime_charging_level(self):
        dw = make_dwelling(duration_s=60, time_res_s=60)
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l1(),
            seed=42,
        )

        dw.step()
        ev = next(eq for eq in dw.equipment() if eq.name == "Tesla Model Y LR AWD")
        assert ev.telemetry()["charging_level"] == 1.0

    def test_steps_without_error(self):
        dw = make_dwelling(duration_s=600, time_res_s=60)
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.chevy_bolt_ev(),
            EvArchetypeId.wfh_occasional(),
            seed=7,
        )
        for _ in dw.timesteps():
            pass

    def test_cold_derated_pack_uses_supply_aware_driver_estimate(self):
        import math

        from conftest import HARES_DEFAULTS, HPXML, ROOT, SCHEDULE

        from hares import ControlSignal, Dwelling, EvConnectionState, SimulationConfig

        weather = ROOT / "tests/fixtures/resstock/2024.2/weather/G5500710.epw"
        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            str(weather),
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3720,
                time_res=60,
                master_seed=0,
                metrics=False,
            ),
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
        )
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.chevy_bolt_ev(),
            EvArchetypeId.daily_commuter_l2(),
            seed=42,
        )

        # Put the real equipment into a low-SOC, disconnected state, then
        # reconnect it before the driver decision whose estimate we read.
        vehicle = EV.chevy_bolt_ev()
        assert vehicle.capacity_j is not None
        capacity_j = vehicle.capacity_j
        ev_name = vehicle.name
        dw.apply_control(ev_name, ControlSignal.ev_plug_in(EvConnectionState.Disconnected))
        for _ in range(60):
            dw.apply_control(
                ev_name,
                ControlSignal.ev_drive(energy_j=0.6 * capacity_j / 60.0),
            )
            dw.step()
        equipment = next(eq for eq in dw.equipment() if eq.name == ev_name)
        pack_temp_c = equipment.telemetry()["battery_temp_c"]
        assert equipment.telemetry()["charge_derate"] == 0.0
        equipment_telemetry = dw.telemetry().equipment()
        soc_before = equipment_telemetry["soc"][equipment_telemetry["names"].index(ev_name)]
        ambient_c = dw.telemetry().zone()["outdoor_temp_c"]
        assert 0.0 <= soc_before < 0.9

        dw.apply_control(ev_name, ControlSignal.ev_plug_in(EvConnectionState.HomePluggedIn))
        dw.step()
        needed = dw.telemetry().actors()[f"EvDriver:{ev_name}"]["needed_charge_hours"]

        # Independent two-term calculation from the vehicle's nameplate
        # defaults and the state the actor observed before the reconnected step.
        efficiency = 0.9
        threshold_derate = 0.5
        assert vehicle.max_charging_power_w is not None
        max_charge_w = vehicle.max_charging_power_w
        thermal_mass = capacity_j / 3.6e6 * 6.4 * 1000.0
        ua = 5.0 * (capacity_j / (13.5 * 3.6e6)) ** (2.0 / 3.0)
        heater_w = min(5000.0, efficiency * (max_charge_w * (1.0 - threshold_derate)))
        net_heat_w = heater_w - ua * max(5.0 - ambient_c, 0.0)
        preheat_h = thermal_mass * max(5.0 - pack_temp_c, 0.0) / net_heat_w / 3600.0
        hold_h = (0.9 - soc_before) * capacity_j / (
            max_charge_w * efficiency * threshold_derate
        ) / 3600.0
        expected = math.ceil((preheat_h + hold_h) * 60.0) / 60.0
        assert needed == pytest.approx(expected, abs=1e-9)

    def test_deterministic_with_same_seed(self):
        results = []
        for _ in range(2):
            dw = make_dwelling(duration_s=600, time_res_s=60)
            dw.initialize()
            dw.add_ev_with_driver(
                VehicleId.tesla_model_y_lr(),
                EvArchetypeId.daily_commuter_l2(),
                seed=123,
            )
            df = dw.simulate().reports[0].table()
            results.append(df)
        assert results[0].equals(results[1])


class TestCustomConstructionStillWorks:
    def test_custom_ev_independent_of_archetypes(self):
        ev = EV("CustomEV", capacity_j=360000000, max_charging_power_w=7200)
        assert ev.name == "CustomEV"
        assert ev.capacity_j == 360000000


class TestEvFullDayCycle:
    def test_ev_full_day_cycle(self):
        dw = make_dwelling(duration_s=1500 * 60, time_res_s=60)
        dw.initialize()
        # The archetype's day roll decides driving days (DailyCommuterL2
        # drives on about half of them); the roll draws from the driver's
        # key material, the configured seed mixed with the dwelling's
        # building id, so a seed's roll is what that derivation makes it.
        # Seed 2 rolls a driving day under it, which is what the full
        # cycle below walks.
        dw.add_ev_with_driver(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l2(),
            seed=2,
        )

        soc_values: list[float] = []
        for _ in dw.timesteps():
            dw.step()
            telem = dw.telemetry()
            eq = telem.equipment()
            names: list[str] = eq["names"]
            socs: list[float] = eq["soc"]
            for i, name in enumerate(names):
                if "Tesla Model Y" in name and i < len(socs):
                    soc_values.append(socs[i])
                    break

        assert len(soc_values) > 0, "no SOC telemetry recorded"
        assert all(0.0 <= s <= 1.0 for s in soc_values), (
            f"SOC out of [0, 1]: min={min(soc_values):.4f}, max={max(soc_values):.4f}"
        )
        assert soc_values[0] != soc_values[-1], (
            f"SOC did not change over simulation: {soc_values[0]:.4f} -> {soc_values[-1]:.4f}"
        )
        min_soc = min(soc_values)
        assert min_soc < soc_values[0], (
            f"SOC never decreased (no driving discharge): min={min_soc:.4f}, "
            f"initial={soc_values[0]:.4f}"
        )
