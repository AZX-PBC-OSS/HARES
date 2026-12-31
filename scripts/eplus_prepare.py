#!/usr/bin/env python3
"""Fixture preparation: normalize inputs, rebuild weather and stage the IDF."""

from __future__ import annotations

import csv
import json
import math
import os
import re
import shutil
import xml.etree.ElementTree as ET
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime, timedelta
from pathlib import Path
from typing import Final

from eplus_manifest import FixtureSpec, require_fixture_files, sha256_file, sha256_text
from eplus_outputs import SQLITE_REQUEST, output_mode_spec
from eplus_process import discover_tool, run_measured_process, stderr_tail, thread_environment
from eplus_record import write_json_atomic
from eplus_weather import (
    convert_resstock_csv_to_epw,
    validate_epw_alignment,
)

__all__ = [
    "DEFAULT_PREPARE_TIMEOUT_S",
    "HarnessError",
    "PreparedFixture",
    "idf_facts",
    "load_prepared",
    "prepare_fixture",
]

DEFAULT_PREPARE_TIMEOUT_S: Final[float] = 3_600.0
PREPARED_SCHEMA_VERSION: Final[int] = 3
_RUN_LOG_TAIL_CHARS: Final[int] = 1_000

# OpenStudio-HPXML v1.9.1 SchedulesFile::Columns (HPXMLtoOpenStudio/resources/schedules.rb).
_V191_SCHEDULE_COLUMNS: Final[frozenset[str]] = frozenset(
    {
        "occupants",
        "lighting_interior",
        "lighting_exterior",
        "lighting_garage",
        "lighting_exterior_holiday",
        "cooking_range",
        "refrigerator",
        "extra_refrigerator",
        "freezer",
        "dishwasher",
        "clothes_washer",
        "clothes_dryer",
        "ceiling_fan",
        "plug_loads_other",
        "plug_loads_tv",
        "plug_loads_vehicle",
        "plug_loads_well_pump",
        "fuel_loads_grill",
        "fuel_loads_lighting",
        "fuel_loads_fireplace",
        "pool_pump",
        "pool_heater",
        "permanent_spa_pump",
        "permanent_spa_heater",
        "hot_water_dishwasher",
        "hot_water_clothes_washer",
        "hot_water_fixtures",
        "hot_water_recirculation_pump",
        "general_water_use",
        "sleeping",
        "heating_setpoint",
        "cooling_setpoint",
        "water_heater_setpoint",
        "water_heater_operating_mode",
        "battery",
        "battery_charging",
        "battery_discharging",
        "space_heating",
        "space_cooling",
        "hvac_maximum_power_ratio",
        "water_heater",
        "dehumidifier",
        "kitchen_fan",
        "bath_fan",
        "house_fan",
        "whole_house_fan",
    }
)
_DETAILED_SETPOINT_COLUMNS: Final[frozenset[str]] = frozenset(
    {"heating_setpoint", "cooling_setpoint", "water_heater_setpoint"}
)
_UNAVAILABLE_PERIOD_COLUMNS: Final[tuple[str, ...]] = (
    "Vacancy",
    "Power Outage",
    "No Space Heating",
    "No Space Cooling",
)
_SCHEDULE_NUMERIC_REL_TOL: Final[float] = 1e-9

_TRANSLATE_ONLY_DRIVER: Final[str] = '''hpxml_dir = ARGV[0]
hpxml_path = ARGV[1]
run_dir = ARGV[2]

require File.join(hpxml_dir, 'HPXMLtoOpenStudio', 'resources', 'constants.rb')
require File.join(hpxml_dir, 'HPXMLtoOpenStudio', 'resources', 'meta_measure.rb')

measures = { 'HPXMLtoOpenStudio' => [{
  'hpxml_path' => hpxml_path,
  'output_dir' => run_dir,
  'debug' => true
}] }
results = run_hpxml_workflow(run_dir, measures, hpxml_dir, debug: true,
                             ep_input_format: 'idf', skip_simulation: true)
raise 'OpenStudio-HPXML translation failed' unless results[:success]
'''

_IDF_VERSION_RE: Final[re.Pattern[str]] = re.compile(r"(?m)^\s*Version\s*,\s*([^;,\n]+?)\s*;")
_IDF_TIMESTEP_RE: Final[re.Pattern[str]] = re.compile(r"(?m)^\s*Timestep\s*,\s*([^;,\n]+?)\s*;")
_TOOL_VERSION_TIMEOUT_S: Final[float] = 30.0


class HarnessError(RuntimeError):
    """A harness command could not complete its declared work."""


@dataclass(frozen=True, slots=True)
class PreparedFixture:
    """Validated paths and provenance of a prepared fixture directory."""

    fixture_id: str
    mode: str
    hpxml: Path
    schedule: Path
    weather: Path
    weather_source: Path
    idf: Path
    hashes: Mapping[str, str]
    settings: Mapping[str, object]


def _local_name(tag: str) -> str:
    return tag.rsplit("}", 1)[-1]


@dataclass(frozen=True, slots=True)
class _ScheduleCsv:
    header: tuple[str, ...]
    rows: tuple[tuple[str, ...], ...]


@dataclass(frozen=True, slots=True)
class _UnavailablePeriod:
    column: str
    begin_month: int
    begin_day: int
    begin_hour: int
    end_month: int
    end_day: int
    end_hour: int
    begin_ordinal: int
    end_ordinal: int


def _read_schedule_csv(path: Path, *, what: str) -> _ScheduleCsv:
    try:
        with path.open("r", encoding="utf-8-sig", newline="") as handle:
            rows = [tuple(row) for row in csv.reader(handle)]
    except (OSError, UnicodeDecodeError, csv.Error) as error:
        raise HarnessError(f"cannot read {what} {path}: {error}") from error
    if not rows or not rows[0] or any(not name for name in rows[0]):
        raise HarnessError(f"{what} {path} has no valid header row")
    header = rows[0]
    if len(set(header)) != len(header):
        raise HarnessError(f"{what} {path} has duplicate column headers")
    data_rows = rows[1:]
    if not data_rows:
        raise HarnessError(f"{what} {path} has no data rows")
    for row_index, row in enumerate(data_rows, start=2):
        if len(row) != len(header):
            raise HarnessError(
                f"{what} {path} row {row_index} has {len(row)} columns, expected {len(header)}"
            )
    return _ScheduleCsv(header=header, rows=tuple(data_rows))


def _schedule_csv_shape(path: Path, *, rows_to_skip: int) -> tuple[int, int]:
    """Return the data width and row count after applying the IDF's row skipping."""
    try:
        with path.open("r", encoding="utf-8-sig", newline="") as handle:
            reader = csv.reader(handle)
            header: list[str] | None = None
            for _ in range(rows_to_skip):
                skipped = next(reader, None)
                if skipped is None:
                    break
                if rows_to_skip == 1:
                    header = skipped
            if rows_to_skip == 1:
                if header is None or not header or any(not name for name in header):
                    raise HarnessError(f"schedule {path} has no valid header row")
                if len(set(header)) != len(header):
                    raise HarnessError(f"schedule {path} has duplicate column headers")
            expected_width = None if header is None else len(header)
            data_rows = 0
            for row_index, row in enumerate(reader, start=rows_to_skip + 1):
                if expected_width is None:
                    if not row:
                        raise HarnessError(f"schedule {path} row {row_index} is empty")
                    expected_width = len(row)
                if len(row) != expected_width:
                    raise HarnessError(
                        f"schedule {path} row {row_index} has {len(row)} columns, "
                        f"expected {expected_width}"
                    )
                data_rows += 1
    except (OSError, UnicodeDecodeError, csv.Error) as error:
        raise HarnessError(f"cannot read schedule {path}: {error}") from error
    return expected_width or 0, data_rows


