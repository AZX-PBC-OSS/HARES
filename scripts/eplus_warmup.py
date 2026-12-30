#!/usr/bin/env python3
"""Fail-closed parsers for EnergyPlus warm-up evidence in ``.eio`` and ``.err``.

EnergyPlus writes the warm-up day count and per-zone convergence table to the
``.eio`` file:

- ``Environment:WarmupDays,<n>`` from ``SimulationManager.cc`` (``Format_700``),
  written when the run-period environment starts after warm-up.
- ``! <Warmup Convergence Information>,...`` header and ten-field rows from
  ``HeatBalanceManager.cc`` (``Format_730`` / ``Format_731``): zone,
  environment, average and standard-deviation temperature difference, max and
  min temperature Pass/Fail, average and standard-deviation load difference,
  and heating and cooling load Pass/Fail.
- Optional ``! <Warmup Convergence Information - Detailed>,...`` rows from
  ``Format_732`` / ``Format_731`` when
  ``Output:Diagnostics,ReportDetailedWarmupConvergence;`` is requested; they
  are retained without changing the summary.

The ``.err`` file carries a ``** Severe  **`` message per non-converged zone
(``CheckWarmupConvergence: Loads Initialization, Zone="..." did not converge
after <n> warmup days.``) followed by four ``**   ~~~   **`` continuation
lines with the comparison values, tolerances and Pass/Fail verdicts. A second
severe message records a user-supplied maximum warm-up day cap that forced
continuation.

The parsers match the anchored message prefixes from EnergyPlus rather than
bare substrings, validate every field, and raise :class:`WarmupParseError` for
missing files, malformed headers or incomplete comparison blocks.
"""

from __future__ import annotations

import math
import re
from dataclasses import dataclass
from pathlib import Path
from typing import Final

__all__ = [
    "EioWarmup",
    "ErrWarmup",
    "SevereWarmupComparison",
    "SevereWarmupWarning",
    "WarmupDetailedRow",
    "WarmupParseError",
    "WarmupSummary",
    "WarmupZoneCheck",
    "parse_eio",
    "parse_err",
    "parse_warmup",
]

_EIO_WARMUP_DAYS_PREFIX: Final[str] = "Environment:WarmupDays,"
_CONVERGENCE_LABEL: Final[str] = "Warmup Convergence Information"
_CONVERGENCE_HEADER_PREFIX: Final[str] = f"! <{_CONVERGENCE_LABEL}>,"
_DETAILED_LABEL: Final[str] = "Warmup Convergence Information - Detailed"
_DETAILED_HEADER_PREFIX: Final[str] = f"! <{_DETAILED_LABEL}>,"

_SEVERE_PREFIX_RE: Final[re.Pattern[str]] = re.compile(r"^\s*\*\* Severe  \*\*\s+(?P<message>.*)$")
_CONTINUATION_PREFIX_RE: Final[re.Pattern[str]] = re.compile(
    r"^\s*\*\*\s+~~~\s+\*\*\s*(?P<message>.*)$"
)
_ZONE_SEVERE_RE: Final[re.Pattern[str]] = re.compile(
    r"^CheckWarmupConvergence: Loads Initialization, Zone=\"(?P<zone>[^\"]+)\" "
    r"did not converge after (?P<days>\d+) warmup days\.$"
)
_CAP_SEVERE_RE: Final[re.Pattern[str]] = re.compile(
    r"^CheckWarmupConvergence: User supplied maximum warmup days=(?P<days>\d+) "
    r"is insufficient\.$"
)

