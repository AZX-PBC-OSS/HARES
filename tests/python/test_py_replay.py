"""The replay export in Python: ``RunResult.export_replay`` and
``hares.replay``.

RED: written against that surface before it exists, so the import fails
against the parent commit.
"""

from __future__ import annotations

import json
import shutil
import struct
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any

import pytest

from hares._hares_types import PhysicsProfileName

if TYPE_CHECKING:
    from hares import (
        Der1547Overrides,
        Der1547Settings,
        ElectricalService,
        SimulationConfig,
    )

ROOT = Path(__file__).resolve().parents[2]
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"

FIXTURE = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
HPXML = str(FIXTURE / "building.xml")
SCHEDULE = str(FIXTURE / "schedule.csv")
WEATHER = str(ROOT / "data/examples/USA_CO_Denver.epw")


def replay_config(physics_profile: PhysicsProfileName = "accurate") -> Any:
    from hares import Destination, ReportSpec, Selection, SimulationConfig

    return SimulationConfig(
        start_time="2023-01-01T00:00:00-07:00",
        duration=14400,
        time_res=900,
        output_chunk_size=40,
        metrics=True,
        reports=[ReportSpec("frame", Selection.verbosity(2), Destination.memory())],
        physics_profile=physics_profile,
    )


def assert_frames_bitwise_equal(original: Any, replayed: Any) -> None:
    """Compare frame values without conflating signed zero or rejecting equal NaNs."""
    assert original.schema == replayed.schema, "the frame schemas equal"
    original_rows = original.rows()
    replayed_rows = replayed.rows()
    assert len(original_rows) == len(replayed_rows), "the frame row counts equal"
    for row_index, (original_row, replayed_row) in enumerate(
        zip(original_rows, replayed_rows, strict=True)
    ):
        for column_index, (left, right) in enumerate(
            zip(original_row, replayed_row, strict=True)
        ):
            if isinstance(left, float):
                assert isinstance(right, float)
                assert struct.pack("<d", left) == struct.pack("<d", right), (
                    f"row {row_index}, column {column_index}: float bits differ"
                )
            else:
                assert left == right, (
                    f"row {row_index}, column {column_index}: values differ"
                )


def _metric_bitwise_value(value: Any) -> Any:
    """A metric value with every float represented by its IEEE-754 bytes."""
    if isinstance(value, float):
        return (float, struct.pack("<d", value))
    if value is None or isinstance(value, (bool, int, str)):
        return (type(value), value)
    if isinstance(value, dict):
        return (
            type(value),
            {key: _metric_bitwise_value(item) for key, item in value.items()},
        )
    if isinstance(value, (list, tuple)):
        return (type(value), tuple(_metric_bitwise_value(item) for item in value))

    # RunMetrics and its nested metric classes expose their values through
    # public getters. Walking those getters covers added fields automatically
    # without reaching into the extension's private state.
    attributes = {}
    for name in dir(value):
        if name.startswith("_"):
            continue
        attribute = getattr(value, name)
        if not callable(attribute):
            attributes[name] = _metric_bitwise_value(attribute)
    return (type(value), attributes)


def assert_metrics_bitwise_equal(original: Any, replayed: Any) -> None:
    assert _metric_bitwise_value(original) == _metric_bitwise_value(replayed), (
        "metric values or float bits differ"
    )


def test_replay_comparisons_preserve_float_bit_patterns() -> None:
    import polars as pl

    nan = float("nan")
    assert_frames_bitwise_equal(pl.DataFrame({"x": [nan]}), pl.DataFrame({"x": [nan]}))
    with pytest.raises(AssertionError, match="float bits differ"):
        assert_frames_bitwise_equal(
            pl.DataFrame({"x": [0.0]}), pl.DataFrame({"x": [-0.0]})
        )

    original = SimpleNamespace(simulation_duration_hours=0.0, nested={"nan": nan})
    replayed = SimpleNamespace(
        simulation_duration_hours=0.0, nested={"nan": float("nan")}
    )
    assert_metrics_bitwise_equal(original, replayed)
    replayed.simulation_duration_hours = -0.0
    with pytest.raises(AssertionError, match="float bits differ"):
        assert_metrics_bitwise_equal(original, replayed)


