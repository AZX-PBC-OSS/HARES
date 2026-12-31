#!/usr/bin/env python3
"""Explicit per-mode output channel contracts for HARES and EnergyPlus.

Both engines must receive the same logical output request for a benchmark
mode. This module is the single source of truth for that mapping: the HARES
report verbosity, the EnergyPlus IDF output objects, the logical annual and
timestep channels used by later extraction, and the HARES report columns the
child must actually return.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Final

__all__ = [
    "ANNUAL_CHANNELS",
    "OUTPUT_MODE_SPECS",
    "TIMESTEP_CHANNELS",
    "OutputModeSpec",
    "output_mode_spec",
]

ANNUAL_CHANNELS: Final[tuple[str, ...]] = (
    "annual_total_electricity_kwh",
    "annual_net_electricity_kwh",
    "annual_pv_kwh",
    "annual_natural_gas_kwh",
    "annual_heating_delivered_kwh",
    "annual_cooling_delivered_kwh",
    "annual_dhw_kwh",
    "mean_indoor_temperature_c",
)

TIMESTEP_CHANNELS: Final[tuple[str, ...]] = (
    "total_electric_power_kw",
    "net_electric_power_kw",
    "pv_power_kw",
    "natural_gas_power_kw",
    "heating_delivered_kw",
    "cooling_delivered_kw",
    "dhw_power_kw",
    "mean_indoor_temperature_c",
)


def _variable(name: str, frequency: str) -> str:
    return f"Output:Variable,\n  *,\n  {name},\n  {frequency};\n"


def _meter(name: str, frequency: str) -> str:
    return f"Output:Meter,\n  {name},\n  {frequency};\n"


SQLITE_REQUEST: Final[str] = "Output:SQLite,\n  SimpleAndTabular;\n"

_ANNUAL_ENERGYPLUS_REQUESTS: Final[tuple[str, ...]] = (
    _meter("Electricity:Facility", "RunPeriod"),
    _meter("ElectricityProduced:Facility", "RunPeriod"),
    _meter("NaturalGas:Facility", "RunPeriod"),
    _meter("WaterSystems:Electricity", "RunPeriod"),
    _meter("WaterSystems:NaturalGas", "RunPeriod"),
    _variable("Zone Mean Air Temperature", "RunPeriod"),
    _variable("Zone Air System Sensible Heating Energy", "RunPeriod"),
    _variable("Zone Air System Sensible Cooling Energy", "RunPeriod"),
)

_TIMESTEP_ENERGYPLUS_REQUESTS: Final[tuple[str, ...]] = (
    _meter("Electricity:Facility", "Timestep"),
    _meter("ElectricityProduced:Facility", "Timestep"),
    _meter("NaturalGas:Facility", "Timestep"),
    _meter("WaterSystems:Electricity", "Timestep"),
    _meter("WaterSystems:NaturalGas", "Timestep"),
    _variable("Zone Mean Air Temperature", "Timestep"),
    _variable("Zone Air System Sensible Heating Rate", "Timestep"),
    _variable("Zone Air System Sensible Cooling Rate", "Timestep"),
)

_NATIVE_HARES_COLUMNS: Final[tuple[str, ...]] = (
    "Time",
    "Total Electric Power (kW)",
    "Temperature - Indoor (C)",
)
_COMMON_HAIRES_COLUMNS: Final[tuple[str, ...]] = (
    "Time",
    "Total Electric Power (kW)",
    "Total Gas Power (therms/hour)",
    "Outdoor Dry Bulb (C)",
    "Temperature - Indoor (C)",
    "HVAC Heating Delivered (W)",
    "HVAC Cooling Delivered (W)",
)


@dataclass(frozen=True, slots=True)
class OutputModeSpec:
    """One output mode's explicit request contract on both engines."""

    mode: str
    hares_verbosity: int
    sqlite: bool
    energyplus_requests: tuple[str, ...]
    annual_channels: tuple[str, ...]
    timestep_channels: tuple[str, ...]
    required_hares_columns: tuple[str, ...]


OUTPUT_MODE_SPECS: Final[dict[str, OutputModeSpec]] = {
    "native_default": OutputModeSpec(
        mode="native_default",
        hares_verbosity=0,
        sqlite=False,
        energyplus_requests=(),
        annual_channels=(),
        timestep_channels=(),
        required_hares_columns=_NATIVE_HARES_COLUMNS,
    ),
    "minimal_annual": OutputModeSpec(
        mode="minimal_annual",
        hares_verbosity=4,
        sqlite=True,
        energyplus_requests=_ANNUAL_ENERGYPLUS_REQUESTS,
        annual_channels=ANNUAL_CHANNELS,
        timestep_channels=(),
        required_hares_columns=_COMMON_HAIRES_COLUMNS,
    ),
    "annual_and_timestep": OutputModeSpec(
        mode="annual_and_timestep",
        hares_verbosity=4,
        sqlite=True,
        energyplus_requests=_ANNUAL_ENERGYPLUS_REQUESTS + _TIMESTEP_ENERGYPLUS_REQUESTS,
        annual_channels=ANNUAL_CHANNELS,
        timestep_channels=TIMESTEP_CHANNELS,
        required_hares_columns=_COMMON_HAIRES_COLUMNS,
    ),
}


def output_mode_spec(mode: str) -> OutputModeSpec:
    """Return the explicit request contract for *mode*, failing closed."""
    try:
        return OUTPUT_MODE_SPECS[mode]
    except KeyError as error:
        raise ValueError(f"unknown output_mode {mode!r}") from error
