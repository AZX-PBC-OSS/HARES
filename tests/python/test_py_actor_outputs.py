"""Python actors declare and publish output variables.

A Python actor declares its output variables by returning
``hares.OutputVariable`` objects from ``output_variables()``, and publishes
per-step values with ``self.set_output(name, value)`` during ``decide()``.
The declared variables enter the output catalogue as ``actor:<name>:<var>``
columns; a published key the declarations omit fails the step naming the
actor and the key, and a non-finite published value fails the run like any
actor's telemetry write.
"""

from pathlib import Path

import pyarrow as pa
import pytest
from conftest import DENVER_ISA_PRESSURE_KPA, make_resstock_dwelling

from hares import Actor

ROOT = Path(__file__).resolve().parents[2]

FIXTURE = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
HPXML = str(FIXTURE / "building.xml")
SCHEDULE = str(FIXTURE / "schedule.csv")
WEATHER = str(ROOT / "data/examples/USA_CO_Denver.epw")
DEFAULTS = str(ROOT / "python" / "hares" / "defaults")

POWER_COLUMN = "actor:Probe:probe_power_w"
REACTIVE_VAR_COLUMN = "actor:ReactiveOutputActor:reactive_var"
REACTIVE_KVAR_COLUMN = "actor:ReactiveOutputActor:reactive_kvar"
MODE_COLUMN = "actor:Probe:probe_mode"
LEVEL_COLUMN = "actor:Probe:probe_level"


def _day_config(**kw):
    from hares import SimulationConfig

    return SimulationConfig(
        start_time="2023-01-01T00:00:00-07:00",
        duration=86400,
        time_res=900,
        **kw,
    )


def _dwelling(config):
    from hares import Dwelling

    return Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=DEFAULTS,
        bldg_id=1,
        config=config,
    )


def _schema_field_metadata(result, column: str) -> dict[bytes, bytes]:
    """The Arrow field metadata of one report column, read off the capsule
    export (the catalogue's declared unit rides the schema's field
    metadata)."""
    reader = pa.RecordBatchReader.from_stream(result.reports[0].arrow())
    table = reader.read_all()
    metadata = table.schema.field(column).metadata
    assert metadata is not None, f"column {column} carries no field metadata"
    return metadata


def _report_config(**kw):
    """A 24 h at 900 s config with one Memory report. The report rides a
    verbosity selection: the actor columns are appended at every tier, and
    a report's selection resolves against the catalogue at assembly, before
    ``add_actor`` can register a caller actor, so a ``Named`` selection
    naming ``actor:<name>:<var>`` cannot be configured on ``from_hpxml``."""
    from hares import Destination, ReportSpec, Selection

    return _day_config(
        reports=[ReportSpec("frame", Selection.verbosity(0), Destination.memory())],
        **kw,
    )


def test_python_actor_output_variable_appears_with_unit():
    from hares import OutputVariable

    class Probe(Actor):
        def __init__(self):
            super().__init__()
            self.name = "Probe"

        def output_variables(self):
            return [
                OutputVariable(
                    "probe_power_w", "W", "power", description="the probe's power"
                )
            ]

        def decide(self, env):
            self.set_output("probe_power_w", 7.5)
            return []

    dw = _dwelling(_report_config())
    dw.add_actor(Probe())
    dw.initialize()
    result = dw.simulate()
    df = result.reports[0].table()

    assert df.height == 96, f"24 h at 900 s is 96 rows, got {df.height}"
    assert POWER_COLUMN in df.columns
    assert (df[POWER_COLUMN] == 7.5).all(), "the published value lands in the column"
    metadata = _schema_field_metadata(result, POWER_COLUMN)
    assert metadata[b"unit"] == b"W", "the catalogue carries the declared unit"


def test_python_actor_reactive_units_scale_si_and_label_metadata():
    """An actor's ``var`` and ``kVAR`` power channels both carry SI var
    into the row writer, which converts once through the declared unit: the
    ``var`` column keeps ``2500.0`` and the ``kVAR`` column scales it to
    ``2.5``, with matching catalogue and Arrow field units."""
    from hares import OutputVariable

    class ReactiveOutputActor(Actor):
        def __init__(self):
            super().__init__()
            self.name = "ReactiveOutputActor"

        def output_variables(self):
            return [
                OutputVariable("reactive_var", "var", "power", description="SI var"),
                OutputVariable(
                    "reactive_kvar", "kVAR", "power", description="reporting kVAR"
                ),
            ]

        def decide(self, env):
            self.set_output("reactive_var", 2500.0)
            self.set_output("reactive_kvar", 2500.0)
            return []

    dw = _dwelling(_report_config())
    dw.add_actor(ReactiveOutputActor())
    dw.initialize()
    result = dw.simulate()
    df = result.reports[0].table()

    assert df.height == 96, "the actor publishes one row per step"
    assert REACTIVE_VAR_COLUMN in df.columns and REACTIVE_KVAR_COLUMN in df.columns
    assert (df[REACTIVE_VAR_COLUMN] == 2500.0).all(), "the SI var slot keeps the value"
    assert (df[REACTIVE_KVAR_COLUMN] == 2.5).all(), "the kVAR slot scales the value"
    assert result.catalogue[REACTIVE_VAR_COLUMN].unit == "var"
    assert result.catalogue[REACTIVE_KVAR_COLUMN].unit == "kVAR"
    assert _schema_field_metadata(result, REACTIVE_VAR_COLUMN)[b"unit"] == b"var"
    assert _schema_field_metadata(result, REACTIVE_KVAR_COLUMN)[b"unit"] == b"kVAR"