_COMPARISON_LABELS: Final[tuple[tuple[str, str, str], ...]] = (
    (
        "max_temperature",
        r"Max Temp Comparison",
        "Temperature Convergence Tolerance",
    ),
    (
        "min_temperature",
        r"Min Temp Comparison",
        "Temperature Convergence Tolerance",
    ),
    (
        "max_heat_load",
        r"Max Heat Load Comparison",
        "Loads Convergence Tolerance",
    ),
    (
        "max_cool_load",
        r"Max Cool Load Comparison",
        "Loads Convergence Tolerance",
    ),
)
_COMPARISON_RES: Final[dict[str, re.Pattern[str]]] = {
    name: re.compile(
        rf"^\.\.{label} = (?P<value>\S+) vs {tolerance_name}=(?P<tolerance>\S+) "
        r"- (?P<verdict>Pass|Fail) Convergence$"
    )
    for name, label, tolerance_name in _COMPARISON_LABELS
}
_EXPECTED_CONVERGENCE_HEADER_COLUMNS: Final[tuple[str, ...]] = (
    "Zone Name",
    "Environment Type/Name",
    "Average Warmup Temperature Difference {deltaC}",
    "Std Dev Warmup Temperature Difference {deltaC}",
    "Max Temperature Pass/Fail Convergence",
    "Min Temperature Pass/Fail Convergence",
    "Average Warmup Load Difference {W}",
    "Std Dev Warmup Load Difference {W}",
    "Heating Load Pass/Fail Convergence",
    "Cooling Load Pass/Fail Convergence",
)
_EXPECTED_DETAILED_HEADER_COLUMNS: Final[tuple[str, ...]] = (
    "Zone Name",
    "Time Step",
    "Hour of Day",
    "Warmup Temperature Difference {deltaC}",
    "Warmup Load Difference {W}",
)


class WarmupParseError(ValueError):
    """A warm-up evidence file is missing or malformed."""


@dataclass(frozen=True, slots=True)
class WarmupZoneCheck:
    """One zone's row in the warm-up convergence table."""

    zone_name: str
    environment: str
    average_temperature_diff_c: float
    std_temperature_diff_c: float
    max_temperature_converged: bool
    min_temperature_converged: bool
    average_load_diff_w: float
    std_load_diff_w: float
    heating_load_converged: bool
    cooling_load_converged: bool

    @property
    def failing_checks(self) -> tuple[str, ...]:
        checks: list[str] = []
        if not self.max_temperature_converged:
            checks.append("max_temperature")
        if not self.min_temperature_converged:
            checks.append("min_temperature")
        if not self.heating_load_converged:
            checks.append("heating_load")
        if not self.cooling_load_converged:
            checks.append("cooling_load")
        return tuple(checks)

    @property
    def passed(self) -> bool:
        return not self.failing_checks

    def to_dict(self) -> dict[str, object]:
        return {
            "zone_name": self.zone_name,
            "environment": self.environment,
            "average_temperature_diff_c": self.average_temperature_diff_c,
            "std_temperature_diff_c": self.std_temperature_diff_c,
            "max_temperature_converged": self.max_temperature_converged,
            "min_temperature_converged": self.min_temperature_converged,
            "average_load_diff_w": self.average_load_diff_w,
            "std_load_diff_w": self.std_load_diff_w,
            "heating_load_converged": self.heating_load_converged,
            "cooling_load_converged": self.cooling_load_converged,
        }


@dataclass(frozen=True, slots=True)
class WarmupDetailedRow:
    """One ``Warmup Convergence Information - Detailed`` row."""

    zone_name: str
    time_step: int
    hour_of_day: int
    temperature_difference_c: float
    load_difference_w: float

    def to_dict(self) -> dict[str, object]:
        return {
            "zone_name": self.zone_name,
            "time_step": self.time_step,
            "hour_of_day": self.hour_of_day,
            "temperature_difference_c": self.temperature_difference_c,
            "load_difference_w": self.load_difference_w,
        }


@dataclass(frozen=True, slots=True)
class SevereWarmupComparison:
    """One comparison value in a warm-up severe continuation block."""

    name: str
    value: float
    tolerance: float
    converged: bool

    def to_dict(self) -> dict[str, object]:
        return {
            "name": self.name,
            "value": self.value,
            "tolerance": self.tolerance,
            "converged": self.converged,
        }


