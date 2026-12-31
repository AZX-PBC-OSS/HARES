"""Offline tests for scripts/fetch_etna_fixtures.py using synthetic archives."""

from __future__ import annotations

import dataclasses
import hashlib
import http.client
import json
import sys
import urllib.request
import zipfile
from pathlib import Path

import pytest

_REPO_ROOT = Path(__file__).resolve().parent.parent.parent
_SCRIPTS_DIR = _REPO_ROOT / "scripts"
sys.path.insert(0, str(_SCRIPTS_DIR))
import fetch_etna_fixtures as sut  # noqa: E402

sys.path.pop(0)

_ARCHIVE_PREFIX = "Section13_Analysis_Files"
_MEASUREMENT_MEMBER = f"{_ARCHIVE_PREFIX}/MeasurementData.json"
_ET_CONFIG_MEMBER = f"{_ARCHIVE_PREFIX}/ET_config.yaml"
_EXAMPLE_SOFTWARE_MEMBER = f"{_ARCHIVE_PREFIX}/ExampleSoftwareData.json"

_PROGRAM_VERSIONS = {
    "CSE": "0.926.0",
    "DeST": "2.0 (20220712)",
    "DesignBuilder": "8.0.0.067",
    "ESP-r": "13.3.16",
    "EnergyPlus": "23.1",
    "IES-VE": "2023.5.2.0",
    "TRNSYS": "18.04",
}

_CASES_TOML = """\



[[case]]
id = "ET110A1"
dataset_group = "ET110A"
best_steady_state_start = "2000-02-10T16:00:00+01:00"
best_steady_state_end = "2000-02-10T18:00:00+01:00"
window_hours = 3

[[case]]
id = "ET100A1"
dataset_group = "ET100A"
best_steady_state_start = "2000-09-16T08:00:00+01:00"
best_steady_state_end = "2000-09-16T10:00:00+01:00"
window_hours = 3
"""

_ET110_HOURS = [
    "2000-02-10 15:00:00",
    "2000-02-10 16:00:00",
    "2000-02-10 17:00:00",
    "2000-02-10 18:00:00",
    "2000-02-10 19:00:00",
]
_ET110_WINDOW = _ET110_HOURS[1:4]
_ET110_CSE_QHTR = [100.5, 101.25, 102.0]
_ET110_DEST_QHTR = [110.0, 111.5, 112.25]

_ET100_HOURS = [
    "2000-09-16 07:00:00",
    "2000-09-16 08:00:00",
    "2000-09-16 09:00:00",
    "2000-09-16 10:00:00",
    "2000-09-16 11:00:00",
]
_ET100_WINDOW = _ET100_HOURS[1:4]
_ET100_CSE_QHTR = [200.0, 201.5, 202.75]


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _sheet(
    index: list[str],
    qhtr: list[float],
) -> dict[str, object]:
    assert len(index) == len(qhtr) + 2
    values = [90.0, *qhtr, 91.0]
    return {
        "columns": ["Tcell", "Qhtr"],
        "index": index,
        "data": [[35.0, value] for value in values],
    }


def _synthetic_members() -> tuple[dict[str, bytes], bytes]:
    example_data = {
        "DeST": {
            "ET110A1": _sheet(_ET110_HOURS, _ET110_DEST_QHTR),
        },
        "CSE": {
            "ET100A1": _sheet(_ET100_HOURS, _ET100_CSE_QHTR),
            "ET110A1": _sheet(_ET110_HOURS, _ET110_CSE_QHTR),
        },
    }
    example_bytes = json.dumps(example_data).encode("utf-8")
    members = {
        _MEASUREMENT_MEMBER: b"synthetic measurement data\n",
        _ET_CONFIG_MEMBER: b"synthetic et config\n",
        _EXAMPLE_SOFTWARE_MEMBER: example_bytes,
    }
    expected_output = {
        "cases": {
            "ET110A1": {
                "dataset_group": "ET110A",
                "qhtr_wh_per_program": {
                    "CSE": _ET110_CSE_QHTR,
                    "DeST": _ET110_DEST_QHTR,
                },
                "window_hours": _ET110_WINDOW,
            },
            "ET100A1": {
                "dataset_group": "ET100A",
                "qhtr_wh_per_program": {"CSE": _ET100_CSE_QHTR},
                "window_hours": _ET100_WINDOW,
            },
        },
        "extracted_columns": ["Qhtr"],
        "program_versions": _PROGRAM_VERSIONS,
        "source": "https://data.ashrae.org/standard140/AnalysisFiles/Section13_Analysis_Files.zip",
        "source_sha256": _sha256(example_bytes),
        "time_convention": "GMT+1, preceding-hour (hour 10:00 = 09:00-10:00)",
        "units": {"Qhtr": "Wh per hour (hour-integrated average)"},
    }
    expected_bytes = (
        json.dumps(expected_output, indent=1, sort_keys=True) + "\n"
    ).encode("utf-8")
    return members, expected_bytes


