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
import struct
import sys
from collections.abc import Callable, Iterator
from datetime import datetime
from itertools import chain
from typing import Any, TypedDict

from hares import ControlSignal, SimulationConfig
from hares import RunResult as _RunResult
from hares._hares import Dwelling as PyDwelling

from ._helics import helics
from ._orchestrator import HELICSOrchestrator
from ._signals import (
    DEFAULT_EXPORT_PRICE_TOPIC,
    DEFAULT_GHG_INTENSITY_TOPIC,
    set_publication_info,
    validate_control_signal,
)
from ._types import HELICSPublicationConfig as HELICSPublicationConfig
from ._types import HelicsPublicationLike, HelicsSubscriptionLike, is_json_object
from ._types import HELICSSubscriptionConfig as HELICSSubscriptionConfig
from .federate import DEFAULT_CONNECT_TIMEOUT_S, DEFAULT_GRANT_TIMEOUT_S

_LOG = logging.getLogger(__name__)

# The HELICS dwelling checkpoint envelope frames the model's checkpoint blob
# beside the runtime sidecar the single-dwelling checkpoint deliberately omits
# (grid overrides, stored price signal, queued controls, interest history,
# warn-once latches and published views). A fresh replacement process needs both to
# reproduce the source run when subscriptions are not republished.
_DWELLING_CHECKPOINT_MAGIC = b"HARESHD\0"
# Both payloads carry their own schema versions; this envelope version covers
# the framing that carries them together.
_DWELLING_CHECKPOINT_ENVELOPE_VERSION = 1
_DWELLING_CHECKPOINT_HEADER = struct.Struct("<8sHQQ")


def _pack_dwelling_checkpoint(model_state: bytes, runtime_state: bytes) -> bytes:
    return (
        _DWELLING_CHECKPOINT_HEADER.pack(
            _DWELLING_CHECKPOINT_MAGIC,
            _DWELLING_CHECKPOINT_ENVELOPE_VERSION,
            len(model_state),
            len(runtime_state),
        )
        + model_state
        + runtime_state
    )


def _unpack_dwelling_checkpoint(state: bytes) -> tuple[bytes, bytes]:
    header_size = _DWELLING_CHECKPOINT_HEADER.size
    if len(state) < header_size:
        raise ValueError(
            f"HELICS dwelling checkpoint is {len(state)} bytes, shorter than the "
            f"{header_size}-byte envelope header"
        )
    magic, version, model_len, runtime_len = _DWELLING_CHECKPOINT_HEADER.unpack_from(state)
    if magic != _DWELLING_CHECKPOINT_MAGIC:
        raise ValueError("HELICS dwelling checkpoint has an invalid envelope magic")
    if version != _DWELLING_CHECKPOINT_ENVELOPE_VERSION:
        raise ValueError(
            f"unsupported HELICS dwelling checkpoint envelope version {version}; "
            f"expected {_DWELLING_CHECKPOINT_ENVELOPE_VERSION}"
        )
    expected_len = header_size + model_len + runtime_len
    if len(state) != expected_len:
        raise ValueError(
            f"corrupt HELICS dwelling checkpoint envelope: expected {expected_len} bytes, "
            f"got {len(state)}"
        )
    model_end = header_size + model_len
    return state[header_size:model_end], state[model_end:]


class HELICSDiagnostics(TypedDict):
    """Per-timestep HELICS diagnostic fields returned by ``get_diagnostic_row()``."""

    helics_voltage_valid: bool
    helics_frequency_valid: bool
    helics_price_valid: bool
    helics_control_clamped: int
    helics_range_violations_total: int
    helics_stale_subscription_count: int
    helics_update_mask: int


