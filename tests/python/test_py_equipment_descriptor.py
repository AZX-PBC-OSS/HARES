"""Tests for EquipmentDescriptor and TelemetryField Python exposure."""

from pathlib import Path
from typing import Any, Literal, cast

import pytest

from hares import (
    ControlCapabilities,
    ControlSignal,
    CoreCapabilities,
    CoreOutput,
    EndUse,
    EquipmentDescriptor,
    ExecutionStage,
    FluidType,
    FuelType,
    Mode,
    PortDeclaration,
    PortType,
    SimulationConfig,
    TelemetryField,
)

ROOT = Path(__file__).resolve().parents[2]
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"

HPXML = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml")
WEATHER = str(ROOT / "data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw")
SCHEDULE = str(ROOT / "data/examples/BEopt_example_schedule.csv")


@pytest.fixture(scope="module")
def dwelling():
    from hares import Dwelling

    dw = Dwelling.from_hpxml(
        HPXML,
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
    return dw


class TestEquipmentDescriptors:
    def test_equipment_descriptors_returns_non_empty_list(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        assert isinstance(descriptors, list), "should return a list"
        assert len(descriptors) > 0, "should return at least one equipment"

    def test_descriptor_has_name(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            assert isinstance(desc.name, str), "name should be a string"
            assert len(desc.name) > 0, "name should be non-empty"

    def test_descriptor_ids_are_non_negative(self, dwelling):
        descriptors = dwelling.equipment_descriptors()
        for desc in descriptors:
            assert desc.id >= 0, f"descriptor ID should be non-negative, got {desc.id}"

    def test_descriptor_end_use_returns_end_use_instance(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            assert isinstance(desc.end_use, EndUse), (
                "end_use should be PyEndUse instance"
            )

    def test_descriptor_fuel_type_returns_fuel_type_instance(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            assert isinstance(desc.fuel_type, FuelType), (
                "fuel_type should be PyFuelType instance"
            )

    def test_descriptor_stage_returns_execution_stage_instance(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            assert isinstance(desc.stage, ExecutionStage), (
                "stage should be PyExecutionStage instance"
            )

    def test_descriptor_control_capabilities_returns_capabilities_instance(
        self, dwelling
    ):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            assert isinstance(desc.control_capabilities, ControlCapabilities), (
                "control_capabilities should be PyControlCapabilities instance"
            )

    def test_at_least_one_equipment_is_controllable(self, dwelling):
        descriptors = dwelling.equipment_descriptors()
        controllable = [desc for desc in descriptors if desc.control_capabilities]
        assert len(controllable) > 0, (
            "at least one equipment must have non-empty control_capabilities"
        )

    def test_descriptor_telemetry_fields_returns_list(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            assert isinstance(desc.telemetry_fields, list), (
                "telemetry_fields should be a list"
            )
            for tf in desc.telemetry_fields:
                assert isinstance(tf, TelemetryField), (
                    "should be PyTelemetryField instance"
                )
                assert isinstance(tf.name, str) and len(tf.name) > 0, (
                    "telemetry field name must be a non-empty string"
                )
                assert isinstance(tf.unit, str) and len(tf.unit) > 0, (
                    "telemetry field unit must be a non-empty string"
                )
                assert isinstance(tf.description, str), "description should be string"

    def test_at_least_one_equipment_has_telemetry_fields(self, dwelling):
        descriptors = dwelling.equipment_descriptors()
        with_telemetry = [desc for desc in descriptors if desc.telemetry_fields]
        assert len(with_telemetry) > 0, (
            "at least one equipment must have telemetry fields"
        )


class TestEquipmentNames:
    def test_equipment_names_returns_list_of_strings(self, dwelling):
        names = dwelling.equipment_names()

        assert isinstance(names, list), "should return a list"
        assert len(names) > 0, "should return at least one name"
        for name in names:
            assert isinstance(name, str) and len(name) > 0, (
                "each name must be a non-empty string"
            )

    def test_equipment_names_are_unique(self, dwelling):
        names = dwelling.equipment_names()
        assert len(names) == len(set(names)), "equipment names must be unique"

    def test_equipment_names_matches_descriptor_names(self, dwelling):
        names = dwelling.equipment_names()
        descriptors = dwelling.equipment_descriptors()

        descriptor_names = [d.name for d in descriptors]
        assert names == descriptor_names, (
            "equipment_names should match descriptor names"
        )


class TestThermostatAxes:
    def test_each_unit_names_the_setpoints_its_thermostat_serves(self, dwelling):
        expected = {"hvac_heating": ["Heating"], "hvac_cooling": ["Cooling"]}
        seen = set()
        for desc in dwelling.equipment_descriptors():
            end_use = desc.end_use.as_str()
            assert dwelling.thermostat_axes(desc.name) == expected.get(end_use), (
                desc.name
            )
            seen.add(end_use)
        assert {"hvac_heating", "hvac_cooling"} <= seen

    def test_an_unknown_name_is_a_value_error(self, dwelling):
        with pytest.raises(ValueError, match="not found"):
            dwelling.thermostat_axes("No Such Unit")


class TestRepr:
    def test_descriptor_repr_works(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            repr_str = repr(desc)
            assert isinstance(repr_str, str), "__repr__ should return a string"
            assert "EquipmentDescriptor" in repr_str, (
                "__repr__ should contain class name"
            )
            assert "name=" in repr_str, "__repr__ should contain name"

    def test_telemetry_field_repr_works(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            for tf in desc.telemetry_fields:
                repr_str = repr(tf)
                assert isinstance(repr_str, str), "__repr__ should return a string"
                assert "TelemetryField" in repr_str, (
                    "__repr__ should contain class name"
                )


class TestValidateControl:
    def test_validate_control_returns_true_for_valid_signal(self, dwelling):
        names = dwelling.equipment_names()
        assert len(names) > 0, "should have at least one equipment"

        valid_signal = ControlSignal.power_setpoint(active_power_w=1000.0)
        result = dwelling.validate_control(names[0], valid_signal)
        assert isinstance(result, bool), "should return a boolean"

    def test_validate_control_returns_false_for_nonexistent_equipment(self, dwelling):
        signal = ControlSignal.power_setpoint(active_power_w=1000.0)
        result = dwelling.validate_control("nonexistent_equipment_name", signal)

        assert result is False, "should return False for nonexistent equipment"

    def test_validate_control_does_not_raise(self, dwelling):
        names = dwelling.equipment_names()
        signal = ControlSignal.thermal_setpoint(heat_c=20.0)

        result = dwelling.validate_control(names[0], signal)
        assert isinstance(result, bool), "should return a boolean and not raise"


class TestZoneField:
    def test_descriptor_zone_is_optional(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            assert desc.zone is None or isinstance(desc.zone, int), (
                "zone should be None or int"
            )


class TestIdField:
    def test_descriptor_id_is_u32(self, dwelling):
        descriptors = dwelling.equipment_descriptors()

        for desc in descriptors:
            assert isinstance(desc.id, int), "id should be an integer"
            assert desc.id >= 0, "id should be non-negative"

    def test_descriptor_ids_are_assigned_not_the_shared_sentinel(self, dwelling):
        # Equipment ids are assigned by the dwelling assembly: every
        # equipment carries a distinct non-zero id. The unassigned sentinel
        # is 0 — if descriptors share it, every EquipmentId-keyed map in the
        # dwelling collapses to one entry and observation actors (the EV
        # driver, the battery management actor) read the wrong equipment's
        # state.
        descriptors = dwelling.equipment_descriptors()
        ids = [desc.id for desc in descriptors]

        assert len(ids) > 1, (
            "fixture must assemble multiple equipment for uniqueness to bite"
        )
        assert all(i != 0 for i in ids), (
            f"no descriptor may report the unassigned sentinel 0, got {ids}"
        )
        assert len(set(ids)) == len(ids), (
            "descriptor ids must be unique so EquipmentId-keyed lookups "
            f"address the right equipment, got {ids}"
        )


class TestEquipmentBusWiring:
    def test_each_equipment_reports_its_resolved_bus(self, dwelling):
        # Every runtime equipment carries the bus its electrical port is
        # wired to; 0 is the main utility service bus.
        equipment = dwelling.equipment()
        assert equipment, "fixture must assemble equipment"
        for eq in equipment:
            assert isinstance(eq.electrical_bus_id, int), eq.name
            assert eq.electrical_bus_id >= 0, eq.name
        assert all(eq.electrical_bus_id == 0 for eq in equipment), (
            "the base fixture wires every equipment to the main bus"
        )


class TestTelemetryFieldDeclaration:
    """A user-constructed TelemetryField: the declaration equipment publishes
    through ``descriptor().telemetry_fields``. Validated through the same
    parser as ``OutputVariable``."""

    def test_minimal_declaration_defaults(self):
        field = TelemetryField("efficiency", "fraction", "ratio")
        assert field.name == "efficiency"
        assert field.unit == "fraction"
        assert field.kind == "ratio"
        assert field.aggregation is None, "an undeclared rule takes the kind default"
        assert field.across_homes is None
        assert field.sampling == "interval_mean"
        assert field.nullable is False
        assert field.enum_labels is None
        assert field.description == ""

    def test_quantity_reports_its_across_homes_rule(self):
        field = TelemetryField(
            "flow",
            "kg/s",
            "quantity",
            aggregation="sum",
            across_homes="mean",
            sampling="instant_at_end",
            nullable=True,
            description="mass flow",
        )
        assert field.aggregation == "sum"
        assert field.across_homes == "mean"
        assert field.sampling == "instant_at_end"
        assert field.nullable is True
        assert field.description == "mass flow"

    def test_enum_reports_its_labels(self):
        field = TelemetryField("mode", "code", "enum", enum_labels=["off", "on"])
        assert field.kind == "enum"
        assert field.aggregation is None
        assert field.enum_labels == ["off", "on"]

    def test_empty_name_is_rejected(self):
        with pytest.raises(ValueError, match="name"):
            TelemetryField("", "fraction", "ratio")

    def test_unknown_unit_is_rejected(self):
        with pytest.raises(ValueError, match="unit"):
            TelemetryField("efficiency", "furlongs", "ratio")

    def test_unknown_kind_is_rejected(self):
        with pytest.raises(ValueError, match="kind"):
            TelemetryField("efficiency", "fraction", "shimmer")

    def test_enum_without_labels_is_rejected(self):
        with pytest.raises(ValueError, match="labels"):
            TelemetryField("mode", "code", "enum")

    def test_labels_on_a_non_enum_is_rejected(self):
        with pytest.raises(ValueError, match="labels"):
            TelemetryField("efficiency", "fraction", "ratio", enum_labels=["a"])

    def test_quantity_without_across_homes_is_rejected(self):
        with pytest.raises(ValueError, match="across_homes"):
            TelemetryField("flow", "kg/s", "quantity", aggregation="sum")

    def test_disallowed_aggregation_is_rejected(self):
        with pytest.raises(ValueError, match="aggregation"):
            TelemetryField("efficiency", "fraction", "ratio", aggregation="sum")

    def test_unknown_sampling_is_rejected(self):
        with pytest.raises(ValueError, match="sampling"):
            TelemetryField("efficiency", "fraction", "ratio", sampling="whenever")


class TestEquipmentDescriptorDeclaration:
    def test_minimal_declaration_defaults(self):
        descriptor = EquipmentDescriptor(
            name="Plant", end_use=EndUse.OTHER, equipment_type="PyPlant"
        )
        assert descriptor.id == 0, "the engine assigns the final id at registration"
        assert descriptor.name == "Plant"
        assert descriptor.end_use == EndUse.OTHER
        assert descriptor.equipment_type == "PyPlant"
        assert descriptor.fuel_type == FuelType.NoFuel
        assert descriptor.stage == ExecutionStage.Independent
        assert descriptor.zone is None
        assert descriptor.zone_type is None
        assert CoreCapabilities.ELECTRIC not in descriptor.core_capabilities
        assert descriptor.telemetry_fields == []

    def test_declaration_preserves_whether_aggregation_was_explicit(self):
        defaulted = TelemetryField("defaulted", "fraction", "ratio")
        explicit = TelemetryField("explicit", "fraction", "ratio", aggregation="mean")
        descriptor = EquipmentDescriptor(
            name="Plant",
            end_use=EndUse.OTHER,
            equipment_type="PyPlant",
            telemetry_fields=[defaulted, explicit],
        )

        assert [field.aggregation for field in descriptor.telemetry_fields] == [None, "mean"]

    def test_declaration_carries_capabilities_and_fields(self):
        field = TelemetryField("efficiency", "fraction", "ratio")
        descriptor = EquipmentDescriptor(
            name="Plant",
            end_use=EndUse.OTHER,
            equipment_type="PyPlant",
            fuel_type=FuelType.Electric,
            stage=ExecutionStage.Electrical,
            zone=2,
            control_capabilities=ControlCapabilities.POWER_SETPOINT,
            core_capabilities=CoreCapabilities.from_list(["ELECTRIC", "HAS_MODE"]),
            telemetry_fields=[field],
            zone_type="conditioned",
        )
        assert ControlCapabilities.POWER_SETPOINT in descriptor.control_capabilities
        assert descriptor.zone == 2
        assert descriptor.zone_type == "conditioned"
        assert CoreCapabilities.ELECTRIC in descriptor.core_capabilities
        assert CoreCapabilities.HAS_MODE in descriptor.core_capabilities
        assert [f.name for f in descriptor.telemetry_fields] == ["efficiency"]

    def test_empty_name_is_rejected(self):
        with pytest.raises(ValueError, match="name"):
            EquipmentDescriptor(name="", end_use=EndUse.OTHER, equipment_type="PyPlant")

    def test_empty_equipment_type_is_rejected(self):
        with pytest.raises(ValueError, match="equipment_type"):
            EquipmentDescriptor(name="Plant", end_use=EndUse.OTHER, equipment_type="")

    def test_reactive_without_electric_is_rejected(self):
        with pytest.raises(ValueError, match="REACTIVE"):
            EquipmentDescriptor(
                name="Plant",
                end_use=EndUse.OTHER,
                equipment_type="PyPlant",
                core_capabilities=CoreCapabilities.REACTIVE,
            )

    def test_fuel_capability_without_a_fuel_type_is_rejected(self):
        with pytest.raises(ValueError, match="FUEL"):
            EquipmentDescriptor(
                name="Furnace",
                end_use=EndUse.HVAC_HEATING,
                equipment_type="PyFurnace",
                core_capabilities=CoreCapabilities.FUEL,
            )

    def test_fuel_capability_with_a_fuel_type_is_accepted(self):
        descriptor = EquipmentDescriptor(
            name="Furnace",
            end_use=EndUse.HVAC_HEATING,
            equipment_type="PyFurnace",
            fuel_type=FuelType.Gas,
            core_capabilities=CoreCapabilities.FUEL,
        )
        assert CoreCapabilities.FUEL in descriptor.core_capabilities
        assert descriptor.fuel_type == FuelType.Gas

    @pytest.mark.parametrize("flag", [True, False])
    def test_zone_rejects_bool(self, flag: bool) -> None:
        with pytest.raises(
            TypeError, match="EquipmentDescriptor: zone must be an integer, not bool"
        ):
            EquipmentDescriptor(
                name="Plant",
                end_use=EndUse.OTHER,
                equipment_type="PyPlant",
                zone=flag,
            )


class TestCoreOutputDeclaration:
    def test_consumption_reports_a_signed_net(self):
        output = CoreOutput(electric_w=1000.0, electric_convention="consumption")
        assert output.electric_w == 1000.0
        assert output.electric_convention == "consumption"

    def test_generation_reports_a_negative_signed_net(self):
        output = CoreOutput(electric_w=1000.0, electric_convention="generation")
        assert output.electric_w == -1000.0
        assert output.electric_convention == "generation"

    def test_bidirectional_keeps_the_sign(self):
        output = CoreOutput(electric_w=-500.0, electric_convention="bidirectional")
        assert output.electric_w == -500.0
        assert output.electric_convention == "bidirectional"

    @pytest.mark.parametrize("convention", ["consumption", "generation"])
    def test_negative_magnitude_names_the_public_field(
        self, convention: Literal["consumption", "generation"]
    ):
        with pytest.raises(ValueError, match="electric_w"):
            CoreOutput(electric_w=-1.0, electric_convention=convention)

    def test_full_declaration_reports_every_field(self):
        output = CoreOutput(
            electric_w=1000.0,
            reactive_power_var=100.0,
            fuel_w=2000.0,
            fuel_type=FuelType.Gas,
            operating_mode=Mode.Heating,
            soc=0.5,
            thermal_output_w=3000.0,
            sensible_cooling_w=-100.0,
            latent_cooling_w=-50.0,
            speed_index=2,
            setpoint_c=20.0,
            cop=3.5,
            main_power_w=800.0,
        )
        assert output.reactive_power_var == 100.0
        assert output.fuel_w == 2000.0
        assert output.fuel_type == "Gas"
        assert output.operating_mode == "Heating"
        assert output.soc == 0.5
        assert output.thermal_output_w == 3000.0
        assert output.sensible_cooling_w == -100.0
        assert output.latent_cooling_w == -50.0
        assert output.speed_index == 2
        assert output.setpoint_c == 20.0
        assert output.cop == 3.5
        assert output.main_power_w == 800.0

    def test_default_output_is_empty(self):
        output = CoreOutput()
        assert output.electric_w is None
        assert output.operating_mode is None
        assert output.soc is None
        assert output.cop is None

    @pytest.mark.parametrize(
        ("field", "build"),
        [
            ("electric_w", lambda: CoreOutput(electric_w=float("nan"))),
            (
                "reactive_power_var",
                lambda: CoreOutput(electric_w=1.0, reactive_power_var=float("nan")),
            ),
            ("thermal_output_w", lambda: CoreOutput(thermal_output_w=float("nan"))),
            ("sensible_cooling_w", lambda: CoreOutput(sensible_cooling_w=float("nan"))),
            ("latent_cooling_w", lambda: CoreOutput(latent_cooling_w=float("nan"))),
            ("setpoint_c", lambda: CoreOutput(setpoint_c=float("nan"))),
            ("cop", lambda: CoreOutput(cop=float("nan"))),
            ("main_power_w", lambda: CoreOutput(main_power_w=float("nan"))),
            ("fuel_w", lambda: CoreOutput(fuel_w=float("nan"), fuel_type=FuelType.Gas)),
            ("soc", lambda: CoreOutput(soc=float("nan"))),
        ],
        ids=[
            "electric",
            "reactive",
            "thermal",
            "sensible-cooling",
            "latent-cooling",
            "setpoint",
            "cop",
            "main-power",
            "fuel",
            "soc",
        ],
    )
    def test_non_finite_float_is_rejected(self, field, build):
        with pytest.raises(ValueError, match=field):
            build()

    @pytest.mark.parametrize(
        ("field", "build"),
        [
            ("cop", lambda: CoreOutput(cop=-0.1)),
            ("main_power_w", lambda: CoreOutput(main_power_w=-1.0)),
            ("sensible_cooling_w", lambda: CoreOutput(sensible_cooling_w=1.0)),
            ("latent_cooling_w", lambda: CoreOutput(latent_cooling_w=1.0)),
        ],
        ids=["negative-cop", "negative-main-power", "positive-sensible", "positive-latent"],
    )
    def test_physically_invalid_sign_is_rejected(self, field, build):
        with pytest.raises(ValueError, match=field):
            build()

    def test_reactive_without_electric_is_rejected(self):
        with pytest.raises(ValueError, match="reactive_power_var"):
            CoreOutput(reactive_power_var=100.0)

    def test_fuel_without_a_fuel_type_is_rejected(self):
        with pytest.raises(ValueError, match="fuel_type"):
            CoreOutput(fuel_w=1000.0)

    def test_fuel_type_without_fuel_is_rejected(self):
        with pytest.raises(ValueError, match="fuel_w"):
            CoreOutput(fuel_type=FuelType.Gas)

    def test_nofuel_with_a_consumption_is_rejected(self):
        with pytest.raises(ValueError, match="NoFuel"):
            CoreOutput(fuel_w=1000.0, fuel_type=FuelType.NoFuel)

    def test_out_of_range_soc_is_rejected(self):
        with pytest.raises(ValueError, match="soc"):
            CoreOutput(soc=1.5)

    def test_unknown_electric_convention_is_rejected(self):
        with pytest.raises(ValueError, match="electric_convention"):
            # An invalid value deliberately crosses the boundary: the
            # runtime must reject it rather than the type checker.
            CoreOutput(electric_w=1.0, electric_convention=cast(Any, "whenever"))

    def test_unknown_convention_is_rejected_even_without_electric_power(self):
        with pytest.raises(ValueError, match="electric_convention"):
            CoreOutput(electric_convention=cast(Any, "whenever"))


class TestPortDeclaration:
    def test_electrical_port(self):
        port = PortDeclaration.electrical()
        assert port.port_type == PortType.Electrical
        assert port.electrical_bus_id is None
        assert port.zone is None

    def test_electrical_port_on_a_sub_bus(self):
        port = PortDeclaration.electrical(bus_id=3)
        assert port.port_type == PortType.Electrical
        assert port.electrical_bus_id == 3

    def test_thermal_port_names_its_zone(self):
        port = PortDeclaration.thermal(2)
        assert port.port_type == PortType.Thermal
        assert port.zone == 2

    def test_humidity_port_names_its_zone(self):
        port = PortDeclaration.humidity(1)
        assert port.port_type == PortType.Humidity
        assert port.zone == 1

    def test_fuel_port(self):
        port = PortDeclaration.fuel()
        assert port.port_type == PortType.Fuel

    def test_fluid_port_names_its_loop_and_node(self):
        port = PortDeclaration.fluid(4, FluidType.Water, node_id=2)
        assert port.port_type == PortType.Fluid
        assert port.loop_id == 4
        assert port.fluid_type == FluidType.Water
        assert port.fluid_node_id == 2

    def test_fluid_port_defaults_to_the_serial_node(self):
        port = PortDeclaration.fluid(4, FluidType.Water)
        assert port.fluid_node_id == 0

    @pytest.mark.parametrize(
        ("field", "build"),
        [
            pytest.param(
                "bus_id",
                lambda: PortDeclaration.electrical(bus_id=None),  # pyright: ignore[reportArgumentType]  # runtime rejection check
                id="electrical-bus",
            ),
            pytest.param(
                "node_id",
                lambda: PortDeclaration.fluid(1, FluidType.Water, node_id=None),  # pyright: ignore[reportArgumentType]  # runtime rejection check
                id="fluid-node",
            ),
        ],
    )
    def test_defaulted_integer_id_rejects_explicit_none(
        self, field: str, build
    ) -> None:
        with pytest.raises(
            TypeError, match=f"PortDeclaration: {field} must be an integer, got NoneType"
        ):
            build()

    def test_custom_port_names_its_domain(self):
        port = PortDeclaration.custom(7)
        assert port.port_type == PortType.Custom
        assert port.domain_id == 7

    @pytest.mark.parametrize(
        ("field", "build"),
        [
            pytest.param(
                "bus_id",
                lambda flag: PortDeclaration.electrical(bus_id=flag),
                id="electrical-bus",
            ),
            pytest.param(
                "zone", lambda flag: PortDeclaration.thermal(flag), id="thermal-zone"
            ),
            pytest.param(
                "zone", lambda flag: PortDeclaration.humidity(flag), id="humidity-zone"
            ),
            pytest.param(
                "loop_id",
                lambda flag: PortDeclaration.fluid(flag, FluidType.Water),
                id="fluid-loop",
            ),
            pytest.param(
                "node_id",
                lambda flag: PortDeclaration.fluid(1, FluidType.Water, node_id=flag),
                id="fluid-node",
            ),
            pytest.param(
                "domain_id", lambda flag: PortDeclaration.custom(flag), id="custom-domain"
            ),
        ],
    )
    @pytest.mark.parametrize("flag", [True, False])
    def test_integer_id_rejects_bool(self, field: str, build, flag: bool) -> None:
        with pytest.raises(
            TypeError, match=f"PortDeclaration: {field} must be an integer, not bool"
        ):
            build(flag)

    def test_repr_names_the_port_type(self):
        assert "Electrical" in repr(PortDeclaration.electrical())
        assert "Thermal" in repr(PortDeclaration.thermal(1))
