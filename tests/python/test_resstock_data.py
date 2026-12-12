"""Tests for hares.data.resstock."""

from __future__ import annotations

import dataclasses
import io
import signal
import sys
import threading
import zipfile
from collections.abc import Callable
from pathlib import Path
from typing import Any
from unittest import mock

import polars as pl
import pyarrow.parquet as pq
import pytest

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _make_zip(hpxml_content: str = "", schedule_content: str = "") -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("home.xml", hpxml_content or _minimal_hpxml("G0800130"))
        zf.writestr("in.schedules.csv", schedule_content or "hour,value\n0,1.0\n")
    return buf.getvalue()


def _minimal_hpxml(fips: str) -> str:
    return (
        '<?xml version="1.0"?>'
        "<HPXML>"
        "<Building><ClimateandRiskZones><WeatherStation>"
        f"<Name>{fips}</Name>"
        "</WeatherStation></ClimateandRiskZones></Building>"
        "</HPXML>"
    )


def _make_metadata_parquet(
    bldg_ids: list[int],
    states: list[str] | None = None,
    weights: list[float] | None = None,
) -> bytes:
    n = len(bldg_ids)
    data: dict[str, list] = {
        "bldg_id": bldg_ids,
        "in.state": states or ["CO"] * n,
        "sample_weight": weights or [1.0] * n,
    }
    df = pl.DataFrame(data)
    buf = io.BytesIO()
    df.write_parquet(buf)
    return buf.getvalue()


# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------


# ---------------------------------------------------------------------------
# 1. Version config / URL construction
# ---------------------------------------------------------------------------


class TestVersionConfig:
    def test_v2024_1_zip_url(self):
        from hares.data.resstock import _version_config, _zip_url

        cfg = _version_config("2024.1")
        url = _zip_url(cfg, bldg_id=1, upgrade_id=0)
        assert "2024/resstock_dataset_2024.1/resstock_tmy3/" in url
        assert "bldg0000001-up00.zip" in url

    def test_v2024_2_zip_url(self):
        from hares.data.resstock import _version_config, _zip_url

        cfg = _version_config("2024.2")
        url = _zip_url(cfg, bldg_id=42, upgrade_id=0)
        assert "2024/resstock_tmy3_release_2/" in url
        assert "bldg0000042-up00.zip" in url
        assert "upgrade=0" in url

    def test_v2025_1_zip_url(self):
        from hares.data.resstock import _version_config, _zip_url

        cfg = _version_config("2025.1")
        url = _zip_url(cfg, bldg_id=7, upgrade_id=1)
        assert "2025/resstock_amy2018_release_1/" in url
        assert "bldg0000007-up01.zip" in url

    def test_v2025_1_metadata_baseline(self):
        from hares.data.resstock import _version_config, metadata_url

        cfg = _version_config("2025.1")
        url = metadata_url(cfg, upgrade_id=0)
        assert "upgrade0.parquet" in url
        assert "upgrade00" not in url  # NOT zero-padded for 2025.1

    def test_v2024_2_metadata_upgrade(self):
        from hares.data.resstock import _version_config, metadata_url

        cfg = _version_config("2024.2")
        url = metadata_url(cfg, upgrade_id=3)
        assert "upgrade03_metadata_and_annual_results.parquet" in url

    def test_weather_url_v2024_2(self):
        from hares.data.resstock import _version_config, _weather_url

        cfg = _version_config("2024.2")
        url = _weather_url(cfg, state="CO", fips="G0800130")
        assert "weather/state=CO/G0800130_TMY3.csv" in url

    def test_weather_url_v2025_1(self):
        from hares.data.resstock import _version_config, _weather_url

        cfg = _version_config("2025.1")
        url = _weather_url(cfg, state="CO", fips="G0800130")
        assert "weather/state=CO/G0800130_2018.csv" in url

    def test_invalid_version_raises(self):
        from hares.data.resstock import _version_config

        with pytest.raises(ValueError, match="Unknown ResStock version"):
            _version_config("9999.9")


# ---------------------------------------------------------------------------
# 2. ResStockBuilding dataclass
# ---------------------------------------------------------------------------


class TestResStockBuilding:
    def test_frozen(self):
        from hares.data.resstock import ResStockBuilding

        b = ResStockBuilding(
            bldg_id=1,
            sample_weight=1.0,
            hpxml_path=Path("/a.xml"),
            schedule_path=Path("/b.csv"),
            weather_path=Path("/c.csv"),
        )
        # Typed as Any: the static checker rejects an assignment to a frozen
        # field, and the runtime rejection is what this test pins.
        mutable_view: Any = b
        with pytest.raises(dataclasses.FrozenInstanceError):
            mutable_view.bldg_id = 99

    def test_fields_accessible(self):
        from hares.data.resstock import ResStockBuilding

        b = ResStockBuilding(1, 2.5, Path("/h.xml"), Path("/s.csv"), Path("/w.csv"))
        assert b.bldg_id == 1
        assert b.sample_weight == 2.5


# ---------------------------------------------------------------------------
# 3. fetch_resstock_building -- basic download + extract
# ---------------------------------------------------------------------------