@dataclass(frozen=True, slots=True)
class SevereWarmupWarning:
    """A non-convergence severe message and its four comparisons."""

    zone_name: str
    warmup_days: int
    comparisons: tuple[SevereWarmupComparison, ...]

    @property
    def failed_comparisons(self) -> tuple[SevereWarmupComparison, ...]:
        return tuple(comparison for comparison in self.comparisons if not comparison.converged)

    def comparison(self, name: str) -> SevereWarmupComparison | None:
        return next(
            (comparison for comparison in self.comparisons if comparison.name == name), None
        )

    def to_dict(self) -> dict[str, object]:
        return {
            "zone_name": self.zone_name,
            "warmup_days": self.warmup_days,
            "comparisons": [comparison.to_dict() for comparison in self.comparisons],
        }


@dataclass(frozen=True, slots=True)
class EioWarmup:
    """The warm-up evidence parsed from one ``.eio`` file."""

    days_run: int
    zones: tuple[WarmupZoneCheck, ...]
    detailed_rows: tuple[WarmupDetailedRow, ...]

    def to_dict(self) -> dict[str, object]:
        return {
            "days_run": self.days_run,
            "zones": [zone.to_dict() for zone in self.zones],
            "detailed_rows": [row.to_dict() for row in self.detailed_rows],
        }


@dataclass(frozen=True, slots=True)
class ErrWarmup:
    """The warm-up evidence parsed from one ``.err`` file."""

    severe_warnings: tuple[SevereWarmupWarning, ...]
    cap_insufficient: bool
    cap_insufficient_days: int | None
    severe_message_count: int

    def to_dict(self) -> dict[str, object]:
        return {
            "severe_warnings": [warning.to_dict() for warning in self.severe_warnings],
            "cap_insufficient": self.cap_insufficient,
            "cap_insufficient_days": self.cap_insufficient_days,
            "severe_message_count": self.severe_message_count,
        }


@dataclass(frozen=True, slots=True)
class WarmupSummary:
    """The combined warm-up verdict for a completed EnergyPlus run."""

    days_run: int
    converged: bool
    zones: tuple[WarmupZoneCheck, ...]
    detailed_rows: tuple[WarmupDetailedRow, ...]
    severe_warnings: tuple[SevereWarmupWarning, ...]
    cap_insufficient: bool
    cap_insufficient_days: int | None
    severe_message_count: int

    @property
    def failing_zones(self) -> tuple[str, ...]:
        names = [zone.zone_name for zone in self.zones if not zone.passed]
        names.extend(
            warning.zone_name for warning in self.severe_warnings if warning.zone_name not in names
        )
        return tuple(names)

    @property
    def failing_checks(self) -> tuple[str, ...]:
        checks: list[str] = []
        for zone in self.zones:
            for check in zone.failing_checks:
                if check not in checks:
                    checks.append(check)
        for warning in self.severe_warnings:
            for comparison in warning.failed_comparisons:
                if comparison.name not in checks:
                    checks.append(comparison.name)
        return tuple(checks)

    def to_dict(self) -> dict[str, object]:
        return {
            "days_run": self.days_run,
            "converged": self.converged,
            "zones": [zone.to_dict() for zone in self.zones],
            "detailed_rows": [row.to_dict() for row in self.detailed_rows],
            "severe_warnings": [warning.to_dict() for warning in self.severe_warnings],
            "cap_insufficient": self.cap_insufficient,
            "cap_insufficient_days": self.cap_insufficient_days,
            "severe_message_count": self.severe_message_count,
        }


def _read_text(path: Path, label: str) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise WarmupParseError(f"cannot read {label} file {path}: {error}") from error


def _parse_float(text: str, location: str, field: str) -> float:
    try:
        value = float(text.strip())
    except ValueError as error:
        raise WarmupParseError(f"{location}: {field} is not a number: {text.strip()!r}") from error
    if not math.isfinite(value):
        raise WarmupParseError(f"{location}: {field} is not finite: {text.strip()!r}")
    return value