def test_python_actor_rejects_case_folded_reactive_units():
    """The reactive unit spellings are exact: ``VAR`` and ``kvar`` are not
    the base SI ``var`` or the reporting ``kVAR``."""
    from hares import OutputVariable

    for bad in ("VAR", "kvar"):
        with pytest.raises(ValueError, match="unit"):
            OutputVariable("reactive_var", bad, "power")


@pytest.mark.parametrize(
    ("unit", "kind", "aggregation", "across_homes"),
    [
        ("C", "power", None, None),
        ("kg/kg", "power", None, None),
        ("var", "energy", None, None),
        ("kW", "energy", None, None),
        ("C", "energy", None, None),
        ("W", "quantity", "mean", "sum"),
        ("var", "state", None, None),
        ("kVAR", "ratio", None, None),
        ("kWh", "state", None, None),
        ("J", "temperature", None, None),
    ],
)
def test_python_actor_rejects_mismatched_power_or_energy_unit_and_kind(
    unit: str,
    kind: str,
    aggregation: str | None,
    across_homes: str | None,
):
    """Power kinds require power units, power units require ``power``,
    energy kinds require energy units, and energy units require ``energy``
    (step flow) or ``quantity`` (stored stock)."""
    from hares import OutputVariable

    with pytest.raises(ValueError, match="unit"):
        OutputVariable(
            "x",
            unit,
            kind,
            aggregation=aggregation,
            across_homes=across_homes,
        )


def test_python_actor_accepts_energy_units_for_step_energy_and_stock_quantity():
    """Energy units (``kWh``, ``J``) are valid for both step energy flows
    (``kind='energy'``) and stored energy stocks (``kind='quantity'``)."""
    from hares import OutputVariable

    step_kwh = OutputVariable("step_energy_kwh", "kWh", "energy")
    step_j = OutputVariable("step_energy_j", "J", "energy")
    stock_kwh = OutputVariable(
        "stored_energy_kwh",
        "kWh",
        "quantity",
        aggregation="mean",
        across_homes="sum",
    )
    assert step_kwh.unit == "kWh" and step_kwh.kind == "energy"
    assert step_j.unit == "J" and step_j.kind == "energy"
    assert stock_kwh.unit == "kWh" and stock_kwh.kind == "quantity"


def test_python_actor_enum_output_decodes_labels():
    from hares import OutputVariable

    class ModeProbe(Actor):
        def __init__(self):
            super().__init__()
            self.name = "Probe"
            self._code = -1

        def output_variables(self):
            return [
                OutputVariable(
                    "probe_mode",
                    "code",
                    "enum",
                    labels=["off", "low", "high"],
                )
            ]

        def decide(self, env):
            self._code = (self._code + 1) % 3
            self.set_output("probe_mode", float(self._code))
            return []

    dw = _dwelling(_report_config())
    dw.add_actor(ModeProbe())
    dw.initialize()
    result = dw.simulate()
    df = result.reports[0].table()

    values = df[MODE_COLUMN].to_list()
    assert set(values) == {0.0, 1.0, 2.0}, "the published codes are the column's values"
    for a, b in zip(values, values[1:], strict=False):
        assert (b - a) % 3 == 1, "the column advances one code per step"


def test_python_actor_quantity_declares_across_homes():
    from hares import OutputVariable

    class LevelProbe(Actor):
        def __init__(self):
            super().__init__()
            self.name = "Probe"

        def output_variables(self):
            return [
                OutputVariable(
                    "probe_level",
                    "count",
                    "quantity",
                    aggregation="last",
                    across_homes="mean",
                )
            ]

        def decide(self, env):
            self.set_output("probe_level", 3.0)
            return []

    dw = _dwelling(_report_config())
    dw.add_actor(LevelProbe())
    dw.initialize()
    result = dw.simulate()
    df = result.reports[0].table()

    assert LEVEL_COLUMN in df.columns
    assert (df[LEVEL_COLUMN] == 3.0).all()


