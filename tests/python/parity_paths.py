"""Shared path resolution for the parity corpus tooling.

Every parity fixture shares the canonical hourly weather file
``data/examples/USA_CO_Denver.epw`` unless the fixture carries its own
``weather.epw`` override.
"""

from __future__ import annotations

from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FIXTURE_ROOT = ROOT / "tests" / "fixtures" / "parity"
SHARED_WEATHER_EPW = ROOT / "data" / "examples" / "USA_CO_Denver.epw"
WEATHER_OVERRIDE_FILENAME = "weather.epw"


def fixture_weather_epw(fixture_dir: Path) -> Path:
    """Return the fixture's own weather file when it overrides the shared one."""
    override_epw = fixture_dir / WEATHER_OVERRIDE_FILENAME
    return override_epw if override_epw.is_file() else SHARED_WEATHER_EPW
