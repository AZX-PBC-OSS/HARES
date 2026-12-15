#!/usr/bin/env python3
"""Audit and smoke a built abi3 wheel from outside the source tree.

``audit`` inspects the wheel archive alone: the platform tag in its file
name and ``dist-info/WHEEL``, the packed extension, stub, type marker and
defaults tree, and the SHA-256 of the artifact. It needs only the standard
library, so CI can run it with the system interpreter before any virtual
environment exists.

``smoke`` imports the wheel from an isolated virtual environment and runs
the shipped Python surface end to end: the interpreter version, the
installed package and extension locations, the release build profile, the
packaged defaults, dwelling construction, a Python actor, the batch step
over float64 buffer arrays, and a report's Arrow export through polars.

Run ``smoke`` from a working directory outside ``--repo-root`` so the
repository's ``tests/python/conftest.py`` cannot put the source tree ahead
of the installed package; the command refuses to run when its working
directory is inside the repository.

Usage::

    smoke_wheel.py audit --wheel dist/example.whl --expected-tag cp312-abi3-manylinux_2_28_x86_64
    smoke_wheel.py smoke --repo-root /path/to/checkout --expected-python 3.12 --venv /tmp/work/venv
"""

from __future__ import annotations

import argparse
import hashlib
import sys
import zipfile
from pathlib import Path
from typing import Any

# Every wheel must carry the Limited-API extension, the stub and the type
# marker, and must package the defaults tree inside the package.
EXTENSION_MEMBER = "hares/_hares.abi3.so"
STUB_MEMBER = "hares/_hares.pyi"
TYPE_MARKER_MEMBER = "hares/py.typed"
DEFAULTS_PREFIX = "hares/defaults/"
TOP_LEVEL_DEFAULTS_PREFIX = "defaults/"

# Committed fixtures the smoke run loads. They live in the repository, not
# in the OCHRE submodule, so the wheel CI checkout needs no submodule.
SMOKE_HPXML = Path("tests/fixtures/hpxml/ochre_samples/base.xml")
SMOKE_SCHEDULE = Path("data/examples/BEopt_example_schedule.csv")
SMOKE_WEATHER = Path("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw")

SMOKE_FIELDS = ["total_power_w", "outdoor_temp"]
SMOKE_ACTION_LAYOUT = [("Gas Furnace", "heat_c")]
SMOKE_SIGNAL_TYPES = {"Gas Furnace": "ThermalSetpoint"}
SMOKE_ACTION_BOUNDS = [(-50.0, 80.0)]


class WheelCheckError(RuntimeError):
    """A wheel audit or smoke expectation did not hold."""


def _require(condition: bool, message: str) -> None:
    if not condition:
        raise WheelCheckError(message)


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _wheel_metadata_text(wheel: zipfile.ZipFile) -> str:
    members = [name for name in wheel.namelist() if name.endswith(".dist-info/WHEEL")]
    _require(
        len(members) == 1,
        f"expected exactly one .dist-info/WHEEL, found {members}",
    )
    return wheel.read(members[0]).decode("utf-8")


def _wheel_tags(metadata: str) -> list[str]:
    return [
        line[len("Tag:") :].strip()
        for line in metadata.splitlines()
        if line.startswith("Tag:")
    ]


def audit(wheel_path: Path, expected_tag: str) -> None:
    """Check the wheel archive against the platform tag it claims."""
    _require(wheel_path.is_file(), f"wheel does not exist: {wheel_path}")
    _require(
        wheel_path.name.endswith(f"-{expected_tag}.whl"),
        f"wheel file name does not end with -{expected_tag}.whl: {wheel_path.name}",
    )
    with zipfile.ZipFile(wheel_path) as wheel:
        members = wheel.namelist()
        tags = _wheel_tags(_wheel_metadata_text(wheel))
        _require(
            tags == [expected_tag],
            f"dist-info/WHEEL declares {tags}, expected exactly ['{expected_tag}']",
        )
        for member in (EXTENSION_MEMBER, STUB_MEMBER, TYPE_MARKER_MEMBER):
            _require(member in members, f"wheel is missing {member}")
        defaults = [name for name in members if name.startswith(DEFAULTS_PREFIX)]
        _require(bool(defaults), f"wheel carries no packaged defaults under {DEFAULTS_PREFIX}")
        interpreter_specific = [
            name
            for name in members
            if name.endswith(".so") and "cpython-" in Path(name).name
        ]
        _require(
            not interpreter_specific,
            f"wheel carries interpreter-specific extensions: {interpreter_specific}",
        )
        top_level_defaults = [
            name for name in members if name.startswith(TOP_LEVEL_DEFAULTS_PREFIX)
        ]
        _require(
            not top_level_defaults,
            f"wheel carries a top-level defaults/ entry: {top_level_defaults}",
        )
    print(f"{wheel_path.name} sha256={_sha256(wheel_path)}")


def _resolved_inside(path: str, root: Path, what: str) -> Path:
    resolved = Path(path).resolve()
    _require(
        resolved.is_relative_to(root),
        f"{what} resolves outside {root}: {resolved}",
    )
    return resolved


