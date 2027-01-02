"""The hares public API surface: ``hares.__all__`` consistency with the
module's actual exports, and the runtime behaviour of the exported
classes and enums (construction, defaults, round trips, read-only
getters, validation errors)."""

from __future__ import annotations

from typing import Any, assert_type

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

    def test_equipment_input_unions_cover_every_equipment_wrapper(self) -> None:
        import types
        import typing

        def _flatten(alias: object) -> set[object]:
            value = getattr(alias, "__value__", alias)
            origin = typing.get_origin(value)
            if origin is typing.Union or isinstance(value, types.UnionType):
                members: set[object] = set()
                for member in typing.get_args(value):
                    members |= _flatten(member)
                return members
            return {value}

        blueprint = _flatten(hares.BlueprintEquipmentInput)
        expected_blueprint = {
            hares.GasFurnace,
            hares.ElectricFurnace,
            hares.AirConditioner,
            hares.RoomAC,
            hares.ASHPHeater,
            hares.ASHPCooler,
            hares.MSHPHeater,
            hares.MSHPCooler,
            hares.MultiHeadMiniSplit,
            hares.GSHPHeater,
            hares.GSHPCooler,
            hares.IdealHVAC,
            hares.ElectricBaseboard,
            hares.GasBoiler,
            hares.ElectricBoiler,
            hares.GasWaterHeater,
            hares.ElectricResistanceWH,
            hares.HeatPumpWH,
            hares.TanklessWaterHeater,
            hares.IndirectTank,
            hares.CookingRange,
            hares.ClothesDryer,
            hares.PortableHeater,
        }
        assert blueprint == expected_blueprint

        live_base = _flatten(hares._LiveBlueprintEquipmentInput)
        assert live_base == expected_blueprint - {hares.MultiHeadMiniSplit}

        equipment = _flatten(hares.EquipmentInput)
        assert hares.MultiHeadMiniSplit not in equipment
        assert equipment == live_base | {
            hares.Battery,
            hares.PV,
            hares.EV,
            hares.ProtocolBridge,
            hares.CustomEquipment,
        }


# ---------------------------------------------------------------------------
# Typed handles: pyright checks these against _hares.pyi, pytest executes them
# ---------------------------------------------------------------------------