def build_replayable(
    tmp_path: Path,
    defaults: Any = None,
    natural_ventilation: Any = None,
    physics_profile: PhysicsProfileName = "accurate",
) -> Any:
    """The cz4a inputs copied into the temporary directory, the dwelling
    built from the copies: the originals can be deleted before replay.
    `defaults` overrides the defaults source; `None` reads the packaged
    tree."""
    import hares

    for name in ("building.xml", "schedule.csv"):
        shutil.copy(FIXTURE / name, tmp_path / name)
    shutil.copy(WEATHER, tmp_path / "weather.epw")
    dwelling = hares.Dwelling.from_hpxml(
        str(tmp_path / "building.xml"),
        str(tmp_path / "schedule.csv"),
        str(tmp_path / "weather.epw"),
        defaults=defaults if defaults is not None else str(HARES_DEFAULTS),
        bldg_id=1,
        config=replay_config(physics_profile),
        natural_ventilation=natural_ventilation,
    )
    dwelling.initialize()
    return dwelling


def test_replay_round_trip_in_python(tmp_path: Path) -> None:
    """The same export and replay through ``RunResult.export_replay`` and
    ``hares.replay``: the reports and the metrics equal."""
    import hares

    inputs = tmp_path / "inputs"
    inputs.mkdir()
    original_dwelling = build_replayable(inputs)
    original = original_dwelling.simulate()

    export = tmp_path / "export"
    original.export_replay(str(export))
    assert (export / "replay.toml").is_file(), "the export writes replay.toml"
    shutil.rmtree(inputs)

    replayed_dwelling = hares.replay(str(export), defaults=str(HARES_DEFAULTS))
    replayed = replayed_dwelling

    assert_frames_bitwise_equal(
        original.reports[0].table(), replayed.reports[0].table()
    )
    assert_metrics_bitwise_equal(original.metrics, replayed.metrics)
    assert (
        replayed.provenance.bldg_id == original.provenance.bldg_id
    ), "the replay runs for the exported building id"
    assert original.provenance.config.physics_profile == "accurate"
    assert replayed.provenance.config.physics_profile == "accurate"


def test_replay_round_trips_the_physics_profile(tmp_path: Path) -> None:
    """The configured profile travels only through SimulationConfig in
    provenance and the exported replay TOML, and the fast replay reproduces
    the original run bitwise under its own profile."""
    import hares

    inputs = tmp_path / "inputs"
    inputs.mkdir()
    original_dwelling = build_replayable(inputs, physics_profile="fast")
    assert original_dwelling.resolved_model()["physics"]["profile"] == "fast"
    original = original_dwelling.simulate()
    assert original.provenance.config.physics_profile == "fast"

    export = tmp_path / "export"
    original.export_replay(str(export))
    replay_toml = (export / "replay.toml").read_text()
    assert 'physics_profile = "fast"' in replay_toml
    shutil.rmtree(inputs)

    replayed = hares.replay(str(export), defaults=str(HARES_DEFAULTS))
    assert replayed.provenance.config.physics_profile == "fast"
    assert_frames_bitwise_equal(original.reports[0].table(), replayed.reports[0].table())
    assert_metrics_bitwise_equal(original.metrics, replayed.metrics)


def test_replay_export_without_physics_profile_defaults_to_accurate(tmp_path: Path) -> None:
    """An older export whose replay TOML predates the profile key replays
    under the accurate default."""
    import hares

    inputs = tmp_path / "inputs"
    inputs.mkdir()
    original = build_replayable(inputs).simulate()

    export = tmp_path / "export"
    original.export_replay(str(export))
    replay_path = export / "replay.toml"
    kept = [
        line
        for line in replay_path.read_text().splitlines()
        if not line.strip().startswith("physics_profile")
    ]
    replay_path.write_text("\n".join(kept) + "\n")
    shutil.rmtree(inputs)

    replayed = hares.replay(str(export), defaults=str(HARES_DEFAULTS))
    assert replayed.provenance.config.physics_profile == "accurate"
    assert_frames_bitwise_equal(original.reports[0].table(), replayed.reports[0].table())