def smoke(repo_root: Path, expected_python: str, venv: Path) -> None:
    """Import the installed wheel in ``venv`` and run the shipped surface."""
    repo_root = repo_root.resolve()
    venv = venv.resolve()
    working_directory = Path.cwd().resolve()
    _require(
        not working_directory.is_relative_to(repo_root),
        f"run smoke from outside the repository root, not {working_directory}",
    )
    _require(venv.is_dir(), f"virtual environment does not exist: {venv}")
    version = f"{sys.version_info.major}.{sys.version_info.minor}"
    _require(
        version == expected_python,
        f"running Python {version}, expected {expected_python}",
    )

    import numpy as np
    import polars as pl
    import pyarrow as pa

    import hares
    from hares import (
        ActionPlan,
        Actor,
        Destination,
        Dwelling,
        ReportSpec,
        Selection,
        SimulationConfig,
        batch_step_with_plan,
    )

    _resolved_inside(hares.__file__, venv, "hares.__file__")
    extension = _resolved_inside(hares._hares.__file__, venv, "hares._hares.__file__")
    _require(
        extension.name == "_hares.abi3.so",
        f"the extension is {extension.name}, expected _hares.abi3.so",
    )
    build = hares.build_info()
    _require(
        build.profile == "release",
        f"the extension profile is {build.profile!r}, expected 'release'",
    )
    defaults = Path(hares.defaults_dir()).resolve()
    _require(defaults.is_dir(), f"packaged defaults directory does not exist: {defaults}")
    _require(
        defaults.is_relative_to(venv),
        f"packaged defaults resolve outside {venv}: {defaults}",
    )

    fixtures = (SMOKE_HPXML, SMOKE_SCHEDULE, SMOKE_WEATHER)
    for relative in fixtures:
        fixture = repo_root / relative
        _require(fixture.is_file(), f"fixture does not exist: {fixture}")

    decisions: list[int] = []

    class SmokeActor(Actor):
        """A minimal Python actor that records the engine's callback."""

        def __init__(self) -> None:
            super().__init__()
            self.name = "SmokeActor"

        def decide(self, env: dict[str, Any]) -> list[Any]:
            decisions.append(1)
            return []

    config = SimulationConfig(
        start_time="2023-01-01T00:00:00-07:00",
        duration=86400,
        time_res=900,
        reports=[ReportSpec("main", Selection.verbosity(0), Destination.memory())],
    )
    dwelling = Dwelling.from_hpxml(
        str(repo_root / SMOKE_HPXML),
        str(repo_root / SMOKE_SCHEDULE),
        str(repo_root / SMOKE_WEATHER),
        config=config,
        defaults=None,
    )
    dwelling.add_actor(SmokeActor())
    dwelling.initialize()

    observation_plan = dwelling.observation_plan(SMOKE_FIELDS)
    _require(
        observation_plan.n_fields == len(SMOKE_FIELDS),
        f"the observation plan holds {observation_plan.n_fields} fields, "
        f"expected {len(SMOKE_FIELDS)}",
    )
    action_plan = ActionPlan(SMOKE_ACTION_LAYOUT, SMOKE_SIGNAL_TYPES, SMOKE_ACTION_BOUNDS)
    observations = np.zeros((1, len(SMOKE_FIELDS)), dtype=np.float64)
    actions = np.array([[21.0]], dtype=np.float64)
    rows = batch_step_with_plan(
        [dwelling], actions, [observation_plan], action_plan, observations, False
    )
    _require(len(rows) == 1, f"the batch step returned {len(rows)} rows, expected 1")
    _require(
        bool(np.isfinite(observations).all()),
        "the batch step wrote a non-finite observation",
    )

    result = dwelling.simulate()
    _require(bool(decisions), "the Python actor's decide was never called")
    report = next((item for item in result.reports if item.name == "main"), None)
    if report is None:
        raise WheelCheckError("the run carries no report named 'main'")
    frame = pl.from_arrow(pa.RecordBatchReader.from_stream(report.arrow()).read_all())
    if not isinstance(frame, pl.DataFrame):
        raise WheelCheckError("the report's Arrow export did not produce a DataFrame")
    _require(frame.height > 0, "the report's Arrow export has no rows")
    _require("Time" in frame.columns, "the report's Arrow export has no Time column")
    print(
        f"python {version} hares={Path(hares.__file__).resolve()} "
        f"extension={extension} rows={frame.height}"
    )


def _parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(dest="command", required=True)
    audit_parser = subcommands.add_parser("audit", help="inspect a built wheel archive")
    audit_parser.add_argument("--wheel", type=Path, required=True)
    audit_parser.add_argument("--expected-tag", required=True)
    smoke_parser = subcommands.add_parser("smoke", help="import and run the installed wheel")
    smoke_parser.add_argument("--repo-root", type=Path, required=True)
    smoke_parser.add_argument("--expected-python", choices=["3.12", "3.13"], required=True)
    smoke_parser.add_argument("--venv", type=Path, required=True)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(sys.argv[1:] if argv is None else argv)
    try:
        if args.command == "audit":
            try:
                audit(args.wheel, args.expected_tag)
            except (zipfile.BadZipFile, UnicodeDecodeError) as error:
                raise WheelCheckError(f"invalid wheel {args.wheel}: {error}") from error
        else:
            smoke(args.repo_root, args.expected_python, args.venv)
    except WheelCheckError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
