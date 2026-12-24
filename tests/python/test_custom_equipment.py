"""Python-implemented custom equipment: registration, stepping, telemetry,
control dispatch and error preservation."""

from __future__ import annotations

import pickle
from typing import Any, cast

import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER, reports_for

from hares import (
    ControlCapabilities,
    CoreCapabilities,
    CoreOutput,
    CustomEquipment,
    DwellingBlueprint,
    EndUse,
    EquipmentDescriptor,
    ExecutionStage,
    FuelType,
    Mode,
    PortDeclaration,
    Signal,
    SimulationConfig,
    TelemetryField,
    ThermalCategory,
)


def make_blueprint(
    duration_s: int = 300, time_res_s: int = 60, *, disable_warmup: bool = False
) -> DwellingBlueprint:
    config_kwargs = {
        "start_time": "2019-01-01T00:00:00",
        "duration": duration_s,
        "time_res": time_res_s,
        "master_seed": 0,
        "reports": reports_for(0),
    }
    if disable_warmup:
        config_kwargs["warmup"] = None
    return DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(**config_kwargs),
    )


def build_with(equipment, duration_s: int = 300, *, disable_warmup: bool = False):
    bp = make_blueprint(duration_s=duration_s, disable_warmup=disable_warmup)
    bp.add_custom_equipment(equipment)
    dw = bp.build()
    dw.initialize()
    return dw


def average_indoor_temperature(equipment) -> float:
    bp = make_blueprint(duration_s=3600)
    if equipment is not None:
        bp.add_custom_equipment(equipment)
    dw = bp.build()
    dw.initialize()
    table = dw.simulate().reports[0].table()
    temperatures = table["Temperature - Indoor (C)"].to_list()
    return sum(temperatures) / len(temperatures)


# ---------------------------------------------------------------------------
# A small library of custom equipment models
# ---------------------------------------------------------------------------


class Heater(CustomEquipment):
    """An electrical resistance heater delivering sensible heat to zone 1."""

    def __init__(self, watts: float = 1000.0, *, radiant: bool = False):
        super().__init__()
        self.watts = watts
        self.radiant = radiant
        self.init_id = None

    def descriptor(self) -> EquipmentDescriptor:
        return EquipmentDescriptor(
            name="PyHeater",
            end_use=EndUse.OTHER,
            equipment_type="PyHeater",
            fuel_type=FuelType.Electric,
            core_capabilities=CoreCapabilities.ELECTRIC,
            telemetry_fields=[TelemetryField("power", "W", "power")],
        )

    def ports(self):
        return [PortDeclaration.electrical(), PortDeclaration.thermal(1)]

    def init(self, context):
        self.init_id = context.equipment_id
        return CoreOutput(electric_w=0.0, electric_convention="consumption")

    def step(self, env, dt_s, ports):
        ports.add_electrical(active_power_w=self.watts)
        ports.add_thermal(
            zone=1,
            sensible_w=0.0 if self.radiant else self.watts,
            radiant_w=self.watts if self.radiant else 0.0,
            category=ThermalCategory.InternalGain,
        )
        self.set_output("power", self.watts)
        return CoreOutput(electric_w=self.watts, electric_convention="consumption")


class CountingHeater(Heater):
    """A heater whose factory counts fresh instances."""

    instances = 0

    def __init__(self, watts: float = 1000.0):
        super().__init__(watts)
        type(self).instances += 1


class Humidifier(CustomEquipment):
    def __init__(self, moisture_mass_flow_kg_s: float = 1e-5):
        super().__init__()
        self.moisture_mass_flow_kg_s = moisture_mass_flow_kg_s
        self.humidity_ratios = []

    def descriptor(self) -> EquipmentDescriptor:
        return EquipmentDescriptor(
            name="PyHumidifier",
            end_use=EndUse.OTHER,
            equipment_type="PyHumidifier",
            core_capabilities=CoreCapabilities.none(),
        )

    def ports(self):
        return [PortDeclaration.humidity(1)]

    def step(self, env, dt_s, ports):
        self.humidity_ratios.append(env.zone(1).humidity_ratio)
        ports.add_humidity(
            zone=1, moisture_mass_flow_kg_s=self.moisture_mass_flow_kg_s
        )
        return CoreOutput()


class GasBurner(CustomEquipment):
    def descriptor(self) -> EquipmentDescriptor:
        return EquipmentDescriptor(
            name="PyBurner",
            end_use=EndUse.OTHER,
            equipment_type="PyBurner",
            fuel_type=FuelType.Gas,
            core_capabilities=CoreCapabilities.FUEL,
        )

    def ports(self):
        return [PortDeclaration.fuel(), PortDeclaration.thermal(1)]

    def init(self, context):
        return CoreOutput(fuel_w=0.0, fuel_type=FuelType.Gas)

    def step(self, env, dt_s, ports):
        ports.add_fuel(fuel_type=FuelType.Gas, consumption_w=2000.0)
        ports.add_thermal(zone=1, sensible_w=1600.0, category=ThermalCategory.HvacHeating)
        return CoreOutput(
            fuel_w=2000.0,
            fuel_type=FuelType.Gas,
        )


class NullableSensor(CustomEquipment):
    def __init__(self, publish: bool = True):
        super().__init__()
        self.publish = publish

    def descriptor(self) -> EquipmentDescriptor:
        return EquipmentDescriptor(
            name="PySensor",
            end_use=EndUse.OTHER,
            equipment_type="PySensor",
            telemetry_fields=[TelemetryField("reading", "W", "power", nullable=True)],
        )

    def step(self, env, dt_s, ports):
        if self.publish:
            self.set_output("reading", 5.0)
        return CoreOutput()


class NonNullableOmitter(CustomEquipment):
    def descriptor(self) -> EquipmentDescriptor:
        return EquipmentDescriptor(
            name="PyOmitter",
            end_use=EndUse.OTHER,
            equipment_type="PyOmitter",
            telemetry_fields=[TelemetryField("must", "W", "power")],
        )

    def step(self, env, dt_s, ports):
        return CoreOutput()


class Boom(RuntimeError):
    pass


class ServiceRejection(RuntimeError):
    """A custom equipment's electrical-service refusal with a distinctive type."""


class LeakyEquipment(CustomEquipment):
    leaked = None

    def descriptor(self) -> EquipmentDescriptor:
        return EquipmentDescriptor(
            name="PyLeaky",
            end_use=EndUse.OTHER,
            equipment_type="PyLeaky",
            core_capabilities=CoreCapabilities.ELECTRIC,
        )

    def ports(self):
        return [PortDeclaration.electrical()]

    def init(self, context):
        return CoreOutput(electric_w=0.0, electric_convention="consumption")

    def step(self, env, dt_s, ports):
        type(self).leaked = ports
        ports.add_electrical(active_power_w=1.0)
        return CoreOutput(electric_w=1.0, electric_convention="consumption")


# ---------------------------------------------------------------------------
# Registration and lifecycle
# ---------------------------------------------------------------------------


def test_factory_is_invoked_fresh_for_every_assembly():
    CountingHeater.instances = 0
    bp = make_blueprint()
    bp.add_custom_equipment(CountingHeater)
    bp.validate()
    bp.catalogue()
    dw = bp.build()
    dw.reset_with_seed(7)
    # validate, catalogue, build and the seeded rebuild each construct a
    # fresh instance.
    assert CountingHeater.instances == 4


def test_add_custom_equipment_rejects_non_callable_eagerly():
    bp = make_blueprint()
    with pytest.raises(TypeError):
        bp.add_custom_equipment(cast(Any, 42))


def test_equipment_names_does_not_invoke_the_factory():
    CountingHeater.instances = 0
    bp = make_blueprint()
    bp.add_custom_equipment(CountingHeater)
    names = bp.equipment_names()
    assert CountingHeater.instances == 0
    assert "PyHeater" not in names


def test_init_observes_the_assigned_identity():
    seen = {}

    class Identity(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyIdentity",
                end_use=EndUse.OTHER,
                equipment_type="PyIdentity",
            )

        def init(self, context):
            seen["id"] = context.equipment_id
            seen["property_id"] = self.equipment_id
            seen["name"] = context.name
            seen["zone_ids"] = context.zone_ids
            seen["bus"] = context.electrical_bus_id
            return CoreOutput()

        def step(self, env, dt_s, ports):
            return CoreOutput()

    build_with(Identity)
    assert seen["id"] != 0
    assert seen["property_id"] == seen["id"]
    assert seen["name"] == "PyIdentity"
    assert seen["zone_ids"], "the init context carries the dwelling's zones"
    assert seen["bus"] == 0


