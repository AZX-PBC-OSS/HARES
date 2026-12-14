"""The reference generator's validated cold-start tank pass-through.

The HPWH sibling fixture declares its tank temperature once, in
``[overrides]."Heat Pump Water Heater".initial_tank_temp_c``; the generator
reads the same entry HARES applies and hands it to OCHRE's native ``Water
Tank`` ``Initial Temperature (C)`` kwarg. These tests pin that the boundary
rejects a malformed premise instead of coercing it into a plausible tank
temperature.
"""

from __future__ import annotations

import pytest
from generate_parity_reference import _hpwh_initial_tank_temp_c


def test_absent_override_returns_none() -> None:
    assert _hpwh_initial_tank_temp_c({}, "fixture") is None
    assert _hpwh_initial_tank_temp_c({"Heat Pump Water Heater": {}}, "fixture") is None


def test_valid_temperature_is_returned_as_a_float() -> None:
    overrides = {"Heat Pump Water Heater": {"initial_tank_temp_c": 40}}
    assert _hpwh_initial_tank_temp_c(overrides, "fixture") == 40.0
    assert isinstance(_hpwh_initial_tank_temp_c(overrides, "fixture"), float)


@pytest.mark.parametrize(
    "value",
    [True, False, float("nan"), float("inf"), float("-inf"), "40.0"],
)
def test_invalid_temperature_fails_closed_naming_the_fixture_and_key(value: object) -> None:
    overrides = {"Heat Pump Water Heater": {"initial_tank_temp_c": value}}
    with pytest.raises(ValueError) as excinfo:
        _hpwh_initial_tank_temp_c(overrides, "cz4a_ashp_hpwh_active")
    message = str(excinfo.value)
    assert "cz4a_ashp_hpwh_active" in message
    assert "initial_tank_temp_c" in message
    # The invalid value itself is named, not swallowed.
    assert repr(value) in message