class TestTypedHandles:
    """Key public handles carry the stub's exact types: pyright checks the
    ``assert_type`` calls statically against ``_hares.pyi`` and pytest
    executes the same calls and the paired runtime assertions."""

    def test_build_info_handle(self) -> None:
        info = hares.build_info()
        assert_type(info, hares.BuildInfo)
        assert_type(info.version, str)
        assert_type(info.profile, str)
        assert_type(info.features, list[str])
        assert info.version == hares.__version__, (
            "the build identity's version is the package version"
        )

    def test_process_memory_handle(self) -> None:
        memory = hares.process_memory_usage()
        assert_type(memory, hares.ProcessMemory)
        assert_type(memory.rss_bytes, int | None)
        assert_type(memory.peak_rss_bytes, int | None)
        assert_type(memory.source, str)
        assert memory.source in {"linux-proc-status", "unavailable"}
        for field in ("rss_bytes", "peak_rss_bytes", "source"):
            with pytest.raises(AttributeError):
                setattr(memory, field, 0)
        assert repr(memory).startswith("ProcessMemory(")

    def test_battery_handle(self) -> None:
        b = hares.Battery(name="b", capacity_j=18000000)
        assert_type(b, hares.Battery)
        assert_type(b.name, str)
        assert_type(b.capacity_j, float)
        assert_type(b.max_charge_w, float | None)
        assert_type(b.electrical_bus_id, int | None)
        assert_type(b.backed_buses, list[int] | None)
        assert_type(b.bypass_mode, bool)
        assert_type(b.pass_through_limit_w, float | None)
        assert_type(b.bypass_efficiency, float | None)
        assert_type(b.bypass_charge_limit_w, float | None)
        assert_type(b.island_transfer, hares.IslandTransfer)
        assert b.name == "b" and b.capacity_j == 18000000
        assert b.island_transfer == hares.IslandTransfer.step_lag()

    def test_equipment_config_parity_and_wrapper_handles(self) -> None:
        heater = hares.ASHPHeater(
            "HP",
            autosize=True,
            cop=4.0,
            hp_lockout_temp_c=9.0,
            er_lockout_temp_c=2.0,
        )
        assert_type(heater, hares.ASHPHeater)
        assert_type(heater.cop, float | None)
        assert_type(heater.hp_lockout_temp_c, float | None)
        assert_type(heater.er_lockout_temp_c, float | None)

        wh = hares.HeatPumpWH(
            "WH",
            autosize=True,
            zone_id=1,
            ua_w_per_k=2.5,
            jacket_r_value_m2_k_w=1.5,
        )
        assert_type(wh, hares.HeatPumpWH)
        assert_type(wh.ua_w_per_k, float | None)
        assert_type(wh.jacket_r_value_m2_k_w, float | None)

        gshp_heater = hares.GSHPHeater(
            "GH",
            autosize=True,
            cop=3.6,
            borehole_depth_m=60.0,
            number_of_boreholes=2,
        )
        assert_type(gshp_heater, hares.GSHPHeater)
        assert_type(gshp_heater.cop, float | None)
        assert_type(gshp_heater.borehole_depth_m, float | None)
        assert_type(gshp_heater.number_of_boreholes, int | None)
        assert_type(gshp_heater.secondary_pf, hares.SecondaryMotorPf | None)

        gshp_cooler = hares.GSHPCooler(
            "GC",
            autosize=True,
            eer=20.0,
            pump_loop_depth_m=60.0,
        )
        assert_type(gshp_cooler, hares.GSHPCooler)
        assert_type(gshp_cooler.eer, float | None)
        assert_type(gshp_cooler.pump_loop_depth_m, float | None)

        cooking_range = hares.CookingRange(
            "Range",
            fuel_type=hares.FuelType.Electric,
            is_induction=True,
            annual_electric_j=500.0 * 3.6e6,
        )
        assert_type(cooking_range, hares.CookingRange)
        assert_type(cooking_range.fuel_type, hares.FuelType)
        assert_type(cooking_range.is_induction, bool)
        assert_type(cooking_range.annual_electric_j, float | None)

        dryer = hares.ClothesDryer(
            "Dryer",
            fuel_type=hares.FuelType.Electric,
            vented=False,
            combined_energy_factor=5.2,
        )
        assert_type(dryer, hares.ClothesDryer)
        assert_type(dryer.vented, bool)
        assert_type(dryer.combined_energy_factor, float | None)
        assert_type(dryer.fuel_type, hares.FuelType)

    def test_island_transfer_handle(self) -> None:
        lag = hares.IslandTransfer.step_lag()
        imm = hares.IslandTransfer.immediate(20.0)
        assert_type(lag, hares.IslandTransfer)
        assert_type(imm, hares.IslandTransfer)
        assert_type(lag.switchover_ms, float | None)
        assert_type(imm.is_immediate, bool)
        assert lag.switchover_ms is None and lag.is_immediate is False
        assert imm.switchover_ms == 20.0 and imm.is_immediate is True

    def test_control_signal_handle(self) -> None:
        sig = hares.ControlSignal.power_setpoint(active_power_w=3000.0)
        assert_type(sig, hares.ControlSignal)
        d = sig.to_dict()
        assert_type(d, dict[str, Any])
        assert d["active_power_w"] == 3000.0

    def test_equipment_declaration_handles(self) -> None:
        caps = hares.CoreCapabilities.from_list(["ELECTRIC", "HAS_MODE"])
        assert_type(caps, hares.CoreCapabilities)
        assert_type(hares.CoreCapabilities.none(), hares.CoreCapabilities)
        assert_type(
            hares.CoreCapabilities.ELECTRIC | hares.CoreCapabilities.HAS_MODE,
            hares.CoreCapabilities,
        )
        assert hares.CoreCapabilities.ELECTRIC in caps

        port = hares.PortDeclaration.electrical(bus_id=0)
        assert_type(port, hares.PortDeclaration)
        assert_type(port.port_type, hares.PortType)
        assert_type(port.zone, int | None)
        assert_type(port.electrical_bus_id, int | None)
        assert_type(port.fluid_type, hares.FluidType | None)
        assert_type(hares.PortType.Thermal, hares.PortType)
        assert_type(hares.PortDirection.Source, hares.PortDirection)
        assert_type(hares.ThermalCategory.InternalGain, hares.ThermalCategory)

        field = hares.TelemetryField("efficiency", "fraction", "ratio")
        assert_type(field, hares.TelemetryField)
        assert_type(field.name, str)
        assert_type(field.unit, str)
        assert_type(field.kind, str)
        assert_type(field.aggregation, str | None)
        assert_type(field.across_homes, str | None)
        assert_type(field.sampling, str)
        assert_type(field.nullable, bool)
        assert_type(field.enum_labels, list[str] | None)
        assert_type(field.description, str)

        descriptor = hares.EquipmentDescriptor(
            name="Plant",
            end_use=hares.EndUse.OTHER,
            equipment_type="PyPlant",
            core_capabilities=caps,
            telemetry_fields=[field],
        )
        assert_type(descriptor, hares.EquipmentDescriptor)
        assert_type(descriptor.core_capabilities, hares.CoreCapabilities)
        assert_type(descriptor.control_capabilities, hares.ControlCapabilities)
        assert_type(descriptor.zone_type, str | None)
        assert_type(descriptor.telemetry_fields, list[hares.TelemetryField])
        assert descriptor.core_capabilities is not None

        output = hares.CoreOutput(electric_w=1000.0, electric_convention="generation")
        assert_type(output, hares.CoreOutput)
        assert_type(output.electric_w, float | None)
        assert_type(output.electric_convention, str | None)
        assert_type(output.cop, float | None)
        assert_type(output.speed_index, int | None)
        assert_type(output.thermal_output_w, float | None)
        assert output.electric_w == -1000.0

        signal = hares.Signal.charge_power_limit(max_charge_w=2500.0)
        assert_type(signal, hares.Signal)
        match signal:
            case hares.Signal.ChargePowerLimit(max_charge_w=max_charge_w):
                assert_type(max_charge_w, float | None)
                assert max_charge_w == 2500.0
            case _:
                pytest.fail("the ChargePowerLimit variant must match")

        zone_input = hares.Signal.non_hvac_zone_input(zone=3, watts=400.0)
        assert_type(zone_input, hares.Signal)
        match zone_input:
            case hares.Signal.NonHvacZoneInput(zone=zone, watts=watts):
                assert_type(zone, int)
                assert_type(watts, float)
                assert (zone, watts) == (3, 400.0)
            case _:
                pytest.fail("the NonHvacZoneInput variant must match")

        power = hares.Signal.power_setpoint(active_power_w=1500.0)
        match power:
            case hares.Signal.PowerSetpoint(active_power_w=active_power_w):
                assert_type(active_power_w, float)
                assert active_power_w == 1500.0
            case _:
                pytest.fail("the PowerSetpoint variant must match")

        released = hares.Signal.reactive_mode_release()
        assert_type(released, hares.Signal)
        match released:
            case hares.Signal.ReactiveModeRelease():
                pass
            case _:
                pytest.fail("the ReactiveModeRelease variant must match")

    def test_resolved_hvac_controller_typed_dict_handle(self) -> None:
        controller: hares.ResolvedHvacControllerDict = {
            "smart_thermostat": True,
            "line_voltage_controller": False,
            "deadband_precision_c": 1.5,
            "remote_dr_addressable": True,
        }
        assert_type(controller["smart_thermostat"], bool | None)
        assert_type(controller["line_voltage_controller"], bool | None)
        assert_type(controller["deadband_precision_c"], float)
        assert_type(controller["remote_dr_addressable"], bool | None)

    def test_hvac_controller_handles(self) -> None:
        from conftest import make_dwelling

        dwelling = make_dwelling(duration_s=300, time_res_s=60)
        controller = dwelling.hvac_controller("Gas Furnace")
        assert_type(controller, hares.ResolvedHvacControllerDict | None)
        assert controller is not None
        assert_type(controller["deadband_precision_c"], float)
        assert dwelling.hvac_controller("Electric Resistance Water Heater") is None
        changed = dwelling.update_hvac_controller("Gas Furnace", smart_thermostat=True)
        assert_type(changed, bool)
        assert changed is True
        count = dwelling.update_all_hvac_controllers(line_voltage_controller=True)
        assert_type(count, int)
        assert count == 2

    def test_duct_distribution_typed_dict_handle(self) -> None:
        from conftest import make_dwelling

        dwelling = make_dwelling(duration_s=300, time_res_s=60)
        distribution = dwelling.duct_distribution("Gas Furnace")
        assert_type(distribution, hares.DuctDistributionDict | None)
        assert distribution is not None
        assert_type(distribution["mode"], hares.DuctDistributionModeName)
        for key in (
            "effective_duct_dse",
            "served_fraction",
            "duct_loss_fraction",
            "supply_leakage_frac",
            "return_leakage_frac",
            "supply_r_m2_k_w",
            "return_r_m2_k_w",
            "supply_ua_w_k",
            "return_ua_w_k",
        ):
            assert_type(distribution[key], float)
        assert_type(distribution["fallback_served_fraction"], float | None)
        assert dwelling.duct_distribution("Electric Resistance Water Heater") is None
        dse = dwelling.update_duct_sealing("Gas Furnace", dse=0.8)
        assert_type(dse, float)
        assert dse == 0.8
        count = dwelling.seal_all_ducts(dse=0.8)
        assert_type(count, int)

    def test_resolved_electrical_service_typed_dict_handle(self) -> None:
        service: hares.ResolvedElectricalServiceDict = {
            "phase": "split_phase",
            "line_to_neutral_v": 120.0,
            "line_to_line_v": 240.0,
            "standard": "nec",
            "busbar_rule": "service_rated",
            "main_breaker_a": 100,
            "busbar_rating_a": 100,
        }
        assert_type(service["phase"], hares.ServicePhaseName)
        assert_type(service["line_to_neutral_v"], float)
        assert_type(service["line_to_line_v"], float | None)
        assert_type(service["standard"], hares.ElectricalStandardName)
        assert_type(service["busbar_rule"], hares.BusbarRuleName)
        assert_type(service["main_breaker_a"], int | None)
        assert_type(service["busbar_rating_a"], int | None)

    def test_resolved_service_read_back_is_accepted_by_mutation(self) -> None:
        from conftest import make_dwelling

        dwelling = make_dwelling()
        service: hares.ResolvedElectricalServiceDict = dwelling.resolved_model()[
            "electrical_service"
        ]

        dwelling.set_electrical_service(service)

        assert dwelling.resolved_model()["electrical_service"] == service

    def test_simulation_config_guard_handle(self) -> None:
        cfg = hares.SimulationConfig(start_time="2024-01-01T00:00:00Z", duration=3600)
        assert_type(cfg.metrics_min_hvac_runtime_fraction, float)
        assert_type(cfg.metrics_min_hvac_delivered_j, float)
        assert cfg.metrics_min_hvac_runtime_fraction == 0.01
        assert cfg.metrics_min_hvac_delivered_j == 3_600_000.0

    def test_efficiency_metrics_handle(self) -> None:
        from conftest import make_dwelling

        result = make_dwelling().simulate()
        metrics = result.metrics
        assert metrics is not None
        eff = metrics.efficiency
        assert_type(eff, hares.EfficiencyMetrics)
        assert_type(eff.hvac_cooling_seasonal_eer, float | None)
        assert_type(eff.hvac_heating_runtime_fraction, float | None)
        assert_type(eff.hvac_cooling_runtime_fraction, float | None)

    def test_natural_ventilation_config_handle(self) -> None:
        nv = hares.NaturalVentilationConfig(mode="scheduled", schedule={
            "kind": "daily_profile",
            "weekday": [0.5] * 24,
            "weekend": [0.5] * 24,
        })
        assert_type(nv, hares.NaturalVentilationConfig)
        assert_type(nv.mode, hares.NaturalVentilationModeName)
        assert_type(nv.open_fraction, float)
        assert_type(nv.schedule, hares.NaturalVentilationSchedule | None)
        assert_type(nv.close_on_hvac, bool)
        assert_type(nv.t_base_c, float | None)
        assert_type(nv.min_outdoor_temp_c, float | None)
        assert_type(nv.max_outdoor_temp_c, float | None)
        assert_type(nv.max_outdoor_humidity_ratio, float | None)
        assert_type(nv.max_ach, float)
        assert nv.mode == "scheduled" and nv.schedule is not None

    def test_custom_equipment_handles(self) -> None:
        class TypedCustomEquipment(hares.CustomEquipment):
            def descriptor(self) -> hares.EquipmentDescriptor:
                return hares.EquipmentDescriptor(
                    name="TypedPlant",
                    end_use=hares.EndUse.OTHER,
                    equipment_type="TypedPlant",
                    telemetry_fields=[hares.TelemetryField("x", "W", "power")],
                )

            def ports(self) -> list[hares.PortDeclaration]:
                return [hares.PortDeclaration.electrical()]

            def step(
                self,
                env: hares.EnvironmentView,
                dt_s: float,
                ports: hares.StepPorts,
            ) -> hares.CoreOutput:
                ports.add_electrical(active_power_w=1.0)
                self.set_output("x", 1.0)
                return hares.CoreOutput()

            def init(
                self, context: hares.EquipmentInitContext
            ) -> hares.CoreOutput | None:
                return None

        equipment = TypedCustomEquipment()
        assert_type(equipment, TypedCustomEquipment)
        assert_type(equipment.equipment_id, int)
        assert_type(equipment.name, str)
        assert_type(equipment.zone, int | None)
        assert_type(equipment.electrical_bus_id, int)
        assert_type(equipment.descriptor(), hares.EquipmentDescriptor)
        assert_type(equipment.ports(), list[hares.PortDeclaration])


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
            "add_equipment",
            "add_battery",
            "add_pv",
            "add_ev",
            "remove_equipment",
            "replace_equipment",
            "update_der",
            "update_equipment",
            "hvac_controller",
            "update_hvac_controller",
            "update_all_hvac_controllers",
            "duct_distribution",
            "update_duct_sealing",
            "seal_all_ducts",
            "queue_end_use_control",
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

    def test_hybrid_and_control_fields_default_to_none(self) -> None:
        b = hares.Battery(name="b", capacity_j=18000000)
        assert b.dc_pv is None
        assert b.inverter_ac_limit_w is None
        assert b.dc_dc_efficiency is None
        assert b.grid_forming is None
        assert b.bms_mode is None
        assert b.grid_export_rule is None

    def test_hybrid_and_control_fields_round_trip(self) -> None:
        b = hares.Battery(
            name="hybrid",
            capacity_j=18000000,
            dc_pv={"capacity_w": 4000.0, "tilt_deg": 20.0, "azimuth_deg": 180.0},
            inverter_ac_limit_w=5000.0,
            dc_dc_efficiency=0.98,
            grid_forming=False,
            bms_mode="Manual",
            grid_export_rule="SolarOnly",
        )
        assert b.inverter_ac_limit_w == 5000.0
        assert b.dc_dc_efficiency == 0.98
        assert b.grid_forming is False
        assert b.bms_mode == "Manual"
        assert b.grid_export_rule == "SolarOnly"
        dc_pv = b.dc_pv
        assert dc_pv is not None
        assert dc_pv["capacity_w"] == 4000.0
        assert dc_pv["tilt_deg"] == 20.0
        representation = repr(b)
        for field in (
            "dc_pv=",
            "inverter_ac_limit_w=5000",
            "dc_dc_efficiency=0.98",
            "grid_forming=",
            "bms_mode=",
            "grid_export_rule=",
        ):
            assert field in representation

    def test_typed_bms_mode_object_round_trips_as_a_dict(self) -> None:
        mode = {
            "SelfConsumption": {
                "min_soc": 0.1,
                "max_soc": 0.95,
                "solar_only_charging": False,
                "surplus_deadband_w": 0.0,
            }
        }
        b = hares.Battery(
            name="hybrid",
            capacity_j=18000000,
            dc_pv={"capacity_w": 4000.0},
            inverter_ac_limit_w=5000.0,
            bms_mode=mode,
        )
        assert b.bms_mode == mode

    def test_hybrid_getters_are_read_only_and_copy_on_read(self) -> None:
        b = hares.Battery(
            name="hybrid",
            capacity_j=18000000,
            dc_pv={"capacity_w": 4000.0, "tilt_deg": 20.0, "azimuth_deg": 180.0},
            inverter_ac_limit_w=5000.0,
            bms_mode={
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 0.95,
                    "solar_only_charging": False,
                }
            },
        )
        for name in (
            "dc_pv",
            "inverter_ac_limit_w",
            "dc_dc_efficiency",
            "grid_forming",
            "bms_mode",
            "grid_export_rule",
        ):
            with pytest.raises(AttributeError):
                setattr(b, name, None)

        dc_pv = b.dc_pv
        assert dc_pv is not None
        dc_pv["capacity_w"] = 1.0
        fresh_dc_pv = b.dc_pv
        assert fresh_dc_pv is not None
        assert fresh_dc_pv["capacity_w"] == 4000.0

        mode = b.bms_mode
        assert isinstance(mode, dict)
        mode["SelfConsumption"]["min_soc"] = 0.9
        fresh_mode = b.bms_mode
        assert isinstance(fresh_mode, dict)
        assert fresh_mode["SelfConsumption"]["min_soc"] == 0.1

    def test_ups_and_sub_bus_fields_default(self) -> None:
        b = hares.Battery(name="b", capacity_j=18000000)
        assert b.electrical_bus_id is None
        assert b.backed_buses is None
        assert b.bypass_mode is False
        assert b.pass_through_limit_w is None
        assert b.bypass_efficiency is None
        assert b.bypass_charge_limit_w is None
        assert b.island_transfer == hares.IslandTransfer.step_lag()

    def test_ups_and_sub_bus_fields_round_trip(self) -> None:
        b = hares.Battery(
            name="ups",
            capacity_j=18000000,
            electrical_bus_id=1,
            backed_buses=[1],
            bypass_mode=True,
            pass_through_limit_w=3000.0,
            bypass_efficiency=0.95,
            bypass_charge_limit_w=0.0,
            island_transfer=hares.IslandTransfer.immediate(20.0),
        )
        assert b.electrical_bus_id == 1
        assert b.backed_buses == [1]
        assert b.bypass_mode is True
        assert b.pass_through_limit_w == 3000.0
        assert b.bypass_efficiency == 0.95
        assert b.bypass_charge_limit_w == 0.0
        assert b.island_transfer == hares.IslandTransfer.immediate(20.0)
        assert b.island_transfer.switchover_ms == 20.0
        representation = repr(b)
        for field in (
            "backed_buses=",
            "bypass_mode=True",
            "pass_through_limit_w=3000",
            "bypass_efficiency=0.95",
            "bypass_charge_limit_w=0",
        ):
            assert field in representation

    def test_bypass_fields_without_bypass_mode_fail_closed(self) -> None:
        with pytest.raises(ValueError, match="pass_through_limit_w"):
            hares.Battery(
                name="b", capacity_j=18000000, pass_through_limit_w=3000.0
            )

    def test_catalog_factories_accept_sub_bus_and_ups_wiring(self) -> None:
        transfer = hares.IslandTransfer.immediate(20.0)
        from_prod = hares.Battery.from_product(
            hares.BatteryProductId.tesla_pw3(),
            electrical_bus_id=0,
            backed_buses=[1],
            bypass_mode=True,
            pass_through_limit_w=5000.0,
            bypass_efficiency=0.95,
            bypass_charge_limit_w=1000.0,
            island_transfer=transfer,
        )
        by_id = hares.Battery.by_product_id(
            "tesla_pw3",
            electrical_bus_id=0,
            backed_buses=[1],
            bypass_mode=True,
            pass_through_limit_w=5000.0,
            bypass_efficiency=0.95,
            bypass_charge_limit_w=1000.0,
            island_transfer=transfer,
        )
        named = hares.Battery.tesla_pw3(
            electrical_bus_id=0,
            backed_buses=[1],
            bypass_mode=True,
            pass_through_limit_w=5000.0,
            bypass_efficiency=0.95,
            bypass_charge_limit_w=1000.0,
            island_transfer=transfer,
        )
        for bat in (from_prod, by_id, named):
            assert_type(bat, hares.Battery)
            assert bat.electrical_bus_id == 0
            assert bat.backed_buses == [1]
            assert bat.bypass_mode is True
            assert bat.pass_through_limit_w == 5000.0
            assert bat.bypass_efficiency == 0.95
            assert bat.bypass_charge_limit_w == 1000.0
            assert bat.island_transfer == transfer

        with pytest.raises(ValueError, match="pass_through_limit_w"):
            hares.Battery.tesla_pw3(pass_through_limit_w=5000.0)

    @pytest.mark.parametrize(
        "factory_name",
        [
            "tesla_pw3",
            "tesla_pw2",
            "tesla_pw2_nca",
            "tesla_pw3_x2",
            "enphase_iq5p",
            "enphase_iq5p_x2",
            "enphase_iq10c",
            "franklin_apower",
            "franklin_apower2",
            "franklin_apower2_x2",
            "solaredge_home",
            "lg_resu10h",
        ],
    )
    def test_every_named_battery_factory_forwards_sub_bus_and_ups_wiring(
        self, factory_name: str
    ) -> None:
        transfer = hares.IslandTransfer.immediate(20.0)
        factory = getattr(hares.Battery, factory_name)

        battery = factory(
            electrical_bus_id=0,
            backed_buses=[1],
            bypass_mode=True,
            pass_through_limit_w=5000.0,
            bypass_efficiency=0.95,
            bypass_charge_limit_w=1000.0,
            island_transfer=transfer,
        )

        assert isinstance(battery, hares.Battery)
        assert battery.electrical_bus_id == 0
        assert battery.backed_buses == [1]
        assert battery.bypass_mode is True
        assert battery.pass_through_limit_w == 5000.0
        assert battery.bypass_efficiency == 0.95
        assert battery.bypass_charge_limit_w == 1000.0
        assert battery.island_transfer == transfer

    def test_dc_pv_rejects_ac_only_and_unknown_keys(self) -> None:
        with pytest.raises(ValueError, match="unknown field"):
            hares.Battery(
                name="b",
                capacity_j=18000000,
                dc_pv={
                    "capacity_w": 4000.0,
                    "inverter_model": {"model": "sandia", "p_dc0_w": 4200.0, "p_s0_w": 50.0},
                },
                inverter_ac_limit_w=5000.0,
            )
        with pytest.raises(ValueError, match="export_limit_w"):
            hares.Battery(
                name="b",
                capacity_j=18000000,
                dc_pv={"capacity_w": 4000.0, "export_limit_w": 1000.0},
                inverter_ac_limit_w=5000.0,
            )

    def test_hybrid_knobs_require_and_travel_with_dc_pv(self) -> None:
        with pytest.raises(ValueError, match="dc_pv requires inverter_ac_limit_w"):
            hares.Battery(name="b", capacity_j=18000000, dc_pv={"capacity_w": 4000.0})
        with pytest.raises(ValueError, match="only valid with dc_pv"):
            hares.Battery(name="b", capacity_j=18000000, inverter_ac_limit_w=5000.0)
        with pytest.raises(ValueError, match="only valid with dc_pv"):
            hares.Battery(name="b", capacity_j=18000000, dc_dc_efficiency=0.98)

    @pytest.mark.parametrize(
        ("keyword", "value", "match"),
        [
            ("inverter_ac_limit_w", 0.0, "inverter_ac_limit_w"),
            ("inverter_ac_limit_w", -1.0, "inverter_ac_limit_w"),
            ("inverter_ac_limit_w", float("nan"), "inverter_ac_limit_w"),
            ("dc_dc_efficiency", 0.0, "dc_dc_efficiency"),
            ("dc_dc_efficiency", 1.5, "dc_dc_efficiency"),
            ("dc_dc_efficiency", float("inf"), "dc_dc_efficiency"),
            ("bms_mode", 5, "bms_mode"),
            ("grid_export_rule", {"Unrestricted": {}}, "grid_export_rule"),
        ],
        ids=[
            "ac-limit-zero",
            "ac-limit-negative",
            "ac-limit-nan",
            "dc-eta-zero",
            "dc-eta-above-one",
            "dc-eta-infinite",
            "bms-mode-number",
            "grid-rule-object",
        ],
    )
    def test_invalid_hybrid_controls_raise_at_construction(
        self, keyword: str, value: Any, match: str
    ) -> None:
        kwargs: dict[str, Any] = {
            "name": "b",
            "capacity_j": 18000000,
            "dc_pv": {"capacity_w": 4000.0},
            "inverter_ac_limit_w": 5000.0,
            keyword: value,
        }
        with pytest.raises(ValueError, match=match):
            hares.Battery(**kwargs)

    def test_hybrid_rejects_inverter_capacity_va_below_ac_limit_at_construction(self) -> None:
        with pytest.raises(ValueError, match="inverter_capacity_va"):
            hares.Battery(
                name="b",
                capacity_j=18_000_000,
                dc_pv={"capacity_w": 4_000.0},
                inverter_ac_limit_w=5_000.0,
                inverter_capacity_va=1_000.0,
            )

    def test_dc_pv_soiling_accepts_standalone_and_si_spellings(self) -> None:
        from_obj = hares.Battery(
            name="b",
            capacity_j=18_000_000,
            dc_pv={
                "capacity_w": 4_000.0,
                "soiling": hares.PvSoilingConfig(
                    cleaning_threshold_mm=5.0,
                    loss_rate_per_day=0.002,
                    grace_period_days=10.0,
                    max_loss=0.25,
                    initial_loss=0.01,
                    rain_accum_hours=12.0,
                ),
            },
            inverter_ac_limit_w=5_000.0,
        )
        from_user_dict = hares.Battery(
            name="b",
            capacity_j=18_000_000,
            dc_pv={
                "capacity_w": 4_000.0,
                "soiling": {
                    "cleaning_threshold_mm": 5.0,
                    "loss_rate_per_day": 0.002,
                    "grace_period_days": 10.0,
                    "max_loss": 0.25,
                    "initial_loss": 0.01,
                    "rain_accum_hours": 12.0,
                },
            },
            inverter_ac_limit_w=5_000.0,
        )
        from_si_dict = hares.Battery(
            name="b",
            capacity_j=18_000_000,
            dc_pv={
                "capacity_w": 4_000.0,
                "soiling": {
                    "cleaning_threshold_m": 0.005,
                    "soiling_loss_rate_per_s": 0.002 / 86_400.0,
                    "grace_period_s": 10.0 * 86_400.0,
                    "max_soiling": 0.25,
                    "initial_soiling": 0.01,
                    "rain_accum_period_s": 12.0 * 3_600.0,
                },
            },
            inverter_ac_limit_w=5_000.0,
        )
        assert from_obj.dc_pv is not None
        assert from_user_dict.dc_pv == from_obj.dc_pv
        assert from_si_dict.dc_pv == from_obj.dc_pv
        soiling = from_obj.dc_pv["soiling"]
        assert soiling["cleaning_threshold_m"] == pytest.approx(0.005)
        assert soiling["rain_accum_period_s"] == pytest.approx(43_200.0)
        assert soiling["soiling_loss_rate_per_s"] == pytest.approx(0.002 / 86_400.0)

        # Partial user-unit dict defaults must match PvSoilingConfig defaults identically.
        partial_from_obj = hares.Battery(
            name="b",
            capacity_j=18_000_000,
            dc_pv={
                "capacity_w": 4_000.0,
                "soiling": hares.PvSoilingConfig(cleaning_threshold_mm=8.0),
            },
            inverter_ac_limit_w=5_000.0,
        )
        partial_from_dict = hares.Battery(
            name="b",
            capacity_j=18_000_000,
            dc_pv={
                "capacity_w": 4_000.0,
                "soiling": {"cleaning_threshold_mm": 8.0},
            },
            inverter_ac_limit_w=5_000.0,
        )
        assert partial_from_obj.dc_pv is not None
        assert partial_from_dict.dc_pv is not None
        assert partial_from_dict.dc_pv == partial_from_obj.dc_pv
        assert partial_from_dict.dc_pv["soiling"]["cleaning_threshold_m"] == pytest.approx(0.008)

        with pytest.raises(ValueError, match="unknown field"):
            hares.Battery(
                name="b",
                capacity_j=18_000_000,
                dc_pv={
                    "capacity_w": 4_000.0,
                    "soiling": {
                        "cleaning_threshold_mm": 5.0,
                        "cleaning_threshold_m": 0.005,
                    },
                },
                inverter_ac_limit_w=5_000.0,
            )

    def test_grid_export_rule_getter_canonicalizes_legacy_quoted_string(self) -> None:
        b = hares.Battery(
            name="b",
            capacity_j=18_000_000,
            grid_export_rule='"Disabled"',
        )
        assert b.grid_export_rule == "Disabled"