def test_direct_add_and_replace():
    dw = build_with(Heater)
    assert "PyHeater" in dw.equipment_names()

    dw.replace_equipment("PyHeater", Heater(2000.0))
    assert "PyHeater" in dw.equipment_names()

    dw.remove_equipment("PyHeater")
    assert "PyHeater" not in dw.equipment_names()

    dw.add_custom_equipment(Heater(500.0))
    assert "PyHeater" in dw.equipment_names()


def test_double_registration_of_an_attached_instance_is_rejected():
    instance = Heater()
    dw = build_with(lambda: instance)
    # The instance is already attached; a fresh factory returning it fails.
    with pytest.raises(ValueError):
        dw.add_custom_equipment(instance)


def test_rejected_candidate_can_be_reattached():
    candidate = Heater(500.0)
    dw = build_with(Heater)
    with pytest.raises(ValueError, match="duplicate equipment name"):
        dw.add_custom_equipment(candidate)

    dw.remove_equipment("PyHeater")
    dw.add_custom_equipment(candidate)
    assert "PyHeater" in dw.equipment_names()


def test_removed_instance_can_be_reattached():
    instance = Heater(750.0)
    dw = build_with(lambda: instance)
    dw.remove_equipment("PyHeater")
    # Dropping the owning adapter released the single-owner guard, so the
    # same instance can be attached to a fresh adapter.
    dw.add_custom_equipment(instance)
    assert "PyHeater" in dw.equipment_names()


def test_pickling_a_custom_equipment_fails_eagerly():
    with pytest.raises(TypeError):
        pickle.dumps(Heater())


@pytest.mark.parametrize("operation", ["validate", "catalogue", "build"])
def test_factory_exception_preserves_traceback(operation):
    def factory():
        raise Boom("factory failed", 1)

    bp = make_blueprint()
    bp.add_custom_equipment(factory)
    with pytest.raises(Boom) as excinfo:
        getattr(bp, operation)()
    assert excinfo.value.args == ("factory failed", 1)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "factory" in frames


def test_direct_add_init_exception_preserves_traceback():
    from conftest import make_dwelling

    class InitBoom(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyDirectInitBoom",
                end_use=EndUse.OTHER,
                equipment_type="PyDirectInitBoom",
            )

        def init(self, context):
            raise Boom("direct init failed", 4)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = make_dwelling()
    with pytest.raises(Boom) as excinfo:
        dw.add_custom_equipment(InitBoom())
    assert excinfo.value.args == ("direct init failed", 4)


def test_failed_init_does_not_leave_a_staging_context():
    from conftest import make_dwelling

    class InitBoom(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyInitBoom2",
                end_use=EndUse.OTHER,
                equipment_type="PyInitBoom2",
            )

        def init(self, context):
            raise Boom("nope", 1)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    instance = InitBoom()
    dw = make_dwelling()
    with pytest.raises(Boom):
        dw.add_custom_equipment(instance)
    with pytest.raises(RuntimeError, match="init\\(\\) or step\\(\\)"):
        instance.set_output("anything", 1.0)


def test_failed_custom_replacement_leaves_the_original_equipment():
    class BadReplacement(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyHeater",
                end_use=EndUse.OTHER,
                equipment_type="PyHeater",
            )

        def init(self, context):
            raise Boom("replacement init failed", 14)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = build_with(Heater)
    with pytest.raises(Boom) as excinfo:
        dw.replace_equipment("PyHeater", BadReplacement())
    assert excinfo.value.args == ("replacement init failed", 14)
    assert "PyHeater" in dw.equipment_names()
    dw.step()


def test_direct_add_before_recording_includes_the_columns():
    from conftest import make_dwelling

    dw = make_dwelling()
    dw.add_custom_equipment(Heater(500.0))
    table = dw.simulate().reports[0].table()
    assert "equipment:PyHeater:power" in table.columns


def test_post_recording_add_fails_closed():
    dw = build_with(Heater)
    dw.step()
    with pytest.raises(ValueError, match="recording has started"):
        dw.add_custom_equipment(Humidifier())
    with pytest.raises(ValueError, match="recording has started"):
        dw.add_equipment(Humidifier())
    with pytest.raises(ValueError, match="recording has started"):
        dw.replace_equipment("PyHeater", Heater())


def test_add_equipment_dispatches_custom_equipment_before_recording() -> None:
    from conftest import make_dwelling

    dw = make_dwelling(duration_s=600, time_res_s=60, metrics=False, verbosity=-1)
    dw.add_equipment(Heater(500.0))
    assert "PyHeater" in dw.equipment_names()
    dw.step()
    dw.add_equipment(Humidifier())
    assert "PyHumidifier" in dw.equipment_names()
    dw.replace_equipment("PyHeater", Heater(1500.0))
    assert "PyHeater" in dw.equipment_names()
    result = dw.step()
    assert result["timestamp"] is not None


def test_add_equipment_preserves_custom_init_exception_and_traceback() -> None:
    from conftest import make_dwelling

    class InitBoom(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyAddInitBoom",
                end_use=EndUse.OTHER,
                equipment_type="PyAddInitBoom",
            )

        def init(self, context):
            raise Boom("add_equipment init failed", 7)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = make_dwelling()
    with pytest.raises(Boom) as excinfo:
        dw.add_equipment(InitBoom())
    assert excinfo.value.args == ("add_equipment init failed", 7)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "init" in frames


def test_mid_run_custom_domain_port_fails_closed() -> None:
    from conftest import make_dwelling

    class CustomDomain(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyCustomDomain",
                end_use=EndUse.OTHER,
                equipment_type="PyCustomDomain",
            )

        def ports(self):
            return [PortDeclaration.custom(7)]

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = make_dwelling(duration_s=600, time_res_s=60, metrics=False, verbosity=-1)
    dw.step()
    with pytest.raises(ValueError, match="custom"):
        dw.add_equipment(CustomDomain())
    assert "PyCustomDomain" not in dw.equipment_names()
    dw.step()


def test_fluid_and_custom_ports_fail_closed():
    class FluidEquipment(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyFluid",
                end_use=EndUse.OTHER,
                equipment_type="PyFluid",
            )

        def ports(self):
            from hares import FluidType

            return [PortDeclaration.fluid(1, FluidType.Water)]

    with pytest.raises(ValueError, match="fluid|custom"):
        build_with(FluidEquipment)


# ---------------------------------------------------------------------------
# Physics coupling and telemetry
# ---------------------------------------------------------------------------


def test_electrical_and_thermal_ports_reach_the_simulation():
    dw = build_with(lambda: Heater(1500.0))
    table = dw.simulate().reports[0].table()
    assert "equipment:PyHeater:power" in table.columns
    assert table["equipment:PyHeater:power"].to_list() == [1500.0] * 5


def test_environment_views_are_frozen_typed_snapshots():
    seen = {}

    class EnvironmentReader(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyEnvironmentReader",
                end_use=EndUse.OTHER,
                equipment_type="PyEnvironmentReader",
            )

        def step(self, env, dt_s, ports):
            seen["zone_ids"] = tuple(zone.zone_id for zone in env.zones)
            seen["zone_temp"] = env.zone(1).temp_c
            seen["pressure"] = env.weather.pressure_kpa
            seen["frequency"] = env.grid.nominal_frequency_hz
            seen["time_res"] = env.time_res_s
            seen["year"] = env.current_time.year
            with pytest.raises(KeyError):
                env.zone(65535)
            with pytest.raises(AttributeError):
                env.time_res_s = 30.0  # pyright: ignore[reportAttributeAccessIssue]  # frozen view
            with pytest.raises(AttributeError):
                env.weather.pressure_kpa = 0.0  # pyright: ignore[reportAttributeAccessIssue]  # frozen view
            return CoreOutput()

    dw = build_with(EnvironmentReader)
    dw.step()
    assert seen["zone_ids"]
    assert 1 in seen["zone_ids"]
    assert seen["zone_temp"] > 0.0
    assert seen["pressure"] > 0.0
    assert seen["frequency"] in (50.0, 60.0)
    assert seen["time_res"] == 60.0
    assert seen["year"] == 2019


def test_humidity_port_changes_zone_humidity():
    baseline_sensor = Humidifier(moisture_mass_flow_kg_s=0.0)
    baseline = build_with(lambda: baseline_sensor)
    baseline_sensor.humidity_ratios.clear()
    baseline.step()
    baseline.step()
    humidifier = Humidifier()
    dw = build_with(lambda: humidifier)
    humidifier.humidity_ratios.clear()
    dw.step()
    dw.step()
    assert humidifier.humidity_ratios[1] > baseline_sensor.humidity_ratios[1]


