"""Behavioural tests for scripts/eplus_weather.py.

The converter must produce a complete dated EPW for EnergyPlus, copy measured
fields exactly, synthesize the documented fields deterministically, and reject
every malformed row, timestamp, range and station header. HARES consumes the
same source CSV through its native ResStock weather path.
"""

from __future__ import annotations

import hashlib
import math
import sys
from collections.abc import Callable
from datetime import datetime, timedelta
from pathlib import Path

import pytest
from polars.testing import assert_frame_equal

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SCRIPTS_DIR = _REPO_ROOT / "scripts"
sys.path.insert(0, str(_SCRIPTS_DIR))
import eplus_weather as _sut  # noqa: E402

sys.path.pop(0)

_HEADER = ",".join(_sut.MEASURED_COLUMNS)
_SIGMA = 5.670374419e-8


def _station() -> _sut.StationHeader:
    return _sut.StationHeader(
        name="Phoenix Sky Harbor_AZ",
        state_province="AZ",
        country="USA",
        source="Reconstructed ResStock AMY2018 public CSV",
        wmo="722780",
        latitude_deg=33.44,
        longitude_deg=-111.99,
        utc_offset_h=-7.0,
        elevation_m=346.0,
    )


def _synthetic_rows(start_year: int = 2018) -> list[list[str]]:
    start = datetime(start_year, 1, 1, 1, 0, 0)
    count = 8784 if start_year % 4 == 0 else 8760
    rows: list[list[str]] = []
    for index in range(count):
        stamp = start + timedelta(hours=index)
        hour = stamp.hour if stamp.hour != 0 else 24
        daytime = 8 <= hour <= 18
        dry_bulb = -5.0 + (index % 40) * 0.75
        rh = 40.0 + (index % 60)
        wind_speed = 0.5 + (index % 20) * 0.25
        wind_dir = float((index * 7) % 361)
        ghi = 600.0 if daytime else 0.0
        dni = 450.0 if daytime else 0.0
        dhi = 150.0 if daytime else 0.0
        rows.append(
            [
                stamp.strftime("%Y-%m-%d %H:%M:%S"),
                f"{dry_bulb:.2f}",
                f"{rh:.2f}",
                f"{wind_speed:.2f}",
                f"{wind_dir:.2f}",
                f"{ghi:.2f}",
                f"{dni:.2f}",
                f"{dhi:.2f}",
            ]
        )
    return rows


def _write_csv(path: Path, rows: list[list[str]], header: str = _HEADER) -> Path:
    lines = [header, *[",".join(row) for row in rows]]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


@pytest.fixture(scope="module")
def weather_csv(tmp_path_factory: pytest.TempPathFactory) -> Path:
    directory = tmp_path_factory.mktemp("eplus-weather")
    return _write_csv(directory / "synthetic_2018.csv", _synthetic_rows(2018))


def _epw_data_rows(epw_text: str) -> list[list[str]]:
    lines = epw_text.splitlines()
    return [line.split(",") for line in lines[8:] if line.strip()]


def _expected_cover(ghi: float, dhi: float) -> float:
    fraction = min(max(dhi / ghi, 0.0), 1.0)
    return min(max(10.0 * fraction * fraction, 0.0), 10.0)


def _expected_ir(dry_bulb: float, dew_point: float, cover: float) -> float:
    dew_point_k = dew_point + 273.15
    clear = 0.787 + 0.764 * math.log(dew_point_k / 273.15)
    n = cover
    emissivity = clear * (1 + 0.0224 * n - 0.0035 * n * n + 0.00028 * n * n * n)
    emissivity = min(max(emissivity, 0.0), 1.0)
    return emissivity * _SIGMA * (dry_bulb + 273.15) ** 4


