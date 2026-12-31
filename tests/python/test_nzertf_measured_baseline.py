"""Behavioural tests for scripts/nzertf_measured_baseline.py.

The calibration checkout and the built HARES extension are the external
boundaries, and every test here doubles them: profile selection and
resolved-profile rejection, missing checkout/cache failures, non-finite
rejection, NIST digest verification, deterministic JSON output, and exact
conformance with the declared envelope schema are covered without importing
the calibration package, touching host caches, or running a simulation.
"""

from __future__ import annotations

import hashlib
import json
import math
import os
import sys
from collections.abc import Mapping
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import numpy as np
import pytest

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SCRIPTS_DIR = _REPO_ROOT / "scripts"
sys.path.insert(0, str(_SCRIPTS_DIR))
import nzertf_measured_baseline as _sut  # noqa: E402

sys.path.pop(0)

_TOP_KEYS = {"years"}
_YEAR_KEYS = {"study_year", "nist_files", "profiles"}
_PROFILE_KEYS = {"sensor_clean", "anomaly_excluded"}
_MASK_KEYS = {
    "indoor_air_temperature_20_probe_rmse_c",
    "whole_home",
    "sub_meters",
}
_CHANNEL_KEYS = {
    "rmse",
    "cvrmse_15min_pct",
    "nmbe_15min_pct",
    "cvrmse_hourly_pct",
    "nmbe_hourly_pct",
    "cvrmse_daily_energy_pct",
    "nmbe_daily_energy_pct",
    "n_steps",
    "n_days",
}


def _score(rmse: float = 0.25) -> dict[str, Any]:
    return {
        "rmse_15min_kw": rmse,
        "rmse_hourly_kw": rmse,
        "cvrmse_15min_pct": 4.0,
        "nmbe_15min_pct": -1.25,
        "cvrmse_hourly_pct": 3.0,
        "nmbe_hourly_pct": -0.75,
        "cvrmse_daily_energy_pct": 2.5,
        "nmbe_daily_energy_pct": 0.5,
        "n_steps": 24,
        "n_days": 1,
    }


def _mask_scores(rmse_offset: float = 0.0) -> tuple[dict[str, Any], dict[str, Any]]:
    whole = {
        name: {
            "sensor_clean": _score(0.1 + rmse_offset + index),
            "anomaly_excluded": _score(0.2 + rmse_offset + index),
        }
        for index, name in enumerate(_sut.WHOLE_HOME_CHANNELS)
    }
    subs = {
        name: {
            "sensor_clean": _score(0.3 + rmse_offset + index),
            "anomaly_excluded": _score(0.4 + rmse_offset + index),
        }
        for index, name in enumerate(_sut.SUB_METER_CHANNELS)
    }
    return whole, subs


def _write_nist_files(cache_root: Path, year: int) -> dict[str, Path]:
    base = cache_root / "real_homes" / f"year{year}"
    base.mkdir(parents=True, exist_ok=True)
    paths = {
        "All-Subsystems-hour.csv": base / "All-Subsystems-hour.csv",
        "Metadata-hour.csv": base / "Metadata-hour.csv",
    }
    for name, path in paths.items():
        path.write_text(f"year={year},file={name}\n", encoding="utf-8")
    (base / "era5.json").write_text("{}\n", encoding="utf-8")
    return paths