def test_fuel_port_reaches_the_gas_meter_and_observation_rollups():
    from array import array

    bp = make_blueprint()
    for name in bp.equipment_names():
        bp.remove_equipment(name)
    bp.add_custom_equipment(GasBurner)
    burner = bp.build()
    burner.initialize()
    burner_gas = burner.step()["gas_power_w"]
    burner_output = next(eq for eq in burner.equipment() if eq.name == "PyBurner")
    assert burner_output.core_output.fuel_w == pytest.approx(2000.0)
    assert burner_gas == pytest.approx(2000.0)

    plan = burner.observation_plan(["gas_power_w", "end_use_fuel_w[other]"])
    observed = array("d", [0.0, 0.0])
    burner.observe_into(plan, observed)
    assert observed.tolist() == pytest.approx([2000.0, 2000.0])


def test_selected_telemetry_uses_display_units_and_arrow_metadata():
    import pyarrow as pa

    from hares import Destination, ReportSpec, Selection

    class DisplaySensor(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyDisplaySensor",
                end_use=EndUse.OTHER,
                equipment_type="PyDisplaySensor",
                telemetry_fields=[TelemetryField("power", "kW", "power")],
            )

        def step(self, env, dt_s, ports):
            self.set_output("power", 1500.0)
            return CoreOutput()

    column = "equipment:PyDisplaySensor:power"
    bp = DwellingBlueprint.from_hpxml(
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
            reports=[
                ReportSpec("frame", Selection.named([column]), Destination.memory())
            ],
        ),
    )
    bp.add_custom_equipment(DisplaySensor)
    dw = bp.build()
    dw.initialize()
    result = dw.simulate()

    assert result.reports[0].table()[column].to_list() == [1.5] * 5
    table = pa.RecordBatchReader.from_stream(result.reports[0].arrow()).read_all()
    metadata = table.schema.field(column).metadata
    assert metadata is not None
    assert metadata[b"unit"] == b"kW"
    assert metadata[b"unit_source"] == b"telemetry_field"


def test_humidity_and_explicit_latent_power_are_not_double_counted():
    class DualHumidifier(CustomEquipment):
        def __init__(self, include_humidity: bool):
            super().__init__()
            self.include_humidity = include_humidity
            self.ratios = []

        def descriptor(self):
            return EquipmentDescriptor(
                name="PyDualHumidifier",
                end_use=EndUse.OTHER,
                equipment_type="PyDualHumidifier",
            )

        def ports(self):
            declarations = [PortDeclaration.thermal(1)]
            if self.include_humidity:
                declarations.append(PortDeclaration.humidity(1))
            return declarations

        def step(self, env, dt_s, ports):
            self.ratios.append(env.zone(1).humidity_ratio)
            if self.include_humidity:
                ports.add_humidity(zone=1, moisture_mass_flow_kg_s=1e-5)
            ports.add_thermal(
                zone=1,
                latent_w=1e-5 * 2_501_000.0 + 50.0,
                category=ThermalCategory.InternalGain,
            )
            return CoreOutput()

    dual = DualHumidifier(include_humidity=True)
    reference = DualHumidifier(include_humidity=False)
    dual_dw = build_with(lambda: dual, disable_warmup=True)
    reference_dw = build_with(lambda: reference, disable_warmup=True)
    dual.ratios.clear()
    reference.ratios.clear()
    dual_dw.step()
    reference_dw.step()
    dual_dw.step()
    reference_dw.step()

    assert len(dual.ratios) == len(reference.ratios) == 2
    assert dual.ratios[1] - dual.ratios[0] == pytest.approx(
        reference.ratios[1] - reference.ratios[0], abs=1e-12
    ), (dual.ratios, reference.ratios)


def test_humidity_with_a_sensible_thermal_channel_is_not_dropped():
    class SensibleHumidifier(CustomEquipment):
        def __init__(self, include_humidity: bool):
            super().__init__()
            self.include_humidity = include_humidity
            self.ratios = []

        def descriptor(self):
            return EquipmentDescriptor(
                name="PySensibleHumidifier",
                end_use=EndUse.OTHER,
                equipment_type="PySensibleHumidifier",
            )

        def ports(self):
            return [PortDeclaration.thermal(1), PortDeclaration.humidity(1)]

        def step(self, env, dt_s, ports):
            self.ratios.append(env.zone(1).humidity_ratio)
            if self.include_humidity:
                ports.add_humidity(zone=1, moisture_mass_flow_kg_s=1e-5)
            ports.add_thermal(zone=1, sensible_w=50.0)
            return CoreOutput()

    dual = SensibleHumidifier(include_humidity=True)
    reference = SensibleHumidifier(include_humidity=False)
    dual_dw = build_with(lambda: dual)
    reference_dw = build_with(lambda: reference)
    dual.ratios.clear()
    reference.ratios.clear()
    dual_dw.step()
    reference_dw.step()
    dual_dw.step()
    reference_dw.step()

    assert dual.ratios[1] - dual.ratios[0] > reference.ratios[1] - reference.ratios[0]


def test_thermal_port_conserves_energy_in_the_zone_temperature():
    baseline = average_indoor_temperature(None)
    heated = average_indoor_temperature(lambda: Heater(3000.0))
    radiant_heated = average_indoor_temperature(lambda: Heater(3000.0, radiant=True))
    assert heated > baseline, (
        "the heater's sensible port contribution must raise the zone temperature"
    )
    assert radiant_heated > baseline, (
        "the heater's radiant port contribution must raise the zone temperature"
    )


def test_shortwave_port_reaches_the_zone_temperature():
    class Sunlamp(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PySunlamp",
                end_use=EndUse.OTHER,
                equipment_type="PySunlamp",
            )

        def ports(self):
            return [PortDeclaration.thermal(1)]

        def step(self, env, dt_s, ports):
            # The zone's ideal heater holds the 20 C setpoint against small
            # gains; a 3 kW lamp raises the zone above the setpoint band so
            # the shortwave port's temperature response is observable.
            ports.add_shortwave(zone=1, shortwave_w=3000.0)
            return CoreOutput()

    baseline = average_indoor_temperature(None)
    illuminated = average_indoor_temperature(Sunlamp)
    assert illuminated > baseline


def test_nullable_omission_records_a_null():
    dw = build_with(lambda: NullableSensor(publish=False))
    table = dw.simulate().reports[0].table()
    column = table["equipment:PySensor:reading"]
    assert column.null_count() == len(column)


def test_step_contract_warning_is_reported_once():
    class ImplausibleCop(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyImplausibleCop",
                end_use=EndUse.OTHER,
                equipment_type="PyImplausibleCop",
                core_capabilities=CoreCapabilities.HAS_COP,
            )

        def step(self, env, dt_s, ports):
            return CoreOutput(cop=25.0)

    dw = build_with(ImplausibleCop)
    dw.take_warnings()
    dw.step()
    warnings = [
        warning
        for warning in dw.take_warnings()
        if "PyImplausibleCop:" in warning
    ]
    assert len(warnings) == 1, warnings


def test_nullable_withdrawal_replaces_a_published_value_with_null():
    sensor = NullableSensor()
    dw = build_with(lambda: sensor)
    dw.step()
    sensor.publish = False
    result = dw.simulate()

    column = result.reports[0].table()["equipment:PySensor:reading"]
    assert column[0] == 5.0
    assert column.null_count() == len(column) - 1
    assert column[1:].null_count() == len(column) - 1


def test_non_nullable_omission_fails_closed():
    # The warm-up runs real steps, so the omission fails closed during build.
    with pytest.raises(ValueError, match="not nullable"):
        build_with(NonNullableOmitter)


def test_init_none_with_unsatisfied_capabilities_fails():
    class BadInit(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBadInit",
                end_use=EndUse.OTHER,
                equipment_type="PyBadInit",
                core_capabilities=CoreCapabilities.ELECTRIC,
            )

        def step(self, env, dt_s, ports):
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

    with pytest.raises(ValueError, match="init returned an invalid CoreOutput"):
        build_with(BadInit)


def test_clear_output_on_non_nullable_raises():
    class BadClear(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBadClear",
                end_use=EndUse.OTHER,
                equipment_type="PyBadClear",
                telemetry_fields=[TelemetryField("must", "W", "power")],
            )

        def step(self, env, dt_s, ports):
            self.clear_output("must")
            return CoreOutput()

    with pytest.raises(ValueError, match="not nullable"):
        build_with(BadClear)


def test_set_output_outside_step_raises_runtime_error():
    heater = Heater()
    build_with(lambda: heater)
    with pytest.raises(RuntimeError, match="init\\(\\) or step\\(\\)"):
        heater.set_output("power", 1.0)
    with pytest.raises(RuntimeError, match="init\\(\\) or step\\(\\)"):
        heater.set_stored_energy_j(1.0)


