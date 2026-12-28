"""Shared paths, fixtures, and bitwise step-result helpers for the fleet test modules."""

from __future__ import annotations

import datetime
import re
import struct
from pathlib import Path

from hares import ParsedHpxml, SteppableFleet
from hares._hares_types import FleetStepEntry, StepResult

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "data" / "examples"
BASE_HPXML = ROOT / "tests" / "fixtures" / "hpxml" / "ochre_samples" / "base.xml"
BEOPT_HPXML = EXAMPLES / "BEopt_example.xml"
BEOPT_SCHEDULE = EXAMPLES / "BEopt_example_schedule.csv"
DENVER_EPW = EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw"
PACKAGED_DEFAULTS = ROOT / "python" / "hares" / "defaults"

BATCH_VOLTAGES = (0.95, 1.00, 1.05)
BATCH_START = "2019-01-01T00:00:00"


FIXED_STEP_RESULT_FLOAT_KEYS = (
    "net_electric_power_w",
    "hvac_heating_w",
    "hvac_cooling_w",
    "gas_power_w",
)
_ZONE_TEMPERATURE_KEY = re.compile(r"Temperature - (?:Indoor|Attic|Zone_\d+) \(C\)")


def step_result_bits(
    result: StepResult, *, include_reactive_power: bool = False
) -> tuple[datetime.datetime, tuple[tuple[str, bytes], ...]]:
    """One step result in a bitwise-comparable form: every float as its
    IEEE-754 bytes, so signed zero and every ULP are distinguished, not
    just ``==``-equal. The key set is pinned explicitly: the fixed
    ``StepResult`` channels, ``reactive_power_var`` only when the fleet
    binding supplies it, and the dynamic per-zone temperature keys, so a
    dropped, renamed, or retyped key fails loudly instead of silently
    leaving the comparison."""
    timestamp = result.get("timestamp")
    assert isinstance(timestamp, datetime.datetime), (
        f"step result timestamp must be a datetime, got {timestamp!r}"
    )
    required: set[str] = set(FIXED_STEP_RESULT_FLOAT_KEYS)
    if include_reactive_power:
        required.add("reactive_power_var")
    missing = sorted(required - result.keys())
    assert not missing, f"step result omits required keys: {missing}"
    floats: list[tuple[str, bytes]] = []
    zone_keys: list[str] = []
    for key, value in result.items():
        if key == "timestamp":
            continue
        assert isinstance(value, float), (
            f"step result[{key!r}] must be a float, got {value!r}"
        )
        if key in required:
            pass
        elif _ZONE_TEMPERATURE_KEY.fullmatch(key):
            zone_keys.append(key)
        else:
            raise AssertionError(f"unexpected step result key {key!r}")
        floats.append((key, struct.pack("<d", value)))
    assert zone_keys, "step result carries no zone temperature key"
    return (timestamp, tuple(sorted(floats)))


def entry_key(entry: FleetStepEntry) -> tuple[int, object, tuple[tuple[str, bytes], ...]]:
    """One fleet step entry in a bitwise-comparable form, its result pinned
    to the fleet binding's ``SteppableStepResult`` key contract."""
    result = entry.get("result")
    assert result is not None, "every step of these fixtures succeeds"
    timestamp, floats = step_result_bits(result, include_reactive_power=True)
    return (entry["bldg_id"], timestamp, floats)


def step_keys(fleet: SteppableFleet) -> list[tuple[int, object, tuple[tuple[str, bytes], ...]]]:
    return [entry_key(entry) for entry in fleet.step()]


def hvac_free_hpxml_text() -> str:
    """The base home with its HVAC system removed: a free-floating home
    whose electric response is governed by defaults-carried ZIP rows alone.
    ``enable_zip_voltage=False`` rewrites every defaults-carried primary
    equipment row to constant power (including gas-furnace blower and
    gas-boiler pump rows), while hard-coded secondary motor rows
    (``FAN_MOTOR_ZIP``/``LOOP_PUMP_ZIP`` on electric HVAC, AC, and heat
    pumps) and direct resistive deep-sag physics remain outside the defaults
    table."""
    text = BASE_HPXML.read_text()
    stripped = re.sub(r"<HVAC>.*?</HVAC>", "", text, flags=re.S)
    assert stripped != text, "the fixture declares an HVAC system"
    return stripped


def batch_fleet(*, enable_zip_voltage: bool = True) -> SteppableFleet:
    return SteppableFleet.from_hpxml_batch(
        [ParsedHpxml.from_text(hvac_free_hpxml_text())],
        str(DENVER_EPW),
        start_time=BATCH_START,
        duration=3600,
        enable_zip_voltage=enable_zip_voltage,
    )
