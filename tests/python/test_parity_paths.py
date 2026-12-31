"""Behavioral tests for shared parity weather path resolution."""

from __future__ import annotations

from pathlib import Path

import pytest
from parity_paths import SHARED_WEATHER_EPW, fixture_weather_epw


def test_absent_override_uses_the_shared_canonical_source(tmp_path: Path) -> None:
    assert fixture_weather_epw(tmp_path) == SHARED_WEATHER_EPW


def test_regular_file_override_takes_precedence(tmp_path: Path) -> None:
    override = tmp_path / "weather.epw"
    override.write_text("case-local weather", encoding="utf-8")
    assert fixture_weather_epw(tmp_path) == override


def test_directory_override_fails_closed_naming_the_fixture(tmp_path: Path) -> None:
    fixture = tmp_path / "broken_fixture"
    (fixture / "weather.epw").mkdir(parents=True)
    with pytest.raises(ValueError) as excinfo:
        fixture_weather_epw(fixture)
    message = str(excinfo.value)
    assert "broken_fixture" in message
    assert "weather.epw" in message
    assert "not a regular file" in message
    assert "directory" in message


def test_dangling_symlink_override_fails_closed_naming_the_fixture(
    tmp_path: Path,
) -> None:
    fixture = tmp_path / "broken_fixture"
    fixture.mkdir()
    (fixture / "weather.epw").symlink_to(fixture / "missing.epw")
    with pytest.raises(ValueError) as excinfo:
        fixture_weather_epw(fixture)
    message = str(excinfo.value)
    assert "broken_fixture" in message
    assert "weather.epw" in message
    assert "not a regular file" in message
    assert "dangling symbolic link" in message