def test_bus_snapshot_reads_the_pre_step_totals():
    state: dict[str, float] = {}

    class BusReader(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBusReader",
                end_use=EndUse.OTHER,
                equipment_type="PyBusReader",
                core_capabilities=CoreCapabilities.ELECTRIC,
            )

        def ports(self):
            return [PortDeclaration.electrical()]

        def init(self, context):
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

        def step(self, env, dt_s, ports):
            state["before"] = ports.bus_load_w()
            state["generation"] = ports.bus_generation_w()
            ports.add_electrical(active_power_w=100.0)
            state["after"] = ports.bus_load_w()
            state["net"] = ports.bus_net_active_w()
            return CoreOutput(electric_w=100.0, electric_convention="consumption")

    dw = build_with(BusReader)
    dw.step()
    assert state["before"] == state["after"], (
        "the bus snapshot is the pre-step total, unchanged by this step's write"
    )
    assert state["net"] == state["after"] + state["generation"]


def test_bus_snapshots_are_available_without_an_electrical_write_declaration():
    class BusObserver(CustomEquipment):
        def __init__(self, declare_electrical: bool):
            super().__init__()
            self.declare_electrical = declare_electrical
            self.snapshot = {}

        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBusObserver",
                end_use=EndUse.OTHER,
                equipment_type="PyBusObserver",
            )

        def ports(self):
            if self.declare_electrical:
                return [PortDeclaration.electrical()]
            return []

        def step(self, env, dt_s, ports):
            self.snapshot = {
                "load": ports.bus_load_w(),
                "generation": ports.bus_generation_w(),
                "reactive": ports.bus_reactive_var(),
            }
            return CoreOutput()

    def observe(declare_electrical: bool):
        observer = BusObserver(declare_electrical)
        bp = make_blueprint(disable_warmup=True)
        bp.add_custom_equipment(Heater)
        bp.add_custom_equipment(lambda: observer)
        dw = bp.build()
        dw.initialize()
        dw.step()
        return observer.snapshot

    declared = observe(True)
    read_only = observe(False)
    assert declared["load"] > 0.0
    assert read_only == declared


def test_uses_rng_stream_rejects_a_non_boolean_return():
    class BrokenStreamDeclaration(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBrokenStreamDeclaration",
                end_use=EndUse.OTHER,
                equipment_type="PyBrokenStreamDeclaration",
            )

        def uses_rng_stream(self):  # pyright: ignore[reportIncompatibleMethodOverride]  # invalid result
            return None

        def step(self, env, dt_s, ports):
            return CoreOutput()

    with pytest.raises(TypeError, match="bool"):
        build_with(BrokenStreamDeclaration)


def test_generation_electrical_output_uses_the_generation_sign_convention():
    class Generator(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyGenerator",
                end_use=EndUse.OTHER,
                equipment_type="PyGenerator",
                core_capabilities=CoreCapabilities.ELECTRIC,
            )

        def ports(self):
            return [PortDeclaration.electrical()]

        def init(self, context):
            return CoreOutput(electric_w=0.0, electric_convention="generation")

        def step(self, env, dt_s, ports):
            ports.add_electrical(active_power_w=-750.0)
            return CoreOutput(electric_w=750.0, electric_convention="generation")

    bp = make_blueprint()
    for name in bp.equipment_names():
        bp.remove_equipment(name)
    bp.add_custom_equipment(Generator)
    dw = bp.build()
    dw.initialize()
    result = dw.step()

    assert result["net_electric_power_w"] == pytest.approx(-750.0)
    equipment = next(eq for eq in dw.equipment() if eq.name == "PyGenerator")
    assert equipment.core_output.electric_w == pytest.approx(-750.0)


def test_sub_bus_electrical_and_reactive_writes_match_core_output():
    seen = {}

    class SubBusLoad(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PySubBusLoad",
                end_use=EndUse.OTHER,
                equipment_type="PySubBusLoad",
                core_capabilities=CoreCapabilities.ELECTRIC | CoreCapabilities.REACTIVE,
            )

        def ports(self):
            return [PortDeclaration.electrical(bus_id=1)]

        def init(self, context):
            seen["context_bus"] = context.electrical_bus_id
            seen["property_bus"] = self.electrical_bus_id
            return CoreOutput(
                electric_w=0.0,
                electric_convention="consumption",
                reactive_power_var=0.0,
            )

        def step(self, env, dt_s, ports):
            seen["snapshot"] = ports.bus_load_w(bus_id=1)
            ports.add_electrical(
                active_power_w=100.0, reactive_power_var=25.0, bus_id=1
            )
            return CoreOutput(
                electric_w=100.0,
                electric_convention="consumption",
                reactive_power_var=25.0,
            )

    bp = make_blueprint()
    for name in bp.equipment_names():
        bp.remove_equipment(name)
    bp.add_custom_equipment(SubBusLoad)
    dw = bp.build()
    dw.initialize()
    result = dw.step()

    assert seen["context_bus"] == seen["property_bus"] == 1
    assert seen["snapshot"] == 0.0
    assert result["net_electric_power_w"] == pytest.approx(100.0)
    equipment = next(eq for eq in dw.equipment() if eq.name == "PySubBusLoad")
    assert equipment.core_output.electric_w == pytest.approx(100.0)
    assert equipment.core_output.reactive_power_var == pytest.approx(25.0)


def test_rng_stream_is_assigned_and_reseeded():
    holder: dict[str, Any] = {}

    class Stochastic(CustomEquipment):
        def __init__(self):
            super().__init__()
            self.seed: bytes | None = None
            self.reseeded: bytes | None = None

        def descriptor(self):
            return EquipmentDescriptor(
                name="PyStochastic",
                end_use=EndUse.OTHER,
                equipment_type="PyStochastic",
            )

        def uses_rng_stream(self):
            return True

        def init(self, context):
            self.seed = context.rng_seed
            return CoreOutput()

        def reseed(self, seed):
            if holder.get("fail"):
                raise Boom("reseed failed", 23)
            self.reseeded = seed

        def step(self, env, dt_s, ports):
            return CoreOutput()

    holder["eq"] = Stochastic()
    dw = build_with(lambda: holder["eq"])
    assert holder["eq"].seed is not None
    assert len(holder["eq"].seed) == 32
    dw.reseed(5)
    assert holder["eq"].reseeded is not None

    holder["fail"] = True
    with pytest.raises(Boom) as excinfo:
        dw.reseed(6)
    assert excinfo.value.args == ("reseed failed", 23)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "reseed" in frames


def test_rng_seed_preserves_stream_identity_across_reseed():
    instances = []

    class Stochastic(CustomEquipment):
        def __init__(self, name):
            super().__init__()
            self.instance_name = name
            self.initial_seed = None
            self.reseeded_seed = None

        def descriptor(self):
            return EquipmentDescriptor(
                name=self.instance_name,
                end_use=EndUse.OTHER,
                equipment_type="PyStochasticStream",
            )

        def uses_rng_stream(self):
            return True

        def init(self, context):
            self.initial_seed = context.rng_seed
            return CoreOutput()

        def reseed(self, seed):
            self.reseeded_seed = seed

        def step(self, env, dt_s, ports):
            return CoreOutput()

    bp = make_blueprint(disable_warmup=True)
    for name in ("PyStochasticA", "PyStochasticB"):

        def factory(name=name):
            model = Stochastic(name)
            instances.append(model)
            return model

        bp.add_custom_equipment(factory)
    dw = bp.build()
    dw.initialize()
    first, second = instances
    assert first.initial_seed != second.initial_seed, (
        "different name-keyed streams must not hand Python the same seed"
    )

    dw.reseed(5)
    reseeded = (first.reseeded_seed, second.reseeded_seed)
    dw.reset_with_seed(5)
    rebuilt = instances[-2:]
    assert reseeded == tuple(model.initial_seed for model in rebuilt), (
        "reseed must derive the same Python seed as a fresh build under that seed"
    )


def test_duplicate_telemetry_declarations_are_rejected():
    class DuplicateFields(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyDuplicateFields",
                end_use=EndUse.OTHER,
                equipment_type="PyDuplicateFields",
                telemetry_fields=[
                    TelemetryField("reading", "W", "power"),
                    TelemetryField("reading", "W", "power"),
                ],
            )

        def step(self, env, dt_s, ports):
            self.set_output("reading", 1.0)
            return CoreOutput()

    with pytest.raises(RuntimeError, match="duplicate output variable"):
        build_with(DuplicateFields)


