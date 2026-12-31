#!/usr/bin/env python3
"""Emit the NZERTF measured-baseline diagnostics for both physics profiles.

The HARES calibration checkout owns the NIST probe mapping, fixed-EST time
alignment, sensor-clean and anomaly masks, and the verified sub-meter
crosswalk. This adapter adds only the HARES-side harness: it selects each
public physics profile explicitly on the built extension, verifies the
profile actually resolved on every run, invokes the calibration owner's
scoring functions, and writes deterministic JSON matching the declared
envelope's ``nzertf_measured_baseline`` schema.

Usage::

    nzertf_measured_baseline.py [--output PATH]
"""

from __future__ import annotations

import argparse
import hashlib
import importlib
import json
import math
import os
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Final, Literal

from eplus_record import write_text_atomic

ProfileName = Literal["accurate", "fast"]
PROFILES: Final[tuple[ProfileName, ProfileName]] = ("accurate", "fast")
STUDY_YEARS: Final[tuple[int, int]] = (1, 2)
REQUIRED_NIST_FILES: Final[tuple[str, str]] = (
    "All-Subsystems-hour.csv",
    "Metadata-hour.csv",
)
WHOLE_HOME_CHANNELS: Final[tuple[str, ...]] = ("net_elec", "gross_elec")
SUB_METER_CHANNELS: Final[tuple[str, ...]] = (
    "hvac",
    "dhw",
    "base",
    "pv",
    "indoor_temp_c",
)
REPO_ROOT: Final[Path] = Path(__file__).resolve().parent.parent
CALIBRATION_MODULES: Final[tuple[str, ...]] = (
    "calibration.nzertf",
    "calibration.real_homes",
    "calibration.inject",
    "calibration.engine",
)


class AdapterError(Exception):
    """A fail-closed NZERTF measured-baseline adapter error."""


@dataclass(frozen=True, slots=True)
class AdapterPaths:
    """Resolved calibration checkout, cache root, and HARES workspace."""

    calibration_root: Path
    cache_root: Path
    hares_repo: Path

    @property
    def real_homes_cache_dir(self) -> Path:
        return self.cache_root / "real_homes"


@dataclass(frozen=True, slots=True)
class CalibrationOwner:
    """The established calibration owner modules the adapter delegates to."""

    nzertf: Any
    real_homes: Any
    inject: Any
    engine: Any


def resolve_paths(env: Mapping[str, str] | None = None) -> AdapterPaths:
    """Resolve the sibling calibration checkout and cache from the environment."""
    source = os.environ if env is None else env
    calibration = source.get("HARES_CALIBRATION_SYSTEM")
    if not calibration:
        raise AdapterError(
            "HARES_CALIBRATION_SYSTEM is required: set it to the sibling "
            "HARES_CALIBRATION_SYSTEM checkout"
        )
    calibration_root = Path(calibration).expanduser()
    cache_override = source.get("HARES_CACHE_DIR")
    cache_root = (
        Path(cache_override).expanduser() if cache_override else Path.home() / ".cache" / "hares"
    )
    return AdapterPaths(
        calibration_root=calibration_root.resolve(),
        cache_root=cache_root.resolve(),
        hares_repo=REPO_ROOT,
    )


def _missing_error(label: str, missing: list[Path], hint: str) -> AdapterError:
    paths = "\n".join(f"  - {path}" for path in missing)
    return AdapterError(f"{label}; missing path(s):\n{paths}\n{hint}")


def validate_checkout(paths: AdapterPaths) -> None:
    """Fail closed when the calibration checkout or its required modules are absent."""
    required = [
        paths.calibration_root / (name.replace(".", "/") + ".py") for name in CALIBRATION_MODULES
    ]
    required.append(paths.calibration_root / "calibration" / "__init__.py")
    missing = [path for path in required if not path.is_file()]
    if missing:
        raise _missing_error(
            f"NZERTF calibration checkout is unavailable at {paths.calibration_root}",
            missing,
            "Set HARES_CALIBRATION_SYSTEM to the sibling HARES_CALIBRATION_SYSTEM checkout.",
        )