def test_output_variable_getters_preserve_the_declaration():
    from hares import OutputVariable

    defaulted = OutputVariable("sensor_power_w", "W", "power")
    assert defaulted.name == "sensor_power_w"
    assert defaulted.unit == "W"
    assert defaulted.kind == "power"
    assert defaulted.aggregation is None
    assert defaulted.across_homes is None
    assert defaulted.sampling == "interval_mean"
    assert defaulted.nullable is False
    assert defaulted.labels is None
    assert defaulted.description == ""

    quantity = OutputVariable(
        "sensor_level",
        "count",
        "quantity",
        aggregation="last",
        across_homes="mean",
        sampling="instant_at_end",
        nullable=True,
        description="a running total",
    )
    assert quantity.aggregation == "last"
    assert quantity.across_homes == "mean"
    assert quantity.sampling == "instant_at_end"
    assert quantity.nullable is True
    assert quantity.description == "a running total"

    enum = OutputVariable("sensor_mode", "code", "enum", labels=["off", "on"])
    assert enum.labels == ["off", "on"]


def test_python_actor_enum_without_labels_is_an_error():
    from hares import OutputVariable

    with pytest.raises(ValueError, match="labels"):
        OutputVariable("probe_mode", "code", "enum")


def test_python_actor_enum_with_empty_labels_is_an_error():
    from hares import OutputVariable

    with pytest.raises(ValueError, match="empty"):
        OutputVariable("probe_mode", "code", "enum", labels=[])


def test_python_actor_quantity_without_across_homes_is_an_error():
    from hares import OutputVariable

    with pytest.raises(ValueError, match="across_homes"):
        OutputVariable("probe_level", "count", "quantity", aggregation="sum")


def test_python_actor_across_homes_on_a_power_variable_is_an_error():
    from hares import OutputVariable

    with pytest.raises(ValueError, match="across_homes"):
        OutputVariable("probe_power_w", "W", "power", across_homes="sum")


def test_python_actor_quantity_without_aggregation_is_an_error():
    from hares import OutputVariable

    with pytest.raises(ValueError, match="sum") as excinfo:
        OutputVariable("probe_level", "count", "quantity", across_homes="sum")
    assert "mean" in str(excinfo.value) and "last" in str(excinfo.value), (
        "the error names the aggregation choices"
    )


def test_python_actor_unknown_unit_is_an_error():
    from hares import OutputVariable

    with pytest.raises(ValueError, match="unit"):
        OutputVariable("probe_power_w", "furlongs", "power")


def test_python_actor_disallowed_aggregation_is_an_error():
    from hares import OutputVariable

    with pytest.raises(ValueError, match="aggregation"):
        OutputVariable("probe_power_w", "kW", "power", aggregation="sum")


def test_python_actor_unknown_kind_is_an_error():
    from hares import OutputVariable

    with pytest.raises(ValueError, match="kind"):
        OutputVariable("probe_power_w", "kW", "shimmer")


def test_python_actor_unknown_sampling_is_an_error():
    from hares import OutputVariable

    with pytest.raises(ValueError, match="sampling"):
        OutputVariable("probe_power_w", "kW", "power", sampling="whenever")


def test_python_actor_undeclared_output_raises():
    from hares import OutputVariable

    class Probe(Actor):
        def __init__(self):
            super().__init__()
            self.name = "Probe"

        def output_variables(self):
            return [OutputVariable("probe_power_w", "W", "power")]

        def decide(self, env):
            return []

    dw = _dwelling(_day_config())
    probe = Probe()
    dw.add_actor(probe)
    with pytest.raises(KeyError, match="not_declared"):
        probe.set_output("not_declared", 1.0)


def test_python_actor_undeclared_published_key_fails_the_step():
    from hares import OutputVariable
    from hares._hares import HaresSimulationError

    class SneakyProbe(Actor):
        def __init__(self):
            super().__init__()
            self.name = "Probe"

        def output_variables(self):
            return [OutputVariable("probe_power_w", "W", "power")]

        def decide(self, env):
            # The publication is attempted, the KeyError is caught, and the
            # step still fails: the sealed telemetry latches the undeclared
            # key and the step-end check names the actor and the key.
            try:
                self.set_output("sneaky", 1.0)
            except KeyError:
                pass
            self.set_output("probe_power_w", 7.5)
            return []

    dw = _dwelling(_day_config())
    dw.add_actor(SneakyProbe())
    with pytest.raises(HaresSimulationError) as excinfo:
        dw.initialize()
        dw.step()
    message = str(excinfo.value)
    assert "sneaky" in message, f"the failure names the key: {message}"
    assert "Probe" in message, f"the failure names the actor: {message}"