def test_unknown_output_key_raises_key_error():
    class BadKey(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBadKey",
                end_use=EndUse.OTHER,
                equipment_type="PyBadKey",
                telemetry_fields=[TelemetryField("known", "W", "power")],
            )

        def step(self, env, dt_s, ports):
            self.set_output("unknown", 1.0)
            return CoreOutput()

    with pytest.raises(KeyError):
        build_with(BadKey)


def test_non_finite_output_raises_value_error():
    class BadValue(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBadValue",
                end_use=EndUse.OTHER,
                equipment_type="PyBadValue",
                telemetry_fields=[TelemetryField("known", "W", "power")],
            )

        def step(self, env, dt_s, ports):
            self.set_output("known", float("nan"))
            return CoreOutput()

    with pytest.raises(ValueError, match="finite"):
        build_with(BadValue)


# ---------------------------------------------------------------------------
# Errors, re-entry and leaked handles
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("flag", [True, False])
@pytest.mark.parametrize(
    ("field", "declarations", "write"),
    [
        pytest.param(
            "bus_id",
            [PortDeclaration.electrical(), PortDeclaration.electrical(bus_id=1)],
            lambda ports, flag: ports.add_electrical(
                active_power_w=0.0, bus_id=flag
            ),
            id="electrical",
        ),
        pytest.param(
            "zone",
            [PortDeclaration.thermal(1)],
            lambda ports, flag: ports.add_thermal(zone=flag),
            id="thermal",
        ),
        pytest.param(
            "zone",
            [PortDeclaration.thermal(1)],
            lambda ports, flag: ports.add_shortwave(zone=flag, shortwave_w=0.0),
            id="shortwave",
        ),
        pytest.param(
            "zone",
            [PortDeclaration.humidity(1)],
            lambda ports, flag: ports.add_humidity(
                zone=flag, moisture_mass_flow_kg_s=0.0
            ),
            id="humidity",
        ),
    ],
)
def test_step_ports_reject_bool_for_integer_id_arguments(
    field: str, declarations, write, flag: bool
) -> None:
    class BoolIdEquipment(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBoolIdEquipment",
                end_use=EndUse.OTHER,
                equipment_type="PyBoolIdEquipment",
            )

        def ports(self):
            return declarations

        def step(self, env, dt_s, ports):
            write(ports, flag)
            return CoreOutput()

    dw = build_with(BoolIdEquipment, disable_warmup=True)

    with pytest.raises(
        TypeError, match=f"StepPorts: {field} must be an integer, not bool"
    ):
        dw.step()


def test_step_exception_preserves_type_args_and_traceback():
    state = {"fail": False}

    class RaisingEquipment(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBoom",
                end_use=EndUse.OTHER,
                equipment_type="PyBoom",
                core_capabilities=CoreCapabilities.ELECTRIC,
                telemetry_fields=[TelemetryField("power", "W", "power")],
            )

        def ports(self):
            return [PortDeclaration.electrical()]

        def init(self, context):
            self.set_output("power", 0.0)
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

        def step(self, env, dt_s, ports):
            if state["fail"]:
                ports.add_electrical(active_power_w=999.0)
                self.set_output("power", 999.0)
                raise Boom("the model failed", 17)
            self.set_output("power", 1.0)
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

    dw = build_with(RaisingEquipment)
    dw.step()
    state["fail"] = True
    with pytest.raises(Boom) as excinfo:
        dw.step()
    assert excinfo.value.args == ("the model failed", 17)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "step" in frames
    equipment = next(eq for eq in dw.equipment() if eq.name == "PyBoom")
    assert equipment.telemetry()["power"] == 1.0
    assert equipment.core_output.electric_w == 0.0


def test_optional_hook_introspection_preserves_metaclass_errors():
    class HookMeta(type):
        def __getattribute__(cls, name):
            if name == "prepare_control":
                raise Boom("hook inspection failed", 18)
            return super().__getattribute__(name)

    class Model(CustomEquipment, metaclass=HookMeta):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyHookInspection",
                end_use=EndUse.OTHER,
                equipment_type="PyHookInspection",
            )

        def step(self, env, dt_s, ports):
            return CoreOutput()

    with pytest.raises(Boom) as excinfo:
        build_with(Model, disable_warmup=True)
    assert excinfo.value.args == ("hook inspection failed", 18)


def test_exception_formatting_refuses_reentry_without_deadlocking():
    from hares._hares import HaresCallbackError

    captured: dict[str, Any] = {}

    class ReentrantError(RuntimeError):
        def __str__(self):
            try:
                captured["dwelling"].health()
            except HaresCallbackError as exc:
                captured["health_error"] = exc
            return "the exception text"

    class Failing(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyReentrantError",
                end_use=EndUse.OTHER,
                equipment_type="PyReentrantError",
            )

        def step(self, env, dt_s, ports):
            raise ReentrantError()

    dw = build_with(Failing, disable_warmup=True)
    captured["dwelling"] = dw
    with pytest.raises(ReentrantError):
        dw.simulate()
    assert isinstance(captured["health_error"], HaresCallbackError)


def test_reentering_the_dwelling_does_not_deadlock():
    state = {"reenter": False, "dwelling": None}

    class Reentrant(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyReentrant",
                end_use=EndUse.OTHER,
                equipment_type="PyReentrant",
            )

        def step(self, env, dt_s, ports):
            if state["reenter"]:
                # An accessor that acquires the dwelling would park on the
                # mutex the run holds; the reentry guard refuses it first.
                state["dwelling"].health()
            return CoreOutput()

    from hares._hares import HaresCallbackError

    dw = build_with(Reentrant)
    state["dwelling"] = dw
    state["reenter"] = True
    with pytest.raises(HaresCallbackError):
        dw.simulate()


def test_direct_registration_rejects_reentrant_declaration():
    state: dict[str, Any] = {"dwelling": None}

    class ReentrantDescriptor(CustomEquipment):
        def descriptor(self):
            state["dwelling"].health()
            return EquipmentDescriptor(
                name="PyReentrantDescriptor",
                end_use=EndUse.OTHER,
                equipment_type="PyReentrantDescriptor",
            )

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = build_with(Heater)
    state["dwelling"] = dw
    with pytest.raises(RuntimeError):
        dw.add_custom_equipment(ReentrantDescriptor())

    assert "PyReentrantDescriptor" not in dw.equipment_names()
    dw.step()


def test_a_leaked_step_ports_handle_refuses_writes():
    dw = build_with(LeakyEquipment)
    dw.step()
    leaked = LeakyEquipment.leaked
    assert leaked is not None
    with pytest.raises(RuntimeError, match="after step"):
        leaked.add_electrical(active_power_w=1.0)


# ---------------------------------------------------------------------------
# Control dispatch
# ---------------------------------------------------------------------------


class Controllable(CustomEquipment):
    def __init__(self):
        super().__init__()
        self.applied: list[Signal] = []
        self.validated: list[Signal] = []

    def descriptor(self):
        from hares import ControlCapabilities

        return EquipmentDescriptor(
            name="PyControllable",
            end_use=EndUse.OTHER,
            equipment_type="PyControllable",
            control_capabilities=ControlCapabilities.POWER_SETPOINT,
        )

    def validate_control(self, signal):
        self.validated.append(signal)
        match signal:
            case Signal.PowerSetpoint(active_power_w=watts):
                if watts < 0.0:
                    raise ValueError("power setpoint must be non-negative")
            case _:
                raise ValueError("unsupported signal")

    def apply_control(self, signal):
        self.applied.append(signal)

    def step(self, env, dt_s, ports):
        return CoreOutput()


def test_control_signals_reach_validate_and_apply():
    from hares import ControlSignal

    dw = build_with(Controllable)
    valid = ControlSignal.power_setpoint(active_power_w=1000.0)
    assert dw.validate_control("PyControllable", valid) is True
    with pytest.raises(ValueError, match="non-negative"):
        dw.validate_control(
            "PyControllable", ControlSignal.power_setpoint(active_power_w=-1.0)
        )
    dw.step()


def test_check_control_preserves_validate_control_exception():
    from hares import ControlSignal

    dw = build_with(Controllable)
    with pytest.raises(ValueError, match="non-negative") as excinfo:
        dw.check_control(
            "PyControllable", ControlSignal.power_setpoint(active_power_w=-1.0)
        )
    assert type(excinfo.value) is ValueError
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "validate_control" in frames


def test_check_control_rejects_numeric_bounds_before_python_validation():
    from hares import ControlSignal
    from hares._hares import HaresSimulationError

    equipment = Controllable()
    dw = build_with(lambda: equipment)
    with pytest.raises(HaresSimulationError, match="min_soc invalid"):
        dw.check_control(
            "PyControllable",
            ControlSignal.power_setpoint(active_power_w=100.0, min_soc=1.5),
        )

    assert equipment.validated == []
    dw.step()