def _fake_owner(
    tmp_path: Path,
    *,
    resolved_profile: str | None = None,
    tamper_manifest: bool = False,
) -> tuple[
    _sut.CalibrationOwner,
    _sut.AdapterPaths,
    dict[int, dict[str, Path]],
    dict[str, Any],
]:
    cache_root = tmp_path / "cache"
    paths = _sut.AdapterPaths(
        calibration_root=tmp_path / "calibration",
        cache_root=cache_root,
        hares_repo=tmp_path / "hares",
    )
    nist_paths = {year: _write_nist_files(cache_root, year) for year in _sut.STUDY_YEARS}
    manifest: dict[tuple[int, str], Any] = {}
    for year, files in nist_paths.items():
        for name, path in files.items():
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            if tamper_manifest:
                digest = "0" * 64
            manifest[(year, name)] = SimpleNamespace(sha256=digest)

    clean_mask = [True, False]
    anomaly_mask = [False, True]
    state: dict[str, Any] = {
        "resolved_profile": resolved_profile,
        "runs": [],
        "studies": [],
        "channel_scores": [],
        "clean_mask": clean_mask,
        "anomaly_mask": anomaly_mask,
    }

    class FakeConfig:
        physics_profile = "unset"

    class FakeDwelling:
        def __init__(self, profile: str | None) -> None:
            self._profile = profile

        def resolved_model(self) -> dict[str, Any]:
            return {"physics": {"profile": self._profile}}

    class FakeRunner:
        def __init__(self, *, grid: Any) -> None:
            self.grid = grid

        def build_kwargs(
            self,
            spec: Any,
            selection: Any,
            inputs: Any = None,
            *,
            metadata: bool = True,
        ) -> dict[str, Any]:
            return {
                "config": FakeConfig(),
                "spec": spec,
                "selection": selection,
                "inputs": inputs,
                "metadata": metadata,
            }

        def _initialize(self, spec: Any, inputs: Any, kw: dict[str, Any]) -> Any:
            return FakeDwelling(
                state["resolved_profile"]
                if state["resolved_profile"] is not None
                else kw["config"].physics_profile
            )

        def run(self, spec: Any, selection: Any, *, metadata: bool = True) -> Any:
            kw = self.build_kwargs(spec, selection, None, metadata=metadata)
            dwelling = self._initialize(spec, None, kw)
            state["runs"].append(
                {
                    "spec": spec,
                    "selection": selection,
                    "metadata": metadata,
                    "physics_profile": kw["config"].physics_profile,
                    "resolved": dwelling._profile,
                    "grid": self.grid,
                }
            )
            profile_name = kw["config"].physics_profile
            base = 10.0 if profile_name == "accurate" else 20.0
            sub_meters = {
                name: [base + index] for index, name in enumerate(_sut.SUB_METER_CHANNELS)
            }
            return SimpleNamespace(
                config=kw["config"],
                channels=SimpleNamespace(
                    profile=profile_name,
                    total_kw=np.array([base]),
                    pv_kw=np.array([base / 2.0]),
                    sub_meters=lambda mapping=sub_meters: dict(mapping),
                ),
            )

    class FakeInjector:
        def __init__(
            self,
            home: Any,
            *,
            equipment: Any = None,
            setpoint_sources: Any = None,
        ) -> None:
            self.home = home
            self.equipment = equipment
            self.setpoint_sources = setpoint_sources

        def build(
            self,
            values: dict[str, float],
            *,
            weather: Any = None,
            start_time: str = "2018-01-01T00:00:00",
            duration_days: float = 365.0,
            label: str = "",
        ) -> Any:
            return SimpleNamespace(
                values=values,
                weather=weather,
                start_time=start_time,
                duration_days=duration_days,
                label=label,
            )

    def _array_payload(value: Any) -> Any:
        if isinstance(value, Mapping):
            return {str(key): _array_payload(item) for key, item in value.items()}
        if isinstance(value, np.ndarray):
            return value.tolist()
        if isinstance(value, (list, tuple)):
            return [item.item() if isinstance(item, np.generic) else item for item in value]
        return value

    def fake_channel_scores(
        series: Any,
        truth: dict[str, Any],
        simulated: Any,
        grid: Any,
        n_days: int,
        clean: Any,
        anomaly: Any,
    ) -> dict[str, Any]:
        state["channel_scores"].append(
            {
                "series_year": series.year,
                "truth_keys": list(truth),
                "truth": _array_payload(truth),
                "simulated_keys": (list(simulated) if isinstance(simulated, Mapping) else None),
                "simulated": _array_payload(simulated),
                "grid": grid,
                "n_days": n_days,
                "clean": _array_payload(clean),
                "anomaly": _array_payload(anomaly),
            }
        )
        offset = 0.0 if series.year == 1 else 10.0
        return {
            name: {
                "sensor_clean": _score(offset + index),
                "anomaly_excluded": _score(offset + index + 0.5),
            }
            for index, name in enumerate(truth)
        }

    def fake_load_study_year(
        year: int,
        *,
        cache_dir: Path | None = None,
        mode: str = "hybrid",
        offline: bool = True,
    ) -> Any:
        state["studies"].append(
            {
                "year": year,
                "cache_dir": cache_dir,
                "mode": mode,
                "offline": offline,
            }
        )
        return SimpleNamespace(
            year=year,
            series=SimpleNamespace(
                year=year,
                net_elec_kw=[1.0],
                gross_elec_kw=[2.0],
                days=1,
                start="2001-01-01T00:00:00-05:00",
            ),
            weather=SimpleNamespace(),
            weather_path=cache_root / "real_homes" / f"year{year}" / "weather.csv",
        )

    owner = _sut.CalibrationOwner(
        nzertf=SimpleNamespace(
            NZERTF_GRID="grid",
            NIST_MANIFEST=manifest,
            fetch_nzertf_year=lambda year, *, cache_dir, offline: SimpleNamespace(
                all_subsystems=nist_paths[year]["All-Subsystems-hour.csv"],
                metadata=nist_paths[year]["Metadata-hour.csv"],
            ),
        ),
        real_homes=SimpleNamespace(
            load_study_year=fake_load_study_year,
            study_days=lambda series: series.days,
            start_time_of=lambda series: series.start,
            fixture_home=lambda year, weather_path: SimpleNamespace(
                weather=weather_path, tag=f"nzertf-y{year}"
            ),
            sensitivity_masks=lambda series, weather: (
                list(clean_mask),
                list(anomaly_mask),
            ),
            _nist_channels=lambda series: {
                "hvac": [1.0],
                "dhw": [2.0],
                "base": [3.0],
                "pv": [4.0],
                "indoor_temp_c": [5.0],
            },
            _channel_scores=fake_channel_scores,
            _channels_from_result=lambda result: result.channels,
        ),
        inject=SimpleNamespace(
            inspect_home=lambda home: (("Equipment",), {"heating": None}),
            Injector=FakeInjector,
        ),
        engine=SimpleNamespace(Runner=FakeRunner, VERBOSITY_7="verbosity-7"),
    )
    return owner, paths, nist_paths, state