def test_replay_round_trips_the_natural_ventilation_override(tmp_path: Path) -> None:
    """A run with a natural-ventilation policy exports it into
    ``overrides.json`` (explicit ``null`` cutoffs included) and replays
    bitwise identically: the replayed physics sees the same policy."""
    import hares

    inputs = tmp_path / "inputs"
    inputs.mkdir()
    policy = hares.NaturalVentilationConfig(
        mode="forced_open", open_fraction=1.0, close_on_hvac=False
    )
    original_dwelling = build_replayable(inputs, natural_ventilation=policy)
    original = original_dwelling.simulate()

    export = tmp_path / "export"
    original.export_replay(str(export))

    exported = json.loads((export / "overrides.json").read_text())
    assert exported["natural_ventilation"]["mode"] == "forced_open"
    assert exported["natural_ventilation"]["open_fraction"] == 1.0
    assert exported["natural_ventilation"]["close_on_hvac"] is False
    for cutoff in (
        "t_base_c",
        "min_outdoor_temp_c",
        "max_outdoor_temp_c",
        "max_outdoor_humidity_ratio",
        "schedule",
    ):
        assert exported["natural_ventilation"][cutoff] is None, (
            f"the export preserves the explicit null '{cutoff}'"
        )
    shutil.rmtree(inputs)

    replayed = hares.replay(str(export), defaults=str(HARES_DEFAULTS))
    assert_frames_bitwise_equal(original.reports[0].table(), replayed.reports[0].table())
    assert_metrics_bitwise_equal(original.metrics, replayed.metrics)


def test_replay_round_trips_a_natural_ventilation_schedule(tmp_path: Path) -> None:
    """The typed schedule survives its JSON export and drives the replayed run."""
    import hares

    inputs = tmp_path / "inputs"
    inputs.mkdir()
    policy = hares.NaturalVentilationConfig(
        mode="scheduled",
        schedule={
            "kind": "daily_profile",
            "weekday": [0.75] * 24,
            "weekend": [0.25] * 24,
        },
        close_on_hvac=False,
    )
    original = build_replayable(inputs, natural_ventilation=policy).simulate()

    export = tmp_path / "export"
    original.export_replay(str(export))
    exported = json.loads((export / "overrides.json").read_text())
    schedule = exported["natural_ventilation"]["schedule"]
    assert schedule["kind"] == "daily_profile"
    assert schedule["weekday"] == [0.75] * 24
    assert schedule["weekend"] == [0.25] * 24
    shutil.rmtree(inputs)

    replayed = hares.replay(str(export), defaults=str(HARES_DEFAULTS))
    assert_frames_bitwise_equal(original.reports[0].table(), replayed.reports[0].table())
    assert_metrics_bitwise_equal(original.metrics, replayed.metrics)


def test_replay_export_admits_a_blueprint_natural_ventilation_mutation(tmp_path: Path) -> None:
    """A blueprint whose only edit is ``set_natural_ventilation`` exports and
    replays: the settings override is not an equipment mutation, so it does
    not raise the blueprint-edited replay blocker, and the override reaches
    the physics (the replayed frames are bitwise identical)."""
    import hares

    inputs = tmp_path / "inputs"
    inputs.mkdir()
    for name in ("building.xml", "schedule.csv"):
        shutil.copy(FIXTURE / name, inputs / name)
    shutil.copy(WEATHER, inputs / "weather.epw")
    blueprint = hares.DwellingBlueprint.from_hpxml(
        str(inputs / "building.xml"),
        str(inputs / "schedule.csv"),
        str(inputs / "weather.epw"),
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=replay_config(),
    )
    blueprint.set_natural_ventilation(
        hares.NaturalVentilationConfig(
            mode="forced_open", open_fraction=1.0, close_on_hvac=False
        )
    )
    dwelling = blueprint.build()
    dwelling.initialize()
    original = dwelling.simulate()

    export = tmp_path / "export"
    original.export_replay(str(export))
    exported = json.loads((export / "overrides.json").read_text())
    assert exported["natural_ventilation"]["mode"] == "forced_open"
    shutil.rmtree(inputs)

    replayed = hares.replay(str(export), defaults=str(HARES_DEFAULTS))
    assert_frames_bitwise_equal(original.reports[0].table(), replayed.reports[0].table())


