"""Shared paths and fixtures for the SteppableFleet test modules."""

from __future__ import annotations

import re
import struct
from pathlib import Path

from hares import ParsedHpxml, SteppableFleet
from hares._hares_types import FleetStepEntry

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "data" / "examples"
BASE_HPXML = ROOT / "tests" / "fixtures" / "hpxml" / "ochre_samples" / "base.xml"
BEOPT_HPXML = EXAMPLES / "BEopt_example.xml"
BEOPT_SCHEDULE = EXAMPLES / "BEopt_example_schedule.csv"
DENVER_EPW = EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw"
PACKAGED_DEFAULTS = ROOT / "python" / "hares" / "defaults"

BATCH_VOLTAGES = (0.95, 1.00, 1.05)
BATCH_START = "2019-01-01T00:00:00"


def entry_key(entry: FleetStepEntry) -> tuple[int, object, tuple[tuple[str, bytes], ...]]:
    """One step entry in a bitwise-comparable form: every float as its
    IEEE-754 bytes, so signed zero and every ULP are distinguished, not
    just ``==``-equal."""
    result = entry.get("result")
    assert result is not None, "every step of these fixtures succeeds"
    floats = tuple(
        sorted(
            (key, struct.pack("<d", value))
            for key, value in result.items()
            if isinstance(value, float)
        )
    )
    return (entry["bldg_id"], result["timestamp"], floats)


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