def test_resolve_paths_honors_environment_and_workspace() -> None:
    paths = _sut.resolve_paths(
        {
            "HARES_CALIBRATION_SYSTEM": "/tmp/custom-calibration",
            "HARES_CACHE_DIR": "/tmp/custom-cache",
        }
    )

    assert paths.calibration_root == Path("/tmp/custom-calibration").resolve()
    assert paths.cache_root == Path("/tmp/custom-cache").resolve()
    assert paths.hares_repo == _REPO_ROOT


def test_resolve_paths_requires_calibration_environment() -> None:
    with pytest.raises(_sut.AdapterError, match="HARES_CALIBRATION_SYSTEM"):
        _sut.resolve_paths({"HARES_CACHE_DIR": "/tmp/custom-cache"})


def _fake_hares_module(
    paths: _sut.AdapterPaths,
    *,
    package_path: Path | None = None,
    extension_path: Path | None = None,
) -> SimpleNamespace:
    package = package_path or paths.hares_repo / "python/hares/__init__.py"
    extension = extension_path or paths.hares_repo / "python/hares/_hares.abi3.so"
    for path in (package, extension):
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.exists():
            path.write_text("fake extension\n", encoding="utf-8")
    build = SimpleNamespace(
        version="0.1.0",
        commit="abc123",
        dirty=True,
        profile="release",
        features=["profiling"],
        rustc="rustc fake",
    )
    return SimpleNamespace(
        __file__=str(package),
        _hares=SimpleNamespace(__file__=str(extension)),
        build_info=lambda: build,
    )


