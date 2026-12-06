"""HELICS single-dwelling co-simulation orchestrator.

Expected HELICS publication units
----------------------------------

All publication keys and their expected physical units:

``{prefix}{fed_name}/total_power_w``
    Active power in watts (W): the premise balance (import positive,
    export negative).

``{prefix}{fed_name}/reactive_power_var``
    Reactive power in volt-amperes reactive (var).

``{prefix}{fed_name}/grid_interchange_w``
    The grid interchange in watts (W): exactly 0.0 whenever the utility is
    out (the breaker is open), the meter's net flow otherwise. The feeder
    federate's demand channel reads THIS topic, never ``total_power_w``
    (the premise balance), whose islanded value is the island's internal
    imbalance.

``{prefix}{fed_name}/islanded``
    1.0 when the dwelling is islanded (the utility out, an on-site source
    holding the bus), 0.0 otherwise.

``{prefix}{fed_name}/bus_voltage_pu``
    The bus voltage in per-unit (pu) the dwelling's equipment sees.

``{prefix}{fed_name}/island_unserved_w`` and ``island_excess_w``
    The island's internal imbalance in watts (W): the load the island
    sources failed to cover / the surplus they cannot absorb. Both 0.0
    when not islanded.

``{prefix}{fed_name}/zone_{index}/temp_air_c``
    Zone indoor air temperature in degrees Celsius (degC).

``{prefix}{fed_name}/equipment_{index}/power_w``
    Per-equipment active power in watts (W).

``{prefix}{fed_name}/equipment_{index}/soc_pct``
    Per-equipment state of charge as a percentage (0-100). Equipment
    whose core output carries no SOC state publishes 0.0: the telemetry
    substitutes 0.0 for an absent SOC, so a non-storage topic's 0.0
    means "no SOC state", not "empty".

``{prefix}{fed_name}/equipment_{index}/operating_mode``
    Per-equipment operating mode as a numeric code (see ``OperatingMode`` in
    ``hares-types``).

``{prefix}{fed_name}/pv_generation_w``
    PV generation in watts (W), identified heuristically from equipment
    name and negative power.

Expected HELICS subscription units
-----------------------------------

``grid/voltage`` (or caller-provided topic)
    Grid voltage in per-unit (pu). The admitted set is the contract's
    (docs/cosim.md): exactly 0.0 is the utility-outage signal, and a
    finite value in [0.5, 1.5] pu is a connected grid voltage (the band
    brownout sags live in). Everything else - a negative value, a value
    in (0.0, 0.5) below the band floor, above 1.5, or a non-finite
    value - is refused: a value in absolute volts (e.g. 240) is out of
    range and will trigger a diagnostic warning. External federates
    must publish per-unit.

``grid/price`` (or caller-provided topic)
    Real-time electricity price in currency/kWh. A non-finite value is
    refused (never applied, counted); a negative value is a real
    scenario: it is warned, counted, and applied.

``grid/frequency`` (or caller-provided topic)
    Grid frequency in Hz. A finite value in [40, 80] Hz is applied (the
    band the engine's setter admits: both nominal frequencies' governing
    event ranges with transient headroom). A value out of range or
    non-finite triggers a diagnostic warning and is not applied; the
    dwelling keeps its last valid frequency. Without a frequency
    subscription the engine runs the declared service frequency (60 Hz
    by default).
"""

from __future__ import annotations

import argparse
import json
import logging
import math
import sys
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from datetime import datetime
from itertools import chain
from typing import Any, TypedDict

try:
    import helics
except ImportError as exc:  # pragma: no cover - exercised via import test
    raise ImportError(
        "HELICS not installed. Install with: pip install 'hares[helics]'"
    ) from exc

from hares import ControlSignal, SimulationConfig
from hares._hares import MAX_TANK_THERMOSTAT_BAND_C
from hares._hares import Dwelling as PyDwelling

from ._types import (
    HelicsFederateInfoLike,
    HelicsPublicationLike,
    HelicsSubscriptionLike,
    is_json_object,
)
from .federate import (
    DEFAULT_CONNECT_TIMEOUT_S,
    DEFAULT_GRANT_TIMEOUT_S,
    create_value_federate,
    enter_executing_mode_with_timeout,
    request_time_with_timeout,
    validate_timeout,
)

_LOG = logging.getLogger(__name__)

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

# Grid-frequency range guard: values outside [40, 80] Hz are not grid
# frequencies a premise simulation should be fed and indicate a likely unit
# mismatch or corruption. The band mirrors the engine setter's admitted band
# (both nominal frequencies' governing event ranges with transient headroom).
FREQUENCY_HZ_MIN = 40.0
FREQUENCY_HZ_MAX = 80.0


class HELICSDiagnostics(TypedDict):
    """Per-timestep HELICS diagnostic fields returned by ``get_diagnostic_row()``."""

    helics_voltage_valid: bool
    helics_frequency_valid: bool
    helics_price_valid: bool
    helics_control_clamped: int
    helics_range_violations_total: int
    helics_stale_subscription_count: int
    helics_update_mask: int

# Control signal value range guards.
# These Python-level guards mirror the Rust layer's validate_numeric_bounds()
# ranges so that out-of-range values produce a diagnostic warning at the HELICS
# boundary before deserialization, consistent with the Rust rejection in
# apply_control(). Mismatched ranges produce inconsistent diagnostics (valid
# per Python, rejected per Rust with no boundary warning).
#   ThermalSetpoint.heating_setpoint_c: [-50, 100] °C  (Rust: [-50, 100])
#   ThermalSetpoint.cooling_setpoint_c: [0, 60] °C      (Rust: [0, 60])
#   ThermalSetpoint.deadband_c: [0, MAX_TANK_THERMOSTAT_BAND_C] °C, the range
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


