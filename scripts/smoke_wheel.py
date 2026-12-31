#!/usr/bin/env python3
"""Audit and smoke a built abi3 wheel from outside the source tree.

``audit`` inspects the wheel archive alone: the platform tag in its file
name and ``dist-info/WHEEL``, the packed extension, stub, type marker,
defaults tree, license notices under ``dist-info/licenses/`` with their
required attributions, and the SHA-256 of the artifact. It needs only the
standard library, so CI can run it with the system interpreter before any
virtual environment exists.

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

    smoke_wheel.py audit --wheel dist/example.whl --expected-tag cp312-abi3-manylinux_2_28_x86_64 \\
        --defaults-dir python/hares/defaults
    smoke_wheel.py smoke --repo-root /path/to/checkout --expected-python 3.12 --venv /tmp/work/venv
    smoke_wheel.py verify-interpreters --wheel-dir dist --repo-root . --pythons 3.12 3.13
"""

from __future__ import annotations

import argparse
import hashlib
import os
import subprocess
import sys
import tempfile
import zipfile
from collections.abc import Sequence
from pathlib import Path
from typing import Any, Final

# Every wheel must carry the Limited-API extension, the stub and the type
# marker, and must package the defaults tree inside the package.
EXTENSION_MEMBER: Final[str] = "hares/_hares.abi3.so"
STUB_MEMBER: Final[str] = "hares/_hares.pyi"
TYPE_MARKER_MEMBER: Final[str] = "hares/py.typed"
DEFAULTS_PREFIX: Final[str] = "hares/defaults/"
TOP_LEVEL_DEFAULTS_PREFIX: Final[str] = "defaults/"
SUPPORTED_PYTHONS: Final[tuple[str, ...]] = ("3.12", "3.13")

# PEP 639 license notices shipped in the wheel's dist-info/licenses/ and the
# attributions each file must carry. The entries keep the audit independent
# of the source tree: the wheel archive alone proves the notices shipped.
NOTICE_FILES: Final[tuple[str, ...]] = (
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "THIRD_PARTY_RUST_NOTICES.txt",
)
REQUIRED_NOTICE_CONTENT: Final[dict[str, tuple[str, ...]]] = {
    "LICENSE": (
        "BSD 3-Clause License",
        "Redistribution and use in source and binary forms",
    ),
    "THIRD_PARTY_NOTICES.md": (
        "HARES is BSD-3-Clause",
        "Alliance for Sustainable Energy",
        "Alliance for Energy Innovation",
        "PyBaMM",
        "NREL Data License",
        "EVI-Pro",
        "ODbL-1.0",
        "timezone-boundary-builder",
        "ResStock(TM)",
        "Sengupta et al. (2018)",
        "NSRDB",
        "CC-BY-4.0",
    ),
    "THIRD_PARTY_RUST_NOTICES.txt": (
        "MIT License",
        "Apache License",
        "Redistribution and use in source and binary forms",
        "Open Database License (ODbL)",
        "tzf-rs",
        "tzf-dist",
    ),
}

# The generated Rust notice bundle covers third-party crates only and must not
# carry first-party entries or upstream template placeholders.
FORBIDDEN_RUST_NOTICE_CONTENT: Final[tuple[str, ...]] = (
    "- hares-",
    "<year>",
    "<owner>",
    "<copyright holders>",
)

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


def _wheel_metadata_member(wheel: zipfile.ZipFile) -> str:
    members = [name for name in wheel.namelist() if name.endswith(".dist-info/WHEEL")]
    _require(
        len(members) == 1,
        f"expected exactly one .dist-info/WHEEL, found {members}",
    )
    return members[0]


def _wheel_metadata_text(wheel: zipfile.ZipFile) -> str:
    return wheel.read(_wheel_metadata_member(wheel)).decode("utf-8")


def _wheel_tags(metadata: str) -> list[str]:
    return [
        line[len("Tag:") :].strip()
        for line in metadata.splitlines()
        if line.startswith("Tag:")
    ]


def _collect_defaults_files(defaults_dir: Path) -> set[str]:
    _require(defaults_dir.is_dir(), f"defaults directory does not exist: {defaults_dir}")
    expected = {
        entry.relative_to(defaults_dir).as_posix()
        for entry in defaults_dir.rglob("*")
        if entry.is_file()
    }
    _require(bool(expected), f"defaults directory contains no files: {defaults_dir}")
    return expected