def _write_zip(path: Path, members: dict[str, bytes]) -> None:
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for name, content in members.items():
            archive.writestr(name, content)


@dataclasses.dataclass(frozen=True)
class _Fixture:
    zip_path: Path
    cases_path: Path
    out_dir: Path
    pins: sut.FixturePins
    members: dict[str, bytes]
    derived_qhtr: bytes


def _make_fixture(tmp_path: Path, *, out_name: str = "cache") -> _Fixture:
    members, derived_qhtr = _synthetic_members()
    zip_path = tmp_path / "Section13_Analysis_Files.zip"
    _write_zip(zip_path, members)
    cases_path = tmp_path / "et_cases.toml"
    cases_path.write_text(_CASES_TOML, encoding="utf-8")
    pins = sut.FixturePins(
        zip_sha256=_sha256(zip_path.read_bytes()),
        measurement_data_sha256=_sha256(members[_MEASUREMENT_MEMBER]),
        et_config_sha256=_sha256(members[_ET_CONFIG_MEMBER]),
        example_software_data_sha256=_sha256(members[_EXAMPLE_SOFTWARE_MEMBER]),
        example_software_qhtr_sha256=_sha256(derived_qhtr),
    )
    return _Fixture(
        zip_path=zip_path,
        cases_path=cases_path,
        out_dir=tmp_path / out_name,
        pins=pins,
        members=members,
        derived_qhtr=derived_qhtr,
    )


def test_fetch_derives_exact_deterministic_outputs(tmp_path: Path) -> None:
    fixture = _make_fixture(tmp_path)
    second_out = tmp_path / "second-cache"

    sut.fetch_etna_fixtures(
        from_zip=fixture.zip_path,
        out_dir=fixture.out_dir,
        cases_path=fixture.cases_path,
        pins=fixture.pins,
    )
    sut.fetch_etna_fixtures(
        from_zip=fixture.zip_path,
        out_dir=second_out,
        cases_path=fixture.cases_path,
        pins=fixture.pins,
    )

    expected = {
        "MeasurementData.json": fixture.members[_MEASUREMENT_MEMBER],
        "ET_config.yaml": fixture.members[_ET_CONFIG_MEMBER],
        "ExampleSoftwareQhtr.json": fixture.derived_qhtr,
    }
    for out_dir in (fixture.out_dir, second_out):
        assert sorted(path.name for path in out_dir.iterdir()) == sorted(expected)
        for name, content in expected.items():
            assert (out_dir / name).read_bytes() == content


@pytest.mark.parametrize(
    ("field", "expected_fragment"),
    [
        ("zip_sha256", "Section 13 Analysis Files zip"),
        ("measurement_data_sha256", "MeasurementData.json"),
        ("et_config_sha256", "ET_config.yaml"),
        ("example_software_data_sha256", "ExampleSoftwareData.json"),
        ("example_software_qhtr_sha256", "ExampleSoftwareQhtr.json"),
    ],
    ids=[
        "zip",
        "measurement-data",
        "et-config",
        "example-software-data",
        "derived-example-software-qhtr",
    ],
)
def test_fetch_fails_closed_on_hash_mismatch(
    tmp_path: Path,
    field: str,
    expected_fragment: str,
) -> None:
    fixture = _make_fixture(tmp_path)
    bad_pins = dataclasses.replace(fixture.pins, **{field: "0" * 64})

    with pytest.raises(sut.FixtureError, match=expected_fragment):
        sut.fetch_etna_fixtures(
            from_zip=fixture.zip_path,
            out_dir=fixture.out_dir,
            cases_path=fixture.cases_path,
            pins=bad_pins,
        )

    assert not fixture.out_dir.exists()


