#!/usr/bin/env python3
"""Strict conversion of an 8-column ResStock-style weather CSV to an EPW file.

The ResStock AMY and NZERTF Year 1 weather files carry the measured hourly
fields (dry bulb, relative humidity, wind speed, wind direction, GHI, DNI and
DHI) and no station metadata or full EPW field set. This module converts the
CSV to an hourly EPW using the same synthesis cascade HARES applies when it
parses the CSV:

- Dry bulb, relative humidity, wind speed, wind direction, GHI, DNI and DHI
  are copied row for row (hourly, end-of-interval stamps).
- Dew point uses the August-Roche-Magnus approximation.
- Station pressure uses the ISA standard atmosphere at the station elevation.
- Opaque sky cover uses the daytime diffuse fraction ``10 * (DHI / GHI)^2``,
  linearly interpolated across dark runs of at most 48 hours and defaulting
  to 5 tenths for longer dark runs.
- Horizontal infrared radiation uses Clark-Allen clear-sky emissivity with the
  Walton cloud correction, converted to W/m^2 at the dry-bulb temperature.
- Total sky cover mirrors the opaque estimate; precipitation, snow depth,
  illuminance, precipitable water and aerosol optical depth are zero. The
  remaining missing-data fields use EnergyPlus-neutral placeholders.

The station elevation is the weather-station elevation written to EPW
``LOCATION``. It is independent of HPXML building-site metadata, which matched
OpenStudio-HPXML generation uses separately for IDF ``Site:Location``.

Every input row, timestamp, range and header field is validated; malformed
input raises :class:`WeatherConversionError` naming the row or field rather
than substituting a silent default.
"""

from __future__ import annotations

import csv
import hashlib
import io
import math
from dataclasses import dataclass
from datetime import datetime, timedelta
from pathlib import Path
from typing import Final

__all__ = [
    "MEASURED_COLUMNS",
    "StationHeader",
    "WeatherAlignment",
    "WeatherConversion",
    "WeatherConversionError",
    "convert_resstock_csv_to_epw",
    "render_epw",
    "validate_epw_alignment",
]

MEASURED_COLUMNS: Final[tuple[str, ...]] = (
    "date_time",
    "Dry Bulb Temperature [°C]",
    "Relative Humidity [%]",
    "Wind Speed [m/s]",
    "Wind Direction [Deg]",
    "Global Horizontal Radiation [W/m2]",
    "Direct Normal Radiation [W/m2]",
    "Diffuse Horizontal Radiation [W/m2]",
)

DRY_BULB_MIN_C: Final[float] = -60.0
DRY_BULB_MAX_C: Final[float] = 55.0
RELATIVE_HUMIDITY_MIN_PCT: Final[float] = 0.0
RELATIVE_HUMIDITY_MAX_PCT: Final[float] = 100.0
WIND_SPEED_MIN_M_S: Final[float] = 0.0
WIND_SPEED_MAX_M_S: Final[float] = 60.0
WIND_DIRECTION_MIN_DEG: Final[float] = 0.0
WIND_DIRECTION_MAX_DEG: Final[float] = 360.0
GHI_MIN_W_M2: Final[float] = 0.0
GHI_MAX_W_M2: Final[float] = 1500.0
DNI_MIN_W_M2: Final[float] = 0.0
DNI_MAX_W_M2: Final[float] = 1100.0
DHI_MIN_W_M2: Final[float] = 0.0
DHI_MAX_W_M2: Final[float] = 800.0

DAYTIME_GHI_THRESHOLD_W_M2: Final[float] = 25.0
MAX_NIGHT_INTERP_GAP_SECS: Final[int] = 48 * 3600
DEFAULT_OPAQUE_SKY_COVER_TENTHS: Final[float] = 5.0

SEA_LEVEL_PRESSURE_PA: Final[float] = 101_325.0
ISA_LAPSE_COEFFICIENT: Final[float] = 2.255_77e-5
ISA_PRESSURE_EXPONENT: Final[float] = 5.255_876_1
KELVIN_OFFSET_C: Final[float] = 273.15
STEFAN_BOLTZMANN: Final[float] = 5.670_374_419e-8

