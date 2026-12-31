"""The wheel audit and multi-interpreter smoke orchestration against synthetic wheels.

scripts/smoke_wheel.py's ``audit`` reads a built wheel alone and refuses
one whose file name, ``dist-info/WHEEL`` metadata, or archive contents
disagree with the abi3 packaging contract. ``verify-interpreters`` installs
and smokes the identical wheel in isolated locked environments per Python
version. These tests pin the accepted shapes and each rejection: a file
name or metadata tag that differs, a missing extension, stub, type marker,
packaged defaults file, notice file or required attribution, an unexpected
defaults entry, an interpreter-specific extension, a top-level ``defaults/``
entry, a ``vendors/`` leak, a mutated wheel between runs, and missing or
ambiguous wheel artifacts.
"""

from __future__ import annotations

import hashlib
import importlib.util
import subprocess
import sys
import zipfile
from pathlib import Path
from types import ModuleType

import pytest

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SCRIPT = _REPO_ROOT / "scripts" / "smoke_wheel.py"
_SPEC = importlib.util.spec_from_file_location("smoke_wheel", _SCRIPT)
assert _SPEC is not None and _SPEC.loader is not None
smoke_wheel: ModuleType = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(smoke_wheel)

_TAG = "cp312-abi3-manylinux_2_28_x86_64"
_DIST_INFO = "hares_py-0.1.0.dist-info"
_LICENSES_PREFIX = f"{_DIST_INFO}/licenses/"
_NOTICE_TEXT = {
    "LICENSE": (
        "BSD 3-Clause License\n\n"
        "Redistribution and use in source and binary forms, with or without modification.\n"
    ),
    "THIRD_PARTY_NOTICES.md": (
        "# Third-party notices\n\n"
        "HARES is BSD-3-Clause; see LICENSE.\n"
        "OCHRE: Copyright (c) 2020 Alliance for Sustainable Energy, LLC\n"
        "OpenStudio-HPXML: Alliance for Energy Innovation, LLC\n"
        "PyBaMM and battery parameter sets\n"
        "NREL Data License for the EVI-Pro-derived vehicle mapping\n"
        "NREL TMY3/NSRDB weather: Sengupta et al. (2018)\n"
        "ResStock(TM) dataset attribution under CC-BY-4.0\n"
        "tzf-dist ODbL-1.0 timezone-boundary-builder polygons\n"
    ),
    "THIRD_PARTY_RUST_NOTICES.txt": (
        "Third-party Rust license notices\n\n"
        "MIT License\n"
        "Apache License 2.0\n"
        "BSD 3-Clause: Redistribution and use in source and binary forms\n"
        "Open Database License (ODbL)\n"
        "tzf-rs\n"
        "tzf-dist\n"
    ),
}
_NOTICE_MEMBERS = {
    f"{_LICENSES_PREFIX}{name}": text.encode("utf-8")
    for name, text in _NOTICE_TEXT.items()
}
_MEMBERS = {
    smoke_wheel.EXTENSION_MEMBER: b"",
    smoke_wheel.STUB_MEMBER: b"",
    smoke_wheel.TYPE_MARKER_MEMBER: b"",
    f"{smoke_wheel.DEFAULTS_PREFIX}envelope.csv": b"",
    **_NOTICE_MEMBERS,
}


def _wheel(
    tmp_path: Path,
    file_name: str,
    *,
    tags: list[str],
    members: dict[str, bytes] | None = None,
) -> Path:
    path = tmp_path / file_name
    metadata = "Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: false\n"
    metadata += "".join(f"Tag: {tag}\n" for tag in tags)
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr("hares_py-0.1.0.dist-info/WHEEL", metadata)
        for name, content in (_MEMBERS if members is None else members).items():
            archive.writestr(name, content)
    return path


def test_audit_accepts_a_well_formed_wheel(tmp_path, capsys):
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG])

    smoke_wheel.audit(wheel, _TAG)

    digest = hashlib.sha256(wheel.read_bytes()).hexdigest()
    captured = capsys.readouterr()
    assert digest in captured.out, "the audit prints the wheel's SHA-256"


def test_audit_rejects_a_file_name_without_the_expected_tag(tmp_path):
    wheel = _wheel(tmp_path, "hares_py-0.1.0-cp312-abi3-manylinux_2_35_x86_64.whl", tags=[_TAG])

    with pytest.raises(smoke_wheel.WheelCheckError, match="file name does not end with"):
        smoke_wheel.audit(wheel, _TAG)