@pytest.mark.parametrize(
    "bad_member",
    [
        "../evil.txt",
        "/tmp/evil.txt",
        f"{_ARCHIVE_PREFIX}/../../evil.txt",
        f"{_ARCHIVE_PREFIX}\\..\\evil.txt",
    ],
    ids=["parent", "absolute", "nested-parent", "backslash"],
)
def test_fetch_rejects_traversal_member_names(tmp_path: Path, bad_member: str) -> None:
    members, _ = _synthetic_members()
    members[bad_member] = b"evil"
    zip_path = tmp_path / "traversal.zip"
    _write_zip(zip_path, members)
    cases_path = tmp_path / "et_cases.toml"
    cases_path.write_text(_CASES_TOML, encoding="utf-8")
    fixture = _make_fixture(tmp_path, out_name="traversal-cache")
    pins = dataclasses.replace(
        fixture.pins,
        zip_sha256=_sha256(zip_path.read_bytes()),
    )

    with pytest.raises(sut.FixtureError, match="safe relative path|allow-listed"):
        sut.fetch_etna_fixtures(
            from_zip=zip_path,
            out_dir=fixture.out_dir,
            cases_path=cases_path,
            pins=pins,
        )

    assert not fixture.out_dir.exists()
    assert not (tmp_path / "evil.txt").exists()


def test_fetch_rejects_unlisted_archive_member(tmp_path: Path) -> None:
    members, derived_qhtr = _synthetic_members()
    members[f"{_ARCHIVE_PREFIX}/unexpected.txt"] = b"extra"
    zip_path = tmp_path / "unlisted.zip"
    _write_zip(zip_path, members)
    cases_path = tmp_path / "et_cases.toml"
    cases_path.write_text(_CASES_TOML, encoding="utf-8")
    pins = sut.FixturePins(
        zip_sha256=_sha256(zip_path.read_bytes()),
        measurement_data_sha256=_sha256(members[_MEASUREMENT_MEMBER]),
        et_config_sha256=_sha256(members[_ET_CONFIG_MEMBER]),
        example_software_data_sha256=_sha256(members[_EXAMPLE_SOFTWARE_MEMBER]),
        example_software_qhtr_sha256=_sha256(derived_qhtr),
    )
    out_dir = tmp_path / "unlisted-cache"

    with pytest.raises(sut.FixtureError, match="allow-listed"):
        sut.fetch_etna_fixtures(
            from_zip=zip_path,
            out_dir=out_dir,
            cases_path=cases_path,
            pins=pins,
        )

    assert not out_dir.exists()


def test_fetch_rejects_missing_required_member(tmp_path: Path) -> None:
    members, derived_qhtr = _synthetic_members()
    del members[_ET_CONFIG_MEMBER]
    zip_path = tmp_path / "missing-member.zip"
    _write_zip(zip_path, members)
    cases_path = tmp_path / "et_cases.toml"
    cases_path.write_text(_CASES_TOML, encoding="utf-8")
    pins = sut.FixturePins(
        zip_sha256=_sha256(zip_path.read_bytes()),
        measurement_data_sha256=_sha256(members[_MEASUREMENT_MEMBER]),
        et_config_sha256=_sha256(b"synthetic et config\n"),
        example_software_data_sha256=_sha256(members[_EXAMPLE_SOFTWARE_MEMBER]),
        example_software_qhtr_sha256=_sha256(derived_qhtr),
    )
    out_dir = tmp_path / "missing-member-cache"

    with pytest.raises(sut.FixtureError, match="ET_config.yaml"):
        sut.fetch_etna_fixtures(
            from_zip=zip_path,
            out_dir=out_dir,
            cases_path=cases_path,
            pins=pins,
        )

    assert not out_dir.exists()