def test_conversion_writes_complete_epw_with_copied_and_synthesized_fields(
    weather_csv: Path, tmp_path: Path
) -> None:
    output = tmp_path / "weather.epw"
    conversion = _sut.convert_resstock_csv_to_epw(weather_csv, _station(), output)
    lines = output.read_text(encoding="utf-8").splitlines()

    assert len(lines) == 8 + 8760
    assert lines[0].startswith(
        "LOCATION,Phoenix Sky Harbor_AZ,AZ,USA,Reconstructed ResStock AMY2018 public CSV,"
        "722780,33.44,-111.99,-7,346"
    )
    assert lines[1] == "DESIGN CONDITIONS,0"
    assert lines[3] == "GROUND TEMPERATURES,0"
    assert lines[4] == "HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0"
    assert lines[7] == "DATA PERIODS,1,1,Data,Monday,1/1/2018,12/31/2018"

    rows = _epw_data_rows("\n".join(lines))
    first = rows[0]
    assert len(first) == 35
    assert first[:5] == ["2018", "1", "1", "1", "0"]
    assert float(first[6]) == pytest.approx(-5.0)
    assert float(first[8]) == pytest.approx(40.0)
    assert int(first[9]) == conversion.pressure_pa == 97237
    assert float(first[13]) == 0.0
    assert float(first[14]) == 0.0
    assert float(first[15]) == 0.0

    daytime_index = 7  # 2018-01-01 08:00:00
    day_row = rows[daytime_index]
    source_day = _synthetic_rows(2018)[daytime_index]
    assert float(day_row[6]) == pytest.approx(float(source_day[1]))
    assert float(day_row[8]) == pytest.approx(float(source_day[2]))
    assert float(day_row[13]) == pytest.approx(float(source_day[5]))
    assert float(day_row[14]) == pytest.approx(float(source_day[6]))
    assert float(day_row[15]) == pytest.approx(float(source_day[7]))
    assert float(day_row[20]) == pytest.approx(float(source_day[4]))
    assert float(day_row[21]) == pytest.approx(float(source_day[3]))

    expected_cover_day = _expected_cover(600.0, 150.0)
    assert float(day_row[22]) == pytest.approx(expected_cover_day)
    assert float(day_row[23]) == pytest.approx(expected_cover_day)
    assert float(rows[6][23]) == pytest.approx(expected_cover_day)
    assert float(first[23]) == pytest.approx(expected_cover_day)

    dew_point = _sut.magnus_dew_point_c(-5.0, 40.0)
    assert float(first[7]) == pytest.approx(dew_point)
    assert float(first[12]) == pytest.approx(_expected_ir(-5.0, dew_point, expected_cover_day))
    assert float(first[33]) == 0.0
    assert float(first[34]) == 0.0
    assert conversion.row_count == 8760
    assert conversion.leap_year is False
    assert conversion.station_elevation_m == 346.0
    assert dict(conversion.synthesis)["horizontal_infrared"].startswith("Clark-Allen")


def test_conversion_is_deterministic(weather_csv: Path, tmp_path: Path) -> None:
    first = tmp_path / "first.epw"
    second = tmp_path / "second.epw"
    result_one = _sut.convert_resstock_csv_to_epw(weather_csv, _station(), first)
    result_two = _sut.convert_resstock_csv_to_epw(weather_csv, _station(), second)

    assert first.read_bytes() == second.read_bytes()
    assert result_one.output_sha256 == result_two.output_sha256
    assert result_one.source_sha256 == hashlib.sha256(weather_csv.read_bytes()).hexdigest()


def test_source_csv_and_epw_synthesis_match_in_hares(weather_csv: Path, tmp_path: Path) -> None:
    output = tmp_path / "weather.epw"
    _sut.convert_resstock_csv_to_epw(weather_csv, _station(), output)
    lines = output.read_text(encoding="utf-8").splitlines()
    lines[7] = "DATA PERIODS,1,1,Data,Monday, 1/ 1,12/31"
    hares_readable_epw = tmp_path / "weather-hares-header.epw"
    hares_readable_epw.write_text("\n".join(lines) + "\n", encoding="utf-8")
    station = _station()

    from hares import parse_epw, parse_resstock_csv

    source = parse_resstock_csv(
        str(weather_csv),
        station.elevation_m,
        station.latitude_deg,
        station.longitude_deg,
        station.utc_offset_h,
    )
    converted = parse_epw(str(hares_readable_epw))

    assert len(source) == len(converted) == 8760
    assert_frame_equal(
        source.to_polars().drop("surface_albedo", "horizontal_infrared_w_m2"),
        converted.to_polars().drop("surface_albedo", "horizontal_infrared_w_m2"),
        check_exact=False,
        rel_tol=1e-6,
        abs_tol=1e-6,
    )


