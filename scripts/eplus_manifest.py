#!/usr/bin/env python3
"""Fixture manifest schema, strict validation, path resolution and file checks."""

from __future__ import annotations

import hashlib
import math
import os
import re
import tomllib
from collections.abc import Iterable, Mapping
from dataclasses import dataclass
from datetime import datetime, timedelta
from pathlib import Path
from typing import Any, Final

from eplus_weather import StationHeader, WeatherConversionError

__all__ = [
    "MANIFEST_SCHEMA_VERSION",
    "MODES",
    "OUTPUT_MODES",
    "ROOT_ALIASES",
    "WEATHER_PROVENANCES",
    "WEATHER_YEARS",
    "BenchmarkManifest",
    "FileCheck",
    "FileRef",
    "FixtureSpec",
    "ManifestError",
    "WarmupCriteria",
    "check_fixture_files",
    "load_manifest",
    "require_fixture_files",
    "resolve_file_ref",
    "sha256_file",
    "sha256_text",
]

MANIFEST_SCHEMA_VERSION: Final[int] = 1

MODES: Final[tuple[str, ...]] = ("matched_hpxml", "published_idf_replay")
WEATHER_YEARS: Final[tuple[str, ...]] = ("actual", "typical")
OUTPUT_MODES: Final[tuple[str, ...]] = (
    "native_default",
    "minimal_annual",
    "annual_and_timestep",
)
WEATHER_PROVENANCES: Final[tuple[str, ...]] = (
    "reconstructed_amy2018_epw",
    "reconstructed_nzertf_hybrid_epw",
)

ROOT_ALIASES: Final[tuple[str, ...]] = (
    "resstock_cache",
    "real_homes_cache",
    "eplus_timeseries_cache",
    "calibration",
)

_MANIFEST_TOP_KEYS: Final[frozenset[str]] = frozenset({"schema_version", "toolchains", "fixtures"})
_FIXTURE_KEYS: Final[frozenset[str]] = frozenset(
    {
        "id",
        "source",
        "modes",
        "toolchain",
        "files",
        "site",
        "start_time",
        "duration_days",
        "time_res_s",
        "weather_year",
        "warmup",
        "output_mode",
        "weather_provenance",
    }
)
_FILE_REF_KEYS: Final[frozenset[str]] = frozenset({"root", "path", "sha256"})
_FILE_KEYS: Final[frozenset[str]] = frozenset(
    {"hpxml", "schedule", "weather", "idf", "osm", "published_truth"}
)
_SITE_KEYS: Final[frozenset[str]] = frozenset(
    {
        "name",
        "state_province",
        "country",
        "source",
        "wmo",
        "latitude_deg",
        "longitude_deg",
        "utc_offset_h",
        "elevation_m",
    }
)
_WARMUP_KEYS: Final[frozenset[str]] = frozenset(
    {"loads_tolerance", "temperature_tolerance_c", "min_days", "max_days"}
)
_TOOLCHAIN_KEYS: Final[frozenset[str]] = frozenset(
    {"energyplus_version", "openstudio_version", "openstudio_hpxml_version"}
)
_REQUIRED_FILES: Final[tuple[str, ...]] = ("hpxml", "schedule", "weather")
_SHA256_RE: Final[re.Pattern[str]] = re.compile(r"^[0-9a-f]{64}$")


class ManifestError(ValueError):
    """The fixture manifest is invalid or a required fixture file failed."""


def _require_mapping(value: object, where: str) -> Mapping[str, Any]:
    if not isinstance(value, dict):
        raise ManifestError(f"{where} must be a table, got {type(value).__name__}")
    return value


def _require_keys(
    mapping: Mapping[str, Any],
    *,
    required: Iterable[str],
    allowed: Iterable[str],
    where: str,
) -> None:
    required_set = set(required)
    allowed_set = set(allowed)
    missing = sorted(required_set - set(mapping))
    unknown = sorted(set(mapping) - allowed_set)
    if missing:
        raise ManifestError(f"{where} is missing required key(s): {', '.join(missing)}")
    if unknown:
        raise ManifestError(f"{where} has unknown key(s): {', '.join(unknown)}")


def _require_str(value: object, where: str, *, nonempty: bool = True) -> str:
    if not isinstance(value, str):
        raise ManifestError(f"{where} must be a string, got {type(value).__name__}")
    if nonempty and not value.strip():
        raise ManifestError(f"{where} must not be empty")
    return value