def test_write_failure_removes_the_staged_temporary_file(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    real_named_temporary_file = sut.tempfile.NamedTemporaryFile

    class FailingTemporaryFile:
        def __init__(self, *, mode: str, prefix: str, dir: Path, delete: bool) -> None:
            self._handle = real_named_temporary_file(
                mode=mode,
                prefix=prefix,
                dir=dir,
                delete=delete,
            )
            self.name = self._handle.name

        def __enter__(self) -> FailingTemporaryFile:
            return self

        def __exit__(self, exc_type: object, exc_value: object, traceback: object) -> None:
            self._handle.close()

        def write(self, _content: bytes) -> None:
            raise OSError("simulated write failure")

    monkeypatch.setattr(sut.tempfile, "NamedTemporaryFile", FailingTemporaryFile)
    out_dir = tmp_path / "cache"

    with pytest.raises(sut.FixtureError, match="cannot write ETNA fixtures"):
        sut._write_outputs(out_dir, {sut.OUTPUT_MEASUREMENT_DATA: b"partial"})

    assert list(out_dir.iterdir()) == []


def test_fetch_reuses_verified_cache_without_download(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    fixture = _make_fixture(tmp_path)
    sut.fetch_etna_fixtures(
        from_zip=fixture.zip_path,
        out_dir=fixture.out_dir,
        cases_path=fixture.cases_path,
        pins=fixture.pins,
    )

    def fail_urlopen(*args: object, **kwargs: object) -> object:
        raise AssertionError(f"download should not run for a verified cache: {args} {kwargs}")

    monkeypatch.setattr(urllib.request, "urlopen", fail_urlopen)
    sut.fetch_etna_fixtures(
        from_zip=None,
        out_dir=fixture.out_dir,
        cases_path=fixture.cases_path,
        pins=fixture.pins,
    )
    assert (fixture.out_dir / "ExampleSoftwareQhtr.json").read_bytes() == fixture.derived_qhtr


def test_cli_fetch_and_check_pass(tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    fixture = _make_fixture(tmp_path)

    assert (
        sut.main(
            [
                "--from-zip",
                str(fixture.zip_path),
                "--out-dir",
                str(fixture.out_dir),
            ],
            pins=fixture.pins,
            cases_path=fixture.cases_path,
        )
        == 0
    )
    assert "Fetched and verified" in capsys.readouterr().out

    assert (
        sut.main(
            ["--check", "--out-dir", str(fixture.out_dir)],
            pins=fixture.pins,
        )
        == 0
    )
    assert "Verified ETNA fixtures" in capsys.readouterr().out


@pytest.mark.parametrize(
    "file_name",
    ["MeasurementData.json", "ET_config.yaml", "ExampleSoftwareQhtr.json"],
)
def test_check_rejects_missing_file(
    tmp_path: Path,
    file_name: str,
    capsys: pytest.CaptureFixture[str],
) -> None:
    fixture = _make_fixture(tmp_path)
    assert (
        sut.main(
            [
                "--from-zip",
                str(fixture.zip_path),
                "--out-dir",
                str(fixture.out_dir),
            ],
            pins=fixture.pins,
            cases_path=fixture.cases_path,
        )
        == 0
    )
    (fixture.out_dir / file_name).unlink()

    assert (
        sut.main(
            ["--check", "--out-dir", str(fixture.out_dir)],
            pins=fixture.pins,
        )
        == 1
    )
    assert file_name in capsys.readouterr().err


@pytest.mark.parametrize(
    "file_name",
    ["MeasurementData.json", "ET_config.yaml", "ExampleSoftwareQhtr.json"],
)
def test_check_rejects_corrupted_file(
    tmp_path: Path,
    file_name: str,
    capsys: pytest.CaptureFixture[str],
) -> None:
    fixture = _make_fixture(tmp_path)
    assert (
        sut.main(
            [
                "--from-zip",
                str(fixture.zip_path),
                "--out-dir",
                str(fixture.out_dir),
            ],
            pins=fixture.pins,
            cases_path=fixture.cases_path,
        )
        == 0
    )
    (fixture.out_dir / file_name).write_bytes(b"corrupted")

    assert (
        sut.main(
            ["--check", "--out-dir", str(fixture.out_dir)],
            pins=fixture.pins,
        )
        == 1
    )
    error = capsys.readouterr().err
    assert file_name in error
    assert "corrupted" in error


def test_download_rejects_non_https_urls(tmp_path: Path) -> None:
    for url in ("http://example.com/archive.zip", "file:///tmp/archive.zip"):
        with pytest.raises(sut.FixtureError, match="https"):
            sut._download_zip(url, tmp_path / "archive.zip")
    assert not (tmp_path / "archive.zip").exists()


def test_cli_reports_truncated_download_without_creating_cache(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    class IncompleteResponse:
        def __init__(self) -> None:
            self.reads = 0

        def __enter__(self) -> IncompleteResponse:
            return self

        def __exit__(self, exc_type: object, exc_value: object, traceback: object) -> None:
            pass

        def geturl(self) -> str:
            return sut.PINNED_URL

        def read(self, _size: int) -> bytes:
            self.reads += 1
            if self.reads == 1:
                return b"partial archive bytes"
            raise http.client.IncompleteRead(b"")

    monkeypatch.setattr(
        urllib.request,
        "urlopen",
        lambda *_args, **_kwargs: IncompleteResponse(),
    )
    out_dir = tmp_path / "cache"

    assert sut.main(["--out-dir", str(out_dir)]) == 1

    error = capsys.readouterr().err
    assert "failed to download" in error
    assert sut.PINNED_URL in error
    assert not out_dir.exists()


def test_default_out_dir_prefers_env_then_home_cache(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    custom = tmp_path / "custom-cache"
    monkeypatch.setenv("HARES_ETNA_DATA_DIR", str(custom))
    assert sut.default_out_dir() == custom

    home = tmp_path / "home"
    monkeypatch.delenv("HARES_ETNA_DATA_DIR")
    monkeypatch.setenv("HOME", str(home))
    assert sut.default_out_dir() == home / ".cache" / "hares" / "etna"