def handle_time_grant(requested: float, granted: float) -> bool:
    """Return ``True`` when the dwelling should advance model state on this grant.

    HELICS guarantees ``granted <= requested``.  In multi-rate co-simulations
    ``granted < requested`` indicates an intermediate grant from a faster
    federate — the caller should publish current results without stepping and
    re-request the same ``requested`` time.

    ``HELICS_TIME_MAXTIME`` is the documented HELICS sentinel for federation
    termination (``helicsFederateRequestTime`` returns it when the federation
    has been terminated). It is recognised as an expected, handled condition —
    not an invariant violation.

    The sentinel is sound only because every request is horizon-bounded or
    exactly the sentinel itself: the stepping loops request a step's exit
    time (the run's horizon bounds those at seconds to days), and the only
    request above the horizon is the completion handshake's
    ``HELICS_TIME_MAXTIME``. HELICS 3.7.0 clamps every grant at or above
    its termination-time threshold (``HELICS_TIME_MAXTIME / 2``) up to
    ``HELICS_TIME_MAXTIME`` on the C return path, so a bare large request
    inside that clamping window would have a legitimate grant returned as
    the sentinel and read here as a federation termination. A bare large
    time is never requested: a request is a step's exit time or exactly
    ``HELICS_TIME_MAXTIME``.

    ``granted > requested`` with a non-sentinel value is a HELICS invariant
    violation that the HELICS runtime should prevent — if it occurs, step
    anyway and log a warning.
    """
    if granted >= helics.HELICS_TIME_MAXTIME:
        _LOG.warning(
            "HELICS federation terminated prematurely; requested=%.1f, granted=HELICS_TIME_MAXTIME",
            requested,
        )
        return True
    if granted > requested:
        _LOG.warning(
            "HELICS invariant violation: granted %.3f > requested %.3f",
            granted,
            requested,
        )
        return True
    if granted < requested:
        _LOG.info(
            "Multi-rate grant: requested=%.1fs granted=%.1fs delta=%.1fs",
            requested,
            granted,
            requested - granted,
        )
        return False
    return True


