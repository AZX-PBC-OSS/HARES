"""The OCHRE weather adapter's hold: the moved zero-order weather hold.

The engine carries no per-field resampling overrides; OCHRE comparisons read
weather this adapter has already held. These tests pin the hold's shape and
its exact bytes against the pinned SHA-256 digests, so the adapter and the
Rust held-weather helper cannot drift apart.
"""

from __future__ import annotations

import hashlib
from pathlib import Path

import pytest

from hares.adapters.ochre import hold_weather

ROOT = Path(__file__).resolve().parents[2]
DENVER_EPW = ROOT / "data" / "examples" / "USA_CO_Denver.epw"


def _sha256(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def test_hold_weather_holds_each_hour() -> None:
    """Denver's weather held at 900 s: header lines 1 to 7 byte-equal to the
    source, four records per hour, and minutes 15, 30, 45, 60. The hour's
    value occupies the records stamped from coverage start plus 30 minutes
    to the next hour's coverage start plus 30 minutes: the block's second
    half carries the hour's own record in every field but the minute, and
    the block's first half carries the previous hour's record (the file's
    first half hour carries the first record's value, OCHRE's own
    backfill of the first row)."""
    source = DENVER_EPW
    source_lines = source.read_text(encoding="utf-8").splitlines()

    held_lines = hold_weather(source, 900).splitlines()

    # Header lines 1 to 7 byte-equal.
    assert held_lines[:7] == source_lines[:7]

    # Line 8 states four records per hour; the rest of the line is the
    # source's.
    held_data_periods = held_lines[7].split(",")
    source_data_periods = source_lines[7].split(",")
    assert held_data_periods[0] == "DATA PERIODS"
    assert held_data_periods[2] == "4"
    assert held_data_periods[:2] == source_data_periods[:2]
    assert held_data_periods[3:] == source_data_periods[3:]

    # 8760 hourly records held four times.
    assert len(held_lines) == 8 + len(source_lines[8:]) * 4

    # The block's second half (minutes 45 and 60) carries the hour's own
    # record in every field but the minute; the first half (minutes 15 and
    # 30) carries the previous hour's record, the file's first half hour
    # the first record's value.
    for hour, source_line in enumerate(source_lines[8:]):
        source_fields = source_line.split(",")
        previous_fields = (
            source_lines[8 + hour - 1].split(",") if hour > 0 else source_fields
        )
        for sub in range(4):
            held_fields = held_lines[8 + hour * 4 + sub].split(",")
            assert held_fields[:4] == source_fields[:4]
            assert held_fields[4] == str((sub + 1) * 15)
            minute = (sub + 1) * 15
            value_source = source_fields if minute > 30 else previous_fields
            assert held_fields[5:] == value_source[5:]


def test_hold_weather_60s_matches_the_pinned_digest() -> None:
    assert (
        _sha256(hold_weather(DENVER_EPW, 60))
        == "fc3e0812268fef232aa77c765ccc3041755ec39472f1c22c88036750a680caaf"
    )


def test_hold_weather_900s_matches_the_pinned_digest() -> None:
    assert (
        _sha256(hold_weather(DENVER_EPW, 900))
        == "bd3bf42c5a2cfd7b97fe3738bb6e90d5b84f3a45793f1437d5271862a40f410c"
    )


def test_hold_weather_is_deterministic() -> None:
    assert hold_weather(DENVER_EPW, 900) == hold_weather(DENVER_EPW, 900)


def test_hold_weather_rejects_a_non_hourly_source(tmp_path: Path) -> None:
    """A source that is not hourly (here: one already held at 900 s) is an
    error, not a second hold compounding the first."""
    once = tmp_path / "once.epw"
    once.write_text(hold_weather(DENVER_EPW, 900), encoding="utf-8")
    with pytest.raises(ValueError, match="must be hourly"):
        hold_weather(once, 900)