def validate_cache(paths: AdapterPaths, years: tuple[int, ...] = STUDY_YEARS) -> None:
    """Fail closed with every missing required cache path named before any import."""
    required: list[Path] = []
    for year in years:
        base = paths.cache_root / "real_homes" / f"year{year}"
        required.extend(
            [
                base / "All-Subsystems-hour.csv",
                base / "Metadata-hour.csv",
                base / "era5.json",
            ]
        )
    missing = [path for path in required if not path.is_file()]
    if missing:
        raise _missing_error(
            f"NZERTF cache is incomplete under {paths.cache_root}",
            missing,
            "Provision the frozen NZERTF inputs or set HARES_CACHE_DIR.",
        )


def configure_environment(paths: AdapterPaths, env: dict[str, str] | None = None) -> None:
    """Point the calibration package at this HARES workspace before importing it."""
    target = os.environ if env is None else env
    target["HARES_REPO"] = str(paths.hares_repo)


def _module_file(module: object, label: str) -> Path:
    raw = getattr(module, "__file__", None)
    if not isinstance(raw, str) or not raw:
        raise AdapterError(f"{label} has no resolvable file path beneath its declared root")
    return Path(raw).resolve()


def _require_beneath(path: Path, root: Path, label: str) -> Path:
    resolved_root = root.resolve()
    resolved = path.resolve()
    if not resolved.is_relative_to(resolved_root):
        raise AdapterError(
            f"{label} resolves outside its declared root: "
            f"expected beneath {resolved_root}, got {resolved}"
        )
    return resolved


def _validate_calibration_module(module: object, name: str, paths: AdapterPaths) -> Path:
    path = _module_file(module, f"calibration module {name}")
    _require_beneath(path, paths.calibration_root, f"calibration module {name}")
    if not path.is_file():
        raise AdapterError(f"calibration module {name} file is missing: {path}")
    return path


def _load_hares_module() -> Any:
    try:
        return importlib.import_module("hares")
    except ImportError as err:
        raise AdapterError(f"cannot import the HARES Python package: {err}") from err


def validate_engine_confinement(
    paths: AdapterPaths, *, hares_module: Any = None
) -> dict[str, object]:
    """Fail closed unless the engine package and extension resolve beneath this workspace."""
    hares = _load_hares_module() if hares_module is None else hares_module
    package_path = _module_file(hares, "hares package")
    _require_beneath(package_path, paths.hares_repo, "hares package")
    if not package_path.is_file():
        raise AdapterError(f"hares package file is missing: {package_path}")
    extension = getattr(hares, "_hares", None)
    if extension is None:
        raise AdapterError("hares package does not expose its _hares extension module")
    extension_path = _module_file(extension, "hares extension")
    _require_beneath(extension_path, paths.hares_repo, "hares extension")
    if not extension_path.is_file():
        raise AdapterError(f"hares extension file is missing: {extension_path}")
    build_info = getattr(hares, "build_info", None)
    if not callable(build_info):
        raise AdapterError("hares package does not expose build_info()")
    info = build_info()
    identity: dict[str, object] = {}
    for field in ("version", "profile", "rustc"):
        value = getattr(info, field, None)
        if not isinstance(value, str) or not value.strip():
            raise AdapterError(
                f"hares build_info().{field} must be a nonempty string, got {value!r}"
            )
        identity[field] = value
    commit = getattr(info, "commit", None)
    if commit is not None and not isinstance(commit, str):
        raise AdapterError(f"hares build_info().commit must be a string or null, got {commit!r}")
    dirty = getattr(info, "dirty", None)
    if dirty is not None and not isinstance(dirty, bool):
        raise AdapterError(f"hares build_info().dirty must be a boolean or null, got {dirty!r}")
    features = getattr(info, "features", None)
    if not isinstance(features, (list, tuple)) or any(
        not isinstance(feature, str) for feature in features
    ):
        raise AdapterError(
            f"hares build_info().features must be a list of strings, got {features!r}"
        )
    identity.update(
        {
            "commit": commit,
            "dirty": dirty,
            "features": list(features),
            "package_path": str(package_path),
            "extension_path": str(extension_path),
            "extension_sha256": _sha256_file(extension_path),
        }
    )
    return identity


