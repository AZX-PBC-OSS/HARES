"""Shared control-signal validation and HELICS publication metadata.

Both federates (the single-dwelling and the fleet) admit the same grid
signals against the same contract bands and attach the same unit metadata to
their publications, so the boundary constants, predicates, and validators
live here rather than in each orchestrator module.
"""

from __future__ import annotations

import logging
import math
from typing import Any

from hares._hares import MAX_TANK_THERMOSTAT_BAND_C

from ._helics import helics
from ._types import HelicsPublicationLike

# Per-unit voltage range guards: values outside [0.5, 1.5] pu are physically
# implausible for a connected grid and indicate a likely unit mismatch between
# the external federate (publishing in volts) and HARES (expecting per-unit).
VOLTAGE_PU_MIN = 0.5
VOLTAGE_PU_MAX = 1.5

# The price channel's companion topics: the channel carries the import
# price, the export price and the GHG intensity as three fields, one
# topic each (docs/cosim.md's subscription table). The companions ride
# the price topic's presence: they register beside it at these names
# unless the caller names others explicitly.
DEFAULT_EXPORT_PRICE_TOPIC = "grid/export_price"
DEFAULT_GHG_INTENSITY_TOPIC = "grid/ghg_intensity"

# Grid-frequency range guard: values outside [40, 80] Hz are not grid
# frequencies a premise simulation should be fed and indicate a likely unit
# mismatch or corruption. The band mirrors the engine setter's admitted band
# (both nominal frequencies' governing event ranges with transient headroom).
FREQUENCY_HZ_MIN = 40.0
FREQUENCY_HZ_MAX = 80.0

# Control signal value range guards.
# These Python-level guards mirror the Rust layer's validate_numeric_bounds()
# ranges so that out-of-range values produce a diagnostic warning at the HELICS
# boundary before deserialization, consistent with the Rust rejection in
# apply_control(). Mismatched ranges produce inconsistent diagnostics (valid
# per Python, rejected per Rust with no boundary warning).
#   ThermalSetpoint.heating_setpoint_c: [-50, 100] degC  (Rust: [-50, 100])
#   ThermalSetpoint.cooling_setpoint_c: [0, 60] degC      (Rust: [0, 60])
#   ThermalSetpoint.deadband_c: [0, MAX_TANK_THERMOSTAT_BAND_C] degC, the range
#     of some thermostat class, and only with a named setpoint (Rust:
#     validate_thermal_setpoint_deadband; the device then holds it to its
#     own class)
#   DutyCycle.on_fraction: [0, 1]
#   PowerSetpoint.active_power_w: finite only (Rust: finite only)
THERMAL_SETPOINT_HEAT_MIN_C = -50.0
THERMAL_SETPOINT_HEAT_MAX_C = 100.0
THERMAL_SETPOINT_COOL_MIN_C = 0.0
THERMAL_SETPOINT_COOL_MAX_C = 60.0

# DutyCycle on_fraction must be in [0, 1].
DUTY_CYCLE_ON_FRACTION_MIN = 0.0
DUTY_CYCLE_ON_FRACTION_MAX = 1.0

# Number of consecutive timesteps a subscription can go without receiving
# data before a stale-subscription warning is emitted.
STALE_SUBSCRIPTION_THRESHOLD = 10


def voltage_pu_admitted(voltage_pu: float) -> bool:
    """The contract's admitted voltage set (docs/cosim.md): exactly ``0.0``
    is the utility-outage signal (``Dwelling.set_grid_voltage(0.0)``'s own
    value, the only way an outage enters the engine through the topic), and
    a finite value in ``[VOLTAGE_PU_MIN, VOLTAGE_PU_MAX]`` pu is a connected
    grid voltage, the band brownout sags live in. Everything else - a
    negative value, a value in ``(0.0, 0.5)`` below the band floor, a value
    above ``VOLTAGE_PU_MAX``, or a non-finite value - is refused.

    Finiteness is checked explicitly: a NaN fails ``voltage_pu < 0.5`` and
    ``voltage_pu > 1.5`` alike (every IEEE comparison against a NaN is
    false), so the range comparison alone would admit it.
    """
    return voltage_pu == 0.0 or (
        math.isfinite(voltage_pu) and VOLTAGE_PU_MIN <= voltage_pu <= VOLTAGE_PU_MAX
    )


def frequency_hz_admitted(frequency_hz: float) -> bool:
    """The engine setter's admitted grid-frequency band, ``[40, 80]`` Hz.

    Finiteness is checked explicitly: a NaN fails both range comparisons
    (every IEEE comparison against a NaN is false), so the band comparison
    alone would admit it.
    """
    return (
        math.isfinite(frequency_hz)
        and FREQUENCY_HZ_MIN <= frequency_hz <= FREQUENCY_HZ_MAX
    )


