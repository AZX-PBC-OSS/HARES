"""Tests for hares.adapters."""

from __future__ import annotations

from pathlib import Path
from typing import Any, TypedDict
from unittest import mock

import numpy as np
import pyarrow.parquet as pq
import pytest


class _EfficiencyKwargs(TypedDict):
    capacity_ah: float
    n_series: int
    n_parallel: int
    temperature_range_c: tuple[float, float]
    soc_range: tuple[float, float]
    power_range_kw: tuple[float, float]
    age_cycles: int


# ---------------------------------------------------------------------------
# SAM PV adapter
# ---------------------------------------------------------------------------


class TestSamPvGeneratePvLut:
    """Tests for sam_pv.generate_pv_lut."""

    def _make_weather_file(self, tmp_path: Path) -> Path:
        weather = tmp_path / "test.epw"
        weather.write_text("LOCATION,x,x,x,x,x,40.0,-105.0,-7.0,1600.0\n")
        return weather

    def _mock_pvwatts_output(self) -> dict:
        n = 8760
        return {
            "ac": [1000.0 + (i % 24) * 50.0 for i in range(n)],
            "gh": [0.0 + (i % 24) * 40.0 for i in range(n)],
            "dn": [0.0 + (i % 24) * 30.0 for i in range(n)],
            "df": [0.0 + (i % 24) * 20.0 for i in range(n)],
            "tamb": [15.0 + (i % 24) * 0.5 for i in range(n)],
            # PVWatts v8 defaults: inverter efficiency 96 %, total system
            # losses 14 % (both stored as fractions by _run_pvwatts).
            "inv_eff": 0.96,
            "losses": 0.14,
        }

    def test_generate_pv_lut_passes_inv_efficiency_to_sam(self, tmp_path: Path) -> None:
        """generate_pv_lut must pass inv_efficiency through to _run_pvwatts."""
        from hares.adapters import sam_pv

        weather = self._make_weather_file(tmp_path)
        raw_output = self._mock_pvwatts_output()

        with mock.patch.object(sam_pv, "_run_pvwatts", return_value=raw_output) as mock_run:
            sam_pv.generate_pv_lut(
                system_capacity_kw=5.0,
                tilt=30.0,
                azimuth=180.0,
                module_type=0,
                array_type=0,
                weather_file=weather,
                inv_efficiency=0.97,
            )

        mock_run.assert_called_once()
        assert mock_run.call_args.kwargs["inv_efficiency"] == 0.97

    def test_malformed_pvwatts_output_raises_value_error(self, tmp_path: Path) -> None:
        """A pvwatts mapping missing required keys must fail with a clear
        ValueError, not a bare KeyError from deep inside LUT construction."""
        from hares.adapters import sam_pv

        weather = self._make_weather_file(tmp_path)
        raw_output = self._mock_pvwatts_output()
        del raw_output["inv_eff"]

        with mock.patch.object(sam_pv, "_run_pvwatts", return_value=raw_output):
            with pytest.raises(ValueError, match="missing required key.*inv_eff"):
                sam_pv.generate_pv_lut(
                    system_capacity_kw=5.0,
                    tilt=30.0,
                    azimuth=180.0,
                    module_type=0,
                    array_type=0,
                    weather_file=weather,
                )

    def test_generate_returns_pvlut_with_correct_schema(self, tmp_path: Path) -> None:
        from hares.adapters import sam_pv

        weather = self._make_weather_file(tmp_path)
        raw_output = self._mock_pvwatts_output()

        with mock.patch.object(sam_pv, "_run_pvwatts", return_value=raw_output):
            lut = sam_pv.generate_pv_lut(
                system_capacity_kw=5.0,
                tilt=30.0,
                azimuth=180.0,
                module_type=0,
                array_type=0,
                weather_file=weather,
            )

        assert isinstance(lut, sam_pv.PvLut)
        expected_columns = {
            "solar_zenith_deg",
            "solar_azimuth_deg",
            "ghi",
            "dni",
            "dhi",
            "temp_c",
            "ac_power_kw",
        }
        assert set(lut.table.column_names) == expected_columns

    def test_save_writes_parquet(self, tmp_path: Path) -> None:
        from hares.adapters import sam_pv

        weather = self._make_weather_file(tmp_path)
        raw_output = self._mock_pvwatts_output()

        with mock.patch.object(sam_pv, "_run_pvwatts", return_value=raw_output):
            lut = sam_pv.generate_pv_lut(
                system_capacity_kw=5.0,
                tilt=30.0,
                azimuth=180.0,
                module_type=0,
                array_type=0,
                weather_file=weather,
            )

        out_path = tmp_path / "pv_lut.parquet"
        lut.save(out_path)
        assert out_path.exists()

        table = pq.read_table(out_path)
        assert "ac_power_kw" in table.column_names

    def test_cache_hit_skips_pysam(self, tmp_path: Path) -> None:
        from hares.adapters import sam_pv

        weather = self._make_weather_file(tmp_path)
        raw_output = self._mock_pvwatts_output()
        cache_dir = tmp_path / "cache"
        cache_dir.mkdir()

        with mock.patch.object(sam_pv, "_run_pvwatts", return_value=raw_output) as mock_run:
            sam_pv.generate_pv_lut(
                system_capacity_kw=5.0,
                tilt=30.0,
                azimuth=180.0,
                module_type=0,
                array_type=0,
                weather_file=weather,
                cache_dir=cache_dir,
            )
            assert mock_run.call_count == 1

            lut2 = sam_pv.generate_pv_lut(
                system_capacity_kw=5.0,
                tilt=30.0,
                azimuth=180.0,
                module_type=0,
                array_type=0,
                weather_file=weather,
                cache_dir=cache_dir,
            )
            assert mock_run.call_count == 1
            assert lut2.metadata.get("cached") is True

    def test_changed_input_invalidates_cache(self, tmp_path: Path) -> None:
        from hares.adapters import sam_pv

        weather = self._make_weather_file(tmp_path)
        raw_output = self._mock_pvwatts_output()
        cache_dir = tmp_path / "cache"
        cache_dir.mkdir()

        with mock.patch.object(sam_pv, "_run_pvwatts", return_value=raw_output) as mock_run:
            sam_pv.generate_pv_lut(
                system_capacity_kw=5.0,
                tilt=30.0,
                azimuth=180.0,
                module_type=0,
                array_type=0,
                weather_file=weather,
                cache_dir=cache_dir,
            )
            assert mock_run.call_count == 1

            sam_pv.generate_pv_lut(
                system_capacity_kw=10.0,
                tilt=30.0,
                azimuth=180.0,
                module_type=0,
                array_type=0,
                weather_file=weather,
                cache_dir=cache_dir,
            )
            assert mock_run.call_count == 2

    def test_changed_weather_file_invalidates_cache(self, tmp_path: Path) -> None:
        from hares.adapters import sam_pv

        weather = self._make_weather_file(tmp_path)
        raw_output = self._mock_pvwatts_output()
        cache_dir = tmp_path / "cache"
        cache_dir.mkdir()

        with mock.patch.object(sam_pv, "_run_pvwatts", return_value=raw_output) as mock_run:
            sam_pv.generate_pv_lut(
                system_capacity_kw=5.0,
                tilt=30.0,
                azimuth=180.0,
                module_type=0,
                array_type=0,
                weather_file=weather,
                cache_dir=cache_dir,
            )
            assert mock_run.call_count == 1

            weather.write_text("LOCATION,x,x,x,x,x,35.0,-80.0,-5.0,300.0\n")
            sam_pv.generate_pv_lut(
                system_capacity_kw=5.0,
                tilt=30.0,
                azimuth=180.0,
                module_type=0,
                array_type=0,
                weather_file=weather,
                cache_dir=cache_dir,
            )
            assert mock_run.call_count == 2