LATITUDE_MIN_DEG: Final[float] = -90.0
LATITUDE_MAX_DEG: Final[float] = 90.0
LONGITUDE_MIN_DEG: Final[float] = -180.0
LONGITUDE_MAX_DEG: Final[float] = 180.0
UTC_OFFSET_MIN_H: Final[float] = -14.0
UTC_OFFSET_MAX_H: Final[float] = 14.0
ELEVATION_MIN_M: Final[float] = -500.0
ELEVATION_MAX_M: Final[float] = 9000.0
PRESSURE_MIN_PA: Final[float] = 60_000.0
PRESSURE_MAX_PA: Final[float] = 110_000.0

_EPW_FLAGS: Final[str] = "?9?9?9?9E0?9?9?9?9?9?9?9?9?9?9?9?9?9?9?9*9*9?9?9?9"
_SYNTHESIS: Final[tuple[tuple[str, str], ...]] = (
    (
        "dry_bulb_rh_wind_solar",
        "copied from the 8-column source CSV without resampling",
    ),
    (
        "dew_point",
        "August-Roche-Magnus: alpha=ln(max(RH,0.1)%/100)+17.67*T/(243.5+T), "
        "Tdp=243.5*alpha/(17.67-alpha)",
    ),
    (
        "pressure_pa",
        "ISA standard atmosphere at station elevation: "
        "101325*(1-2.25577e-5*z)^5.2558761 Pa, rounded to an integer pascal",
    ),
    (
        "opaque_sky_cover",
        "daytime GHI>=25 W/m2: 10*clamp(DHI/GHI,0,1)^2; dark runs <=48 h "
        "interpolated or held from adjacent day rows; longer or all-dark runs: "
        "5.0 tenths",
    ),
    (
        "total_sky_cover",
        "equal to the synthesized opaque sky cover",
    ),
    (
        "horizontal_infrared",
        "Clark-Allen clear-sky emissivity with Walton cloud correction at the "
        "dry-bulb temperature multiplied by sigma*T_db_K^4",
    ),
    (
        "missing_placeholders",
        "precipitable water, aerosol optical depth, snow depth, liquid "
        "precipitation depth/quantity and illuminance are zero; visibility 10 "
        "km, ceiling height 77777 m, present weather observation 9, present "
        "weather codes 999999999, days since last snowfall 88, albedo 0.2",
    ),
)


class WeatherConversionError(ValueError):
    """An input CSV or station header failed validation."""


@dataclass(frozen=True, slots=True)
class StationHeader:
    """The EPW LOCATION header facts for the weather station."""

    name: str
    state_province: str
    country: str
    source: str
    wmo: str
    latitude_deg: float
    longitude_deg: float
    utc_offset_h: float
    elevation_m: float

    def to_dict(self) -> dict[str, object]:
        return {
            "name": self.name,
            "state_province": self.state_province,
            "country": self.country,
            "source": self.source,
            "wmo": self.wmo,
            "latitude_deg": self.latitude_deg,
            "longitude_deg": self.longitude_deg,
            "utc_offset_h": self.utc_offset_h,
            "elevation_m": self.elevation_m,
        }

    def __post_init__(self) -> None:
        for label, value in (
            ("station name", self.name),
            ("state/province", self.state_province),
            ("country", self.country),
            ("source", self.source),
        ):
            if not value.strip():
                raise WeatherConversionError(f"{label} must not be empty")
            if "," in value or "\n" in value or "\r" in value:
                raise WeatherConversionError(f"{label} must not contain a comma or newline")
        if "," in self.wmo or "\n" in self.wmo or "\r" in self.wmo:
            raise WeatherConversionError("WMO number must not contain a comma or newline")
        _require_finite_in_range(
            self.latitude_deg, "station latitude", LATITUDE_MIN_DEG, LATITUDE_MAX_DEG
        )
        _require_finite_in_range(
            self.longitude_deg, "station longitude", LONGITUDE_MIN_DEG, LONGITUDE_MAX_DEG
        )
        _require_finite_in_range(
            self.utc_offset_h, "station UTC offset", UTC_OFFSET_MIN_H, UTC_OFFSET_MAX_H
        )
        _require_finite_in_range(
            self.elevation_m, "station elevation", ELEVATION_MIN_M, ELEVATION_MAX_M
        )
        _ = self.pressure_pa

    @property
    def pressure_pa(self) -> int:
        """ISA standard pressure at the station elevation, in pascals."""
        pressure = (
            SEA_LEVEL_PRESSURE_PA
            * (1.0 - ISA_LAPSE_COEFFICIENT * self.elevation_m) ** ISA_PRESSURE_EXPONENT
        )
        if not (PRESSURE_MIN_PA <= pressure <= PRESSURE_MAX_PA):
            raise WeatherConversionError(
                f"station elevation {self.elevation_m} m gives ISA pressure {pressure:.1f} Pa "
                f"outside the EPW range [{PRESSURE_MIN_PA:.0f}, {PRESSURE_MAX_PA:.0f}] Pa"
            )
        return round(pressure)


