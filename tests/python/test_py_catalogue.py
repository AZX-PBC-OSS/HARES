"""The variable catalogue and metrics_from_table in Python.

The Python Catalogue surface over the Rust catalogue
(Dwelling.catalogue()): every variable's name, unit, kind, aggregation,
sampling, nullability, source, labels, across-homes rule and description
readable, the digest, the iteration, and hares.metrics_from_table over
any __arrow_c_stream__ table plus the catalogue. The RED tests here are
written against that surface before it exists.
"""

from __future__ import annotations

from datetime import timedelta
from pathlib import Path
from typing import Any, cast

import pytest

ROOT = Path(__file__).resolve().parents[2]
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"

FIXTURE = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
HPXML = str(FIXTURE / "building.xml")
SCHEDULE = str(FIXTURE / "schedule.csv")
WEATHER = str(ROOT / "data/examples/USA_CO_Denver.epw")

TIME_COLUMN = "Time"


def result_config(**extra: Any):
    """The acceptance fixture's config: the cz4a inputs, start
    2023-01-01T00:00:00-07:00, 24 h at 900 s, one Verbosity(8) Memory
    report, the metrics request on."""
    from hares import Destination, ReportSpec, Selection, SimulationConfig

    return SimulationConfig(
        start_time="2023-01-01T00:00:00-07:00",
        duration=86400,
        time_res=900,
        output_chunk_size=40,
        metrics=True,
        reports=[ReportSpec("frame", Selection.verbosity(8), Destination.memory())],
        **extra,
    )


def build(config: Any, **kw: Any):
    from hares import Dwelling

    dw = Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=config,
        **kw,
    )
    dw.initialize()
    return dw


def dwelling_with_battery():
    """The acceptance dwelling with a battery added: the battery's
    declarations join the catalogue on the roster change."""
    from hares import Battery

    dw = build(result_config())
    dw.add_battery(Battery("Battery", capacity_j=48600000, max_charge_w=5000, max_discharge_w=5000))
    return dw


@pytest.fixture(scope="module")
def result():
    """One run over the acceptance fixture: the RunResult the catalogue
    and metrics tests read."""
    return build(result_config()).simulate()


def test_catalogue_unit_lookup_works_after_polars_import(result) -> None:
    """Every value column of a Verbosity(8) table resolves to a Variable
    with a unit read from the catalogue, not from the frame: polars drops
    Arrow field metadata on import, and the lookup works anyway. (The
    Time column is the row's index, not a catalogue variable.)"""
    import polars  # noqa: F401  (the import that drops the metadata)

    catalogue = result.catalogue
    frame = result.reports[0].table()
    assert len(catalogue) > 0
    assert [v.name for v in catalogue] == [v.name for v in catalogue.variables()]
    for column in frame.columns:
        if column == TIME_COLUMN:
            continue
        variable = catalogue[column]
        assert isinstance(variable.unit, str), column
    assert catalogue["Total Electric Power (kW)"].unit == "kW"
    assert catalogue["ASHP Heater Supply Temperature (C)"].unit == "C"
    with pytest.raises(KeyError):
        catalogue["Not A Column"]


def test_catalogue_json_round_trips(result) -> None:
    """to_json/from_json round trip: the rebuilt catalogue's variables,
    digest and equality are the originals'."""
    from hares import Catalogue

    catalogue = result.catalogue
    rebuilt = Catalogue.from_json(catalogue.to_json())
    assert rebuilt == catalogue
    assert rebuilt.digest() == catalogue.digest()
    assert [v.name for v in rebuilt] == [v.name for v in catalogue]


def test_catalogue_json_round_trips_reactive_units() -> None:
    """The ``var`` and ``kVAR`` units survive a to_json/from_json round
    trip: a diagnostics-requesting dwelling declares ``electrical_net_var``
    as ``var`` and ``Total Reactive Power (kVAR)`` as ``kVAR``, and the
    rebuilt catalogue carries both unchanged."""
    import json

    from hares import Catalogue

    catalogue = build(result_config(diagnostics=True)).catalogue()
    reactive = {v.name: v.unit for v in catalogue if v.unit in ("var", "kVAR")}
    assert reactive.get("electrical_net_var") == "var"
    assert reactive.get("Total Reactive Power (kVAR)") == "kVAR"

    payload = catalogue.to_json()
    definitions = json.loads(payload)
    units_by_name = {definition["name"]: definition["unit"] for definition in definitions}
    assert units_by_name["electrical_net_var"] == "VoltAmpereReactive"
    assert units_by_name["Total Reactive Power (kVAR)"] == "KilovoltAmpereReactive"

    rebuilt = Catalogue.from_json(payload)
    rebuilt_reactive = {v.name: v.unit for v in rebuilt if v.unit in ("var", "kVAR")}
    assert rebuilt_reactive == reactive
    assert rebuilt.digest() == catalogue.digest()


