"""End-to-end Python tests for electrical sub-buses and UPS bypass mode.

The tests drive the assembled system through the real ``Dwelling`` entry
point: a dwelling whose loads and sources are wired to non-main
``electrical_bus_id`` sub-buses behind an inline UPS. They prove the
premise totals account for every bus, a utility outage drops the unbacked
main bus while a backed sub-bus keeps serving its load, an immediate
switchover energizes the backed bus on the outage's own step, the
per-bus state and conditional output columns read the same source of
truth, and the pass-through limit fails closed before storage commits.
"""

from __future__ import annotations

from array import array
from typing import Any

import pytest
from conftest import make_dwelling, reports_for

from hares import (
    EV,
    Battery,
    ControlSignal,
    GridServiceConfig,
    IslandTransfer,
    SimulationConfig,
)
from hares._hares import HaresEquipmentError, HaresSimulationError

# The bus-1 load draws its full configured charging power while its pack is
# warm and below its target, so the sub-bus has a deterministic draw.
SUB_BUS_LOAD_W = 2000.0
# The inline UPS's declared bypass ceiling, comfortably above the bus-1 load.
DEFAULT_PASS_THROUGH_LIMIT_W = 5000.0


def _sub_bus_ev(name: str = "SubEv") -> EV:
    return EV(
        name,
        capacity_j=2.7e8,
        max_charging_power_w=SUB_BUS_LOAD_W,
        electrical_bus_id=1,
        initial_soc=0.2,
        battery_temp_c=20.0,
    )


def _whole_home_battery(name: str = "WholeHome") -> Battery:
    """A battery on the main bus with no scope: it backs every declared bus."""
    return Battery(
        name,
        capacity_j=1.0e8,
        max_charge_w=5000.0,
        max_discharge_w=5000.0,
        initial_soc=0.8,
    )


def _inline_ups(
    *,
    pass_through_limit_w: float = DEFAULT_PASS_THROUGH_LIMIT_W,
    name: str = "Ups",
) -> Battery:
    """A DC-coupled hybrid UPS in bypass mode backing only bus 1.

    The shared inverter rides the dwelling's resolved electrical service;
    the nested ``dc_pv`` block makes it a hybrid.
    """
    return Battery(
        name,
        capacity_j=5.0e7,
        max_charge_w=5000.0,
        max_discharge_w=5000.0,
        initial_soc=0.8,
        backed_buses=[1],
        bypass_mode=True,
        pass_through_limit_w=pass_through_limit_w,
        bypass_efficiency=0.95,
        bypass_charge_limit_w=0.0,
        island_transfer=IslandTransfer.immediate(20.0),
        bms_mode="Manual",
        dc_pv={"capacity_w": 4000.0, "tilt_deg": 20.0, "azimuth_deg": 180.0},
        inverter_ac_limit_w=5000.0,
    )


def _make_sub_bus_dwelling(
    *,
    pass_through_limit_w: float = DEFAULT_PASS_THROUGH_LIMIT_W,
) -> Any:
    """A dwelling with an HPXML load on the main bus, a charging EV on bus 1,
    a whole-home battery, and an inline bypass UPS backing bus 1."""
    cfg = SimulationConfig(
        start_time="2019-07-01T12:00:00",
        duration=900,
        time_res=60,
        master_seed=0,
        metrics=True,
        reports=reports_for(0),
        grid=GridServiceConfig(service="north_america_split_phase"),
    )
    dw = make_dwelling(sim_config=cfg)
    dw.add_ev(_sub_bus_ev())
    dw.add_battery(_whole_home_battery())
    dw.add_battery(_inline_ups(pass_through_limit_w=pass_through_limit_w))
    return dw


def _bus(dw: Any, bus_id: int) -> dict[str, Any]:
    buses = dw.latest_env()["grid_buses"]
    return next(b for b in buses if b["bus_id"] == bus_id)


def _soc(dw: Any, name: str) -> float:
    equipment = next(eq for eq in dw.equipment() if eq.name == name)
    return float(equipment.telemetry()["soc"])