def test_replay_defaults_to_the_packaged_tree(tmp_path: Path) -> None:
    """``hares.replay`` with ``defaults=None`` reads the packaged defaults
    tree: the replay of an export whose run read the packaged tree
    succeeds with no explicit path."""
    import hares

    inputs = tmp_path / "inputs"
    inputs.mkdir()
    original_dwelling = build_replayable(inputs, defaults=str(hares.defaults_dir()))
    original = original_dwelling.simulate()

    export = tmp_path / "export"
    original.export_replay(str(export))

    replayed = hares.replay(str(export))
    assert replayed.provenance.inputs is not None
    assert (
        replayed.provenance.inputs["defaults_files_sha256"]
        == original.provenance.inputs["defaults_files_sha256"]
    ), "the packaged default's digest is the one the run recorded"


def test_provenance_tariff_readable(tmp_path: Path) -> None:
    """A run with a tariff attached reads ``Provenance.tariff`` as a dict
    with the tariff and its zone; a run without one reads ``None``."""
    import hares

    inputs = tmp_path / "inputs"
    inputs.mkdir()
    dwelling = build_replayable(inputs)
    plain = dwelling.simulate()
    assert plain.provenance.tariff is None, "no tariff attached: None"

    tariff_path = ROOT / "tests/fixtures/urdb/flat_rate.json"
    inputs2 = tmp_path / "inputs2"
    inputs2.mkdir()
    dwelling2 = build_replayable(inputs2)
    dwelling2.set_electric_tariff(
        hares.ElectricTariff.from_urdb_json(str(tariff_path)), timezone="America/Denver"
    )
    attached = dwelling2.simulate()
    record = attached.provenance.tariff
    assert record is not None, "the attached tariff reads back"
    assert record["zone"] == "America/Denver", "the zone reads back"
    assert isinstance(record["tariff"], dict), "the tariff is a dict"


def test_replay_round_trip_preserves_zip_class_overrides(tmp_path: Path) -> None:
    """A run whose defaults carried a class-level ZIP override replays
    bit-identically: the generated ``zip_parameters.toml`` replacement
    travels the export's replacement bytes, and the reloaded run's frames,
    metrics and defaults digests equal the original's. The export itself
    succeeds, which is the no-replay-blocker evidence (a blocked run's
    export refuses)."""
    import hares

    defaults_root = tmp_path / "defaults-tree"
    defaults_root.mkdir()
    for child in HARES_DEFAULTS.iterdir():
        (defaults_root / child.name).symlink_to(child)
    defaults = hares.ParsedDefaults(str(defaults_root)).with_zip_for_class(
        "Indoor Lighting", zp=0.5, ip=0.5, pp=0.0, pf=0.9
    )
    # Construction and provenance recording use the parsed handle's retained
    # bytes, not a second read of its now-deleted base tree.
    shutil.rmtree(defaults_root)
    inputs = tmp_path / "inputs"
    inputs.mkdir()
    original_dwelling = build_replayable(inputs, defaults=defaults)
    original = original_dwelling.simulate()

    export = tmp_path / "export"
    original.export_replay(str(export))
    stored = export / "defaults" / "zip_parameters.toml"
    assert stored.is_file(), "the export stores the generated replacement bytes"

    replayed = hares.replay(str(export), defaults=str(HARES_DEFAULTS))
    assert_frames_bitwise_equal(
        original.reports[0].table(), replayed.reports[0].table()
    )
    assert_metrics_bitwise_equal(original.metrics, replayed.metrics)
    original_warnings = [
        (w.step_index, w.source, w.message) for w in original.warnings
    ]
    replay_warnings = [(w.step_index, w.source, w.message) for w in replayed.warnings]
    assert replay_warnings == original_warnings, "the warnings round-trip"
    assert (
        replayed.warnings_dropped == original.warnings_dropped
    ), "the dropped-warning count round-trips"
    original_inputs = original.provenance.inputs
    replay_inputs = replayed.provenance.inputs
    assert original_inputs is not None and replay_inputs is not None
    assert (
        original_inputs["defaults_files_sha256"]
        == replay_inputs["defaults_files_sha256"]
    ), "the defaults digest round-trips"
    assert original_inputs["defaults_replacements"] == replay_inputs["defaults_replacements"]
    files = [entry["file"] for entry in original_inputs["defaults_replacements"]]
    assert files == ["zip_parameters.toml"], (
        "the generated replacement is the run's one defaults replacement"
    )


# ---------------------------------------------------------------------------
# The assembled 50 Hz international dwelling
# ---------------------------------------------------------------------------