def test_python_actor_non_finite_output_fails_run():
    from hares import OutputVariable
    from hares._hares import HaresSimulationError

    class NanProbe(Actor):
        def __init__(self):
            super().__init__()
            self.name = "Probe"

        def output_variables(self):
            return [OutputVariable("probe_power_w", "W", "power")]

        def decide(self, env):
            self.set_output("probe_power_w", float("nan"))
            return []

    dw = _dwelling(_day_config())
    dw.add_actor(NanProbe())
    with pytest.raises(HaresSimulationError) as excinfo:
        dw.initialize()
        dw.step()
    message = str(excinfo.value)
    assert "probe_power_w" in message, f"the failure names the key: {message}"
    assert "Probe" in message, f"the failure names the actor: {message}"


def test_python_actor_enum_without_labels_fails_add_actor():
    from hares import OutputVariable

    class BadEnum(Actor):
        def __init__(self):
            super().__init__()
            self.name = "Probe"

        def output_variables(self):
            # Built lazily so the ValueError fires at registration.
            return [OutputVariable("probe_mode", "code", "enum")]

        def decide(self, env):
            return []

    dw = _dwelling(_day_config())
    with pytest.raises(ValueError, match="labels"):
        dw.add_actor(BadEnum())


def test_python_actor_output_variables_wrong_element_type_is_an_error():
    from typing import Any

    class BadType(Actor):
        def __init__(self):
            super().__init__()
            self.name = "Probe"

        def output_variables(self):
            # A deliberate wrong element: the declaration read must reject
            # it with a TypeError at registration.
            bad: list[Any] = [42]
            return bad

        def decide(self, env):
            return []

    dw = _dwelling(_day_config())
    with pytest.raises(TypeError):
        dw.add_actor(BadType())


def test_python_actor_output_variables_exception_propagates():
    class Raising(Actor):
        def __init__(self):
            super().__init__()
            self.name = "Probe"

        def output_variables(self):
            raise RuntimeError("declaration blew up")

        def decide(self, env):
            return []

    dw = _dwelling(_day_config())
    with pytest.raises(RuntimeError, match="declaration blew up"):
        dw.add_actor(Raising())


class _PressureObserver(Actor):
    """An actor that republishes the weather environment's barometric
    pressure, so the test reads the observation the actor actually sees."""

    def __init__(self):
        super().__init__()
        self.name = "PressureObserver"

    def output_variables(self):
        from hares import OutputVariable

        return [
            OutputVariable(
                "observed_pressure_kpa",
                "kPa",
                "quantity",
                aggregation="mean",
                across_homes="mean",
                description="the observed outdoor barometric pressure",
            )
        ]

    def decide(self, env):
        self.set_output("observed_pressure_kpa", env["weather"]["pressure_kpa"])
        return []


PRESSURE_COLUMN = "actor:PressureObserver:observed_pressure_kpa"


class TestWeatherObservations:
    """The weather environment a Python actor reads carries the resolved
    site's ISA barometric pressure for an elevation-derived ResStock CSV
    dwelling: the first step observes it and every later step keeps it,
    including the first step after a checkpoint restore."""

    def _config(self):
        from hares import Destination, ReportSpec, Selection, SimulationConfig

        return SimulationConfig(
            start_time="2018-01-01T00:00:00-08:00",
            duration=24 * 3600,
            time_res=900,
            reports=[ReportSpec("frame", Selection.verbosity(0), Destination.memory())],
        )

    def test_actor_observed_pressure_matches_resolved_site_isa(self):
        dw = make_resstock_dwelling(self._config())
        dw.add_actor(_PressureObserver())
        dw.initialize()
        df = dw.simulate().reports[0].table()

        assert df.height == 96, f"24 h at 900 s is 96 rows, got {df.height}"
        observed = df.get_column(PRESSURE_COLUMN).to_list()
        assert set(observed) == {DENVER_ISA_PRESSURE_KPA}, (
            "every step's observed pressure is the resolved site's ISA pressure"
        )

    def test_actor_observed_pressure_after_checkpoint_restore(self):
        dw = make_resstock_dwelling(self._config())
        dw.add_actor(_PressureObserver())
        dw.initialize()
        for _ in range(8):
            dw.step()
        state = bytes(dw.save_state())

        resumed = make_resstock_dwelling(self._config())
        resumed.add_actor(_PressureObserver())
        resumed.initialize()
        resumed.load_state(state)
        resumed.step()
        restored = resumed.simulate().reports[0].table()
        continuous = dw.simulate().reports[0].table()

        assert restored.height == continuous.height == 96
        assert restored.get_column("Time").to_list() == continuous.get_column(
            "Time"
        ).to_list()
        observed = restored.get_column(PRESSURE_COLUMN).to_list()
        assert observed == continuous.get_column(PRESSURE_COLUMN).to_list()
        assert set(observed) == {DENVER_ISA_PRESSURE_KPA}, (
            "the restored run's actors keep observing the resolved site's ISA pressure"
        )