def _parse_schedule_number(raw: str, *, where: str) -> float:
    try:
        value = float(raw.strip())
    except ValueError as error:
        raise HarnessError(f"{where} is not numeric: {raw!r}") from error
    if not math.isfinite(value):
        raise HarnessError(f"{where} is not finite: {raw!r}")
    return value


def _parse_flag_value(raw: str, *, where: str) -> bool:
    value = _parse_schedule_number(raw, where=where)
    if value == 0.0:
        return False
    if value == 1.0:
        return True
    raise HarnessError(f"{where} must be 0 or 1, got {raw!r}")


def _period_int(
    fields: Mapping[str, str],
    name: str,
    *,
    period_index: int,
    hpxml_path: Path,
    default: int | None = None,
) -> int:
    raw = fields.get(name, "")
    if not raw:
        if default is not None:
            return default
        raise HarnessError(
            f"HPXML {hpxml_path} unavailable period {period_index} is missing <{name}>"
        )
    try:
        return int(raw)
    except ValueError as error:
        raise HarnessError(
            f"HPXML {hpxml_path} unavailable period {period_index} <{name}> is not an "
            f"integer: {raw!r}"
        ) from error


def _parse_unavailable_periods(
    hpxml_path: Path,
    *,
    calendar_year: int,
) -> list[_UnavailablePeriod]:
    try:
        root = ET.parse(hpxml_path).getroot()
    except (OSError, ET.ParseError) as error:
        raise HarnessError(f"cannot parse HPXML {hpxml_path}: {error}") from error
    periods_node = next(
        (element for element in root.iter() if _local_name(element.tag) == "UnavailablePeriods"),
        None,
    )
    if periods_node is None:
        return []
    periods: list[_UnavailablePeriod] = []
    nodes = [
        child for child in periods_node if _local_name(child.tag) == "UnavailablePeriod"
    ]
    for index, node in enumerate(nodes, start=1):
        fields = {
            _local_name(child.tag): (child.text or "").strip()
            for child in node
        }
        column = fields.get("ColumnName", "")
        if column not in _UNAVAILABLE_PERIOD_COLUMNS:
            raise HarnessError(
                f"HPXML {hpxml_path} unavailable period {index} has unsupported "
                f"ColumnName {column!r}; expected one of "
                f"{', '.join(_UNAVAILABLE_PERIOD_COLUMNS)}"
            )
        begin_month = _period_int(
            fields, "BeginMonth", period_index=index, hpxml_path=hpxml_path
        )
        begin_day = _period_int(
            fields, "BeginDayOfMonth", period_index=index, hpxml_path=hpxml_path
        )
        end_month = _period_int(fields, "EndMonth", period_index=index, hpxml_path=hpxml_path)
        end_day = _period_int(
            fields, "EndDayOfMonth", period_index=index, hpxml_path=hpxml_path
        )
        begin_hour = _period_int(
            fields,
            "BeginHourOfDay",
            period_index=index,
            hpxml_path=hpxml_path,
            default=0,
        )
        end_hour = _period_int(
            fields,
            "EndHourOfDay",
            period_index=index,
            hpxml_path=hpxml_path,
            default=24,
        )
        if not 0 <= begin_hour <= 23:
            raise HarnessError(
                f"HPXML {hpxml_path} unavailable period {index} BeginHourOfDay "
                f"must be in 0..23, got {begin_hour}"
            )
        if not 1 <= end_hour <= 24:
            raise HarnessError(
                f"HPXML {hpxml_path} unavailable period {index} EndHourOfDay "
                f"must be in 1..24, got {end_hour}"
            )
        try:
            begin_date = datetime(calendar_year, begin_month, begin_day)
            end_date = datetime(calendar_year, end_month, end_day)
        except ValueError as error:
            raise HarnessError(
                f"HPXML {hpxml_path} unavailable period {index} has an invalid "
                f"{calendar_year} calendar date: {error}"
            ) from error
        periods.append(
            _UnavailablePeriod(
                column=column,
                begin_month=begin_month,
                begin_day=begin_day,
                begin_hour=begin_hour,
                end_month=end_month,
                end_day=end_day,
                end_hour=end_hour,
                begin_ordinal=begin_date.timetuple().tm_yday,
                end_ordinal=end_date.timetuple().tm_yday,
            )
        )
    return periods


def _period_contains(period: _UnavailablePeriod, day_ordinal: int, hour: int) -> bool:
    after_begin = day_ordinal > period.begin_ordinal or (
        day_ordinal == period.begin_ordinal and hour >= period.begin_hour
    )
    before_end = day_ordinal < period.end_ordinal or (
        day_ordinal == period.end_ordinal and hour < period.end_hour
    )
    if period.end_ordinal < period.begin_ordinal:
        return after_begin or before_end
    return after_begin and before_end


def _describe_periods(periods: Sequence[_UnavailablePeriod]) -> str:
    if not periods:
        return "none"
    return "; ".join(
        f"{period.column} {period.begin_month}/{period.begin_day} {period.begin_hour}h "
        f"to {period.end_month}/{period.end_day} {period.end_hour}h"
        for period in periods
    )


def _annual_schedule_dimensions(
    fixture: FixtureSpec,
) -> tuple[int, int, int, int]:
    calendar_year = datetime.fromisoformat(fixture.start_time).year
    time_res_s = fixture.time_res_s
    if time_res_s <= 0 or 3600 % time_res_s != 0:
        raise HarnessError(
            f"fixture {fixture.id} time_res_s={time_res_s} is not a whole "
            "positive divisor of an hour"
        )
    steps_per_hour = 3600 // time_res_s
    steps_per_day = 24 * steps_per_hour
    days_in_year = (datetime(calendar_year + 1, 1, 1) - datetime(calendar_year, 1, 1)).days
    expected_rows = days_in_year * steps_per_day
    return calendar_year, expected_rows, steps_per_day, steps_per_hour


def _verify_unavailable_period_flags(
    schedule: _ScheduleCsv,
    indicator_columns: Sequence[str],
    normalized_hpxml: Path,
    fixture: FixtureSpec,
    schedule_path: Path,
) -> None:
    calendar_year, _, steps_per_day, steps_per_hour = _annual_schedule_dimensions(fixture)
    periods = _parse_unavailable_periods(normalized_hpxml, calendar_year=calendar_year)
    header_indices = {name: index for index, name in enumerate(schedule.header)}
    for column in indicator_columns:
        column_index = header_indices[column]
        column_periods = [period for period in periods if period.column == column]
        for row_index, row in enumerate(schedule.rows):
            raw = row[column_index]
            where = f"schedule {schedule_path} column {column!r} row {row_index}"
            flagged = _parse_flag_value(raw, where=where)
            day_ordinal = row_index // steps_per_day + 1
            hour = (row_index % steps_per_day) // steps_per_hour
            expected = any(
                _period_contains(period, day_ordinal, hour) for period in column_periods
            )
            if flagged != expected:
                raise HarnessError(
                    f"{where}: flag is {int(flagged)} where HPXML <UnavailablePeriods> "
                    f"give {int(expected)}; the periods are {_describe_periods(periods)}"
                )