def test_declared_control_without_apply_control_fails_closed():
    from hares import ControlSignal
    from hares._hares import HaresEquipmentError, HaresSimulationError

    class MissingApply(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyMissingApply",
                end_use=EndUse.OTHER,
                equipment_type="PyMissingApply",
                control_capabilities=ControlCapabilities.POWER_SETPOINT,
            )

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = build_with(MissingApply)
    dw.apply_control(
        "PyMissingApply", ControlSignal.power_setpoint(active_power_w=500.0)
    )

    with pytest.raises(HaresEquipmentError, match="does not override apply_control"):
        dw.step()
    with pytest.raises(HaresSimulationError, match="does not override apply_control"):
        dw.step()


def test_immediate_declared_control_without_apply_control_uses_equipment_error():
    from hares import ControlSignal, EvConnectionState
    from hares._hares import HaresEquipmentError

    class MissingImmediateApply(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyMissingImmediateApply",
                end_use=EndUse.OTHER,
                equipment_type="PyMissingImmediateApply",
                control_capabilities=ControlCapabilities.EV_PLUG_IN,
            )

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = build_with(MissingImmediateApply)
    with pytest.raises(HaresEquipmentError, match="does not override apply_control"):
        dw.apply_control(
            "PyMissingImmediateApply",
            ControlSignal.ev_plug_in(EvConnectionState.HomePluggedIn),
        )


def test_apply_control_delivers_a_typed_signal():
    from hares import ControlSignal

    holder: dict[str, Any] = {}

    class Control(CustomEquipment):
        def __init__(self):
            super().__init__()
            self.applied: list[Signal] = []

        def descriptor(self):
            from hares import ControlCapabilities

            return EquipmentDescriptor(
                name="PyControl",
                end_use=EndUse.OTHER,
                equipment_type="PyControl",
                control_capabilities=ControlCapabilities.POWER_SETPOINT,
            )

        def apply_control(self, signal):
            self.applied.append(signal)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    holder["eq"] = Control()
    dw = build_with(lambda: holder["eq"])
    dw.apply_control("PyControl", ControlSignal.power_setpoint(active_power_w=500.0))
    dw.step()
    assert holder["eq"].applied
    assert isinstance(holder["eq"].applied[0], Signal.PowerSetpoint)


def test_thermal_model_does_not_double_invoke_update_control():
    holder: dict[str, Any] = {}

    class Thermal(CustomEquipment):
        def __init__(self):
            super().__init__()
            self.calls = 0

        def descriptor(self):
            return EquipmentDescriptor(
                name="PyThermal",
                end_use=EndUse.OTHER,
                equipment_type="PyThermal",
                stage=ExecutionStage.Thermal,
            )

        def update_control(self, env):
            self.calls += 1
            return Mode.Off

        def step(self, env, dt_s, ports):
            return CoreOutput()

    holder["eq"] = Thermal()
    dw = build_with(lambda: holder["eq"])
    before = holder["eq"].calls
    for _ in range(3):
        dw.step()
    assert holder["eq"].calls - before == 3, (
        "a non-overriding prepare_control must not invoke update_control twice per step"
    )


@pytest.mark.parametrize("hook_name", ["prepare_control", "update_control"])
def test_control_hook_exception_preserves_type_args_and_traceback(hook_name):
    state = {"fail": False}

    class FailingControlHook(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyFailingControlHook",
                end_use=EndUse.OTHER,
                equipment_type="PyFailingControlHook",
                stage=ExecutionStage.Thermal,
            )

        def prepare_control(self, env):
            if state["fail"] and hook_name == "prepare_control":
                raise Boom("prepare failed", 20)

        def update_control(self, env):
            if state["fail"] and hook_name == "update_control":
                raise Boom("update failed", 21)
            return Mode.Off

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = build_with(FailingControlHook)
    state["fail"] = True
    with pytest.raises(Boom) as excinfo:
        dw.step()
    expected = ("prepare failed", 20) if hook_name == "prepare_control" else ("update failed", 21)
    assert excinfo.value.args == expected
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert hook_name in frames


def test_apply_control_exception_preserves_traceback():
    from hares import ControlCapabilities, ControlSignal

    class BadApply(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBadApply",
                end_use=EndUse.OTHER,
                equipment_type="PyBadApply",
                control_capabilities=ControlCapabilities.POWER_SETPOINT,
            )

        def apply_control(self, signal):
            raise Boom("apply failed", 5)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = build_with(BadApply)
    dw.apply_control("PyBadApply", ControlSignal.power_setpoint(active_power_w=100.0))
    with pytest.raises(Boom) as excinfo:
        dw.step()
    assert excinfo.value.args == ("apply failed", 5)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "apply_control" in frames


def test_immediate_control_exception_preserves_traceback():
    from hares import ControlCapabilities, ControlSignal, EvConnectionState

    class BadImmediateApply(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyBadImmediateApply",
                end_use=EndUse.OTHER,
                equipment_type="PyBadImmediateApply",
                control_capabilities=ControlCapabilities.EV_PLUG_IN,
            )

        def apply_control(self, signal):
            raise Boom("immediate apply failed", 6)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = build_with(BadImmediateApply)
    with pytest.raises(Boom) as excinfo:
        dw.apply_control(
            "PyBadImmediateApply",
            ControlSignal.ev_plug_in(EvConnectionState.HomePluggedIn),
        )
    assert excinfo.value.args == ("immediate apply failed", 6)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "apply_control" in frames


def test_reset_stochastic_state_exception_preserves_traceback():
    state = {"fail": False}

    class FailingReset(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyFailingReset",
                end_use=EndUse.OTHER,
                equipment_type="PyFailingReset",
            )

        def reset_stochastic_state(self):
            if state["fail"]:
                raise Boom("stochastic reset failed", 22)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = build_with(FailingReset)
    state["fail"] = True
    with pytest.raises(Boom) as excinfo:
        dw.reset_with_seed(9)
    assert excinfo.value.args == ("stochastic reset failed", 22)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "reset_stochastic_state" in frames


def test_init_exception_preserves_traceback():
    class InitBoom(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyInitBoom",
                end_use=EndUse.OTHER,
                equipment_type="PyInitBoom",
            )

        def init(self, context):
            raise Boom("init failed", 3)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    with pytest.raises(Boom) as excinfo:
        build_with(InitBoom)
    assert excinfo.value.args == ("init failed", 3)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "init" in frames


def test_seeded_rebuild_preserves_init_exception():
    class Resettable(CustomEquipment):
        fail = False

        def descriptor(self):
            return EquipmentDescriptor(
                name="PyResettable",
                end_use=EndUse.OTHER,
                equipment_type="PyResettable",
            )

        def init(self, context):
            if type(self).fail:
                raise Boom("seeded init failed", 10)
            return CoreOutput()

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dw = build_with(Resettable)
    Resettable.fail = True
    with pytest.raises(Boom) as excinfo:
        dw.reset_with_seed(8)
    assert excinfo.value.args == ("seeded init failed", 10)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "init" in frames


def test_failed_reset_reports_new_error_and_preserves_the_old_latch():
    state: dict[str, str | None] = {"failure": None}

    class ResettableAfterFailure(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyResettableAfterFailure",
                end_use=EndUse.OTHER,
                equipment_type="PyResettableAfterFailure",
            )

        def init(self, context):
            if state["failure"] == "init":
                raise Boom("reset init failed", 11)
            return CoreOutput()

        def step(self, env, dt_s, ports):
            if state["failure"] == "step":
                raise Boom("original step failed", 12)
            return CoreOutput()

    dw = build_with(ResettableAfterFailure)
    state["failure"] = "step"
    with pytest.raises(Boom) as original:
        dw.step()
    assert original.value.args == ("original step failed", 12)

    state["failure"] = "init"
    with pytest.raises(Boom) as reset:
        dw.reset_with_seed(8)
    assert reset.value.args == ("reset init failed", 11)

    with pytest.raises(Boom) as latched:
        dw.step()
    assert latched.value.args == original.value.args


def test_unrelated_control_refusal_preserves_the_terminal_exception():
    from hares import ControlSignal

    state = {"fail": False}

    class Raising(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyTerminalLatch",
                end_use=EndUse.OTHER,
                equipment_type="PyTerminalLatch",
            )

        def step(self, env, dt_s, ports):
            if state["fail"]:
                raise Boom("terminal failure", 31)
            return CoreOutput()

    dw = build_with(Raising)
    state["fail"] = True
    with pytest.raises(Boom) as first:
        dw.step()

    assert (
        dw.validate_control(
            "missing", ControlSignal.power_setpoint(active_power_w=100.0)
        )
        is False
    )
    with pytest.raises(Boom) as second:
        dw.step()
    assert second.value.args == first.value.args == ("terminal failure", 31)


