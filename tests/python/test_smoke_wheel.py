"""The wheel audit against synthetic wheel archives.

scripts/smoke_wheel.py's ``audit`` reads a built wheel alone and refuses
one whose file name, ``dist-info/WHEEL`` metadata, or archive contents
disagree with the abi3 packaging contract. These tests pin the accepted
shape and each rejection: a file name or metadata tag that differs, a
missing extension, stub, type marker or packaged defaults tree, an
interpreter-specific extension, and a top-level ``defaults/`` entry.
"""

from __future__ import annotations

import hashlib
import importlib.util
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
_MEMBERS = {
    smoke_wheel.EXTENSION_MEMBER: b"",
    smoke_wheel.STUB_MEMBER: b"",
    smoke_wheel.TYPE_MARKER_MEMBER: b"",
    f"{smoke_wheel.DEFAULTS_PREFIX}envelope.csv": b"",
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