def _stage_matched_schedule(
    source: Path,
    normalized_hpxml: Path,
    destination: Path,
    fixture: FixtureSpec,
) -> None:
    schedule = _read_schedule_csv(source, what="manifest schedule")
    for column in schedule.header:
        if column in _DETAILED_SETPOINT_COLUMNS:
            raise HarnessError(
                f"manifest schedule {source} carries detailed setpoint column {column!r}; "
                "OpenStudio-HPXML converts setpoints from Fahrenheit to Celsius in its "
                "processed schedule while HARES also converts them at parse time, so a "
                "single schedule shared by both engines would double-convert them"
            )
        if column in _UNAVAILABLE_PERIOD_COLUMNS:
            continue
        if column not in _V191_SCHEDULE_COLUMNS:
            raise HarnessError(
                f"manifest schedule {source} column {column!r} is not an "
                "OpenStudio-HPXML v1.9.1 schedule column"
            )
    calendar_year, expected_rows, _, _ = _annual_schedule_dimensions(fixture)
    if len(schedule.rows) != expected_rows:
        raise HarnessError(
            f"schedule {source} has {len(schedule.rows)} data rows, expected "
            f"{expected_rows} annual {fixture.time_res_s} s steps for {calendar_year}"
        )
    indicator_columns = [
        column for column in schedule.header if column in _UNAVAILABLE_PERIOD_COLUMNS
    ]
    if indicator_columns:
        _verify_unavailable_period_flags(
            schedule,
            indicator_columns,
            normalized_hpxml,
            fixture,
            source,
        )
    retained = [
        column for column in schedule.header if column not in _UNAVAILABLE_PERIOD_COLUMNS
    ]
    if not retained:
        raise HarnessError(
            f"manifest schedule {source} has no load columns after removing "
            "unavailable-period indicator columns"
        )
    retained_indices = [schedule.header.index(column) for column in retained]
    try:
        with destination.open("w", encoding="utf-8", newline="") as handle:
            writer = csv.writer(handle, lineterminator="\n")
            writer.writerow(retained)
            for row in schedule.rows:
                writer.writerow([row[index] for index in retained_indices])
    except OSError as error:
        raise HarnessError(f"cannot write staged schedule {destination}: {error}") from error


def _validate_processed_schedule(
    staged_path: Path,
    processed_path: Path,
) -> None:
    staged = _read_schedule_csv(staged_path, what="staged schedule")
    processed = _read_schedule_csv(processed_path, what="OpenStudio-HPXML processed schedule")
    for column in processed.header:
        if column in _DETAILED_SETPOINT_COLUMNS:
            raise HarnessError(
                f"OpenStudio-HPXML processed schedule {processed_path} contains detailed "
                f"setpoint column {column!r}; the single-schedule matched_hpxml contract "
                "cannot safely feed generator-converted setpoints to HARES"
            )
        if column not in _V191_SCHEDULE_COLUMNS and column not in _UNAVAILABLE_PERIOD_COLUMNS:
            raise HarnessError(
                f"OpenStudio-HPXML processed schedule {processed_path} contains unknown "
                f"column {column!r}"
            )
    if len(processed.rows) != len(staged.rows):
        raise HarnessError(
            f"OpenStudio-HPXML processed schedule {processed_path} has "
            f"{len(processed.rows)} data rows, expected {len(staged.rows)} from "
            f"{staged_path}"
        )
    processed_indices = {name: index for index, name in enumerate(processed.header)}
    column_pairs: list[tuple[str, int, int]] = []
    for column_index, column in enumerate(staged.header):
        processed_index = processed_indices.get(column)
        if processed_index is None:
            raise HarnessError(
                f"OpenStudio-HPXML processed schedule {processed_path} is missing staged "
                f"column {column!r}; the single-schedule matched_hpxml contract cannot "
                "safely feed generator-modified load columns to HARES without a separate "
                "two-schedule design"
            )
        column_pairs.append((column, column_index, processed_index))
    for row_index, staged_row in enumerate(staged.rows):
        processed_row = processed.rows[row_index]
        for column, column_index, processed_index in column_pairs:
            where_staged = f"staged schedule {staged_path} column {column!r} row {row_index}"
            where_processed = (
                f"OpenStudio-HPXML processed schedule {processed_path} column "
                f"{column!r} row {row_index}"
            )
            staged_value = _parse_schedule_number(staged_row[column_index], where=where_staged)
            processed_value = _parse_schedule_number(
                processed_row[processed_index], where=where_processed
            )
            if not math.isclose(
                staged_value,
                processed_value,
                rel_tol=_SCHEDULE_NUMERIC_REL_TOL,
            ):
                raise HarnessError(
                    f"{where_processed}: OpenStudio-HPXML changed staged value "
                    f"{staged_row[column_index]!r} to {processed_row[processed_index]!r}; "
                    "the single-schedule matched_hpxml contract cannot safely feed "
                    "generator-modified load columns (for example zeroing rows during an "
                    "active unavailable period) to HARES, whose design levels are sized "
                    "from pre-period columns, without a separate two-schedule design"
                )


def _require_generated_file(
    run_dir: Path,
    name: str,
    diagnostics: str,
) -> Path:
    candidate = run_dir / name
    if not candidate.is_file():
        raise HarnessError(
            f"OpenStudio-HPXML generation did not produce {candidate}{diagnostics}"
        )
    resolved = candidate.resolve()
    if not resolved.is_relative_to(run_dir.resolve()):
        raise HarnessError(
            f"OpenStudio-HPXML generation produced {name} resolving outside run "
            f"directory {run_dir}: {resolved}{diagnostics}"
        )
    return resolved


def _namespace_tag(parent: ET.Element, name: str) -> str:
    if parent.tag.startswith("{"):
        namespace = parent.tag[1:].split("}", 1)[0]
        return f"{{{namespace}}}{name}"
    return name


def _set_child_text(parent: ET.Element, name: str, text: str) -> None:
    for child in parent:
        if _local_name(child.tag) == name:
            child.text = text
            return
    ET.SubElement(parent, _namespace_tag(parent, name)).text = text


def _find_one(root: ET.Element, name: str, what: str) -> ET.Element:
    for element in root.iter():
        if _local_name(element.tag) == name:
            return element
    raise HarnessError(f"HPXML is missing the {what} element <{name}>")


def _set_or_add_extension_path(
    root: ET.Element,
    element_name: str,
    parent_name: str,
    text: str,
    what: str,
) -> None:
    parent = _find_one(root, parent_name, what)
    extension = next(
        (child for child in parent if _local_name(child.tag) == "extension"),
        None,
    )
    if extension is None:
        extension = ET.SubElement(parent, _namespace_tag(parent, "extension"))
    _set_child_text(extension, element_name, text)