def test_nonterminal_hook_exception_does_not_masquerade_as_the_terminal_exception():
    from hares import ControlSignal

    state = {"fail_step": False, "fail_validate": False}

    class Raising(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyTwoFaults",
                end_use=EndUse.OTHER,
                equipment_type="PyTwoFaults",
                core_capabilities=CoreCapabilities.ELECTRIC,
                control_capabilities=ControlCapabilities.POWER_SETPOINT,
            )

        def init(self, context):
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

        def validate_control(self, signal):
            if state["fail_validate"]:
                raise Boom("validation failure", 7)
            return None

        def step(self, env, dt_s, ports):
            if state["fail_step"]:
                raise Boom("terminal failure", 31)
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

    dw = build_with(Raising)
    state["fail_step"] = True
    with pytest.raises(Boom) as terminal:
        dw.step()

    # A nonterminal call whose own hook raises surfaces its own exception,
    # never the exception the earlier terminal failure latched.
    state["fail_validate"] = True
    with pytest.raises(Boom) as validation:
        dw.validate_control(
            "PyTwoFaults", ControlSignal.power_setpoint(active_power_w=100.0)
        )
    assert validation.value.args == ("validation failure", 7)

    # The terminal exception is untouched: the latch keeps re-raising the
    # original on the next step.
    with pytest.raises(Boom) as again:
        dw.step()
    assert again.value.args == terminal.value.args == ("terminal failure", 31)


def test_terminal_failure_is_latched_and_reraised():
    state = {"fail": False}

    class Raising(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyLatched",
                end_use=EndUse.OTHER,
                equipment_type="PyLatched",
                core_capabilities=CoreCapabilities.ELECTRIC,
            )

        def init(self, context):
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

        def step(self, env, dt_s, ports):
            if state["fail"]:
                raise Boom("latched", 9)
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

    dw = build_with(Raising)
    state["fail"] = True
    with pytest.raises(Boom) as first:
        dw.step()
    with pytest.raises(Boom) as second:
        dw.step()
    assert second.value.args == first.value.args == ("latched", 9)
    with pytest.raises(Boom) as finished:
        dw.finish()
    assert finished.value.args == first.value.args

    state["fail"] = False
    dw.reset_with_seed(3)
    dw.step()


def test_port_core_mismatch_does_not_commit_staged_telemetry():
    state = {"mismatch": False}

    class Mismatched(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyMismatched",
                end_use=EndUse.OTHER,
                equipment_type="PyMismatched",
                core_capabilities=CoreCapabilities.ELECTRIC,
                telemetry_fields=[TelemetryField("power", "W", "power")],
            )

        def ports(self):
            return [PortDeclaration.electrical()]

        def init(self, context):
            self.set_output("power", 0.0)
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

        def step(self, env, dt_s, ports):
            port_watts = 200.0 if state["mismatch"] else 100.0
            ports.add_electrical(active_power_w=port_watts)
            self.set_output("power", port_watts)
            return CoreOutput(electric_w=100.0, electric_convention="consumption")

    dw = build_with(Mismatched)
    dw.step()
    state["mismatch"] = True
    with pytest.raises(ValueError, match="port/core electrical consistency"):
        dw.step()

    equipment = next(eq for eq in dw.equipment() if eq.name == "PyMismatched")
    assert equipment.telemetry()["power"] == 100.0


def test_hvac_port_core_mismatch_does_not_commit_staged_telemetry():
    state = {"mismatch": False}

    class MismatchedHvac(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyMismatchedHvac",
                end_use=EndUse.HVAC_HEATING,
                equipment_type="PyMismatchedHvac",
                core_capabilities=CoreCapabilities.THERMAL,
                telemetry_fields=[TelemetryField("heat", "W", "power")],
            )

        def ports(self):
            return [PortDeclaration.thermal(1)]

        def init(self, context):
            self.set_output("heat", 0.0)
            return CoreOutput(thermal_output_w=0.0)

        def step(self, env, dt_s, ports):
            port_watts = 200.0 if state["mismatch"] else 100.0
            ports.add_thermal(
                zone=1, sensible_w=port_watts, category=ThermalCategory.HvacHeating
            )
            self.set_output("heat", port_watts)
            return CoreOutput(thermal_output_w=100.0)

    dw = build_with(MismatchedHvac)
    dw.step()
    state["mismatch"] = True
    with pytest.raises(ValueError, match="HVAC thermal consistency"):
        dw.step()

    equipment = next(eq for eq in dw.equipment() if eq.name == "PyMismatchedHvac")
    assert equipment.telemetry()["heat"] == 100.0


def test_humidity_declaration_does_not_authorize_thermal_writes():
    class HumidityOnly(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyHumidityOnly",
                end_use=EndUse.OTHER,
                equipment_type="PyHumidityOnly",
            )

        def ports(self):
            return [PortDeclaration.humidity(1)]

        def step(self, env, dt_s, ports):
            ports.add_thermal(zone=1, sensible_w=100.0)
            return CoreOutput()

    with pytest.raises(ValueError, match="thermal zone 1 is not declared"):
        build_with(HumidityOnly)


# ---------------------------------------------------------------------------
# Assembled end-to-end journey
# ---------------------------------------------------------------------------


class DispatchHeater(CustomEquipment):
    """A stateful heater a factory registers. It follows an Actor's power
    setpoint and publishes its draw in kW, so the assembled journey exercises
    factory registration, warm-up, Signal dispatch, SI-to-display telemetry
    and the Arrow/Parquet schema metadata together."""

    def __init__(self) -> None:
        super().__init__()
        self.setpoint_w = 0.0
        self.steps = 0
        self.init_id = 0

    def descriptor(self) -> EquipmentDescriptor:
        from hares import ControlCapabilities

        return EquipmentDescriptor(
            name="PyDispatchHeater",
            end_use=EndUse.OTHER,
            equipment_type="PyDispatchHeater",
            fuel_type=FuelType.Electric,
            core_capabilities=CoreCapabilities.ELECTRIC,
            control_capabilities=ControlCapabilities.POWER_SETPOINT,
            telemetry_fields=[TelemetryField("power", "kW", "power")],
        )

    def ports(self):
        return [PortDeclaration.electrical(), PortDeclaration.thermal(1)]

    def init(self, context):
        self.init_id = context.equipment_id
        return CoreOutput(electric_w=0.0, electric_convention="consumption")

    def validate_control(self, signal):
        match signal:
            case Signal.PowerSetpoint(active_power_w=watts) if watts < 0.0:
                raise ValueError("power setpoint must be non-negative")
            case Signal.PowerSetpoint():
                pass
            case _:
                raise ValueError("unsupported signal")

    def apply_control(self, signal):
        match signal:
            case Signal.PowerSetpoint(active_power_w=watts):
                self.setpoint_w = watts

    def step(self, env, dt_s, ports):
        self.steps += 1
        ports.add_electrical(active_power_w=self.setpoint_w)
        ports.add_thermal(
            zone=1, sensible_w=self.setpoint_w, category=ThermalCategory.InternalGain
        )
        self.set_output("power", self.setpoint_w)
        return CoreOutput(electric_w=self.setpoint_w, electric_convention="consumption")


def _setpoint_actor(target: str, watts: float):
    """An Actor that dispatches one power setpoint to a named equipment every
    step, so the assembled journey drives the real control-dispatch path."""
    from hares import Actor, DispatchRequest

    class SetpointActor(Actor):
        def __init__(self) -> None:
            super().__init__()
            self.name = "SetpointActor"

        def decide(self, env):
            return [
                DispatchRequest.power_setpoint(target=target, active_power_w=watts)
            ]

    return SetpointActor()


COLUMN = "equipment:PyDispatchHeater:power"


def _column_metadata(arrow_stream, column: str) -> dict[bytes, bytes]:
    """The Arrow schema field metadata of one column, read off a stream."""
    import pyarrow as pa

    reader = pa.RecordBatchReader.from_stream(arrow_stream)
    return dict(reader.read_all().schema.field(column).metadata or {})