class TestSingleBusUnchanged:
    """A legacy single-bus StepLag dwelling keeps its environment dict and
    output schema unchanged: no ``grid_buses`` key and no bus columns."""

    def test_latest_env_omits_grid_buses(self) -> None:
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.step()
        assert "grid_buses" not in dw.latest_env()

    def test_catalogue_and_frame_emit_no_bus_columns(self) -> None:
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.step()
        result = dw.finish()
        names = [variable.name for variable in result.catalogue.variables()]
        assert not any(
            name.startswith(("Bus ", "Island Component ")) for name in names
        ), names
        frame = result.reports[0].table()
        assert not any(
            column.startswith(("Bus ", "Island Component "))
            for column in frame.columns
        ), frame.columns


class TestMultiBusUpsOutageCycle:
    """The assembled sub-bus system through utility-up, immediate switchover,
    whole-home island, UPS-only island, and utility recovery."""

    def test_buses_are_reported_before_the_first_step(self) -> None:
        dw = _make_sub_bus_dwelling()
        env = dw.latest_env()
        assert [b["bus_id"] for b in env["grid_buses"]] == [0, 1]
        assert all(
            bus["energized"] and bus["voltage_pu"] == 1.0
            for bus in env["grid_buses"]
        )

    def test_building_state_restore_keeps_declared_buses_addressable(self) -> None:
        donor = _make_sub_bus_dwelling()
        donor.step()
        checkpoint = bytes(donor.save_state())

        restored = _make_sub_bus_dwelling()
        restored.restore_building_state(checkpoint)

        assert _bus(restored, 1) == {
            "bus_id": 1,
            "voltage_pu": 1.0,
            "energized": True,
            "islanded": False,
            "energized_fraction": 1.0,
        }
        restored.load_state(bytes(restored.save_state()))

    def test_full_cycle(self) -> None:
        dw = _make_sub_bus_dwelling()

        # Utility up: both buses are energized and the premise meters both.
        dw.step()
        up = dw.latest_env()["grid_buses"]
        assert [b["bus_id"] for b in up] == [0, 1]
        assert all(b["energized"] for b in up)
        assert all(not b["islanded"] for b in up)
        assert dw.telemetry().grid_interchange_w == pytest.approx(
            dw.telemetry().total_power_w
        )

        # Immediate switchover: the UPS energizes bus 1 on the outage's own
        # step, for the fraction after the declared delay. The whole-home
        # source is StepLag, so the main bus waits one step.
        dw.set_grid_voltage(0.0)
        dw.step()
        main = _bus(dw, 0)
        sub = _bus(dw, 1)
        assert main["energized"] is False
        assert sub["energized"] is True
        assert sub["islanded"] is True
        assert 0.0 < sub["energized_fraction"] < 1.0

        # Whole-home island: the main source forms its island one step later,
        # and both buses are live.
        dw.step()
        assert _bus(dw, 0)["energized"] is True
        assert _bus(dw, 0)["islanded"] is True
        assert _bus(dw, 1)["energized"] is True
        assert dw.telemetry().grid_interchange_w == 0.0

        # UPS-only island: stop the whole-home source, and only bus 1 stays
        # live on the UPS's stored energy. The control lands on the next step.
        dw.apply_control("WholeHome", ControlSignal.grid_connect(connected=False))
        dw.step()
        dw.step()
        assert _bus(dw, 0)["voltage_pu"] == 0.0
        assert _bus(dw, 0)["energized"] is False
        assert _bus(dw, 1)["energized"] is True
        assert dw.telemetry().islanded is True

        # Utility recovery closes the island and both buses re-energize.
        dw.set_grid_voltage(1.0)
        dw.step()
        recovered = dw.latest_env()["grid_buses"]
        assert all(b["energized"] for b in recovered)
        assert dw.telemetry().islanded is False

    def test_observation_plan_matches_sub_bus_island_telemetry(self) -> None:
        """A sub-bus-only island has the same meaning on both read paths."""
        dw = _make_sub_bus_dwelling()
        dw.set_grid_voltage(0.0)
        dw.step()
        assert _bus(dw, 0)["energized"] is False
        assert _bus(dw, 1)["islanded"] is True

        observation = array("d", [0.0])
        dw.observe_into(dw.observation_plan(["islanded"]), observation)

        assert dw.telemetry().islanded is True
        assert observation[0] == 1.0

    def test_conditional_columns_record_the_per_bus_state(self) -> None:
        dw = _make_sub_bus_dwelling()
        dw.step()
        dw.set_grid_voltage(0.0)
        dw.step()
        dw.step()
        result = dw.finish()
        frame = result.reports[0].table()

        for column in (
            "Bus 0 Net Active Power (kW)",
            "Bus 0 Net Reactive Power (kVAR)",
            "Bus 0 Voltage (pu)",
            "Bus 0 Energized (bool)",
            "Bus 1 Net Active Power (kW)",
            "Bus 1 Net Reactive Power (kVAR)",
            "Bus 1 Voltage (pu)",
            "Bus 1 Energized (bool)",
        ):
            assert column in frame.columns, column

        variable = result.catalogue["Bus 1 Switchover Unserved Energy (J)"]
        assert variable.unit == "J"
        assert variable.kind == "energy"
        assert variable.aggregation == "sum"
        assert variable.sampling == "interval-total"

        # The transfer unserved energy lands on the outage's first step
        # (row 1) and nowhere else, and bus 1 stays energized while the
        # unbacked main bus reads de-energized.
        switch = frame["Bus 1 Switchover Unserved Energy (J)"].to_list()
        assert switch[0] == 0.0
        assert switch[1] > 0.0
        assert all(value == 0.0 for value in switch[2:])
        assert frame["Bus 1 Energized (bool)"].to_list()[1] == 1.0
        assert frame["Bus 0 Energized (bool)"].to_list()[1] == 0.0

    def test_sub_bus_only_island_emits_component_imbalance_columns(self) -> None:
        """A sub-bus-only source forms its own island component, so the
        per-component imbalance columns appear beside the per-bus columns."""
        dw = make_dwelling(duration_s=900, time_res_s=60)
        dw.add_ev(_sub_bus_ev())
        dw.add_battery(
            Battery(
                "SubBattery",
                capacity_j=5.0e7,
                max_charge_w=5000.0,
                max_discharge_w=5000.0,
                initial_soc=0.8,
                backed_buses=[1],
            )
        )
        dw.step()
        dw.set_grid_voltage(0.0)
        dw.step()
        dw.step()
        result = dw.finish()
        names = [variable.name for variable in result.catalogue.variables()]
        assert "Island Component 0 Unserved Power (W)" in names
        assert "Island Component 1 Unserved Power (W)" in names
        assert "Island Component 1 Excess Power (W)" in names