@dataclass(frozen=True, slots=True)
class WeatherConversion:
    """Provenance for one converted EPW file."""

    source_sha256: str
    output_sha256: str
    row_count: int
    start_year: int
    leap_year: bool
    station_elevation_m: float
    pressure_pa: int
    synthesis: tuple[tuple[str, str], ...]

    def to_dict(self) -> dict[str, object]:
        return {
            "source_sha256": self.source_sha256,
            "output_sha256": self.output_sha256,
            "row_count": self.row_count,
            "start_year": self.start_year,
            "leap_year": self.leap_year,
            "station_elevation_m": self.station_elevation_m,
            "pressure_pa": self.pressure_pa,
            "synthesis": {key: value for key, value in self.synthesis},
        }


@dataclass(frozen=True, slots=True)
class _WeatherRow:
    timestamp: datetime
    dry_bulb_c: float
    rel_humidity_pct: float
    wind_speed_m_s: float
    wind_dir_deg: float
    ghi_w_m2: float
    dni_w_m2: float
    dhi_w_m2: float


def _require_finite_in_range(value: float, field: str, low: float, high: float) -> None:
    if not math.isfinite(value) or not (low <= value <= high):
        raise WeatherConversionError(
            f"{field} must be finite and within [{low}, {high}], got {value!r}"
        )


def _parse_number(text: str, row: int, field: str) -> float:
    raw = text.strip()
    if not raw:
        raise WeatherConversionError(f"row {row}: {field} is empty")
    try:
        value = float(raw)
    except ValueError as error:
        raise WeatherConversionError(f"row {row}: {field} is not a number: {raw!r}") from error
    if not math.isfinite(value):
        raise WeatherConversionError(f"row {row}: {field} is not finite: {raw!r}")
    return value