ASSEMBLED_FIXTURE = ROOT / "tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml"
ASSEMBLED_SCHEDULE = str(ROOT / "data/examples/BEopt_example_schedule.csv")
ASSEMBLED_WEATHER = str(ROOT / "data/examples/USA_CO_Denver.epw")

# The sixteen EN 50549-1 DSO interface-protection fields at a coherent set of
# thresholds (0.6 pu sits between UV2 and UV1, so UV1 trips).
EN_50549_1_OVERRIDES: Der1547Overrides = {
    "uv1_v": 0.85,
    "uv1_s": 1.5,
    "uv2_v": 0.50,
    "uv2_s": 0.2,
    "ov1_v": 1.15,
    "ov1_s": 1.5,
    "ov2_v": 1.20,
    "ov2_s": 0.2,
    "uf1_hz": 48.5,
    "uf1_s": 1.5,
    "uf2_hz": 47.5,
    "uf2_s": 0.2,
    "of1_hz": 51.5,
    "of1_s": 1.5,
    "of2_hz": 52.0,
    "of2_s": 0.2,
}

# An explicit IEC service whose load-side summation rule binds the PV backfeed
# at (100 A - 80 A) * 230 V = 4,600 W. The dwelling resolves it from
# ``[simulation.grid]``, so ``estimate_pv_capacity``'s default service is it.
IEC_SERVICE_WITH_RATINGS: ElectricalService = {
    "line_to_neutral_v": 230.0,
    "standard": "iec",
    "phase": "single_phase",
    "busbar_rule": "iec_load_side_summation",
    "main_breaker_a": 80,
    "busbar_rating_a": 100,
}

# The grid-code settings the Python constructors receive (typed apart from
# the wider ``ASSEMBLED_OVERRIDES`` mapping the HPXML override channel reads).
PV_GRID_CODE: Der1547Settings = {
    "grid_code": "en_50549_1",
    "overrides": EN_50549_1_OVERRIDES,
}
BATTERY_GRID_CODE: Der1547Settings = {
    "grid_code": "as_nzs_4777_2_2020_a2_region_a",
}

ASSEMBLED_OVERRIDES: dict[str, Any] = {
    "PV": {
        "der_1547": {
            "grid_code": "en_50549_1",
            "overrides": EN_50549_1_OVERRIDES,
        }
    },
    "Battery": {
        "der_1547": {"grid_code": "as_nzs_4777_2_2020_a2_region_a"},
        "bms_mode": '"Manual"',
    },
    "Electric Resistance Water Heater": {
        "element_priority_mode": "Simultaneous",
        "heating_capacity_w": 4500.0,
        "branch_circuit": {
            "breaker_a": 16,
            "voltage_v": 230.0,
            "phase_count": 1,
            "continuous_derate": 1.0,
        },
    },
    "Air Conditioner": {"secondary_pf": {"fan": 0.5}},
}


def assembled_50hz_config() -> SimulationConfig:
    """A six-hour midday run on the declared 50 Hz IEC service at 0.6 pu, with
    metrics and a memory frame report so the replay has frames to compare."""
    from hares import Destination, GridServiceConfig, ReportSpec, Selection, SimulationConfig

    return SimulationConfig(
        start_time="2023-06-01T12:00:00-07:00",
        duration=21600,
        time_res=900,
        output_chunk_size=40,
        metrics=True,
        reports=[ReportSpec("frame", Selection.verbosity(2), Destination.memory())],
        grid=GridServiceConfig(
            frequency_hz=50.0,
            voltage_pu=0.6,
            service=IEC_SERVICE_WITH_RATINGS,
        ),
    )