class TestPassThroughLimit:
    """A downstream overload is a run-stopping invariant breach, not an
    equipment failure the generic rollback budget can absorb."""

    def test_overload_fails_closed_before_soc_mutation(self) -> None:
        dw = _make_sub_bus_dwelling(pass_through_limit_w=1000.0)
        soc_before = _soc(dw, "Ups")

        with pytest.raises(HaresSimulationError, match="pass_through_limit"):
            dw.step()

        assert _soc(dw, "Ups") == soc_before, (
            "the failed step must not mutate the UPS state of charge"
        )


class TestSwitchoverFit:
    """A switchover delay that cannot complete within one timestep fails
    closed at assembly, naming the delay, the timestep, and the fallback."""

    def test_delay_longer_than_the_timestep_is_rejected(self) -> None:
        dw = make_dwelling(duration_s=300, time_res_s=60)
        with pytest.raises(HaresEquipmentError, match="switchover_ms"):
            dw.add_battery(
                Battery(
                    "TooSlow",
                    capacity_j=5.0e7,
                    backed_buses=[1],
                    bypass_mode=True,
                    island_transfer=IslandTransfer.immediate(70_000.0),
                    bms_mode="Manual",
                )
            )
        assert "TooSlow" not in dw.equipment_names()


class TestDynamicBusMutations:
    """Roster changes may target an already-declared bus and fail closed on
    an undeclared one, leaving the roster unchanged."""

    def test_add_on_a_declared_bus_succeeds(self) -> None:
        dw = _make_sub_bus_dwelling()
        dw.step()
        dw.add_ev(_sub_bus_ev(name="LateSubEv"))
        assert "LateSubEv" in dw.equipment_names()
        dw.step()

    def test_remove_a_sub_bus_load_succeeds(self) -> None:
        dw = _make_sub_bus_dwelling()
        dw.step()
        dw.remove_equipment("SubEv")
        assert "SubEv" not in dw.equipment_names()
        dw.step()

    def test_replace_on_a_declared_bus_succeeds(self) -> None:
        dw = _make_sub_bus_dwelling()
        dw.step()
        dw.replace_equipment("SubEv", _sub_bus_ev(name="SubEv"))
        assert "SubEv" in dw.equipment_names()
        dw.step()
        by_name = {eq.name: eq.electrical_bus_id for eq in dw.equipment()}
        assert by_name["SubEv"] == 1

    def test_add_on_an_undeclared_bus_is_rejected(self) -> None:
        dw = _make_sub_bus_dwelling()
        dw.step()
        with pytest.raises(HaresEquipmentError, match="LateSubEv"):
            dw.add_ev(
                EV(
                    "LateSubEv",
                    capacity_j=2.7e8,
                    max_charging_power_w=SUB_BUS_LOAD_W,
                    electrical_bus_id=2,
                )
            )
        assert "LateSubEv" not in dw.equipment_names()

    def test_replace_with_an_undeclared_bus_leaves_the_original(self) -> None:
        dw = _make_sub_bus_dwelling()
        dw.step()
        with pytest.raises(HaresEquipmentError):
            dw.replace_equipment(
                "SubEv",
                Battery(
                    "Replacement",
                    capacity_j=5.0e7,
                    backed_buses=[2],
                    bms_mode="Manual",
                ),
            )
        assert "SubEv" in dw.equipment_names()
        assert "Replacement" not in dw.equipment_names()
        dw.step()

    def test_spec_backed_mutation_uses_a_declared_bus_and_fails_closed(self) -> None:
        from hares import ElectricResistanceWH

        def water_heater(name: str, bus: int) -> ElectricResistanceWH:
            return ElectricResistanceWH(
                name,
                tank_volume_m3=0.19,
                uniform_energy_factor=0.95,
                heating_capacity_w=4500.0,
                zone_id=1,
                avg_water_draw_l_per_day=150.0,
                electrical_bus_id=bus,
            )

        dw = _make_sub_bus_dwelling()
        dw.step()
        dw.add_equipment(water_heater("Backed Spec WH", 1))
        backed = next(
            eq for eq in dw.equipment() if eq.name == "Backed Spec WH"
        )
        assert backed.electrical_bus_id == 1
        dw.step()

        with pytest.raises(HaresEquipmentError, match="Late Spec WH"):
            dw.add_equipment(water_heater("Late Spec WH", 2))
        assert "Late Spec WH" not in dw.equipment_names()
        assert "Backed Spec WH" in dw.equipment_names()
        dw.step()


