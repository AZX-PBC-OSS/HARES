"""HELICS fleet-as-single-federate co-simulation orchestrator.

Expected HELICS publication units
----------------------------------

All publication keys and their expected physical units:

``{prefix}{fed_name}/aggregate_power_w``
    Aggregate active power across all dwellings in watts (W): the sum of
    the per-dwelling premise balances. This is a premise quantity, not a
    grid quantity: during an outage each islanded dwelling's balance is
    the island's internal imbalance, so a feeder federate's demand
    channel reads ``aggregate_grid_interchange_w``, never this topic.

``{prefix}{fed_name}/aggregate_reactive_var``
    Aggregate reactive power across all dwellings in volt-amperes
    reactive (var).

``{prefix}{fed_name}/aggregate_grid_interchange_w``
    Aggregate grid interchange across all dwellings in watts (W): the sum
    of the per-dwelling grid interchanges, exactly 0.0 when every
    dwelling is islanded (each islanded dwelling's interchange is
    exactly 0.0 at the open breaker). This is the fleet's demand channel.

``{prefix}{fed_name}/dwelling_{index}/total_power_w``
    Per-dwelling active power in watts (W).

``{prefix}{fed_name}/dwelling_{index}/reactive_power_var``
    Per-dwelling reactive power in volt-amperes reactive (var).

``{prefix}{fed_name}/aggregate_zone_temp_c``
    Mean zone indoor air temperature across the fleet in degrees Celsius (degC).

``{prefix}{fed_name}/aggregate_soc_pct``
    Mean equipment state of charge across the fleet as a percentage
    (0-100). Every equipment contributes, and equipment whose core
    output carries no SOC state publishes 0.0, so the mean is diluted by
    the non-storage roster: one battery at 50 percent beside nine
    non-storage units publishes 5, not 50.

``{prefix}{fed_name}/dwelling_{index}/zone_{zone_index}/temp_air_c``
    Per-dwelling zone indoor air temperature in degrees Celsius (degC).

``{prefix}{fed_name}/dwelling_{index}/equipment_{equip_index}/power_w``
    Per-dwelling, per-equipment active power in watts (W).

``{prefix}{fed_name}/dwelling_{index}/equipment_{equip_index}/soc_pct``
    Per-dwelling, per-equipment state of charge as a percentage (0-100).
    As with the aggregate: equipment with no SOC state publishes 0.0
    ("no SOC state", not "empty").

``{prefix}{fed_name}/dwelling_{index}/equipment_{equip_index}/operating_mode``
    Per-dwelling, per-equipment operating mode as a numeric code (see
    ``OperatingMode`` in ``hares-types``).

Zone and equipment counts are queried per-dwelling at registration time so
heterogeneous fleets (dwellings with different zone/equipment rosters) each
get their own correctly-sized publication surface.

Expected HELICS subscription units
-----------------------------------

``grid/voltage`` (or caller-provided fleet-wide topic)
    Grid voltage in per-unit (pu). The admitted set is the contract's
    (docs/cosim.md): exactly 0.0 is the utility-outage signal, and a
    finite value in [0.5, 1.5] pu is a connected grid voltage.

Per-dwelling voltage topics (caller-provided)
    Same admitted set as the fleet-wide topic (0.0 outage, [0.5, 1.5] pu
    connected).

``grid/frequency`` (or caller-provided fleet-wide topic)
    Grid frequency in Hz. A finite value in [40, 80] Hz is applied to
    every dwelling; out-of-range or non-finite values are refused,
    counted, and never applied.

``grid/price`` (or caller-provided fleet-wide topic)
    Real-time electricity price in currency/kWh, applied to every
    dwelling. A non-finite value is refused (never applied, counted); a
    negative value is a real scenario: warned, counted, and applied. The
    boundary behavior is the dwelling federate's exactly (one boundary
    behavior; see docs/cosim.md).
"""

from __future__ import annotations

import json
import logging
import math
from collections.abc import Callable
from typing import Any

from hares import ControlSignal
from hares._hares import SteppableFleet as PySteppableFleet