def _require_int(value: object, where: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ManifestError(f"{where} must be an integer, got {type(value).__name__}")
    return value


def _require_float(value: object, where: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ManifestError(f"{where} must be a number, got {type(value).__name__}")
    number = float(value)
    if not math.isfinite(number):
        raise ManifestError(f"{where} must be finite, got {value!r}")
    return number


def _require_bool(value: object, where: str) -> bool:
    if not isinstance(value, bool):
        raise ManifestError(f"{where} must be a boolean, got {type(value).__name__}")
    return value


def _require_string_list(value: object, where: str) -> tuple[str, ...]:
    if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
        raise ManifestError(f"{where} must be a list of strings")
    return tuple(value)


@dataclass(frozen=True, slots=True)
class FileRef:
    """A fixture file reference, explicit or relative to a cache root alias."""

    path: str
    sha256: str
    root: str | None = None

    def __post_init__(self) -> None:
        if not _SHA256_RE.fullmatch(self.sha256):
            raise ManifestError(f"file {self.path!r} sha256 must be 64 lowercase hex characters")
        if not self.path.strip():
            raise ManifestError("file path must not be empty")
        if self.root is not None:
            if self.root not in ROOT_ALIASES:
                raise ManifestError(
                    f"file {self.path!r} uses unknown root alias {self.root!r}; "
                    f"expected one of {', '.join(ROOT_ALIASES)}"
                )
            relative = Path(self.path)
            if relative.is_absolute() or ".." in relative.parts:
                raise ManifestError(
                    f"file {self.path!r} with root {self.root!r} must be a relative path "
                    "inside that root"
                )
        elif not Path(self.path).is_absolute():
            raise ManifestError(f"file {self.path!r} has no root alias and is not an absolute path")

    @classmethod
    def from_dict(cls, data: Mapping[str, Any], where: str) -> FileRef:
        _require_keys(data, required=("path", "sha256"), allowed=_FILE_REF_KEYS, where=where)
        root = data.get("root")
        if root is not None:
            root = _require_str(root, f"{where}.root")
        return cls(
            path=_require_str(data["path"], f"{where}.path"),
            sha256=_require_str(data["sha256"], f"{where}.sha256"),
            root=root,
        )


@dataclass(frozen=True, slots=True)
class WarmupCriteria:
    """The warm-up controls required to match between both engines."""

    loads_tolerance: float
    temperature_tolerance_c: float
    min_days: int
    max_days: int

    def to_dict(self) -> dict[str, object]:
        return {
            "loads_tolerance": self.loads_tolerance,
            "temperature_tolerance_c": self.temperature_tolerance_c,
            "min_days": self.min_days,
            "max_days": self.max_days,
        }


@dataclass(frozen=True, slots=True)
class FixtureSpec:
    """One fixture entry of ``benchmarks/eplus/fixtures.toml``."""

    id: str
    source: str
    modes: tuple[str, ...]
    toolchain_name: str
    toolchain_versions: Mapping[str, str]
    files: Mapping[str, FileRef]
    site: StationHeader
    start_time: str
    duration_days: int
    time_res_s: int
    weather_year: str
    warmup: WarmupCriteria
    output_mode: str
    weather_provenance: str


@dataclass(frozen=True, slots=True)
class BenchmarkManifest:
    """The parsed fixture manifest."""

    schema_version: int
    toolchains: Mapping[str, Mapping[str, str]]
    fixtures: tuple[FixtureSpec, ...]

    def fixture(self, fixture_id: str) -> FixtureSpec:
        for fixture in self.fixtures:
            if fixture.id == fixture_id:
                return fixture
        known = ", ".join(fixture.id for fixture in self.fixtures)
        raise ManifestError(f"unknown fixture {fixture_id!r}; available: {known}")


def _parse_warmup(data: Mapping[str, Any], where: str) -> WarmupCriteria:
    _require_keys(data, required=_WARMUP_KEYS, allowed=_WARMUP_KEYS, where=where)
    loads = _require_float(data["loads_tolerance"], f"{where}.loads_tolerance")
    temperature = _require_float(
        data["temperature_tolerance_c"], f"{where}.temperature_tolerance_c"
    )
    min_days = _require_int(data["min_days"], f"{where}.min_days")
    max_days = _require_int(data["max_days"], f"{where}.max_days")
    if not (0.0 < loads <= 1.0):
        raise ManifestError(f"{where}.loads_tolerance must be in (0, 1], got {loads}")
    if not (0.0 < temperature <= 10.0):
        raise ManifestError(
            f"{where}.temperature_tolerance_c must be in (0, 10] C, got {temperature}"
        )
    if min_days < 1:
        raise ManifestError(f"{where}.min_days must be >= 1, got {min_days}")
    if max_days < min_days:
        raise ManifestError(f"{where}.max_days ({max_days}) must be >= min_days ({min_days})")
    return WarmupCriteria(
        loads_tolerance=loads,
        temperature_tolerance_c=temperature,
        min_days=min_days,
        max_days=max_days,
    )


def _parse_site(data: Mapping[str, Any], where: str) -> StationHeader:
    _require_keys(data, required=_SITE_KEYS, allowed=_SITE_KEYS, where=where)
    try:
        return StationHeader(
            name=_require_str(data["name"], f"{where}.name"),
            state_province=_require_str(data["state_province"], f"{where}.state_province"),
            country=_require_str(data["country"], f"{where}.country"),
            source=_require_str(data["source"], f"{where}.source"),
            wmo=_require_str(data["wmo"], f"{where}.wmo", nonempty=False),
            latitude_deg=_require_float(data["latitude_deg"], f"{where}.latitude_deg"),
            longitude_deg=_require_float(data["longitude_deg"], f"{where}.longitude_deg"),
            utc_offset_h=_require_float(data["utc_offset_h"], f"{where}.utc_offset_h"),
            elevation_m=_require_float(data["elevation_m"], f"{where}.elevation_m"),
        )
    except WeatherConversionError as error:
        raise ManifestError(f"{where}: {error}") from error


def _parse_file_ref(data: object, where: str) -> FileRef:
    mapping = _require_mapping(data, where)
    return FileRef.from_dict(mapping, where)


def load_manifest(path: Path) -> BenchmarkManifest:
    """Load and strictly validate a fixture manifest TOML file."""
    try:
        raw = tomllib.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as error:
        raise ManifestError(f"cannot read fixture manifest {path}: {error}") from error
    top = _require_mapping(raw, str(path))
    _require_keys(top, required=_MANIFEST_TOP_KEYS, allowed=_MANIFEST_TOP_KEYS, where=str(path))
    schema_version = _require_int(top["schema_version"], "schema_version")
    if schema_version != MANIFEST_SCHEMA_VERSION:
        raise ManifestError(
            f"unsupported manifest schema_version {schema_version}; "
            f"expected {MANIFEST_SCHEMA_VERSION}"
        )

    toolchains_raw = _require_mapping(top["toolchains"], "toolchains")
    toolchains: dict[str, dict[str, str]] = {}
    for name, value in toolchains_raw.items():
        where = f"toolchains.{name}"
        entry = _require_mapping(value, where)
        _require_keys(entry, required=_TOOLCHAIN_KEYS, allowed=_TOOLCHAIN_KEYS, where=where)
        toolchains[name] = {
            key: _require_str(entry[key], f"{where}.{key}") for key in _TOOLCHAIN_KEYS
        }

    fixtures_raw = top["fixtures"]
    if not isinstance(fixtures_raw, list) or not fixtures_raw:
        raise ManifestError("fixtures must be a non-empty array of tables")
    fixtures: list[FixtureSpec] = []
    seen_ids: set[str] = set()
    for index, value in enumerate(fixtures_raw):
        where = f"fixtures[{index}]"
        entry = _require_mapping(value, where)
        _require_keys(entry, required=_FIXTURE_KEYS, allowed=_FIXTURE_KEYS, where=where)
        fixture_id = _require_str(entry["id"], f"{where}.id")
        if fixture_id in seen_ids:
            raise ManifestError(f"duplicate fixture id {fixture_id!r}")
        seen_ids.add(fixture_id)
        where = f"fixture {fixture_id!r}"
        source = _require_str(entry["source"], f"{where}.source")
        modes = _require_string_list(entry["modes"], f"{where}.modes")
        if not modes:
            raise ManifestError(f"{where}.modes must not be empty")
        unknown_modes = [mode for mode in modes if mode not in MODES]
        if unknown_modes:
            raise ManifestError(
                f"{where}.modes contains unknown mode(s): {', '.join(unknown_modes)}"
            )
        if len(set(modes)) != len(modes):
            raise ManifestError(f"{where}.modes must not repeat a mode")
        toolchain_name = _require_str(entry["toolchain"], f"{where}.toolchain")
        if toolchain_name not in toolchains:
            raise ManifestError(
                f"{where}.toolchain references unknown toolchain {toolchain_name!r}"
            )
        files_raw = _require_mapping(entry["files"], f"{where}.files")
        _require_keys(
            files_raw, required=_REQUIRED_FILES, allowed=_FILE_KEYS, where=f"{where}.files"
        )
        files = {
            key: _parse_file_ref(value, f"{where}.files.{key}") for key, value in files_raw.items()
        }
        if "published_idf_replay" in modes:
            for required in ("idf", "published_truth"):
                if required not in files:
                    raise ManifestError(
                        f"{where} supports published_idf_replay but has no {required} file"
                    )
        site = _parse_site(_require_mapping(entry["site"], f"{where}.site"), f"{where}.site")
        start_time = _require_str(entry["start_time"], f"{where}.start_time")
        try:
            parsed_start = datetime.fromisoformat(start_time)
        except ValueError as error:
            raise ManifestError(f"{where}.start_time is not ISO-8601: {error}") from error
        if parsed_start.tzinfo is None:
            raise ManifestError(f"{where}.start_time must include a UTC offset, got {start_time!r}")
        if (
            parsed_start.hour,
            parsed_start.minute,
            parsed_start.second,
            parsed_start.microsecond,
        ) != (0, 0, 0, 0):
            raise ManifestError(
                f"{where}.start_time must be local midnight, got {start_time!r}"
            )
        expected_offset = timedelta(hours=site.utc_offset_h)
        if parsed_start.utcoffset() != expected_offset:
            raise ManifestError(
                f"{where}.start_time UTC offset {parsed_start.utcoffset()} does not match "
                f"site.utc_offset_h {site.utc_offset_h} ({expected_offset})"
            )
        duration_days = _require_int(entry["duration_days"], f"{where}.duration_days")
        if duration_days < 1:
            raise ManifestError(f"{where}.duration_days must be >= 1, got {duration_days}")
        time_res_s = _require_int(entry["time_res_s"], f"{where}.time_res_s")
        if not (
            60 <= time_res_s <= 3600
            and time_res_s % 60 == 0
            and 3600 % time_res_s == 0
        ):
            raise ManifestError(
                f"{where}.time_res_s must be between 60 and 3600, a whole number of "
                f"minutes, and divide 3600 evenly, got {time_res_s}"
            )
        weather_year = _require_str(entry["weather_year"], f"{where}.weather_year")
        if weather_year not in WEATHER_YEARS:
            raise ManifestError(
                f"{where}.weather_year must be one of {', '.join(WEATHER_YEARS)}, "
                f"got {weather_year!r}"
            )
        warmup = _parse_warmup(
            _require_mapping(entry["warmup"], f"{where}.warmup"), f"{where}.warmup"
        )
        output_mode = _require_str(entry["output_mode"], f"{where}.output_mode")
        if output_mode not in OUTPUT_MODES:
            raise ManifestError(
                f"{where}.output_mode must be one of {', '.join(OUTPUT_MODES)}, got {output_mode!r}"
            )
        weather_provenance = _require_str(
            entry["weather_provenance"], f"{where}.weather_provenance"
        )
        if weather_provenance not in WEATHER_PROVENANCES:
            raise ManifestError(
                f"{where}.weather_provenance must be one of "
                f"{', '.join(WEATHER_PROVENANCES)}, got {weather_provenance!r}"
            )
        fixtures.append(
            FixtureSpec(
                id=fixture_id,
                source=source,
                modes=modes,
                toolchain_name=toolchain_name,
                toolchain_versions=toolchains[toolchain_name],
                files=files,
                site=site,
                start_time=start_time,
                duration_days=duration_days,
                time_res_s=time_res_s,
                weather_year=weather_year,
                warmup=warmup,
                output_mode=output_mode,
                weather_provenance=weather_provenance,
            )
        )
    return BenchmarkManifest(
        schema_version=schema_version,
        toolchains={name: dict(values) for name, values in toolchains.items()},
        fixtures=tuple(fixtures),
    )


def _cache_base(env: Mapping[str, str]) -> Path:
    xdg = env.get("XDG_CACHE_HOME")
    if xdg:
        return Path(xdg)
    home = env.get("HOME")
    if home:
        return Path(home) / ".cache"
    return Path.home() / ".cache"


def _root_path(root: str, env: Mapping[str, str]) -> Path:
    if root == "calibration":
        value = env.get("HARES_CALIBRATION_SYSTEM")
        if not value:
            raise ManifestError(
                "root 'calibration' requires HARES_CALIBRATION_SYSTEM to name the "
                "calibration checkout"
            )
        return Path(value)
    base = _cache_base(env) / "hares"
    return {
        "resstock_cache": base / "resstock",
        "real_homes_cache": base / "real_homes",
        "eplus_timeseries_cache": base / "eplus_timeseries",
    }[root]


def resolve_file_ref(ref: FileRef, env: Mapping[str, str] | None = None) -> Path:
    """Resolve a manifest file reference to a concrete path."""
    environment = os.environ if env is None else env
    if ref.root is None:
        return Path(ref.path)
    root_path = _root_path(ref.root, environment).resolve()
    candidate = (root_path / ref.path).resolve()
    if not candidate.is_relative_to(root_path):
        raise ManifestError(
            f"file {ref.path!r} resolves outside root {ref.root!r} ({root_path}): {candidate}"
        )
    return candidate


def sha256_file(path: Path) -> str:
    """Compute a file's SHA-256 hex digest without loading it into memory."""
    digest = hashlib.sha256()
    try:
        with path.open("rb") as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest.update(chunk)
    except OSError as error:
        raise ManifestError(f"cannot read {path} for hashing: {error}") from error
    return digest.hexdigest()


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


@dataclass(frozen=True, slots=True)
class FileCheck:
    """The availability and hash status of one fixture file."""

    key: str
    path: Path | None
    expected_sha256: str
    exists: bool
    actual_sha256: str | None
    error: str | None

    @property
    def ok(self) -> bool:
        return self.error is None


def check_fixture_files(
    fixture: FixtureSpec,
    *,
    verify_hashes: bool = True,
    env: Mapping[str, str] | None = None,
    keys: Iterable[str] | None = None,
) -> tuple[FileCheck, ...]:
    """Inspect referenced files without raising on a missing artifact."""
    checks: list[FileCheck] = []
    selected_keys = fixture.files.keys() if keys is None else keys
    for key in selected_keys:
        ref = fixture.files[key]
        try:
            path = resolve_file_ref(ref, env)
        except ManifestError as error:
            checks.append(
                FileCheck(
                    key=key,
                    path=None,
                    expected_sha256=ref.sha256,
                    exists=False,
                    actual_sha256=None,
                    error=str(error),
                )
            )
            continue
        if not path.is_file():
            checks.append(
                FileCheck(
                    key=key,
                    path=path,
                    expected_sha256=ref.sha256,
                    exists=False,
                    actual_sha256=None,
                    error=f"missing file: {path}",
                )
            )
            continue
        if not verify_hashes:
            checks.append(
                FileCheck(
                    key=key,
                    path=path,
                    expected_sha256=ref.sha256,
                    exists=True,
                    actual_sha256=None,
                    error=None,
                )
            )
            continue
        try:
            actual = sha256_file(path)
        except ManifestError as error:
            checks.append(
                FileCheck(
                    key=key,
                    path=path,
                    expected_sha256=ref.sha256,
                    exists=True,
                    actual_sha256=None,
                    error=str(error),
                )
            )
            continue
        error = None
        if actual != ref.sha256:
            error = f"sha256 mismatch for {path}: expected {ref.sha256}, got {actual}"
        checks.append(
            FileCheck(
                key=key,
                path=path,
                expected_sha256=ref.sha256,
                exists=True,
                actual_sha256=actual,
                error=error,
            )
        )
    return tuple(checks)


def require_fixture_files(
    fixture: FixtureSpec,
    env: Mapping[str, str] | None = None,
    *,
    keys: Iterable[str] | None = None,
) -> dict[str, Path]:
    """Resolve and verify selected fixture files, failing closed with all failures."""
    checks = check_fixture_files(fixture, verify_hashes=True, env=env, keys=keys)
    failures = [f"{check.key}: {check.error}" for check in checks if not check.ok]
    if failures:
        raise ManifestError(
            f"fixture {fixture.id!r} input checks failed:\n  " + "\n  ".join(failures)
        )
    return {check.key: check.path for check in checks if check.path is not None}