def _validate_thermal_setpoint_band(
    signal_body: dict[str, Any],
    equipment: str,
    logger: logging.Logger,
) -> int:
    """Flag a ThermalSetpoint deadband outside the thermostat band range or
    carried without a named setpoint. Returns the count of flagged fields.

    A coarse screen: the boundary (here and in the fleet federate) does not
    know the target's thermostat class, so it holds a band to the widest
    class's range, a storage tank's. A band inside that range but outside
    the target's own class (a 20 C band on a furnace) passes here and is
    refused by the equipment, counted in the dwelling's
    ``rejected_control_signals``; ``Dwelling.thermostat_band_range`` gives
    a target's own range."""
    val = signal_body.get("deadband_c")
    if val is None:
        return 0
    try:
        v = float(val)
    except (TypeError, ValueError):
        logger.warning(
            "Control signal 'ThermalSetpoint' deadband_c for equipment '%s' is not a number: %r",
            equipment,
            val,
        )
        return 1
    if not math.isfinite(v) or v < 0.0 or v > MAX_TANK_THERMOSTAT_BAND_C:
        logger.warning(
            "Control signal 'ThermalSetpoint' deadband_c for equipment '%s' = %r outside range "
            "[0, %g] °C",
            equipment,
            v,
            MAX_TANK_THERMOSTAT_BAND_C,
        )
        return 1
    if (
        signal_body.get("heating_setpoint_c") is None
        and signal_body.get("cooling_setpoint_c") is None
    ):
        logger.warning(
            "Control signal 'ThermalSetpoint' for equipment '%s' carries deadband_c %r but names "
            "no setpoint; the release form carries no deadband",
            equipment,
            v,
        )
        return 1
    return 0


def validate_control_signal(
    signal_body: dict[str, Any],
    equipment: str,
    logger: logging.Logger,
) -> int:
    """Validate control signal dict values at the HELICS boundary.

    Returns the count of clamped/flagged fields (0 if all values pass).
    """
    signal_type: str = signal_body.get("type", "")
    clamped = 0

    if signal_type == "ThermalSetpoint":
        for field, label, lo, hi in [
            (
                "heating_setpoint_c",
                "heating_setpoint_c",
                THERMAL_SETPOINT_HEAT_MIN_C,
                THERMAL_SETPOINT_HEAT_MAX_C,
            ),
            (
                "cooling_setpoint_c",
                "cooling_setpoint_c",
                THERMAL_SETPOINT_COOL_MIN_C,
                THERMAL_SETPOINT_COOL_MAX_C,
            ),
        ]:
            val = signal_body.get(field)
            if val is not None:
                try:
                    v = float(val)
                except (TypeError, ValueError):
                    clamped += 1
                    logger.warning(
                        "Control signal '%s' %s for equipment '%s' is not a number: %r; "
                        "expected [%.0f, %.0f] °C",
                        signal_type,
                        label,
                        equipment,
                        val,
                        lo,
                        hi,
                    )
                    continue
                if not math.isfinite(v) or v < lo or v > hi:
                    clamped += 1
                    logger.warning(
                        "Control signal '%s' %s for equipment '%s' = %.1f "
                        "outside range [%.0f, %.0f] °C",
                        signal_type,
                        label,
                        equipment,
                        v,
                        lo,
                        hi,
                    )
        clamped += _validate_thermal_setpoint_band(signal_body, equipment, logger)
    elif signal_type == "DutyCycle":
        val = signal_body.get("on_fraction")
        if val is not None:
            try:
                v = float(val)
            except (TypeError, ValueError):
                clamped += 1
                logger.warning(
                    "Control signal '%s' on_fraction for equipment '%s' is not a number: %r; "
                    "expected [%.1f, %.1f]",
                    signal_type,
                    equipment,
                    val,
                    DUTY_CYCLE_ON_FRACTION_MIN,
                    DUTY_CYCLE_ON_FRACTION_MAX,
                )
            else:
                if (
                    not math.isfinite(v)
                    or v < DUTY_CYCLE_ON_FRACTION_MIN
                    or v > DUTY_CYCLE_ON_FRACTION_MAX
                ):
                    clamped += 1
                    logger.warning(
                        "Control signal '%s' on_fraction for equipment '%s' = %.3f "
                        "outside range [%.1f, %.1f]",
                        signal_type,
                        equipment,
                        v,
                        DUTY_CYCLE_ON_FRACTION_MIN,
                        DUTY_CYCLE_ON_FRACTION_MAX,
                    )
    elif signal_type == "PowerSetpoint":
        val = signal_body.get("active_power_w")
        if val is not None:
            try:
                v = float(val)
            except (TypeError, ValueError):
                clamped += 1
                logger.warning(
                    "Control signal '%s' active_power_w for equipment '%s' is not a number: %r",
                    signal_type,
                    equipment,
                    val,
                )
            else:
                if not math.isfinite(v):
                    clamped += 1
                    logger.warning(
                        "Control signal '%s' active_power_w for equipment '%s' = %.2f "
                        "is not finite",
                        signal_type,
                        equipment,
                        v,
                    )

    return clamped


def set_publication_info(pub: HelicsPublicationLike, info: str) -> None:
    """Attach unit metadata to a HELICS publication via ``setInfo()``.

    HELICS ``setInfo()`` stores an arbitrary string that external federates can
    retrieve with ``helicsPublicationGetInfo()`` / ``helicsInputGetInfo()`` at
    the subscription side, so downstream consumers can query expected units
    programmatically rather than inferring them from the publication key.

    Calling ``setInfo()`` is a best-effort metadata operation: if the HELICS
    bindings do not expose the API (unusual but possible with older wrappers),
    the call is silently skipped.
    """
    try:
        if hasattr(pub, "set_info"):
            pub.set_info(info)
        elif hasattr(helics, "helicsPublicationSetInfo"):
            helics.helicsPublicationSetInfo(pub, info)
    except Exception:  # noqa: BLE001 - best-effort metadata; older wrappers may not expose the API
        pass