class TestFactoryBusWiring:
    """The common equipment factories expose ``electrical_bus_id`` and the
    runtime equipment reports the bus it is wired to."""

    def test_equipment_reports_its_resolved_bus(self) -> None:
        dw = _make_sub_bus_dwelling()
        dw.step()
        by_name = {eq.name: eq.electrical_bus_id for eq in dw.equipment()}
        assert by_name["Ups"] == 0
        assert by_name["SubEv"] == 1

    def test_hvac_factory_places_equipment_on_a_sub_bus(self) -> None:
        from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER

        from hares import DwellingBlueprint, ElectricResistanceWH

        blueprint = DwellingBlueprint.from_hpxml(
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
        blueprint.add_equipment(
            ElectricResistanceWH(
                "Backed Water Heater",
                tank_volume_m3=0.19,
                uniform_energy_factor=0.95,
                heating_capacity_w=4500.0,
                zone_id=1,
                avg_water_draw_l_per_day=200.0,
                electrical_bus_id=1,
            )
        )
        dwelling = blueprint.build()
        dwelling.initialize()
        backed = [
            eq for eq in dwelling.equipment() if eq.electrical_bus_id == 1
        ]
        assert len(backed) == 1, [
            (eq.name, eq.electrical_bus_id) for eq in dwelling.equipment()
        ]