def handle_time_grant(requested: float, granted: float) -> bool:
    """Return ``True`` when the dwelling should advance model state on this grant.

    HELICS guarantees ``granted <= requested``.  In multi-rate co-simulations
    ``granted < requested`` indicates an intermediate grant from a faster
    federate: the caller should publish current results without stepping and
    re-request the same ``requested`` time.

    ``HELICS_TIME_MAXTIME`` is the documented HELICS sentinel for federation
    termination (``helicsFederateRequestTime`` returns it when the federation
    has been terminated). It is recognised as an expected, handled condition,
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
    violation that the HELICS runtime should prevent: if it occurs, step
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


class HELICSDwelling(HELICSOrchestrator):
    """Wrap a single ``PyDwelling`` with HELICS federate lifecycle management.

    All federates must use the same time period for correct data exchange.
    HELICS does not enforce period alignment: it grants time at the minimum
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
        super().__init__(
            fed_name,
            broker_address,
            core_type,
            time_offset_s,
            connect_timeout_s,
            grant_timeout_s,
            max_time_drift_tolerance_s,
        )
        try:
            self._start_time, self._period_s = self._peek_timing(dwelling)
        except BaseException as failure:
            # Reading the dwelling's timing can fail on a malformed or empty
            # dwelling; release the federate super() created before propagating.
            self._disconnect_after_constructor_failure(failure)
            raise
        _LOG.info(
            "HELICS federate %s period %.1fs derived from dwelling timesteps",
            fed_name,
            self._period_s,
        )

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

        # The finished run's result, set when the stepping loop runs to its
        # end and finalises the dwelling through ``finish()``.
        self._run_result: _RunResult | None = None
        self._last_voltage_out_of_range = False
        self._step_index = 0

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

        Note:
            All Python-side publication handles and configs are staged locally
            and committed atomically only after every HELICS registration call
            succeeds, so an intermediate error leaves prior Python state intact.
            Any HELICS C-side publication handle already created on the broker
            before the failure cannot be rolled back by the HELICS C API.
        """
        power_name = "total_power_w"
        reactive_name = "reactive_power_var"
        interchange_name = "grid_interchange_w"
        islanded_name = "islanded"
        bus_voltage_name = "bus_voltage_pu"
        unserved_name = "island_unserved_w"
        excess_name = "island_excess_w"

        pub_power = self._fed.register_publication(power_name, "double")
        pub_reactive = self._fed.register_publication(reactive_name, "double")
        pub_interchange = self._fed.register_publication(interchange_name, "double")
        pub_islanded = self._fed.register_publication(islanded_name, "double")
        pub_bus_voltage = self._fed.register_publication(bus_voltage_name, "double")
        pub_unserved = self._fed.register_publication(unserved_name, "double")
        pub_excess = self._fed.register_publication(excess_name, "double")

        set_publication_info(pub_power, "units=W")
        set_publication_info(pub_reactive, "units=VAR")
        set_publication_info(pub_interchange, "units=W")
        set_publication_info(pub_islanded, "units=flag")
        set_publication_info(pub_bus_voltage, "units=pu")
        set_publication_info(pub_unserved, "units=W")
        set_publication_info(pub_excess, "units=W")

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
        pub_zone_temp: list[HelicsPublicationLike] = []
        for zi in range(len(zone_names)):
            key = f"zone_{zi}/temp_air_c"
            pub = self._fed.register_publication(key, "double")
            set_publication_info(pub, "units=degC")
            pub_zone_temp.append(pub)
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{key}"))

        # Per-equipment publications: power, SOC, operating mode
        equipdata = self._dwelling.telemetry().equipment()
        equip_names: list[str] = list(equipdata.get("names", []))
        pub_equipment_power: list[HelicsPublicationLike] = []
        pub_equipment_soc: list[HelicsPublicationLike] = []
        pub_equipment_mode: list[HelicsPublicationLike] = []
        for ei in range(len(equip_names)):
            power_key = f"equipment_{ei}/power_w"
            soc_key = f"equipment_{ei}/soc_pct"
            mode_key = f"equipment_{ei}/operating_mode"

            pub_equip_power = self._fed.register_publication(power_key, "double")
            set_publication_info(pub_equip_power, "units=W")
            pub_equipment_power.append(pub_equip_power)
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{power_key}"))

            pub_soc = self._fed.register_publication(soc_key, "double")
            set_publication_info(pub_soc, "units=pct")
            pub_equipment_soc.append(pub_soc)
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{soc_key}"))

            pub_mode = self._fed.register_publication(mode_key, "double")
            set_publication_info(pub_mode, "units=enum")
            pub_equipment_mode.append(pub_mode)
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{mode_key}"))

        # PV generation publication
        pv_key = "pv_generation_w"
        pub_pv_generation = self._fed.register_publication(pv_key, "double")
        set_publication_info(pub_pv_generation, "units=W")
        configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{pv_key}"))

        # Commit staged handles and metadata together only after every HELICS
        # registration succeeds so partial failures leave prior Python state intact.
        self._pub_power = pub_power
        self._pub_reactive = pub_reactive
        self._pub_interchange = pub_interchange
        self._pub_islanded = pub_islanded
        self._pub_bus_voltage = pub_bus_voltage
        self._pub_unserved = pub_unserved
        self._pub_excess = pub_excess
        self._pub_zone_temp = pub_zone_temp
        self._pub_equipment_power = pub_equipment_power
        self._pub_equipment_soc = pub_equipment_soc
        self._pub_equipment_mode = pub_equipment_mode
        self._pub_pv_generation = pub_pv_generation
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

        Note:
            All Python-side subscription handles and configs are staged locally
            and committed atomically only after every HELICS registration call
            succeeds, so an intermediate error leaves prior Python state intact.
            Any HELICS C-side subscription handle already created on the broker
            before the failure cannot be rolled back by the HELICS C API.
        """
        # Stage all replacement channels locally so omitted topics clear cleanly
        # on success while an intermediate failure leaves prior handles intact.
        sub_voltage: HelicsSubscriptionLike | None = None
        sub_control: HelicsSubscriptionLike | None = None
        sub_price: HelicsSubscriptionLike | None = None
        sub_export_price: HelicsSubscriptionLike | None = None
        sub_ghg_intensity: HelicsSubscriptionLike | None = None
        sub_frequency: HelicsSubscriptionLike | None = None
        configs: list[HELICSSubscriptionConfig] = []

        if voltage_topic is not None:
            sub_voltage = self._fed.register_subscription(voltage_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=voltage_topic, type="double"))

        if control_topic is not None:
            sub_control = self._fed.register_subscription(control_topic, "string")
            configs.append(HELICSSubscriptionConfig(key=control_topic, type="string"))

        if price_topic is not None:
            sub_price = self._fed.register_subscription(price_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=price_topic, type="double"))
            export_topic = export_price_topic or DEFAULT_EXPORT_PRICE_TOPIC
            sub_export_price = self._fed.register_subscription(export_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=export_topic, type="double"))
            ghg_topic = ghg_intensity_topic or DEFAULT_GHG_INTENSITY_TOPIC
            sub_ghg_intensity = self._fed.register_subscription(ghg_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=ghg_topic, type="double"))

        if frequency_topic is not None:
            sub_frequency = self._fed.register_subscription(frequency_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=frequency_topic, type="double"))

        # Commit staged handles and metadata together only after every HELICS
        # registration succeeds so partial failures leave prior Python state intact.
        self._sub_voltage = sub_voltage
        self._sub_control = sub_control
        self._sub_price = sub_price
        self._sub_export_price = sub_export_price
        self._sub_ghg_intensity = sub_ghg_intensity
        self._sub_frequency = sub_frequency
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

    def run(self, on_step_boundary: Callable[[int], None] | None = None) -> None:
        """Run HELICS-coupled stepping loop until dwelling timesteps are exhausted.

        Each dwelling timestep at ``start_time + n * period`` represents the
        state *before* ``step()`` advances it to ``start_time + (n+1) * period``.
        The HELICS time to request for that step is therefore the *exit* time
        of the interval (``(n+1) * period``), not the timestep's own entry
        time: a federate is already at simulation time 0 immediately after
        ``enter_executing_mode()``, and HELICS never re-grants a time at or
        before the federate's current time, so requesting entry time 0 for
        the first step would be granted the *next* period boundary instead,
        silently shifting every subsequent request one period late.

        Args:
            on_step_boundary: Optional callback invoked at each completed step
                boundary -- after the step advanced the dwelling and its results
                were published, before the next time grant is requested. It
                receives the completed step's absolute 1-based index (the
                dwelling clock's step count). Intermediate grants that publish
                without stepping do not invoke it. A caller checkpointing at a
                barrier saves inside this callback and resumes in a fresh
                federate via ``save_checkpoint()`` / ``restore_checkpoint()``.
        """
        try:
            if self._pub_power is None or self._pub_reactive is None:
                raise RuntimeError(
                    "Publications are not registered; call register_publications() first"
                )

            self._prepare_run()
            self._step_index = int(self._dwelling.telemetry().timestep_index)
            self._time_drift_cumulative_s = 0.0
            for timestamp in self._timesteps:
                exit_time_s = (timestamp - self._start_time).total_seconds() + self._period_s
                granted = self._request_step_grant(exit_time_s, handle_time_grant)
                # The sentinel is sound because every request above is a
                # horizon-bounded exit time: HELICS 3.7.0 clamps grants at
                # or above HELICS_TIME_MAXTIME / 2 up to
                # HELICS_TIME_MAXTIME, so a bare large request would land
                # here disguised as a federation termination.
                if granted >= helics.HELICS_TIME_MAXTIME:
                    self._federation_terminated = True
                    break
                self._step_index += 1
                self._record_step_drift(exit_time_s, granted, self._step_index)
                self._read_subscriptions()
                self._dwelling.step()
                self._publish_results()
                if on_step_boundary is not None:
                    on_step_boundary(self._step_index)
            # The stepping loop's end finalises the dwelling's run: the
            # finished RunResult carries the reports the run published (the
            # final partial batch included). The step index is seeded from the
            # model clock, so a checkpoint restored at the final barrier still
            # finalises. A federation termination before any model step leaves
            # nothing to finalise and finish() refuses it, so ``run_result``
            # stays ``None``.
            if self._step_index > 0:
                self._run_result = self._dwelling.finish()
            self._signal_completion()
        finally:
            self.finalize()

    @property
    def run_result(self) -> _RunResult | None:
        """The finished run's ``RunResult``: set when ``run()`` finalised a
        run that stepped at least once (the horizon's end, or a federation
        termination after steps ran); ``None`` while the dwelling has
        stepped nothing to finalise."""
        return self._run_result

    def save_checkpoint(self) -> bytes:
        """Capture the wrapped dwelling's full state at this step boundary.

        The returned bytes are a versioned HELICS envelope carrying the
        dwelling's model checkpoint (thermal solver, equipment timers and
        thermostat timestamps, humidity, fluid and electrical state, RNG
        streams, reports and the clock) beside its runtime sidecar (grid
        voltage/frequency overrides, stored price signal, queued controls,
        interest history and between-steps views). Both survive a process
        boundary, so a resumed federate keeps pre-barrier external inputs
        even when its replacement subscriptions are not republished.
        """
        model_state = bytes(self._dwelling.save_checkpoint())
        runtime_state = bytes(self._dwelling.save_runtime_state())
        return _pack_dwelling_checkpoint(model_state, runtime_state)

    def restore_checkpoint(self, state: bytes) -> None:
        """Restore a full checkpoint into this orchestrator before ``run()``.

        The fresh dwelling must have the same configuration and equipment
        roster as the one that saved the checkpoint, and its reports must use
        memory destinations. The restore replaces the dwelling's physics,
        clock and runtime inputs, then re-anchors the stepping iterator so a
        subsequent ``run()`` resumes at the checkpoint's next step and
        requests the matching absolute HELICS step time rather than
        restarting the federate's time base at zero.
        """
        model_state, runtime_state = _unpack_dwelling_checkpoint(state)
        self._dwelling.load_state_with_runtime(model_state, runtime_state)
        self._timesteps = iter(self._dwelling.timesteps())

    def _mark_voltage_refused(self) -> None:
        self._last_voltage_out_of_range = True

    def _read_subscriptions(self) -> None:
        self._last_voltage_out_of_range = False
        self._reset_diagnostics()

        # Build _sub_objs in register_subscriptions order so the update mask
        # bits line up with _subscription_configs.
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

        _update_by_sub = self._track_subscription_updates(_sub_objs)

        try:
            if self._sub_voltage is not None and _update_by_sub.get(self._sub_voltage, False):
                # Unit-mismatch and corruption guard: the refused set is a
                # federate publishing absolute volts (e.g. 240) instead of
                # per-unit (voltage-dependent ZIP loads scale with v^2, so
                # 240 pu multiplies load power by ~57,600x and destroys the
                # thermal solution), a value in (0.0, 0.5) below the band
                # floor, and a non-finite value. Flag and warn, but do NOT
                # apply: the dwelling keeps its last valid voltage (0.0
                # admitted is the outage signal, the engine's own contract).
                self._apply_voltage(
                    self._sub_voltage,
                    "Grid voltage",
                    self._dwelling.set_grid_voltage,
                    self._mark_voltage_refused,
                )

            if self._sub_price is not None and _update_by_sub.get(self._sub_price, False):
                self._apply_price_field(
                    self._sub_price,
                    "electricity_price",
                    "currency/kWh",
                    self._dwelling.set_price_signal,
                )

            if self._sub_export_price is not None and _update_by_sub.get(
                self._sub_export_price, False
            ):
                self._apply_price_field(
                    self._sub_export_price,
                    "export_price",
                    "currency/kWh",
                    self._dwelling.set_price_signal,
                )

            if self._sub_ghg_intensity is not None and _update_by_sub.get(
                self._sub_ghg_intensity, False
            ):
                self._apply_price_field(
                    self._sub_ghg_intensity,
                    "ghg_intensity",
                    "kg CO2e/kWh",
                    self._dwelling.set_price_signal,
                )

            if self._sub_frequency is not None and _update_by_sub.get(self._sub_frequency, False):
                self._apply_frequency(self._sub_frequency, self._dwelling.set_frequency)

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
            self._record_range_violations(1 if self._last_voltage_out_of_range else 0)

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
                "all federates must use consistent time periods; "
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