def load_owner(paths: AdapterPaths) -> CalibrationOwner:
    """Validate, configure, and import the established calibration owner modules."""
    validate_checkout(paths)
    configure_environment(paths)
    calibration_root = str(paths.calibration_root)
    if calibration_root not in sys.path:
        sys.path.insert(0, calibration_root)
    modules: dict[str, Any] = {}
    for name in CALIBRATION_MODULES:
        try:
            module = importlib.import_module(name)
        except ImportError as err:
            raise AdapterError(f"cannot import calibration module {name}: {err}") from err
        _validate_calibration_module(module, name, paths)
        modules[name] = module
    return CalibrationOwner(
        nzertf=modules["calibration.nzertf"],
        real_homes=modules["calibration.real_homes"],
        inject=modules["calibration.inject"],
        engine=modules["calibration.engine"],
    )


def _make_profile_runner(owner: CalibrationOwner, profile: ProfileName, grid: object) -> Any:
    """A calibration Runner that selects ``profile`` and asserts it resolved."""

    class ProfileRunner(owner.engine.Runner):
        def __init__(self) -> None:
            super().__init__(grid=grid)
            self._profile = profile

        def build_kwargs(
            self,
            spec: Any,
            selection: Any,
            inputs: Any = None,
            *,
            metadata: bool = True,
        ) -> dict[str, Any]:
            kwargs = super().build_kwargs(spec, selection, inputs, metadata=metadata)
            kwargs["config"].physics_profile = self._profile
            return kwargs

        def _initialize(self, spec: Any, inputs: Any, kw: dict[str, Any]) -> Any:
            dwelling = super()._initialize(spec, inputs, kw)
            resolved = dwelling.resolved_model()
            physics = resolved.get("physics") if isinstance(resolved, dict) else None
            actual = physics.get("profile") if isinstance(physics, dict) else None
            if actual != self._profile:
                raise AdapterError(
                    "resolved physics profile mismatch for "
                    f"label={getattr(spec, 'label', '?')!r}: requested "
                    f"{self._profile!r}, resolved {actual!r}"
                )
            return dwelling

    return ProfileRunner()


def simulate_study_profile(
    owner: CalibrationOwner,
    study: Any,
    profile: ProfileName,
) -> Any:
    """Run one study year under ``profile`` and reduce to calibration channels."""
    real_homes = owner.real_homes
    nzertf = owner.nzertf
    grid = nzertf.NZERTF_GRID
    series = study.series
    days = int(real_homes.study_days(series))
    start = str(real_homes.start_time_of(series))
    home = real_homes.fixture_home(study.year, study.weather_path)
    equipment, setpoint_sources = owner.inject.inspect_home(home)
    injector = owner.inject.Injector(home, equipment=equipment, setpoint_sources=setpoint_sources)
    spec = injector.build(
        {},
        weather=home.weather,
        start_time=start,
        duration_days=float(days),
        label=home.tag,
    )
    runner = _make_profile_runner(owner, profile, grid)
    result = runner.run(spec, owner.engine.VERBOSITY_7, metadata=False)
    return real_homes._channels_from_result(result)


def _require_finite(context: str, value: object) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise AdapterError(f"{context} must be finite numeric, got {value!r}")
    number = float(value)
    if not math.isfinite(number):
        raise AdapterError(f"{context} is non-finite: {value!r}")
    return number


def _finite_nonnegative(context: str, value: object) -> float:
    number = _require_finite(context, value)
    if number < 0.0:
        raise AdapterError(f"{context} must be nonnegative, got {number!r}")
    return number


def _optional_finite(context: str, value: object) -> float | None:
    if value is None:
        return None
    return _require_finite(context, value)


