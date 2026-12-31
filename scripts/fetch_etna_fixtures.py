#!/usr/bin/env python3
"""Fetch, hash-verify, and derive the ASHRAE 140 Section 13 ETNA fixtures.

The ASHRAE 140-2023 Addendum b Section 13 Analysis Files archive carries
byte-exact measured data and acceptance configuration that this repository
does not redistribute. This script downloads the pinned archive (or reads a
local copy with --from-zip), verifies the archive and member SHA-256 pins,
derives the compact ExampleSoftwareQhtr.json from the archive's
ExampleSoftwareData.json and the tracked tests/fixtures/etna/et_cases.toml,
and writes the three verified files into an untracked cache directory.

Usage:
  python3 scripts/fetch_etna_fixtures.py
  python3 scripts/fetch_etna_fixtures.py --from-zip path/to/Section13_Analysis_Files.zip
  python3 scripts/fetch_etna_fixtures.py --out-dir /path/to/cache
  python3 scripts/fetch_etna_fixtures.py --check

When the default output directory already holds all three verified files,
the default download mode reuses them without touching the network.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import math
import os
import sys
import tempfile
import tomllib
import urllib.parse
import urllib.request
import zipfile
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path

PINNED_URL = "https://data.ashrae.org/standard140/AnalysisFiles/Section13_Analysis_Files.zip"
ARCHIVE_DIRECTORY = "Section13_Analysis_Files"
ARCHIVE_MEMBER_MEASUREMENT_DATA = f"{ARCHIVE_DIRECTORY}/MeasurementData.json"
ARCHIVE_MEMBER_ET_CONFIG = f"{ARCHIVE_DIRECTORY}/ET_config.yaml"
ARCHIVE_MEMBER_EXAMPLE_SOFTWARE_DATA = f"{ARCHIVE_DIRECTORY}/ExampleSoftwareData.json"

OUTPUT_MEASUREMENT_DATA = "MeasurementData.json"
OUTPUT_ET_CONFIG = "ET_config.yaml"
OUTPUT_EXAMPLE_SOFTWARE_QHTR = "ExampleSoftwareQhtr.json"

DOWNLOAD_TIMEOUT_SECONDS = 60.0
MAX_ZIP_BYTES = 64 * 1024 * 1024
MAX_MEMBER_BYTES = 64 * 1024 * 1024
MAX_ARCHIVE_ENTRIES = 16

# The pinned archive's complete member set. Only the three consumed members
# are read; the other entries are allow-listed so the safe-member check
# accepts the pinned archive while still rejecting unexpected entries.
ARCHIVE_MEMBER_ALLOWLIST = frozenset(
    {
        f"{ARCHIVE_DIRECTORY}/ET_AccCrit_processor.py",
        f"{ARCHIVE_DIRECTORY}/ET_analysis.py",
        ARCHIVE_MEMBER_ET_CONFIG,
        ARCHIVE_MEMBER_EXAMPLE_SOFTWARE_DATA,
        ARCHIVE_MEMBER_MEASUREMENT_DATA,
        f"{ARCHIVE_DIRECTORY}/Std140_ET_Results_Tables_template.xlsx",
    }
)
CONSUMED_ARCHIVE_MEMBERS = frozenset(
    {
        ARCHIVE_MEMBER_MEASUREMENT_DATA,
        ARCHIVE_MEMBER_ET_CONFIG,
        ARCHIVE_MEMBER_EXAMPLE_SOFTWARE_DATA,
    }
)

# The Informative Annex B8.4.4 example-program version nomenclature.
PROGRAM_VERSIONS: dict[str, str] = {
    "CSE": "0.926.0",
    "DeST": "2.0 (20220712)",
    "DesignBuilder": "8.0.0.067",
    "ESP-r": "13.3.16",
    "EnergyPlus": "23.1",
    "IES-VE": "2023.5.2.0",
    "TRNSYS": "18.04",
}

CASES_PATH = (
    Path(__file__).resolve().parent.parent
    / "tests"
    / "fixtures"
    / "etna"
    / "et_cases.toml"
)


@dataclass(frozen=True)
class FixturePins:
    """The SHA-256 pins for the archive, source members, and derived output."""

    zip_sha256: str
    measurement_data_sha256: str
    et_config_sha256: str
    example_software_data_sha256: str
    example_software_qhtr_sha256: str


DEFAULT_PINS = FixturePins(
    zip_sha256="970927ec622edf237b715f3c9fd2649d0bd4a7a421c5720900b10addf38fa058",
    measurement_data_sha256="a189ddb514d38ec9ce97dca8d22f9b261a5f621b0d5866e52e85482e7dfa42d0",
    et_config_sha256="eb02e96bd11e610972c8b0802163bcf83373edebd56a5243efa733ddc0523453",
    example_software_data_sha256="6db35b7331d0719b3fbe5778e29bac1fc687c9560d8be917d9f66fba1f823a4f",
    example_software_qhtr_sha256="ae49e0fded88f392d66acfd0c2b64acae940dcc025625faef294f5ca1b0bd6bd",
)


class FixtureError(Exception):
    """A fetch, verification, or extraction failure."""


def default_out_dir() -> Path:
    """HARES_ETNA_DATA_DIR when set, otherwise ~/.cache/hares/etna."""
    configured = os.environ.get("HARES_ETNA_DATA_DIR")
    if configured:
        return Path(configured)
    return Path.home() / ".cache" / "hares" / "etna"


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _sha256_file(path: Path, max_bytes: int) -> str:
    try:
        if path.stat().st_size > max_bytes:
            raise FixtureError(
                f"{path} exceeds the bounded read size of {max_bytes} bytes"
            )
    except OSError as err:
        raise FixtureError(f"cannot stat {path}: {err}") from err
    digest = hashlib.sha256()
    total = 0
    try:
        with path.open("rb") as handle:
            while chunk := handle.read(64 * 1024):
                total += len(chunk)
                if total > max_bytes:
                    raise FixtureError(
                        f"{path} exceeds the bounded read size of {max_bytes} bytes"
                    )
                digest.update(chunk)
    except OSError as err:
        raise FixtureError(f"cannot read {path}: {err}") from err
    return digest.hexdigest()


def _verify_sha256(label: str, data: bytes, expected: str) -> None:
    actual = _sha256_bytes(data)
    if actual != expected:
        raise FixtureError(
            f"{label} SHA-256 mismatch: expected {expected}, got {actual}; "
            "refusing to use unverified ETNA data"
        )


def _verify_file_sha256(path: Path, expected: str, *, label: str, max_bytes: int) -> None:
    actual = _sha256_file(path, max_bytes)
    if actual != expected:
        raise FixtureError(
            f"{label} SHA-256 mismatch for {path}: expected {expected}, "
            f"got {actual}; refusing to use unverified ETNA data"
        )


def _validate_download_url(url: str) -> None:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https" or not parsed.netloc:
        raise FixtureError(f"refusing to download ETNA archive from non-https URL {url!r}")


def _download_zip(url: str, dest: Path, timeout: float = DOWNLOAD_TIMEOUT_SECONDS) -> None:
    """Download the pinned archive to *dest* with a timeout and size cap."""
    _validate_download_url(url)
    request = urllib.request.Request(url, headers={"User-Agent": "hares-etna-fixtures/1"})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            _validate_download_url(response.geturl())
            total = 0
            with dest.open("wb") as handle:
                while chunk := response.read(64 * 1024):
                    total += len(chunk)
                    if total > MAX_ZIP_BYTES:
                        raise FixtureError(
                            f"download of {url} exceeds the bounded read size of "
                            f"{MAX_ZIP_BYTES} bytes"
                        )
                    handle.write(chunk)
    except FixtureError:
        dest.unlink(missing_ok=True)
        raise
    except (OSError, http.client.HTTPException) as err:
        dest.unlink(missing_ok=True)
        raise FixtureError(f"failed to download {url}: {err}") from err


def _object(value: object, context: str) -> dict[str, object]:
    if not isinstance(value, dict):
        raise FixtureError(f"{context}: expected a JSON object")
    result: dict[str, object] = {}
    for key, item in value.items():
        if not isinstance(key, str):
            raise FixtureError(f"{context}: object keys must be strings")
        result[key] = item
    return result


def _array(value: object, context: str) -> list[object]:
    if not isinstance(value, list):
        raise FixtureError(f"{context}: expected an array")
    result: list[object] = []
    for item in value:
        result.append(item)
    return result


def _string(value: object, context: str) -> str:
    if not isinstance(value, str):
        raise FixtureError(f"{context}: expected a string")
    return value


def _positive_int(value: object, context: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        raise FixtureError(f"{context}: expected a positive integer")
    return value


def _finite_number(value: object, context: str) -> int | float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise FixtureError(f"{context}: expected a finite number")
    if not math.isfinite(value):
        raise FixtureError(f"{context}: expected a finite number")
    return value


def _index_label(value: str, context: str) -> str:
    try:
        parsed = datetime.fromisoformat(value)
    except ValueError as err:
        raise FixtureError(f"{context}: invalid ISO timestamp {value!r}") from err
    return parsed.strftime("%Y-%m-%d %H:%M:%S")


def _validate_archive_members(archive: zipfile.ZipFile) -> None:
    """Reject duplicate, unsafe, or non-allow-listed archive members."""
    entries = archive.infolist()
    if not entries:
        raise FixtureError("ETNA archive is empty")
    if len(entries) > MAX_ARCHIVE_ENTRIES:
        raise FixtureError(
            f"ETNA archive has {len(entries)} entries, above the bounded "
            f"allow-list of {MAX_ARCHIVE_ENTRIES}"
        )
    seen: set[str] = set()
    for info in entries:
        name = info.filename
        if name in seen:
            raise FixtureError(f"ETNA archive member {name!r} appears more than once")
        seen.add(name)
        segments = name.split("/")
        if name.endswith("/"):
            segments = segments[:-1]
        if (
            "\\" in name
            or name.startswith("/")
            or not segments
            or any(segment in ("", ".", "..") for segment in segments)
        ):
            raise FixtureError(
                f"ETNA archive member {name!r} is not a safe relative path; "
                "refusing unsafe archive extraction"
            )
        if info.is_dir():
            if name != f"{ARCHIVE_DIRECTORY}/":
                raise FixtureError(
                    f"ETNA archive directory member {name!r} is not in the "
                    "allow-listed archive layout"
                )
            continue
        if name not in ARCHIVE_MEMBER_ALLOWLIST:
            raise FixtureError(
                f"ETNA archive member {name!r} is not in the allow-listed "
                "archive member set"
            )


def _read_member(archive: zipfile.ZipFile, member_name: str, max_bytes: int) -> bytes:
    if member_name not in CONSUMED_ARCHIVE_MEMBERS:
        raise FixtureError(
            f"refusing to read non-allow-listed archive member {member_name!r}"
        )
    try:
        info = archive.getinfo(member_name)
    except KeyError as err:
        raise FixtureError(
            f"ETNA archive is missing required member {member_name!r}"
        ) from err
    if info.is_dir():
        raise FixtureError(f"ETNA archive member {member_name!r} is a directory")
    if info.file_size > max_bytes:
        raise FixtureError(
            f"ETNA archive member {member_name!r} declares {info.file_size} "
            f"bytes, above the bounded read size of {max_bytes} bytes"
        )
    try:
        with archive.open(info) as stream:
            data = stream.read(max_bytes + 1)
    except (zipfile.BadZipFile, OSError) as err:
        raise FixtureError(f"failed to read archive member {member_name!r}: {err}") from err
    if len(data) > max_bytes:
        raise FixtureError(
            f"ETNA archive member {member_name!r} exceeds the bounded read "
            f"size of {max_bytes} bytes"
        )
    return data


def _load_case_contracts(path: Path) -> list[dict[str, object]]:
    try:
        raw = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as err:
        raise FixtureError(f"cannot read case contract file {path}: {err}") from err
    try:
        document = tomllib.loads(raw)
    except tomllib.TOMLDecodeError as err:
        raise FixtureError(f"cannot parse case contract file {path}: {err}") from err
    cases_value = document.get("case")
    if not isinstance(cases_value, list) or not cases_value:
        raise FixtureError(f"{path}: missing non-empty [[case]] array")
    cases: list[dict[str, object]] = []
    for index, item in enumerate(cases_value):
        cases.append(_object(item, f"{path.name} case[{index}]"))
    return cases


def _derive_example_software_qhtr(
    example_data_bytes: bytes,
    cases: list[dict[str, object]],
    *,
    cases_name: str,
    source_sha256: str,
) -> bytes:
    try:
        raw = json.loads(example_data_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise FixtureError(f"cannot parse ExampleSoftwareData.json: {err}") from err
    programs = _object(raw, "ExampleSoftwareData.json")
    unknown_programs = sorted(set(programs) - set(PROGRAM_VERSIONS))
    if unknown_programs:
        raise FixtureError(
            f"ExampleSoftwareData.json carries programs without pinned versions: "
            f"{', '.join(unknown_programs)}"
        )

    cases_out: dict[str, object] = {}
    seen_case_ids: set[str] = set()
    for case_index, case in enumerate(cases):
        context = f"{cases_name} case[{case_index}]"
        case_id = _string(case.get("id"), f"{context} id")
        if not case_id:
            raise FixtureError(f"{context}: id must not be empty")
        if case_id in seen_case_ids:
            raise FixtureError(f"{context}: duplicate case id {case_id!r}")
        seen_case_ids.add(case_id)
        dataset_group = _string(case.get("dataset_group"), f"{context} dataset_group")
        start_label = _index_label(
            _string(
            case.get("best_steady_state_start"),
            f"{context} best_steady_state_start",
        ),
            f"{context} best_steady_state_start",
        )
        end_label = _index_label(
            _string(case.get("best_steady_state_end"), f"{context} best_steady_state_end"),
            f"{context} best_steady_state_end",
        )
        expected_hours = _positive_int(case.get("window_hours"), f"{context} window_hours")

        per_program: dict[str, object] = {}
        window_hours: list[str] | None = None
        for program in sorted(PROGRAM_VERSIONS):
            if program not in programs:
                continue
            sheets = _object(programs[program], f"ExampleSoftwareData.json program {program}")
            if case_id not in sheets:
                continue
            sheet = _object(sheets[case_id], f"{program} case {case_id}")
            columns_raw = _array(sheet.get("columns"), f"{program} case {case_id} columns")
            index_raw = _array(sheet.get("index"), f"{program} case {case_id} index")
            rows = _array(sheet.get("data"), f"{program} case {case_id} data")
            if len(index_raw) != len(rows):
                raise FixtureError(
                    f"{program} case {case_id}: index and data lengths differ "
                    f"({len(index_raw)} vs {len(rows)})"
                )
            columns = [
                _string(column, f"{program} case {case_id} columns[{i}]")
                for i, column in enumerate(columns_raw)
            ]
            try:
                qhtr_column = columns.index("Qhtr")
            except ValueError as err:
                raise FixtureError(
                    f"{program} case {case_id}: missing Qhtr column"
                ) from err

            labels: list[str] = []
            values: list[int | float] = []
            for row_index, (label_value, row_value) in enumerate(
                zip(index_raw, rows, strict=True)
            ):
                label = _string(label_value, f"{program} case {case_id} index[{row_index}]")
                if not (start_label <= label <= end_label):
                    continue
                row = _array(row_value, f"{program} case {case_id} row {row_index}")
                if len(row) != len(columns):
                    raise FixtureError(
                        f"{program} case {case_id} row {row_index}: expected "
                        f"{len(columns)} values, got {len(row)}"
                    )
                value = _finite_number(
                    row[qhtr_column],
                    f"{program} case {case_id} row {row_index} Qhtr",
                )
                labels.append(label)
                values.append(value)
            if len(labels) != expected_hours:
                raise FixtureError(
                    f"{program} case {case_id}: extracted {len(labels)} window "
                    f"hours, contract declares {expected_hours}"
                )
            if window_hours is None:
                window_hours = labels
            elif labels != window_hours:
                raise FixtureError(
                    f"{program} case {case_id}: window hours differ from the "
                    "other programs' sheet index"
                )
            per_program[program] = values

        if window_hours is None:
            raise FixtureError(f"case {case_id} is absent from ExampleSoftwareData.json")
        cases_out[case_id] = {
            "dataset_group": dataset_group,
            "qhtr_wh_per_program": per_program,
            "window_hours": window_hours,
        }

    output = {
        "cases": cases_out,
        "extracted_columns": ["Qhtr"],
        "program_versions": dict(PROGRAM_VERSIONS),
        "source": PINNED_URL,
        "source_sha256": source_sha256,
        "time_convention": "GMT+1, preceding-hour (hour 10:00 = 09:00-10:00)",
        "units": {"Qhtr": "Wh per hour (hour-integrated average)"},
    }
    return (json.dumps(output, indent=1, sort_keys=True) + "\n").encode("utf-8")


def _extract_verified_outputs(
    zip_path: Path,
    cases_path: Path,
    pins: FixturePins,
) -> dict[str, bytes]:
    _verify_file_sha256(
        zip_path,
        pins.zip_sha256,
        label="Section 13 Analysis Files zip",
        max_bytes=MAX_ZIP_BYTES,
    )
    try:
        archive = zipfile.ZipFile(zip_path, "r")
    except (zipfile.BadZipFile, OSError) as err:
        raise FixtureError(f"cannot open ETNA archive {zip_path}: {err}") from err
    with archive:
        _validate_archive_members(archive)
        measurement_data = _read_member(
            archive, ARCHIVE_MEMBER_MEASUREMENT_DATA, MAX_MEMBER_BYTES
        )
        _verify_sha256(
            OUTPUT_MEASUREMENT_DATA,
            measurement_data,
            pins.measurement_data_sha256,
        )
        et_config = _read_member(archive, ARCHIVE_MEMBER_ET_CONFIG, MAX_MEMBER_BYTES)
        _verify_sha256(OUTPUT_ET_CONFIG, et_config, pins.et_config_sha256)
        example_software_data = _read_member(
            archive, ARCHIVE_MEMBER_EXAMPLE_SOFTWARE_DATA, MAX_MEMBER_BYTES
        )
        _verify_sha256(
            "ExampleSoftwareData.json",
            example_software_data,
            pins.example_software_data_sha256,
        )

    cases = _load_case_contracts(cases_path)
    example_software_qhtr = _derive_example_software_qhtr(
        example_software_data,
        cases,
        cases_name=cases_path.name,
        source_sha256=pins.example_software_data_sha256,
    )
    _verify_sha256(
        OUTPUT_EXAMPLE_SOFTWARE_QHTR,
        example_software_qhtr,
        pins.example_software_qhtr_sha256,
    )
    return {
        OUTPUT_MEASUREMENT_DATA: measurement_data,
        OUTPUT_ET_CONFIG: et_config,
        OUTPUT_EXAMPLE_SOFTWARE_QHTR: example_software_qhtr,
    }


def _write_outputs(out_dir: Path, outputs: dict[str, bytes]) -> None:
    try:
        out_dir.mkdir(parents=True, exist_ok=True)
    except OSError as err:
        raise FixtureError(f"cannot create output directory {out_dir}: {err}") from err
    staged: list[tuple[Path, Path]] = []
    try:
        for name, content in outputs.items():
            handle = tempfile.NamedTemporaryFile(
                mode="wb",
                prefix=f".{name}.",
                dir=out_dir,
                delete=False,
            )
            temp_path = Path(handle.name)
            staged.append((temp_path, out_dir / name))
            with handle:
                handle.write(content)
        for temp_path, destination in staged:
            os.replace(temp_path, destination)
    except OSError as err:
        raise FixtureError(f"cannot write ETNA fixtures to {out_dir}: {err}") from err
    finally:
        for temp_path, _ in staged:
            temp_path.unlink(missing_ok=True)


def fetch_etna_fixtures(
    *,
    from_zip: Path | None,
    out_dir: Path,
    cases_path: Path = CASES_PATH,
    pins: FixturePins = DEFAULT_PINS,
) -> None:
    """Fetch or unpack the archive, verify every pin, and write the outputs."""
    if from_zip is not None:
        outputs = _extract_verified_outputs(from_zip, cases_path, pins)
    else:
        try:
            check_etna_fixtures(out_dir=out_dir, pins=pins)
            return
        except FixtureError:
            # Missing or stale cache: fall through to a verified fetch.
            pass
        with tempfile.TemporaryDirectory(prefix="hares-etna-") as temp_dir:
            zip_path = Path(temp_dir) / "Section13_Analysis_Files.zip"
            _download_zip(PINNED_URL, zip_path)
            outputs = _extract_verified_outputs(zip_path, cases_path, pins)
    _write_outputs(out_dir, outputs)


def _expected_outputs(pins: FixturePins) -> dict[str, str]:
    return {
        OUTPUT_MEASUREMENT_DATA: pins.measurement_data_sha256,
        OUTPUT_ET_CONFIG: pins.et_config_sha256,
        OUTPUT_EXAMPLE_SOFTWARE_QHTR: pins.example_software_qhtr_sha256,
    }


def check_etna_fixtures(*, out_dir: Path, pins: FixturePins = DEFAULT_PINS) -> None:
    """Verify the three fetched files in *out_dir* against their pinned hashes."""
    for name, expected in _expected_outputs(pins).items():
        path = out_dir / name
        if not path.is_file():
            raise FixtureError(
                f"missing ETNA fixture {path}; run "
                "`python3 scripts/fetch_etna_fixtures.py` (or set "
                "HARES_ETNA_DATA_DIR to its --out-dir)"
            )
        actual = _sha256_file(path, MAX_MEMBER_BYTES)
        if actual != expected:
            raise FixtureError(
                f"corrupted ETNA fixture {path}: expected SHA-256 {expected}, "
                f"got {actual}; re-run `python3 scripts/fetch_etna_fixtures.py`"
            )


def main(
    argv: Sequence[str] | None = None,
    *,
    pins: FixturePins = DEFAULT_PINS,
    cases_path: Path = CASES_PATH,
) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Fetch and hash-verify the ASHRAE 140-2023 Addendum b Section 13 "
            "ETNA fixtures into an untracked cache directory."
        )
    )
    source_group = parser.add_mutually_exclusive_group()
    source_group.add_argument(
        "--from-zip",
        type=Path,
        default=None,
        help=(
            "Read the pinned Section 13 Analysis Files zip from this local "
            "path instead of downloading it."
        ),
    )
    source_group.add_argument(
        "--check",
        action="store_true",
        help=(
            "Verify the already-fetched files in the output directory and exit "
            "non-zero on missing or corrupted files."
        ),
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=None,
        help=(
            "Directory for the verified fetched files (default: "
            "HARES_ETNA_DATA_DIR or ~/.cache/hares/etna)."
        ),
    )
    args = parser.parse_args(argv)
    out_dir: Path = args.out_dir if args.out_dir is not None else default_out_dir()
    try:
        if args.check:
            check_etna_fixtures(out_dir=out_dir, pins=pins)
            print(f"Verified ETNA fixtures in {out_dir}")
            return 0
        fetch_etna_fixtures(
            from_zip=args.from_zip,
            out_dir=out_dir,
            cases_path=cases_path,
            pins=pins,
        )
        print(f"Fetched and verified ETNA fixtures in {out_dir}")
        return 0
    except FixtureError as err:
        print(f"error: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