def test_audit_rejects_a_metadata_tag_that_disagrees(tmp_path):
    wheel = _wheel(
        tmp_path,
        f"hares_py-0.1.0-{_TAG}.whl",
        tags=["cp312-abi3-manylinux_2_35_x86_64"],
    )

    with pytest.raises(smoke_wheel.WheelCheckError, match="dist-info/WHEEL declares"):
        smoke_wheel.audit(wheel, _TAG)


def test_audit_rejects_multiple_metadata_tags(tmp_path):
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG, _TAG])

    with pytest.raises(smoke_wheel.WheelCheckError, match="expected exactly"):
        smoke_wheel.audit(wheel, _TAG)


@pytest.mark.parametrize(
    "member",
    [
        smoke_wheel.EXTENSION_MEMBER,
        smoke_wheel.STUB_MEMBER,
        smoke_wheel.TYPE_MARKER_MEMBER,
    ],
    ids=["extension", "stub", "type-marker"],
)
def test_audit_rejects_a_missing_member(tmp_path, member):
    members = {name: content for name, content in _MEMBERS.items() if name != member}
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(smoke_wheel.WheelCheckError, match="wheel is missing"):
        smoke_wheel.audit(wheel, _TAG)


@pytest.mark.parametrize("filename", smoke_wheel.NOTICE_FILES)
def test_audit_rejects_a_missing_notice_file(tmp_path, filename):
    member = f"{_LICENSES_PREFIX}{filename}"
    members = {name: content for name, content in _MEMBERS.items() if name != member}
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(smoke_wheel.WheelCheckError, match="wheel is missing notice file"):
        smoke_wheel.audit(wheel, _TAG)


@pytest.mark.parametrize(
    ("filename", "attribution"),
    [
        ("LICENSE", "BSD 3-Clause License"),
        ("LICENSE", "Redistribution and use in source and binary forms"),
        ("THIRD_PARTY_NOTICES.md", "HARES is BSD-3-Clause"),
        ("THIRD_PARTY_NOTICES.md", "Alliance for Sustainable Energy"),
        ("THIRD_PARTY_NOTICES.md", "Alliance for Energy Innovation"),
        ("THIRD_PARTY_NOTICES.md", "PyBaMM"),
        ("THIRD_PARTY_NOTICES.md", "NREL Data License"),
        ("THIRD_PARTY_NOTICES.md", "EVI-Pro"),
        ("THIRD_PARTY_NOTICES.md", "ODbL-1.0"),
        ("THIRD_PARTY_NOTICES.md", "timezone-boundary-builder"),
        ("THIRD_PARTY_NOTICES.md", "ResStock(TM)"),
        ("THIRD_PARTY_NOTICES.md", "Sengupta et al. (2018)"),
        ("THIRD_PARTY_NOTICES.md", "NSRDB"),
        ("THIRD_PARTY_NOTICES.md", "CC-BY-4.0"),
        ("THIRD_PARTY_RUST_NOTICES.txt", "MIT License"),
        ("THIRD_PARTY_RUST_NOTICES.txt", "Apache License"),
        (
            "THIRD_PARTY_RUST_NOTICES.txt",
            "BSD 3-Clause: Redistribution and use in source and binary forms",
        ),
        ("THIRD_PARTY_RUST_NOTICES.txt", "Open Database License (ODbL)"),
        ("THIRD_PARTY_RUST_NOTICES.txt", "tzf-rs"),
        ("THIRD_PARTY_RUST_NOTICES.txt", "tzf-dist"),
    ],
)
def test_audit_rejects_a_missing_required_attribution(tmp_path, filename, attribution):
    original = _NOTICE_TEXT[filename]
    missing = original.replace(attribution, "")
    assert missing != original, "the fixture notice must carry the attribution under test"
    members = dict(_MEMBERS)
    members[f"{_LICENSES_PREFIX}{filename}"] = missing.encode("utf-8")
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(smoke_wheel.WheelCheckError, match="missing required attribution"):
        smoke_wheel.audit(wheel, _TAG)


@pytest.mark.parametrize("forbidden", smoke_wheel.FORBIDDEN_RUST_NOTICE_CONTENT)
def test_audit_rejects_forbidden_rust_notice_content(tmp_path, forbidden):
    members = dict(_MEMBERS)
    original = _NOTICE_TEXT["THIRD_PARTY_RUST_NOTICES.txt"]
    members[f"{_LICENSES_PREFIX}THIRD_PARTY_RUST_NOTICES.txt"] = (
        f"{original}\n{forbidden}\n"
    ).encode()
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(smoke_wheel.WheelCheckError, match="contains forbidden content"):
        smoke_wheel.audit(wheel, _TAG)