# ---------------------------------------------------------------------------
# Spot-check: IslandTransfer interface
# ---------------------------------------------------------------------------


class TestIslandTransferInterface:
    def test_step_lag_has_no_delay(self) -> None:
        transfer = hares.IslandTransfer.step_lag()
        assert transfer.switchover_ms is None
        assert transfer.is_immediate is False

    def test_immediate_round_trips_the_delay(self) -> None:
        transfer = hares.IslandTransfer.immediate(20.0)
        assert transfer.switchover_ms == 20.0
        assert transfer.is_immediate is True

    def test_invalid_delay_is_rejected(self) -> None:
        with pytest.raises(ValueError, match="switchover_ms"):
            hares.IslandTransfer.immediate(-1.0)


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

    def test_optics_and_inverter_options_default_to_none(self) -> None:
        pv = hares.PV(name="pv", capacity_w=4000, tilt=30.0, azimuth=180.0)
        assert pv.iam is None
        assert pv.inverter_model is None
        assert pv.export_limit_w is None
        assert pv.bifacial is None

    @pytest.mark.parametrize(
        ("keyword", "value", "expected"),
        [
            ("iam", {"model": "none"}, {"model": "none"}),
            (
                "iam",
                {"model": "martin_ruiz"},
                {"model": "martin_ruiz", "a_r": 0.16},
            ),
            (
                "iam",
                {"model": "martin_ruiz", "a_r": 0.2},
                {"model": "martin_ruiz", "a_r": 0.2},
            ),
            (
                "iam",
                {"model": "physical"},
                {
                    "model": "physical",
                    "n": 1.526,
                    "k_per_m": 4.0,
                    "thickness_m": 0.002,
                },
            ),
            (
                "iam",
                {"model": "tabulated", "points": [[0.0, 1.0], [60.0, 0.9], [90.0, 0.0]]},
                {"model": "tabulated", "points": [[0.0, 1.0], [60.0, 0.9], [90.0, 0.0]]},
            ),
            (
                "inverter_model",
                {"model": "sandia", "p_dc0_w": 4200.0, "p_s0_w": 50.0},
                {"model": "sandia", "p_dc0_w": 4200.0, "p_s0_w": 50.0, "c0_per_w": 0.0},
            ),
            (
                "inverter_model",
                {"model": "tabulated", "points": [[0.5, 0.9], [1.0, 0.95]]},
                {"model": "tabulated", "points": [[0.5, 0.9], [1.0, 0.95]]},
            ),
            ("export_limit_w", 1000.0, 1000.0),
            ("export_limit_w", 0.0, 0.0),
            ("bifacial", {"model": "none"}, {"model": "none"}),
            (
                "bifacial",
                {"model": "opposite_surface", "bifaciality_factor": 0.8},
                {
                    "model": "opposite_surface",
                    "bifaciality_factor": 0.8,
                    "rear_obstruction_factor": 1.0,
                },
            ),
            (
                "bifacial",
                {
                    "model": "ground_view_factor",
                    "bifaciality_factor": 0.8,
                    "ground_clearance_m": 1.0,
                },
                {
                    "model": "ground_view_factor",
                    "bifaciality_factor": 0.8,
                    "ground_clearance_m": 1.0,
                    "module_length_m": 1.7,
                    "rear_obstruction_factor": 1.0,
                },
            ),
        ],
        ids=[
            "iam-none",
            "iam-martin-ruiz-default",
            "iam-martin-ruiz-explicit",
            "iam-physical",
            "iam-tabulated",
            "inverter-sandia",
            "inverter-tabulated",
            "export-limit",
            "export-limit-zero",
            "bifacial-none",
            "bifacial-opposite-surface",
            "bifacial-ground-view-factor",
        ],
    )
    def test_optics_and_inverter_options_round_trip(
        self, keyword: str, value: Any, expected: object
    ) -> None:
        pv = hares.PV(
            name="pv",
            capacity_w=4000,
            tilt=30.0,
            azimuth=180.0,
            inverter_capacity_w=4000.0,
            **{keyword: value},
        )
        assert getattr(pv, keyword) == expected

    def test_optics_getters_are_read_only_and_return_copies(self) -> None:
        pv = hares.PV(
            name="pv",
            capacity_w=4000,
            tilt=30.0,
            azimuth=180.0,
            inverter_capacity_w=4000.0,
            iam={"model": "martin_ruiz"},
            inverter_model={"model": "sandia", "p_dc0_w": 4200.0, "p_s0_w": 50.0},
            export_limit_w=1000.0,
            bifacial={"model": "opposite_surface", "bifaciality_factor": 0.8},
        )

        for name in ("iam", "inverter_model", "export_limit_w", "bifacial"):
            with pytest.raises(AttributeError):
                setattr(pv, name, None)

        iam = pv.iam
        assert iam is not None
        iam["a_r"] = 0.9
        assert pv.iam == {"model": "martin_ruiz", "a_r": 0.16}

        inverter_model = pv.inverter_model
        assert inverter_model is not None
        inverter_model["p_dc0_w"] = 1.0
        assert pv.inverter_model == {
            "model": "sandia",
            "p_dc0_w": 4200.0,
            "p_s0_w": 50.0,
            "c0_per_w": 0.0,
        }

        bifacial = pv.bifacial
        assert bifacial is not None
        bifacial["bifaciality_factor"] = 0.1
        assert pv.bifacial == {
            "model": "opposite_surface",
            "bifaciality_factor": 0.8,
            "rear_obstruction_factor": 1.0,
        }

    @pytest.mark.parametrize(
        "inverter_model",
        [
            {"model": "sandia", "p_dc0_w": 4200.0, "p_s0_w": 50.0},
            {"model": "tabulated", "points": [[0.2, 0.94], [1.0, 0.96]]},
        ],
        ids=["sandia", "tabulated"],
    )
    def test_inverter_model_without_capacity_raises_at_construction(
        self, inverter_model: dict[str, object]
    ) -> None:
        with pytest.raises(ValueError, match="inverter_capacity_w"):
            hares.PV(
                name="pv",
                capacity_w=4000,
                tilt=30.0,
                azimuth=180.0,
                inverter_model=inverter_model,
            )

    def test_pv_watts_constructs_with_and_without_explicit_inverter_capacity(self) -> None:
        default_model = {
            "model": "pv_watts",
            "nominal_efficiency": 0.96,
            "dc_ac_ratio": 1.10,
        }
        pv = hares.PV(
            name="pv",
            capacity_w=5500.0,
            tilt=30.0,
            azimuth=180.0,
            inverter_model={"model": "pv_watts"},
        )
        assert pv.inverter_capacity_w is None
        assert pv.inverter_model == default_model

        explicit = hares.PV(
            name="pv",
            capacity_w=5500.0,
            tilt=30.0,
            azimuth=180.0,
            inverter_capacity_w=4000.0,
            inverter_model={"model": "pv_watts", "nominal_efficiency": 0.95, "dc_ac_ratio": 1.25},
        )
        assert explicit.inverter_capacity_w == 4000.0
        assert explicit.inverter_model == {
            "model": "pv_watts",
            "nominal_efficiency": 0.95,
            "dc_ac_ratio": 1.25,
        }

    @pytest.mark.parametrize(
        ("field", "value", "match"),
        [
            ("nominal_efficiency", 0.0, "nominal_efficiency"),
            ("nominal_efficiency", -0.1, "nominal_efficiency"),
            ("nominal_efficiency", 0.9951, "nominal_efficiency"),
            ("nominal_efficiency", float("nan"), "nominal_efficiency"),
            ("nominal_efficiency", float("inf"), "nominal_efficiency"),
            ("dc_ac_ratio", 0.0, "dc_ac_ratio"),
            ("dc_ac_ratio", 0.2, "dc_ac_ratio"),
            ("dc_ac_ratio", 2.6, "dc_ac_ratio"),
            ("dc_ac_ratio", float("nan"), "dc_ac_ratio"),
            ("dc_ac_ratio", float("inf"), "dc_ac_ratio"),
        ],
        ids=[
            "efficiency-zero",
            "efficiency-negative",
            "efficiency-above-first-law-bound",
            "efficiency-nan",
            "efficiency-infinite",
            "ratio-zero",
            "ratio-below-window",
            "ratio-above-window",
            "ratio-nan",
            "ratio-infinite",
        ],
    )
    def test_pv_watts_rejects_invalid_parameters_at_construction(
        self, field: str, value: float, match: str
    ) -> None:
        with pytest.raises(ValueError, match=match):
            hares.PV(
                name="pv",
                capacity_w=5500.0,
                tilt=30.0,
                azimuth=180.0,
                inverter_model={"model": "pv_watts", field: value},
            )

    @pytest.mark.parametrize(
        "inverter_capacity_w",
        [0.0, -1.0, float("nan"), float("inf")],
        ids=["zero", "negative", "nan", "infinite"],
    )
    def test_inverter_model_rejects_invalid_capacity_at_construction(
        self, inverter_capacity_w: float
    ) -> None:
        with pytest.raises(ValueError, match="inverter_capacity_w"):
            hares.PV(
                name="pv",
                capacity_w=4000,
                tilt=30.0,
                azimuth=180.0,
                inverter_capacity_w=inverter_capacity_w,
                inverter_model={"model": "sandia", "p_dc0_w": 4200.0, "p_s0_w": 50.0},
            )

    @pytest.mark.parametrize(
        ("keyword", "value", "match"),
        [
            ("iam", [], "model"),
            ("inverter_model", [], "model"),
            ("bifacial", [], "model"),
            ("export_limit_w", "1000", "export_limit_w"),
            ("iam", {"model": "dormer"}, "unknown variant"),
            ("iam", {"model": "martin_ruiz", "a_r": 1.5}, "a_r"),
            ("iam", {"model": "martin_ruiz", "extra": 1}, "unknown field"),
            ("iam", {"model": "physical", "n": 0.5}, "n must be"),
            ("iam", {"model": "tabulated", "points": [[60.0, 0.9]]}, "points"),
            (
                "bifacial",
                {"model": "opposite_surface", "bifaciality_factor": 0.0},
                "bifaciality_factor",
            ),
            (
                "bifacial",
                {
                    "model": "ground_view_factor",
                    "bifaciality_factor": 0.8,
                    "ground_clearance_m": -1.0,
                },
                "ground_clearance_m",
            ),
            (
                "inverter_model",
                {"model": "sandia", "p_dc0_w": 3000.0, "p_s0_w": 50.0},
                "p_dc0_w",
            ),
            (
                "inverter_model",
                {
                    "model": "sandia",
                    "p_dc0_w": 4200.0,
                    "p_s0_w": 50.0,
                    "extra": 1,
                },
                "unknown field",
            ),
            ("bifacial", {"model": "none", "extra": 1}, "unknown field"),
            ("export_limit_w", -1.0, "export_limit_w"),
            ("export_limit_w", float("nan"), "export_limit_w"),
            ("export_limit_w", float("inf"), "export_limit_w"),
        ],
        ids=[
            "iam-wrong-container-type",
            "inverter-wrong-container-type",
            "bifacial-wrong-container-type",
            "export-wrong-scalar-type",
            "iam-unknown-model",
            "iam-a-r-out-of-range",
            "iam-unknown-key",
            "iam-refractive-index",
            "iam-single-point",
            "bifacial-factor-out-of-range",
            "bifacial-negative-clearance",
            "inverter-dc-below-rating",
            "inverter-unknown-key",
            "bifacial-unknown-key",
            "export-negative",
            "export-nan",
            "export-infinite",
        ],
    )
    def test_invalid_optics_or_inverter_options_raise_at_construction(
        self, keyword: str, value: Any, match: str
    ) -> None:
        with pytest.raises(ValueError, match=match):
            hares.PV(
                name="pv",
                capacity_w=4000,
                tilt=30.0,
                azimuth=180.0,
                inverter_capacity_w=4000.0,
                **{keyword: value},
            )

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

    def test_catalog_factories_accept_electrical_bus_id(self) -> None:
        from_veh = hares.EV.from_vehicle(
            hares.VehicleId.tesla_model_y_lr(),
            electrical_bus_id=1,
        )
        with_arch = hares.EV.from_vehicle_with_archetype(
            hares.VehicleId.tesla_model_y_lr(),
            hares.EvArchetypeId.daily_commuter_l1(),
            electrical_bus_id=1,
        )
        by_id = hares.EV.by_vehicle_id(
            "tesla_model_y_lr",
            electrical_bus_id=1,
        )
        named = hares.EV.tesla_model_y_lr(electrical_bus_id=1)
        for ev in (from_veh, with_arch, by_id, named):
            assert_type(ev, hares.EV)
            assert ev.electrical_bus_id == 1

    @pytest.mark.parametrize(
        "factory_name",
        [
            "tesla_model_y_lr",
            "tesla_model_y_sr",
            "tesla_model_3_lr",
            "chevy_bolt_ev",
            "chevy_bolt_euv",
            "ford_mache_sr",
            "ford_mache_er",
            "ford_lightning_er",
            "hyundai_ioniq5_lr",
            "nissan_leaf30",
            "jeep_4xe",
            "toyota_rav4_prime",
            "chevy_volt_gen1",
        ],
    )
    def test_every_named_vehicle_factory_forwards_electrical_bus_id(
        self, factory_name: str
    ) -> None:
        factory = getattr(hares.EV, factory_name)

        ev = factory(
            driver_mode=hares.EvDriverMode.Manual,
            electrical_bus_id=1,
        )

        assert isinstance(ev, hares.EV)
        assert ev.driver_mode == hares.EvDriverMode.Manual
        assert ev.electrical_bus_id == 1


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