def _parse_int(text: str, location: str, field: str) -> int:
    raw = text.strip()
    try:
        value = int(raw)
    except ValueError as error:
        raise WarmupParseError(f"{location}: {field} is not an integer: {raw!r}") from error
    return value


def _parse_pass_fail(text: str, location: str, field: str) -> bool:
    verdict = text.strip()
    if verdict == "Pass":
        return True
    if verdict == "Fail":
        return False
    raise WarmupParseError(f"{location}: {field} must be Pass or Fail, got {verdict!r}")


def _validate_convergence_header(line: str, source_label: str) -> None:
    fields = [field.strip() for field in line.split(",")]
    if not fields or fields[0] != f"! <{_CONVERGENCE_LABEL}>":
        raise WarmupParseError(f"{source_label}: malformed warm-up convergence header: {line!r}")
    if tuple(fields[1:]) != _EXPECTED_CONVERGENCE_HEADER_COLUMNS:
        raise WarmupParseError(
            f"{source_label}: unexpected warm-up convergence header columns: {tuple(fields[1:])!r}"
        )


def _validate_detailed_header(line: str, source_label: str) -> None:
    fields = [field.strip() for field in line.split(",")]
    if not fields or fields[0] != f"! <{_DETAILED_LABEL}>":
        raise WarmupParseError(f"{source_label}: malformed detailed warm-up header: {line!r}")
    if tuple(fields[1:]) != _EXPECTED_DETAILED_HEADER_COLUMNS:
        raise WarmupParseError(
            f"{source_label}: unexpected detailed warm-up header columns: {tuple(fields[1:])!r}"
        )