def test_assembled_50hz_international_workflow_replays(tmp_path: Path) -> None:
    """The assembled 50 Hz international dwelling through the Python surface:
    a replay-native ZIP override, the declared IEC service, an explicit IEC
    resistance-water-heater branch circuit, the EN 50549-1 and AS/NZS 4777.2
    grid codes on the PV and battery, and a fan ``secondary_pf`` on the
    autosized air conditioner. The run's frames, metrics, warnings and defaults
    provenance replay bit-identically with no replay blocker."""
    import hares

    source = ASSEMBLED_FIXTURE.read_text()
    marker = "<CoolingCapacity>24000.0</CoolingCapacity>"
    assert marker in source, "the fixture declares the AC capacity"
    hpxml = tmp_path / "autosized-pv-battery.xml"
    hpxml.write_text(source.replace(marker, ""))

    defaults = hares.ParsedDefaults(str(HARES_DEFAULTS)).with_zip_for_class(
        "Indoor Lighting", zp=0.5, ip=0.5, pp=0.0, pf=0.9
    )
    dwelling = hares.Dwelling.from_hpxml(
        str(hpxml),
        ASSEMBLED_SCHEDULE,
        ASSEMBLED_WEATHER,
        defaults=defaults,
        bldg_id=1,
        config=assembled_50hz_config(),
        overrides=ASSEMBLED_OVERRIDES,
    )
    dwelling.initialize()

    warnings = dwelling.take_warnings()
    assert any("branch-circuit limit of 3680 W" in warning for warning in warnings), (
        warnings
    )
    lighting_zip = dwelling.equipment_zip("Indoor Lighting")
    assert lighting_zip is not None
    assert {
        key: lighting_zip[key] for key in ("zp", "ip", "pp", "pf")
    } == {"zp": 0.5, "ip": 0.5, "pp": 0.0, "pf": 0.9}, (
        "the class override reaches the assembled lighting instance"
    )

    # The default service is the dwelling's resolved IEC service: its
    # load-side summation rule binds the backfeed at (100 - 80) A * 230 V.
    sizing = dwelling.estimate_pv_capacity(target_w=20000.0)
    assert sizing.electrical_constraint_binding, "the IEC service binds the sizing"
    assert sizing.max_ac_w == pytest.approx(4600.0), (
        "estimate_pv_capacity defaulted to the resolved IEC service"
    )

    result = dwelling.simulate()
    telemetry = dwelling.telemetry().equipment()
    for name, expected_trip in (("PV", 1.0), ("Battery", 1.0)):
        index = next(
            idx for idx, equipment in enumerate(telemetry["names"]) if name in equipment
        )
        assert telemetry["der1547_tripped"][index] == expected_trip, (
            f"{name} trips under the 0.6 pu voltage excursion"
        )

    export = tmp_path / "export"
    result.export_replay(str(export))
    assert (export / "defaults" / "zip_parameters.toml").is_file(), (
        "the generated ZIP replacement is stored in the export"
    )
    hpxml.unlink()

    replayed = hares.replay(str(export), defaults=str(HARES_DEFAULTS))
    assert_frames_bitwise_equal(result.reports[0].table(), replayed.reports[0].table())
    assert_metrics_bitwise_equal(result.metrics, replayed.metrics)
    original_warnings = [(w.step_index, w.source, w.message) for w in result.warnings]
    replay_warnings = [(w.step_index, w.source, w.message) for w in replayed.warnings]
    assert replay_warnings == original_warnings, "the warnings round-trip"
    assert replayed.warnings_dropped == result.warnings_dropped, (
        "the dropped-warning count round-trips"
    )

    original_inputs = result.provenance.inputs
    replay_inputs = replayed.provenance.inputs
    assert original_inputs is not None and replay_inputs is not None
    assert (
        original_inputs["defaults_files_sha256"]
        == replay_inputs["defaults_files_sha256"]
    ), "the defaults digest round-trips"
    assert original_inputs["defaults_replacements"] == replay_inputs["defaults_replacements"]
    files = [entry["file"] for entry in original_inputs["defaults_replacements"]]
    assert files == ["zip_parameters.toml"], (
        "the ZIP override is the run's one defaults replacement"
    )