def _optional_nonnegative(context: str, value: object) -> float | None:
    if value is None:
        return None
    return _finite_nonnegative(context, value)


def _optional_count(context: str, value: object) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        raise AdapterError(f"{context} must be a positive integer or null, got {value!r}")
    return value


def _score_field(score: Mapping[str, Any], key: str, context: str) -> object:
    if key not in score:
        raise AdapterError(f"{context} is missing score field {key!r}")
    return score[key]


def channel_diagnostics(score: Mapping[str, Any], context: str) -> dict[str, Any]:
    """Map one calibration score window onto the declared envelope channel schema."""
    return {
        "rmse": _finite_nonnegative(
            f"{context}.rmse", _score_field(score, "rmse_hourly_kw", context)
        ),
        "cvrmse_15min_pct": _optional_nonnegative(
            f"{context}.cvrmse_15min_pct",
            _score_field(score, "cvrmse_15min_pct", context),
        ),
        "nmbe_15min_pct": _optional_finite(
            f"{context}.nmbe_15min_pct",
            _score_field(score, "nmbe_15min_pct", context),
        ),
        "cvrmse_hourly_pct": _optional_nonnegative(
            f"{context}.cvrmse_hourly_pct",
            _score_field(score, "cvrmse_hourly_pct", context),
        ),
        "nmbe_hourly_pct": _optional_finite(
            f"{context}.nmbe_hourly_pct",
            _score_field(score, "nmbe_hourly_pct", context),
        ),
        "cvrmse_daily_energy_pct": _optional_nonnegative(
            f"{context}.cvrmse_daily_energy_pct",
            _score_field(score, "cvrmse_daily_energy_pct", context),
        ),
        "nmbe_daily_energy_pct": _optional_finite(
            f"{context}.nmbe_daily_energy_pct",
            _score_field(score, "nmbe_daily_energy_pct", context),
        ),
        "n_steps": _optional_count(f"{context}.n_steps", _score_field(score, "n_steps", context)),
        "n_days": _optional_count(f"{context}.n_days", _score_field(score, "n_days", context)),
    }


def mask_diagnostics(
    whole_home: Mapping[str, Mapping[str, Any]],
    sub_meters: Mapping[str, Mapping[str, Any]],
    mask_name: str,
    context: str,
) -> dict[str, Any]:
    """Build one mask's envelope record from calibration channel score maps."""
    for group, required, label in (
        (whole_home, WHOLE_HOME_CHANNELS, "whole_home"),
        (sub_meters, SUB_METER_CHANNELS, "sub_meters"),
    ):
        missing = [name for name in required if name not in group]
        if missing:
            raise AdapterError(f"{context}.{mask_name}.{label} is missing channel(s): {missing}")
    whole = {
        name: channel_diagnostics(
            whole_home[name][mask_name], f"{context}.{mask_name}.whole_home.{name}"
        )
        for name in WHOLE_HOME_CHANNELS
    }
    subs = {
        name: channel_diagnostics(
            sub_meters[name][mask_name], f"{context}.{mask_name}.sub_meters.{name}"
        )
        for name in SUB_METER_CHANNELS
    }
    indoor = sub_meters["indoor_temp_c"][mask_name]
    indoor_rmse = _finite_nonnegative(
        f"{context}.{mask_name}.indoor_air_temperature_20_probe_rmse_c",
        _score_field(indoor, "rmse_hourly_kw", f"{context}.{mask_name}.sub_meters.indoor_temp_c"),
    )
    return {
        "indoor_air_temperature_20_probe_rmse_c": indoor_rmse,
        "whole_home": whole,
        "sub_meters": subs,
    }