# ---------------------------------------------------------------------------
# Public surface: the international grid-code, electrical-service, ZIP and
# secondary-motor-PF types
# ---------------------------------------------------------------------------


class TestInternationalSurface:
    """The grid-code, electrical-service, ZIP and secondary-motor-PF symbols
    are exported and their runtime TypedDicts carry the documented keys."""

    NAMES = [
        "ZipOverride",
        "SecondaryMotorPf",
        "ElectricalService",
        "ResolvedElectricalServiceDict",
        "BranchCircuit",
        "Der1547Settings",
        "Der1547Overrides",
        "VoltVarSettings",
        "VoltWattSettings",
        "VoltVarCurveDict",
        "VoltWattCurveDict",
        "ResolvedDer1547Dict",
        "ResolvedEquipmentDict",
        "ResolvedHvacControllerDict",
        "ResolvedParameterDict",
        "GridCodeName",
        "Der1547CategoryName",
        "DroopPowerReferenceName",
        "ElectricalServiceName",
        "ServicePhaseName",
        "ElectricalStandardName",
        "BusbarRuleName",
        "AmpacityStandardName",
        "required_service_ampacity",
    ]

    TYPED_DICT_KEYS = {
        "ZipOverride": {"zp", "ip", "pp", "zq", "iq", "pq", "pf", "v0"},
        "SecondaryMotorPf": {"fan", "pump"},
        "ElectricalService": {
            "line_to_neutral_v",
            "standard",
            "phase",
            "line_to_line_v",
            "busbar_rule",
            "main_breaker_a",
            "busbar_rating_a",
        },
        "ResolvedElectricalServiceDict": {
            "phase",
            "line_to_neutral_v",
            "line_to_line_v",
            "standard",
            "busbar_rule",
            "main_breaker_a",
            "busbar_rating_a",
        },
        "BranchCircuit": {
            "breaker_a",
            "voltage_v",
            "phase_count",
            "continuous_derate",
        },
        "Der1547Settings": {
            "category",
            "grid_code",
            "overrides",
            "volt_var",
            "volt_watt",
            "priority",
        },
        "VoltVarSettings": {
            "v1_pu",
            "v2_pu",
            "v3_pu",
            "v4_pu",
            "q1_pu",
            "q2_pu",
            "q3_pu",
            "q4_pu",
            "open_loop_response_time_s",
            "q_at_night",
        },
        "VoltWattSettings": {
            "v1_pu",
            "v2_pu",
            "p1_pu",
            "p2_pu",
            "open_loop_response_time_s",
        },
        "VoltVarCurveDict": {
            "v1_pu",
            "v2_pu",
            "v3_pu",
            "v4_pu",
            "q1_pu",
            "q2_pu",
            "q3_pu",
            "q4_pu",
            "open_loop_response_time_s",
            "q_at_night",
        },
        "VoltWattCurveDict": {
            "v1_pu",
            "v2_pu",
            "p1_pu",
            "p2_pu",
            "open_loop_response_time_s",
        },
        "ResolvedDer1547Dict": {
            "grid_code",
            "technology",
            "inverter_priority",
            "volt_var",
            "volt_watt",
        },
        "ResolvedEquipmentDict": {
            "name",
            "id",
            "end_use",
            "parameters",
            "heating_setpoint",
            "cooling_setpoint",
            "inverter_capacity_va",
            "der_1547",
            "hvac_controller",
        },
        "ResolvedHvacControllerDict": {
            "smart_thermostat",
            "line_voltage_controller",
            "deadband_precision_c",
            "remote_dr_addressable",
        },
        "ResolvedParameterDict": {"name", "value", "unit"},
        "Der1547Overrides": {
            "uv1_v",
            "uv1_s",
            "uv2_v",
            "uv2_s",
            "ov1_v",
            "ov1_s",
            "ov2_v",
            "ov2_s",
            "nominal_freq_hz",
            "uf1_hz",
            "uf1_s",
            "uf2_hz",
            "uf2_s",
            "of1_hz",
            "of1_s",
            "of2_hz",
            "of2_s",
            "fw_db_of_hz",
            "fw_db_uf_hz",
            "fw_k_of",
            "fw_k_uf",
            "es_v_low_pu",
            "es_v_high_pu",
            "es_f_low_hz",
            "es_f_high_hz",
            "es_delay_s",
            "fw_of_ref",
        },
    }

    REQUIRED_TYPED_DICT_KEYS = {
        "ElectricalService": {"line_to_neutral_v", "standard"},
        "ResolvedElectricalServiceDict": {
            "phase",
            "line_to_neutral_v",
            "line_to_line_v",
            "standard",
            "busbar_rule",
            "main_breaker_a",
            "busbar_rating_a",
        },
        "BranchCircuit": {"breaker_a"},
        "VoltVarCurveDict": {
            "v1_pu",
            "v2_pu",
            "v3_pu",
            "v4_pu",
            "q1_pu",
            "q2_pu",
            "q3_pu",
            "q4_pu",
            "open_loop_response_time_s",
            "q_at_night",
        },
        "VoltWattCurveDict": {
            "v1_pu",
            "v2_pu",
            "p1_pu",
            "p2_pu",
            "open_loop_response_time_s",
        },
        "ResolvedDer1547Dict": {
            "grid_code",
            "technology",
            "inverter_priority",
            "volt_var",
            "volt_watt",
        },
        "ResolvedEquipmentDict": {
            "name",
            "id",
            "end_use",
            "parameters",
            "heating_setpoint",
            "cooling_setpoint",
            "inverter_capacity_va",
            "der_1547",
            "hvac_controller",
        },
        "ResolvedHvacControllerDict": {
            "smart_thermostat",
            "line_voltage_controller",
            "deadband_precision_c",
            "remote_dr_addressable",
        },
        "ResolvedParameterDict": {"name", "value", "unit"},
    }

    def test_names_are_exported(self) -> None:
        for name in self.NAMES:
            assert name in hares.__all__, f"{name!r} is missing from __all__"
            assert hasattr(hares, name), f"{name!r} is declared but missing"

    def test_typed_dicts_carry_their_documented_keys(self) -> None:
        for name, expected in self.TYPED_DICT_KEYS.items():
            cls = getattr(hares, name)
            declared = set(getattr(cls, "__required_keys__", ())) | set(
                getattr(cls, "__optional_keys__", ())
            )
            assert declared == expected, f"{name}: declared keys {declared} != {expected}"

        for name in self.TYPED_DICT_KEYS:
            cls = getattr(hares, name)
            expected = self.REQUIRED_TYPED_DICT_KEYS.get(name, set())
            assert set(cls.__required_keys__) == expected, (
                f"{name}: required keys {cls.__required_keys__} != {expected}"
            )

    def test_imported_hares_types_reach_all(self) -> None:
        from hares import _hares_types

        exported = {
            name
            for name in vars(hares)
            if not name.startswith("_") and hasattr(_hares_types, name)
        }
        missing = exported - set(hares.__all__)
        assert missing == set(), (
            f"names imported from _hares_types but absent from __all__: {missing}"
        )

    def test_required_service_ampacity_is_callable(self) -> None:
        assert callable(hares.required_service_ampacity)