def _normalize_hpxml(
    source: Path,
    destination: Path,
    *,
    schedule_filename: str,
    weather_filename: str,
    start_time: str,
    duration_days: int,
    time_res_s: int,
    disable_dst: bool = False,
) -> None:
    if time_res_s % 60 != 0:
        raise HarnessError(f"time_res_s must be a whole number of minutes, got {time_res_s}")
    try:
        tree = ET.parse(source)
    except (OSError, ET.ParseError) as error:
        raise HarnessError(f"cannot parse HPXML {source}: {error}") from error
    root = tree.getroot()
    if root.tag.startswith("{"):
        namespace = root.tag[1:].split("}", 1)[0]
        ET.register_namespace("", namespace)
    simulation_control = _find_one(root, "SimulationControl", "simulation-control")
    start = datetime.fromisoformat(start_time)
    end = start + timedelta(days=duration_days - 1)
    _set_child_text(simulation_control, "Timestep", str(time_res_s // 60))
    _set_child_text(simulation_control, "BeginMonth", str(start.month))
    _set_child_text(simulation_control, "BeginDayOfMonth", str(start.day))
    _set_child_text(simulation_control, "EndMonth", str(end.month))
    _set_child_text(simulation_control, "EndDayOfMonth", str(end.day))
    _set_child_text(simulation_control, "CalendarYear", str(start.year))
    if disable_dst:
        for element in root.iter():
            if _local_name(element.tag) == "DSTObserved":
                element.text = "false"

    _set_or_add_extension_path(
        root,
        "SchedulesFilePath",
        "BuildingSummary",
        schedule_filename,
        "schedule path",
    )
    _set_or_add_extension_path(
        root,
        "EPWFilePath",
        "WeatherStation",
        weather_filename,
        "EPW path",
    )
    try:
        destination.parent.mkdir(parents=True, exist_ok=True)
        tree.write(destination, encoding="utf-8", xml_declaration=True)
    except OSError as error:
        raise HarnessError(f"cannot write normalized HPXML {destination}: {error}") from error


def _idf_objects(idf_text: str) -> list[list[str]]:
    without_comments = "\n".join(line.split("!", 1)[0] for line in idf_text.splitlines())
    objects: list[list[str]] = []
    for chunk in without_comments.split(";"):
        if not chunk.strip():
            continue
        objects.append([field.strip() for field in chunk.split(",")])
    return objects


def _idf_has_output_request(idf_text: str, request: str) -> bool:
    request_object = _idf_objects(request)[0]
    object_type = request_object[0].lower()
    for candidate in _idf_objects(idf_text):
        if not candidate or candidate[0].lower() != object_type:
            continue
        if len(candidate) < 2 or len(request_object) < 2:
            continue
        if candidate[1].lower() != request_object[1].lower():
            continue
        if object_type == "output:sqlite":
            return True
        if object_type == "output:meter":
            if (
                len(candidate) >= 3
                and len(request_object) >= 3
                and candidate[2].lower() == request_object[2].lower()
            ):
                return True
        elif (
            len(candidate) >= 4
            and len(request_object) >= 4
            and candidate[2].lower() == request_object[2].lower()
            and candidate[3].lower() == request_object[3].lower()
        ):
            return True
    return False


def _idf_without_comments(idf_text: str) -> str:
    """Mask comments without moving any object offsets."""
    characters = list(idf_text)
    in_comment = False
    for index, character in enumerate(characters):
        if in_comment:
            if character in "\r\n":
                in_comment = False
            else:
                characters[index] = " "
        elif character == "!":
            characters[index] = " "
            in_comment = True
    return "".join(characters)


def _set_idf_object_fields(
    idf_text: str,
    object_name: str,
    replacements: Mapping[int, str],
) -> str:
    """Replace fields in one required IDF object, preserving all other objects."""
    code = _idf_without_comments(idf_text)
    matches = list(
        re.finditer(
            rf"(?im)^[ \t]*{re.escape(object_name)}[ \t]*,",
            code,
        )
    )
    if len(matches) != 1:
        raise HarnessError(
            f"benchmark IDF must contain exactly one {object_name} object; found {len(matches)}"
        )
    match = matches[0]
    end = code.find(";", match.end())
    if end < 0:
        raise HarnessError(f"benchmark IDF has an unterminated {object_name} object")
    fields = [field.strip() for field in code[match.start() : end].split(",")]
    highest_index = max(replacements)
    if len(fields) <= highest_index:
        fields.extend([""] * (highest_index + 1 - len(fields)))
    for index, value in replacements.items():
        fields[index] = value
    rendered = object_name + ",\n" + ",\n".join(f"  {field}" for field in fields[1:]) + ";"
    return idf_text[: match.start()] + rendered + idf_text[end + 1 :]


def _idf_without_objects(idf_text: str, object_type: str) -> str:
    """Remove every object of one IDF type, preserving all other objects."""
    code = _idf_without_comments(idf_text)
    matches = list(re.finditer(rf"(?im)^[ \t]*{re.escape(object_type)}[ \t]*,", code))
    for match in reversed(matches):
        end = code.find(";", match.end())
        if end < 0:
            raise HarnessError(f"benchmark IDF has an unterminated {object_type} object")
        idf_text = idf_text[: match.start()] + idf_text[end + 1 :]
    return idf_text


def _idf_with_benchmark_controls(idf_text: str, fixture: FixtureSpec) -> str:
    start = datetime.fromisoformat(fixture.start_time)
    end = start + timedelta(days=fixture.duration_days - 1)
    cleaned = _idf_without_objects(idf_text, "RunPeriodControl:DaylightSavingTime")
    updated = _set_idf_object_fields(
        cleaned,
        "Building",
        {
            4: str(fixture.warmup.loads_tolerance),
            5: str(fixture.warmup.temperature_tolerance_c),
            7: str(fixture.warmup.max_days),
            8: str(fixture.warmup.min_days),
        },
    )
    return _set_idf_object_fields(
        updated,
        "RunPeriod",
        {
            2: str(start.month),
            3: str(start.day),
            4: str(start.year),
            5: str(end.month),
            6: str(end.day),
            7: str(end.year),
            8: start.strftime("%A"),
            10: "No",
            14: "Yes" if fixture.weather_year == "actual" else "No",
        },
    )


def _idf_with_output_requests(idf_text: str, output_mode: str) -> str:
    spec = output_mode_spec(output_mode)
    if not spec.sqlite:
        return idf_text
    suffix_parts: list[str] = []
    if not any(obj and obj[0].lower() == "output:sqlite" for obj in _idf_objects(idf_text)):
        suffix_parts.append(SQLITE_REQUEST)
    elif not _idf_has_output_request(idf_text, SQLITE_REQUEST):
        idf_text = _set_idf_object_fields(idf_text, "Output:SQLite", {1: "SimpleAndTabular"})
    for request in spec.energyplus_requests:
        if not _idf_has_output_request(idf_text, request):
            suffix_parts.append(request)
    if not suffix_parts:
        return idf_text
    padding = "" if idf_text.endswith("\n") else "\n"
    return idf_text + padding + "\n" + "\n".join(suffix_parts)


def idf_facts(idf_text: str, idf_path: Path) -> tuple[str, int]:
    version_match = _IDF_VERSION_RE.search(idf_text)
    timestep_match = _IDF_TIMESTEP_RE.search(idf_text)
    if version_match is None:
        raise HarnessError(f"IDF {idf_path} has no Version object")
    if timestep_match is None:
        raise HarnessError(f"IDF {idf_path} has no Timestep object")
    try:
        timestep = int(timestep_match.group(1))
    except ValueError as error:
        raise HarnessError(
            f"IDF {idf_path} has a non-integer Timestep value: {timestep_match.group(1)!r}"
        ) from error
    return version_match.group(1), timestep


def _idf_field(fields: list[str], index: int) -> str:
    return fields[index].strip() if index < len(fields) else ""


def _idf_objects_of_type(idf_text: str, object_type: str) -> list[list[str]]:
    expected = object_type.lower()
    return [
        fields
        for fields in _idf_objects(idf_text)
        if fields and fields[0].strip().lower() == expected
    ]


def _require_int_field(fields: list[str], index: int, idf_path: Path, what: str) -> int:
    raw = _idf_field(fields, index)
    if not raw:
        raise HarnessError(f"IDF {idf_path} {what} field is blank")
    try:
        return int(raw)
    except ValueError as error:
        raise HarnessError(f"IDF {idf_path} {what} is not an integer: {raw!r}") from error


def _validate_run_period(
    idf_text: str,
    idf_path: Path,
    fixture: FixtureSpec,
    *,
    require_controls: bool,
) -> None:
    periods = _idf_objects_of_type(idf_text, "RunPeriod")
    if len(periods) != 1:
        raise HarnessError(
            f"IDF {idf_path} must contain exactly one RunPeriod object; found {len(periods)}"
        )
    fields = periods[0]
    begin_month = _require_int_field(fields, 2, idf_path, "RunPeriod begin month")
    begin_day = _require_int_field(fields, 3, idf_path, "RunPeriod begin day")
    begin_year = _require_int_field(fields, 4, idf_path, "RunPeriod begin year")
    end_month = _require_int_field(fields, 5, idf_path, "RunPeriod end month")
    end_day = _require_int_field(fields, 6, idf_path, "RunPeriod end day")
    end_year = _require_int_field(fields, 7, idf_path, "RunPeriod end year")
    start = datetime.fromisoformat(fixture.start_time)
    expected_end = start + timedelta(days=fixture.duration_days - 1)
    actual_start = (begin_year, begin_month, begin_day)
    expected_start = (start.year, start.month, start.day)
    actual_end = (end_year, end_month, end_day)
    expected_end_tuple = (expected_end.year, expected_end.month, expected_end.day)
    if actual_start != expected_start or actual_end != expected_end_tuple:
        raise HarnessError(
            f"IDF {idf_path} RunPeriod is {begin_year:04d}-{begin_month:02d}-{begin_day:02d}"
            f"..{end_year:04d}-{end_month:02d}-{end_day:02d}, expected "
            f"{expected_start[0]:04d}-{expected_start[1]:02d}-{expected_start[2]:02d}"
            f"..{expected_end_tuple[0]:04d}-{expected_end_tuple[1]:02d}-"
            f"{expected_end_tuple[2]:02d}"
        )
    day_of_week = _idf_field(fields, 8)
    expected_day = start.strftime("%A")
    if day_of_week and day_of_week.lower() != expected_day.lower():
        raise HarnessError(
            f"IDF {idf_path} RunPeriod start weekday is {day_of_week!r}, expected {expected_day!r}"
        )
    if require_controls:
        daylight_saving = _idf_field(fields, 10) or "No"
        if daylight_saving.lower() != "no":
            raise HarnessError(
                f"IDF {idf_path} RunPeriod uses the weather-file daylight-saving period; "
                "matched benchmark runs require local standard time"
            )
        if _idf_objects_of_type(idf_text, "RunPeriodControl:DaylightSavingTime"):
            raise HarnessError(
                f"IDF {idf_path} retains a RunPeriodControl:DaylightSavingTime object; "
                "matched benchmark runs require local standard time"
            )
        actual_flag = _idf_field(fields, 14) or "No"
        expected_flag = "Yes" if fixture.weather_year == "actual" else "No"
        if actual_flag.lower() != expected_flag.lower():
            raise HarnessError(
                f"IDF {idf_path} RunPeriod Treat Weather as Actual is {actual_flag!r}, "
                f"expected {expected_flag!r}"
            )
        buildings = _idf_objects_of_type(idf_text, "Building")
        if len(buildings) != 1:
            raise HarnessError(
                f"IDF {idf_path} must contain exactly one Building object; found {len(buildings)}"
            )
        building = buildings[0]
        expected_building = {
            4: str(fixture.warmup.loads_tolerance),
            5: str(fixture.warmup.temperature_tolerance_c),
            7: str(fixture.warmup.max_days),
            8: str(fixture.warmup.min_days),
        }
        for index, expected_value in expected_building.items():
            actual = _idf_field(building, index)
            if actual != expected_value:
                raise HarnessError(
                    f"IDF {idf_path} Building warm-up field {index + 1} is {actual!r}, "
                    f"expected {expected_value!r}"
                )


def _validate_schedule_references(
    idf_text: str,
    idf_path: Path,
    *,
    work_dir: Path,
    schedule_path: Path,
    fixture: FixtureSpec,
) -> None:
    work_root = work_dir.resolve()
    expected_schedule = schedule_path.resolve()
    if not expected_schedule.is_relative_to(work_root):
        raise HarnessError(
            f"prepared schedule {schedule_path} resolves outside prepared directory "
            f"{work_root}: {expected_schedule}"
        )
    if not expected_schedule.is_file():
        raise HarnessError(f"prepared schedule is missing: {expected_schedule}")
    references = _idf_objects_of_type(idf_text, "Schedule:File")
    if not references:
        raise HarnessError(
            f"IDF {idf_path} must consume the prepared schedule through at least one "
            "Schedule:File object"
        )
    schedule_shapes: dict[int, tuple[int, int]] = {}
    expected_minutes = fixture.time_res_s // 60
    for fields in references:
        filename = _idf_field(fields, 3)
        if not filename:
            raise HarnessError(f"IDF {idf_path} has a Schedule:File object with no file name")
        candidate_path = Path(filename)
        candidate = (
            candidate_path.resolve()
            if candidate_path.is_absolute()
            else (idf_path.parent / candidate_path).resolve()
        )
        if not candidate.is_relative_to(work_root):
            raise HarnessError(
                f"IDF {idf_path} Schedule:File reference {filename!r} resolves outside "
                f"prepared directory {work_root}: {candidate}"
            )
        if candidate != expected_schedule:
            raise HarnessError(
                f"IDF {idf_path} Schedule:File reference {filename!r} does not point to "
                f"prepared schedule {expected_schedule}"
            )
        if not candidate.is_file():
            raise HarnessError(f"IDF {idf_path} Schedule:File reference is missing: {candidate}")
        minutes_raw = _idf_field(fields, 9) or "60"
        try:
            minutes = int(minutes_raw)
        except ValueError as error:
            raise HarnessError(
                f"IDF {idf_path} Schedule:File minutes per item is not an integer: "
                f"{minutes_raw!r}"
            ) from error
        if minutes != expected_minutes:
            raise HarnessError(
                f"IDF {idf_path} Schedule:File minutes per item is {minutes}, "
                f"expected {expected_minutes} for time_res_s={fixture.time_res_s}"
            )
        column_raw = _idf_field(fields, 4)
        try:
            column_number = int(column_raw)
        except ValueError as error:
            raise HarnessError(
                f"IDF {idf_path} Schedule:File column number is not an integer: "
                f"{column_raw!r}"
            ) from error
        rows_to_skip_raw = _idf_field(fields, 5)
        try:
            rows_to_skip = int(rows_to_skip_raw)
        except ValueError as error:
            raise HarnessError(
                f"IDF {idf_path} Schedule:File rows to skip at top is not an integer: "
                f"{rows_to_skip_raw!r}"
            ) from error
        if rows_to_skip < 0:
            raise HarnessError(
                f"IDF {idf_path} Schedule:File rows to skip at top must be non-negative, "
                f"got {rows_to_skip}"
            )
        if rows_to_skip not in schedule_shapes:
            schedule_shapes[rows_to_skip] = _schedule_csv_shape(
                expected_schedule, rows_to_skip=rows_to_skip
            )
        header_width, data_rows = schedule_shapes[rows_to_skip]
        if data_rows == 0:
            raise HarnessError(
                f"IDF {idf_path} Schedule:File reference {filename!r} has no data rows "
                f"after skipping {rows_to_skip} row(s) in {expected_schedule}"
            )
        if not 1 <= column_number <= header_width:
            raise HarnessError(
                f"IDF {idf_path} Schedule:File column number {column_number} is outside "
                f"schedule {expected_schedule} header width {header_width}"
            )


def _validate_idf_against_fixture(
    idf_text: str,
    idf_path: Path,
    fixture: FixtureSpec,
    *,
    work_dir: Path,
    schedule_path: Path,
    require_controls: bool,
) -> None:
    version, timestep = idf_facts(idf_text, idf_path)
    expected_timestep = 3600 // fixture.time_res_s
    if timestep != expected_timestep:
        raise HarnessError(
            f"IDF {idf_path} declares Timestep {timestep}, expected {expected_timestep} "
            f"for time_res_s={fixture.time_res_s}"
        )
    energyplus_version = fixture.toolchain_versions["energyplus_version"]
    expected_version = ".".join(energyplus_version.split(".")[:2])
    if version != expected_version:
        raise HarnessError(
            f"IDF {idf_path} declares Version {version}, expected {expected_version} "
            f"from toolchain {fixture.toolchain_name}"
        )
    _validate_run_period(idf_text, idf_path, fixture, require_controls=require_controls)
    _validate_schedule_references(
        idf_text,
        idf_path,
        work_dir=work_dir,
        schedule_path=schedule_path,
        fixture=fixture,
    )


def _copy_file(source: Path, destination: Path) -> None:
    try:
        shutil.copyfile(source, destination)
    except OSError as error:
        raise HarnessError(f"cannot copy {source} to {destination}: {error}") from error


def _version_matches(actual: str, expected: str) -> bool:
    return re.search(rf"(?<![0-9.]){re.escape(expected)}(?![0-9])", actual) is not None


def _engine_provenance_dict(
    name: str,
    version: str,
    *,
    executable_path: str | None = None,
    executable_sha256: str | None = None,
    details: Mapping[str, str] | None = None,
) -> dict[str, object]:
    return {
        "name": name,
        "version": version,
        "executable_path": executable_path,
        "executable_sha256": executable_sha256,
        "release_tag": None,
        "asset_name": None,
        "asset_sha256": None,
        "idf_version": None,
        "details": dict(details or {}),
    }


def _read_version_command(command: list[str]) -> str:
    measurement = run_measured_process(
        command,
        env=thread_environment(),
        timeout_s=_TOOL_VERSION_TIMEOUT_S,
    )
    if measurement.timed_out:
        tail = stderr_tail(measurement)
        raise HarnessError(
            f"version command {' '.join(command)} timed out after {_TOOL_VERSION_TIMEOUT_S} s"
            + (f": {tail}" if tail else "")
        )
    if measurement.error is not None:
        detail = measurement.stderr.strip().splitlines()
        suffix = f": {detail[-1]}" if detail else ""
        raise HarnessError(
            f"version command {' '.join(command)} failed: {measurement.error}{suffix}"
        )
    output = "\n".join(
        part.strip() for part in (measurement.stdout, measurement.stderr) if part.strip()
    )
    if not output:
        raise HarnessError(f"version command {' '.join(command)} printed no version string")
    return output.splitlines()[0].strip()


def _parse_osm_version(osm_path: Path) -> str:
    try:
        text = osm_path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise HarnessError(f"cannot read OSM {osm_path}: {error}") from error
    code = _idf_without_comments(text)
    objects = [
        [field.strip() for field in chunk.split(",")] for chunk in code.split(";") if chunk.strip()
    ]
    versions = [obj for obj in objects if obj and obj[0].strip().lower() == "os:version"]
    if len(versions) != 1:
        raise HarnessError(
            f"OSM {osm_path} must contain exactly one OS:Version object; found {len(versions)}"
        )
    fields = versions[0]
    if len(fields) < 3 or not fields[2]:
        raise HarnessError(f"OSM {osm_path} OS:Version has no version identifier")
    return fields[2].strip()


def _resstock_provenance(
    fixture: FixtureSpec,
    *,
    osm_version: str | None,
) -> dict[str, dict[str, object]]:
    if fixture.source != "resstock_2025_1":
        return {}
    hpxml_path = Path(fixture.files["hpxml"].path)
    parts = hpxml_path.parts
    release_version = ""
    release_prefix = ""
    if "2025.1" in parts:
        index = parts.index("2025.1")
        release_version = parts[index]
        release_prefix = "/".join(parts[index : index + 2])
    else:
        source_suffix = fixture.source.removeprefix("resstock_")
        release_version = source_suffix.replace("_", ".") if source_suffix else "unknown"
        release_prefix = f"{release_version}/upgrade=0"
    building_id = ""
    for part in reversed(parts):
        if part.startswith("bldg") and part[4:].isdigit():
            building_id = str(int(part[4:]))
            break
    if not building_id:
        for token in fixture.id.split("_"):
            if token.startswith("bldg") and token[4:].isdigit():
                building_id = str(int(token[4:]))
                break
    identity = {
        "source": fixture.source,
        "release_prefix": release_prefix,
        "building_id": building_id,
        "site": {
            "name": fixture.site.name,
            "state_province": fixture.site.state_province,
            "country": fixture.site.country,
            "latitude_deg": fixture.site.latitude_deg,
            "longitude_deg": fixture.site.longitude_deg,
            "elevation_m": fixture.site.elevation_m,
        },
        "file_hashes": {key: fixture.files[key].sha256 for key in sorted(fixture.files)},
    }
    metadata_row_hash = sha256_text(
        json.dumps(identity, sort_keys=True, separators=(",", ":"), allow_nan=False)
    )
    details = {
        "release_prefix": release_prefix,
        "building_id": building_id,
        "metadata_row_hash": metadata_row_hash,
        "metadata_row_basis": "manifest fixture identity over cached file SHA-256 hashes",
    }
    if osm_version is not None:
        details["osm_version"] = osm_version
    provenance: dict[str, dict[str, object]] = {
        "resstock": _engine_provenance_dict(
            "resstock",
            release_version,
            details=details,
        )
    }
    if osm_version is not None:
        provenance["openstudio"] = _engine_provenance_dict(
            "openstudio",
            osm_version,
            details={
                "source": "cached OSM OS:Version",
                "expected_version": fixture.toolchain_versions["openstudio_version"],
            },
        )
    return provenance


def _source_tree_sha256(root: Path) -> str:
    entries: list[str] = []
    for file_path in sorted(root.rglob("*")):
        relative = file_path.relative_to(root)
        if ".git" in relative.parts or not file_path.is_file():
            continue
        entries.append(f"{relative.as_posix()}:{sha256_file(file_path)}")
    return sha256_text("\n".join(entries) + ("\n" if entries else ""))


def _generation_diagnostics(generation_dir: Path, stderr: str) -> str:
    parts: list[str] = []
    log_path = generation_dir / "run" / "run.log"
    log_text = ""
    resolved_log = log_path.resolve()
    if resolved_log.is_relative_to(generation_dir.resolve()) and resolved_log.is_file():
        try:
            log_text = resolved_log.read_text(encoding="utf-8", errors="replace").strip()
        except OSError:
            log_text = ""
    if log_text:
        parts.append(f"run.log tail: {log_text[-_RUN_LOG_TAIL_CHARS:]}")
    stderr_text = stderr.strip()
    if stderr_text:
        parts.append(f"stderr tail: {stderr_text[-_RUN_LOG_TAIL_CHARS:]}")
    return "" if not parts else "; " + "; ".join(parts)


def _prepare_matched_idf(
    fixture: FixtureSpec,
    work_dir: Path,
    *,
    openstudio: str | Path | None,
    openstudio_hpxml: str | Path | None,
    timeout_s: float,
) -> tuple[Path, dict[str, dict[str, object]]]:
    work_dir = work_dir.expanduser().resolve()
    tool = discover_tool(
        "OpenStudio",
        explicit=openstudio,
        env_var="OPENSTUDIO_EXE",
        candidate_names=("openstudio", "OpenStudio"),
    )
    if not tool.found or tool.path is None:
        raise HarnessError("matched_hpxml prepare requires OpenStudio\n" + tool.diagnostic())
    openstudio_path = Path(tool.path).resolve()
    expected_openstudio = fixture.toolchain_versions["openstudio_version"]
    actual_openstudio = _read_version_command([str(openstudio_path), "--version"])
    if not _version_matches(actual_openstudio, expected_openstudio):
        raise HarnessError(
            f"OpenStudio version {actual_openstudio!r} does not match toolchain "
            f"{fixture.toolchain_name} expected {expected_openstudio!r}"
        )
    hpxml_dir_value = (
        str(openstudio_hpxml)
        if openstudio_hpxml is not None
        else os.environ.get("OPENSTUDIO_HPXML_DIR")
    )
    if not hpxml_dir_value:
        raise HarnessError(
            "matched_hpxml prepare requires --openstudio-hpxml or OPENSTUDIO_HPXML_DIR "
            "naming the OpenStudio-HPXML checkout"
        )
    hpxml_dir = Path(hpxml_dir_value).expanduser().resolve()
    workflow = hpxml_dir / "workflow" / "run_simulation.rb"
    if not workflow.is_file():
        raise HarnessError(f"OpenStudio-HPXML workflow script not found: {workflow}")
    meta_measure = hpxml_dir / "HPXMLtoOpenStudio" / "resources" / "meta_measure.rb"
    if not meta_measure.is_file():
        raise HarnessError(f"OpenStudio-HPXML meta_measure.rb not found: {meta_measure}")
    expected_hpxml = fixture.toolchain_versions["openstudio_hpxml_version"]
    actual_hpxml = _read_version_command([str(openstudio_path), str(workflow), "--version"])
    if not _version_matches(actual_hpxml, expected_hpxml):
        raise HarnessError(
            f"OpenStudio-HPXML version {actual_hpxml!r} does not match toolchain "
            f"{fixture.toolchain_name} expected {expected_hpxml!r}"
        )
    generator_provenance: dict[str, dict[str, object]] = {
        "openstudio": _engine_provenance_dict(
            "openstudio",
            actual_openstudio,
            executable_path=str(openstudio_path),
            executable_sha256=sha256_file(openstudio_path),
            details={
                "expected_version": expected_openstudio,
                "toolchain": fixture.toolchain_name,
            },
        ),
        "openstudio_hpxml": _engine_provenance_dict(
            "openstudio_hpxml",
            actual_hpxml,
            executable_path=str(workflow),
            executable_sha256=sha256_file(workflow),
            details={
                "expected_version": expected_hpxml,
                "source_dir": str(hpxml_dir),
                "workflow_path": str(workflow),
                "workflow_sha256": sha256_file(workflow),
                "source_tree_sha256": _source_tree_sha256(hpxml_dir),
                "source_tree_basis": "all regular source files, excluding .git metadata",
                "toolchain": fixture.toolchain_name,
            },
        ),
    }
    generation_dir = work_dir / "os_hpxml_generation"
    run_dir = generation_dir / "run"
    caught: BaseException | None = None
    try:
        try:
            generation_dir.mkdir(parents=True, exist_ok=True)
            driver = generation_dir / "translate_only.rb"
            driver.write_text(_TRANSLATE_ONLY_DRIVER, encoding="utf-8")
        except OSError as error:
            raise HarnessError(
                f"cannot stage OpenStudio-HPXML translation driver in {generation_dir}: {error}"
            ) from error
        command = [
            str(openstudio_path),
            str(driver),
            str(hpxml_dir),
            str(work_dir / "home.xml"),
            str(run_dir),
        ]
        measurement = run_measured_process(
            command,
            cwd=work_dir,
            env=thread_environment(),
            timeout_s=timeout_s,
        )
        diagnostics = _generation_diagnostics(generation_dir, measurement.stderr)
        if measurement.timed_out:
            raise HarnessError(
                f"OpenStudio-HPXML generation timed out after {timeout_s} s{diagnostics}"
            )
        if measurement.error is not None:
            raise HarnessError(
                f"OpenStudio-HPXML generation failed: {measurement.error}{diagnostics}"
            )
        generated_idf = _require_generated_file(run_dir, "in.idf", diagnostics)
        generated_schedule = _require_generated_file(run_dir, "in.schedules.csv", diagnostics)
        staged_schedule = work_dir / "in.schedules.csv"
        _validate_processed_schedule(staged_schedule, generated_schedule)
        destination = work_dir / "in.idf"
        _copy_file(generated_idf, destination)
        _copy_file(generated_schedule, staged_schedule)
        return destination, generator_provenance
    except BaseException as error:
        caught = error
        raise
    finally:
        if generation_dir.exists():
            try:
                shutil.rmtree(generation_dir)
            except OSError as cleanup_error:
                if caught is not None:
                    caught.add_note(f"failed to clean {generation_dir}: {cleanup_error}")
                else:
                    raise


def prepare_fixture(
    fixture: FixtureSpec,
    mode: str,
    work_dir: Path,
    *,
    env: Mapping[str, str] | None = None,
    openstudio: str | Path | None = None,
    openstudio_hpxml: str | Path | None = None,
    timeout_s: float = DEFAULT_PREPARE_TIMEOUT_S,
) -> dict[str, object]:
    """Create a prepared fixture, removing partial outputs on failure."""
    work_dir = work_dir.expanduser().resolve()
    work_dir_existed = work_dir.exists()
    had_contents = work_dir_existed and any(work_dir.iterdir())
    try:
        return _prepare_fixture(
            fixture,
            mode,
            work_dir,
            env=env,
            openstudio=openstudio,
            openstudio_hpxml=openstudio_hpxml,
            timeout_s=timeout_s,
        )
    except BaseException as error:
        if not had_contents and work_dir.exists():
            try:
                if work_dir_existed:
                    for child in work_dir.iterdir():
                        if child.is_dir() and not child.is_symlink():
                            shutil.rmtree(child)
                        else:
                            child.unlink()
                else:
                    shutil.rmtree(work_dir)
            except OSError as cleanup_error:
                error.add_note(f"failed to clean {work_dir}: {cleanup_error}")
        raise


def _prepare_fixture(
    fixture: FixtureSpec,
    mode: str,
    work_dir: Path,
    *,
    env: Mapping[str, str] | None = None,
    openstudio: str | Path | None = None,
    openstudio_hpxml: str | Path | None = None,
    timeout_s: float = DEFAULT_PREPARE_TIMEOUT_S,
) -> dict[str, object]:
    if mode not in fixture.modes:
        raise HarnessError(
            f"fixture {fixture.id!r} does not support mode {mode!r}; "
            f"supported modes: {', '.join(fixture.modes)}"
        )
    required_keys = ["hpxml", "schedule", "weather"]
    if mode == "published_idf_replay":
        required_keys.append("idf")
    source_paths = require_fixture_files(fixture, env, keys=required_keys)
    osm_version: str | None = None
    if mode == "published_idf_replay" and "osm" in fixture.files:
        osm_paths = require_fixture_files(fixture, env, keys=["osm"])
        osm_version = _parse_osm_version(osm_paths["osm"])
    provenance = _resstock_provenance(fixture, osm_version=osm_version)
    if work_dir.exists() and any(work_dir.iterdir()):
        raise HarnessError(f"work directory is not empty: {work_dir}")
    work_dir.mkdir(parents=True, exist_ok=True)

    normalized_hpxml = work_dir / "home.xml"
    _normalize_hpxml(
        source_paths["hpxml"],
        normalized_hpxml,
        schedule_filename="in.schedules.csv",
        weather_filename="weather.epw",
        start_time=fixture.start_time,
        duration_days=fixture.duration_days,
        time_res_s=fixture.time_res_s,
        disable_dst=mode == "matched_hpxml",
    )
    schedule_copy = work_dir / "in.schedules.csv"
    if mode == "matched_hpxml":
        _stage_matched_schedule(
            source_paths["schedule"], normalized_hpxml, schedule_copy, fixture
        )
    else:
        _copy_file(source_paths["schedule"], schedule_copy)
    weather_source_copy = work_dir / "weather.csv"
    _copy_file(source_paths["weather"], weather_source_copy)
    weather_path = work_dir / "weather.epw"
    conversion = convert_resstock_csv_to_epw(weather_source_copy, fixture.site, weather_path)
    alignment = validate_epw_alignment(
        weather_source_copy,
        weather_path,
        requested_start=fixture.start_time,
        duration_days=fixture.duration_days,
    )

    if mode == "published_idf_replay":
        idf_source = source_paths["idf"]
        idf_destination = work_dir / "in.idf"
        try:
            idf_text = idf_source.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as error:
            raise HarnessError(f"cannot read IDF {idf_source}: {error}") from error
        _validate_idf_against_fixture(
            idf_text,
            idf_destination,
            fixture,
            work_dir=work_dir,
            schedule_path=schedule_copy,
            require_controls=False,
        )
        updated = _idf_with_output_requests(idf_text, fixture.output_mode)
        _validate_idf_against_fixture(
            updated,
            idf_destination,
            fixture,
            work_dir=work_dir,
            schedule_path=schedule_copy,
            require_controls=False,
        )
        try:
            idf_destination.write_text(updated, encoding="utf-8")
        except OSError as error:
            raise HarnessError(f"cannot write IDF copy {idf_destination}: {error}") from error
    else:
        generated_idf, generator_provenance = _prepare_matched_idf(
            fixture,
            work_dir,
            openstudio=openstudio,
            openstudio_hpxml=openstudio_hpxml,
            timeout_s=timeout_s,
        )
        try:
            idf_text = generated_idf.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as error:
            raise HarnessError(f"cannot read generated IDF {generated_idf}: {error}") from error
        _validate_idf_against_fixture(
            idf_text,
            generated_idf,
            fixture,
            work_dir=work_dir,
            schedule_path=schedule_copy,
            require_controls=False,
        )
        updated = _idf_with_output_requests(
            _idf_with_benchmark_controls(idf_text, fixture), fixture.output_mode
        )
        _validate_idf_against_fixture(
            updated,
            generated_idf,
            fixture,
            work_dir=work_dir,
            schedule_path=schedule_copy,
            require_controls=True,
        )
        try:
            generated_idf.write_text(updated, encoding="utf-8")
        except OSError as error:
            raise HarnessError(f"cannot write generated IDF {generated_idf}: {error}") from error
        provenance.update(generator_provenance)

    idf_path = work_dir / "in.idf"
    weather_source_sha = sha256_file(source_paths["weather"])
    hashes: dict[str, str] = {
        "hpxml": sha256_file(normalized_hpxml),
        "schedule": sha256_file(schedule_copy),
        "weather_source": weather_source_sha,
        "weather_epw": sha256_file(weather_path),
        "idf": sha256_file(idf_path),
    }
    prepared: dict[str, object] = {
        "schema_version": PREPARED_SCHEMA_VERSION,
        "fixture_id": fixture.id,
        "mode": mode,
        "source": fixture.source,
        "start_time": fixture.start_time,
        "duration_days": fixture.duration_days,
        "time_res_s": fixture.time_res_s,
        "weather_year": fixture.weather_year,
        "output_mode": fixture.output_mode,
        "weather_provenance": fixture.weather_provenance,
        "site": fixture.site.to_dict(),
        "source_hashes": {
            key: ref.sha256 for key, ref in fixture.files.items()
        },
        "warmup": {
            "loads_tolerance": fixture.warmup.loads_tolerance,
            "temperature_tolerance_c": fixture.warmup.temperature_tolerance_c,
            "min_days": fixture.warmup.min_days,
            "max_days": fixture.warmup.max_days,
        },
        "toolchain": dict(fixture.toolchain_versions),
        "files": {
            "hpxml": "home.xml",
            "schedule": "in.schedules.csv",
            "weather": "weather.epw",
            "weather_source": "weather.csv",
            "idf": "in.idf",
        },
        "hashes": hashes,
        "weather_conversion": conversion.to_dict(),
        "weather_alignment": alignment.to_dict(),
        "provenance": provenance,
    }
    write_json_atomic(work_dir / "prepared.json", prepared)
    return prepared


def load_prepared(prepared_dir: Path) -> PreparedFixture:
    path = prepared_dir / "prepared.json"
    try:
        data: object = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise HarnessError(f"cannot read prepared fixture metadata {path}: {error}") from error
    if not isinstance(data, dict):
        raise HarnessError(f"prepared fixture metadata {path} must be a JSON object")
    if data.get("schema_version") != PREPARED_SCHEMA_VERSION:
        raise HarnessError(
            f"prepared fixture metadata {path} has unsupported schema_version "
            f"{data.get('schema_version')!r}; expected {PREPARED_SCHEMA_VERSION}"
        )
    fixture_id = data.get("fixture_id")
    mode = data.get("mode")
    files = data.get("files")
    hashes = data.get("hashes")
    if not isinstance(fixture_id, str) or not isinstance(mode, str):
        raise HarnessError(f"prepared fixture metadata {path} lacks fixture_id or mode")
    if not isinstance(files, dict) or not isinstance(hashes, dict):
        raise HarnessError(f"prepared fixture metadata {path} lacks files or hashes")
    resolved_files: dict[str, Path] = {}
    prepared_root = prepared_dir.resolve()
    for key in ("hpxml", "schedule", "weather", "weather_source", "idf"):
        relative = files.get(key)
        if not isinstance(relative, str):
            raise HarnessError(f"prepared fixture metadata {path} lacks files.{key}")
        resolved = (prepared_root / relative).resolve()
        if not resolved.is_relative_to(prepared_root):
            raise HarnessError(
                f"prepared fixture metadata {path} files.{key} resolves outside prepared "
                f"directory {prepared_root}: {resolved}"
            )
        if not resolved.is_file():
            raise HarnessError(f"prepared fixture file is missing: {resolved}")
        resolved_files[key] = resolved
    validated_hashes: dict[str, str] = {}
    for key in ("hpxml", "schedule", "weather_source", "weather_epw", "idf"):
        value = hashes.get(key)
        if not isinstance(value, str) or not value:
            raise HarnessError(f"prepared fixture metadata {path} lacks hashes.{key}")
        validated_hashes[key] = value
    actual_checks = {
        "hpxml": resolved_files["hpxml"],
        "schedule": resolved_files["schedule"],
        "weather_epw": resolved_files["weather"],
        "weather_source": resolved_files["weather_source"],
        "idf": resolved_files["idf"],
    }
    for key, file_path in actual_checks.items():
        expected = validated_hashes[key]
        if sha256_file(file_path) != expected:
            raise HarnessError(
                f"prepared file {file_path} no longer matches prepared.json hash {expected}"
            )
    return PreparedFixture(
        fixture_id=fixture_id,
        mode=mode,
        hpxml=resolved_files["hpxml"],
        schedule=resolved_files["schedule"],
        weather=resolved_files["weather"],
        weather_source=resolved_files["weather_source"],
        idf=resolved_files["idf"],
        hashes=validated_hashes,
        settings=data,
    )