def audit(
    wheel_path: Path,
    expected_tag: str,
    defaults_dir: Path | None = None,
) -> None:
    """Check the wheel archive against the platform tag it claims."""
    _require(wheel_path.is_file(), f"wheel does not exist: {wheel_path}")
    _require(
        wheel_path.name.endswith(f"-{expected_tag}.whl"),
        f"wheel file name does not end with -{expected_tag}.whl: {wheel_path.name}",
    )
    with zipfile.ZipFile(wheel_path) as wheel:
        members = wheel.namelist()
        metadata_member = _wheel_metadata_member(wheel)
        tags = _wheel_tags(_wheel_metadata_text(wheel))
        _require(
            tags == [expected_tag],
            f"dist-info/WHEEL declares {tags}, expected exactly ['{expected_tag}']",
        )
        for member in (EXTENSION_MEMBER, STUB_MEMBER, TYPE_MARKER_MEMBER):
            _require(member in members, f"wheel is missing {member}")
        licenses_prefix = f"{metadata_member[:-len('WHEEL')]}licenses/"
        for filename in NOTICE_FILES:
            notice_member = f"{licenses_prefix}{filename}"
            _require(notice_member in members, f"wheel is missing notice file {notice_member}")
            notice_text = wheel.read(notice_member).decode("utf-8")
            for attribution in REQUIRED_NOTICE_CONTENT[filename]:
                _require(
                    attribution in notice_text,
                    f"{notice_member} is missing required attribution {attribution!r}",
                )
            if filename == "THIRD_PARTY_RUST_NOTICES.txt":
                for forbidden in FORBIDDEN_RUST_NOTICE_CONTENT:
                    _require(
                        forbidden not in notice_text,
                        f"{notice_member} contains forbidden content {forbidden!r}",
                    )
        vendors_entries = [
            name
            for name in members
            if name == "vendors" or name.startswith("vendors/")
        ]
        _require(
            not vendors_entries,
            f"wheel carries vendored entries: {vendors_entries[:10]}",
        )
        default_files = {
            name[len(DEFAULTS_PREFIX) :]
            for name in members
            if name.startswith(DEFAULTS_PREFIX) and not name.endswith("/")
        }
        _require(
            bool(default_files),
            f"wheel carries no packaged defaults under {DEFAULTS_PREFIX}",
        )
        if defaults_dir is not None:
            expected_defaults = _collect_defaults_files(defaults_dir)
            missing = sorted(expected_defaults - default_files)
            extra = sorted(default_files - expected_defaults)
            if missing or extra:
                details: list[str] = []
                if missing:
                    details.append(f"missing ({len(missing)}): {', '.join(missing)}")
                if extra:
                    details.append(f"unexpected ({len(extra)}): {', '.join(extra)}")
                raise WheelCheckError(
                    f"packaged defaults under {DEFAULTS_PREFIX} differ from {defaults_dir}: "
                    + "; ".join(details)
                )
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


def _resolve_single_wheel(*, wheel: Path | None, wheel_dir: Path | None) -> Path:
    if wheel_dir is not None:
        _require(wheel_dir.is_dir(), f"wheel directory does not exist: {wheel_dir}")
        wheels = sorted(wheel_dir.glob("*.whl"))
        _require(
            len(wheels) == 1,
            f"expected exactly one wheel in {wheel_dir}, found {len(wheels)}",
        )
        return wheels[0].resolve()
    _require(wheel is not None and wheel.is_file(), f"wheel does not exist: {wheel}")
    assert wheel is not None
    return wheel.resolve()


def _venv_python(venv: Path) -> Path:
    if os.name == "nt":
        return venv / "Scripts" / "python.exe"
    return venv / "bin" / "python"


def _run_step(
    cmd: Sequence[str],
    *,
    cwd: Path,
    env: dict[str, str],
) -> None:
    try:
        completed = subprocess.run(list(cmd), cwd=cwd, env=env, check=False)
    except FileNotFoundError as error:
        raise WheelCheckError(f"required command not found: {cmd[0]}") from error
    _require(
        completed.returncode == 0,
        f"command exited with status {completed.returncode}: {' '.join(cmd)}",
    )