def test_portable_heater_handle_and_constructor_validation() -> None:
    heater = hares.PortableHeater(
        "Portable",
        1500.0,
        radiant_fraction=0.25,
        local_setpoint_c=20.0,
        deadband_c=1.5,
        initial_on=True,
        zone_id=1,
    )
    assert_type(heater, hares.PortableHeater)
    assert_type(heater.name, str)
    assert_type(heater.rated_power_w, float)
    assert_type(heater.radiant_fraction, float)
    assert_type(heater.local_setpoint_c, float | None)
    assert_type(heater.deadband_c, float)
    assert_type(heater.initial_on, bool)
    assert_type(heater.zone_id, int | None)
    assert_type(heater.electrical_bus_id, int | None)
    assert heater.name == "Portable"
    assert heater.rated_power_w == 1500.0
    assert heater.radiant_fraction == 0.25
    assert heater.local_setpoint_c == 20.0
    assert heater.deadband_c == 1.5
    assert heater.initial_on is True
    assert heater.zone_id == 1
    assert heater.electrical_bus_id is None
    assert "PortableHeater" in repr(heater)

    with_ids = hares.PortableHeater(
        "WithIds", 1500.0, zone_id=2, electrical_bus_id=2
    )
    assert with_ids.zone_id == 2
    assert with_ids.electrical_bus_id == 2
    without_ids = hares.PortableHeater(
        "WithoutIds", 1500.0, zone_id=None, electrical_bus_id=None
    )
    assert without_ids.zone_id is None
    assert without_ids.electrical_bus_id is None

    for bad_power in (0.0, -100.0, float("nan"), float("inf")):
        with pytest.raises(ValueError, match="rated_power_w"):
            hares.PortableHeater("Bad", bad_power)
    with pytest.raises(ValueError, match="radiant_fraction"):
        hares.PortableHeater("Bad", 1500.0, radiant_fraction=1.5)
    with pytest.raises(ValueError, match="deadband_c"):
        hares.PortableHeater("Bad", 1500.0, deadband_c=0.0)
    with pytest.raises(ValueError, match="local_setpoint_c"):
        hares.PortableHeater("Bad", 1500.0, local_setpoint_c=float("nan"))


def test_portable_heater_rejects_bool_for_numeric_keywords() -> None:
    for flag in (True, False):
        with pytest.raises(TypeError, match="rated_power_w"):
            hares.PortableHeater("Bad", flag)  # pyright: ignore[reportArgumentType]  # runtime rejection check
        with pytest.raises(TypeError, match="radiant_fraction"):
            hares.PortableHeater("Bad", 1500.0, radiant_fraction=flag)  # pyright: ignore[reportArgumentType]  # runtime rejection check
        with pytest.raises(TypeError, match="local_setpoint_c"):
            hares.PortableHeater("Bad", 1500.0, local_setpoint_c=flag)  # pyright: ignore[reportArgumentType]  # runtime rejection check
        with pytest.raises(TypeError, match="deadband_c"):
            hares.PortableHeater("Bad", 1500.0, deadband_c=flag)  # pyright: ignore[reportArgumentType]  # runtime rejection check
        with pytest.raises(TypeError, match="zone_id must be an integer, not bool"):
            hares.PortableHeater("Bad", 1500.0, zone_id=flag)
        with pytest.raises(TypeError, match="electrical_bus_id must be an integer, not bool"):
            hares.PortableHeater("Bad", 1500.0, electrical_bus_id=flag)