def test_leap_year_conversion_emits_8784_rows_and_leap_flag(tmp_path: Path) -> None:
    leap_csv = _write_csv(tmp_path / "leap_2020.csv", _synthetic_rows(2020))
    output = tmp_path / "leap.epw"
    conversion = _sut.convert_resstock_csv_to_epw(leap_csv, _station(), output)
    lines = output.read_text(encoding="utf-8").splitlines()

    assert conversion.leap_year is True
    assert conversion.start_year == 2020
    assert conversion.row_count == 8784
    assert len(lines) == 8 + 8784
    assert lines[4] == "HOLIDAYS/DAYLIGHT SAVINGS,Yes,0,0,0"
    assert lines[7] == "DATA PERIODS,1,1,Data,Wednesday,1/1/2020,12/31/2020"
    assert "2020,2,29,1,0," in "\n".join(lines[8:])


def _copy_with_lines(source: Path, destination: Path, lines: list[str]) -> Path:
    destination.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return destination


def _base_lines(weather_csv: Path) -> list[str]:
    return weather_csv.read_text(encoding="utf-8").splitlines()


def test_rejects_wrong_row_count(tmp_path: Path, weather_csv: Path) -> None:
    lines = _base_lines(weather_csv)
    bad = _copy_with_lines(weather_csv, tmp_path / "short.csv", lines[:-1])
    with pytest.raises(_sut.WeatherConversionError, match="8760 hourly rows"):
        _sut.convert_resstock_csv_to_epw(bad, _station(), tmp_path / "out.epw")


def test_rejects_missing_or_misspelled_header_column(tmp_path: Path, weather_csv: Path) -> None:
    lines = _base_lines(weather_csv)
    lines[0] = lines[0].replace("Dry Bulb Temperature [°C]", "Dry Bulb Temperature [C]")
    bad = _copy_with_lines(weather_csv, tmp_path / "header.csv", lines)
    with pytest.raises(_sut.WeatherConversionError, match="CSV header must be exactly"):
        _sut.convert_resstock_csv_to_epw(bad, _station(), tmp_path / "out.epw")


def _duplicate_timestamp(lines: list[str]) -> None:
    lines[2] = lines[1]


def _gap_timestamp(lines: list[str]) -> None:
    tail = lines[2][lines[2].index(",") :]
    lines[2] = "2018-01-01 03:00:00" + tail


def _wrong_first_timestamp(lines: list[str]) -> None:
    tail = lines[1][lines[1].index(",") :]
    lines[1] = "2018-01-01 02:00:00" + tail


@pytest.mark.parametrize(
    ("mutate", "pattern"),
    [
        (_duplicate_timestamp, "row 3"),
        (_gap_timestamp, "row 3"),
        (_wrong_first_timestamp, "first timestamp"),
    ],
    ids=["duplicate-timestamp", "timestamp-gap", "bad-first-timestamp"],
)
def test_rejects_bad_timestamp_sequences(
    tmp_path: Path,
    weather_csv: Path,
    mutate: Callable[[list[str]], None],
    pattern: str,
) -> None:
    lines = _base_lines(weather_csv)
    mutate(lines)
    bad = _copy_with_lines(weather_csv, tmp_path / "timestamps.csv", lines)
    with pytest.raises(_sut.WeatherConversionError, match=pattern):
        _sut.convert_resstock_csv_to_epw(bad, _station(), tmp_path / "out.epw")


@pytest.mark.parametrize(
    ("column", "value", "pattern"),
    [
        (1, "nan", "not finite"),
        (1, "80", "dry_bulb out of range"),
        (2, "150", "relative_humidity out of range"),
        (3, "-1", "wind_speed out of range"),
        (4, "361", "wind_direction out of range"),
        (5, "2000", "ghi out of range"),
        (6, "2000", "dni out of range"),
        (7, "900", "dhi out of range"),
    ],
    ids=["nan", "dry-bulb", "rh", "wind-speed", "wind-dir", "ghi", "dni", "dhi"],
)
def test_rejects_out_of_range_or_non_finite_values(
    tmp_path: Path,
    weather_csv: Path,
    column: int,
    value: str,
    pattern: str,
) -> None:
    lines = _base_lines(weather_csv)
    fields = lines[1].split(",")
    fields[column] = value
    lines[1] = ",".join(fields)
    bad = _copy_with_lines(weather_csv, tmp_path / "bad_value.csv", lines)
    with pytest.raises(_sut.WeatherConversionError, match=pattern):
        _sut.convert_resstock_csv_to_epw(bad, _station(), tmp_path / "out.epw")