def test_audit_rejects_a_vendors_directory(tmp_path):
    members = dict(_MEMBERS)
    members["vendors/OCHRE/ochre/__init__.py"] = b""
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(smoke_wheel.WheelCheckError, match="vendored entries"):
        smoke_wheel.audit(wheel, _TAG)


def test_audit_rejects_a_wheel_without_packaged_defaults(tmp_path):
    members = {
        name: content
        for name, content in _MEMBERS.items()
        if not name.startswith(smoke_wheel.DEFAULTS_PREFIX)
    }
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(smoke_wheel.WheelCheckError, match="no packaged defaults"):
        smoke_wheel.audit(wheel, _TAG)


def test_audit_rejects_an_interpreter_specific_extension(tmp_path):
    members = dict(_MEMBERS)
    members["hares/_hares.cpython-312-x86_64-linux-gnu.so"] = b""
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(smoke_wheel.WheelCheckError, match="interpreter-specific"):
        smoke_wheel.audit(wheel, _TAG)


def test_audit_rejects_a_top_level_defaults_entry(tmp_path):
    members = dict(_MEMBERS)
    members["defaults/envelope.csv"] = b""
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(smoke_wheel.WheelCheckError, match="top-level defaults"):
        smoke_wheel.audit(wheel, _TAG)


def test_smoke_refuses_to_run_inside_the_repository(tmp_path, monkeypatch):
    """The smoke run reads the installed wheel, so it must run outside the
    source tree where ``tests/python/conftest.py`` cannot shadow it."""
    monkeypatch.chdir(_REPO_ROOT)
    with pytest.raises(smoke_wheel.WheelCheckError, match="outside the repository root"):
        smoke_wheel.smoke(_REPO_ROOT, "3.12", tmp_path)


def test_smoke_rejects_a_different_interpreter_version(tmp_path, monkeypatch):
    """The smoke run pins the interpreter it imports the wheel with, so a
    venv that resolved to another version fails instead of passing."""
    running = f"{sys.version_info.major}.{sys.version_info.minor}"
    other = "3.13" if running == "3.12" else "3.12"
    monkeypatch.chdir(tmp_path)
    with pytest.raises(smoke_wheel.WheelCheckError, match="expected"):
        smoke_wheel.smoke(tmp_path / "repo", other, tmp_path)


def test_main_reports_a_failed_audit(tmp_path, capsys):
    """The command line fails visibly: a non-zero exit and the reason on
    stderr, never a silent pass."""
    wheel = _wheel(tmp_path, "hares_py-0.1.0-cp312-abi3-manylinux_2_35_x86_64.whl", tags=[_TAG])

    exit_code = smoke_wheel.main(["audit", "--wheel", str(wheel), "--expected-tag", _TAG])

    assert exit_code == 1
    assert "error:" in capsys.readouterr().err


def test_main_reports_an_invalid_wheel_archive_without_a_traceback(tmp_path, capsys):
    wheel = tmp_path / f"hares_py-0.1.0-{_TAG}.whl"
    wheel.write_bytes(b"not a zip archive")

    exit_code = smoke_wheel.main(["audit", "--wheel", str(wheel), "--expected-tag", _TAG])

    assert exit_code == 1
    captured = capsys.readouterr()
    assert f"error: invalid wheel {wheel}: File is not a zip file" in captured.err
    assert "Traceback" not in captured.err


def test_main_reports_invalid_wheel_metadata_without_a_traceback(tmp_path, capsys):
    wheel = tmp_path / f"hares_py-0.1.0-{_TAG}.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("hares_py-0.1.0.dist-info/WHEEL", b"\xff")

    exit_code = smoke_wheel.main(["audit", "--wheel", str(wheel), "--expected-tag", _TAG])

    assert exit_code == 1
    captured = capsys.readouterr()
    assert f"error: invalid wheel {wheel}:" in captured.err
    assert "utf-8" in captured.err
    assert "Traceback" not in captured.err


def _make_defaults_tree(tmp_path: Path, files: tuple[str, ...]) -> Path:
    defaults_dir = tmp_path / "defaults_src"
    for relative in files:
        target = defaults_dir / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text("col\n1\n", encoding="utf-8")
    return defaults_dir