def test_enum_codes_decode_to_labels(result) -> None:
    """An enum variable's labels decode the column's codes: every code in
    the frame is an index into the variable's label list."""
    catalogue = result.catalogue
    variable = catalogue["ASHP Heater Mode (-)"]
    assert variable.kind == "enum"
    labels = variable.labels
    assert labels is not None
    assert len(labels) > 0
    assert all(isinstance(label, str) for label in labels)

    frame = result.reports[0].table()
    codes = frame["ASHP Heater Mode (-)"].unique().drop_nulls().to_list()
    assert codes, "the mode column carries codes over the day"
    for code in codes:
        assert 0 <= int(code) < len(labels), f"code {code} outside the label table"
        assert isinstance(labels[int(code)], str)


def test_catalogue_available_before_first_step() -> None:
    """Dwelling.catalogue() on a dwelling built without warm-up and not
    yet stepped equals RunResult.catalogue of the same dwelling after one
    step: the catalogue is readable from build on and does not move."""
    catalogue_before = build(result_config()).catalogue()
    assert len(catalogue_before.variables()) > 0
    assert isinstance(catalogue_before.digest(), str) and catalogue_before.digest()

    dw = build(result_config())
    catalogue_at_build = dw.catalogue()
    dw.step()
    result = dw.finish()

    assert result.catalogue == catalogue_at_build
    assert result.catalogue.digest() == catalogue_before.digest()


def test_variable_descriptions_come_from_declarations() -> None:
    """Every catalogue Variable carries its declaring site's description,
    the battery's declarations included. (The entry named the battery's
    DECLARED_CAPACITY_KWH variable: that telemetry key is scope internal
    and never becomes a catalogue column, so the pin runs on the
    battery's declared variables and on the declaration itself, through
    the battery descriptor's telemetry fields.)"""
    dw = dwelling_with_battery()
    catalogue = dw.catalogue()
    for variable in catalogue.variables():
        assert isinstance(variable.description, str) and variable.description, variable.name

    assert catalogue["Battery SOC (-)"].description == "State of charge"

    battery = next(
        descriptor
        for descriptor in dw.equipment_descriptors()
        if descriptor.name == "Battery"
    )
    declared = {field.name: field.description for field in battery.telemetry_fields}
    assert declared["declared_capacity_kwh"] == "Declared pack capacity from config"


def test_quantity_variables_carry_across_homes(result) -> None:
    """Every quantity Variable declares its across-homes rule (sum or
    mean); every other kind carries None."""
    for variable in result.catalogue.variables():
        if variable.kind == "quantity":
            assert variable.across_homes in ("sum", "mean"), variable.name
        else:
            assert variable.across_homes is None, variable.name


def test_metrics_from_table_matches_run_metrics_in_python(result) -> None:
    """metrics_from_table over the report's arrow() table and the run's
    catalogue equals the run's own metrics field for field."""
    from hares import metrics_from_table

    table = result.reports[0].arrow()
    from_table = metrics_from_table(table, result.catalogue, 900)
    assert from_table == result.metrics

    # The timedelta spelling of the step resolution computes the same
    # metrics.
    again = metrics_from_table(
        result.reports[0].arrow(), result.catalogue, timedelta(seconds=900)
    )
    assert again == result.metrics


def test_metrics_from_table_scores_the_seasonal_efficiency_fields(result) -> None:
    """The table feed scores the new seasonal efficiency fields on the
    run's bits: the guarded COP, the seasonal EER and both runtime
    fractions equal the run's own."""
    from hares import metrics_from_table

    in_run = result.metrics.efficiency
    from_table = metrics_from_table(result.reports[0].arrow(), result.catalogue, 900)
    scored = from_table.efficiency
    assert scored.hvac_heating_cop == in_run.hvac_heating_cop
    assert scored.hvac_cooling_cop == in_run.hvac_cooling_cop
    assert scored.hvac_cooling_seasonal_eer == in_run.hvac_cooling_seasonal_eer
    assert scored.hvac_heating_runtime_fraction == in_run.hvac_heating_runtime_fraction
    assert scored.hvac_cooling_runtime_fraction == in_run.hvac_cooling_runtime_fraction