def test_assembled_50hz_workflow_through_python_equipment_classes(
    tmp_path: Path,
) -> None:
    """The same assembled 50 Hz workflow built through the Python equipment
    constructors (``PV``, ``Battery``, ``ElectricResistanceWH`` and an
    autosized ``AirConditioner`` with ``secondary_pf``) on a
    ``DwellingBlueprint``. Blueprint and post-build equipment edits make the
    run non-replayable; the replay of the equivalent HPXML-assembled run is
    the test above."""
    from hares import (
        PV,
        AirConditioner,
        Battery,
        DwellingBlueprint,
        ElectricResistanceWH,
        EndUse,
    )
    from hares._hares import HaresConfigError

    blueprint = DwellingBlueprint.from_hpxml(
        str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml"),
        ASSEMBLED_SCHEDULE,
        ASSEMBLED_WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=assembled_50hz_config(),
    )
    blueprint.remove_equipment_by_end_use(
        [EndUse.HVAC_COOLING, EndUse.WATER_HEATING]
    )
    blueprint.add_equipment(
        ElectricResistanceWH(
            "WH",
            autosize=True,
            zone_id=1,
            avg_water_draw_l_per_day=200.0,
            branch_circuit={
                "breaker_a": 16,
                "voltage_v": 230.0,
                "phase_count": 1,
                "continuous_derate": 1.0,
            },
        )
    )
    blueprint.add_equipment(
        AirConditioner(
            "AC",
            autosize=True,
            zone_id=1,
            secondary_pf={"fan": 0.5},
        )
    )
    dwelling = blueprint.build()
    dwelling.initialize()
    # PV and Battery join through their own constructors (the blueprint
    # accepts only typed HVAC and water heater configs).
    dwelling.add_pv(
        PV(
            "PV",
            capacity_w=5000,
            tilt=30.0,
            azimuth=180.0,
            der_1547=PV_GRID_CODE,
        )
    )
    dwelling.add_battery(
        Battery(
            "Battery",
            capacity_j=36_000_000,
            max_charge_w=5000,
            max_discharge_w=5000,
            initial_soc=0.5,
            der_1547=BATTERY_GRID_CODE,
        )
    )

    # estimate_pv_capacity defaults to the dwelling's resolved IEC service.
    sizing = dwelling.estimate_pv_capacity(target_w=20000.0)
    assert sizing.electrical_constraint_binding, "the IEC service binds the sizing"
    assert sizing.max_ac_w == pytest.approx(4600.0), (
        "estimate_pv_capacity defaulted to the resolved IEC service"
    )

    dwelling.step()
    telemetry = dwelling.telemetry().equipment()
    for name in ("PV", "Battery"):
        index = next(
            idx for idx, equipment in enumerate(telemetry["names"]) if name in equipment
        )
        assert telemetry["der1547_tripped"][index] == 1.0, (
            f"{name} trips under the 0.6 pu voltage excursion"
        )

    # The blueprint and equipment edits make the run non-replayable.
    result = dwelling.finish()
    with pytest.raises(HaresConfigError, match="not replayable"):
        result.export_replay(str(tmp_path / "export"))


def test_noop_electrical_service_mutation_does_not_block_replay(tmp_path: Path) -> None:
    """Setting the dwelling's own resolved service again is a no-op: the run
    stays exportable, while an effective panel upgrade records the equipment
    change blocker and refuses the export."""
    from hares._hares import HaresConfigError

    inputs = tmp_path / "inputs"
    inputs.mkdir()
    dwelling = build_replayable(inputs)
    initial = dwelling.resolved_model()["electrical_service"]
    dwelling.set_electrical_service(initial)
    result = dwelling.simulate()
    result.export_replay(str(tmp_path / "export"))

    inputs2 = tmp_path / "inputs2"
    inputs2.mkdir()
    upgraded = build_replayable(inputs2)
    upgraded.upgrade_panel(200, busbar_rating_a=200)
    upgraded_result = upgraded.simulate()
    with pytest.raises(HaresConfigError, match="equipment changed"):
        upgraded_result.export_replay(str(tmp_path / "export"))

    # A no-op upgrade against the already-resolved panel records no blocker.
    from hares import Dwelling, GridServiceConfig

    inputs3 = tmp_path / "inputs3"
    inputs3.mkdir()
    for name in ("building.xml", "schedule.csv"):
        shutil.copy(FIXTURE / name, inputs3 / name)
    shutil.copy(WEATHER, inputs3 / "weather.epw")
    service: ElectricalService = {
        "phase": "split_phase",
        "line_to_neutral_v": 120.0,
        "line_to_line_v": 240.0,
        "standard": "nec",
        "busbar_rule": "nec120_percent_opposite_ends",
        "main_breaker_a": 200,
        "busbar_rating_a": 200,
    }
    config = replay_config()
    config.grid = GridServiceConfig(service=service)
    unchanged = Dwelling.from_hpxml(
        str(inputs3 / "building.xml"),
        str(inputs3 / "schedule.csv"),
        str(inputs3 / "weather.epw"),
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=config,
    )
    unchanged.initialize()
    unchanged.upgrade_panel(200)
    unchanged.upgrade_panel(200, busbar_rating_a=200)
    unchanged.simulate().export_replay(str(tmp_path / "export-noop"))