from ._helics import helics
from ._types import (
    HelicsFederateInfoLike,
    HelicsPublicationLike,
    HelicsSubscriptionLike,
    is_json_object,
)
from .dwelling import (
    DEFAULT_EXPORT_PRICE_TOPIC,
    DEFAULT_GHG_INTENSITY_TOPIC,
    FREQUENCY_HZ_MAX,
    FREQUENCY_HZ_MIN,
    STALE_SUBSCRIPTION_THRESHOLD,
    VOLTAGE_PU_MAX,
    VOLTAGE_PU_MIN,
    HELICSPublicationConfig,
    HELICSSubscriptionConfig,
    handle_time_grant,
    set_publication_info,
    validate_control_signal,
    voltage_pu_admitted,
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


class HELICSFleet:
    """Wrap a ``PySteppableFleet`` as a single HELICS value federate.

    All federates must use the same time period for correct data exchange.
    HELICS does not enforce period alignment — it grants time at the minimum
    period across all federates. Mismatched periods cause silent data
    misalignment: the slower federate publishes data at unintended times.

    Args:
        fleet: Initialized ``PySteppableFleet`` instance.
        fed_name: Unique name for this federate in the HELICS federation.
        broker_address: Broker address (host or host:port or tcp://host:port);
            the broker's name for an in-process core (``"inproc"``).
        core_type: HELICS core transport (e.g. ``"zmq"``).
        time_offset_s: HELICS time offset in seconds.  Use a positive offset
            so this federate steps after an aggregator at the same granted time.
        connect_timeout_s: Wall-clock seconds allowed for broker registration
            and for entering executing mode.  A stale or unreachable broker
            raises within this budget instead of hanging indefinitely.
        grant_timeout_s: Wall-clock seconds allowed for each HELICS time
            grant.  A stalled peer federate raises ``TimeoutError`` instead of
            blocking ``run()`` forever.
        max_time_drift_tolerance_s: Cumulative absolute time drift in seconds
            the federate tolerates before raising. ``None`` (default) leaves
            the drift unbounded and only accumulated. The tolerance is the
            dwelling federate's own rule (docs/cosim.md's drift clause: the
            ONE boundary behavior, time included).
    """

    def __init__(
        self,
        fleet: PySteppableFleet,
        fed_name: str,
        broker_address: str = "localhost",
        core_type: str = "zmq",
        time_offset_s: float = 0.0,
        connect_timeout_s: float = DEFAULT_CONNECT_TIMEOUT_S,
        grant_timeout_s: float = DEFAULT_GRANT_TIMEOUT_S,
        max_time_drift_tolerance_s: float | None = None,
    ) -> None:
        self._fleet = fleet
        self._fed_name = fed_name
        self._broker_address = broker_address
        self._core_type = core_type
        self._time_offset_s = time_offset_s
        self._connect_timeout_s = validate_timeout(connect_timeout_s, "connect_timeout_s")
        self._grant_timeout_s = validate_timeout(grant_timeout_s, "grant_timeout_s")

        self._time_res_s = float(fleet.time_res_s())
        self._total_steps = int(fleet.total_steps())
        self._n_dwellings = len(fleet)
        _LOG.info(
            "HELICS fleet federate %s period %.1fs, total_steps=%d, n_dwellings=%d",
            fed_name,
            self._time_res_s,
            self._total_steps,
            self._n_dwellings,
        )

        self._fed = create_value_federate(
            fed_name, core_type, broker_address, self._connect_timeout_s, self._federate_info
        )

        self._set_flag(helics.HELICS_FLAG_TERMINATE_ON_ERROR, True)

        self._pub_aggregate_power: HelicsPublicationLike | None = None
        self._pub_aggregate_reactive: HelicsPublicationLike | None = None
        self._pub_aggregate_interchange: HelicsPublicationLike | None = None
        self._pub_dwelling_power: list[HelicsPublicationLike] = []
        self._pub_dwelling_reactive: list[HelicsPublicationLike] = []
        self._pub_dwelling_interchange: list[HelicsPublicationLike] = []
        self._pub_dwelling_islanded: list[HelicsPublicationLike] = []
        self._pub_dwelling_bus_voltage: list[HelicsPublicationLike] = []
        self._pub_dwelling_unserved: list[HelicsPublicationLike] = []
        self._pub_dwelling_excess: list[HelicsPublicationLike] = []

        self._pub_aggregate_zone_temp: HelicsPublicationLike | None = None
        self._pub_aggregate_soc: HelicsPublicationLike | None = None
        self._pub_dwelling_zone_temp: list[list[HelicsPublicationLike]] = []
        self._pub_dwelling_equipment_power: list[list[HelicsPublicationLike]] = []
        self._pub_dwelling_equipment_soc: list[list[HelicsPublicationLike]] = []
        self._pub_dwelling_equipment_mode: list[list[HelicsPublicationLike]] = []

        self._sub_voltage_all: HelicsSubscriptionLike | None = None
        self._sub_voltage_dwelling: list[HelicsSubscriptionLike] = []
        self._sub_control: HelicsSubscriptionLike | None = None
        self._sub_price: HelicsSubscriptionLike | None = None
        self._sub_export_price: HelicsSubscriptionLike | None = None
        self._sub_ghg_intensity: HelicsSubscriptionLike | None = None
        self._sub_frequency: HelicsSubscriptionLike | None = None

        self._publication_configs: list[HELICSPublicationConfig] = []
        self._subscription_configs: list[HELICSSubscriptionConfig] = []
        self._finalized = False
        self._federation_terminated = False
        self._last_voltage_all_out_of_range = False
        self._last_per_dwelling_voltage_out_of_range = False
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
        self._time_drift_cumulative_s = 0.0

    def register_publications(
        self,
        prefix: str = "",
        required_keys: set[str] | None = None,
    ) -> list[HELICSPublicationConfig]:
        """Register aggregate and per-dwelling typed double publications.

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
        aggregate_power_name = "aggregate_power_w"
        aggregate_reactive_name = "aggregate_reactive_var"
        aggregate_interchange_name = "aggregate_grid_interchange_w"
        self._pub_aggregate_power = self._fed.register_publication(aggregate_power_name, "double")
        self._pub_aggregate_reactive = self._fed.register_publication(
            aggregate_reactive_name, "double"
        )
        self._pub_aggregate_interchange = self._fed.register_publication(
            aggregate_interchange_name, "double"
        )

        set_publication_info(self._pub_aggregate_power, "units=W")
        set_publication_info(self._pub_aggregate_reactive, "units=VAR")
        set_publication_info(self._pub_aggregate_interchange, "units=W")

        self._pub_dwelling_power = []
        self._pub_dwelling_reactive = []
        configs: list[HELICSPublicationConfig] = [
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{aggregate_power_name}"),
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{aggregate_reactive_name}"),
            HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{aggregate_interchange_name}"),
        ]

        # Per-dwelling power and reactive (existing)
        self._pub_dwelling_interchange = []
        self._pub_dwelling_islanded = []
        self._pub_dwelling_bus_voltage = []
        self._pub_dwelling_unserved = []
        self._pub_dwelling_excess = []
        for dwelling_index in range(self._n_dwellings):
            power_name = f"dwelling_{dwelling_index}/total_power_w"
            reactive_name = f"dwelling_{dwelling_index}/reactive_power_var"
            pub_power = self._fed.register_publication(power_name, "double")
            pub_reactive = self._fed.register_publication(reactive_name, "double")
            self._pub_dwelling_power.append(pub_power)
            self._pub_dwelling_reactive.append(pub_reactive)
            set_publication_info(pub_power, "units=W")
            set_publication_info(pub_reactive, "units=VAR")
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{power_name}"))
            configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{reactive_name}"))

            # The grid-facing publications (docs/cosim.md): per dwelling,
            # mirroring the per-dwelling voltage pattern. The interchange
            # is exactly 0.0 whenever the utility is out (the breaker is
            # open), the meter's net flow otherwise.
            pub_interchange = self._fed.register_publication(
                f"dwelling_{dwelling_index}/grid_interchange_w", "double"
            )
            pub_islanded = self._fed.register_publication(
                f"dwelling_{dwelling_index}/islanded", "double"
            )
            pub_bus_voltage = self._fed.register_publication(
                f"dwelling_{dwelling_index}/bus_voltage_pu", "double"
            )
            pub_unserved = self._fed.register_publication(
                f"dwelling_{dwelling_index}/island_unserved_w", "double"
            )
            pub_excess = self._fed.register_publication(
                f"dwelling_{dwelling_index}/island_excess_w", "double"
            )
            set_publication_info(pub_interchange, "units=W")
            set_publication_info(pub_islanded, "units=flag")
            set_publication_info(pub_bus_voltage, "units=pu")
            set_publication_info(pub_unserved, "units=W")
            set_publication_info(pub_excess, "units=W")
            self._pub_dwelling_interchange.append(pub_interchange)
            self._pub_dwelling_islanded.append(pub_islanded)
            self._pub_dwelling_bus_voltage.append(pub_bus_voltage)
            self._pub_dwelling_unserved.append(pub_unserved)
            self._pub_dwelling_excess.append(pub_excess)
            for key in (
                f"dwelling_{dwelling_index}/grid_interchange_w",
                f"dwelling_{dwelling_index}/islanded",
                f"dwelling_{dwelling_index}/bus_voltage_pu",
                f"dwelling_{dwelling_index}/island_unserved_w",
                f"dwelling_{dwelling_index}/island_excess_w",
            ):
                configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{key}"))

        # Aggregate zone temperature publication (mean across fleet)
        agg_zone_temp_name = "aggregate_zone_temp_c"
        self._pub_aggregate_zone_temp = self._fed.register_publication(agg_zone_temp_name, "double")
        set_publication_info(self._pub_aggregate_zone_temp, "units=degC")
        configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{agg_zone_temp_name}"))

        # Aggregate SOC publication (mean across fleet)
        agg_soc_name = "aggregate_soc_pct"
        self._pub_aggregate_soc = self._fed.register_publication(agg_soc_name, "double")
        set_publication_info(self._pub_aggregate_soc, "units=pct")
        configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{agg_soc_name}"))

        # Per-dwelling zone and equipment publications — each dwelling's
        # publication surface is sized to its own telemetry shape so
        # heterogeneous fleets (different zone/equipment counts per
        # dwelling) get the correct publications.
        self._pub_dwelling_zone_temp = []
        self._pub_dwelling_equipment_power = []
        self._pub_dwelling_equipment_soc = []
        self._pub_dwelling_equipment_mode = []
        for dwelling_index in range(self._n_dwellings):
            dwelling_telemetry = self._fleet.telemetry(dwelling_index)
            zonedata = dwelling_telemetry.zone()
            zone_count = len(list(zonedata.get("names", [])))
            equipdata = dwelling_telemetry.equipment()
            equip_count = len(list(equipdata.get("names", [])))

            dwelling_zone_pubs: list[HelicsPublicationLike] = []
            for zi in range(zone_count):
                key = f"dwelling_{dwelling_index}/zone_{zi}/temp_air_c"
                pub = self._fed.register_publication(key, "double")
                set_publication_info(pub, "units=degC")
                dwelling_zone_pubs.append(pub)
                configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{key}"))
            self._pub_dwelling_zone_temp.append(dwelling_zone_pubs)

            dw_power_pubs: list[HelicsPublicationLike] = []
            dw_soc_pubs: list[HelicsPublicationLike] = []
            dw_mode_pubs: list[HelicsPublicationLike] = []
            for ei in range(equip_count):
                p_key = f"dwelling_{dwelling_index}/equipment_{ei}/power_w"
                s_key = f"dwelling_{dwelling_index}/equipment_{ei}/soc_pct"
                m_key = f"dwelling_{dwelling_index}/equipment_{ei}/operating_mode"

                pub_p = self._fed.register_publication(p_key, "double")
                set_publication_info(pub_p, "units=W")
                dw_power_pubs.append(pub_p)
                configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{p_key}"))

                pub_s = self._fed.register_publication(s_key, "double")
                set_publication_info(pub_s, "units=pct")
                dw_soc_pubs.append(pub_s)
                configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{s_key}"))

                pub_m = self._fed.register_publication(m_key, "double")
                set_publication_info(pub_m, "units=enum")
                dw_mode_pubs.append(pub_m)
                configs.append(HELICSPublicationConfig(key=f"{prefix}{self._fed_name}/{m_key}"))
            self._pub_dwelling_equipment_power.append(dw_power_pubs)
            self._pub_dwelling_equipment_soc.append(dw_soc_pubs)
            self._pub_dwelling_equipment_mode.append(dw_mode_pubs)

        self._publication_configs = configs
        if required_keys is not None:
            self._required_publication_keys = set(required_keys)
        _LOG.info(
            "HELICS fleet federate %s registered %d publications: %s",
            self._fed_name,
            len(configs),
            [c.key for c in configs],
        )
        return list(self._publication_configs)

    def register_subscriptions(
        self,
        voltage_topic: str | None = None,
        per_dwelling_voltage_topics: list[str] | None = None,
        control_topic: str | None = None,
        price_topic: str | None = None,
        export_price_topic: str | None = None,
        ghg_intensity_topic: str | None = None,
        frequency_topic: str | None = None,
        required_keys: set[str] | None = None,
    ) -> list[HELICSSubscriptionConfig]:
        """Register fleet-wide/per-dwelling voltage, control, price, and frequency subscriptions.

        The registration order is the update mask's bit order: the
        fleet-wide voltage, the per-dwelling voltages, then control, then
        price, then the price channel's companion fields, then frequency.

        Args:
            voltage_topic: Fleet-wide voltage topic (applied to all dwellings).
            per_dwelling_voltage_topics: Explicit per-dwelling voltage topics.
                Length must match the fleet size.  These are only registered when
                provided -- they are **not** auto-derived from ``voltage_topic``.
            control_topic: JSON control topic for equipment setpoints.
            price_topic: Fleet-wide price topic (applied to all dwellings).
            export_price_topic: Fleet-wide export price topic. Registered
                beside ``price_topic`` at ``grid/export_price`` unless the
                caller names another; the price channel's three fields
                share one presence.
            ghg_intensity_topic: Fleet-wide carbon-intensity topic (kg
                CO2e/kWh). Registered beside ``price_topic`` at
                ``grid/ghg_intensity`` unless the caller names another.
            frequency_topic: Fleet-wide frequency topic (applied to all dwellings).
            required_keys: Optional set of fully-qualified subscription keys that
                must be registered. After entering execution mode, any missing
                required key is logged as an error.
        """
        # Validate before touching any state or registering anything: a
        # rejected re-registration must leave the prior registrations, their
        # handles, and the configs exactly as they were.
        if (
            per_dwelling_voltage_topics is not None
            and len(per_dwelling_voltage_topics) != self._n_dwellings
        ):
            raise ValueError(
                f"per_dwelling_voltage_topics length ({len(per_dwelling_voltage_topics)}) "
                f"must match fleet size ({self._n_dwellings})"
            )

        configs: list[HELICSSubscriptionConfig] = []

        self._sub_voltage_dwelling = []
        if voltage_topic is not None:
            self._sub_voltage_all = self._fed.register_subscription(voltage_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=voltage_topic, type="double"))
        else:
            self._sub_voltage_all = None

        if per_dwelling_voltage_topics is not None:
            for key in per_dwelling_voltage_topics:
                subscription = self._fed.register_subscription(key, "double")
                self._sub_voltage_dwelling.append(subscription)
                configs.append(HELICSSubscriptionConfig(key=key, type="double"))

        if control_topic is not None:
            self._sub_control = self._fed.register_subscription(control_topic, "string")
            configs.append(HELICSSubscriptionConfig(key=control_topic, type="string"))
        else:
            self._sub_control = None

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
            self._sub_price = None
            self._sub_export_price = None
            self._sub_ghg_intensity = None

        if frequency_topic is not None:
            self._sub_frequency = self._fed.register_subscription(frequency_topic, "double")
            configs.append(HELICSSubscriptionConfig(key=frequency_topic, type="double"))
        else:
            self._sub_frequency = None

        self._subscription_configs = configs
        if required_keys is not None:
            self._required_subscription_keys = set(required_keys)
        _LOG.info(
            "HELICS fleet federate %s registered %d subscriptions: %s",
            self._fed_name,
            len(configs),
            [c.key for c in configs],
        )
        return list(self._subscription_configs)

    def run(self) -> None:
        """Run HELICS-coupled stepping loop until fleet timesteps are exhausted.

        Each fleet step advances state from ``sim_time_s`` to
        ``sim_time_s + time_res_s``, so the HELICS time to request is the
        *exit* time of the interval, not its entry time -- a federate is
        already at simulation time 0 immediately after
        ``enter_executing_mode()``, and HELICS never re-grants a time at or
        before the federate's current time, so requesting entry time 0 for
        the first step would be granted the *next* period boundary instead,
        silently shifting every subsequent request one period late.
        """
        try:
            if self._pub_aggregate_power is None or self._pub_aggregate_reactive is None:
                raise RuntimeError(
                    "Publications are not registered; call register_publications() first"
                )

            self._enter_executing_mode()
            self._verify_registration_completeness()
            self._verify_helics_counts()
            sim_time_s = 0.0
            step_count = 0
            self._time_drift_cumulative_s = 0.0
            while not self._fleet.is_finished():
                if step_count >= self._total_steps:
                    _LOG.warning(
                        "Fleet exceeded configured total_steps=%d; terminating loop defensively",
                        self._total_steps,
                    )
                    break

                exit_time_s = sim_time_s + self._time_res_s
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

                # The dwelling federate's own drift rule (docs/cosim.md's
                # drift clause): the absolute difference between requested
                # and granted times accumulates across the run, and a
                # tolerance's breach raises rather than silently skewing
                # the federation.
                step_drift = abs(granted - exit_time_s)
                self._time_drift_cumulative_s += step_drift
                step_count += 1
                if step_count % 1000 == 0:
                    _LOG.info(
                        "Time drift at step %d: %.9f seconds",
                        step_count,
                        self._time_drift_cumulative_s,
                    )
                if (
                    self._max_time_drift_tolerance_s is not None
                    and self._time_drift_cumulative_s > self._max_time_drift_tolerance_s
                ):
                    raise RuntimeError(
                        f"Time drift {self._time_drift_cumulative_s:.9f}s "
                        f"exceeds tolerance {self._max_time_drift_tolerance_s:.9f}s "
                        f"at step {step_count}"
                    )

                self._read_subscriptions()
                self._fleet.step()
                self._publish_results()

                sim_time_s = exit_time_s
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

    def _apply_price_field_all(self, sub: HelicsSubscriptionLike, key: str, units: str) -> None:
        """Apply one price channel field to every dwelling: the dwelling
        federate's boundary behavior applied exactly (docs/cosim.md), per
        field.

        A non-finite value is refused before the setter, flagged invalid
        and counted, never applied. A negative value warns, counts and is
        still applied (a negative tariff is a real scenario; the warning
        is the diagnostic). The named field applies alone through the
        per-field update: the other fields' stored values are preserved.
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
                self._fleet.update_price_signal_all({key: value})
        except Exception as exc:  # noqa: BLE001 - one bad channel must not abort the step
            _LOG.warning("Failed to apply the fleet-wide %s signal: %s", key, exc)

    def _read_subscriptions(self) -> None:
        self._last_voltage_all_out_of_range = False
        self._last_per_dwelling_voltage_out_of_range = False
        self._last_price_negative = False
        self._last_price_non_finite = False
        self._last_frequency_out_of_range = False
        self._control_clamped = 0
        self._update_mask = 0
        self._stale_subscription_count = 0

        # Track stale subscription counts and build update mask.
        # Bits match _subscription_configs order (register_subscriptions'
        # registration order): bit 0 = fleet-wide voltage, bits 1..N =
        # per-dwelling voltages, then control, then the price channel's
        # three fields (import, export, GHG), then frequency last.
        # is_updated() is called exactly once per subscription so that
        # stale tracking and business logic share the same result.
        _sub_objs: list[HelicsSubscriptionLike] = []
        if self._sub_voltage_all is not None:
            _sub_objs.append(self._sub_voltage_all)
        _sub_objs.extend(self._sub_voltage_dwelling)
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

            if self._sub_voltage_all is not None and _update_by_sub.get(
                self._sub_voltage_all, False
            ):
                try:
                    voltage_pu = float(self._sub_voltage_all.double)
                    if not voltage_pu_admitted(voltage_pu):
                        # The ONE boundary behavior (the dwelling federate's
                        # exactly): the refused set - a negative value, a
                        # value in (0.0, 0.5) below the band floor, a value
                        # above 1.5, a non-finite value - is flagged,
                        # counted and never applied; the dwellings keep
                        # their last valid voltage. Exactly 0.0 admitted is
                        # the utility-outage signal, the engine's own
                        # contract.
                        self._last_voltage_all_out_of_range = True
                        _LOG.warning(
                            "Fleet-wide grid voltage %r pu outside the contract (exactly 0.0 = "
                            "utility outage, or a finite value in [%.1f, %.1f] pu); "
                            "check that the external federate publishes per-unit (not volts). "
                            "Value not applied; keeping last valid voltage.",
                            voltage_pu,
                            VOLTAGE_PU_MIN,
                            VOLTAGE_PU_MAX,
                        )
                    else:
                        self._fleet.set_grid_voltage_all(voltage_pu)
                except Exception as exc:  # noqa: BLE001 - a rejected voltage must not abort the step
                    _LOG.warning("Failed to apply fleet-wide grid voltage: %s", exc)

            for dwelling_index, subscription in enumerate(self._sub_voltage_dwelling):
                if _update_by_sub.get(subscription, False):
                    try:
                        voltage_pu = float(subscription.double)
                        if not voltage_pu_admitted(voltage_pu):
                            # The ONE boundary behavior: out-of-band and
                            # non-finite values are flagged, counted and
                            # never applied; exactly 0.0 admitted is the
                            # utility-outage signal.
                            self._last_per_dwelling_voltage_out_of_range = True
                            _LOG.warning(
                                "Grid voltage for dwelling %d %r pu outside the contract (exactly "
                                "0.0 = utility outage, or a finite value in [%.1f, %.1f] pu); "
                                "value not applied; keeping last valid voltage.",
                                dwelling_index,
                                voltage_pu,
                                VOLTAGE_PU_MIN,
                                VOLTAGE_PU_MAX,
                            )
                        else:
                            self._fleet.set_grid_voltage(dwelling_index, voltage_pu)
                    except Exception as exc:  # noqa: BLE001 - a rejected voltage must not abort the step
                        _LOG.warning(
                            "Failed to apply grid voltage for dwelling %d: %s",
                            dwelling_index,
                            exc,
                        )

            if self._sub_price is not None and _update_by_sub.get(self._sub_price, False):
                self._apply_price_field_all(self._sub_price, "electricity_price", "currency/kWh")

            if self._sub_export_price is not None and _update_by_sub.get(
                self._sub_export_price, False
            ):
                self._apply_price_field_all(self._sub_export_price, "export_price", "currency/kWh")

            if self._sub_ghg_intensity is not None and _update_by_sub.get(
                self._sub_ghg_intensity, False
            ):
                self._apply_price_field_all(self._sub_ghg_intensity, "ghg_intensity", "kg CO2e/kWh")

            if self._sub_frequency is not None and _update_by_sub.get(self._sub_frequency, False):
                try:
                    frequency_hz = float(self._sub_frequency.double)
                    if (
                        not math.isfinite(frequency_hz)
                        or frequency_hz < FREQUENCY_HZ_MIN
                        or frequency_hz > FREQUENCY_HZ_MAX
                    ):
                        # The ONE boundary behavior on the fleet's own
                        # frequency channel: a value outside [40, 80] Hz or
                        # non-finite is flagged, counted and never applied;
                        # the dwellings keep their last valid frequency.
                        self._last_frequency_out_of_range = True
                        _LOG.warning(
                            "Grid frequency %r Hz outside expected range [%.1f, %.1f]; "
                            "value not applied; keeping last valid frequency.",
                            frequency_hz,
                            FREQUENCY_HZ_MIN,
                            FREQUENCY_HZ_MAX,
                        )
                    else:
                        self._fleet.set_frequency_all(frequency_hz)
                except Exception as exc:  # noqa: BLE001 - a rejected frequency must not abort the step
                    _LOG.warning("Failed to apply grid frequency: %s", exc)

            if self._sub_control is None or not _update_by_sub.get(self._sub_control, False):
                return

            try:
                payload = json.loads(self._sub_control.string)
            except (TypeError, ValueError) as exc:
                _LOG.warning("Invalid control payload JSON: %s", exc)
                return

            try:
                controls = self._iter_control_entries(payload)
            except ValueError as exc:
                _LOG.warning("Invalid control message shape: %s", exc)
                return

            for dwelling_index, equipment_name, signal_dict in controls:
                if dwelling_index < 0 or dwelling_index >= self._n_dwellings:
                    _LOG.warning(
                        "Control payload references invalid dwelling index %d", dwelling_index
                    )
                    continue
                clamped = validate_control_signal(signal_dict, equipment_name, _LOG)
                self._control_clamped += clamped
                try:
                    signal = ControlSignal.from_dict(signal_dict)
                    self._fleet.apply_control(dwelling_index, equipment_name, signal)
                except (ValueError, TypeError, KeyError) as exc:
                    _LOG.warning(
                        "Failed to apply control for dwelling %d equipment '%s': %s",
                        dwelling_index,
                        equipment_name,
                        exc,
                    )

        finally:
            if self._control_clamped > 0:
                self._range_violations_total += self._control_clamped
            if self._last_voltage_all_out_of_range:
                self._range_violations_total += 1
            if self._last_per_dwelling_voltage_out_of_range:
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
                "incoming data on this topic will not reach the dwelling models",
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
        aggregate_power_w = 0.0
        aggregate_reactive_var = 0.0
        aggregate_interchange_w = 0.0
        total_zone_temp = 0.0
        total_zone_count = 0
        total_soc = 0.0
        total_soc_count = 0

        for dwelling_index in range(self._n_dwellings):
            telemetry = self._fleet.telemetry(dwelling_index)
            power_w = float(telemetry.total_power_w)
            reactive_var = float(telemetry.reactive_power_var)

            aggregate_power_w += power_w
            aggregate_reactive_var += reactive_var

            # Per-dwelling power (existing)
            if dwelling_index < len(self._pub_dwelling_power):
                self._pub_dwelling_power[dwelling_index].publish(power_w)
            if dwelling_index < len(self._pub_dwelling_reactive):
                self._pub_dwelling_reactive[dwelling_index].publish(reactive_var)

            # The grid-facing publications (docs/cosim.md), per dwelling:
            # the interchange exactly 0.0 whenever the utility is out (the
            # breaker is open), the meter's net flow otherwise. Direct
            # attribute access: a telemetry object without the grid-facing
            # fields must fail loudly here, never silently publish a
            # stale-quantity substitute.
            interchange_w = float(telemetry.grid_interchange_w)
            if dwelling_index < len(self._pub_dwelling_interchange):
                self._pub_dwelling_interchange[dwelling_index].publish(interchange_w)
            # The fleet's demand channel (docs/cosim.md): the summed grid
            # interchange, not the summed premise balance. An islanded
            # dwelling's interchange is exactly 0.0 at the open breaker, so
            # an all-islanded fleet's aggregate reads exactly 0.0 on bits
            # (a sum of zeros), and the islands' internal imbalances never
            # surface as a phantom grid load.
            aggregate_interchange_w += interchange_w
            if dwelling_index < len(self._pub_dwelling_islanded):
                self._pub_dwelling_islanded[dwelling_index].publish(
                    1.0 if telemetry.islanded else 0.0
                )
            if dwelling_index < len(self._pub_dwelling_bus_voltage):
                self._pub_dwelling_bus_voltage[dwelling_index].publish(
                    float(telemetry.bus_voltage_pu)
                )
            if dwelling_index < len(self._pub_dwelling_unserved):
                self._pub_dwelling_unserved[dwelling_index].publish(
                    float(telemetry.island_unserved_w)
                )
            if dwelling_index < len(self._pub_dwelling_excess):
                self._pub_dwelling_excess[dwelling_index].publish(
                    float(telemetry.island_excess_w)
                )

            # Per-dwelling zone temperatures
            if dwelling_index < len(self._pub_dwelling_zone_temp):
                zonedata = telemetry.zone()
                temps: list[float] = list(zonedata.get("temperature_c", []))
                for zi, pub in enumerate(self._pub_dwelling_zone_temp[dwelling_index]):
                    if zi < len(temps):
                        value = float(temps[zi])
                        pub.publish(value)
                        total_zone_temp += value
                        total_zone_count += 1

            # Per-dwelling equipment power, SOC, mode
            equipdata = telemetry.equipment()
            powers: list[float] = list(equipdata.get("power_w", []))
            socs: list[float] = list(equipdata.get("soc", []))
            modes: list[float] = list(equipdata.get("modes", []))

            if dwelling_index < len(self._pub_dwelling_equipment_power):
                for ei, pub in enumerate(self._pub_dwelling_equipment_power[dwelling_index]):
                    if ei < len(powers):
                        pub.publish(float(powers[ei]))
            if dwelling_index < len(self._pub_dwelling_equipment_soc):
                for ei, pub in enumerate(self._pub_dwelling_equipment_soc[dwelling_index]):
                    if ei < len(socs):
                        soc_val = float(socs[ei]) * 100.0  # fraction -> pct
                        pub.publish(soc_val)
                        total_soc += soc_val
                        total_soc_count += 1
            if dwelling_index < len(self._pub_dwelling_equipment_mode):
                for ei, pub in enumerate(self._pub_dwelling_equipment_mode[dwelling_index]):
                    if ei < len(modes):
                        pub.publish(float(modes[ei]))

        if self._pub_aggregate_power is None or self._pub_aggregate_reactive is None:
            raise RuntimeError(
                "Publications are not registered; call register_publications() first"
            )
        self._pub_aggregate_power.publish(aggregate_power_w)
        self._pub_aggregate_reactive.publish(aggregate_reactive_var)
        if self._pub_aggregate_interchange is None:
            raise RuntimeError(
                "Publications are not registered; call register_publications() first"
            )
        self._pub_aggregate_interchange.publish(aggregate_interchange_w)

        _published_count = (
            3  # aggregate power + reactive + grid interchange
            + len(self._pub_dwelling_power)
            + len(self._pub_dwelling_reactive)
            + len(self._pub_dwelling_interchange)
            + len(self._pub_dwelling_islanded)
            + len(self._pub_dwelling_bus_voltage)
            + len(self._pub_dwelling_unserved)
            + len(self._pub_dwelling_excess)
            + sum(len(pubs) for pubs in self._pub_dwelling_zone_temp)
            + sum(len(pubs) for pubs in self._pub_dwelling_equipment_power)
            + sum(len(pubs) for pubs in self._pub_dwelling_equipment_soc)
            + sum(len(pubs) for pubs in self._pub_dwelling_equipment_mode)
        )

        # Aggregate zone temperature (mean across fleet)
        if self._pub_aggregate_zone_temp is not None:
            agg_zone_temp = (total_zone_temp / total_zone_count) if total_zone_count > 0 else 0.0
            self._pub_aggregate_zone_temp.publish(agg_zone_temp)
            _published_count += 1

        # Aggregate SOC (mean across fleet)
        if self._pub_aggregate_soc is not None:
            agg_soc = (total_soc / total_soc_count) if total_soc_count > 0 else 0.0
            self._pub_aggregate_soc.publish(agg_soc)
            _published_count += 1

        _LOG.debug(
            "HELICS fleet federate %s published %d signals at step %d",
            self._fed_name,
            _published_count,
            self._fleet.current_step(),
        )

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
        # multi-rate co-simulations. The fleet's actual step cadence is
        # controlled by the while-loop over self._time_res_s, not by this property.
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

    @property
    def helics_voltage_all_valid(self) -> bool:
        """True when the most recent fleet-wide voltage subscription was
        admitted: the outage's exactly 0.0, or a finite value in [0.5, 1.5] pu."""
        return not self._last_voltage_all_out_of_range

    @property
    def per_dwelling_voltage_valid(self) -> bool:
        """True when all per-dwelling voltage subscriptions were admitted this
        timestep (the outage's exactly 0.0, or a finite value in [0.5, 1.5] pu)."""
        return not self._last_per_dwelling_voltage_out_of_range

    @property
    def helics_frequency_valid(self) -> bool:
        """True when the most recent frequency subscription was a finite value
        in [40, 80] Hz."""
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
        """Cumulative count of all range violations (voltage, price, frequency,
        control) across the run."""
        return self._range_violations_total

    @property
    def time_drift_cumulative_s(self) -> float:
        """Cumulative absolute time drift in seconds accumulated across the run."""
        return self._time_drift_cumulative_s

    def get_diagnostic_row(self) -> dict[str, object]:
        """Return a dict of HELICS diagnostic fields for this timestep.

        Keys: ``helics_voltage_all_valid`` (bool), ``per_dwelling_voltage_valid`` (bool),
        ``helics_frequency_valid`` (bool), ``helics_price_valid`` (bool),
        ``helics_control_clamped`` (int),
        ``helics_range_violations_total`` (int),
        ``helics_stale_subscription_count`` (int),
        ``helics_update_mask`` (int).

        Callers can collect these per-timestep and write to a CSV or telemetry sink.
        """
        return {
            "helics_voltage_all_valid": self.helics_voltage_all_valid,
            "per_dwelling_voltage_valid": self.per_dwelling_voltage_valid,
            "helics_frequency_valid": self.helics_frequency_valid,
            "helics_price_valid": self.helics_price_valid,
            "helics_control_clamped": self.helics_control_clamped,
            "helics_range_violations_total": self.helics_range_violations_total,
            "helics_stale_subscription_count": self._stale_subscription_count,
            "helics_update_mask": self._update_mask,
        }

    def _iter_control_entries(self, payload: Any) -> list[tuple[int, str, dict[str, Any]]]:
        if not is_json_object(payload):
            raise ValueError("Control payload must decode to a JSON object")

        if not payload:
            return []

        if any(self._is_negative_int_like(key) for key in payload):
            raise ValueError("Control payload dwelling indices must be non-negative")

        keys_are_dwelling_indices = all(self._is_int_like(key) for key in payload)

        entries: list[tuple[int, str, dict[str, Any]]] = []
        if keys_are_dwelling_indices:
            for dwelling_key, body in payload.items():
                dwelling_index = int(dwelling_key)
                for equipment, signal in self._iter_equipment_entries(body):
                    entries.append((dwelling_index, equipment, signal))
            return entries

        if any(self._is_int_like(key) for key in payload):
            raise ValueError("Control payload may not mix dwelling indices with equipment names")

        for equipment, signal in self._iter_equipment_entries(payload):
            for dwelling_index in range(self._n_dwellings):
                entries.append((dwelling_index, equipment, signal))
        return entries

    @staticmethod
    def _is_int_like(value: Any) -> bool:
        # bool is an int subclass, but True/False are not dwelling indices.
        if isinstance(value, bool):
            return False
        if isinstance(value, int):
            return value >= 0
        if not isinstance(value, str):
            return False
        try:
            return int(value) >= 0
        except ValueError:
            return False

    @staticmethod
    def _is_negative_int_like(value: Any) -> bool:
        # bool is an int subclass, but True/False are not dwelling indices.
        if isinstance(value, bool):
            return False
        if isinstance(value, int):
            return value < 0
        if not isinstance(value, str):
            return False
        try:
            return int(value) < 0
        except ValueError:
            return False

    @staticmethod
    def _iter_equipment_entries(body: Any) -> list[tuple[str, dict[str, Any]]]:
        if not is_json_object(body):
            raise ValueError("Each control entry must be a JSON object")

        if "equipment" in body and "signal" in body:
            equipment = body["equipment"]
            signal = body["signal"]
            if not isinstance(equipment, str) or not is_json_object(signal):
                raise ValueError("Single-control payload requires string equipment + dict signal")
            return [(equipment, signal)]

        entries: list[tuple[str, dict[str, Any]]] = []
        for item_key, item_value in body.items():
            if not is_json_object(item_value):
                raise ValueError("Multi-control payload must be {str: dict}")
            entries.append((item_key, item_value))
        return entries