def test_metrics_from_table_honours_a_custom_guard_threshold(result) -> None:
    """A runtime guard above the run's active fraction suppresses the
    seasonal COP and its EER through the binding, while the runtime
    fraction still reports the observed value."""
    from hares import metrics_from_table

    table = result.reports[0].arrow()
    default = metrics_from_table(table, result.catalogue, 900)
    assert default.efficiency.hvac_heating_cop is not None
    fraction = default.efficiency.hvac_heating_runtime_fraction
    assert fraction is not None and 0.0 < fraction < 1.0

    guarded = metrics_from_table(
        table, result.catalogue, 900, metrics_min_hvac_runtime_fraction=1.0
    )
    assert guarded.efficiency.hvac_heating_cop is None
    assert guarded.efficiency.hvac_cooling_seasonal_eer is None
    assert guarded.efficiency.hvac_heating_runtime_fraction == fraction


def test_metrics_from_table_honours_a_custom_delivered_energy_guard(result) -> None:
    """A delivered-energy guard above the run's heating output suppresses
    the COP without hiding the observed runtime fraction."""
    from hares import metrics_from_table

    table = result.reports[0].arrow()
    default = metrics_from_table(table, result.catalogue, 900)
    assert default.efficiency.hvac_heating_cop is not None
    loads = default.envelope_loads_kwh
    assert loads is not None and loads.hvac_heating_kwh > 0.0

    guarded = metrics_from_table(
        table,
        result.catalogue,
        900,
        metrics_min_hvac_delivered_j=loads.hvac_heating_kwh * 3_600_000.0 * 2.0,
    )
    assert guarded.efficiency.hvac_heating_cop is None
    assert (
        guarded.efficiency.hvac_heating_runtime_fraction
        == default.efficiency.hvac_heating_runtime_fraction
    )


def test_metrics_from_table_guard_thresholds_are_keyword_only(result) -> None:
    """The guard thresholds cannot be mistaken for another positional
    argument: Python refuses them outside their declared keyword-only
    surface."""
    from hares import metrics_from_table

    positional_call = cast("Any", metrics_from_table)
    with pytest.raises(TypeError):
        positional_call(result.reports[0].arrow(), result.catalogue, 900, None, 0.5)


@pytest.mark.parametrize(
    ("kwargs", "message"),
    [
        ({"metrics_min_hvac_runtime_fraction": 2.0}, "min_runtime_fraction"),
        ({"metrics_min_hvac_runtime_fraction": float("nan")}, "min_runtime_fraction"),
        ({"metrics_min_hvac_delivered_j": -1.0}, "min_delivered_j"),
        ({"metrics_min_hvac_delivered_j": float("inf")}, "min_delivered_j"),
    ],
    ids=["fraction-above-one", "fraction-nan", "delivered-negative", "delivered-infinity"],
)
def test_metrics_from_table_rejects_an_invalid_guard(result, kwargs, message) -> None:
    """An invalid guard threshold is a ValueError naming the offending
    bound, the same error class SimulationConfig's validation raises."""
    from hares import metrics_from_table

    with pytest.raises(ValueError, match=message):
        metrics_from_table(result.reports[0].arrow(), result.catalogue, 900, **kwargs)


def test_metrics_from_table_keeps_the_deadband_error_class(result) -> None:
    """An invalid setpoint deadband stays the typed simulation error: only
    the guard kwargs map to ValueError."""
    from hares import metrics_from_table
    from hares._hares import HaresSimulationError

    with pytest.raises(HaresSimulationError, match="setpoint_deadband_c"):
        metrics_from_table(
            result.reports[0].arrow(), result.catalogue, 900, setpoint_deadband_c=-1.0
        )


def test_metrics_from_table_rejects_a_reduced_table(result) -> None:
    """An Hourly-reduced table passed with the step resolution is an
    error naming the mismatch, not wrong metrics."""
    import polars as pl

    from hares import metrics_from_table

    frame = result.reports[0].table()
    reduced = frame.group_by_dynamic(
        TIME_COLUMN, every="1h"
    ).agg([pl.col(c).mean() for c in frame.columns if c != TIME_COLUMN])
    with pytest.raises(Exception, match="Timestep"):
        metrics_from_table(reduced, result.catalogue, 900)


def test_metrics_from_table_rejects_a_non_stream_table(result) -> None:
    """A table without __arrow_c_stream__ is a TypeError naming the
    type."""
    from hares import metrics_from_table

    not_a_table: Any = "not a table"
    with pytest.raises(TypeError, match="__arrow_c_stream__"):
        metrics_from_table(not_a_table, result.catalogue, 900)