def test_validate_engine_confinement_rejects_package_and_extension_outside_workspace(
    tmp_path: Path,
) -> None:
    paths = _sut.AdapterPaths(
        calibration_root=tmp_path / "calibration",
        cache_root=tmp_path / "cache",
        hares_repo=tmp_path / "workspace",
    )
    outside = tmp_path / "elsewhere"
    package_outside = _fake_hares_module(
        paths,
        package_path=outside / "hares/__init__.py",
    )
    with pytest.raises(_sut.AdapterError) as excinfo:
        _sut.validate_engine_confinement(paths, hares_module=package_outside)
    message = str(excinfo.value)
    assert "expected beneath" in message
    assert str((tmp_path / "workspace").resolve()) in message
    assert str((outside / "hares/__init__.py").resolve()) in message

    extension_outside = _fake_hares_module(
        paths,
        extension_path=outside / "hares/_hares.abi3.so",
    )
    with pytest.raises(_sut.AdapterError) as excinfo:
        _sut.validate_engine_confinement(paths, hares_module=extension_outside)
    message = str(excinfo.value)
    assert "hares extension" in message
    assert str((tmp_path / "workspace").resolve()) in message
    assert str((outside / "hares/_hares.abi3.so").resolve()) in message

    inside = _fake_hares_module(paths)
    identity = _sut.validate_engine_confinement(paths, hares_module=inside)
    assert identity["commit"] == "abc123"
    assert identity["profile"] == "release"
    assert (
        identity["extension_sha256"]
        == hashlib.sha256(
            (paths.hares_repo / "python/hares/_hares.abi3.so").read_bytes()
        ).hexdigest()
    )