def _parse_rows(csv_text: str) -> tuple[datetime, list[_WeatherRow], bool]:
    reader = csv.reader(io.StringIO(csv_text.lstrip("\ufeff")))
    try:
        header = next(reader)
    except StopIteration as error:
        raise WeatherConversionError("CSV is empty") from error
    columns = [column.strip() for column in header]
    if len(columns) != len(MEASURED_COLUMNS) or tuple(columns) != MEASURED_COLUMNS:
        raise WeatherConversionError(
            "CSV header must be exactly: " + ",".join(MEASURED_COLUMNS) + f"; got {header!r}"
        )

    rows: list[_WeatherRow] = []
    first_timestamp: datetime | None = None
    previous_timestamp: datetime | None = None
    for line_number, values in enumerate(reader, start=2):
        if not values or all(not value.strip() for value in values):
            raise WeatherConversionError(f"row {line_number}: blank row")
        if len(values) != len(MEASURED_COLUMNS):
            raise WeatherConversionError(
                f"row {line_number}: expected {len(MEASURED_COLUMNS)} columns, got {len(values)}"
            )
        stamp_text = values[0].strip()
        try:
            stamp = datetime.strptime(stamp_text, "%Y-%m-%d %H:%M:%S")
        except ValueError as error:
            raise WeatherConversionError(
                f"row {line_number}: date_time must be YYYY-MM-DD HH:MM:SS, got {stamp_text!r}"
            ) from error

        if first_timestamp is None:
            first_timestamp = stamp
            if (stamp.month, stamp.day, stamp.hour, stamp.minute, stamp.second) != (1, 1, 1, 0, 0):
                raise WeatherConversionError(
                    f"row {line_number}: first timestamp must be January 1 01:00:00, "
                    f"got {stamp_text}"
                )
        else:
            assert previous_timestamp is not None
            expected = previous_timestamp + timedelta(hours=1)
            if stamp != expected:
                raise WeatherConversionError(
                    f"row {line_number}: timestamp {stamp_text} is not one hour after "
                    f"{previous_timestamp.strftime('%Y-%m-%d %H:%M:%S')}"
                )
        previous_timestamp = stamp

        dry_bulb = _parse_number(values[1], line_number, "dry_bulb")
        _require_field_range(
            dry_bulb, line_number, "dry_bulb", DRY_BULB_MIN_C, DRY_BULB_MAX_C, " C"
        )
        rh = _parse_number(values[2], line_number, "relative_humidity")
        _require_field_range(
            rh,
            line_number,
            "relative_humidity",
            RELATIVE_HUMIDITY_MIN_PCT,
            RELATIVE_HUMIDITY_MAX_PCT,
            " %",
        )
        wind_speed = _parse_number(values[3], line_number, "wind_speed")
        _require_field_range(
            wind_speed, line_number, "wind_speed", WIND_SPEED_MIN_M_S, WIND_SPEED_MAX_M_S, " m/s"
        )
        wind_dir = _parse_number(values[4], line_number, "wind_direction")
        _require_field_range(
            wind_dir,
            line_number,
            "wind_direction",
            WIND_DIRECTION_MIN_DEG,
            WIND_DIRECTION_MAX_DEG,
            " deg",
        )
        ghi = _parse_number(values[5], line_number, "ghi")
        _require_field_range(ghi, line_number, "ghi", GHI_MIN_W_M2, GHI_MAX_W_M2, " W/m2")
        dni = _parse_number(values[6], line_number, "dni")
        _require_field_range(dni, line_number, "dni", DNI_MIN_W_M2, DNI_MAX_W_M2, " W/m2")
        dhi = _parse_number(values[7], line_number, "dhi")
        _require_field_range(dhi, line_number, "dhi", DHI_MIN_W_M2, DHI_MAX_W_M2, " W/m2")

        rows.append(
            _WeatherRow(
                timestamp=stamp,
                dry_bulb_c=dry_bulb,
                rel_humidity_pct=rh,
                wind_speed_m_s=wind_speed,
                wind_dir_deg=wind_dir,
                ghi_w_m2=ghi,
                dni_w_m2=dni,
                dhi_w_m2=dhi,
            )
        )

    if first_timestamp is None:
        raise WeatherConversionError("CSV has no data rows")
    start_year = first_timestamp.year
    leap_year = _is_leap_year(start_year)
    expected_rows = 8784 if leap_year else 8760
    if len(rows) != expected_rows:
        raise WeatherConversionError(
            f"CSV must carry {expected_rows} hourly rows for {start_year} "
            f"({'leap' if leap_year else 'standard'} year), got {len(rows)}"
        )
    return first_timestamp, rows, leap_year


def _require_field_range(
    value: float, row: int, field: str, low: float, high: float, unit: str
) -> None:
    if not (low <= value <= high):
        raise WeatherConversionError(
            f"row {row}: {field} out of range [{low}, {high}]{unit}: {value}"
        )


def _is_leap_year(year: int) -> bool:
    return year % 4 == 0 and (year % 100 != 0 or year % 400 == 0)


def _format_number(value: float) -> str:
    text = f"{value:.6f}".rstrip("0").rstrip(".")
    return "0" if text in ("", "-0") else text


def magnus_dew_point_c(dry_bulb_c: float, rh_pct: float) -> float:
    """Dew point with the August-Roche-Magnus coefficients HARES uses."""
    rh_fraction = min(max(rh_pct / 100.0, 0.001), 1.0)
    alpha = math.log(rh_fraction) + (17.67 * dry_bulb_c) / (243.5 + dry_bulb_c)
    dew_point = (243.5 * alpha) / (17.67 - alpha)
    return min(dew_point, dry_bulb_c)