def test_metrics_from_table_names_the_type_when_the_stream_is_not_a_capsule(
    result,
) -> None:
    """A table whose __arrow_c_stream__ returns something else is a
    TypeError naming the returned type and the required protocol (the
    method must return an Arrow stream capsule)."""
    from hares import metrics_from_table

    class EvilStream:
        def __arrow_c_stream__(
            self, requested_schema: object | None = None
        ) -> object:
            return "not a capsule"

    with pytest.raises(
        TypeError, match=r"returned str, which is not an Arrow stream capsule"
    ):
        metrics_from_table(EvilStream(), result.catalogue, 900)


def test_metrics_from_table_flags_a_stream_that_breaks_the_ffi_contract(
    result,
) -> None:
    """A stream whose second batch carries a column the stream schema does
    not declare violates the Arrow C stream contract: the Arrow FFI import
    asserts on the drift. That must surface as the typed simulation error
    naming the stream's defect, never a PanicException through the untyped
    panic path."""
    import pyarrow as pa

    from hares import metrics_from_table
    from hares._hares import HaresSimulationError

    frame = result.reports[0].table()
    pa_table = frame.select(
        [TIME_COLUMN, "Total Electric Power (kW)", "Temperature - Indoor (C)"]
    ).to_arrow()
    batches = pa_table.to_batches(max_chunksize=40)
    assert len(batches) >= 2, "the fixture's report carries more than one batch"
    drifted = [
        batch.append_column("Extra", pa.array([0.0] * batch.num_rows, pa.float64()))
        for batch in batches[1:]
    ]
    reader = pa.RecordBatchReader.from_batches(batches[0].schema, [batches[0], *drifted])
    with pytest.raises(HaresSimulationError, match="Arrow C stream contract"):
        metrics_from_table(reader, result.catalogue, 900)


def test_catalogue_from_json_refuses_an_empty_list() -> None:
    """from_json('[]') is the typed error, not a 0-variable catalogue: a
    catalogue must carry variables."""
    from hares import Catalogue

    with pytest.raises(ValueError, match="carry variables"):
        Catalogue.from_json("[]")


def test_catalogue_from_json_refuses_an_aggregation_mismatch(result) -> None:
    """from_json validates every definition: an Energy variable declared
    with the Mean aggregation, the combo the assembly path rejects, is
    the typed error naming the mismatch, not a rebuilt catalogue."""
    import json

    from hares import Catalogue

    defs: list[dict[str, Any]] = json.loads(result.catalogue.to_json())
    energy = next(d for d in defs if d["kind"] == "Energy")
    energy["aggregation"] = "Mean"
    with pytest.raises(ValueError, match="contradicts its kind"):
        Catalogue.from_json(json.dumps(defs))


def test_catalogues_from_different_dwellings_compare_equal(result) -> None:
    """Two identical-def catalogues from different dwellings are equal:
    the catalogue's equality reads the variables alone, not which dwelling
    produced it. One side is a fresh build, the other the finished run's
    catalogue."""
    first = build(result_config()).catalogue()
    assert first == result.catalogue
    assert first.digest() == result.catalogue.digest()


def test_multi_bus_dwelling_declares_conditional_bus_columns() -> None:
    """A multi-bus dwelling declares the per-bus and switchover columns; a
    legacy single-bus dwelling declares none of them."""
    from hares import EV, Battery

    dw = build(result_config())
    dw.add_ev(
        EV(
            "SubEv",
            capacity_j=2.7e8,
            max_charging_power_w=1000.0,
            electrical_bus_id=1,
            initial_soc=0.2,
            battery_temp_c=20.0,
        )
    )
    dw.add_battery(
        Battery(
            "SubBattery",
            capacity_j=5.0e7,
            backed_buses=[1],
            initial_soc=0.8,
        )
    )
    catalogue = dw.catalogue()
    switchover = catalogue["Bus 1 Switchover Unserved Energy (J)"]
    assert switchover.unit == "J"
    assert switchover.kind == "energy"
    assert switchover.aggregation == "sum"
    assert switchover.sampling == "interval-total"
    names = [variable.name for variable in catalogue.variables()]
    assert "Bus 1 Net Active Power (kW)" in names
    assert "Bus 1 Energized (bool)" in names

    single_bus = build(result_config()).catalogue()
    assert not any(
        variable.name.startswith(("Bus ", "Island Component "))
        for variable in single_bus.variables()
    )