def parse_eio_text(text: str, *, source: str = "<eio>") -> EioWarmup:
    """Parse warm-up records from ``.eio`` text."""
    days_run: int | None = None
    zones: list[WarmupZoneCheck] = []
    detailed_rows: list[WarmupDetailedRow] = []
    convergence_header_seen = False
    detailed_header_seen = False
    zone_names: set[str] = set()

    for line_number, line in enumerate(text.splitlines(), start=1):
        location = f"{source}:{line_number}"
        stripped = line.strip()
        if stripped.startswith(_EIO_WARMUP_DAYS_PREFIX):
            if days_run is not None:
                raise WarmupParseError(f"{location}: duplicate Environment:WarmupDays line")
            raw_days = stripped[len(_EIO_WARMUP_DAYS_PREFIX) :].strip()
            days_run = _parse_int(raw_days, location, "warmup days")
            if days_run <= 0:
                raise WarmupParseError(f"{location}: warmup days must be positive, got {days_run}")
            continue
        if line.startswith(_CONVERGENCE_HEADER_PREFIX) or stripped.startswith(
            _CONVERGENCE_HEADER_PREFIX
        ):
            if convergence_header_seen:
                raise WarmupParseError(f"{location}: duplicate warm-up convergence header")
            _validate_convergence_header(line.strip(), source)
            convergence_header_seen = True
            continue
        if line.startswith(_DETAILED_HEADER_PREFIX) or stripped.startswith(_DETAILED_HEADER_PREFIX):
            if detailed_header_seen:
                raise WarmupParseError(f"{location}: duplicate detailed warm-up header")
            _validate_detailed_header(line.strip(), source)
            detailed_header_seen = True
            continue
        if stripped.startswith(f"{_DETAILED_LABEL},"):
            if not detailed_header_seen:
                raise WarmupParseError(f"{location}: detailed warm-up row before its header")
            fields = [field.strip() for field in stripped.split(",")]
            if len(fields) != 6:
                raise WarmupParseError(
                    f"{location}: detailed warm-up row must have 6 fields, got {len(fields)}"
                )
            zone_name = fields[1]
            if not zone_name:
                raise WarmupParseError(f"{location}: detailed warm-up row has an empty zone name")
            time_step = _parse_int(fields[2], location, "time step")
            hour_of_day = _parse_int(fields[3], location, "hour of day")
            if time_step <= 0:
                raise WarmupParseError(f"{location}: time step must be positive, got {time_step}")
            if not (1 <= hour_of_day <= 24):
                raise WarmupParseError(
                    f"{location}: hour of day must be in 1..=24, got {hour_of_day}"
                )
            detailed_rows.append(
                WarmupDetailedRow(
                    zone_name=zone_name,
                    time_step=time_step,
                    hour_of_day=hour_of_day,
                    temperature_difference_c=_parse_float(
                        fields[4], location, "warm-up temperature difference"
                    ),
                    load_difference_w=_parse_float(fields[5], location, "warm-up load difference"),
                )
            )
            continue
        if stripped.startswith(f"{_CONVERGENCE_LABEL},"):
            if not convergence_header_seen:
                raise WarmupParseError(f"{location}: warm-up convergence row before its header")
            fields = [field.strip() for field in stripped.split(",")]
            if len(fields) != 11:
                raise WarmupParseError(
                    f"{location}: warm-up convergence row must have 11 fields, got {len(fields)}"
                )
            zone_name = fields[1]
            environment = fields[2]
            if not zone_name:
                raise WarmupParseError(f"{location}: warm-up convergence row has an empty zone")
            if not environment:
                raise WarmupParseError(
                    f"{location}: warm-up convergence row has an empty environment"
                )
            if zone_name in zone_names:
                raise WarmupParseError(
                    f"{location}: duplicate warm-up convergence row for zone {zone_name!r}"
                )
            zone_names.add(zone_name)
            zones.append(
                WarmupZoneCheck(
                    zone_name=zone_name,
                    environment=environment,
                    average_temperature_diff_c=_parse_float(
                        fields[3], location, "average temperature difference"
                    ),
                    std_temperature_diff_c=_parse_float(
                        fields[4], location, "standard-deviation temperature difference"
                    ),
                    max_temperature_converged=_parse_pass_fail(
                        fields[5], location, "max temperature convergence"
                    ),
                    min_temperature_converged=_parse_pass_fail(
                        fields[6], location, "min temperature convergence"
                    ),
                    average_load_diff_w=_parse_float(
                        fields[7], location, "average load difference"
                    ),
                    std_load_diff_w=_parse_float(
                        fields[8], location, "standard-deviation load difference"
                    ),
                    heating_load_converged=_parse_pass_fail(
                        fields[9], location, "heating load convergence"
                    ),
                    cooling_load_converged=_parse_pass_fail(
                        fields[10], location, "cooling load convergence"
                    ),
                )
            )

    if days_run is None:
        raise WarmupParseError(f"{source}: missing Environment:WarmupDays record")
    if not convergence_header_seen:
        raise WarmupParseError(f"{source}: missing Warmup Convergence Information header")
    if not zones:
        raise WarmupParseError(f"{source}: warm-up convergence table has no zone rows")
    return EioWarmup(
        days_run=days_run,
        zones=tuple(zones),
        detailed_rows=tuple(detailed_rows),
    )


@dataclass(slots=True)
class _WarningBuilder:
    zone_name: str
    warmup_days: int
    line_number: int
    comparisons: list[SevereWarmupComparison]

    def finalize(self, source: str) -> SevereWarmupWarning:
        found = {comparison.name for comparison in self.comparisons}
        expected = {name for name, _, _ in _COMPARISON_LABELS}
        missing = sorted(expected - found)
        if missing:
            raise WarmupParseError(
                f"{source}:{self.line_number}: severe warm-up warning for zone "
                f"{self.zone_name!r} is missing comparisons: {', '.join(missing)}"
            )
        return SevereWarmupWarning(
            zone_name=self.zone_name,
            warmup_days=self.warmup_days,
            comparisons=tuple(self.comparisons),
        )