def set_publication_info(pub: HelicsPublicationLike, info: str) -> None:
    """Attach unit metadata to a HELICS publication via ``setInfo()``.

    HELICS ``setInfo()`` stores an arbitrary string that external federates can
    retrieve with ``helicsPublicationGetInfo()`` / ``helicsInputGetInfo()`` at
    the subscription side, so downstream consumers can query expected units
    programmatically rather than inferring them from the publication key.

    Calling ``setInfo()`` is a best-effort metadata operation — if the HELICS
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


@dataclass(frozen=True, slots=True)
class HELICSPublicationConfig:
    key: str
    type: str = "double"


@dataclass(frozen=True, slots=True)
class HELICSSubscriptionConfig:
    key: str
    type: str = "double"


class HELICSDwelling:
    """Wrap a single ``PyDwelling`` with HELICS federate lifecycle management.

    All federates must use the same time period for correct data exchange.
    HELICS does not enforce period alignment — it grants time at the minimum
    period across all federates. Mismatched periods cause silent data
    misalignment: the slower federate publishes data at unintended times.

    Args:
        dwelling: Initialized ``PyDwelling`` instance.
        fed_name: Unique name for this federate in the HELICS federation.
        broker_address: Broker address (host or host:port or tcp://host:port);
            the broker's name for an in-process core (``"inproc"``).
        core_type: HELICS core transport (e.g. ``"zmq"``).
        time_offset_s: HELICS time offset in seconds.  Use a positive offset
            (e.g. ``1.0``) so that this federate steps *after* an aggregator
            federate at the same granted time, allowing the aggregator to
            publish control signals before the dwelling reads them.
        connect_timeout_s: Wall-clock seconds allowed for broker registration
            and for entering executing mode.  A stale or unreachable broker
            raises within this budget instead of hanging indefinitely.
        grant_timeout_s: Wall-clock seconds allowed for each HELICS time
            grant.  A stalled peer federate raises ``TimeoutError`` instead of
            blocking ``run()`` forever.
    """

    def __init__(
        self,
        dwelling: PyDwelling,
        fed_name: str,
        broker_address: str = "localhost",
        core_type: str = "zmq",
        time_offset_s: float = 0.0,
        connect_timeout_s: float = DEFAULT_CONNECT_TIMEOUT_S,
        grant_timeout_s: float = DEFAULT_GRANT_TIMEOUT_S,
        max_time_drift_tolerance_s: float | None = None,
    ) -> None:
        self._dwelling = dwelling
        self._fed_name = fed_name
        self._broker_address = broker_address
        self._core_type = core_type
        self._time_offset_s = time_offset_s
        self._connect_timeout_s = validate_timeout(connect_timeout_s, "connect_timeout_s")
        self._grant_timeout_s = validate_timeout(grant_timeout_s, "grant_timeout_s")

        self._start_time, self._period_s = self._peek_timing(dwelling)
        _LOG.info(
            "HELICS federate %s period %.1fs derived from dwelling timesteps",
            fed_name,
            self._period_s,
        )

        self._fed = create_value_federate(
            fed_name, core_type, broker_address, self._connect_timeout_s, self._federate_info
        )

        self._set_flag(helics.HELICS_FLAG_TERMINATE_ON_ERROR, True)

        self._pub_power: HelicsPublicationLike | None = None
        self._pub_reactive: HelicsPublicationLike | None = None
        self._pub_interchange: HelicsPublicationLike | None = None
        self._pub_islanded: HelicsPublicationLike | None = None
        self._pub_bus_voltage: HelicsPublicationLike | None = None
        self._pub_unserved: HelicsPublicationLike | None = None
        self._pub_excess: HelicsPublicationLike | None = None
        self._sub_voltage: HelicsSubscriptionLike | None = None
        self._sub_control: HelicsSubscriptionLike | None = None
        self._sub_price: HelicsSubscriptionLike | None = None
        self._sub_export_price: HelicsSubscriptionLike | None = None
        self._sub_ghg_intensity: HelicsSubscriptionLike | None = None
        self._sub_frequency: HelicsSubscriptionLike | None = None

        self._pub_zone_temp: list[HelicsPublicationLike] = []
        self._pub_equipment_power: list[HelicsPublicationLike] = []
        self._pub_equipment_soc: list[HelicsPublicationLike] = []
        self._pub_equipment_mode: list[HelicsPublicationLike] = []
        self._pub_pv_generation: HelicsPublicationLike | None = None

        self._publication_configs: list[HELICSPublicationConfig] = []
        self._subscription_configs: list[HELICSSubscriptionConfig] = []
        self._finalized = False
        # The finished run's result, set when the stepping loop runs to its
        # end and finalises the dwelling through ``finish()``.
        self._run_result: Any = None
        self._federation_terminated = False
        self._last_voltage_out_of_range = False
        self._last_price_negative = False
        self._last_price_non_finite = False
        self._last_frequency_out_of_range = False
        self._control_clamped = 0
        self._range_violations_total = 0
        self._stale_counts: dict[str, int] = {}
        self._update_mask: int = 0
        self._stale_subscription_count: int = 0
        self._required_publication_keys: set[str] = set()
        self._required_subscription_keys: set[str] = set()

        self._max_time_drift_tolerance_s = max_time_drift_tolerance_s
        self._step_index = 0
        self._time_drift_cumulative_s = 0.0

    def register_publications(
        self,
        prefix: str = "",
        required_keys: set[str] | None = None,
    ) -> list[HELICSPublicationConfig]:
        """Register typed double publications and return config metadata.

        HELICS prepends the federate name to every local publication name, so
        the name passed to ``register_publication`` must omit ``fed_name`` --
        passing the fully-qualified key here would register
        ``fed_name/fed_name/...`` instead of ``fed_name/...``.

        The ``prefix`` is a namespace prepended to the *config* key returned
        to callers (e.g. ``"grid/"``), not to the local publication name.

        Args:
            prefix: Namespace prepended to each returned config key.
            required_keys: Optional set of fully-qualified publication keys that
                must be registered. After entering execution mode, any missing
                required key is logged as an error.
        """
        power_name = "total_power_w"
        reactive_name = "reactive_power_var"
        interchange_name = "grid_interchange_w"
        islanded_name = "islanded"
        bus_voltage_name = "bus_voltage_pu"
        unserved_name = "island_unserved_w"
        excess_name = "island_excess_w"

        self._pub_power = self._fed.register_publication(power_name, "double")
        self._pub_reactive = self._fed.register_publication(reactive_name, "double")
        self._pub_interchange = self._fed.register_publication(interchange_name, "double")
        self._pub_islanded = self._fed.register_publication(islanded_name, "double")
        self._pub_bus_voltage = self._fed.register_publication(bus_voltage_name, "double")
        self._pub_unserved = self._fed.register_publication(unserved_name, "double")
        self._pub_excess = self._fed.register_publication(excess_name, "double")

        set_publication_info(self._pub_power, "units=W")
        set_publication_info(self._pub_reactive, "units=VAR")
        set_publication_info(self._pub_interchange, "units=W")
        set_publication_info(self._pub_islanded, "units=flag")
        set_publication_info(self._pub_bus_voltage, "units=pu")
        set_publication_info(self._pub_unserved, "units=W")
        set_publication_info(self._pub_excess, "units=W")

        configs: list[HELICSPublicationConfig] = [
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{power_name}"),
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{reactive_name}"),
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{interchange_name}"),
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{islanded_name}"),
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{bus_voltage_name}"),
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{unserved_name}"),
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{excess_name}"),
        ]

        # Zone temperature publications
        zonedata = self._dwelling.telemetry().zone()
        zone_names: list[str] = list(zonedata.get("names", []))
        self._pub_zone_temp = []
        for zi in range(len(zone_names)):
            key = f"zone_{zi}/temp_air_c"
            pub = self._fed.register_publication(key, "double")
            set_publication_info(pub, "units=degC")
            self._pub_zone_temp.append(pub)
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{key}"))

        # Per-equipment publications: power, SOC, operating mode
        equipdata = self._dwelling.telemetry().equipment()
        equip_names: list[str] = list(equipdata.get("names", []))
        self._pub_equipment_power = []
        self._pub_equipment_soc = []
        self._pub_equipment_mode = []
        for ei in range(len(equip_names)):
            power_key = f"equipment_{ei}/power_w"
            soc_key = f"equipment_{ei}/soc_pct"
            mode_key = f"equipment_{ei}/operating_mode"

            pub_power = self._fed.register_publication(power_key, "double")
            set_publication_info(pub_power, "units=W")
            self._pub_equipment_power.append(pub_power)
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{power_key}"))

            pub_soc = self._fed.register_publication(soc_key, "double")
            set_publication_info(pub_soc, "units=pct")
            self._pub_equipment_soc.append(pub_soc)
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{soc_key}"))

            pub_mode = self._fed.register_publication(mode_key, "double")
            set_publication_info(pub_mode, "units=enum")
            self._pub_equipment_mode.append(pub_mode)
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{mode_key}"))

        # PV generation publication
        pv_key = "pv_generation_w"
        self._pub_pv_generation = self._fed.register_publication(pv_key, "double")
        set_publication_info(self._pub_pv_generation, "units=W")
        configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{pv_key}"))

        self._publication_configs = configs
        if required_keys is not None:
            self._required_publication_keys = set(required_keys)
        _LOG.info(
            "HELICS federate %s registered %d publications: %s",
            self._fed_name,
            len(configs),
            [c.key for c in configs],
        )
        return list(self._publication_configs)

    def register_subscriptions(
        self,
        voltage_topic: str | None = None,
        control_topic: str | None = None,
        price_topic: str | None = None,
        export_price_topic: str | None = None,
        ghg_intensity_topic: str | None = None,
        frequency_topic: str | None = None,
        required_keys: set[str] | None = None,
    ) -> list[HELICSSubscriptionConfig]:
        """Register subscriptions for grid voltage, controls, price, and frequency.

        Args:
            voltage_topic: HELICS topic for grid voltage (per-unit).
            control_topic: HELICS topic for JSON control messages.
            price_topic: HELICS topic for real-time electricity price.
            export_price_topic: HELICS topic for the export (sell-back)
                price. Registered beside ``price_topic`` at
                ``grid/export_price`` unless the caller names another;
                the price channel's three fields share one presence.
            ghg_intensity_topic: HELICS topic for the grid's carbon
                intensity (kg CO2e/kWh). Registered beside
                ``price_topic`` at ``grid/ghg_intensity`` unless the
                caller names another.
            frequency_topic: HELICS topic for grid frequency (Hz).
            required_keys: Optional set of fully-qualified subscription keys that
                must be registered. After entering execution mode, any missing
                required key is logged as an error.
        """
        # Re-registration replaces the channel set, so omitted topics must not
        # leave handles that disagree with the new configuration list.
        self._sub_voltage = None
        self._sub_control = None
        self._sub_price = None
        self._sub_export_price = None
        self._sub_ghg_intensity = None
        self._sub_frequency = None
        configs: list[HELICSSubscriptionConfig] = []

        if voltage_topic is not None:
            self._sub_voltage = self._fed.register_subscription(voltage_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=voltage_topic, type="double"))

        if control_topic is not None:
            self._sub_control = self._fed.register_subscription(control_topic, "string")
            configs.append(HELICSSubscriptionConfig(key=control_topic, type="string"))

        if price_topic is not None:
            self._sub_price = self._fed.register_subscription(price_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=price_topic, type="double"))
            export_topic = export_price_topic or DEFAULT_EXPORT_PRICE_TOPIC
            self._sub_export_price = self._fed.register_subscription(export_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=export_topic, type="double"))
            ghg_topic = ghg_intensity_topic or DEFAULT_GHG_INTENSITY_TOPIC
            self._sub_ghg_intensity = self._fed.register_subscription(ghg_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=ghg_topic, type="double"))
        else:
            self._sub_export_price = None
            self._sub_ghg_intensity = None

        if frequency_topic is not None:
            self._sub_frequency = self._fed.register_subscription(frequency_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=frequency_topic, type="double"))

        self._subscription_configs = configs
        if required_keys is not None:
            self._required_subscription_keys = set(required_keys)
        _LOG.info(
            "HELICS federate %s registered %d subscriptions: %s",
            self._fed_name,
            len(configs),
            [c.key for c in configs],
        )
        return list(self._subscription_configs)

    def run(self) -> None:
        """Run HELICS-coupled stepping loop until dwelling timesteps are exhausted.

        Each dwelling timestep at ``start_time + n * period`` represents the
        state *before* ``step()`` advances it to ``start_time + (n+1) * period``.
        The HELICS time to request for that step is therefore the *exit* time
        of the interval (``(n+1) * period``), not the timestep's own entry
        time -- a federate is already at simulation time 0 immediately after
        ``enter_executing_mode()``, and HELICS never re-grants a time at or
        before the federate's current time, so requesting entry time 0 for
        the first step would be granted the *next* period boundary instead,
        silently shifting every subsequent request one period late.
        """
        try:
            if self._pub_power is None or self._pub_reactive is None:
                raise RuntimeError(
                    "Publications are not registered; call register_publications() first"
                )

            self._enter_executing_mode()
            self._verify_registration_completeness()
            self._verify_helics_counts()
            self._step_index = 0
            self._time_drift_cumulative_s = 0.0
            for timestamp in self._timesteps:
                exit_time_s = (timestamp - self._start_time).total_seconds() + self._period_s
                granted = self._request_time(exit_time_s)
                while not handle_time_grant(exit_time_s, granted):
                    self._publish_results()
                    granted = self._request_time(exit_time_s)
                # The sentinel is sound because every request above is a
                # horizon-bounded exit time: HELICS 3.7.0 clamps grants at
                # or above HELICS_TIME_MAXTIME / 2 up to
                # HELICS_TIME_MAXTIME, so a bare large request would land
                # here disguised as a federation termination.
                if granted >= helics.HELICS_TIME_MAXTIME:
                    self._federation_terminated = True
                    break
                step_drift = abs(granted - exit_time_s)
                self._time_drift_cumulative_s += step_drift
                self._step_index += 1
                if self._step_index % 1000 == 0:
                    _LOG.info(
                        "Time drift at step %d: %.9f seconds",
                        self._step_index,
                        self._time_drift_cumulative_s,
                    )
                if (
                    self._max_time_drift_tolerance_s is not None
                    and self._time_drift_cumulative_s > self._max_time_drift_tolerance_s
                ):
                    raise RuntimeError(
                        f"Time drift {self._time_drift_cumulative_s:.9f}s "
                        f"exceeds tolerance {self._max_time_drift_tolerance_s:.9f}s "
                        f"at step {self._step_index}"
                    )
                self._read_subscriptions()
                self._dwelling.step()
                self._publish_results()
            # The stepping loop's end finalises the dwelling's run: the
            # finished RunResult carries the reports the run published (the
            # final partial batch included). A federation termination before
            # the first step leaves a run that has stepped nothing: there is
            # nothing to finalise and finish() refuses it, so ``run_result``
            # stays ``None``.
            if self._step_index > 0:
                self._run_result = self._dwelling.finish()
            # Signal completion to the HELICS federation. A federate that has
            # no further time steps must inform the broker so it can coordinate
            # clean shutdown. Without this handshake other federates may stall
            # at their next request_time() call until the broker detects the
            # disconnect after the default federate timeout (30-120s).
            try:
                _LOG.info(
                    "HELICS federate %s signalling completion via "
                    "request_time(HELICS_TIME_MAXTIME)",
                    self._fed_name,
                )
                self._request_time(helics.HELICS_TIME_MAXTIME)
            except Exception:  # noqa: BLE001 - completion signalling is best-effort; the broker detects the drop
                _LOG.warning(
                    "HELICS federate %s request_time(HELICS_TIME_MAXTIME) failed "
                    "during completion signalling",
                    self._fed_name,
                    exc_info=True,
                )
        finally:
            self.finalize()

    def finalize(self) -> None:
        """Disconnect federate explicitly (idempotent)."""
        if self._finalized:
            return
        self._fed.disconnect()
        self._finalized = True

    @property
    def run_result(self) -> Any:
        """The finished run's ``RunResult``: set when ``run()`` finalised a
        run that stepped at least once (the horizon's end, or a federation
        termination after steps ran); ``None`` while the dwelling has
        stepped nothing to finalise."""
        return self._run_result

    def _enter_executing_mode(self) -> None:
        """Enter executing mode with a wall-clock deadline.

        On timeout the federate has already been torn down with a
        non-blocking disconnect, so ``finalize()`` must not issue a blocking
        ``disconnect()`` afterwards — it could hang on the same stale broker.
        """
        try:
            enter_executing_mode_with_timeout(self._fed, self._connect_timeout_s, self._fed_name)
        except TimeoutError:
            self._finalized = True
            raise

    def _request_time(self, requested_time_s: float) -> float:
        """Request a HELICS time grant with a wall-clock deadline (see above)."""
        try:
            return request_time_with_timeout(
                self._fed, requested_time_s, self._grant_timeout_s, self._fed_name
            )
        except TimeoutError:
            self._finalized = True
            raise

    def _apply_price_field(self, sub: HelicsSubscriptionLike, key: str, units: str) -> None:
        """Apply one price channel field: the channel's one boundary
        behavior, per field.

        A non-finite value (NaN or infinity) is refused, never applied:
        the engine's own setter rejects it (a NaN price's comparisons are
        always false, so the price actors' conditionals silently stop
        firing), and the one-sided negative check cannot catch it -
        finiteness is checked first, never relied on the comparison to
        catch. Flagged invalid and counted, the same refuse-and-count
        contract the voltage and frequency channels enforce. A negative
        value warns, counts and is still applied (a negative tariff is a
        real scenario; the warning is the diagnostic). The named field
        applies alone: the per-field update preserves the other fields'
        stored values (docs/cosim.md's subscription table).
        """
        try:
            value = float(sub.double)
            if not math.isfinite(value):
                self._last_price_non_finite = True
                _LOG.warning(
                    "The %s signal %r is not finite; expected a finite value in %s. "
                    "Value not applied; keeping last valid value.",
                    key,
                    value,
                    units,
                )
            else:
                if value < 0.0:
                    self._last_price_negative = True
                    _LOG.warning(
                        "The %s signal %.3f is negative; expected >= 0 %s",
                        key,
                        value,
                        units,
                    )
                self._dwelling.set_price_signal({key: value})
        except Exception as exc:  # noqa: BLE001 - one bad channel must not abort the step
            _LOG.warning("Failed to apply the %s signal: %s", key, exc)

    def _read_subscriptions(self) -> None:
        self._last_voltage_out_of_range = False
        self._last_price_negative = False
        self._last_price_non_finite = False
        self._last_frequency_out_of_range = False
        self._control_clamped = 0
        self._update_mask = 0
        self._stale_subscription_count = 0

        # Call is_updated() exactly once per registered subscription so that
        # stale tracking and business logic share the same result.  Building
        # _sub_objs in the same order as register_subscriptions ensures the
        # zip below matches _subscription_configs.
        _sub_objs: list[HelicsSubscriptionLike] = []
        if self._sub_voltage is not None:
            _sub_objs.append(self._sub_voltage)
        if self._sub_control is not None:
            _sub_objs.append(self._sub_control)
        if self._sub_price is not None:
            _sub_objs.append(self._sub_price)
        if self._sub_export_price is not None:
            _sub_objs.append(self._sub_export_price)
        if self._sub_ghg_intensity is not None:
            _sub_objs.append(self._sub_ghg_intensity)
        if self._sub_frequency is not None:
            _sub_objs.append(self._sub_frequency)

        _updates: list[bool] = []
        for sub_obj in _sub_objs:
            _updates.append(sub_obj.is_updated())

        # Map subscription object → its is_updated() result for the business logic.
        _update_by_sub = dict(zip(_sub_objs, _updates, strict=True))

        for bit_idx, (config, _sub_obj, updated) in enumerate(
            zip(self._subscription_configs, _sub_objs, _updates, strict=True)
        ):
            topic = config.key
            if updated:
                self._stale_counts[topic] = 0
                self._update_mask |= 1 << bit_idx
            else:
                count = self._stale_counts.get(topic, 0) + 1
                self._stale_counts[topic] = count
                if count >= STALE_SUBSCRIPTION_THRESHOLD:
                    self._stale_subscription_count += 1
                    if count == STALE_SUBSCRIPTION_THRESHOLD:
                        _LOG.warning(
                            "Subscription '%s' has gone %d consecutive timesteps without data",
                            topic,
                            count,
                        )

        try:
            if self._sub_voltage is not None and _update_by_sub.get(self._sub_voltage, False):
                try:
                    voltage_pu = float(self._sub_voltage.double)
                    if not voltage_pu_admitted(voltage_pu):
                        # Unit-mismatch and corruption guard: the refused
                        # set is a federate publishing absolute volts (e.g.
                        # 240) instead of per-unit (voltage-dependent ZIP
                        # loads scale with v^2, so 240 pu multiplies load
                        # power by ~57,600x and destroys the thermal
                        # solution), a value in (0.0, 0.5) below the band
                        # floor, and a non-finite value. Flag and warn, but
                        # do NOT apply: the dwelling keeps its last valid
                        # voltage (0.0 admitted is the outage signal, the
                        # engine's own contract).
                        self._last_voltage_out_of_range = True
                        _LOG.warning(
                            "Grid voltage %r pu outside the contract (exactly 0.0 = utility "
                            "outage, or a finite value in [%.1f, %.1f] pu); "
                            "check that the external federate publishes per-unit (not volts). "
                            "Value not applied; keeping last valid voltage.",
                            voltage_pu,
                            VOLTAGE_PU_MIN,
                            VOLTAGE_PU_MAX,
                        )
                    else:
                        self._dwelling.set_grid_voltage(voltage_pu)
                except Exception as exc:  # noqa: BLE001 - a rejected voltage must not abort the step
                    _LOG.warning("Failed to apply grid voltage: %s", exc)

            if self._sub_price is not None and _update_by_sub.get(self._sub_price, False):
                self._apply_price_field(self._sub_price, "electricity_price", "currency/kWh")

            if self._sub_export_price is not None and _update_by_sub.get(
                self._sub_export_price, False
            ):
                self._apply_price_field(self._sub_export_price, "export_price", "currency/kWh")

            if self._sub_ghg_intensity is not None and _update_by_sub.get(
                self._sub_ghg_intensity, False
            ):
                self._apply_price_field(self._sub_ghg_intensity, "ghg_intensity", "kg CO2e/kWh")

            if self._sub_frequency is not None and _update_by_sub.get(self._sub_frequency, False):
                try:
                    frequency_hz = float(self._sub_frequency.double)
                    if (
                        not math.isfinite(frequency_hz)
                        or frequency_hz < FREQUENCY_HZ_MIN
                        or frequency_hz > FREQUENCY_HZ_MAX
                    ):
                        # Unit/corruption guard: a value outside [40, 80] Hz
                        # is not a grid frequency a premise simulation
                        # should be fed, and a non-finite value fails the
                        # band comparison itself (every IEEE comparison
                        # against a NaN is false), so finiteness is part of
                        # the guard. Flag and warn, but do NOT apply: the
                        # dwelling keeps its last valid frequency, the same
                        # refuse-and-count contract the voltage channel
                        # enforces.
                        self._last_frequency_out_of_range = True
                        _LOG.warning(
                            "Grid frequency %r Hz outside expected range [%.1f, %.1f]; "
                            "value not applied; keeping last valid frequency.",
                            frequency_hz,
                            FREQUENCY_HZ_MIN,
                            FREQUENCY_HZ_MAX,
                        )
                    else:
                        self._dwelling.set_frequency(frequency_hz)
                except Exception as exc:  # noqa: BLE001 - a rejected frequency must not abort the step
                    _LOG.warning("Failed to apply grid frequency: %s", exc)

            if self._sub_control is None:
                return
            if not _update_by_sub.get(self._sub_control, False):
                return

            payload = self._sub_control.string
            try:
                control_message = json.loads(payload)
            except (TypeError, ValueError) as exc:
                _LOG.warning("Invalid control payload JSON: %s", exc)
                return

            try:
                entries = self._iter_control_entries(control_message)
            except ValueError as exc:
                _LOG.warning("Invalid control message shape: %s", exc)
                return

            for equipment, signal_body in entries:
                clamped = validate_control_signal(signal_body, equipment, _LOG)
                self._control_clamped += clamped
                try:
                    signal = ControlSignal.from_dict(signal_body)
                    self._dwelling.apply_control(equipment, signal)
                except (ValueError, TypeError, KeyError) as exc:
                    _LOG.warning(
                        "Failed to apply control for equipment '%s': %s",
                        equipment,
                        exc,
                    )

        finally:
            if self._control_clamped > 0:
                self._range_violations_total += self._control_clamped
            if self._last_voltage_out_of_range:
                self._range_violations_total += 1
            if self._last_price_negative or self._last_price_non_finite:
                self._range_violations_total += 1
            if self._last_frequency_out_of_range:
                self._range_violations_total += 1

    def _verify_registration_completeness(self) -> tuple[set[str], set[str]]:
        """Check that every required publication and subscription key is registered.

        Logs an error for each required key that was not registered.  This is a
        no-op when no required keys were configured.

        Returns:
            (missing_publications, missing_subscriptions) — the sets of required
            keys that were not registered.  Callers can inspect these to verify
            completeness without capturing log output.
        """
        registered_pub_keys: set[str] = {c.key for c in self._publication_configs}
        missing_pubs = self._required_publication_keys - registered_pub_keys
        for key in sorted(missing_pubs):
            _LOG.error(
                "Required publication '%s' was not registered; "
                "external federates subscribing to this topic will receive defaults",
                key,
            )

        registered_sub_keys: set[str] = {c.key for c in self._subscription_configs}
        missing_subs = self._required_subscription_keys - registered_sub_keys
        for key in sorted(missing_subs):
            _LOG.error(
                "Required subscription '%s' was not registered; "
                "incoming data on this topic will not reach the dwelling model",
                key,
            )

        return missing_pubs, missing_subs

    def _verify_helics_counts(self) -> None:
        """Query HELICS for actual publication and input counts.

        Compares the HELICS-reported counts against the configured config
        lists and logs a warning on mismatch.  Gracefully degrades when the
        HELICS query API is unavailable.
        """
        try:
            actual_pub_count = helics.helicsFederateGetPublicationCount(self._fed)
        except AttributeError:
            # helicsFederateGetPublicationCount not exposed by this HELICS build
            return
        except Exception:  # noqa: BLE001 - the count probe is diagnostic only; degrade silently
            return

        expected_pub_count = len(self._publication_configs)
        if actual_pub_count != expected_pub_count:
            _LOG.warning(
                "HELICS publication count mismatch: expected %d, HELICS reports %d",
                expected_pub_count,
                actual_pub_count,
            )

        try:
            actual_input_count = helics.helicsFederateGetInputCount(self._fed)
        except AttributeError:
            return
        except Exception:  # noqa: BLE001 - the count probe is diagnostic only; degrade silently
            return

        expected_input_count = len(self._subscription_configs)
        if actual_input_count != expected_input_count:
            _LOG.warning(
                "HELICS subscription (input) count mismatch: expected %d, HELICS reports %d",
                expected_input_count,
                actual_input_count,
            )

    def _publish_results(self) -> None:
        if (
            self._pub_power is None
            or self._pub_reactive is None
            or self._pub_interchange is None
            or self._pub_islanded is None
            or self._pub_bus_voltage is None
            or self._pub_unserved is None
            or self._pub_excess is None
        ):
            raise RuntimeError(
                "Publications are not registered; call register_publications() first"
            )
        telemetry = self._dwelling.telemetry()
        self._pub_power.publish(float(telemetry.total_power_w))
        self._pub_reactive.publish(float(telemetry.reactive_power_var))
        # The grid-facing publications (docs/cosim.md): the interchange is
        # exactly 0.0 whenever the utility is out (the breaker is open; the
        # island's internal imbalance surfaces through the island channels
        # below, never as a phantom grid load the feeder federate would read
        # as demand), and the meter's net flow otherwise.
        self._pub_interchange.publish(float(telemetry.grid_interchange_w))
        self._pub_islanded.publish(1.0 if telemetry.islanded else 0.0)
        self._pub_bus_voltage.publish(float(telemetry.bus_voltage_pu))
        self._pub_unserved.publish(float(telemetry.island_unserved_w))
        self._pub_excess.publish(float(telemetry.island_excess_w))

        _published_count = 7

        # Zone temperatures
        if self._pub_zone_temp:
            zonedata = telemetry.zone()
            temps: list[float] = list(zonedata.get("temperature_c", []))
            for i, pub in enumerate(self._pub_zone_temp):
                value = float(temps[i]) if i < len(temps) else 0.0
                pub.publish(value)
                _published_count += 1

        # Per-equipment power, SOC, and operating mode
        if self._pub_equipment_power or self._pub_equipment_soc or self._pub_equipment_mode:
            equipdata = telemetry.equipment()
            powers: list[float] = list(equipdata.get("power_w", []))
            socs: list[float] = list(equipdata.get("soc", []))
            modes: list[float] = list(equipdata.get("modes", []))

            for i in range(len(self._pub_equipment_power)):
                if i < len(powers):
                    self._pub_equipment_power[i].publish(float(powers[i]))
                    _published_count += 1
            for i in range(len(self._pub_equipment_soc)):
                if i < len(socs):
                    self._pub_equipment_soc[i].publish(float(socs[i]) * 100.0)
                    _published_count += 1
            for i in range(len(self._pub_equipment_mode)):
                if i < len(modes):
                    self._pub_equipment_mode[i].publish(float(modes[i]))
                    _published_count += 1

        # PV generation: sum of negative electric power from PV equipment
        if self._pub_pv_generation is not None:
            pv_gen_w = self._compute_pv_generation(telemetry)
            self._pub_pv_generation.publish(pv_gen_w)
            _published_count += 1

        _LOG.debug(
            "HELICS federate %s published %d signals at step %d",
            self._fed_name,
            _published_count,
            telemetry.timestep_index,
        )

    @staticmethod
    def _compute_pv_generation(telemetry: Any) -> float:
        """Sum the magnitude of negative electric power from PV equipment (W)."""
        equipdata = telemetry.equipment()
        powers: list[float] = list(equipdata.get("power_w", []))
        names: list[str] = list(equipdata.get("names", []))
        pv_gen_w = 0.0
        for i, p in enumerate(powers):
            if p < 0.0 and i < len(names):
                name_lower = names[i].lower()
                if "pv" in name_lower or "solar" in name_lower:
                    pv_gen_w += abs(float(p))
        return pv_gen_w

    @property
    def helics_voltage_valid(self) -> bool:
        """True when the most recent voltage subscription was admitted: the
        outage's exactly 0.0, or a finite value in [0.5, 1.5] pu."""
        return not self._last_voltage_out_of_range

    @property
    def helics_frequency_valid(self) -> bool:
        """True when the most recent frequency subscription was in [40, 80] Hz."""
        return not self._last_frequency_out_of_range

    @property
    def helics_price_valid(self) -> bool:
        """True when the most recent price subscription was finite and
        non-negative."""
        return not (self._last_price_negative or self._last_price_non_finite)

    @property
    def helics_control_clamped(self) -> int:
        """Count of control signal fields that exceeded validation ranges this timestep."""
        return self._control_clamped

    @property
    def helics_range_violations_total(self) -> int:
        """Cumulative count of all range violations (voltage, price, control) across the run."""
        return self._range_violations_total

    @property
    def time_drift_cumulative_s(self) -> float:
        """Cumulative absolute time drift in seconds accumulated across the run."""
        return self._time_drift_cumulative_s

    def get_diagnostic_row(self) -> HELICSDiagnostics:
        """Return a dict of HELICS diagnostic fields for this timestep.

        Callers can collect these per-timestep and write to a CSV or telemetry sink.
        """
        return {
            "helics_voltage_valid": self.helics_voltage_valid,
            "helics_frequency_valid": self.helics_frequency_valid,
            "helics_price_valid": self.helics_price_valid,
            "helics_control_clamped": self.helics_control_clamped,
            "helics_range_violations_total": self.helics_range_violations_total,
            "helics_stale_subscription_count": self._stale_subscription_count,
            "helics_update_mask": self._update_mask,
        }

    def _peek_timing(self, dwelling: PyDwelling) -> tuple[datetime, float]:
        """Infer start time and period from the first two timesteps.

        Requires ``dwelling.timesteps()`` to return a fresh iterator per call;
        the consumed items are chained back so the ``run()`` loop sees all steps.
        """
        iterator = iter(dwelling.timesteps())
        start_time = next(iterator)
        second_time = next(iterator, None)
        prefetch: list[datetime] = [start_time]

        period_s = 1.0
        if second_time is not None:
            period_s = (second_time - start_time).total_seconds()
            prefetch.append(second_time)
            _LOG.warning(
                "HELICS period %.1fs derived from dwelling timesteps; "
                "all federates must use consistent time periods — "
                "HELICS does not enforce alignment and grants at the minimum period "
                "across all federates. "
                "Mismatched periods cause silent data misalignment.",
                period_s,
            )
        else:
            _LOG.warning(
                "Dwelling timesteps() yielded a single timestamp; defaulting HELICS period to 1.0s"
            )

        self._timesteps: Iterator[datetime] = chain(prefetch, iterator)

        return start_time, period_s

    @staticmethod
    def _create_federate_info() -> HelicsFederateInfoLike:
        # The 3.6.1 wheel builds the info object through
        # helicsCreateFederateInfo(): HelicsFederateInfo's constructor
        # requires the raw C handle that only the factory produces.
        if hasattr(helics, "helicsCreateFederateInfo"):
            return helics.helicsCreateFederateInfo()

        # Fallback for HELICS builds that expose a no-arg HelicsFederateInfo
        # constructor instead.
        info_ctor: Callable[[], HelicsFederateInfoLike] | None = getattr(
            helics, "HelicsFederateInfo", None
        )
        if info_ctor is None:
            raise RuntimeError("HELICS Python module does not expose federate info creation API")
        try:
            return info_ctor()
        except TypeError as exc:
            raise RuntimeError(
                "HELICS Python module does not expose federate info creation API"
            ) from exc

    def _federate_info(self, core_name: str, core_init_value: str) -> HelicsFederateInfoLike:
        fedinfo = self._create_federate_info()
        self._configure_federate_info(fedinfo, core_name, core_init_value)
        return fedinfo

    def _configure_federate_info(
        self, fedinfo: HelicsFederateInfoLike, core_name: str, core_init_value: str
    ) -> None:
        if hasattr(helics, "helicsFederateInfoSetCoreTypeFromString"):
            helics.helicsFederateInfoSetCoreTypeFromString(fedinfo, self._core_type)
        else:
            fedinfo.core_type = self._core_type

        if hasattr(helics, "helicsFederateInfoSetCoreName"):
            helics.helicsFederateInfoSetCoreName(fedinfo, core_name)

        if hasattr(helics, "helicsFederateInfoSetCoreInitString"):
            helics.helicsFederateInfoSetCoreInitString(fedinfo, core_init_value)
        else:
            if hasattr(fedinfo, "core_init"):
                fedinfo.core_init = core_init_value
            if hasattr(fedinfo, "core_init_string"):
                fedinfo.core_init_string = core_init_value

        # Set time period to 0 (no minimum step constraint) so HELICS can grant
        # at any time — including intermediate grants from faster federates in
        # multi-rate co-simulations. The dwelling's actual step cadence is
        # controlled by the for-loop over self._timesteps, not by this property.
        # A non-zero period would prevent grants at non-period-aligned times,
        # foreclosing the while-loop's intermediate-grant branch.
        self._set_time_property(
            fedinfo,
            helics.HELICS_PROPERTY_TIME_PERIOD,
            0.0,
        )

        if self._time_offset_s != 0.0:
            self._set_time_property(
                fedinfo,
                helics.HELICS_PROPERTY_TIME_OFFSET,
                self._time_offset_s,
            )

    @staticmethod
    def _set_time_property(
        fedinfo: HelicsFederateInfoLike, property_key: int, value: float
    ) -> None:
        if hasattr(fedinfo, "property"):
            fedinfo.property[property_key] = value
            return
        helics.helicsFederateInfoSetTimeProperty(fedinfo, property_key, value)

    def _set_flag(self, flag: int, enabled: bool) -> None:
        if hasattr(self._fed, "set_flag_option"):
            self._fed.set_flag_option(flag, enabled)
            return
        helics.helicsFederateSetFlagOption(self._fed, flag, int(enabled))

    @staticmethod
    def _iter_control_entries(message: Any) -> list[tuple[str, dict[str, Any]]]:
        if not is_json_object(message):
            raise ValueError("Control payload must decode to a JSON object")

        if "equipment" in message and "signal" in message:
            equipment = message["equipment"]
            signal = message["signal"]
            if not isinstance(equipment, str) or not is_json_object(signal):
                raise ValueError("Single-equipment payload requires string equipment + dict signal")
            return [(equipment, signal)]

        entries: list[tuple[str, dict[str, Any]]] = []
        for item_key, item_value in message.items():
            if not is_json_object(item_value):
                raise ValueError("Multi-equipment payload must be {str: dict}")
            entries.append((item_key, item_value))
        return entries


def _build_parser() -> argparse.ArgumentParser:
    """Build the dwelling federate command's parser.

    Every flag is explicit: the run's horizon (``--start``, ``--duration-s``,
    ``--time-res-s``) has no default because a silently defaulted horizon
    would misalign every federation the dwelling joins.
    """
    parser = argparse.ArgumentParser(
        prog="python -m hares.helics.dwelling",
        description=(
            "Run one HARES dwelling as a HELICS value federate: the command the "
            "HELICS runner config launches (make_dwelling_federate_config emits it)."
        ),
    )
    parser.add_argument(
        "--name",
        required=True,
        help="The federate's name in the HELICS federation.",
    )
    parser.add_argument("--hpxml", required=True, help="The HPXML file the dwelling is built from.")
    parser.add_argument("--weather", required=True, help="The EPW weather file path.")
    parser.add_argument("--schedule", required=True, help="The schedule CSV path.")
    parser.add_argument(
        "--start",
        required=True,
        help="The run's start time, RFC 3339 with offset (local wall-clock).",
    )
    parser.add_argument(
        "--duration-s",
        required=True,
        type=int,
        help="The run's length in seconds.",
    )
    parser.add_argument(
        "--time-res-s",
        required=True,
        type=int,
        help="The timestep in seconds (the federation's period).",
    )
    parser.add_argument("--master-seed", type=int, default=0, help="The run's master RNG seed.")
    parser.add_argument("--bldg-id", type=int, default=0, help="The dwelling's building id.")
    parser.add_argument(
        "--broker",
        default="localhost",
        help="The broker address (host or host:port or tcp://host:port).",
    )
    parser.add_argument(
        "--core-type", default="zmq", help="The HELICS core transport (default: zmq)."
    )
    parser.add_argument(
        "--time-offset-s",
        type=float,
        default=0.0,
        help=(
            "The HELICS time offset in seconds (a positive offset steps "
            "this federate after an aggregator)."
        ),
    )
    parser.add_argument(
        "--connect-timeout-s",
        type=float,
        default=DEFAULT_CONNECT_TIMEOUT_S,
        help="The wall-clock seconds allowed for broker registration and entering executing mode.",
    )
    parser.add_argument(
        "--grant-timeout-s",
        type=float,
        default=DEFAULT_GRANT_TIMEOUT_S,
        help="The wall-clock seconds allowed for each time grant.",
    )
    parser.add_argument(
        "--max-time-drift-tolerance-s",
        type=float,
        default=None,
        help=(
            "The cumulative time drift tolerance in seconds; exceeding it "
            "raises (default: unbounded)."
        ),
    )
    return parser


def federate_argument_names() -> frozenset[str]:
    """The entry point's flag names without the leading dashes.

    The runner's command builder validates every extra argument against this
    set, so a misspelled or nonexistent flag is refused where the command is
    built rather than surfacing as the child's argparse exit after the launch.
    Derived from the parser itself: a flag added or removed here is in the
    vocabulary the builder accepts with no second list to keep in step.
    """
    return frozenset(
        action.dest.replace("_", "-")
        for action in _build_parser()._actions
        if action.dest != "help"
    )


def _parse_args(argv: list[str] | None) -> argparse.Namespace:
    """Parse the dwelling federate command's arguments (see ``_build_parser``)."""
    return _build_parser().parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    """The dwelling federate process's entry point.

    Builds the dwelling from the named inputs, joins the federation at the
    named broker, registers the contract's publications and subscriptions
    (docs/cosim.md's topics), and runs the stepping loop to the horizon's
    end. This is what the HELICS runner launches: a process that joins the
    federation, registers, and publishes until its run completes.
    """
    opts = _parse_args(argv)
    try:
        config = SimulationConfig(
            start_time=opts.start,
            duration=opts.duration_s,
            time_res=opts.time_res_s,
            master_seed=opts.master_seed,
        )
        dwelling = PyDwelling.from_hpxml(
            opts.hpxml,
            opts.schedule,
            opts.weather,
            config=config,
            bldg_id=opts.bldg_id,
        )
        dwelling.initialize()
    except ValueError as exc:
        # A bad input is the operator's fix to make, not a stack trace to
        # read: the typed error names the file or field, and the exit code
        # keeps the runner from treating the launch as a success. The
        # horizon's own validation (an unparseable start, a non-positive
        # duration) is the same class of failure.
        print(f"error: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 1

    orchestrator = HELICSDwelling(
        dwelling,
        fed_name=opts.name,
        broker_address=opts.broker,
        core_type=opts.core_type,
        time_offset_s=opts.time_offset_s,
        connect_timeout_s=opts.connect_timeout_s,
        grant_timeout_s=opts.grant_timeout_s,
        max_time_drift_tolerance_s=opts.max_time_drift_tolerance_s,
    )
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        control_topic="grid/control",
        price_topic="grid/price",
        frequency_topic="grid/frequency",
    )
    orchestrator.run()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