class TestFetchResStockBuilding:
    def test_downloads_and_extracts(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_building

        zip_bytes = _make_zip()
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("fake EPW")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            result = fetch_resstock_building(1, version="2024.2", cache_dir=tmp_path)

        assert result.bldg_id == 1
        assert result.hpxml_path.exists()
        assert result.schedule_path.exists()
        assert result.hpxml_path.name == "home.xml"
        assert result.schedule_path.name == "in.schedules.csv"

    def test_returns_resstock_building_instance(self, tmp_path: Path):
        from hares.data.resstock import ResStockBuilding, fetch_resstock_building

        zip_bytes = _make_zip()
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("fake EPW")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            result = fetch_resstock_building(5, version="2024.2", cache_dir=tmp_path)

        assert isinstance(result, ResStockBuilding)

    def test_sample_weight_is_one(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_building

        zip_bytes = _make_zip()
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("fake EPW")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            result = fetch_resstock_building(1, cache_dir=tmp_path)

        assert result.sample_weight == 1.0

    def test_uses_cache_on_second_call(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_building

        zip_bytes = _make_zip()
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("fake EPW")
        download_calls: list[str] = []

        def recording_download(url: str, dest: Path) -> None:
            download_calls.append(url)
            _fake_download(zip_bytes, tmp_path)(url, dest)

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=recording_download,
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            fetch_resstock_building(1, cache_dir=tmp_path)
            fetch_resstock_building(1, cache_dir=tmp_path)

        # ZIP download should only happen once
        zip_urls = [u for u in download_calls if u.endswith(".zip")]
        assert len(zip_urls) == 1

    def test_weather_override_skips_weather_download(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_building

        zip_bytes = _make_zip()
        weather_file = tmp_path / "my_weather.epw"
        weather_file.write_text("EPW data")
        download_calls: list[str] = []

        def recording_download(url: str, dest: Path) -> None:
            download_calls.append(url)
            _fake_download(zip_bytes, tmp_path)(url, dest)

        with mock.patch(
            "hares.data.resstock._download_file", side_effect=recording_download
        ):
            result = fetch_resstock_building(
                1,
                cache_dir=tmp_path,
                weather_override=weather_file,
            )

        assert result.weather_path == weather_file
        # No weather CSV download attempted
        weather_urls = [u for u in download_calls if ".csv" in u and "weather" in u]
        assert len(weather_urls) == 0

    def test_weather_downloaded_from_hpxml(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_building

        zip_bytes = _make_zip(hpxml_content=_minimal_hpxml("G0800130"))

        # V2024.2 uses EPW format (TMY3) -- weather is fetched via get_epw_for_fips
        dummy_epw = tmp_path / "weather" / "BuildStock_TMY3_FIPS" / "G0800130.epw"
        dummy_epw.parent.mkdir(parents=True, exist_ok=True)
        dummy_epw.write_text("fake EPW data")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            result = fetch_resstock_building(1, version="2024.2", cache_dir=tmp_path)

        assert result.weather_path.suffix == ".epw"
        assert "G0800130" in result.weather_path.name

    def test_upgrade_id_in_url(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_building

        zip_bytes = _make_zip()
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("fake EPW")
        captured_urls: list[str] = []

        def recording_download(url: str, dest: Path) -> None:
            captured_urls.append(url)
            _fake_download(zip_bytes, tmp_path)(url, dest)

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=recording_download,
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            fetch_resstock_building(1, upgrade_id=3, cache_dir=tmp_path)

        zip_urls = [u for u in captured_urls if u.endswith(".zip")]
        assert "upgrade=3" in zip_urls[0]
        assert "up03.zip" in zip_urls[0]

    def _write_metadata(
        self, tmp_path: Path, bldg_ids: list[int], weights: list[float]
    ) -> Path:
        p = tmp_path / "metadata.parquet"
        p.write_bytes(_make_metadata_parquet(bldg_ids, weights=weights))
        return p

    def test_fetch_resstock_building_with_metadata_weight(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_building

        meta = self._write_metadata(tmp_path, [1, 7], weights=[9.0, 33.3])
        zip_bytes = _make_zip()
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("fake EPW")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            result = fetch_resstock_building(
                7, version="2024.2", cache_dir=tmp_path, metadata_path=meta
            )

        assert result.sample_weight == pytest.approx(33.3)

    def test_fetch_resstock_building_weight_override(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_building

        # Metadata says 33.3, but an explicit sample_weight must take precedence.
        meta = self._write_metadata(tmp_path, [7], weights=[33.3])
        zip_bytes = _make_zip()
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("fake EPW")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            result = fetch_resstock_building(
                7,
                version="2024.2",
                cache_dir=tmp_path,
                metadata_path=meta,
                sample_weight=5.0,
            )

        assert result.sample_weight == pytest.approx(5.0)

    def test_fetch_resstock_building_no_metadata_warns(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_building

        zip_bytes = _make_zip()
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("fake EPW")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
            pytest.warns(UserWarning, match="sample_weight defaults"),
        ):
            result = fetch_resstock_building(1, version="2024.2", cache_dir=tmp_path)

        assert result.sample_weight == 1.0

    def test_fetch_resstock_building_weight_matches_fleet(self, tmp_path: Path):
        from hares.data.resstock import (
            fetch_resstock_building,
            fetch_resstock_fleet,
        )

        meta = self._write_metadata(tmp_path, [1, 7], weights=[9.0, 33.3])
        zip_bytes = _make_zip()
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("fake EPW")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            single = fetch_resstock_building(
                7, version="2024.2", cache_dir=tmp_path / "single", metadata_path=meta
            )
            # Force the synchronous fallback so weight resolution is exercised
            # deterministically regardless of the optional httpx dependency.
            with mock.patch.dict(sys.modules, {"httpx": None, "boto3": None}):
                fleet = fetch_resstock_fleet(
                    meta,
                    bldg_ids=[7],
                    version="2024.2",
                    cache_dir=tmp_path / "fleet",
                )

        assert len(fleet) == 1
        assert single.sample_weight == pytest.approx(fleet[0].sample_weight)
        assert single.sample_weight == pytest.approx(33.3)


# ---------------------------------------------------------------------------
# 4. fetch_resstock_fleet
# ---------------------------------------------------------------------------


@pytest.mark.slow
class TestFetchResStockFleet:
    def _metadata_file(self, tmp_path: Path, bldg_ids: list[int], **kwargs) -> Path:
        data = _make_metadata_parquet(bldg_ids, **kwargs)
        p = tmp_path / "metadata.parquet"
        p.write_bytes(data)
        return p

    def test_returns_n_buildings(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_fleet

        meta = self._metadata_file(tmp_path, list(range(1, 11)))

        with mock.patch(
            "hares.data.resstock.fetch_resstock_building",
            side_effect=_fake_fleet_building(tmp_path),
        ):
            results = fetch_resstock_fleet(meta, n_buildings=3, cache_dir=tmp_path)

        assert len(results) == 3

    def test_returns_explicit_bldg_ids(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_fleet

        meta = self._metadata_file(tmp_path, [1, 2, 3, 4, 5])

        with mock.patch(
            "hares.data.resstock.fetch_resstock_building",
            side_effect=_fake_fleet_building(tmp_path),
        ):
            results = fetch_resstock_fleet(meta, bldg_ids=[2, 4], cache_dir=tmp_path)

        returned_ids = {r.bldg_id for r in results}
        assert returned_ids == {2, 4}

    def test_filter_by_state(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_fleet

        meta = self._metadata_file(
            tmp_path,
            [1, 2, 3, 4],
            states=["CO", "CA", "CO", "TX"],
        )

        with mock.patch(
            "hares.data.resstock.fetch_resstock_building",
            side_effect=_fake_fleet_building(tmp_path),
        ):
            results = fetch_resstock_fleet(
                meta,
                filter={"in.state": "CO"},
                cache_dir=tmp_path,
            )

        assert len(results) == 2
        assert all(r.bldg_id in (1, 3) for r in results)

    def test_filter_then_n_buildings(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_fleet

        meta = self._metadata_file(
            tmp_path,
            list(range(1, 11)),
            states=["CO"] * 7 + ["CA"] * 3,
        )

        with mock.patch(
            "hares.data.resstock.fetch_resstock_building",
            side_effect=_fake_fleet_building(tmp_path),
        ):
            results = fetch_resstock_fleet(
                meta,
                filter={"in.state": "CO"},
                n_buildings=3,
                cache_dir=tmp_path,
            )

        assert len(results) == 3

    def test_sample_weights_from_metadata(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_fleet

        meta = self._metadata_file(
            tmp_path,
            [10, 20],
            weights=[42.5, 17.3],
        )

        with mock.patch(
            "hares.data.resstock.fetch_resstock_building",
            side_effect=_fake_fleet_building(tmp_path),
        ):
            results = fetch_resstock_fleet(meta, bldg_ids=[10, 20], cache_dir=tmp_path)

        by_id = {r.bldg_id: r for r in results}
        assert by_id[10].sample_weight == pytest.approx(42.5)
        assert by_id[20].sample_weight == pytest.approx(17.3)

    def test_bldg_ids_and_n_buildings_mutually_exclusive(self, tmp_path: Path):
        from hares.data.resstock import fetch_resstock_fleet

        meta = self._metadata_file(tmp_path, [1, 2])
        with pytest.raises(ValueError, match="at most one"):
            fetch_resstock_fleet(meta, bldg_ids=[1], n_buildings=1, cache_dir=tmp_path)


# ---------------------------------------------------------------------------
# 4b. Lazy metadata scans
# ---------------------------------------------------------------------------


def _write_row_group_metadata(
    path: Path,
    bldg_ids: list[int],
    states: list[str],
    weights: list[float],
) -> Path:
    """Write a metadata parquet with one row group per 100 rows and per-chunk
    statistics, so a predicate can prune a whole row group."""
    df = pl.DataFrame(
        {
            "bldg_id": bldg_ids,
            "in.state": states,
            "in.sample_weight": weights,
            "unused_payload": [f"payload-{i}" for i in range(len(bldg_ids))],
        }
    )
    df.write_parquet(path, row_group_size=100, compression="zstd", statistics=True)
    return path


def _corrupt_parquet_columns(
    path: Path, columns: list[str], row_groups: list[int] | None = None
) -> None:
    """Corrupt the compressed bytes of the named columns' chunks in place.

    Parquet addresses each column chunk by (row group, column), so
    corrupting a chunk leaves the footer and every other chunk readable. A
    reader that decodes a corrupted chunk raises a Parquet error; a reader
    that projects around the column or prunes the row group does not.
    """
    with pq.ParquetFile(path) as pf:
        names = list(pf.schema_arrow.names)
        rgs = list(range(pf.metadata.num_row_groups)) if row_groups is None else row_groups
        spans: list[tuple[int, int]] = []
        for name in columns:
            col_idx = names.index(name)
            for rg_idx in rgs:
                chunk = pf.metadata.row_group(rg_idx).column(col_idx)
                start = (
                    chunk.dictionary_page_offset
                    if chunk.dictionary_page_offset is not None
                    else chunk.data_page_offset
                )
                spans.append((start, chunk.total_compressed_size))

    raw = bytearray(path.read_bytes())
    for start, size in spans:
        for i in range(start, start + size):
            raw[i] ^= 0xFF
    path.write_bytes(bytes(raw))


def _corrupted_two_row_group_metadata(path: Path) -> Path:
    """200 buildings in two row groups, with RG1's weight and both row groups'
    unused column corrupted: a reader that touches them fails."""
    n = 200
    _write_row_group_metadata(
        path,
        bldg_ids=list(range(1, n + 1)),
        states=["CO"] * 100 + ["TX"] * 100,
        weights=[float(i) for i in range(1, n + 1)],
    )
    _corrupt_parquet_columns(path, ["unused_payload"], row_groups=[0, 1])
    _corrupt_parquet_columns(path, ["in.sample_weight"], row_groups=[1])
    return path


class TestResStockMetadataLazyRead:
    """The metadata lookups read the Parquet footer, then only the columns and
    row groups a lookup needs, never the whole multi-hundred-column table.

    A corrupt column chunk is the observable stand-in for "this data was
    read": the footer and every other chunk stay intact, so a lookup that
    projects around the corrupted column or prunes its row group succeeds,
    while an eager read of the whole table fails.
    """

    def test_conflicting_selection_arguments_fail_before_opening_metadata(
        self, tmp_path: Path
    ):
        """Conflicting selection arguments are rejected even if the path is absent."""
        from hares.data.resstock import fetch_resstock_fleet

        with pytest.raises(ValueError, match="at most one"):
            fetch_resstock_fleet(
                tmp_path / "missing.parquet",
                bldg_ids=[1],
                n_buildings=1,
                cache_dir=tmp_path,
            )

    def test_weight_column_error_comes_from_the_footer_alone(self, tmp_path: Path):
        """A parquet with no weight column is rejected from the footer, before
        any (here corrupted) data page is decoded."""
        from hares.data.resstock import _lookup_sample_weight, fetch_resstock_fleet

        meta = tmp_path / "unweighted.parquet"
        pl.DataFrame(
            {
                "bldg_id": [1, 2],
                "in.state": ["CO", "CO"],
                "extra": [1.0, 2.0],
            }
        ).write_parquet(meta, row_group_size=1, compression="zstd", statistics=True)
        _corrupt_parquet_columns(meta, ["bldg_id", "in.state", "extra"])

        with pytest.raises(pl.exceptions.ComputeError):
            pl.read_parquet(meta)

        with pytest.raises(ValueError, match="sample-weight") as excinfo:
            _lookup_sample_weight(meta, 1)
        assert "bldg_id" in str(excinfo.value)
        assert excinfo.type.__name__ == "ResStockMetadataError"

        with pytest.raises(ValueError, match="sample-weight") as excinfo:
            fetch_resstock_fleet(meta, bldg_ids=[1], cache_dir=tmp_path)
        assert excinfo.type.__name__ == "ResStockMetadataError"

    def test_missing_weight_column_is_reported_before_missing_id_column(self, tmp_path: Path):
        """A parquet omitting both weight and ID columns reports the missing
        weight column first, matching the schema resolution order."""
        from hares.data.resstock import _lookup_sample_weight, fetch_resstock_fleet

        meta = tmp_path / "no_weight_no_id.parquet"
        pl.DataFrame({"in.state": ["CO", "TX"], "label": ["a", "b"]}).write_parquet(meta)

        with pytest.raises(ValueError, match="sample-weight") as excinfo:
            _lookup_sample_weight(meta, 1)
        assert excinfo.type.__name__ == "ResStockMetadataError"

        with pytest.raises(ValueError, match="sample-weight") as excinfo:
            fetch_resstock_fleet(meta, bldg_ids=[1], cache_dir=tmp_path)
        assert excinfo.type.__name__ == "ResStockMetadataError"

    def test_single_lookup_projects_around_corruption_and_prunes_row_groups(
        self, tmp_path: Path
    ):
        """Looking up id 42 reads only the weight column of row group 0: the
        corrupted unused column is unprojected and RG1 is pruned."""
        from hares.data.resstock import _lookup_sample_weight

        meta = _corrupted_two_row_group_metadata(tmp_path / "metadata.parquet")

        with pytest.raises(pl.exceptions.ComputeError):
            pl.read_parquet(meta)

        assert _lookup_sample_weight(meta, 42) == pytest.approx(42.0)

        with pytest.raises(ValueError, match="building 999") as excinfo:
            _lookup_sample_weight(meta, 999)
        assert excinfo.type.__name__ == "ResStockMetadataError"

    def test_fleet_projects_and_pushes_predicates_into_the_scan(self, tmp_path: Path):
        """The fleet validates IDs from the ID column alone, then reads only
        the weight column of row groups the requested id or filter matches."""
        from hares.data import resstock

        meta = _corrupted_two_row_group_metadata(tmp_path / "metadata.parquet")
        fake = _fake_fleet_building(tmp_path)

        with mock.patch.object(resstock, "fetch_resstock_building", side_effect=fake):
            by_id = resstock.fetch_resstock_fleet(meta, bldg_ids=[42], cache_dir=tmp_path)
            by_state = resstock.fetch_resstock_fleet(
                meta, filter={"in.state": "CO"}, n_buildings=3, cache_dir=tmp_path
            )

        assert [b.bldg_id for b in by_id] == [42]
        assert by_id[0].sample_weight == pytest.approx(42.0)
        assert len(by_state) == 3
        assert all(1 <= b.bldg_id <= 100 for b in by_state)
        assert all(b.sample_weight == pytest.approx(float(b.bldg_id)) for b in by_state)

    def test_sampling_matches_the_eager_selection(self, tmp_path: Path):
        """The lazy selection applies the same deterministic seed-0 sample as
        an eager filter-then-sample over the whole table."""
        from hares.data import resstock

        n = 200
        meta = _write_row_group_metadata(
            tmp_path / "metadata.parquet",
            bldg_ids=list(range(1, n + 1)),
            states=["CO"] * 100 + ["TX"] * 100,
            weights=[float(i) for i in range(1, n + 1)],
        )
        expected = (
            pl.read_parquet(meta)
            .filter(pl.col("in.state") == "CO")
            .sample(n=5, shuffle=True, seed=0)["bldg_id"]
            .to_list()
        )

        fake = _fake_fleet_building(tmp_path)
        with mock.patch.object(resstock, "fetch_resstock_building", side_effect=fake):
            results = resstock.fetch_resstock_fleet(
                meta, filter={"in.state": "CO"}, n_buildings=5, cache_dir=tmp_path
            )

        assert [b.bldg_id for b in results] == expected

    @pytest.mark.parametrize("dtype", [pl.Int32, pl.Int64, pl.UInt32, pl.UInt64])
    def test_fallback_integer_id_column_is_used(self, tmp_path: Path, dtype):
        """With no named ID column, a supported 32- or 64-bit integer column is
        the building id and a smaller integer column before it is not."""
        from hares.data.resstock import _lookup_sample_weight

        meta = tmp_path / "fallback.parquet"
        pl.DataFrame(
            {
                "in.sample_weight": [10.0, 20.0, 30.0],
                "small_count": pl.Series([1, 2, 3], dtype=pl.Int8),
                "not_the_id": pl.Series([7, 8, 9], dtype=dtype),
            }
        ).write_parquet(meta)

        assert _lookup_sample_weight(meta, 8) == pytest.approx(20.0)

    @pytest.mark.parametrize("dtype", [pl.Int8, pl.Int16, pl.UInt8, pl.UInt16])
    def test_small_integer_columns_are_not_id_candidates(self, tmp_path: Path, dtype):
        """A metadata table whose only integer columns are 8- or 16-bit has no
        usable building id, and says so instead of picking one."""
        from hares.data.resstock import _lookup_sample_weight

        meta = tmp_path / "small.parquet"
        pl.DataFrame(
            {
                "in.sample_weight": [10.0, 20.0],
                "small_count": pl.Series([1, 2], dtype=dtype),
            }
        ).write_parquet(meta)

        with pytest.raises(ValueError, match="Cannot find building ID column"):
            _lookup_sample_weight(meta, 1)

    def test_negative_id_against_an_unsigned_id_column_is_not_found(self, tmp_path: Path):
        """A negative id cannot match an unsigned building id: both lookups
        report it absent rather than reading the wrong row."""
        from hares.data.resstock import _lookup_sample_weight, fetch_resstock_fleet

        meta = tmp_path / "unsigned.parquet"
        pl.DataFrame(
            {
                "bldg_id": pl.Series([1, 2, 3], dtype=pl.UInt32),
                "in.sample_weight": [10.0, 20.0, 30.0],
            }
        ).write_parquet(meta)

        with pytest.raises(ValueError, match="building -1") as excinfo:
            _lookup_sample_weight(meta, -1)
        assert excinfo.type.__name__ == "ResStockMetadataError"

        with pytest.raises(ValueError, match=r"buildings \[-1\]") as excinfo:
            fetch_resstock_fleet(meta, bldg_ids=[-1], cache_dir=tmp_path)
        assert excinfo.type.__name__ == "ResStockMetadataError"

    def test_metadata_path_with_glob_characters_is_read_literally(self, tmp_path: Path):
        """A local parquet path names one file even when its name contains brackets."""
        from hares.data.resstock import _lookup_sample_weight

        meta = tmp_path / "metadata[1].parquet"
        pl.DataFrame(
            {"bldg_id": [1, 2], "in.sample_weight": [10.0, 20.0]}
        ).write_parquet(meta)

        assert _lookup_sample_weight(meta, 2) == pytest.approx(20.0)

    def test_out_of_range_requested_id_is_named_absent(self, tmp_path: Path):
        """An integer outside the metadata ID dtype's range is still simply absent."""
        from hares.data.resstock import fetch_resstock_fleet

        meta = tmp_path / "metadata.parquet"
        pl.DataFrame(
            {"bldg_id": [1, 2], "in.sample_weight": [10.0, 20.0]}
        ).write_parquet(meta)
        missing_id = 2**63

        with pytest.raises(ValueError, match=rf"buildings \[{missing_id}\]") as excinfo:
            fetch_resstock_fleet(meta, bldg_ids=[missing_id], cache_dir=tmp_path)

        assert excinfo.type.__name__ == "ResStockMetadataError"

    def test_empty_bldg_ids_fetches_nothing(self, tmp_path: Path):
        """An explicitly empty request selects no buildings and fetches none."""
        from hares.data import resstock

        meta = tmp_path / "metadata.parquet"
        pl.DataFrame(
            {"bldg_id": [1, 2], "in.sample_weight": [10.0, 20.0]}
        ).write_parquet(meta)

        fake = _fake_fleet_building(tmp_path)
        with mock.patch.object(
            resstock, "fetch_resstock_building", side_effect=fake
        ) as fetch:
            results = resstock.fetch_resstock_fleet(meta, bldg_ids=[], cache_dir=tmp_path)

        assert results == []
        fetch.assert_not_called()

    def test_duplicate_ids_fail_before_a_missing_filter_column(self, tmp_path: Path):
        """Whole-file ID integrity runs before the filter is evaluated, so a
        duplicate id is reported even when the filter column does not exist."""
        from hares.data import resstock

        meta = tmp_path / "duplicate.parquet"
        pl.DataFrame(
            {
                "bldg_id": [1, 2, 1],
                "in.sample_weight": [10.0, 20.0, 30.0],
            }
        ).write_parquet(meta)

        with pytest.raises(ValueError, match="appear more than once") as excinfo:
            resstock.fetch_resstock_fleet(meta, filter={"nope": "x"}, cache_dir=tmp_path)
        assert excinfo.type.__name__ == "ResStockMetadataError"

    def test_absent_ids_fail_before_a_missing_filter_column(self, tmp_path: Path):
        """Requested-ID validation names absent IDs before filter evaluation."""
        from hares.data import resstock

        meta = tmp_path / "metadata.parquet"
        pl.DataFrame(
            {"bldg_id": [1, 2], "in.sample_weight": [10.0, 20.0]}
        ).write_parquet(meta)

        with pytest.raises(ValueError, match=r"buildings \[999\]") as excinfo:
            resstock.fetch_resstock_fleet(
                meta, bldg_ids=[999], filter={"nope": "x"}, cache_dir=tmp_path
            )

        assert excinfo.type.__name__ == "ResStockMetadataError"

    def test_missing_filter_column_is_reported_by_the_scan(self, tmp_path: Path):
        """A filter on a column the metadata lacks surfaces the Parquet
        engine's column error instead of silently selecting everything."""
        from hares.data import resstock

        meta = tmp_path / "metadata.parquet"
        pl.DataFrame(
            {"bldg_id": [1, 2], "in.sample_weight": [10.0, 20.0]}
        ).write_parquet(meta)

        with pytest.raises(pl.exceptions.ColumnNotFoundError):
            resstock.fetch_resstock_fleet(meta, filter={"nope": "x"}, cache_dir=tmp_path)


# ---------------------------------------------------------------------------
# 5. Fallback to urllib (no httpx, no boto3)
# ---------------------------------------------------------------------------


class TestFallbackToUrllib:
    def test_urllib_fallback(self, tmp_path: Path):
        """_try_download falls back to urllib when httpx/boto3 are absent."""
        from hares.data.resstock import _try_download

        zip_bytes = _make_zip()
        dest = tmp_path / "out.zip"

        fake_resp = io.BytesIO(zip_bytes)
        fake_resp.read = fake_resp.read  # already has .read

        class _FakeUrllibCtx:
            def __enter__(self):
                return fake_resp

            def __exit__(self, *_):
                pass

        with (
            mock.patch.dict(sys.modules, {"httpx": None, "boto3": None}),
            mock.patch("urllib.request.urlopen", return_value=_FakeUrllibCtx()),
        ):
            _try_download("https://example.com/test.zip", dest)

        assert dest.exists()
        assert dest.stat().st_size > 0

    def test_urllib_fallback_bounds_a_stalled_download(self, tmp_path: Path):
        """The urllib fallback gets the same timeout as the httpx client."""
        from hares.data import resstock

        with (
            mock.patch.dict(sys.modules, {"httpx": None, "boto3": None}),
            mock.patch("urllib.request.urlopen", return_value=io.BytesIO(b"")) as urlopen,
        ):
            resstock._try_download("https://example.com/test.zip", tmp_path / "out.zip")

        assert urlopen.call_args.kwargs["timeout"] == resstock._DOWNLOAD_TIMEOUT_S


# ---------------------------------------------------------------------------
# 6. HPXML weather station parsing
# ---------------------------------------------------------------------------


class TestParseWeatherStation:
    def test_parses_fips_code(self, tmp_path: Path):
        from hares.data.resstock import _parse_weather_station

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_minimal_hpxml("G0800130"))
        result = _parse_weather_station(hpxml)
        assert result == ("CO", "G0800130")

    def test_returns_none_for_unknown_fips(self, tmp_path: Path):
        from hares.data.resstock import _parse_weather_station

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_minimal_hpxml("UNKNOWN_STATION"))
        result = _parse_weather_station(hpxml)
        assert result is None

    def test_returns_none_for_missing_element(self, tmp_path: Path):
        from hares.data.resstock import _parse_weather_station

        hpxml = tmp_path / "home.xml"
        hpxml.write_text("<HPXML><Building/></HPXML>")
        result = _parse_weather_station(hpxml)
        assert result is None

    def test_returns_none_for_bad_xml(self, tmp_path: Path):
        from hares.data.resstock import _parse_weather_station

        hpxml = tmp_path / "home.xml"
        hpxml.write_text("not xml at all <<<")
        result = _parse_weather_station(hpxml)
        assert result is None


# ---------------------------------------------------------------------------
# 7. ResStockVersion enum
# ---------------------------------------------------------------------------


class TestResStockVersion:
    def test_values(self):
        from hares.data.resstock import ResStockVersion

        assert ResStockVersion.V2024_1.value == "2024.1"
        assert ResStockVersion.V2024_2.value == "2024.2"
        assert ResStockVersion.V2025_1.value == "2025.1"

    def test_default_version_is_2024_2(self):
        import inspect

        from hares.data.resstock import fetch_resstock_building

        sig = inspect.signature(fetch_resstock_building)
        assert sig.parameters["version"].default == "2024.2"

    def test_string_representation_is_stable(self):
        from hares.data.resstock import ResStockVersion

        member = ResStockVersion.V2024_2
        assert str(member) == "ResStockVersion.V2024_2"
        assert format(member, ">30") == f"{'ResStockVersion.V2024_2':>30}"


class TestWeatherFormat:
    def test_string_representation_is_stable(self):
        from hares.data.resstock import WeatherFormat

        member = WeatherFormat.EPW
        assert str(member) == "WeatherFormat.EPW"
        assert format(member, ">20") == f"{'WeatherFormat.EPW':>20}"


# ---------------------------------------------------------------------------
# Internal mock helpers
# ---------------------------------------------------------------------------


def _fake_download(zip_bytes: bytes, tmp_path: Path):
    """Return a side_effect that writes zip_bytes to dest for .zip URLs
    and an empty CSV for .csv URLs."""

    def _inner(url: str, dest: Path) -> None:
        dest.parent.mkdir(parents=True, exist_ok=True)
        if url.endswith(".zip"):
            dest.write_bytes(zip_bytes)
        else:
            dest.write_text("fake,weather\n0,0\n")

    return _inner


def _fake_fleet_building(tmp_path: Path):
    """Return a side_effect for fetch_resstock_building that creates fake files."""
    from hares.data.resstock import ResStockBuilding

    def _inner(
        bldg_id: int,
        version: str = "2024.2",
        upgrade_id: int = 0,
        cache_dir: Path | None = None,
        weather_override: Path | None = None,
        weather_format=None,
        sample_weight: float | None = None,
        **kwargs: object,
    ) -> ResStockBuilding:
        bdir = (
            (cache_dir or tmp_path)
            / version
            / f"upgrade={upgrade_id}"
            / f"bldg{bldg_id:07d}"
        )
        bdir.mkdir(parents=True, exist_ok=True)
        h = bdir / "home.xml"
        s = bdir / "in.schedules.csv"
        w = bdir / "weather.csv"
        h.write_text(_minimal_hpxml("G0800130"))
        s.write_text("hour,val\n0,1\n")
        w.write_text("weather\n")
        return ResStockBuilding(
            bldg_id=bldg_id,
            sample_weight=1.0 if sample_weight is None else sample_weight,
            hpxml_path=h,
            schedule_path=s,
            weather_path=w,
        )

    return _inner


def _zip_serving_download(
    zip_by_url: dict[str, bytes], calls: list[str]
) -> Callable[[str, Path], None]:
    """Return a ``_download_file`` stand-in writing the ZIP bytes for *url*.

    Recording every requested URL in *calls* lets a test assert which downloads
    actually happened, while an unmapped URL fails loudly instead of returning
    stale bytes.
    """

    def _download(url: str, dest: Path) -> None:
        calls.append(url)
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(zip_by_url[url])

    return _download


def _untyped(fn: Callable[..., object]) -> Callable[..., object]:
    """Return *fn* viewed as an untyped callable.

    The fail-closed validators exist for callers the type checker never sees
    (untyped Python, dynamic dispatch), so their wiring is exercised by calling
    each entry point the way such a caller would.
    """
    return fn


def _is_lock_free_for_other_thread(lock: threading.RLock) -> bool:
    """Return True if another thread can immediately acquire *lock*."""
    acquired: list[bool] = []

    def try_acquire() -> None:
        got = lock.acquire(blocking=False)
        if got:
            lock.release()
        acquired.append(got)

    thread = threading.Thread(target=try_acquire)
    thread.start()
    thread.join(timeout=5.0)
    assert not thread.is_alive()
    return acquired[0]


class _ObservingRLock:
    """RLock wrapper that signals once a contended timed acquire slice completes."""

    def __init__(
        self,
        inner: threading.RLock,
        *,
        on_wait_slice: threading.Event,
    ) -> None:
        self._inner = inner
        self._on_wait_slice = on_wait_slice
        self.acquire_calls = 0

    def acquire(self, blocking: bool = True, timeout: float = -1) -> bool:
        self.acquire_calls += 1
        acquired = self._inner.acquire(blocking=blocking, timeout=timeout)
        if not acquired:
            self._on_wait_slice.set()
        return acquired

    def release(self) -> None:
        self._inner.release()


class _InterruptAfterAcquireRLock:
    """RLock wrapper whose acquire() takes the lock and raises KeyboardInterrupt."""

    def __init__(self, inner: threading.RLock) -> None:
        self._inner = inner
        self.acquire_calls = 0

    def acquire(self, blocking: bool = True, timeout: float = -1) -> bool:
        self.acquire_calls += 1
        assert self._inner.acquire(blocking=blocking, timeout=timeout)
        raise KeyboardInterrupt

    def release(self) -> None:
        self._inner.release()


def _start_sigint_on_event(
    trigger: threading.Event, stop: threading.Event
) -> threading.Thread:
    """Start a thread that sends SIGINT to the main thread once *trigger* is set."""

    def send_sigint() -> None:
        if trigger.wait(timeout=5.0) and not stop.is_set():
            signal.raise_signal(signal.SIGINT)

    thread = threading.Thread(target=send_sigint)
    thread.start()
    return thread


# ---------------------------------------------------------------------------
# 8. Climate zone extraction and zone validation
# ---------------------------------------------------------------------------


def _make_hpxml_with_zone(zone: str) -> str:
    return (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">'
        "<Building>"
        "<BuildingDetails>"
        "<ClimateandRiskZones>"
        "<ClimateZoneIECC>"
        "<Year>2006</Year>"
        f"<ClimateZone>{zone}</ClimateZone>"
        "</ClimateZoneIECC>"
        "</ClimateandRiskZones>"
        "</BuildingDetails>"
        "</Building>"
        "</HPXML>"
    )


def _make_epw_file(path: Path, state: str) -> None:
    path.write_text(f"LOCATION,Test,{state},USA,TMY3,999999,39.7,-104.9,-7.0,1600.0")


class TestClimateZoneExtraction:
    def test_parses_iecc_zone(self, tmp_path: Path):
        from hares.data.resstock import _parse_climate_zone

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_make_hpxml_with_zone("5B"))
        result = _parse_climate_zone(hpxml)
        assert result == "5B"

    def test_parses_iecc_zone_2a(self, tmp_path: Path):
        from hares.data.resstock import _parse_climate_zone

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_make_hpxml_with_zone("2A"))
        result = _parse_climate_zone(hpxml)
        assert result == "2A"

    def test_returns_none_for_missing_zone(self, tmp_path: Path):
        from hares.data.resstock import _parse_climate_zone

        hpxml = tmp_path / "home.xml"
        hpxml.write_text("<HPXML><Building/></HPXML>")
        result = _parse_climate_zone(hpxml)
        assert result is None

    def test_returns_none_for_bad_xml(self, tmp_path: Path):
        from hares.data.resstock import _parse_climate_zone

        hpxml = tmp_path / "home.xml"
        hpxml.write_text("not xml <<<")
        result = _parse_climate_zone(hpxml)
        assert result is None


class TestExtractEpwState:
    def test_extracts_co(self, tmp_path: Path):
        from hares.data.resstock import _extract_epw_state

        epw = tmp_path / "weather.epw"
        _make_epw_file(epw, "CO")
        result = _extract_epw_state(epw)
        assert result == "CO"

    def test_returns_none_for_non_epw_extension(self, tmp_path: Path):
        from hares.data.resstock import _extract_epw_state

        csv = tmp_path / "weather.csv"
        csv.write_text("some,data")
        result = _extract_epw_state(csv)
        assert result is None

    def test_returns_none_for_missing_file(self, tmp_path: Path):
        from hares.data.resstock import _extract_epw_state

        result = _extract_epw_state(tmp_path / "nonexistent.epw")
        assert result is None


class TestValidateZoneForState:
    def test_match_co_zone5(self):
        from hares.data.resstock import _validate_zone_for_state

        # Zone 5B is valid for CO — should not raise or warn.
        _validate_zone_for_state("5B", "CO")

    def test_match_fl_zone1(self):
        from hares.data.resstock import _validate_zone_for_state

        # Zone 1A is valid for FL — should not raise or warn.
        _validate_zone_for_state("1A", "FL")

    def test_mismatch_warns_close_zone(self):
        from hares.data.resstock import _validate_zone_for_state

        # Zone 3A in MN (valid zones: 6, 7) — diff=3, should warn not raise.
        with pytest.warns(UserWarning, match="Building IECC zone"):
            _validate_zone_for_state("3A", "MN")

    def test_mismatch_raises_far_zone(self):
        from hares.data.resstock import _validate_zone_for_state

        # Zone 1A in MN (valid zones: 6, 7) — diff>=4, should raise ValueError.
        with pytest.raises(ValueError, match="incompatible"):
            _validate_zone_for_state("1A", "MN")

    def test_unknown_state_skips(self):
        from hares.data.resstock import _validate_zone_for_state

        # Unknown state abbreviation — should not raise or warn.
        _validate_zone_for_state("5B", "ZZ")

    def test_invalid_zone_format_skips(self):
        from hares.data.resstock import _validate_zone_for_state

        # Zone that doesn't start with a number — should skip silently.
        _validate_zone_for_state("ABC", "CO")


class TestValidateZoneForWeatherPath:
    def test_epw_match_passes(self, tmp_path: Path):
        from hares.data.resstock import _validate_zone_for_weather_path

        epw = tmp_path / "weather.epw"
        _make_epw_file(epw, "CO")
        # Zone 5B is valid for CO — should not raise or warn.
        _validate_zone_for_weather_path("5B", epw)

    def test_epw_mismatch_warns(self, tmp_path: Path):
        from hares.data.resstock import _validate_zone_for_weather_path

        epw = tmp_path / "weather.epw"
        _make_epw_file(epw, "CO")
        # Zone 2A is not valid for CO (diff=3<4) — should warn.
        with pytest.warns(UserWarning, match="Building IECC zone"):
            _validate_zone_for_weather_path("2A", epw)

    def test_non_epw_skips(self, tmp_path: Path):
        from hares.data.resstock import _validate_zone_for_weather_path

        csv = tmp_path / "weather.csv"
        csv.write_text("some,data")
        # Non-EPW file — should be silently skipped.
        _validate_zone_for_weather_path("1A", csv)


# ---------------------------------------------------------------------------
# 9. Download retry / exponential backoff
# ---------------------------------------------------------------------------


class _FakeHTTPStatusError(Exception):
    """Mimics httpx.HTTPStatusError: an error carrying a response status code."""

    def __init__(self, status_code: int) -> None:
        super().__init__(f"HTTP {status_code}")
        self.response = type("_Resp", (), {"status_code": status_code})()


class TestDownloadRetry:
    def test_download_retry_on_503(self, tmp_path: Path):
        """A 503 on the first two attempts followed by a 200 succeeds."""
        from hares.data import resstock

        zip_bytes = _make_zip()
        dest = tmp_path / "out.zip"
        attempts: list[str] = []

        def flaky(url: str, dest_path: Path) -> None:
            attempts.append(url)
            if len(attempts) < 3:
                raise _FakeHTTPStatusError(503)
            dest_path.write_bytes(zip_bytes)

        with (
            mock.patch.object(resstock, "_try_download", side_effect=flaky),
            mock.patch.object(resstock, "_wait_before_retry") as pause,
        ):
            resstock._download_file("https://oedi/out.zip", dest)

        assert dest.read_bytes() == zip_bytes
        assert len(attempts) == 3
        assert pause.call_count == 2  # paused before each of the two retries

    def test_download_exhausts_retries(self, tmp_path: Path):
        """Persistent transient failure raises after exactly 3 attempts."""
        from hares.data import resstock

        dest = tmp_path / "out.zip"
        attempts: list[str] = []

        def always_503(url: str, dest_path: Path) -> None:
            attempts.append(url)
            raise _FakeHTTPStatusError(503)

        with (
            mock.patch.object(resstock, "_try_download", side_effect=always_503),
            mock.patch.object(resstock, "_wait_before_retry"),
            pytest.raises(_FakeHTTPStatusError),
        ):
            resstock._download_file("https://oedi/out.zip", dest)

        assert len(attempts) == 3
        assert not dest.exists()
        # .tmp is removed only once retries are exhausted, never left behind.
        assert not (tmp_path / "out.zip.tmp").exists()

    def test_download_no_retry_on_404(self, tmp_path: Path):
        """A permanent 404 fails immediately without retrying."""
        from hares.data import resstock

        dest = tmp_path / "out.zip"
        attempts: list[str] = []

        def always_404(url: str, dest_path: Path) -> None:
            attempts.append(url)
            raise _FakeHTTPStatusError(404)

        with (
            mock.patch.object(resstock, "_try_download", side_effect=always_404),
            mock.patch.object(resstock, "_wait_before_retry") as pause,
            pytest.raises(_FakeHTTPStatusError),
        ):
            resstock._download_file("https://oedi/out.zip", dest)

        assert len(attempts) == 1  # 404 is permanent — no retry
        assert pause.call_count == 0
        assert not dest.exists()

class TestFleetResilience:
    def _metadata_file(self, tmp_path: Path, bldg_ids: list[int], **kwargs) -> Path:
        data = _make_metadata_parquet(bldg_ids, **kwargs)
        p = tmp_path / "metadata.parquet"
        p.write_bytes(data)
        return p

    def test_fleet_download_continues_after_building_failure(self, tmp_path: Path):
        """One failed building is skipped; the rest of the fleet is returned in order."""
        from hares.data import resstock

        meta = self._metadata_file(tmp_path, [1, 2, 3])
        good = _fake_fleet_building(tmp_path)

        def flaky(bldg_id: int, **kwargs):
            if bldg_id == 2:
                raise ConnectionError("network down for bldg 2")
            return good(bldg_id, **kwargs)

        with mock.patch.object(resstock, "fetch_resstock_building", side_effect=flaky):
            results = resstock.fetch_resstock_fleet(
                meta,
                bldg_ids=[1, 2, 3],
                cache_dir=tmp_path,
            )

        assert [r.bldg_id for r in results] == [1, 3]

    def test_fleet_returns_request_order_when_buildings_finish_out_of_order(self, tmp_path: Path):
        """Building 1 finishes only after building 2; the result still starts with 1."""
        from hares.data import resstock

        meta = self._metadata_file(tmp_path, [1, 2, 3])
        good = _fake_fleet_building(tmp_path)
        second_done = threading.Event()
        finished: list[int] = []

        def out_of_order(bldg_id: int, **kwargs):
            if bldg_id == 1:
                second_done.wait()
            building = good(bldg_id, **kwargs)
            finished.append(bldg_id)
            if bldg_id == 2:
                second_done.set()
            return building

        with mock.patch.object(resstock, "fetch_resstock_building", side_effect=out_of_order):
            results = resstock.fetch_resstock_fleet(meta, bldg_ids=[1, 2, 3], cache_dir=tmp_path)

        assert finished.index(2) < finished.index(1)
        assert [r.bldg_id for r in results] == [1, 2, 3]

    def test_fleet_logs_what_failed_for_a_skipped_building(
        self, tmp_path: Path, caplog: pytest.LogCaptureFixture
    ):
        """A failure after the download is reported as itself, not as a download failure."""
        from hares.data import resstock

        meta = self._metadata_file(tmp_path, [1, 2])
        good = _fake_fleet_building(tmp_path)

        def weather_fails(bldg_id: int, **kwargs):
            if bldg_id == 2:
                raise ValueError("climate zone 2A does not occur in CO")
            return good(bldg_id, **kwargs)

        with (
            mock.patch.object(resstock, "fetch_resstock_building", side_effect=weather_fails),
            caplog.at_level("ERROR", logger="hares.data.resstock"),
        ):
            resstock.fetch_resstock_fleet(meta, bldg_ids=[1, 2], cache_dir=tmp_path)

        (message,) = [r.getMessage() for r in caplog.records]
        assert message == (
            "ResStock building 2 skipped: ValueError: climate zone 2A does not occur in CO"
        )

    def test_an_unknown_version_is_refused_before_any_building_is_fetched(self, tmp_path: Path):
        """A mistyped dataset version fails the fetch instead of skipping every building."""
        from hares.data import resstock

        meta = self._metadata_file(tmp_path, [1, 2, 3])

        with (
            mock.patch.object(resstock, "fetch_resstock_building") as fetch,
            pytest.raises(ValueError, match="Unknown ResStock version '2024.99'"),
        ):
            resstock.fetch_resstock_fleet(
                meta, bldg_ids=[1, 2, 3], version="2024.99", cache_dir=tmp_path
            )

        fetch.assert_not_called()

class TestWeatherLock:
    def test_weather_lock_wait_can_be_interrupted_on_the_main_thread(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_minimal_hpxml("G0800130"))
        real_weather_lock = resstock._WEATHER_LOCK
        lock_entered = threading.Event()
        release_lock = threading.Event()
        wait_slice_observed = threading.Event()
        stop_signaller = threading.Event()
        errors: list[BaseException] = []

        def hold_weather_lock() -> None:
            try:
                with real_weather_lock:
                    lock_entered.set()
                    if not release_lock.wait(timeout=5.0):
                        raise AssertionError(
                            "the weather lock holder was not released after the interrupt"
                        )
            except BaseException as exc:
                errors.append(exc)

        spy_lock = _ObservingRLock(
            real_weather_lock, on_wait_slice=wait_slice_observed
        )
        holder = threading.Thread(target=hold_weather_lock)
        holder.start()
        assert lock_entered.wait(timeout=5.0)
        signaller = _start_sigint_on_event(wait_slice_observed, stop_signaller)
        try:
            with mock.patch.object(resstock, "_WEATHER_LOCK", spy_lock):
                with pytest.raises(KeyboardInterrupt):
                    resstock._fetch_weather(
                        resstock._version_config("2024.2"),
                        hpxml,
                        tmp_path,
                        "2024.2",
                    )
            # Interrupting a waiter must never release the holder's lock.
            assert not _is_lock_free_for_other_thread(real_weather_lock)
        finally:
            stop_signaller.set()
            wait_slice_observed.set()
            release_lock.set()
            signaller.join(timeout=5.0)
            holder.join(timeout=5.0)

        assert spy_lock.acquire_calls >= 1
        assert not holder.is_alive()
        assert not signaller.is_alive()
        assert not errors
        assert _is_lock_free_for_other_thread(real_weather_lock)

    def test_interrupt_after_weather_lock_acquire_releases_weather_lock(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_minimal_hpxml("G0800130"))
        inner_lock = threading.RLock()
        fault_lock = _InterruptAfterAcquireRLock(inner_lock)

        with (
            mock.patch.object(resstock, "_WEATHER_LOCK", fault_lock),
            pytest.raises(KeyboardInterrupt),
        ):
            resstock._fetch_weather(
                resstock._version_config("2024.2"),
                hpxml,
                tmp_path,
                "2024.2",
            )

        assert fault_lock.acquire_calls == 1
        assert _is_lock_free_for_other_thread(inner_lock)

    def test_weather_cache_work_runs_under_the_fleet_weather_lock(self, tmp_path: Path):
        """Concurrent buildings share weather caches, so their cache work is serialised."""
        from hares.data import resstock

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_minimal_hpxml("G0800130"))
        held: list[bool] = []

        def record_lock(*args, **kwargs):
            held.append(not _is_lock_free_for_other_thread(resstock._WEATHER_LOCK))
            return tmp_path / "w.epw"

        with mock.patch.object(
            resstock, "_fetch_weather_for_station", side_effect=record_lock
        ):
            resstock._fetch_weather(
                resstock._version_config("2024.2"), hpxml, tmp_path, "2024.2"
            )

        assert held == [True]
        assert _is_lock_free_for_other_thread(resstock._WEATHER_LOCK)


# ---------------------------------------------------------------------------
# 10. ZIP integrity checks (testzip)
# ---------------------------------------------------------------------------


class TestZipIntegrity:
    def test_valid_zip_passes_testzip(self, tmp_path: Path):
        """_verify_zip returns without error for a valid ZIP."""
        from hares.data.resstock import _verify_zip

        zip_path = tmp_path / "good.zip"
        zip_bytes = _make_zip()
        zip_path.write_bytes(zip_bytes)

        # Should not raise
        _verify_zip(zip_path)

    def test_truncated_zip_raises(self, tmp_path: Path):
        """_verify_zip raises ZipIntegrityError for a truncated ZIP."""
        from hares.data.resstock import ZipIntegrityError, _verify_zip

        zip_path = tmp_path / "bad.zip"
        zip_bytes = _make_zip()
        truncated = zip_bytes[: len(zip_bytes) // 2]
        zip_path.write_bytes(truncated)

        with pytest.raises(ZipIntegrityError):
            _verify_zip(zip_path)

    def test_empty_file_raises(self, tmp_path: Path):
        """_verify_zip raises ZipIntegrityError for an empty file."""
        from hares.data.resstock import ZipIntegrityError, _verify_zip

        zip_path = tmp_path / "empty.zip"
        zip_path.write_bytes(b"")

        with pytest.raises(ZipIntegrityError):
            _verify_zip(zip_path)

    def test_download_and_extract_valid_zip(self, tmp_path: Path):
        """_download_and_extract_zip downloads a valid ZIP and extracts it."""
        from hares.data.resstock import _download_and_extract_zip

        zip_bytes = _make_zip()
        dest_dir = tmp_path / "extracted"
        url = "https://example.com/building.zip"

        with mock.patch(
            "hares.data.resstock._download_file",
            side_effect=_fake_download(zip_bytes, tmp_path),
        ):
            _download_and_extract_zip(url, dest_dir)

        assert (dest_dir / "home.xml").exists()
        assert (dest_dir / "in.schedules.csv").exists()

    def test_download_and_extract_retries_on_corrupt_zip(self, tmp_path: Path):
        """_download_and_extract_zip retries when verify fails."""
        zip_bytes = _make_zip()
        dest_dir = tmp_path / "extracted"
        url = "https://example.com/building.zip"
        call_count = [0]

        def flaky_download(url_: str, dest: Path) -> None:
            call_count[0] += 1
            if call_count[0] == 1:
                dest.write_bytes(zip_bytes[: len(zip_bytes) // 2])
            else:
                dest.write_bytes(zip_bytes)

        with (
            mock.patch(
                "hares.data.resstock._download_file", side_effect=flaky_download
            ),
            mock.patch("hares.data.resstock._wait_before_retry"),
        ):
            from hares.data.resstock import _download_and_extract_zip

            _download_and_extract_zip(url, dest_dir)

        assert (dest_dir / "home.xml").exists()
        assert call_count[0] == 2

    def test_zip_exceeding_member_count_limit_fails_closed(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            for idx in range(resstock._MAX_ZIP_MEMBERS + 1):
                zf.writestr(f"member_{idx}.txt", "x")
        zip_bytes = buf.getvalue()
        dest_dir = tmp_path / "extracted"
        download_calls = 0

        def download(url: str, dest: Path) -> None:
            nonlocal download_calls
            download_calls += 1
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(zip_bytes)

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            pytest.raises(resstock.ZipIntegrityError, match="members"),
        ):
            resstock._download_and_extract_zip(
                "https://example.com/too-many.zip", dest_dir
            )

        assert download_calls == 1
        assert not dest_dir.exists()

    def test_zip_exceeding_uncompressed_size_limit_fails_closed(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        zip_bytes = _make_zip(schedule_content="0,1.0\n" * 400)
        dest_dir = tmp_path / "extracted"
        download_calls = 0

        def download(url: str, dest: Path) -> None:
            nonlocal download_calls
            download_calls += 1
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(zip_bytes)

        with (
            mock.patch.object(resstock, "_MAX_ZIP_UNCOMPRESSED_BYTES", 512),
            mock.patch.object(resstock, "_download_file", side_effect=download),
            pytest.raises(resstock.ZipIntegrityError, match="uncompressed"),
        ):
            resstock._download_and_extract_zip(
                "https://example.com/too-large.zip", dest_dir
            )

        assert download_calls == 1
        assert not dest_dir.exists()

    def test_extract_zip_enforces_streamed_byte_limit_even_if_header_validation_bypassed(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        zip_path = tmp_path / "streamed.zip"
        zip_path.write_bytes(_make_zip(schedule_content="0,1.0\n" * 400))
        dest_dir = tmp_path / "extracted"

        with (
            mock.patch.object(resstock, "_MAX_ZIP_UNCOMPRESSED_BYTES", 512),
            mock.patch.object(resstock, "_validate_zip_limits"),
            pytest.raises(resstock.ZipIntegrityError, match="uncompressed"),
        ):
            resstock._extract_zip_atomically(zip_path, dest_dir)

        assert not dest_dir.exists()

    def test_extract_zip_skips_dot_and_parent_member_names(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr(".", "ignored")
            zf.writestr("..", "ignored")
            zf.writestr("sub/..", "ignored")
            zf.writestr("sub/.", "ignored")
            zf.writestr("home.xml", _minimal_hpxml("G0800130"))
            zf.writestr("in.schedules.csv", "hour,value\n0,1.0\n")
        dest_dir = tmp_path / "extracted"

        with mock.patch.object(
            resstock,
            "_download_file",
            side_effect=_fake_download(buf.getvalue(), tmp_path),
        ):
            resstock._download_and_extract_zip(
                "https://example.com/dot-members.zip", dest_dir
            )

        assert (dest_dir / "home.xml").is_file()
        assert (dest_dir / "in.schedules.csv").is_file()
        assert sorted(p.name for p in dest_dir.iterdir()) == [
            "home.xml",
            "home.xml.sha256",
            "in.schedules.csv",
            "in.schedules.csv.sha256",
        ]


# ---------------------------------------------------------------------------
# 11. SHA256 sidecar cache integrity
# ---------------------------------------------------------------------------


class TestSha256Sidecar:
    def test_sidecar_hash_matches(self, tmp_path: Path):
        """_validate_cache_integrity returns True when sidecar matches."""
        from hares.data._checksum import (
            compute_sha256_hex,
            sha256_path,
        )
        from hares.data._checksum import (
            validate_cache_integrity as _validate_cache_integrity,
        )

        f = tmp_path / "data.csv"
        f.write_text("col1,col2\n1.0,2.0\n")
        digest = compute_sha256_hex(f)
        sha256_path(f).write_text(digest + "\n")

        assert _validate_cache_integrity(f) is True

    def test_sidecar_hash_mismatch(self, tmp_path: Path):
        """_validate_cache_integrity returns False when sidecar mismatches."""
        from hares.data._checksum import sha256_path
        from hares.data._checksum import (
            validate_cache_integrity as _validate_cache_integrity,
        )

        f = tmp_path / "data.csv"
        f.write_text("col1,col2\n1.0,2.0\n")
        sha256_path(f).write_text("deadbeef\n")

        assert _validate_cache_integrity(f) is False

    def test_no_sidecar_returns_true(self, tmp_path: Path):
        """_validate_cache_integrity returns True when no sidecar exists."""
        from hares.data._checksum import (
            validate_cache_integrity as _validate_cache_integrity,
        )

        f = tmp_path / "data.csv"
        f.write_text("col1,col2\n1.0,2.0\n")

        assert _validate_cache_integrity(f) is True

    def test_remove_cache_with_sidecar(self, tmp_path: Path):
        """_remove_cache_with_sidecar deletes both file and sidecar."""
        from hares.data._checksum import (
            remove_cache_with_sidecar as _remove_cache_with_sidecar,
        )
        from hares.data._checksum import sha256_path

        f = tmp_path / "data.csv"
        f.write_text("data")
        sha256_path(f).write_text("hash\n")

        _remove_cache_with_sidecar(f)

        assert not f.exists()
        assert not sha256_path(f).exists()


# ---------------------------------------------------------------------------
# 12. Weather CSV SHA256 sidecar cache hit / mismatch
# ---------------------------------------------------------------------------


class TestWeatherCacheIntegrity:
    def test_csv_cache_reused_when_sidecar_matches(self, tmp_path: Path):
        """Weather CSV with valid sidecar is reused without re-download."""
        from hares.data._checksum import (
            write_sha256_sidecar as _write_sha256_sidecar,
        )

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_minimal_hpxml("G0800130"))
        cache_dir = tmp_path / "cache"
        version = "2024.2"
        weather_dest = cache_dir / version / "weather" / "G0800130_TMY3.csv"
        weather_dest.parent.mkdir(parents=True, exist_ok=True)
        weather_dest.write_text("fake,weather\n0,1\n")
        _write_sha256_sidecar(weather_dest)

        download_calls: list[str] = []

        def recording_download(url: str, dest: Path) -> None:
            download_calls.append(url)

        with mock.patch(
            "hares.data.resstock._download_file",
            side_effect=recording_download,
        ):
            from hares.data.resstock import (
                WeatherFormat,
                _fetch_weather,
                _version_config,
            )

            cfg = _version_config(version)
            result = _fetch_weather(
                cfg=cfg,
                hpxml_path=hpxml,
                cache_dir=cache_dir,
                version=version,
                weather_format=WeatherFormat.CSV,
            )

        assert result == weather_dest
        assert len(download_calls) == 0

    def test_csv_re_downloaded_when_sidecar_mismatch(self, tmp_path: Path):
        """Weather CSV with mismatched sidecar triggers re-download."""
        from hares.data._checksum import sha256_path

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_minimal_hpxml("G0800130"))
        cache_dir = tmp_path / "cache"
        version = "2024.2"
        weather_dest = cache_dir / version / "weather" / "G0800130_TMY3.csv"
        weather_dest.parent.mkdir(parents=True, exist_ok=True)
        weather_dest.write_text("fake,weather\n0,1\n")
        sha256_path(weather_dest).write_text(
            "0000000000000000000000000000000000000000\n"
        )

        download_calls: list[Path] = []
        fresh_content = b"col1,col2\n3.0,4.0\n"

        def recording_download(url: str, dest: Path) -> None:
            dest.write_bytes(fresh_content)
            download_calls.append(dest)

        with mock.patch(
            "hares.data.resstock._download_file",
            side_effect=recording_download,
        ):
            from hares.data.resstock import (
                WeatherFormat,
                _fetch_weather,
                _version_config,
            )

            cfg = _version_config(version)
            _fetch_weather(
                cfg=cfg,
                hpxml_path=hpxml,
                cache_dir=cache_dir,
                version=version,
                weather_format=WeatherFormat.CSV,
            )

        assert len(download_calls) == 1
        from hares.data._checksum import (
            validate_cache_integrity as _validate_cache_integrity,
        )

        assert _validate_cache_integrity(weather_dest) is True

    def test_no_sidecar_with_content_reuses_cache(self, tmp_path: Path):
        """A file with content >0 but no sidecar uses the cache."""
        from hares.data.resstock import (
            WeatherFormat,
            _fetch_weather,
            _version_config,
        )

        hpxml = tmp_path / "home.xml"
        hpxml.write_text(_minimal_hpxml("G0800130"))
        cache_dir = tmp_path / "cache"
        version = "2024.2"
        weather_dest = cache_dir / version / "weather" / "G0800130_TMY3.csv"
        weather_dest.parent.mkdir(parents=True, exist_ok=True)
        weather_dest.write_text("old,data\n0,0\n")

        download_calls: list[str] = []

        def recording_download(url: str, dest: Path) -> None:
            download_calls.append(url)

        with mock.patch(
            "hares.data.resstock._download_file",
            side_effect=recording_download,
        ):
            cfg = _version_config(version)
            result = _fetch_weather(
                cfg=cfg,
                hpxml_path=hpxml,
                cache_dir=cache_dir,
                version=version,
                weather_format=WeatherFormat.CSV,
            )

        assert result == weather_dest
        assert len(download_calls) == 0


# ---------------------------------------------------------------------------
# 13. Weather EPW ZIP integrity and sidecar tests
# ---------------------------------------------------------------------------


class TestWeatherEpwIntegrity:
    def test_epw_cache_hit_with_valid_sidecar(self, tmp_path: Path):
        """get_epw_for_fips reuses cached EPW when SHA256 sidecar matches."""
        from hares.data._checksum import compute_sha256_hex, sha256_path
        from hares.data.weather import get_epw_for_fips

        epw_dir = tmp_path / "BuildStock_TMY3_FIPS"
        epw_dir.mkdir(parents=True)
        epw_path = epw_dir / "G0800130.epw"
        epw_path.write_text("LOCATION,City,CO,USA,TMY3,999999,39,-104,-7,1600\n")
        digest = compute_sha256_hex(epw_path)
        sha256_path(epw_path).write_text(digest + "\n")

        result = get_epw_for_fips("G0800130", cache_dir=tmp_path)
        assert result == epw_path

    def test_epw_cache_mismatch_triggers_removal(self, tmp_path: Path):
        """get_epw_for_fips removes corrupted EPW when sidecar mismatches."""
        from hares.data._checksum import sha256_path
        from hares.data.weather import get_epw_for_fips

        epw_dir = tmp_path / "BuildStock_TMY3_FIPS"
        epw_dir.mkdir(parents=True)
        epw_path = epw_dir / "G0800130.epw"
        epw_path.write_text("LOCATION,City,CO,USA,TMY3,999999,39,-104,-7,1600\n")
        sha256_path(epw_path).write_text("0000000000000000000000000000000000000000\n")

        with mock.patch(
            "hares.data.weather._ensure_tmy3_zip_extracted",
            side_effect=lambda epw_d, cache_d: epw_path.write_text(
                "LOCATION,City,CO,USA,TMY3,999999,39,-104,-7,1600\n"
            ),
        ):
            result = get_epw_for_fips("G0800130", cache_dir=tmp_path)

        assert result == epw_path
        assert result.exists()

    def test_tmy3_zip_testzip_retries(self, tmp_path: Path):
        """_ensure_tmy3_zip_extracted retries ZIP download on corruption."""
        from hares.data import weather

        epw_dir = tmp_path / "BuildStock_TMY3_FIPS"
        zip_bytes = _make_zip()
        truncated = zip_bytes[: len(zip_bytes) // 2]
        download_attempts = [0]

        def flaky_download(url: str, dest: Path) -> None:
            download_attempts[0] += 1
            if download_attempts[0] == 1:
                dest.write_bytes(truncated)
            else:
                dest.write_bytes(zip_bytes)

        with (
            mock.patch.object(
                weather, "_download_large_file", side_effect=flaky_download
            ),
            mock.patch("time.sleep"),
        ):
            weather._ensure_tmy3_zip_extracted(epw_dir, tmp_path)

        marker = epw_dir / ".extracted"
        assert marker.exists()
        assert download_attempts[0] == 2


# ---------------------------------------------------------------------------
# 14. Building ZIP cache integrity (sidecar validation on cache hit)
# ---------------------------------------------------------------------------


class TestBuildingCacheIntegrity:
    def test_sidecars_written_after_download_and_extract(self, tmp_path: Path):
        """_download_and_extract_zip writes .sha256 sidecars for extracted files."""
        from hares.data._checksum import sha256_path, validate_cache_integrity
        from hares.data.resstock import _download_and_extract_zip

        zip_bytes = _make_zip()
        dest_dir = tmp_path / "extracted"

        with mock.patch(
            "hares.data.resstock._download_file",
            side_effect=_fake_download(zip_bytes, tmp_path),
        ):
            _download_and_extract_zip("https://example.com/b.zip", dest_dir)

        hpxml_path = dest_dir / "home.xml"
        schedule_path = dest_dir / "in.schedules.csv"
        assert hpxml_path.exists()
        assert schedule_path.exists()
        assert sha256_path(hpxml_path).exists()
        assert sha256_path(schedule_path).exists()
        assert validate_cache_integrity(hpxml_path) is True
        assert validate_cache_integrity(schedule_path) is True

    def test_extraction_publishes_every_zip_member(self, tmp_path: Path):
        """Every member of the bundle ZIP is published, not only the two the
        building object names, so a bundle carrying extra files is unpacked whole."""
        from hares.data.resstock import _download_and_extract_zip

        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("home.xml", _minimal_hpxml("G0800130"))
            zf.writestr("in.schedules.csv", "hour,value\n0,1.0\n")
            zf.writestr("extra.dat", "kept\n")
        dest_dir = tmp_path / "extracted"

        with mock.patch(
            "hares.data.resstock._download_file",
            side_effect=_fake_download(buf.getvalue(), tmp_path),
        ):
            _download_and_extract_zip("https://example.com/b.zip", dest_dir)

        assert (dest_dir / "extra.dat").read_text() == "kept\n"

    def test_cached_building_reused_when_sidecars_valid(self, tmp_path: Path):
        """fetch_resstock_building skips re-download when cached files pass SHA256."""
        from hares.data._checksum import write_sha256_sidecar
        from hares.data.resstock import fetch_resstock_building

        bldg_dir = tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"
        bldg_dir.mkdir(parents=True)
        hpxml_path = bldg_dir / "home.xml"
        schedule_path = bldg_dir / "in.schedules.csv"
        hpxml_path.write_text(_minimal_hpxml("G0800130"))
        schedule_path.write_text("hour,val\n0,1\n")
        write_sha256_sidecar(hpxml_path)
        write_sha256_sidecar(schedule_path)

        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("LOCATION,City,CO,USA,TMY3,999999,39,-104,-7,1600\n")

        download_calls: list[str] = []

        def record_download(url: str, dest: Path) -> None:
            download_calls.append(url)

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=record_download,
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            result = fetch_resstock_building(1, version="2024.2", cache_dir=tmp_path)

        assert result.bldg_id == 1
        # No ZIP download should have occurred — cache hit.
        zip_urls = [u for u in download_calls if u.endswith(".zip")]
        assert len(zip_urls) == 0

    def test_corrupted_building_cache_detected_and_redownloaded(self, tmp_path: Path):
        """fetch_resstock_building re-downloads when cached files fail SHA256."""
        from hares.data.resstock import fetch_resstock_building

        zip_bytes = _make_zip(
            hpxml_content=_minimal_hpxml("G0800130"),
            schedule_content="hour,val\n0,1\n",
        )
        bldg_dir = tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"
        bldg_dir.mkdir(parents=True)
        hpxml_path = bldg_dir / "home.xml"
        schedule_path = bldg_dir / "in.schedules.csv"

        # Write corrupted files with mismatched sidecars.
        import hashlib

        hpxml_path.write_text("corrupted xml <<<")
        hpxml_path.with_suffix(".xml.sha256").write_text(
            hashlib.sha256(b"corrupted xml <<<").hexdigest() + "\n"
        )
        schedule_path.write_text("corrupted csv <<<")
        schedule_path.with_suffix(".csv.sha256").write_text(
            "0000000000000000000000000000000000000000\n"
        )

        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("LOCATION,City,CO,USA,TMY3,999999,39,-104,-7,1600\n")

        download_calls: list[str] = []

        def record_download(url: str, dest: Path) -> None:
            download_calls.append(url)
            # Write fresh content to dest for extraction.
            _fake_download(zip_bytes, tmp_path)(url, dest)

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=record_download,
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips",
                return_value=dummy_epw,
            ),
        ):
            result = fetch_resstock_building(1, version="2024.2", cache_dir=tmp_path)

        assert result.bldg_id == 1
        assert result.hpxml_path.exists()
        # Should have re-downloaded (one ZIP download).
        zip_urls = [u for u in download_calls if u.endswith(".zip")]
        assert len(zip_urls) == 1
        # After re-download, sidecars should be valid.
        from hares.data._checksum import validate_cache_integrity

        assert validate_cache_integrity(result.hpxml_path) is True
        assert validate_cache_integrity(result.schedule_path) is True

    def test_incomplete_zip_missing_schedule_fails_closed_into_empty_cache_dir(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("home.xml", _minimal_hpxml("G0800130"))
        incomplete_zip = buf.getvalue()
        weather = tmp_path / "weather.epw"
        weather.write_text("EPW data")
        download_calls = 0

        def download(url: str, dest: Path) -> None:
            nonlocal download_calls
            download_calls += 1
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(incomplete_zip)

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            pytest.raises(resstock.ZipIntegrityError, match=r"in\.schedules\.csv"),
        ):
            resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                weather_override=weather,
                sample_weight=1.0,
            )

        bldg_dir = tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"
        assert download_calls == 1
        assert not bldg_dir.exists()

    def test_incomplete_zip_does_not_leave_mixed_stale_and_fresh_bundle(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock
        from hares.data._checksum import sha256_path, write_sha256_sidecar

        bldg_dir = tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"
        bldg_dir.mkdir(parents=True)
        stale_schedule = bldg_dir / "in.schedules.csv"
        stale_schedule.write_text("stale-schedule\n")
        write_sha256_sidecar(stale_schedule)

        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("home.xml", _minimal_hpxml("G0800130"))
        incomplete_zip = buf.getvalue()
        weather = tmp_path / "weather.epw"
        weather.write_text("EPW data")
        download_calls = 0

        def download(url: str, dest: Path) -> None:
            nonlocal download_calls
            download_calls += 1
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(incomplete_zip)

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            pytest.raises(resstock.ZipIntegrityError, match=r"in\.schedules\.csv"),
        ):
            resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                weather_override=weather,
                sample_weight=1.0,
            )

        assert download_calls == 1
        assert not (bldg_dir / "home.xml").exists()
        assert not sha256_path(bldg_dir / "home.xml").exists()
        assert stale_schedule.read_text() == "stale-schedule\n"
        assert list(bldg_dir.glob(".tmp-extract-*")) == []

    def test_zip_with_empty_required_payload_fails_closed(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("home.xml", _minimal_hpxml("G0800130"))
            zf.writestr("in.schedules.csv", "")
        empty_schedule_zip = buf.getvalue()
        weather = tmp_path / "weather.epw"
        weather.write_text("EPW data")
        download_calls = 0

        def download(url: str, dest: Path) -> None:
            nonlocal download_calls
            download_calls += 1
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(empty_schedule_zip)

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            pytest.raises(resstock.ZipIntegrityError, match=r"empty.*in\.schedules\.csv"),
        ):
            resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                weather_override=weather,
                sample_weight=1.0,
            )

        bldg_dir = tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"
        assert download_calls == 1
        assert not bldg_dir.exists()


# ---------------------------------------------------------------------------
# 15. Upgrade-partitioned building cache isolation
# ---------------------------------------------------------------------------


class TestUpgradeCacheIsolation:
    """Each upgrade scenario caches its building bundle in its own directory, so
    one upgrade's files can never serve another and a legacy unpartitioned
    directory is never mistaken for the baseline."""

    def test_different_upgrades_of_same_building_cache_independently(
        self, tmp_path: Path
    ) -> None:
        from hares.data.resstock import _version_config, _zip_url, fetch_resstock_building

        cfg = _version_config("2024.2")
        zip_by_url = {
            _zip_url(cfg, 1, 0): _make_zip(schedule_content="baseline\n"),
            _zip_url(cfg, 1, 3): _make_zip(schedule_content="upgrade-three\n"),
        }
        calls: list[str] = []
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_zip_serving_download(zip_by_url, calls),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            baseline = fetch_resstock_building(
                1,
                version="2024.2",
                upgrade_id=0,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )
            upgrade = fetch_resstock_building(
                1,
                version="2024.2",
                upgrade_id=3,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )
            # Re-fetching each upgrade must reuse its own verified cache entry.
            baseline_again = fetch_resstock_building(
                1,
                version="2024.2",
                upgrade_id=0,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )
            upgrade_again = fetch_resstock_building(
                1,
                version="2024.2",
                upgrade_id=3,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )

        assert baseline.hpxml_path.parent == (
            tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"
        )
        assert upgrade.hpxml_path.parent == (
            tmp_path / "2024.2" / "upgrade=3" / "bldg0000001"
        )
        assert baseline.schedule_path.read_text() == "baseline\n"
        assert upgrade.schedule_path.read_text() == "upgrade-three\n"
        assert baseline_again.hpxml_path == baseline.hpxml_path
        assert upgrade_again.hpxml_path == upgrade.hpxml_path
        assert sorted(u for u in calls if u.endswith(".zip")) == sorted(zip_by_url)

    def test_upgrade_fetched_before_baseline_does_not_poison_baseline(
        self, tmp_path: Path
    ) -> None:
        from hares.data.resstock import _version_config, _zip_url, fetch_resstock_building

        cfg = _version_config("2024.2")
        zip_by_url = {
            _zip_url(cfg, 1, 5): _make_zip(schedule_content="upgrade-five\n"),
            _zip_url(cfg, 1, 0): _make_zip(schedule_content="baseline\n"),
        }
        calls: list[str] = []
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_zip_serving_download(zip_by_url, calls),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            upgrade = fetch_resstock_building(
                1,
                version="2024.2",
                upgrade_id=5,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )
            baseline = fetch_resstock_building(
                1,
                version="2024.2",
                upgrade_id=0,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )

        assert upgrade.schedule_path.read_text() == "upgrade-five\n"
        assert baseline.schedule_path.read_text() == "baseline\n"
        assert upgrade.hpxml_path.parent != baseline.hpxml_path.parent

    def test_legacy_unpartitioned_cache_dir_is_not_reused_for_baseline(
        self, tmp_path: Path
    ) -> None:
        from hares.data._checksum import write_sha256_sidecar
        from hares.data.resstock import _version_config, _zip_url, fetch_resstock_building

        legacy_dir = tmp_path / "2024.2" / "bldg0000001"
        legacy_dir.mkdir(parents=True)
        legacy_hpxml = legacy_dir / "home.xml"
        legacy_schedule = legacy_dir / "in.schedules.csv"
        legacy_hpxml.write_text(_minimal_hpxml("G0800130"))
        legacy_schedule.write_text("legacy sentinel\n")
        write_sha256_sidecar(legacy_hpxml)
        write_sha256_sidecar(legacy_schedule)

        cfg = _version_config("2024.2")
        zip_by_url = {_zip_url(cfg, 1, 0): _make_zip(schedule_content="fresh\n")}
        calls: list[str] = []
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_zip_serving_download(zip_by_url, calls),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            result = fetch_resstock_building(
                1,
                version="2024.2",
                upgrade_id=0,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )

        assert result.hpxml_path.parent == (
            tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"
        )
        assert result.schedule_path.read_text() == "fresh\n"
        # The unprovenanced legacy files are untouched, never served as baseline.
        assert legacy_schedule.read_text() == "legacy sentinel\n"
        assert [u for u in calls if u.endswith(".zip")] == [_zip_url(cfg, 1, 0)]

    def test_version_enum_and_string_share_same_upgrade_cache_entry(
        self, tmp_path: Path
    ) -> None:
        from hares.data.resstock import (
            ResStockVersion,
            _version_config,
            _zip_url,
            fetch_resstock_building,
        )

        cfg = _version_config("2024.2")
        zip_by_url = {_zip_url(cfg, 1, 2): _make_zip(schedule_content="upgrade-two\n")}
        calls: list[str] = []
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_zip_serving_download(zip_by_url, calls),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            from_enum = fetch_resstock_building(
                1,
                version=ResStockVersion.V2024_2,
                upgrade_id=2,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )
            from_string = fetch_resstock_building(
                1,
                version="2024.2",
                upgrade_id=2,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )

        assert from_enum.hpxml_path == from_string.hpxml_path
        assert [u for u in calls if u.endswith(".zip")] == [_zip_url(cfg, 1, 2)]

    def test_multi_digit_upgrade_id_uses_unpadded_upgrade_segment(
        self, tmp_path: Path
    ) -> None:
        from hares.data.resstock import _version_config, _zip_url, fetch_resstock_building

        cfg = _version_config("2024.2")
        zip_url = _zip_url(cfg, 1, 100)
        assert "upgrade=100" in zip_url
        assert "up100.zip" in zip_url

        calls: list[str] = []
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")
        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_zip_serving_download({zip_url: _make_zip()}, calls),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            result = fetch_resstock_building(
                1,
                version="2024.2",
                upgrade_id=100,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )

        assert result.hpxml_path.parent == (
            tmp_path / "2024.2" / "upgrade=100" / "bldg0000001"
        )

    def test_nonbaseline_upgrades_isolate_buildings_and_share_canonical_weather(
        self, tmp_path: Path
    ) -> None:
        from hares.data.resstock import (
            ResStockVersion,
            _version_config,
            _weather_url,
            _zip_url,
            fetch_resstock_building,
        )

        cfg = _version_config("2025.1")
        hpxml_by_upgrade = {
            upgrade_id: _minimal_hpxml("G0800130").replace(
                "<HPXML>", f"<HPXML><!-- upgrade={upgrade_id} -->"
            )
            for upgrade_id in (11, 16)
        }
        zip_by_url = {
            _zip_url(cfg, 1, upgrade_id): _make_zip(
                hpxml_content=hpxml_by_upgrade[upgrade_id],
                schedule_content=f"upgrade={upgrade_id}\n",
            )
            for upgrade_id in (11, 16)
        }
        weather_url = _weather_url(cfg, "CO", "G0800130")
        calls: list[str] = []

        def download(url: str, dest: Path) -> None:
            calls.append(url)
            dest.parent.mkdir(parents=True, exist_ok=True)
            if url.endswith(".zip"):
                dest.write_bytes(zip_by_url[url])
            else:
                assert url == weather_url
                dest.write_text("shared weather\n")

        with mock.patch("hares.data.resstock._download_file", side_effect=download):
            upgrade_eleven = fetch_resstock_building(
                1,
                version=ResStockVersion.V2025_1,
                upgrade_id=11,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )
            upgrade_sixteen = fetch_resstock_building(
                1,
                version="2025.1",
                upgrade_id=16,
                cache_dir=tmp_path,
                sample_weight=1.0,
            )

        assert upgrade_eleven.hpxml_path.parent == (
            tmp_path / "2025.1" / "upgrade=11" / "bldg0000001"
        )
        assert upgrade_sixteen.hpxml_path.parent == (
            tmp_path / "2025.1" / "upgrade=16" / "bldg0000001"
        )
        assert upgrade_eleven.hpxml_path.read_text() == hpxml_by_upgrade[11]
        assert upgrade_sixteen.hpxml_path.read_text() == hpxml_by_upgrade[16]
        assert upgrade_eleven.schedule_path.read_text() == "upgrade=11\n"
        assert upgrade_sixteen.schedule_path.read_text() == "upgrade=16\n"
        expected_weather = tmp_path / "2025.1" / "weather" / "G0800130_2018.csv"
        assert upgrade_eleven.weather_path == expected_weather
        assert upgrade_sixteen.weather_path == expected_weather
        assert [url for url in calls if url.endswith(".zip")] == list(zip_by_url)
        assert calls.count(weather_url) == 1

    def test_fleet_fetches_distinct_upgrades_without_cross_upgrade_collision(
        self, tmp_path: Path
    ) -> None:
        from hares.data.resstock import _version_config, _zip_url, fetch_resstock_fleet

        cfg = _version_config("2024.2")
        upgrade_ids = (0, 4, 11, 16, 100)
        zip_by_url: dict[str, bytes] = {}
        for upgrade_id in upgrade_ids:
            for bldg_id in (1, 2):
                zip_by_url[_zip_url(cfg, bldg_id, upgrade_id)] = _make_zip(
                    schedule_content=f"upgrade={upgrade_id} bldg={bldg_id}\n"
                )
        calls: list[str] = []
        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")
        meta = tmp_path / "metadata.parquet"
        meta.write_bytes(_make_metadata_parquet([1, 2]))

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_zip_serving_download(zip_by_url, calls),
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            fetched = {
                upgrade_id: fetch_resstock_fleet(
                    meta,
                    bldg_ids=[1, 2],
                    version="2024.2",
                    upgrade_id=upgrade_id,
                    cache_dir=tmp_path,
                )
                for upgrade_id in upgrade_ids
            }

        for upgrade_id, buildings in fetched.items():
            by_id = {b.bldg_id: b for b in buildings}
            assert set(by_id) == {1, 2}
            for bldg_id, building in by_id.items():
                assert building.schedule_path.read_text() == (
                    f"upgrade={upgrade_id} bldg={bldg_id}\n"
                )
                assert building.hpxml_path.parent == (
                    tmp_path
                    / "2024.2"
                    / f"upgrade={upgrade_id}"
                    / f"bldg{bldg_id:07d}"
                )
        assert sorted(u for u in calls if u.endswith(".zip")) == sorted(zip_by_url)


# ---------------------------------------------------------------------------
# 16. Fail-closed upgrade_id / bldg_id validation
# ---------------------------------------------------------------------------


_NON_INT_IDS: list[object] = [True, False, "0", 1.5, None]
_NON_INT_IDS_CASES = ["bool-true", "bool-false", "string", "float", "none"]


class TestResStockInputValidation:
    """Invalid scenario identifiers fail closed with ``TypeError`` (bool or
    non-int) or ``ValueError`` (out of range) before any metadata scan, disk
    write, or network call."""

    def test_unknown_version_fails_before_metadata_or_download(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        missing_metadata = tmp_path / "missing.parquet"
        with (
            mock.patch.object(resstock, "_download_file") as download,
            mock.patch.object(resstock, "ThreadPoolExecutor") as pool,
        ):
            with pytest.raises(ValueError, match="Unknown ResStock version"):
                resstock.fetch_resstock_building(
                    1,
                    version="2024.99",
                    cache_dir=tmp_path,
                    metadata_path=missing_metadata,
                )
            with pytest.raises(ValueError, match="Unknown ResStock version"):
                resstock.fetch_resstock_fleet(
                    missing_metadata,
                    bldg_ids=[1],
                    version="2024.99",
                    cache_dir=tmp_path,
                )
            with pytest.raises(ValueError, match="Unknown ResStock version"):
                resstock._fetch_fleet([1], "2024.99", tmp_path, 0, {1: 1.0})

        download.assert_not_called()
        pool.assert_not_called()
        assert list(tmp_path.iterdir()) == []

    @pytest.mark.parametrize("bad", _NON_INT_IDS, ids=_NON_INT_IDS_CASES)
    def test_validate_upgrade_id_rejects_non_int(self, bad: object) -> None:
        from hares.data.resstock import _validate_upgrade_id

        with pytest.raises(TypeError, match="upgrade_id must be an int"):
            _validate_upgrade_id(bad)

    @pytest.mark.parametrize("bad", [-1, -100], ids=["minus-one", "minus-hundred"])
    def test_validate_upgrade_id_rejects_negative(self, bad: int) -> None:
        from hares.data.resstock import _validate_upgrade_id

        with pytest.raises(ValueError, match="upgrade_id must be >= 0"):
            _validate_upgrade_id(bad)

    def test_validate_upgrade_id_accepts_zero_and_positive(self) -> None:
        from hares.data.resstock import _validate_upgrade_id

        assert _validate_upgrade_id(0) == 0
        assert _validate_upgrade_id(11) == 11

    @pytest.mark.parametrize("bad", _NON_INT_IDS, ids=_NON_INT_IDS_CASES)
    def test_validate_bldg_id_rejects_non_int(self, bad: object) -> None:
        from hares.data.resstock import _validate_bldg_id

        with pytest.raises(TypeError, match="bldg_id must be an int"):
            _validate_bldg_id(bad)

    @pytest.mark.parametrize("bad", [0, -1], ids=["zero", "negative"])
    def test_validate_bldg_id_rejects_non_positive(self, bad: int) -> None:
        from hares.data.resstock import _validate_bldg_id

        with pytest.raises(ValueError, match="bldg_id must be >= 1"):
            _validate_bldg_id(bad)

    @pytest.mark.parametrize("bad", _NON_INT_IDS, ids=_NON_INT_IDS_CASES)
    def test_cache_and_url_builders_reject_non_int_upgrade_id(
        self, tmp_path: Path, bad: object
    ) -> None:
        from hares.data import resstock

        cfg = resstock._version_config("2024.2")
        cache_dir = _untyped(resstock._building_cache_dir)
        zip_url = _untyped(resstock._zip_url)
        meta_url = _untyped(resstock.metadata_url)

        with pytest.raises(TypeError, match="upgrade_id must be an int"):
            cache_dir(tmp_path, "2024.2", 1, bad)
        with pytest.raises(TypeError, match="upgrade_id must be an int"):
            zip_url(cfg, 1, bad)
        with pytest.raises(TypeError, match="upgrade_id must be an int"):
            meta_url(cfg, bad)

    @pytest.mark.parametrize("bad", [-1, -100], ids=["minus-one", "minus-hundred"])
    def test_cache_and_url_builders_reject_negative_upgrade_id(
        self, tmp_path: Path, bad: int
    ) -> None:
        from hares.data import resstock

        cfg = resstock._version_config("2024.2")
        cache_dir = _untyped(resstock._building_cache_dir)
        zip_url = _untyped(resstock._zip_url)
        meta_url = _untyped(resstock.metadata_url)

        with pytest.raises(ValueError, match="upgrade_id must be >= 0"):
            cache_dir(tmp_path, "2024.2", 1, bad)
        with pytest.raises(ValueError, match="upgrade_id must be >= 0"):
            zip_url(cfg, 1, bad)
        with pytest.raises(ValueError, match="upgrade_id must be >= 0"):
            meta_url(cfg, bad)

    @pytest.mark.parametrize("bad", _NON_INT_IDS, ids=_NON_INT_IDS_CASES)
    def test_cache_and_url_builders_reject_non_int_bldg_id(
        self, tmp_path: Path, bad: object
    ) -> None:
        from hares.data import resstock

        cfg = resstock._version_config("2024.2")
        cache_dir = _untyped(resstock._building_cache_dir)
        zip_url = _untyped(resstock._zip_url)

        with pytest.raises(TypeError, match="bldg_id must be an int"):
            cache_dir(tmp_path, "2024.2", bad, 0)
        with pytest.raises(TypeError, match="bldg_id must be an int"):
            zip_url(cfg, bad, 0)

    @pytest.mark.parametrize("bad", [0, -1], ids=["zero", "negative"])
    def test_cache_and_url_builders_reject_non_positive_bldg_id(
        self, tmp_path: Path, bad: int
    ) -> None:
        from hares.data import resstock

        cfg = resstock._version_config("2024.2")
        cache_dir = _untyped(resstock._building_cache_dir)
        zip_url = _untyped(resstock._zip_url)

        with pytest.raises(ValueError, match="bldg_id must be >= 1"):
            cache_dir(tmp_path, "2024.2", bad, 0)
        with pytest.raises(ValueError, match="bldg_id must be >= 1"):
            zip_url(cfg, bad, 0)

    @pytest.mark.parametrize("bad", _NON_INT_IDS, ids=_NON_INT_IDS_CASES)
    def test_fetch_building_rejects_invalid_upgrade_id_before_io(
        self, tmp_path: Path, bad: object
    ) -> None:
        from hares.data import resstock

        fetch = _untyped(resstock.fetch_resstock_building)
        with (
            mock.patch.object(resstock, "_download_file") as download,
            pytest.raises(TypeError, match="upgrade_id must be an int"),
        ):
            fetch(
                1,
                version="2024.2",
                upgrade_id=bad,
                cache_dir=tmp_path,
                metadata_path=tmp_path / "missing.parquet",
            )
        download.assert_not_called()

    def test_fetch_building_rejects_negative_upgrade_id_before_io(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        fetch = _untyped(resstock.fetch_resstock_building)
        with (
            mock.patch.object(resstock, "_download_file") as download,
            pytest.raises(ValueError, match="upgrade_id must be >= 0"),
        ):
            fetch(
                1,
                version="2024.2",
                upgrade_id=-1,
                cache_dir=tmp_path,
                metadata_path=tmp_path / "missing.parquet",
            )
        download.assert_not_called()

    @pytest.mark.parametrize("bad", _NON_INT_IDS, ids=_NON_INT_IDS_CASES)
    def test_fetch_building_rejects_invalid_bldg_id_before_io(
        self, tmp_path: Path, bad: object
    ) -> None:
        from hares.data import resstock

        fetch = _untyped(resstock.fetch_resstock_building)
        with (
            mock.patch.object(resstock, "_download_file") as download,
            pytest.raises(TypeError, match="bldg_id must be an int"),
        ):
            fetch(
                bad,
                version="2024.2",
                cache_dir=tmp_path,
                metadata_path=tmp_path / "missing.parquet",
            )
        download.assert_not_called()

    @pytest.mark.parametrize("bad", [0, -1], ids=["zero", "negative"])
    def test_fetch_building_rejects_non_positive_bldg_id_before_io(
        self, tmp_path: Path, bad: int
    ) -> None:
        from hares.data import resstock

        fetch = _untyped(resstock.fetch_resstock_building)
        with (
            mock.patch.object(resstock, "_download_file") as download,
            pytest.raises(ValueError, match="bldg_id must be >= 1"),
        ):
            fetch(
                bad,
                version="2024.2",
                cache_dir=tmp_path,
                metadata_path=tmp_path / "missing.parquet",
            )
        download.assert_not_called()

    @pytest.mark.parametrize("bad", _NON_INT_IDS, ids=_NON_INT_IDS_CASES)
    def test_fleet_rejects_invalid_upgrade_id_before_metadata(
        self, tmp_path: Path, bad: object
    ) -> None:
        from hares.data import resstock

        fleet = _untyped(resstock.fetch_resstock_fleet)
        with (
            mock.patch.object(resstock, "fetch_resstock_building") as fetch,
            pytest.raises(TypeError, match="upgrade_id must be an int"),
        ):
            fleet(
                tmp_path / "missing.parquet",
                bldg_ids=[1],
                upgrade_id=bad,
                cache_dir=tmp_path,
            )
        fetch.assert_not_called()

    def test_fleet_rejects_negative_upgrade_id_before_metadata(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        fleet = _untyped(resstock.fetch_resstock_fleet)
        with (
            mock.patch.object(resstock, "fetch_resstock_building") as fetch,
            pytest.raises(ValueError, match="upgrade_id must be >= 0"),
        ):
            fleet(
                tmp_path / "missing.parquet",
                bldg_ids=[1],
                upgrade_id=-1,
                cache_dir=tmp_path,
            )
        fetch.assert_not_called()

    @pytest.mark.parametrize("bad", _NON_INT_IDS, ids=_NON_INT_IDS_CASES)
    def test_fleet_rejects_non_int_bldg_ids_entries_before_metadata(
        self, tmp_path: Path, bad: object
    ) -> None:
        from hares.data import resstock

        fleet = _untyped(resstock.fetch_resstock_fleet)
        with (
            mock.patch.object(resstock, "fetch_resstock_building") as fetch,
            pytest.raises(TypeError, match="bldg_ids entry must be an int"),
        ):
            fleet(
                tmp_path / "missing.parquet",
                bldg_ids=[bad],
                cache_dir=tmp_path,
            )
        fetch.assert_not_called()

    @pytest.mark.parametrize(
        ("bad_bldg_ids", "bad_upgrade_id", "error_type", "message"),
        [
            ([True], 0, TypeError, "bldg_id must be an int"),
            (["1"], 0, TypeError, "bldg_id must be an int"),
            ([1], "0", TypeError, "upgrade_id must be an int"),
            ([1], -1, ValueError, "upgrade_id must be >= 0"),
            ([0], 0, ValueError, "bldg_id must be >= 1"),
            ([-1], 0, ValueError, "bldg_id must be >= 1"),
        ],
        ids=[
            "bool-building",
            "string-building",
            "string-upgrade",
            "negative-upgrade",
            "zero-building",
            "negative-building",
        ],
    )
    def test_fetch_fleet_rejects_invalid_ids_before_workers(
        self,
        tmp_path: Path,
        bad_bldg_ids: list[object],
        bad_upgrade_id: object,
        error_type: type[Exception],
        message: str,
    ) -> None:
        from hares.data import resstock

        fetch_fleet = _untyped(resstock._fetch_fleet)
        with (
            mock.patch.object(resstock, "ThreadPoolExecutor") as pool,
            pytest.raises(error_type, match=message),
        ):
            fetch_fleet(bad_bldg_ids, "2024.2", tmp_path, bad_upgrade_id, {1: 1.0})

        pool.assert_not_called()


# ---------------------------------------------------------------------------
# 17. Concurrent building cache access and atomic extraction
# ---------------------------------------------------------------------------


class TestBuildingCacheConcurrency:
    """Concurrent fetches serialise per building directory: the same scenario
    downloads once, distinct upgrades run in parallel, a failed or cancelled
    download releases the lock, and the lock table is empty once every fetch
    has finished."""

    def test_concurrent_same_building_and_upgrade_downloads_once(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock
        from hares.data._checksum import validate_cache_integrity

        zip_bytes = _make_zip(schedule_content="upgrade-two\n")
        first_download_entered = threading.Event()
        second_lock_attempted = threading.Event()
        release_first_download = threading.Event()
        counter_lock = threading.Lock()
        in_flight = 0
        max_in_flight = 0
        lock_calls = 0
        download_calls: list[str] = []

        real_lock_path = resstock._BUILDING_LOCKS.lock_path

        def counting_lock_path(path: Path):
            nonlocal lock_calls
            with counter_lock:
                lock_calls += 1
                call_number = lock_calls
            if call_number >= 2:
                second_lock_attempted.set()
            return real_lock_path(path)

        def download(url: str, dest: Path) -> None:
            nonlocal in_flight, max_in_flight
            with counter_lock:
                in_flight += 1
                max_in_flight = max(max_in_flight, in_flight)
                download_calls.append(url)
                first = len(download_calls) == 1
            try:
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(zip_bytes)
                if first:
                    first_download_entered.set()
                    assert release_first_download.wait(timeout=5.0)
            finally:
                with counter_lock:
                    in_flight -= 1

        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")
        results: list[resstock.ResStockBuilding] = []
        errors: list[BaseException] = []

        def fetch() -> None:
            try:
                results.append(
                    resstock.fetch_resstock_building(
                        1,
                        version="2024.2",
                        upgrade_id=2,
                        cache_dir=tmp_path,
                        sample_weight=1.0,
                    )
                )
            except BaseException as exc:
                errors.append(exc)

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            mock.patch.object(
                resstock._BUILDING_LOCKS, "lock_path", counting_lock_path
            ),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            first_thread = threading.Thread(target=fetch)
            first_thread.start()
            assert first_download_entered.wait(timeout=5.0)
            second_thread = threading.Thread(target=fetch)
            second_thread.start()
            # The second fetch reaches the per-directory lock while the first
            # still holds it inside the download, so any second download would
            # have to overlap the first.
            assert second_lock_attempted.wait(timeout=5.0)
            release_first_download.set()
            first_thread.join(timeout=5.0)
            second_thread.join(timeout=5.0)

        assert not errors
        assert not first_thread.is_alive()
        assert not second_thread.is_alive()
        assert max_in_flight == 1
        assert len(download_calls) == 1
        assert resstock._BUILDING_LOCKS.active_count == 0
        assert len(results) == 2
        expected_dir = tmp_path / "2024.2" / "upgrade=2" / "bldg0000001"
        for building in results:
            assert building.hpxml_path.parent == expected_dir
            assert building.schedule_path.read_text() == "upgrade-two\n"
            assert validate_cache_integrity(building.hpxml_path)
            assert validate_cache_integrity(building.schedule_path)

    def test_building_lock_wait_can_be_interrupted_on_the_main_thread(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        download_entered = threading.Event()
        release_download = threading.Event()
        wait_slice_observed = threading.Event()
        stop_signaller = threading.Event()
        errors: list[BaseException] = []
        weather = tmp_path / "weather.epw"
        weather.write_text("EPW data")

        def download(url: str, dest: Path) -> None:
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(_make_zip())
            if not download_entered.is_set():
                download_entered.set()
                if not release_download.wait(timeout=5.0):
                    raise AssertionError(
                        "the lock holder was not released after the interrupt"
                    )

        def hold_building_lock() -> None:
            try:
                resstock.fetch_resstock_building(
                    1,
                    version="2024.2",
                    cache_dir=tmp_path,
                    weather_override=weather,
                    sample_weight=1.0,
                )
            except BaseException as exc:
                errors.append(exc)

        bldg_dir = tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"
        with mock.patch.object(resstock, "_download_file", side_effect=download):
            holder = threading.Thread(target=hold_building_lock)
            holder.start()
            assert download_entered.wait(timeout=5.0)
            entry = resstock._BUILDING_LOCKS._entries[bldg_dir.resolve()]
            real_entry_lock = entry.lock
            spy_lock = _ObservingRLock(
                real_entry_lock, on_wait_slice=wait_slice_observed
            )
            entry.lock = spy_lock  # pyright: ignore[reportAttributeAccessIssue]  # thin test spy wrapping the real RLock
            signaller = _start_sigint_on_event(wait_slice_observed, stop_signaller)
            try:
                with pytest.raises(KeyboardInterrupt):
                    resstock.fetch_resstock_building(
                        1,
                        version="2024.2",
                        cache_dir=tmp_path,
                        weather_override=weather,
                        sample_weight=1.0,
                    )
                # Interrupting a waiter must never release the holder's lock.
                assert not _is_lock_free_for_other_thread(real_entry_lock)
            finally:
                entry.lock = real_entry_lock
                stop_signaller.set()
                wait_slice_observed.set()
                release_download.set()
                signaller.join(timeout=5.0)
                holder.join(timeout=5.0)

        assert spy_lock.acquire_calls >= 1
        assert not holder.is_alive()
        assert not signaller.is_alive()
        assert not errors
        assert _is_lock_free_for_other_thread(real_entry_lock)
        assert resstock._BUILDING_LOCKS.active_count == 0

    def test_interrupt_after_building_lock_acquire_releases_lock_and_clears_entry(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        inner_lock = threading.RLock()
        fault_lock = _InterruptAfterAcquireRLock(inner_lock)
        real_lock_entry = resstock._LockEntry
        weather = tmp_path / "weather.epw"
        weather.write_text("EPW data")

        def make_entry():
            return real_lock_entry(lock=fault_lock)  # pyright: ignore[reportArgumentType]  # thin fault wrapper around real RLock

        with (
            mock.patch.object(resstock, "_LockEntry", make_entry),
            pytest.raises(KeyboardInterrupt),
        ):
            resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                weather_override=weather,
                sample_weight=1.0,
            )

        assert fault_lock.acquire_calls == 1
        assert _is_lock_free_for_other_thread(inner_lock)
        assert resstock._BUILDING_LOCKS.active_count == 0

        # A retained keyed entry (shared with another waiter) must also remain
        # unlocked after one caller is interrupted right after acquiring it.
        locks = resstock._KeyedLocks()
        target_path = tmp_path / "2024.2" / "upgrade=0" / "bldg0000002"
        key = target_path.resolve()
        retained_inner = threading.RLock()
        retained_fault = _InterruptAfterAcquireRLock(retained_inner)
        retained_entry = real_lock_entry(lock=retained_fault, waiters=1)  # pyright: ignore[reportArgumentType]  # thin fault wrapper around real RLock
        locks._entries[key] = retained_entry

        with pytest.raises(KeyboardInterrupt):
            with locks.lock_path(target_path):
                pass

        assert retained_fault.acquire_calls == 1
        assert key in locks._entries
        assert retained_entry.waiters == 1
        assert _is_lock_free_for_other_thread(retained_inner)

    @pytest.mark.parametrize(
        "scenarios",
        [
            ((1, 0), (1, 3)),
            ((1, 0), (2, 0)),
        ],
        ids=["distinct-upgrades", "distinct-buildings"],
    )
    def test_concurrent_distinct_cache_directories_download_in_parallel(
        self,
        tmp_path: Path,
        scenarios: tuple[tuple[int, int], tuple[int, int]],
    ) -> None:
        from hares.data import resstock
        from hares.data._checksum import validate_cache_integrity

        cfg = resstock._version_config("2024.2")
        zip_by_url = {
            resstock._zip_url(cfg, bldg_id, upgrade_id): _make_zip(
                schedule_content=f"bldg={bldg_id} upgrade={upgrade_id}\n"
            )
            for bldg_id, upgrade_id in scenarios
        }
        download_barrier = threading.Barrier(2, timeout=5.0)
        download_calls: list[str] = []
        calls_lock = threading.Lock()

        def download(url: str, dest: Path) -> None:
            with calls_lock:
                download_calls.append(url)
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(zip_by_url[url])
            # Both directories must be downloading at once. A shared lock
            # would leave the first caller waiting here until the barrier
            # times out instead of reaching the second caller.
            download_barrier.wait()

        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")
        results: dict[tuple[int, int], resstock.ResStockBuilding] = {}
        errors: list[BaseException] = []
        start = threading.Barrier(2, timeout=5.0)

        def fetch(bldg_id: int, upgrade_id: int) -> None:
            try:
                start.wait()
                results[(bldg_id, upgrade_id)] = resstock.fetch_resstock_building(
                    bldg_id,
                    version="2024.2",
                    upgrade_id=upgrade_id,
                    cache_dir=tmp_path,
                    sample_weight=1.0,
                )
            except BaseException as exc:
                errors.append(exc)

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            threads = [
                threading.Thread(target=fetch, args=scenario)
                for scenario in scenarios
            ]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join(timeout=10.0)

        assert not errors
        assert all(not thread.is_alive() for thread in threads)
        assert resstock._BUILDING_LOCKS.active_count == 0
        assert sorted(download_calls) == sorted(zip_by_url)
        assert set(results) == set(scenarios)
        for bldg_id, upgrade_id in scenarios:
            building = results[(bldg_id, upgrade_id)]
            assert building.schedule_path.read_text() == (
                f"bldg={bldg_id} upgrade={upgrade_id}\n"
            )
            assert building.hpxml_path.parent == (
                tmp_path
                / "2024.2"
                / f"upgrade={upgrade_id}"
                / f"bldg{bldg_id:07d}"
            )
            assert validate_cache_integrity(building.hpxml_path)
            assert validate_cache_integrity(building.schedule_path)

    def test_failed_download_releases_the_lock_and_lets_the_next_fetch_proceed(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock
        from hares.data._checksum import validate_cache_integrity

        attempts = [0]

        def download(url: str, dest: Path) -> None:
            attempts[0] += 1
            if attempts[0] == 1:
                raise ConnectionError("network down")
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(_make_zip(schedule_content="recovered\n"))

        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            with pytest.raises(ConnectionError):
                resstock.fetch_resstock_building(
                    1,
                    version="2024.2",
                    cache_dir=tmp_path,
                    sample_weight=1.0,
                )
            assert resstock._BUILDING_LOCKS.active_count == 0
            recovered = resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                sample_weight=1.0,
            )

        assert recovered.schedule_path.read_text() == "recovered\n"
        assert validate_cache_integrity(recovered.hpxml_path)
        assert validate_cache_integrity(recovered.schedule_path)

    def test_cancelled_download_releases_the_lock(self, tmp_path: Path) -> None:
        from hares.data import resstock

        def download(url: str, dest: Path) -> None:
            raise resstock._DownloadCancelled

        with mock.patch.object(resstock, "_download_file", side_effect=download):
            with pytest.raises(resstock._DownloadCancelled):
                resstock.fetch_resstock_building(
                    1,
                    version="2024.2",
                    cache_dir=tmp_path,
                    sample_weight=1.0,
                )

        assert resstock._BUILDING_LOCKS.active_count == 0

    def test_keyboard_interrupt_releases_the_lock_and_allows_recovery(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock
        from hares.data._checksum import validate_cache_integrity

        attempts = 0
        weather = tmp_path / "weather.epw"
        weather.write_text("EPW data")

        def download(url: str, dest: Path) -> None:
            nonlocal attempts
            attempts += 1
            if attempts == 1:
                raise KeyboardInterrupt
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(_make_zip(schedule_content="recovered\n"))

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            pytest.raises(KeyboardInterrupt),
        ):
            resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                weather_override=weather,
                sample_weight=1.0,
            )

        assert resstock._BUILDING_LOCKS.active_count == 0

        with mock.patch.object(resstock, "_download_file", side_effect=download):
            recovered = resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                weather_override=weather,
                sample_weight=1.0,
            )

        assert attempts == 2
        assert recovered.schedule_path.read_text() == "recovered\n"
        assert validate_cache_integrity(recovered.hpxml_path)
        assert validate_cache_integrity(recovered.schedule_path)
        assert resstock._BUILDING_LOCKS.active_count == 0

    def test_building_lock_is_released_before_the_weather_fetch(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        def download(url: str, dest: Path) -> None:
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(_make_zip())

        observed_active_counts: list[int] = []

        def record_weather(*args: object, **kwargs: object) -> Path:
            observed_active_counts.append(resstock._BUILDING_LOCKS.active_count)
            return tmp_path / "weather.epw"

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            mock.patch.object(
                resstock, "_fetch_weather_for_station", side_effect=record_weather
            ),
        ):
            resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                sample_weight=1.0,
            )

        # The per-directory lock must not be held while _WEATHER_LOCK is taken.
        assert observed_active_counts == [0]
        assert resstock._BUILDING_LOCKS.active_count == 0

    def test_corrupt_zip_exhaustion_leaves_no_partial_cache_files(
        self, tmp_path: Path
    ) -> None:
        from hares.data.resstock import ZipIntegrityError, _download_and_extract_zip

        dest_dir = tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"

        def download(url: str, dest: Path) -> None:
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(b"not a zip file")

        with (
            mock.patch("hares.data.resstock._download_file", side_effect=download),
            mock.patch("hares.data.resstock._wait_before_retry"),
            pytest.raises(ZipIntegrityError),
        ):
            _download_and_extract_zip("https://example.com/b.zip", dest_dir)

        assert not dest_dir.exists()

    def test_atomic_publish_replaces_sidecars_before_payloads(
        self, tmp_path: Path
    ) -> None:
        from hares.data._checksum import validate_cache_integrity
        from hares.data.resstock import _download_and_extract_zip

        zip_bytes = _make_zip()
        dest_dir = tmp_path / "extracted"
        original_replace = Path.replace
        published_names: list[str] = []

        def recording_replace(self: Path, target: str | Path) -> Path:
            target_path = Path(target)
            if target_path.parent == dest_dir:
                published_names.append(target_path.name)
                if target_path.suffix in (".xml", ".csv"):
                    sidecar = target_path.parent / f"{target_path.name}.sha256"
                    assert sidecar.exists(), (
                        f"payload {target_path.name} published before its sidecar"
                    )
            return original_replace(self, target_path)

        with (
            mock.patch(
                "hares.data.resstock._download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            mock.patch.object(Path, "replace", recording_replace),
        ):
            _download_and_extract_zip("https://example.com/b.zip", dest_dir)

        expected_sidecars = {"home.xml.sha256", "in.schedules.csv.sha256"}
        expected_payloads = {"home.xml", "in.schedules.csv"}
        assert expected_sidecars.issubset(published_names)
        assert expected_payloads.issubset(published_names)
        for payload_name in expected_payloads:
            sidecar_name = f"{payload_name}.sha256"
            assert published_names.index(sidecar_name) < published_names.index(
                payload_name
            )
        assert not any(
            path.name.startswith(".tmp-extract-") for path in dest_dir.iterdir()
        )
        assert validate_cache_integrity(dest_dir / "home.xml")
        assert validate_cache_integrity(dest_dir / "in.schedules.csv")

    @pytest.mark.parametrize(
        "blocked_name", ["home.xml", "zz-extra.dat"], ids=["payload", "last-member"]
    )
    def test_publish_failure_cleans_staging_and_allows_recovery(
        self, tmp_path: Path, blocked_name: str
    ) -> None:
        from hares.data import resstock
        from hares.data._checksum import validate_cache_integrity

        dest_dir = tmp_path / "2024.2" / "upgrade=0" / "bldg0000001"
        blocked_path = dest_dir / blocked_name
        dest_dir.mkdir(parents=True)
        # A directory at a member's destination makes its rename fail through
        # the real filesystem, without patching the production rename mechanism.
        blocked_path.mkdir()
        weather = tmp_path / "weather.epw"
        weather.write_text("EPW data")
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("home.xml", _minimal_hpxml("G0800130"))
            zf.writestr("in.schedules.csv", "hour,value\n0,1.0\n")
            zf.writestr("zz-extra.dat", "kept\n")
        zip_bytes = buf.getvalue()

        with (
            mock.patch.object(
                resstock,
                "_download_file",
                side_effect=_fake_download(zip_bytes, tmp_path),
            ),
            pytest.raises(OSError),
        ):
            resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                weather_override=weather,
                sample_weight=1.0,
            )

        assert resstock._BUILDING_LOCKS.active_count == 0
        assert blocked_path.is_dir()
        assert list(dest_dir.glob(".tmp-extract-*")) == []

        blocked_path.rmdir()
        with mock.patch.object(
            resstock,
            "_download_file",
            side_effect=_fake_download(zip_bytes, tmp_path),
        ) as download:
            recovered = resstock.fetch_resstock_building(
                1,
                version="2024.2",
                cache_dir=tmp_path,
                weather_override=weather,
                sample_weight=1.0,
            )

        assert download.call_count == 1
        assert (dest_dir / "zz-extra.dat").read_text() == "kept\n"
        assert validate_cache_integrity(recovered.hpxml_path)
        assert validate_cache_integrity(recovered.schedule_path)
        assert list(dest_dir.glob(".tmp-extract-*")) == []
        assert resstock._BUILDING_LOCKS.active_count == 0

    def test_concurrent_fleet_upgrades_share_weather_without_deadlock(
        self, tmp_path: Path
    ) -> None:
        from hares.data import resstock

        cfg = resstock._version_config("2024.2")
        upgrade_ids = (0, 3, 11)
        bldg_ids = [1, 2]
        zip_by_url = {
            resstock._zip_url(cfg, bldg_id, upgrade_id): _make_zip(
                schedule_content=f"upgrade={upgrade_id} bldg={bldg_id}\n"
            )
            for upgrade_id in upgrade_ids
            for bldg_id in bldg_ids
        }
        download_calls: list[str] = []
        calls_lock = threading.Lock()

        def download(url: str, dest: Path) -> None:
            with calls_lock:
                download_calls.append(url)
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(zip_by_url[url])

        dummy_epw = tmp_path / "dummy.epw"
        dummy_epw.write_text("EPW data")
        meta = tmp_path / "metadata.parquet"
        meta.write_bytes(_make_metadata_parquet(bldg_ids))
        results: dict[int, list[resstock.ResStockBuilding]] = {}
        errors: list[BaseException] = []
        start = threading.Barrier(len(upgrade_ids), timeout=5.0)

        def run(upgrade_id: int) -> None:
            start.wait()
            try:
                results[upgrade_id] = resstock.fetch_resstock_fleet(
                    meta,
                    bldg_ids=bldg_ids,
                    version="2024.2",
                    upgrade_id=upgrade_id,
                    cache_dir=tmp_path,
                )
            except BaseException as exc:
                errors.append(exc)

        with (
            mock.patch.object(resstock, "_download_file", side_effect=download),
            mock.patch(
                "hares.data.weather.get_epw_for_fips", return_value=dummy_epw
            ),
        ):
            threads = [
                threading.Thread(target=run, args=(upgrade_id,))
                for upgrade_id in upgrade_ids
            ]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join(timeout=15.0)

        assert not errors
        assert all(not thread.is_alive() for thread in threads)
        assert resstock._BUILDING_LOCKS.active_count == 0
        assert sorted(url for url in download_calls if url.endswith(".zip")) == (
            sorted(zip_by_url)
        )
        for upgrade_id in upgrade_ids:
            by_id = {
                building.bldg_id: building for building in results[upgrade_id]
            }
            assert set(by_id) == set(bldg_ids)
            for bldg_id, building in by_id.items():
                assert building.schedule_path.read_text() == (
                    f"upgrade={upgrade_id} bldg={bldg_id}\n"
                )
                assert building.hpxml_path.parent == (
                    tmp_path
                    / "2024.2"
                    / f"upgrade={upgrade_id}"
                    / f"bldg{bldg_id:07d}"
                )
                assert building.weather_path == dummy_epw