def _sky_cover(rows: list[_WeatherRow]) -> list[float]:
    count = len(rows)
    is_daytime = [row.ghi_w_m2 >= DAYTIME_GHI_THRESHOLD_W_M2 for row in rows]
    cover = [0.0] * count
    for index, row in enumerate(rows):
        if is_daytime[index]:
            diffuse_fraction = min(max(row.dhi_w_m2 / row.ghi_w_m2, 0.0), 1.0)
            cover[index] = min(max(10.0 * diffuse_fraction * diffuse_fraction, 0.0), 10.0)

    start = 0
    while start < count:
        if is_daytime[start]:
            start += 1
            continue
        end = start
        while end < count and not is_daytime[end]:
            end += 1
        gap_secs = (end - start) * 3600
        before = start - 1 if start > 0 else None
        after = end if end < count else None
        if gap_secs <= MAX_NIGHT_INTERP_GAP_SECS:
            if before is not None and after is not None:
                first = cover[before]
                last = cover[after]
                span = (rows[after].timestamp - rows[before].timestamp).total_seconds()
                for index in range(start, end):
                    elapsed = (rows[index].timestamp - rows[before].timestamp).total_seconds()
                    fraction = elapsed / span
                    cover[index] = first + (last - first) * fraction
            elif before is not None:
                cover[start:end] = [cover[before]] * (end - start)
            elif after is not None:
                cover[start:end] = [cover[after]] * (end - start)
            else:
                cover[start:end] = [DEFAULT_OPAQUE_SKY_COVER_TENTHS] * (end - start)
        else:
            cover[start:end] = [DEFAULT_OPAQUE_SKY_COVER_TENTHS] * (end - start)
        start = end
    return cover


def _horizontal_infrared_w_m2(
    dry_bulb_c: float, dew_point_c: float, opaque_sky_cover: float
) -> float:
    dew_point_k = dew_point_c + KELVIN_OFFSET_C
    clear_emissivity = 0.787 + 0.764 * math.log(dew_point_k / KELVIN_OFFSET_C)
    n = min(max(opaque_sky_cover, 0.0), 10.0)
    sky_emissivity = clear_emissivity * (1.0 + 0.0224 * n - 0.0035 * n * n + 0.00028 * n * n * n)
    sky_emissivity = min(max(sky_emissivity, 0.0), 1.0)
    dry_bulb_k = dry_bulb_c + KELVIN_OFFSET_C
    return sky_emissivity * STEFAN_BOLTZMANN * dry_bulb_k**4


def _header_lines(station: StationHeader, leap_year: bool, start_year: int) -> list[str]:
    leap_flag = "Yes" if leap_year else "No"
    start_day = datetime(start_year, 1, 1)
    weekday = start_day.strftime("%A")
    location = ",".join(
        [
            "LOCATION",
            station.name,
            station.state_province,
            station.country,
            station.source,
            station.wmo,
            _format_number(station.latitude_deg),
            _format_number(station.longitude_deg),
            _format_number(station.utc_offset_h),
            _format_number(station.elevation_m),
        ]
    )
    return [
        location,
        "DESIGN CONDITIONS,0",
        "TYPICAL/EXTREME PERIODS,0",
        "GROUND TEMPERATURES,0",
        f"HOLIDAYS/DAYLIGHT SAVINGS,{leap_flag},0,0,0",
        (
            "COMMENTS 1,Reconstructed from the public ResStock-style 8-column CSV; "
            "derived fields are synthesized"
        ),
        "COMMENTS 2,Not the unreleased ResStock internal AMY EPW; see eplus_weather.py",
        f"DATA PERIODS,1,1,Data,{weekday},1/1/{start_year},12/31/{start_year}",
    ]