def test_audit_accepts_exact_defaults_tree_match(tmp_path):
    defaults_files = (
        "envelope/Envelope Materials.csv",
        "ev/vehicle_mapping.csv",
        "pv/standard_440.toml",
    )
    defaults_dir = _make_defaults_tree(tmp_path, defaults_files)
    members = {
        smoke_wheel.EXTENSION_MEMBER: b"",
        smoke_wheel.STUB_MEMBER: b"",
        smoke_wheel.TYPE_MARKER_MEMBER: b"",
        f"{smoke_wheel.DEFAULTS_PREFIX}ev/": b"",
        **{f"{smoke_wheel.DEFAULTS_PREFIX}{rel}": b"data" for rel in defaults_files},
        **_NOTICE_MEMBERS,
    }
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    smoke_wheel.audit(wheel, _TAG, defaults_dir=defaults_dir)


def test_audit_rejects_a_missing_defaults_file(tmp_path):
    defaults_files = (
        "envelope/Envelope Materials.csv",
        "ev/vehicle_mapping.csv",
        "pv/standard_440.toml",
    )
    defaults_dir = _make_defaults_tree(tmp_path, defaults_files)
    members = {
        smoke_wheel.EXTENSION_MEMBER: b"",
        smoke_wheel.STUB_MEMBER: b"",
        smoke_wheel.TYPE_MARKER_MEMBER: b"",
        f"{smoke_wheel.DEFAULTS_PREFIX}envelope/Envelope Materials.csv": b"data",
        f"{smoke_wheel.DEFAULTS_PREFIX}pv/standard_440.toml": b"data",
        **_NOTICE_MEMBERS,
    }
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(
        smoke_wheel.WheelCheckError,
        match=r"missing \(1\): ev/vehicle_mapping\.csv",
    ):
        smoke_wheel.audit(wheel, _TAG, defaults_dir=defaults_dir)


def test_audit_rejects_an_unexpected_defaults_file(tmp_path):
    defaults_files = ("ev/vehicle_mapping.csv",)
    defaults_dir = _make_defaults_tree(tmp_path, defaults_files)
    members = {
        smoke_wheel.EXTENSION_MEMBER: b"",
        smoke_wheel.STUB_MEMBER: b"",
        smoke_wheel.TYPE_MARKER_MEMBER: b"",
        f"{smoke_wheel.DEFAULTS_PREFIX}ev/vehicle_mapping.csv": b"data",
        f"{smoke_wheel.DEFAULTS_PREFIX}stale/leftover.csv": b"data",
        **_NOTICE_MEMBERS,
    }
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    with pytest.raises(
        smoke_wheel.WheelCheckError,
        match=r"unexpected \(1\): stale/leftover\.csv",
    ):
        smoke_wheel.audit(wheel, _TAG, defaults_dir=defaults_dir)


def test_main_audit_forwards_defaults_dir(tmp_path, capsys):
    defaults_dir = _make_defaults_tree(tmp_path, ("ev/vehicle_mapping.csv", "pv/standard_440.toml"))
    members = {
        smoke_wheel.EXTENSION_MEMBER: b"",
        smoke_wheel.STUB_MEMBER: b"",
        smoke_wheel.TYPE_MARKER_MEMBER: b"",
        f"{smoke_wheel.DEFAULTS_PREFIX}pv/standard_440.toml": b"data",
        **_NOTICE_MEMBERS,
    }
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG], members=members)

    exit_code = smoke_wheel.main(
        [
            "audit",
            "--wheel",
            str(wheel),
            "--expected-tag",
            _TAG,
            "--defaults-dir",
            str(defaults_dir),
        ]
    )

    assert exit_code == 1
    assert "ev/vehicle_mapping.csv" in capsys.readouterr().err


@pytest.mark.parametrize("wheel_count", [0, 2], ids=["empty", "ambiguous"])
def test_verify_interpreters_requires_exactly_one_wheel_in_dir(tmp_path, wheel_count):
    dist = tmp_path / "dist"
    dist.mkdir()
    for index in range(wheel_count):
        _wheel(dist, f"hares_py-0.1.{index}-{_TAG}.whl", tags=[_TAG])

    with pytest.raises(
        smoke_wheel.WheelCheckError,
        match=f"expected exactly one wheel in .*, found {wheel_count}",
    ):
        smoke_wheel.verify_interpreters(wheel_dir=dist, repo_root=tmp_path)