def test_assembled_journey_records_actor_dispatched_telemetry(tmp_path):
    """The assembled production journey end to end: a blueprint factory
    registers a stateful custom equipment, warm-up runs, an Actor dispatches
    a Signal to it, and the run records its declared telemetry at verbosity
    0, through a named Selection, and into Parquet, with the declared unit
    and its telemetry-field source in the Arrow schema."""
    import pyarrow.parquet as pq

    from hares import Destination, ReportSpec, Selection, SimulationConfig

    parquet_path = tmp_path / "assembled.parquet"
    bp = DwellingBlueprint.from_hpxml(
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
            reports=[
                ReportSpec("verbosity", Selection.verbosity(0), Destination.memory()),
                ReportSpec("named", Selection.named([COLUMN]), Destination.memory()),
                ReportSpec(
                    "file",
                    Selection.verbosity(0),
                    Destination.parquet(str(parquet_path), overwrite=True),
                ),
            ],
        ),
    )
    instances: list[DispatchHeater] = []

    def factory() -> DispatchHeater:
        instance = DispatchHeater()
        instances.append(instance)
        return instance

    bp.add_custom_equipment(factory)
    dw = bp.build()
    dw.add_actor(_setpoint_actor("PyDispatchHeater", 750.0))
    dw.initialize()

    result = dw.simulate()

    assert dw.health().warmup.outcome == "ran", (
        "the factory-registered equipment participates in warm-up"
    )
    heater = instances[-1]
    assert heater.init_id != 0, "init observes the assigned identity"
    assert heater.steps > 0
    assert heater.setpoint_w == 750.0, "the Actor's Signal reached the model"

    # 750 W declared in kW records 0.75 in both the verbosity-0 and the named
    # report, for every row the Actor drove.
    for name in ("verbosity", "named"):
        table = next(report for report in result.reports if report.name == name).table()
        assert table[COLUMN].to_list() == [0.75] * 10, name

    memory_metadata = _column_metadata(
        next(report for report in result.reports if report.name == "named").arrow(),
        COLUMN,
    )
    assert memory_metadata[b"unit"] == b"kW"
    assert memory_metadata[b"unit_source"] == b"telemetry_field"

    # The Parquet export round-trips the same column and schema metadata.
    parquet_table = pq.read_table(parquet_path)
    assert parquet_table.column(COLUMN).to_pylist() == [0.75] * 10
    parquet_metadata = dict(parquet_table.schema.field(COLUMN).metadata or {})
    assert parquet_metadata[b"unit"] == b"kW"
    assert parquet_metadata[b"unit_source"] == b"telemetry_field"


def test_live_service_replacement_reaches_added_and_replaced_custom_equipment():
    """A dynamically added or replaced Python equipment initializes from the
    dwelling's live electrical service, not its launch grid config."""
    from conftest import make_dwelling

    from hares import ElectricalService

    seen: list[tuple[str, float]] = []

    class VoltageRecorder(CustomEquipment):
        def __init__(self, equipment_name: str):
            super().__init__()
            self.equipment_name = equipment_name

        def descriptor(self) -> EquipmentDescriptor:
            return EquipmentDescriptor(
                name=self.equipment_name,
                end_use=EndUse.OTHER,
                equipment_type="VoltageRecorder",
                fuel_type=FuelType.Electric,
                core_capabilities=CoreCapabilities.ELECTRIC,
                telemetry_fields=[TelemetryField("power", "W", "power")],
            )

        def ports(self):
            return [PortDeclaration.electrical()]

        def init(self, context):
            seen.append((self.equipment_name, context.nominal_voltage_v))
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

        def step(self, env, dt_s, ports):
            ports.add_electrical(active_power_w=0.0)
            self.set_output("power", 0.0)
            return CoreOutput(electric_w=0.0, electric_convention="consumption")

    service: ElectricalService = {
        "phase": "single_phase",
        "line_to_neutral_v": 230.0,
        "standard": "iec",
        "busbar_rule": "service_rated",
        "main_breaker_a": 63,
    }
    dw = make_dwelling()
    dw.add_custom_equipment(VoltageRecorder("Before"))
    dw.set_electrical_service(service)
    dw.add_custom_equipment(VoltageRecorder("After"))
    dw.replace_equipment("Before", VoltageRecorder("Replaced"))
    assert seen == [("Before", 120.0), ("After", 230.0), ("Replaced", 230.0)]


def test_update_der_on_custom_equipment_fails_closed_without_mutation():
    """Calling Dwelling.update_der on a Python CustomEquipment fails closed:
    the custom boundary exposes no live DER configuration and the rejected
    request leaves the dwelling and its read-back unchanged."""
    dwelling = build_with(Heater)
    before = dwelling.resolved_model()
    entry = next(
        item for item in before["equipment"] if item["name"] == "PyHeater"
    )
    assert entry["inverter_capacity_va"] is None
    assert entry["der_1547"] is None

    with pytest.raises(ValueError, match="no live DER"):
        dwelling.update_der("PyHeater", inverter_capacity_va=5000.0)
    with pytest.raises(ValueError, match="no live DER"):
        dwelling.update_der("PyHeater", der_1547={"category": "III"})

    assert dwelling.resolved_model() == before


# ---------------------------------------------------------------------------
# Electrical service validation
# ---------------------------------------------------------------------------


def _service_recorder():
    captured: dict[str, Any] = {}

    class ServiceRecorder(CustomEquipment):
        def __init__(self):
            super().__init__()
            self.services: list[dict[str, Any]] = []

        def descriptor(self):
            return EquipmentDescriptor(
                name="PyServiceRecorder",
                end_use=EndUse.OTHER,
                equipment_type="PyServiceRecorder",
            )

        def validate_electrical_service(self, service):
            self.services.append(dict(service))

        def step(self, env, dt_s, ports):
            return CoreOutput()

    def factory():
        recorder = ServiceRecorder()
        captured["recorder"] = recorder
        return recorder

    dw = build_with(factory)
    return dw, captured["recorder"]


def _rejecting_service_equipment():
    captured: dict[str, Any] = {}

    class RejectingServiceEquipment(CustomEquipment):
        def __init__(self):
            super().__init__()
            self.marker = 0

        def descriptor(self):
            return EquipmentDescriptor(
                name="PyRejectingServiceEquipment",
                end_use=EndUse.OTHER,
                equipment_type="PyRejectingServiceEquipment",
            )

        def validate_electrical_service(self, service):
            raise ServiceRejection("candidate rejected", 7)

        def save_state(self):
            return str(self.marker).encode()

        def load_state(self, state):
            self.marker = int(state.decode())

        def step(self, env, dt_s, ports):
            return CoreOutput()

    def factory():
        equipment = RejectingServiceEquipment()
        captured["equipment"] = equipment
        return equipment

    dw = build_with(factory)
    return dw, captured["equipment"]


def test_validate_electrical_service_receives_resolved_service_on_live_mutations():
    dw, recorder = _service_recorder()
    dw.take_warnings()

    dw.set_electrical_service("iec_single_phase_230v")
    after_set = {
        "phase": "single_phase",
        "line_to_neutral_v": 230.0,
        "line_to_line_v": None,
        "standard": "iec",
        "busbar_rule": "service_rated",
        "main_breaker_a": None,
        "busbar_rating_a": None,
    }
    dw.upgrade_panel(200, busbar_rating_a=225)
    after_upgrade = {
        **after_set,
        "main_breaker_a": 200,
        "busbar_rating_a": 225,
    }

    assert recorder.services == [after_set, after_upgrade]
    assert dw.resolved_model()["electrical_service"] == after_upgrade


def test_set_electrical_service_propagates_hook_exception_and_rolls_back():
    dw, equipment = _rejecting_service_equipment()
    dw.step()
    equipment.marker = 3
    dw.take_warnings()
    before_model = dw.resolved_model()
    before_state = bytes(dw.save_state())

    with pytest.raises(ServiceRejection, match="candidate rejected") as excinfo:
        dw.set_electrical_service("iec_single_phase_230v")

    assert type(excinfo.value) is ServiceRejection
    assert excinfo.value.args == ("candidate rejected", 7)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "validate_electrical_service" in frames
    assert dw.resolved_model() == before_model
    assert dw.take_warnings() == []
    assert bytes(dw.save_state()) == before_state
    assert equipment.marker == 3
    dw.step()


def test_upgrade_panel_propagates_hook_exception_and_rolls_back():
    dw, equipment = _rejecting_service_equipment()
    dw.step()
    equipment.marker = 4
    dw.take_warnings()
    before_model = dw.resolved_model()
    before_state = bytes(dw.save_state())

    with pytest.raises(ServiceRejection, match="candidate rejected") as excinfo:
        dw.upgrade_panel(200)

    assert type(excinfo.value) is ServiceRejection
    assert excinfo.value.args == ("candidate rejected", 7)
    frames = [frame.name for frame in __import__("traceback").extract_tb(excinfo.tb)]
    assert "validate_electrical_service" in frames
    assert dw.resolved_model() == before_model
    assert dw.take_warnings() == []
    assert bytes(dw.save_state()) == before_state
    assert equipment.marker == 4
    dw.step()
