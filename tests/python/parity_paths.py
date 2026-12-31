"""Shared path resolution for the parity corpus tooling.

Every parity fixture shares the canonical hourly weather file
``data/examples/USA_CO_Denver.epw`` unless the fixture carries its own
``weather.epw`` override. An override path that exists but is not a regular
file (including a directory or dangling symbolic link) fails closed instead of
falling back to the shared file.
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
    try:
        override_epw.lstat()
    except FileNotFoundError:
        return SHARED_WEATHER_EPW
    except OSError as err:
        raise ValueError(
            f"fixture {fixture_dir}: cannot inspect weather override {override_epw}: {err}"
        ) from err
    if override_epw.is_file():
        return override_epw
    if override_epw.is_dir():
        reason = "directory"
    elif override_epw.is_symlink() and not override_epw.exists():
        reason = "dangling symbolic link"
    else:
        reason = "special file"
    raise ValueError(
        f"fixture {fixture_dir}: weather override {override_epw} "
        f"is not a regular file ({reason})"
    )