def test_verify_interpreters_runs_locked_isolated_steps_for_each_python(tmp_path, monkeypatch):
    dist = tmp_path / "dist"
    dist.mkdir()
    wheel = _wheel(dist, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG])
    repo = tmp_path / "repo"
    repo.mkdir()
    recorded: list[tuple[list[str], Path, dict[str, str]]] = []

    def fake_run(
        cmd: list[str],
        *,
        cwd: Path,
        env: dict[str, str],
        check: bool = False,
    ) -> subprocess.CompletedProcess[bytes]:
        recorded.append((list(cmd), cwd, dict(env)))
        return subprocess.CompletedProcess(cmd, 0)

    monkeypatch.setattr(smoke_wheel.subprocess, "run", fake_run)
    monkeypatch.setenv("VIRTUAL_ENV", "/outer/venv")
    monkeypatch.setenv("PYTHONPATH", str(repo / "python"))

    smoke_wheel.verify_interpreters(wheel_dir=dist, repo_root=repo, pythons=["3.12", "3.13"])

    assert len(recorded) == 8
    for index, pyver in enumerate(("3.12", "3.13")):
        venv_cmd, venv_cwd, venv_env = recorded[index * 4]
        sync_cmd, sync_cwd, sync_env = recorded[index * 4 + 1]
        pip_cmd, pip_cwd, _ = recorded[index * 4 + 2]
        smoke_cmd, smoke_cwd, smoke_env = recorded[index * 4 + 3]

        assert venv_cmd[:4] == ["uv", "venv", "--python", pyver]
        assert venv_cwd == repo.resolve()
        assert "VIRTUAL_ENV" not in venv_env
        assert "PYTHONPATH" not in venv_env

        venv_path = Path(venv_cmd[4])
        assert sync_cmd[:3] == ["uv", "sync", "--locked"]
        assert "--no-install-project" in sync_cmd
        assert "--no-dev" in sync_cmd
        assert sync_cwd == repo.resolve()
        assert sync_env["UV_PROJECT_ENVIRONMENT"] == str(venv_path)

        assert pip_cmd[:3] == ["uv", "pip", "install"]
        assert "--no-deps" in pip_cmd
        assert pip_cmd[-1] == str(wheel.resolve())
        assert pip_cwd == repo.resolve()

        assert smoke_cmd[2] == "smoke"
        assert "--expected-python" in smoke_cmd
        assert smoke_cmd[smoke_cmd.index("--expected-python") + 1] == pyver
        assert not smoke_cwd.is_relative_to(repo.resolve())
        assert "PYTHONPATH" not in smoke_env


def test_verify_interpreters_rejects_a_wheel_mutated_between_runs(tmp_path, monkeypatch):
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG])
    repo = tmp_path / "repo"
    repo.mkdir()
    calls = 0

    def mutating_run(
        cmd: list[str],
        *,
        cwd: Path,
        env: dict[str, str],
        check: bool = False,
    ) -> subprocess.CompletedProcess[bytes]:
        nonlocal calls
        calls += 1
        if calls == 4:
            wheel.write_bytes(wheel.read_bytes() + b"tampered")
        return subprocess.CompletedProcess(cmd, 0)

    monkeypatch.setattr(smoke_wheel.subprocess, "run", mutating_run)

    with pytest.raises(smoke_wheel.WheelCheckError, match="wheel changed between smoke runs"):
        smoke_wheel.verify_interpreters(wheel=wheel, repo_root=repo, pythons=["3.12", "3.13"])
    assert calls == 4


def test_verify_interpreters_surfaces_subprocess_failure(tmp_path, monkeypatch):
    wheel = _wheel(tmp_path, f"hares_py-0.1.0-{_TAG}.whl", tags=[_TAG])
    repo = tmp_path / "repo"
    repo.mkdir()

    def failing_run(
        cmd: list[str],
        *,
        cwd: Path,
        env: dict[str, str],
        check: bool = False,
    ) -> subprocess.CompletedProcess[bytes]:
        return subprocess.CompletedProcess(cmd, 2)

    monkeypatch.setattr(smoke_wheel.subprocess, "run", failing_run)

    with pytest.raises(smoke_wheel.WheelCheckError, match="exited with status 2"):
        smoke_wheel.verify_interpreters(wheel=wheel, repo_root=repo, pythons=["3.12"])