def profile_baseline(owner: CalibrationOwner, study: Any, profile: ProfileName) -> dict[str, Any]:
    """Score one study year under one profile on both declared masks."""
    real_homes = owner.real_homes
    series = study.series
    grid = owner.nzertf.NZERTF_GRID
    days = int(real_homes.study_days(series))
    simulated = simulate_study_profile(owner, study, profile)
    clean, anomaly_free = real_homes.sensitivity_masks(series, study.weather)
    whole_home = real_homes._channel_scores(
        series,
        {"net_elec": series.net_elec_kw, "gross_elec": series.gross_elec_kw},
        {
            "net_elec": simulated.total_kw,
            "gross_elec": simulated.total_kw - simulated.pv_kw,
        },
        grid,
        days,
        clean,
        anomaly_free,
    )
    sub_meters = real_homes._channel_scores(
        series,
        real_homes._nist_channels(series),
        simulated.sub_meters(),
        grid,
        days,
        clean,
        anomaly_free,
    )
    context = f"year{study.year}.{profile}"
    return {
        "sensor_clean": mask_diagnostics(whole_home, sub_meters, "sensor_clean", context),
        "anomaly_excluded": mask_diagnostics(whole_home, sub_meters, "anomaly_excluded", context),
    }


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verified_nist_hashes(owner: CalibrationOwner, paths: AdapterPaths, year: int) -> dict[str, str]:
    """Verify and hash the two pinned NIST measured CSVs for one study year."""
    nist_paths = owner.nzertf.fetch_nzertf_year(
        year, cache_dir=paths.real_homes_cache_dir, offline=True
    )
    by_name = {
        "All-Subsystems-hour.csv": Path(nist_paths.all_subsystems),
        "Metadata-hour.csv": Path(nist_paths.metadata),
    }
    hashes: dict[str, str] = {}
    for name in REQUIRED_NIST_FILES:
        path = by_name[name]
        if not path.is_file():
            raise _missing_error(
                f"NZERTF year {year} measured file is missing",
                [path],
                "Provision the frozen NIST measured inputs before running the adapter.",
            )
        digest = _sha256_file(path)
        asset = owner.nzertf.NIST_MANIFEST[(year, name)]
        expected = str(asset.sha256)
        if digest != expected:
            raise AdapterError(
                f"NZERTF year {year} {name} SHA-256 mismatch at {path}: "
                f"expected {expected}, got {digest}"
            )
        hashes[name] = digest
    return hashes


def evaluate_year(owner: CalibrationOwner, paths: AdapterPaths, year: int) -> dict[str, Any]:
    """Evaluate both public profiles on one frozen NZERTF study year."""
    nist_files = verified_nist_hashes(owner, paths, year)
    study = owner.real_homes.load_study_year(
        year,
        cache_dir=paths.real_homes_cache_dir,
        mode="hybrid",
        offline=True,
    )
    profiles = {profile: profile_baseline(owner, study, profile) for profile in PROFILES}
    return {
        "study_year": year,
        "nist_files": nist_files,
        "profiles": profiles,
    }


def evaluate_baseline(owner: CalibrationOwner, paths: AdapterPaths) -> dict[str, Any]:
    """Evaluate Year 1 and Year 2 for both profiles in the envelope schema."""
    identity = validate_engine_confinement(paths)
    print(
        "nzertf measured baseline extension build: " + json.dumps(identity, sort_keys=True),
        file=sys.stderr,
    )
    return {"years": [evaluate_year(owner, paths, year) for year in STUDY_YEARS]}


def render_json(payload: Mapping[str, Any]) -> str:
    """Serialise the baseline payload deterministically, refusing non-finite numbers."""
    try:
        text = json.dumps(payload, indent=2, sort_keys=True, allow_nan=False)
    except (TypeError, ValueError) as err:
        raise AdapterError(f"baseline JSON serialisation failed: {err}") from err
    return text + "\n"


def _parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output",
        type=Path,
        default=None,
        help="write the baseline JSON here instead of stdout",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(argv)
    try:
        paths = resolve_paths()
        validate_checkout(paths)
        validate_cache(paths)
        owner = load_owner(paths)
        payload = evaluate_baseline(owner, paths)
        text = render_json(payload)
    except AdapterError as err:
        print(f"nzertf measured baseline failed: {err}", file=sys.stderr)
        return 1
    if args.output is not None:
        write_text_atomic(args.output, text)
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