def test_rejects_invalid_station_headers() -> None:
    with pytest.raises(_sut.WeatherConversionError, match="station elevation"):
        _sut.StationHeader(
            name="Test",
            state_province="AZ",
            country="USA",
            source="test",
            wmo="",
            latitude_deg=33.0,
            longitude_deg=-112.0,
            utc_offset_h=-7.0,
            elevation_m=float("nan"),
        )
    with pytest.raises(_sut.WeatherConversionError, match="station elevation"):
        _sut.StationHeader(
            name="Test",
            state_province="AZ",
            country="USA",
            source="test",
            wmo="",
            latitude_deg=33.0,
            longitude_deg=-112.0,
            utc_offset_h=-7.0,
            elevation_m=9000.0,
        )
    with pytest.raises(_sut.WeatherConversionError, match="must not contain a comma"):
        _sut.StationHeader(
            name="Test, AZ",
            state_province="AZ",
            country="USA",
            source="test",
            wmo="",
            latitude_deg=33.0,
            longitude_deg=-112.0,
            utc_offset_h=-7.0,
            elevation_m=300.0,
        )


def test_sky_cover_uses_long_dark_run_default(tmp_path: Path) -> None:
    rows = _synthetic_rows(2018)
    for row in rows:
        row[5] = "0.00"
        row[6] = "0.00"
        row[7] = "0.00"
    csv_path = _write_csv(tmp_path / "dark.csv", rows)
    output = tmp_path / "dark.epw"
    _sut.convert_resstock_csv_to_epw(csv_path, _station(), output)
    data = _epw_data_rows(output.read_text(encoding="utf-8"))
    assert all(float(row[22]) == pytest.approx(5.0) for row in data)
    assert all(float(row[23]) == pytest.approx(5.0) for row in data)


def test_validate_epw_alignment_accepts_covered_mid_year_run(
    weather_csv: Path, tmp_path: Path
) -> None:
    epw = tmp_path / "weather.epw"
    _sut.convert_resstock_csv_to_epw(weather_csv, _station(), epw)

    alignment = _sut.validate_epw_alignment(
        weather_csv,
        epw,
        requested_start="2018-07-01T00:00:00-07:00",
        duration_days=30,
    )

    assert alignment.requested_start == "2018-07-01T00:00:00-07:00"
    assert alignment.requested_days == 30
    assert alignment.max_abs_dry_bulb_diff_c == 0.0


def _aligned_epw(weather_csv: Path, tmp_path: Path) -> Path:
    epw = tmp_path / "weather.epw"
    _sut.convert_resstock_csv_to_epw(weather_csv, _station(), epw)
    return epw


def test_validate_epw_alignment_accepts_exact_dry_bulb_boundary(
    weather_csv: Path, tmp_path: Path
) -> None:
    source_lines = weather_csv.read_text(encoding="utf-8").splitlines()
    first_fields = source_lines[1].split(",")
    first_fields[1] = "0.00"
    source_lines[1] = ",".join(first_fields)
    source_csv = tmp_path / "boundary.csv"
    source_csv.write_text("\n".join(source_lines) + "\n", encoding="utf-8")

    epw = tmp_path / "weather.epw"
    _sut.convert_resstock_csv_to_epw(source_csv, _station(), epw)
    lines = epw.read_text(encoding="utf-8").splitlines()
    fields = lines[8].split(",")
    fields[6] = "0.05"
    lines[8] = ",".join(fields)
    epw.write_text("\n".join(lines) + "\n", encoding="utf-8")

    alignment = _sut.validate_epw_alignment(
        source_csv,
        epw,
        requested_start="2018-01-01T00:00:00-07:00",
        duration_days=365,
    )

    assert alignment.max_abs_dry_bulb_diff_c == 0.05


def test_validate_epw_alignment_rejects_dry_bulb_above_boundary(
    weather_csv: Path, tmp_path: Path
) -> None:
    epw = _aligned_epw(weather_csv, tmp_path)
    lines = epw.read_text(encoding="utf-8").splitlines()
    fields = lines[8].split(",")
    fields[6] = "-4.94"
    lines[8] = ",".join(fields)
    epw.write_text("\n".join(lines) + "\n", encoding="utf-8")

    with pytest.raises(_sut.WeatherConversionError, match="exceeds 0.05 C"):
        _sut.validate_epw_alignment(
            weather_csv,
            epw,
            requested_start="2018-01-01T00:00:00-07:00",
            duration_days=365,
        )