def render_epw(
    csv_text: str,
    station: StationHeader,
    *,
    source_sha256: str | None = None,
) -> tuple[str, WeatherConversion]:
    """Convert CSV text and a station header into complete EPW text."""
    first_timestamp, rows, leap_year = _parse_rows(csv_text)
    opaque_covers = _sky_cover(rows)
    pressure_pa = station.pressure_pa

    lines = _header_lines(station, leap_year, first_timestamp.year)
    for row, cover in zip(rows, opaque_covers, strict=True):
        stamp = row.timestamp
        if stamp.hour == 0 and stamp.minute == 0:
            end = stamp - timedelta(days=1)
            year, month, day, hour = end.year, end.month, end.day, 24
        else:
            year, month, day, hour = stamp.year, stamp.month, stamp.day, stamp.hour
        dew_point = magnus_dew_point_c(row.dry_bulb_c, row.rel_humidity_pct)
        infrared = _horizontal_infrared_w_m2(row.dry_bulb_c, dew_point, cover)
        fields = [
            str(year),
            str(month),
            str(day),
            str(hour),
            "0",
            _EPW_FLAGS,
            _format_number(row.dry_bulb_c),
            _format_number(dew_point),
            _format_number(row.rel_humidity_pct),
            str(pressure_pa),
            "0",
            "0",
            _format_number(infrared),
            _format_number(row.ghi_w_m2),
            _format_number(row.dni_w_m2),
            _format_number(row.dhi_w_m2),
            "0",
            "0",
            "0",
            "0",
            _format_number(row.wind_dir_deg),
            _format_number(row.wind_speed_m_s),
            _format_number(cover),
            _format_number(cover),
            "10",
            "77777",
            "9",
            "999999999",
            "0",
            "0",
            "0",
            "88",
            "0.2",
            "0",
            "0",
        ]
        lines.append(",".join(fields))

    epw_text = "\n".join(lines) + "\n"
    conversion = WeatherConversion(
        source_sha256=(
            hashlib.sha256(csv_text.encode("utf-8")).hexdigest()
            if source_sha256 is None
            else source_sha256
        ),
        output_sha256=hashlib.sha256(epw_text.encode("utf-8")).hexdigest(),
        row_count=len(rows),
        start_year=first_timestamp.year,
        leap_year=leap_year,
        station_elevation_m=station.elevation_m,
        pressure_pa=pressure_pa,
        synthesis=_SYNTHESIS,
    )
    return epw_text, conversion


@dataclass(frozen=True, slots=True)
class WeatherAlignment:
    """Dry-bulb/timestamp alignment between a source CSV and its EPW."""

    row_count: int
    start_timestamp: str
    end_timestamp: str
    requested_start: str
    requested_days: int
    max_abs_dry_bulb_diff_c: float

    def to_dict(self) -> dict[str, object]:
        return {
            "row_count": self.row_count,
            "start_timestamp": self.start_timestamp,
            "end_timestamp": self.end_timestamp,
            "requested_start": self.requested_start,
            "requested_days": self.requested_days,
            "max_abs_dry_bulb_diff_c": self.max_abs_dry_bulb_diff_c,
        }


def _parse_epw_rows(epw_text: str) -> list[tuple[datetime, float]]:
    lines = epw_text.splitlines()
    if len(lines) < 8:
        raise WeatherConversionError("EPW has fewer than 8 header lines")
    rows: list[tuple[datetime, float]] = []
    for line_number, line in enumerate(lines[8:], start=9):
        if not line.strip():
            continue
        fields = [field.strip() for field in line.split(",")]
        if len(fields) != 35:
            raise WeatherConversionError(
                f"EPW data line {line_number}: expected 35 fields, got {len(fields)}"
            )
        try:
            year = int(fields[0])
            month = int(fields[1])
            day = int(fields[2])
            hour = int(fields[3])
            dry_bulb = float(fields[6])
        except ValueError as error:
            raise WeatherConversionError(
                f"EPW data line {line_number}: invalid year/month/day/hour/dry-bulb"
            ) from error
        if not (1 <= month <= 12 and 1 <= day <= 31 and 1 <= hour <= 24):
            raise WeatherConversionError(
                f"EPW data line {line_number}: invalid date or hour {month}/{day} {hour}"
            )
        try:
            stamp = datetime(year, month, day) + timedelta(hours=hour)
        except ValueError as error:
            raise WeatherConversionError(
                f"EPW data line {line_number}: invalid calendar date"
            ) from error
        if not math.isfinite(dry_bulb):
            raise WeatherConversionError(f"EPW data line {line_number}: non-finite dry bulb")
        rows.append((stamp, dry_bulb))
    if not rows:
        raise WeatherConversionError("EPW has no data rows")
    return rows