def verify_interpreters(
    *,
    repo_root: Path,
    pythons: Sequence[str] = SUPPORTED_PYTHONS,
    wheel: Path | None = None,
    wheel_dir: Path | None = None,
) -> None:
    """Install and smoke the identical wheel in fresh locked venvs per interpreter."""
    resolved_wheel = _resolve_single_wheel(wheel=wheel, wheel_dir=wheel_dir)
    resolved_repo = repo_root.resolve()
    _require(resolved_repo.is_dir(), f"repository root does not exist: {resolved_repo}")
    _require(bool(pythons), "expected at least one Python version to verify")
    for pyver in pythons:
        _require(
            pyver in SUPPORTED_PYTHONS,
            f"unsupported Python version {pyver!r}, expected one of {SUPPORTED_PYTHONS}",
        )

    expected_sha = _sha256(resolved_wheel)
    script_path = Path(__file__).resolve()
    base_env = {
        key: value
        for key, value in os.environ.items()
        if key not in ("VIRTUAL_ENV", "PYTHONPATH", "UV_PYTHON")
    }

    with tempfile.TemporaryDirectory(prefix="hares-wheel-smoke-") as tmp_root:
        tmp_path = Path(tmp_root).resolve()
        _require(
            not tmp_path.is_relative_to(resolved_repo),
            f"temporary directory resolves inside repository root: {tmp_path}",
        )
        for pyver in pythons:
            current_sha = _sha256(resolved_wheel)
            _require(
                current_sha == expected_sha,
                f"the wheel changed between smoke runs: expected {expected_sha}, got {current_sha}",
            )
            work = tmp_path / f"work-{pyver}"
            work.mkdir(parents=True, exist_ok=True)
            venv = work / "venv"
            venv_python = _venv_python(venv)
            _run_step(
                ["uv", "venv", "--python", pyver, str(venv)],
                cwd=resolved_repo,
                env=base_env,
            )
            sync_env = {**base_env, "UV_PROJECT_ENVIRONMENT": str(venv)}
            _run_step(
                [
                    "uv",
                    "sync",
                    "--locked",
                    "--python",
                    str(venv_python),
                    "--no-install-project",
                    "--no-dev",
                ],
                cwd=resolved_repo,
                env=sync_env,
            )
            _run_step(
                [
                    "uv",
                    "pip",
                    "install",
                    "--python",
                    str(venv_python),
                    "--no-deps",
                    str(resolved_wheel),
                ],
                cwd=resolved_repo,
                env=base_env,
            )
            _run_step(
                [
                    str(venv_python),
                    str(script_path),
                    "smoke",
                    "--repo-root",
                    str(resolved_repo),
                    "--expected-python",
                    pyver,
                    "--venv",
                    str(venv),
                ],
                cwd=work,
                env=base_env,
            )


def _parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(dest="command", required=True)
    audit_parser = subcommands.add_parser("audit", help="inspect a built wheel archive")
    audit_parser.add_argument("--wheel", type=Path, required=True)
    audit_parser.add_argument("--expected-tag", required=True)
    audit_parser.add_argument("--defaults-dir", type=Path, default=None)
    smoke_parser = subcommands.add_parser("smoke", help="import and run the installed wheel")
    smoke_parser.add_argument("--repo-root", type=Path, required=True)
    smoke_parser.add_argument("--expected-python", choices=list(SUPPORTED_PYTHONS), required=True)
    smoke_parser.add_argument("--venv", type=Path, required=True)
    verify_parser = subcommands.add_parser(
        "verify-interpreters",
        help="smoke the identical wheel across isolated interpreter environments",
    )
    wheel_source = verify_parser.add_mutually_exclusive_group(required=True)
    wheel_source.add_argument("--wheel", type=Path)
    wheel_source.add_argument("--wheel-dir", type=Path)
    verify_parser.add_argument("--repo-root", type=Path, required=True)
    verify_parser.add_argument(
        "--pythons",
        nargs="+",
        choices=list(SUPPORTED_PYTHONS),
        default=list(SUPPORTED_PYTHONS),
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(sys.argv[1:] if argv is None else argv)
    try:
        if args.command == "audit":
            try:
                audit(args.wheel, args.expected_tag, defaults_dir=args.defaults_dir)
            except (zipfile.BadZipFile, UnicodeDecodeError) as error:
                raise WheelCheckError(f"invalid wheel {args.wheel}: {error}") from error
        elif args.command == "smoke":
            smoke(args.repo_root, args.expected_python, args.venv)
        else:
            verify_interpreters(
                wheel=args.wheel,
                wheel_dir=args.wheel_dir,
                repo_root=args.repo_root,
                pythons=args.pythons,
            )
    except WheelCheckError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