def test_validate_epw_alignment_rejects_row_count_mismatch(
    weather_csv: Path, tmp_path: Path
) -> None:
    epw = _aligned_epw(weather_csv, tmp_path)
    lines = epw.read_text(encoding="utf-8").splitlines()
    epw.write_text("\n".join(lines[:-1]) + "\n", encoding="utf-8")

    with pytest.raises(_sut.WeatherConversionError, match="EPW has 8759 rows"):
        _sut.validate_epw_alignment(
            weather_csv,
            epw,
            requested_start="2018-01-01T00:00:00-07:00",
            duration_days=365,
        )


def test_validate_epw_alignment_rejects_timestamp_mismatch(
    weather_csv: Path, tmp_path: Path
) -> None:
    epw = _aligned_epw(weather_csv, tmp_path)
    lines = epw.read_text(encoding="utf-8").splitlines()
    fields = lines[8].split(",")
    fields[3] = "2"
    lines[8] = ",".join(fields)
    epw.write_text("\n".join(lines) + "\n", encoding="utf-8")

    with pytest.raises(_sut.WeatherConversionError, match="EPW timestamp"):
        _sut.validate_epw_alignment(
            weather_csv,
            epw,
            requested_start="2018-01-01T00:00:00-07:00",
            duration_days=365,
        )


def test_validate_epw_alignment_rejects_start_before_weather_coverage(
    weather_csv: Path, tmp_path: Path
) -> None:
    epw = _aligned_epw(weather_csv, tmp_path)

    with pytest.raises(_sut.WeatherConversionError, match="after the requested run start"):
        _sut.validate_epw_alignment(
            weather_csv,
            epw,
            requested_start="2017-12-31T00:00:00-07:00",
            duration_days=1,
        )


def test_validate_epw_alignment_rejects_end_past_weather_coverage(
    weather_csv: Path, tmp_path: Path
) -> None:
    epw = _aligned_epw(weather_csv, tmp_path)

    with pytest.raises(_sut.WeatherConversionError, match="weather ends"):
        _sut.validate_epw_alignment(
            weather_csv,
            epw,
            requested_start="2018-12-31T00:00:00-07:00",
            duration_days=2,
        )


def _write_dark_gap_csv(tmp_path: Path, name: str, *, dark_hours: int) -> Path:
    rows = _synthetic_rows(2018)
    for row in rows:
        row[5] = "0.00"
        row[6] = "0.00"
        row[7] = "0.00"
    before = 500
    after = before + 1 + dark_hours
    for index in (before, after):
        rows[index][5] = "600.00"
        rows[index][6] = "450.00"
        rows[index][7] = "150.00"
    return _write_csv(tmp_path / name, rows)


def test_dark_run_of_exactly_48_hours_is_interpolated(tmp_path: Path) -> None:
    csv_path = _write_dark_gap_csv(tmp_path, "gap48.csv", dark_hours=48)
    output = tmp_path / "gap48.epw"
    _sut.convert_resstock_csv_to_epw(csv_path, _station(), output)
    data = _epw_data_rows(output.read_text(encoding="utf-8"))

    expected = _expected_cover(600.0, 150.0)
    for index in range(501, 549):
        assert float(data[index][22]) == pytest.approx(expected)
        assert float(data[index][23]) == pytest.approx(expected)
    assert float(data[0][22]) == pytest.approx(5.0)


def test_dark_run_of_49_hours_uses_long_run_default(tmp_path: Path) -> None:
    csv_path = _write_dark_gap_csv(tmp_path, "gap49.csv", dark_hours=49)
    output = tmp_path / "gap49.epw"
    _sut.convert_resstock_csv_to_epw(csv_path, _station(), output)
    data = _epw_data_rows(output.read_text(encoding="utf-8"))

    expected = _expected_cover(600.0, 150.0)
    assert float(data[500][22]) == pytest.approx(expected)
    assert float(data[550][22]) == pytest.approx(expected)
    for index in range(501, 550):
        assert float(data[index][22]) == pytest.approx(5.0)
        assert float(data[index][23]) == pytest.approx(5.0)