def test_load_owner_rejects_cached_calibration_module_outside_checkout(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    paths = _sut.AdapterPaths(
        calibration_root=tmp_path / "calibration",
        cache_root=tmp_path / "cache",
        hares_repo=tmp_path / "workspace",
    )
    for relative in (
        "__init__.py",
        "nzertf.py",
        "real_homes.py",
        "inject.py",
        "engine.py",
    ):
        target = paths.calibration_root / "calibration" / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text("", encoding="utf-8")
    outside = tmp_path / "cached/engine.py"
    outside.parent.mkdir(parents=True, exist_ok=True)
    outside.write_text("", encoding="utf-8")
    modules = {
        name: SimpleNamespace(
            __file__=str(paths.calibration_root / "calibration" / (name.rsplit(".", 1)[1] + ".py"))
        )
        for name in _sut.CALIBRATION_MODULES
    }
    modules["calibration.engine"] = SimpleNamespace(__file__=str(outside))
    monkeypatch.setattr(_sut, "configure_environment", lambda _paths: None)
    monkeypatch.setattr(_sut.importlib, "import_module", lambda name: modules[name])

    with pytest.raises(_sut.AdapterError) as excinfo:
        _sut.load_owner(paths)

    message = str(excinfo.value)
    assert "calibration module calibration.engine" in message
    assert "expected beneath" in message
    assert str(paths.calibration_root.resolve()) in message
    assert str(outside.resolve()) in message


def test_missing_calibration_checkout_fails_closed_naming_paths(tmp_path: Path) -> None:
    paths = _sut.AdapterPaths(
        calibration_root=tmp_path / "absent",
        cache_root=tmp_path / "cache",
        hares_repo=_REPO_ROOT,
    )

    with pytest.raises(_sut.AdapterError) as excinfo:
        _sut.load_owner(paths)

    message = str(excinfo.value)
    assert str(paths.calibration_root) in message
    assert "calibration/nzertf.py" in message
    assert "calibration/real_homes.py" in message
    assert "HARES_CALIBRATION_SYSTEM" in message


def test_missing_cache_fails_closed_naming_every_required_file(tmp_path: Path) -> None:
    paths = _sut.AdapterPaths(
        calibration_root=tmp_path / "calibration",
        cache_root=tmp_path / "cache",
        hares_repo=_REPO_ROOT,
    )

    with pytest.raises(_sut.AdapterError) as excinfo:
        _sut.validate_cache(paths)

    message = str(excinfo.value)
    assert str(paths.cache_root) in message
    assert "HARES_CACHE_DIR" in message
    for year in (1, 2):
        assert f"year{year}/All-Subsystems-hour.csv" in message
        assert f"year{year}/Metadata-hour.csv" in message
        assert f"year{year}/era5.json" in message


def test_configure_environment_points_calibration_at_this_workspace() -> None:
    env: dict[str, str] = {}
    paths = _sut.AdapterPaths(
        calibration_root=Path("/tmp/cal"),
        cache_root=Path("/tmp/cache"),
        hares_repo=Path("/tmp/hares-worktree"),
    )

    _sut.configure_environment(paths, env)

    assert env == {"HARES_REPO": "/tmp/hares-worktree"}


@pytest.mark.parametrize("profile", ["accurate", "fast"])
def test_simulate_study_profile_selects_each_profile_explicitly(
    tmp_path: Path, profile: _sut.ProfileName
) -> None:
    owner, paths, _, state = _fake_owner(tmp_path)
    study = owner.real_homes.load_study_year(1, cache_dir=paths.real_homes_cache_dir, offline=True)

    channels = _sut.simulate_study_profile(owner, study, profile)

    assert channels.profile == profile
    assert len(state["runs"]) == 1
    run = state["runs"][0]
    assert run["physics_profile"] == profile
    assert run["resolved"] == profile
    assert run["metadata"] is False
    assert run["selection"] == "verbosity-7"
    assert run["spec"].duration_days == 1.0
    assert run["spec"].start_time == "2001-01-01T00:00:00-05:00"
    assert run["spec"].label == "nzertf-y1"


@pytest.mark.parametrize(
    ("profile", "expected"),
    [("accurate", "accurate"), ("fast", "fast")],
)
def test_profile_runner_sets_config_and_accepts_matching_resolution(
    tmp_path: Path, profile: _sut.ProfileName, expected: str
) -> None:
    owner, _, _, _ = _fake_owner(tmp_path, resolved_profile=expected)
    runner = _sut._make_profile_runner(owner, profile, "grid")

    result = runner.run(SimpleNamespace(label="fixture"), "selection", metadata=False)

    assert result.config.physics_profile == expected


def test_profile_runner_rejects_resolved_profile_mismatch(tmp_path: Path) -> None:
    owner, _, _, _ = _fake_owner(tmp_path, resolved_profile="accurate")
    runner = _sut._make_profile_runner(owner, "fast", "grid")

    with pytest.raises(_sut.AdapterError) as excinfo:
        runner.run(SimpleNamespace(label="fixture"), "selection", metadata=False)

    message = str(excinfo.value)
    assert "requested 'fast', resolved 'accurate'" in message
    assert "label='fixture'" in message


def test_channel_diagnostics_maps_score_fields_to_envelope_schema() -> None:
    diagnostics = _sut.channel_diagnostics(_score(0.25), "context")

    assert set(diagnostics) == _CHANNEL_KEYS
    assert diagnostics["rmse"] == 0.25
    assert diagnostics["nmbe_15min_pct"] == -1.25
    assert diagnostics["n_steps"] == 24
    assert diagnostics["n_days"] == 1
    for key, value in diagnostics.items():
        if value is not None:
            assert math.isfinite(value), key


@pytest.mark.parametrize("field", ["rmse_hourly_kw", "cvrmse_hourly_pct", "nmbe_hourly_pct"])
@pytest.mark.parametrize("bad", [float("nan"), float("inf"), float("-inf")])
def test_channel_diagnostics_rejects_non_finite_scores(field: str, bad: float) -> None:
    score = _score()
    score[field] = bad

    with pytest.raises(_sut.AdapterError, match="non-finite"):
        _sut.channel_diagnostics(score, "context")


def test_channel_diagnostics_rejects_negative_rmse_and_bad_counts() -> None:
    negative = _score(-0.1)
    with pytest.raises(_sut.AdapterError, match="nonnegative"):
        _sut.channel_diagnostics(negative, "context")

    bad_count = _score()
    bad_count["n_steps"] = 0
    with pytest.raises(_sut.AdapterError, match="positive integer"):
        _sut.channel_diagnostics(bad_count, "context")


def test_render_json_refuses_non_finite_payload() -> None:
    with pytest.raises(_sut.AdapterError, match="serialisation failed"):
        _sut.render_json({"value": float("nan")})


def test_mask_diagnostics_emits_complete_schema_and_rejects_missing_channel() -> None:
    whole, subs = _mask_scores()
    mask = _sut.mask_diagnostics(whole, subs, "sensor_clean", "year1.accurate")

    assert set(mask) == _MASK_KEYS
    assert set(mask["whole_home"]) == set(_sut.WHOLE_HOME_CHANNELS)
    assert set(mask["sub_meters"]) == set(_sut.SUB_METER_CHANNELS)
    for channel in mask["whole_home"].values():
        assert set(channel) == _CHANNEL_KEYS
    for channel in mask["sub_meters"].values():
        assert set(channel) == _CHANNEL_KEYS
    assert (
        mask["indoor_air_temperature_20_probe_rmse_c"]
        == mask["sub_meters"]["indoor_temp_c"]["rmse"]
    )

    del subs["pv"]
    with pytest.raises(_sut.AdapterError, match="missing channel"):
        _sut.mask_diagnostics(whole, subs, "sensor_clean", "year1.accurate")


def test_evaluate_baseline_emits_full_envelope_schema_for_both_years_and_profiles(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    owner, paths, nist_paths, state = _fake_owner(tmp_path)
    monkeypatch.setattr(_sut, "_load_hares_module", lambda: _fake_hares_module(paths))

    payload = _sut.evaluate_baseline(owner, paths)
    first_calls = list(state["channel_scores"])
    first_runs = list(state["runs"])
    first_studies = list(state["studies"])
    identity_log = capsys.readouterr().err
    state["channel_scores"].clear()
    state["runs"].clear()
    state["studies"].clear()
    text = _sut.render_json(payload)
    decoded = json.loads(text)

    assert "nzertf measured baseline extension build:" in identity_log
    assert '"commit": "abc123"' in identity_log
    assert '"profile": "release"' in identity_log
    assert text == _sut.render_json(_sut.evaluate_baseline(owner, paths))
    assert set(decoded) == _TOP_KEYS
    assert [year["study_year"] for year in decoded["years"]] == [1, 2]
    for year in decoded["years"]:
        assert set(year) == _YEAR_KEYS
        expected_files = {
            name: hashlib.sha256(path.read_bytes()).hexdigest()
            for name, path in nist_paths[year["study_year"]].items()
        }
        assert year["nist_files"] == expected_files
        assert set(year["profiles"]) == {"accurate", "fast"}
        for profile in year["profiles"].values():
            assert set(profile) == _PROFILE_KEYS
            for mask in profile.values():
                assert set(mask) == _MASK_KEYS
                assert mask["indoor_air_temperature_20_probe_rmse_c"] >= 0.0
                assert set(mask["whole_home"]) == set(_sut.WHOLE_HOME_CHANNELS)
                assert set(mask["sub_meters"]) == set(_sut.SUB_METER_CHANNELS)
                for channel in [*mask["whole_home"].values(), *mask["sub_meters"].values()]:
                    assert set(channel) == _CHANNEL_KEYS
                    assert channel["rmse"] >= 0.0
    studies = first_studies[:2]
    assert [study["year"] for study in studies] == [1, 2]
    assert all(study["offline"] is True for study in studies)
    assert all(study["cache_dir"] == paths.real_homes_cache_dir for study in studies)
    assert [run["physics_profile"] for run in first_runs[:4]] == [
        "accurate",
        "fast",
        "accurate",
        "fast",
    ]

    assert len(first_calls) == 8
    expected_calls = [(year, profile) for year in _sut.STUDY_YEARS for profile in _sut.PROFILES]
    for index, (year, profile) in enumerate(expected_calls):
        scale = 10.0 if profile == "accurate" else 20.0
        whole_call = first_calls[2 * index]
        sub_call = first_calls[2 * index + 1]
        assert whole_call["series_year"] == year
        assert whole_call["truth_keys"] == ["net_elec", "gross_elec"]
        assert whole_call["truth"] == {
            "net_elec": [1.0],
            "gross_elec": [2.0],
        }
        assert whole_call["simulated_keys"] == ["net_elec", "gross_elec"]
        assert whole_call["simulated"] == {
            "net_elec": [scale],
            "gross_elec": [scale / 2.0],
        }
        assert whole_call["grid"] == "grid"
        assert whole_call["n_days"] == 1
        assert whole_call["clean"] == state["clean_mask"]
        assert whole_call["anomaly"] == state["anomaly_mask"]

        assert sub_call["series_year"] == year
        assert sub_call["truth_keys"] == [
            "hvac",
            "dhw",
            "base",
            "pv",
            "indoor_temp_c",
        ]
        assert sub_call["truth"] == {
            "hvac": [1.0],
            "dhw": [2.0],
            "base": [3.0],
            "pv": [4.0],
            "indoor_temp_c": [5.0],
        }
        assert sub_call["simulated_keys"] == [
            "hvac",
            "dhw",
            "base",
            "pv",
            "indoor_temp_c",
        ]
        assert sub_call["simulated"] == {
            "hvac": [scale],
            "dhw": [scale + 1.0],
            "base": [scale + 2.0],
            "pv": [scale + 3.0],
            "indoor_temp_c": [scale + 4.0],
        }
        assert sub_call["grid"] == "grid"
        assert sub_call["n_days"] == 1
        assert sub_call["clean"] == state["clean_mask"]
        assert sub_call["anomaly"] == state["anomaly_mask"]


def test_verified_nist_hashes_rejects_tampered_file(tmp_path: Path) -> None:
    owner, paths, _, _ = _fake_owner(tmp_path, tamper_manifest=True)

    with pytest.raises(_sut.AdapterError, match="SHA-256 mismatch"):
        _sut.verified_nist_hashes(owner, paths, 1)


def test_main_writes_output_file_and_reports_missing_checkout(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    output = tmp_path / "baseline.json"
    payload = {"years": [{"study_year": 1}, {"study_year": 2}]}
    paths = _sut.AdapterPaths(
        calibration_root=tmp_path / "calibration",
        cache_root=tmp_path / "cache",
        hares_repo=_REPO_ROOT,
    )
    original_validate_checkout = _sut.validate_checkout
    monkeypatch.setattr(_sut, "resolve_paths", lambda: paths)
    monkeypatch.setattr(_sut, "validate_checkout", lambda _paths: None)
    monkeypatch.setattr(_sut, "validate_cache", lambda _paths: None)
    monkeypatch.setattr(_sut, "load_owner", lambda _paths: object())
    monkeypatch.setattr(_sut, "evaluate_baseline", lambda _owner, _paths: payload)

    assert _sut.main(["--output", str(output)]) == 0
    assert json.loads(output.read_text(encoding="utf-8")) == payload

    missing_paths = _sut.AdapterPaths(
        calibration_root=tmp_path / "absent",
        cache_root=tmp_path / "cache",
        hares_repo=_REPO_ROOT,
    )
    monkeypatch.setattr(_sut, "resolve_paths", lambda: missing_paths)
    monkeypatch.setattr(_sut, "validate_checkout", original_validate_checkout)
    assert _sut.main([]) == 1
    assert "absent" in capsys.readouterr().err


def test_main_preserves_existing_output_when_atomic_replace_fails(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    output = tmp_path / "baseline.json"
    output.write_text("previous good baseline\n", encoding="utf-8")
    payload = {"years": [{"study_year": 1}, {"study_year": 2}]}
    paths = _sut.AdapterPaths(
        calibration_root=tmp_path / "calibration",
        cache_root=tmp_path / "cache",
        hares_repo=_REPO_ROOT,
    )
    monkeypatch.setattr(_sut, "resolve_paths", lambda: paths)
    monkeypatch.setattr(_sut, "validate_checkout", lambda _paths: None)
    monkeypatch.setattr(_sut, "validate_cache", lambda _paths: None)
    monkeypatch.setattr(_sut, "load_owner", lambda _paths: object())
    monkeypatch.setattr(_sut, "evaluate_baseline", lambda _owner, _paths: payload)

    def fail_replace(_source: object, _destination: object) -> None:
        raise OSError("simulated replace failure")

    monkeypatch.setattr(os, "replace", fail_replace)

    with pytest.raises(OSError, match="simulated replace failure"):
        _sut.main(["--output", str(output)])

    assert output.read_text(encoding="utf-8") == "previous good baseline\n"
    assert list(tmp_path.glob(".baseline.json.*.tmp")) == []