def parse_err_text(text: str, *, source: str = "<err>") -> ErrWarmup:
    """Parse warm-up severe messages from ``.err`` text."""
    warnings: list[SevereWarmupWarning] = []
    builder: _WarningBuilder | None = None
    cap_insufficient = False
    cap_insufficient_days: int | None = None
    severe_message_count = 0

    def finalize_builder() -> None:
        nonlocal builder
        if builder is not None:
            warnings.append(builder.finalize(source))
            builder = None

    for line_number, line in enumerate(text.splitlines(), start=1):
        location = f"{source}:{line_number}"
        severe_match = _SEVERE_PREFIX_RE.match(line)
        if severe_match is not None:
            finalize_builder()
            severe_message_count += 1
            message = severe_match.group("message").strip()
            zone_match = _ZONE_SEVERE_RE.match(message)
            if zone_match is not None:
                days = int(zone_match.group("days"))
                builder = _WarningBuilder(
                    zone_name=zone_match.group("zone"),
                    warmup_days=days,
                    line_number=line_number,
                    comparisons=[],
                )
                continue
            cap_match = _CAP_SEVERE_RE.match(message)
            if cap_match is not None:
                cap_insufficient = True
                cap_insufficient_days = int(cap_match.group("days"))
            continue

        continuation_match = _CONTINUATION_PREFIX_RE.match(line)
        if continuation_match is None:
            continue
        message = continuation_match.group("message").strip()
        is_comparison_line = (
            message.startswith("..") and not message.startswith("...")
        ) or "Comparison" in message
        if is_comparison_line:
            if builder is None:
                raise WarmupParseError(
                    f"{location}: warm-up comparison continuation without a preceding "
                    "non-convergence severe message"
                )
            matched = False
            for name, pattern in _COMPARISON_RES.items():
                comparison_match = pattern.match(message)
                if comparison_match is None:
                    continue
                if any(item.name == name for item in builder.comparisons):
                    raise WarmupParseError(
                        f"{location}: duplicate {name} comparison in warm-up severe block"
                    )
                builder.comparisons.append(
                    SevereWarmupComparison(
                        name=name,
                        value=_parse_float(
                            comparison_match.group("value"), location, f"{name} value"
                        ),
                        tolerance=_parse_float(
                            comparison_match.group("tolerance"), location, f"{name} tolerance"
                        ),
                        converged=comparison_match.group("verdict") == "Pass",
                    )
                )
                matched = True
                break
            if not matched:
                raise WarmupParseError(
                    f"{location}: malformed warm-up comparison continuation: {message!r}"
                )
        # Other continuation lines (environment name, hints) belong to the block
        # but carry no comparison values.

    finalize_builder()
    return ErrWarmup(
        severe_warnings=tuple(warnings),
        cap_insufficient=cap_insufficient,
        cap_insufficient_days=cap_insufficient_days,
        severe_message_count=severe_message_count,
    )


def parse_eio(path: Path) -> EioWarmup:
    """Read and parse an EnergyPlus ``.eio`` file."""
    return parse_eio_text(_read_text(path, ".eio"), source=str(path))


def parse_err(path: Path) -> ErrWarmup:
    """Read and parse an EnergyPlus ``.err`` file."""
    return parse_err_text(_read_text(path, ".err"), source=str(path))


def parse_warmup(eio_path: Path, err_path: Path) -> WarmupSummary:
    """Parse both files and return the combined, fail-closed warm-up verdict."""
    eio = parse_eio(eio_path)
    err = parse_err(err_path)
    converged = (
        all(zone.passed for zone in eio.zones)
        and not err.severe_warnings
        and not err.cap_insufficient
    )
    return WarmupSummary(
        days_run=eio.days_run,
        converged=converged,
        zones=eio.zones,
        detailed_rows=eio.detailed_rows,
        severe_warnings=err.severe_warnings,
        cap_insufficient=err.cap_insufficient,
        cap_insufficient_days=err.cap_insufficient_days,
        severe_message_count=err.severe_message_count,
    )