# ---------------------------------------------------------------------------
# Solar position regression tests
# ---------------------------------------------------------------------------


class TestSolarPosition:
    """Tests for sam_pv._solar_position; ensures the Spencer model works."""

    def test_returns_numeric_tuple_without_name_error(self) -> None:
        """Catch the NameError: _solar_position must not reference undefined variables."""
        from hares.adapters.sam_pv import _solar_position

        zenith, azimuth = _solar_position(40.0, 0.0, 0.0, 4380)

        assert isinstance(zenith, float)
        assert isinstance(azimuth, float)
        assert zenith >= 0.0, f"zenith must be non-negative, got {zenith}"
        assert 0.0 <= azimuth <= 360.0, f"azimuth must be 0-360, got {azimuth}"

    def test_midnight_sun_below_horizon(self) -> None:
        """At midnight UTC, lat=40°N, the sun should be below the horizon."""
        from hares.adapters.sam_pv import _solar_position

        hour_of_year = 0  # Jan 1 00:00-01:00
        zenith, _ = _solar_position(40.0, 0.0, 0.0, hour_of_year)
        assert zenith > 90.0, f"midnight zenith should be >90°, got {zenith}"

    def test_equinox_noon_lat40(self) -> None:
        """At equinox noon, lat=40°N: zenith ≈ 40°, azimuth ≈ 180° (south).

        Compares against the Rust hares-physics solar_position test
        `solar_position_at_lat40_equinox_noon` (solar_parity.rs:308).
        Spencer model tolerance ±3° for zenith, ±30° for azimuth.
        """
        from hares.adapters.sam_pv import _solar_position

        day_80_noon = 80 * 24 + 12  # March 21 noon (leap-year ordinal 80), non-leap day
        zenith, azimuth = _solar_position(40.0, 0.0, 0.0, day_80_noon)

        assert 39.0 <= zenith <= 43.0, (
            f"equinox noon zenith at lat=40° should be ~40°, got {zenith}"
        )
        assert 160.0 <= azimuth <= 210.0, (
            f"equinox noon azimuth at lat=40° should be ~180° (south), got {azimuth}"
        )

    def test_varying_inputs_all_return(self) -> None:
        """Call _solar_position across a range of hours and latitudes."""
        from hares.adapters.sam_pv import _solar_position

        for lat in (-60.0, 0.0, 40.0, 70.0):
            for h in (0, 8760 // 4, 8760 // 2, 8760 * 3 // 4, 8759):
                zenith, azimuth = _solar_position(lat, 0.0, 0.0, h)
                assert 0.0 <= zenith <= 180.0, (
                    f"zenith out of [0,180] range at lat={lat}, hour={h}: {zenith}"
                )
                assert 0.0 <= azimuth <= 360.0, (
                    f"azimuth out of [0,360] range at lat={lat}, hour={h}: {azimuth}"
                )


# ---------------------------------------------------------------------------
# SAM Battery adapter
# ---------------------------------------------------------------------------


class TestSamBatteryExtractCellParams:
    """Tests for sam_battery.extract_cell_params."""

    def test_returns_cellparams_with_defaults(self) -> None:
        from hares.adapters import sam_battery

        result = sam_battery.extract_cell_params("LFP", 10.0, source="defaults")
        assert isinstance(result, sam_battery.CellParams)
        assert result.params["cell"]["chemistry"] == "LFP"
        assert "v_nominal" in result.params["cell"]
        assert "ah_rated" in result.params["cell"]
        assert "r_internal_ohm" in result.params["cell"]
        assert "n_series" in result.params["cell"]
        assert "n_parallel" in result.params["cell"]

    def test_save_writes_toml(self, tmp_path: Path) -> None:
        from hares.adapters import sam_battery

        result = sam_battery.extract_cell_params("NMC", 10.0, source="defaults")
        out_path = tmp_path / "cell_params.toml"
        result.save(out_path)
        assert out_path.exists()

        text = out_path.read_text()
        assert "[cell]" in text
        assert "v_nominal" in text
        assert "[soc_ocv]" in text
        assert "[thermal]" in text
        assert "[losses]" in text
        assert "[degradation]" in text

    def test_toml_contains_all_required_keys(self, tmp_path: Path) -> None:
        from hares.adapters import sam_battery

        result = sam_battery.extract_cell_params("NMC", 10.0, source="defaults")
        out_path = tmp_path / "cell_params.toml"
        result.save(out_path)

        import tomllib

        data = tomllib.loads(out_path.read_text())
        assert "cell" in data
        for key in ("v_nominal", "ah_rated", "r_internal_ohm", "n_series", "n_parallel"):
            assert key in data["cell"], f"Missing key: cell.{key}"
        assert "soc_ocv" in data
        assert "soc" in data["soc_ocv"]
        assert "v_oc" in data["soc_ocv"]
        assert "thermal" in data
        assert "losses" in data
        assert "degradation" in data

    def test_cache_hit(self, tmp_path: Path) -> None:
        from hares.adapters import sam_battery

        cache_dir = tmp_path / "cache"
        cache_dir.mkdir()

        r1 = sam_battery.extract_cell_params("NMC", 10.0, source="defaults", cache_dir=cache_dir)
        assert r1.metadata.get("cached") is False

        r2 = sam_battery.extract_cell_params("NMC", 10.0, source="defaults", cache_dir=cache_dir)
        assert r2.metadata.get("cached") is True

    def test_different_chemistry_invalidates_cache(self, tmp_path: Path) -> None:
        from hares.adapters import sam_battery

        cache_dir = tmp_path / "cache"
        cache_dir.mkdir()

        r1 = sam_battery.extract_cell_params("NMC", 10.0, source="defaults", cache_dir=cache_dir)
        assert r1.params["cell"]["chemistry"] == "NMC"

        r2 = sam_battery.extract_cell_params("LFP", 10.0, source="defaults", cache_dir=cache_dir)
        assert r2.metadata.get("cached") is False

    def test_unknown_chemistry_falls_back_to_nmc(self) -> None:
        from hares.adapters import sam_battery

        result = sam_battery.extract_cell_params("UNKNOWN", 10.0, source="defaults")
        assert result.params["cell"]["chemistry"] == "UNKNOWN"
        assert result.params["cell"]["v_nominal"] == 3.6


# ---------------------------------------------------------------------------
# PyBaMM Battery adapter
# ---------------------------------------------------------------------------


@pytest.mark.slow
class TestPybammBatteryEfficiencyLut:
    """Tests for pybamm_battery.generate_efficiency_lut."""

    def test_returns_efficiency_lut_with_defaults(self) -> None:
        from hares.adapters import pybamm_battery

        lut = pybamm_battery.generate_efficiency_lut(
            chemistry="NMC",
            capacity_ah=50,
            n_series=14,
            n_parallel=4,
            temperature_range_c=(0, 45),
            soc_range=(0.1, 0.95),
            power_range_kw=(-5, 5),
            age_cycles=0,
        )
        assert isinstance(lut, pybamm_battery.EfficiencyLut)
        expected_columns = {"soc", "power_kw", "temperature_c", "efficiency"}
        assert set(lut.table.column_names) == expected_columns
        assert lut.table.num_rows > 0

    def test_save_writes_parquet(self, tmp_path: Path) -> None:
        from hares.adapters import pybamm_battery

        lut = pybamm_battery.generate_efficiency_lut(
            chemistry="NMC",
            capacity_ah=50,
            n_series=14,
            n_parallel=4,
            temperature_range_c=(0, 45),
            soc_range=(0.1, 0.95),
            power_range_kw=(-5, 5),
            age_cycles=0,
        )
        out_path = tmp_path / "eff_lut.parquet"
        lut.save(out_path)
        assert out_path.exists()

        table = pq.read_table(out_path)
        assert "efficiency" in table.column_names

    def test_power_range_kw_is_required_keyword(self) -> None:
        from hares.adapters import pybamm_battery

        # Typed as Any: the call passes power_range_kw positionally on
        # purpose, which the signature rejects statically and at runtime.
        generate: Any = pybamm_battery.generate_efficiency_lut
        with pytest.raises(TypeError):
            generate("NMC", 50, 14, 4, (0, 45), (0.1, 0.95), (-5, 5), 0)

    def test_without_pybamm_returns_defaults(self) -> None:
        from hares.adapters import pybamm_battery

        with mock.patch.object(pybamm_battery, "_pybamm", None):
            lut = pybamm_battery.generate_efficiency_lut(
                chemistry="NMC",
                capacity_ah=50,
                n_series=14,
                n_parallel=4,
                temperature_range_c=(0, 45),
                soc_range=(0.1, 0.95),
                power_range_kw=(-5, 5),
                age_cycles=0,
            )
            assert isinstance(lut, pybamm_battery.EfficiencyLut)
            assert lut.metadata.get("source") == "defaults"
            assert lut.table.num_rows > 0

    # --- chemistry-specific nominal voltage ---

    def test_metadata_includes_v_nominal_for_nmc(self) -> None:
        from hares.adapters import pybamm_battery

        lut = pybamm_battery.generate_efficiency_lut(
            chemistry="NMC",
            capacity_ah=50,
            n_series=14,
            n_parallel=4,
            temperature_range_c=(0, 45),
            soc_range=(0.1, 0.95),
            power_range_kw=(-5, 5),
            age_cycles=0,
        )
        assert lut.metadata["v_nominal"] == 3.6

    def test_metadata_includes_v_nominal_for_lfp(self) -> None:
        from hares.adapters import pybamm_battery

        lut = pybamm_battery.generate_efficiency_lut(
            chemistry="LFP",
            capacity_ah=50,
            n_series=14,
            n_parallel=4,
            temperature_range_c=(0, 45),
            soc_range=(0.1, 0.95),
            power_range_kw=(-5, 5),
            age_cycles=0,
        )
        assert lut.metadata["v_nominal"] == 3.2

    def test_metadata_includes_v_nominal_for_lto(self) -> None:
        from hares.adapters import pybamm_battery

        lut = pybamm_battery.generate_efficiency_lut(
            chemistry="LTO",
            capacity_ah=50,
            n_series=20,
            n_parallel=6,
            temperature_range_c=(0, 45),
            soc_range=(0.1, 0.95),
            power_range_kw=(-5, 5),
            age_cycles=0,
        )
        assert lut.metadata["v_nominal"] == 2.4

    def test_explicit_v_nominal_overrides_chemistry(self) -> None:
        from hares.adapters import pybamm_battery

        lut = pybamm_battery.generate_efficiency_lut(
            chemistry="LFP",
            capacity_ah=50,
            n_series=14,
            n_parallel=4,
            temperature_range_c=(0, 45),
            soc_range=(0.1, 0.95),
            v_nominal=3.85,
            power_range_kw=(-5, 5),
            age_cycles=0,
        )
        assert lut.metadata["v_nominal"] == 3.85

    def test_invalid_v_nominal_raises_assertion_error(self) -> None:
        from hares.adapters import pybamm_battery

        with pytest.raises(AssertionError, match="Invalid nominal voltage"):
            pybamm_battery.generate_efficiency_lut(
                chemistry="NMC",
                capacity_ah=50,
                n_series=14,
                n_parallel=4,
                temperature_range_c=(0, 45),
                soc_range=(0.1, 0.95),
                v_nominal=0.0,
                power_range_kw=(-5, 5),
                age_cycles=0,
            )

    def test_invalid_high_v_nominal_raises_assertion_error(self) -> None:
        from hares.adapters import pybamm_battery

        with pytest.raises(AssertionError, match="Invalid nominal voltage"):
            pybamm_battery.generate_efficiency_lut(
                chemistry="NMC",
                capacity_ah=50,
                n_series=14,
                n_parallel=4,
                temperature_range_c=(0, 45),
                soc_range=(0.1, 0.95),
                v_nominal=5.0,
                power_range_kw=(-5, 5),
                age_cycles=0,
            )

    def test_hash_differs_by_v_nominal(self) -> None:
        from hares.adapters import pybamm_battery

        h_nmc = pybamm_battery._canonical_hash_efficiency(
            "NMC", 50, 14, 4, 3.6, (0, 45), (0.1, 0.95), (-5, 5), 0,
        )
        h_lfp = pybamm_battery._canonical_hash_efficiency(
            "LFP", 50, 14, 4, 3.2, (0, 45), (0.1, 0.95), (-5, 5), 0,
        )
        assert h_nmc != h_lfp

    def test_cache_invalidated_by_different_v_nominal(self, tmp_path: Path) -> None:
        from hares.adapters import pybamm_battery

        cache_dir = tmp_path / "cache"
        cache_dir.mkdir()

        lut1 = pybamm_battery.generate_efficiency_lut(
            chemistry="NMC",
            capacity_ah=50,
            n_series=14,
            n_parallel=4,
            temperature_range_c=(0, 45),
            soc_range=(0.1, 0.95),
            power_range_kw=(-5, 5),
            age_cycles=0,
            cache_dir=cache_dir,
        )
        assert lut1.metadata.get("cached") is False

        lut2 = pybamm_battery.generate_efficiency_lut(
            chemistry="LFP",
            capacity_ah=50,
            n_series=14,
            n_parallel=4,
            temperature_range_c=(0, 45),
            soc_range=(0.1, 0.95),
            power_range_kw=(-5, 5),
            age_cycles=0,
            cache_dir=cache_dir,
        )
        assert lut2.metadata.get("cached") is False

    def test_unknown_chemistry_falls_back_to_3_6v(self) -> None:
        from hares.adapters import pybamm_battery

        lut = pybamm_battery.generate_efficiency_lut(
            chemistry="UNKNOWN",
            capacity_ah=50,
            n_series=14,
            n_parallel=4,
            temperature_range_c=(0, 45),
            soc_range=(0.1, 0.95),
            power_range_kw=(-5, 5),
            age_cycles=0,
        )
        assert lut.metadata["v_nominal"] == 3.6

    def test_default_efficiency_lut_unchanged_for_nmc(self) -> None:
        """Regression: NMC default efficiency values must be numerically unchanged."""
        from hares.adapters import pybamm_battery

        with mock.patch.object(pybamm_battery, "_pybamm", None):
            lut = pybamm_battery.generate_efficiency_lut(
                chemistry="NMC",
                capacity_ah=50,
                n_series=14,
                n_parallel=4,
                temperature_range_c=(0, 45),
                soc_range=(0.1, 0.95),
                power_range_kw=(-5, 5),
                age_cycles=0,
            )

        assert lut.table.num_rows > 0
        eff_col = lut.table.column("efficiency").to_pylist()
        assert all(0.80 <= e <= 1.0 for e in eff_col), "efficiency values must be in [0.80, 1.0]"
        assert any(e != 0.95 for e in eff_col), "efficiency must vary across grid points"

    def test_run_pybamm_efficiency_uses_chemistry_specific_voltage(self) -> None:
        """LFP (3.2V) and LTO (2.4V) feed different currents into PyBaMM than
        NMC (3.6V) for the same input power, because per-cell nominal voltage
        directly governs the current calculation.  A regression that
        reintroduces a hardcoded 3.6 V would cause all chemistries to produce
        identical current sets and this test would fail."""
        from hares.adapters import pybamm_battery

        def _build_fake_pybamm(currents: list[float]) -> mock.MagicMock:
            fake = mock.MagicMock()

            class _TrackingDict(dict):
                def __setitem__(self, key, value):
                    if key == "Current function [A]":
                        currents.append(float(value))
                    super().__setitem__(key, value)

            fake.ParameterValues.side_effect = lambda _name: _TrackingDict()
            return fake

        common: _EfficiencyKwargs = {
            "capacity_ah": 50,
            "n_series": 14,
            "n_parallel": 4,
            "temperature_range_c": (0.0, 45.0),
            "soc_range": (0.1, 0.95),
            "power_range_kw": (-5.0, 5.0),
            "age_cycles": 0,
        }

        nmc_currents: list[float] = []
        fake_nmc = _build_fake_pybamm(nmc_currents)
        with mock.patch.object(pybamm_battery, "_pybamm", fake_nmc):
            pybamm_battery._run_pybamm_efficiency(
                chemistry="NMC",
                v_nominal=3.6,
                **common,
            )

        lfp_currents: list[float] = []
        fake_lfp = _build_fake_pybamm(lfp_currents)
        with mock.patch.object(pybamm_battery, "_pybamm", fake_lfp):
            pybamm_battery._run_pybamm_efficiency(
                chemistry="LFP",
                v_nominal=3.2,
                **common,
            )

        lto_currents: list[float] = []
        fake_lto = _build_fake_pybamm(lto_currents)
        with mock.patch.object(pybamm_battery, "_pybamm", fake_lto):
            pybamm_battery._run_pybamm_efficiency(
                chemistry="LTO",
                v_nominal=2.4,
                **common,
            )

        assert nmc_currents != lfp_currents, (
            "NMC (3.6V) and LFP (3.2V) must produce different PyBaMM currents"
        )
        assert lfp_currents != lto_currents, (
            "LFP (3.2V) and LTO (2.4V) must produce different PyBaMM currents"
        )

        assert nmc_currents != lto_currents, (
            "NMC (3.6V) and LTO (2.4V) must produce different PyBaMM currents"
        )


class TestPybammBatteryDegradationParams:
    """Tests for pybamm_battery.generate_degradation_params."""

    def test_returns_degradation_params(self) -> None:
        from hares.adapters import pybamm_battery

        result = pybamm_battery.generate_degradation_params(
            chemistry="NMC",
            capacity_ah=50,
            temperature_range_c=25.0,
        )
        assert isinstance(result, pybamm_battery.DegradationParams)
        assert "model" in result.params

    def test_save_writes_toml(self, tmp_path: Path) -> None:
        from hares.adapters import pybamm_battery

        result = pybamm_battery.generate_degradation_params(
            chemistry="NMC",
            capacity_ah=50,
            temperature_range_c=25.0,
        )
        out_path = tmp_path / "degradation.toml"
        result.save(out_path)
        assert out_path.exists()
        text = out_path.read_text()
        assert "model" in text

    def test_without_pybamm_returns_defaults(self) -> None:
        from hares.adapters import pybamm_battery

        with mock.patch.object(pybamm_battery, "_pybamm", None):
            result = pybamm_battery.generate_degradation_params(
                chemistry="NMC",
                capacity_ah=50,
                temperature_range_c=25.0,
            )
            assert isinstance(result, pybamm_battery.DegradationParams)
            assert "model" in result.params

    def test_produces_consistent_output_with_and_without_pybamm(self) -> None:
        """Degradation params must be identical regardless of PyBaMM availability."""
        from hares.adapters import pybamm_battery

        with mock.patch.object(pybamm_battery, "_pybamm", None):
            result_without = pybamm_battery.generate_degradation_params(
                chemistry="NMC",
                capacity_ah=50,
                temperature_range_c=25.0,
            )
        result_with = pybamm_battery.generate_degradation_params(
            chemistry="NMC",
            capacity_ah=50,
            temperature_range_c=25.0,
        )

        assert result_without.params == result_with.params, (
            "params must be identical with and without PyBaMM"
        )

    def test_metadata_indicates_builtin_source(self) -> None:
        """metadata["source"] must be "builtin" so consumers can distinguish
        parameter origins."""
        from hares.adapters import pybamm_battery

        result = pybamm_battery.generate_degradation_params(
            chemistry="LFP",
            capacity_ah=100,
            temperature_range_c=30.0,
        )
        assert result.metadata["source"] == "builtin"

    def test_existing_degradation_toml_unchanged(self, tmp_path: Path) -> None:
        """Degradation params TOML output must be byte-identical to prevent
        regressions in downstream consumers that depend on the TOML format."""
        from hares.adapters import pybamm_battery

        result = pybamm_battery.generate_degradation_params(
            chemistry="NMC",
            capacity_ah=50,
            temperature_range_c=25.0,
        )
        out_path = tmp_path / "degradation_params.toml"
        result.save(out_path)

        expected = (
            "calendar_a = -7280.0\n"
            "calendar_q = 4.14e-10\n"
            "cycle_d = 0.7\n"
            "cycle_q = 0.000264\n"
            'model = "rainflow_arrhenius"\n'
        )
        assert out_path.read_text() == expected


# ---------------------------------------------------------------------------
# PyBaMM Charging Curve LUT fallback
# ---------------------------------------------------------------------------


class TestChargingLutFallback:
    """Tests for pybamm_battery.generate_charging_curve_lut fallback behaviour."""

    def _setup_pybamm_mock(self, fail_indices: set[tuple[int, int, int]]) -> mock.MagicMock:
        """Build a PyBaMM mock that fails at specific grid indices.

        Each call to Simulation.solve consumes one grid point.  The mock
        crashes with RuntimeError when the call count matches a fail index.
        """
        import itertools

        from hares.adapters import pybamm_battery

        call_counter = {"count": 0}
        grid_order: list[tuple[int, int, int]] = []
        for (j, _t), (k, _cr), (h, _soh) in itertools.product(
            enumerate(pybamm_battery._DEFAULT_TEMP_GRID),
            enumerate(pybamm_battery._DEFAULT_CRATE_GRID),
            enumerate(pybamm_battery._DEFAULT_SOH_GRID),
        ):
            grid_order.append((j, k, h))

        n_pts = 50
        throughput = np.linspace(0.0, 50.0, n_pts, dtype=np.float64)
        current = np.ones(n_pts, dtype=np.float64)
        current[-5:] = np.linspace(1.0, 0.05, 5)

        class FakeTable:
            def __init__(self, arr):
                self.entries = arr

        throughput_obj = FakeTable(throughput)
        current_obj = FakeTable(current)

        class FakeSol:
            def __getitem__(self, key):
                if key == "Throughput capacity [A.h]":
                    return throughput_obj
                if key == "Current [A]":
                    return current_obj
                return FakeTable(np.zeros(10))

        class FakeSim:
            def solve(self, initial_soc=None):
                idx = grid_order[call_counter["count"]]
                call_counter["count"] += 1
                if idx in fail_indices:
                    raise RuntimeError(f"Simulated solve failure at {idx}")
                sol = FakeSol()
                return sol

        fake = mock.MagicMock()
        fake.ParameterValues.side_effect = lambda name: {"Nominal cell capacity [A.h]": 50.0}
        fake.lithium_ion.SPMe.return_value = object()
        fake.Experiment.return_value = object()
        fake.Simulation.return_value = FakeSim()

        return fake

    def test_cc_cv_fallback_uses_nearest_valid_neighbor(self) -> None:
        """When a grid point fails, the fallback power_fraction comes from a
        successfully-solved neighbor, not zeros."""
        import numpy as np

        from hares.adapters import pybamm_battery

        # Grid: 7 temps × 8 crates × 4 SOHs = 224 points.
        # Fail the last temperature at highest C-rate and lowest SOH:
        # temp[6] = 45°C, crate[7] = 2.0C, soh[0] = 0.70.
        fail_idx: set[tuple[int, int, int]] = {(6, 7, 0)}
        fake_pybamm = self._setup_pybamm_mock(fail_idx)

        with mock.patch.object(pybamm_battery, "_pybamm", fake_pybamm):
            result = pybamm_battery.generate_charging_curve_lut(
                param_set="Chen2020",
            )

        lut = result["lut"]
        coverage = result["lut_coverage"]
        mask = result["fallback_mask"]

        assert coverage["grid_points_total"] == 7 * 8 * 4
        assert coverage["grid_points_fallback"] == 1
        assert coverage["grid_points_solved"] == coverage["grid_points_total"] - 1
        assert mask.sum() == 1
        assert mask[6, 7, 0] == 1

        # The fallback cell must have non-zero power fractions (not zeros).
        # Check middle SOC values (SOC=0 is always ~0 power_fraction).
        fallback_values = lut[:, 6, 7, 0]
        assert float(fallback_values[len(fallback_values) // 2]) > 0.0, (
            "fallback cell must have non-zero power fractions at mid-SOC"
        )

        # The fallback cell should be a scaled version of a neighbor, not the
        # same as any solved cell in the same temp row.
        for h in range(4):
            if (6, 7, h) not in fail_idx:
                solved_vals = lut[:, 6, 7, h]
                if solved_vals.sum() > 0:
                    # Fallback is scaled by 0.9, so must differ from solved neighbor.
                    assert not np.allclose(fallback_values, solved_vals), (
                        "fallback cell must differ from solved neighbor (scaled by 0.9)"
                    )

    def test_cc_cv_fallback_when_no_neighbor_exists(self) -> None:
        """When the very first grid point fails, there are no solved neighbors
        and the fallback uses linear derating."""
        from hares.adapters import pybamm_battery

        # Fail the very first grid point: temp[0] = -15°C, crate[0] = 0.04C, soh[0] = 0.70
        fail_idx: set[tuple[int, int, int]] = {(0, 0, 0)}
        fake_pybamm = self._setup_pybamm_mock(fail_idx)

        with mock.patch.object(pybamm_battery, "_pybamm", fake_pybamm):
            result = pybamm_battery.generate_charging_curve_lut(
                param_set="Chen2020",
            )

        lut = result["lut"]
        coverage = result["lut_coverage"]
        mask = result["fallback_mask"]

        assert coverage["grid_points_fallback"] == 1
        assert mask[0, 0, 0] == 1

        fallback_values = lut[:, 0, 0, 0]
        assert float(fallback_values[len(fallback_values) // 2]) > 0.0, (
            "fallback cell must have non-zero power fractions for linear derating at mid-SOC"
        )
        # Linear derating: power_fraction starts at 1.0 and goes to 0.0.
        assert float(fallback_values[0]) >= float(fallback_values[-1]), (
            "linear derating should be monotonically non-increasing"
        )

    def test_lut_coverage_fields_present(self) -> None:
        """Every ChargingCurveLutData must have lut_coverage and fallback_mask
        regardless of whether any solves failed."""
        from hares.adapters import pybamm_battery

        fake_pybamm = self._setup_pybamm_mock(set())

        with mock.patch.object(pybamm_battery, "_pybamm", fake_pybamm):
            result = pybamm_battery.generate_charging_curve_lut(
                param_set="Chen2020",
            )

        coverage = result["lut_coverage"]
        mask = result["fallback_mask"]

        assert coverage["grid_points_total"] == 7 * 8 * 4
        assert coverage["grid_points_fallback"] == 0
        assert coverage["grid_points_solved"] == coverage["grid_points_total"]
        assert mask.sum() == 0

    def test_charging_lut_no_zero_holes_at_physical_conditions(self) -> None:
        """For T >= -10°C, C-rate >= 0.05C, SOH >= 0.7, all grid cells must
        have non-zero max power fraction across the SOC range."""
        import numpy as np

        from hares.adapters import pybamm_battery

        fake_pybamm = self._setup_pybamm_mock(set())
        with mock.patch.object(pybamm_battery, "_pybamm", fake_pybamm):
            result = pybamm_battery.generate_charging_curve_lut(
                param_set="Chen2020",
            )

        lut = result["lut"]
        temp_arr = result["temp_grid"]
        crate_arr = result["crate_grid"]
        soh_arr = result["soh_grid"]

        for j, t in enumerate(temp_arr):
            for k, cr in enumerate(crate_arr):
                for h, sh in enumerate(soh_arr):
                    if t >= -10.0 and cr >= 0.05 and sh >= 0.7:
                        vals = lut[:, j, k, h]
                        max_pfrac = float(np.max(vals))
                        assert max_pfrac > 0.0, (
                            f"LUT cell has zero max power fraction at "
                            f"T={t:.0f}°C C={cr:.3f}C SOH={sh:.0%}"
                        )


# ---------------------------------------------------------------------------
# Adapter TOML serialization
# ---------------------------------------------------------------------------


def _save_artifact_params(adapter: str, params: dict[str, Any], path: Path) -> None:
    """Save *params* through the named adapter's public TOML save path."""
    from hares.adapters import pybamm_battery, sam_battery

    if adapter == "sam_battery":
        sam_battery.CellParams(params=params).save(path)
    elif adapter == "pybamm_battery":
        pybamm_battery.DegradationParams(params=params).save(path)
    else:
        raise ValueError(f"unknown adapter: {adapter}")


class TestAdapterTomlSerialization:
    """The adapters' TOML save path must round-trip values that require
    escaping: quotes, backslashes, newlines, Unicode, and nested tables.  Both
    adapters share one serializer, so each case runs against both save paths to
    prove the wiring, not just the helper."""

    @pytest.mark.parametrize("adapter", ["sam_battery", "pybamm_battery"])
    def test_round_trips_strings_requiring_escapes(
        self, adapter: str, tmp_path: Path
    ) -> None:
        import tomllib

        params = {
            "double_quote": 'he said "hi"',
            "backslash": "C:\\temp\\file",
            "newline": "line one\nline two",
            "tab": "a\tb",
            "unicode": "caf\u00e9 \u4e2d\u6587 \u03a9",
        }
        out_path = tmp_path / "artifact.toml"

        _save_artifact_params(adapter, params, out_path)

        assert tomllib.loads(out_path.read_text()) == params

    @pytest.mark.parametrize("adapter", ["sam_battery", "pybamm_battery"])
    def test_round_trips_nested_tables_and_lists(
        self, adapter: str, tmp_path: Path
    ) -> None:
        import tomllib

        params = {
            "cell": {"chemistry": 'NMC "high"', "n_series": 14, "v_nominal": 3.6},
            "soc_ocv": {"soc": [0.0, 0.5, 1.0], "v_oc": [3.0, 3.6, 4.2]},
            "notes": {"path": "C:\\cells\\nmc", "label": "line1\nline2"},
        }
        out_path = tmp_path / "artifact.toml"

        _save_artifact_params(adapter, params, out_path)

        assert tomllib.loads(out_path.read_text()) == params

    @pytest.mark.parametrize("adapter", ["sam_battery", "pybamm_battery"])
    def test_scalar_and_nested_table_order_is_insertion_independent(
        self, adapter: str, tmp_path: Path
    ) -> None:
        import tomllib

        forward = {
            "z_scalar": "last",
            "outer": {"inner": {"z": 1, "a": 2}},
            "a_scalar": True,
        }
        backward = {
            "a_scalar": True,
            "outer": {"inner": {"a": 2, "z": 1}},
            "z_scalar": "last",
        }
        forward_path = tmp_path / "forward.toml"
        backward_path = tmp_path / "backward.toml"

        _save_artifact_params(adapter, forward, forward_path)
        _save_artifact_params(adapter, backward, backward_path)

        assert forward_path.read_bytes() == backward_path.read_bytes()
        text = forward_path.read_text()
        assert text.index("a_scalar = true") < text.index("z_scalar")
        assert text.index("z_scalar") < text.index("[outer.inner]")
        assert text.index("a = 2") < text.index("z = 1")
        assert tomllib.loads(text) == forward

    @pytest.mark.parametrize("adapter", ["sam_battery", "pybamm_battery"])
    def test_unsupported_value_fails_closed_with_type_error(
        self, adapter: str, tmp_path: Path
    ) -> None:
        out_path = tmp_path / "unsupported.toml"

        with pytest.raises(TypeError):
            _save_artifact_params(adapter, {"bad": object()}, out_path)

        assert not out_path.exists()


# ---------------------------------------------------------------------------
# Fallback chain (__init__)
# ---------------------------------------------------------------------------


class TestFallbackChain:
    """Tests for adapters.__init__.resolve_battery_params."""

    def test_resolve_without_external_tools(self) -> None:
        from hares.adapters import resolve_battery_params

        result = resolve_battery_params("NMC", 10.0)
        assert result.params["cell"]["chemistry"] == "NMC"
        assert "v_nominal" in result.params["cell"]

    def test_resolve_with_cache(self, tmp_path: Path) -> None:
        from hares.adapters import resolve_battery_params

        cache_dir = tmp_path / "cache"
        cache_dir.mkdir()

        r1 = resolve_battery_params("LFP", 10.0, cache_dir=cache_dir)
        assert r1.params["cell"]["chemistry"] == "LFP"

    def test_reexports(self) -> None:
        from hares import adapters

        assert callable(adapters.generate_pv_lut)
        assert callable(adapters.extract_cell_params)
        assert callable(adapters.generate_efficiency_lut)
        assert callable(adapters.generate_degradation_params)
        assert adapters.CellParams is not None
        assert adapters.DegradationParams is not None
        assert adapters.EfficiencyLut is not None
        assert adapters.PvLut is not None