def validate_epw_alignment(
    source_csv: Path,
    epw_path: Path,
    *,
    requested_start: str,
    duration_days: int,
) -> WeatherAlignment:
    """Fail-closed preflight comparing prepared EPW outdoor air to its source CSV."""
    if duration_days < 1:
        raise WeatherConversionError(
            f"weather alignment failed: duration_days must be >= 1, got {duration_days}"
        )
    try:
        raw_bytes = source_csv.read_bytes()
        csv_text = raw_bytes.decode("utf-8-sig")
    except (OSError, UnicodeDecodeError) as error:
        raise WeatherConversionError(f"cannot read weather CSV {source_csv}: {error}") from error
    first_timestamp, source_rows, _ = _parse_rows(csv_text)
    try:
        epw_text = epw_path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise WeatherConversionError(f"cannot read EPW {epw_path}: {error}") from error
    epw_rows = _parse_epw_rows(epw_text)
    if len(epw_rows) != len(source_rows):
        raise WeatherConversionError(
            f"weather alignment failed: EPW has {len(epw_rows)} rows, "
            f"source CSV has {len(source_rows)}"
        )
    max_diff = 0.0
    for index, (source_row, (epw_stamp, epw_dry_bulb)) in enumerate(
        zip(source_rows, epw_rows, strict=True)
    ):
        if epw_stamp != source_row.timestamp:
            raise WeatherConversionError(
                f"weather alignment failed at row {index + 2}: EPW timestamp "
                f"{epw_stamp:%Y-%m-%d %H:%M:%S} != source "
                f"{source_row.timestamp:%Y-%m-%d %H:%M:%S}"
            )
        difference = abs(epw_dry_bulb - source_row.dry_bulb_c)
        if difference > max_diff:
            max_diff = difference
    if max_diff > 0.05:
        raise WeatherConversionError(
            f"weather alignment failed: max outdoor dry-bulb difference {max_diff:.4f} C "
            "exceeds 0.05 C"
        )
    start = datetime.fromisoformat(requested_start).replace(tzinfo=None)
    requested_end = start + timedelta(days=duration_days)
    # Source CSV rows are end-of-interval stamps, so the first row covers the
    # interval ending one hour after the requested local start.
    if first_timestamp > start + timedelta(hours=1):
        raise WeatherConversionError(
            f"weather alignment failed: weather starts {first_timestamp.isoformat()}, "
            f"after the requested run start {requested_start}"
        )
    if source_rows[-1].timestamp < requested_end:
        raise WeatherConversionError(
            f"weather alignment failed: weather ends {source_rows[-1].timestamp.isoformat()}, "
            f"requested run ends {requested_end.isoformat()}"
        )
    return WeatherAlignment(
        row_count=len(source_rows),
        start_timestamp=first_timestamp.strftime("%Y-%m-%d %H:%M:%S"),
        end_timestamp=source_rows[-1].timestamp.strftime("%Y-%m-%d %H:%M:%S"),
        requested_start=requested_start,
        requested_days=duration_days,
        max_abs_dry_bulb_diff_c=max_diff,
    )


def convert_resstock_csv_to_epw(
    source_csv: Path, station: StationHeader, output_epw: Path
) -> WeatherConversion:
    """Read *source_csv*, validate it, and write the reconstructed EPW."""
    try:
        raw_bytes = source_csv.read_bytes()
        csv_text = raw_bytes.decode("utf-8-sig")
    except (OSError, UnicodeDecodeError) as error:
        raise WeatherConversionError(f"cannot read weather CSV {source_csv}: {error}") from error
    epw_text, conversion = render_epw(
        csv_text,
        station,
        source_sha256=hashlib.sha256(raw_bytes).hexdigest(),
    )
    try:
        output_epw.parent.mkdir(parents=True, exist_ok=True)
        output_epw.write_text(epw_text, encoding="utf-8")
    except OSError as error:
        raise WeatherConversionError(f"cannot write EPW {output_epw}: {error}") from error
    return conversion
