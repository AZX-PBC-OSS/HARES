"""The replay export in Python: ``RunResult.export_replay`` and
``hares.replay``.

RED: written against that surface before it exists, so the import fails
against the parent commit.
"""

from __future__ import annotations

import shutil
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"

FIXTURE = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
HPXML = str(FIXTURE / "building.xml")
SCHEDULE = str(FIXTURE / "schedule.csv")
WEATHER = str(FIXTURE / "weather.epw")


def replay_config() -> Any:
    from hares import Destination, ReportSpec, Selection, SimulationConfig

    return SimulationConfig(
        start_time="2023-01-01T00:00:00-07:00",
        duration=14400,
        time_res=900,
        output_chunk_size=40,
        metrics=True,
        reports=[ReportSpec("frame", Selection.verbosity(2), Destination.memory())],
    )


def build_replayable(tmp_path: Path, defaults: Any = None) -> Any:
    """The cz4a inputs copied into the temporary directory, the dwelling
    built from the copies: the originals can be deleted before replay.
    `defaults` overrides the defaults source; `None` reads the packaged
    tree."""
    import hares

    for name in ("building.xml", "schedule.csv", "weather.epw"):
        shutil.copy(FIXTURE / name, tmp_path / name)
    dwelling = hares.Dwelling.from_hpxml(
        str(tmp_path / "building.xml"),
        str(tmp_path / "schedule.csv"),
        str(tmp_path / "weather.epw"),
        defaults=defaults if defaults is not None else str(HARES_DEFAULTS),
        bldg_id=1,
        config=replay_config(),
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

    assert replayed.reports[0].table().equals(
        original.reports[0].table()
    ), "the replayed reports' frames are equal"
    assert replayed.metrics == original.metrics, "the metrics are equal"
    assert (
        replayed.provenance.bldg_id == original.provenance.bldg_id
    ), "the replay runs for the exported building id"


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
    assert replayed.reports[0].table().equals(
        original.reports[0].table()
    ), "the replayed frames equal the original's"
    assert replayed.metrics == original.metrics, "the metrics equal"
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
