"""Shared HELICS value-federate orchestration primitives.

Both the single-dwelling and fleet federates run the same lifecycle: create a
value federate, bound every blocking call with a wall-clock deadline, register
publications and subscriptions, poll the subscriptions for updates, validate
the grid signals against the contract bands, accumulate time drift, and signal
completion. This base owns those primitives. Each subclass keeps its own
linear ``run()`` loop, its own publication and subscription surface, and its
own control-message dispatch.
"""

from __future__ import annotations

import logging
import math
from collections.abc import Callable

from ._helics import helics
from ._signals import (
    FREQUENCY_HZ_MAX,
    FREQUENCY_HZ_MIN,
    STALE_SUBSCRIPTION_THRESHOLD,
    VOLTAGE_PU_MAX,
    VOLTAGE_PU_MIN,
    frequency_hz_admitted,
    voltage_pu_admitted,
)
from ._types import (
    HelicsFederateInfoLike,
    HelicsFederateLike,
    HELICSPublicationConfig,
    HELICSSubscriptionConfig,
    HelicsSubscriptionLike,
    validate_timeout,
)
from .federate import (
    DEFAULT_CONNECT_TIMEOUT_S,
    DEFAULT_GRANT_TIMEOUT_S,
    create_value_federate,
    enter_executing_mode_with_timeout,
    request_time_with_timeout,
)


class HELICSOrchestrator:
    """Base for a HELICS value federate wrapping a HARES simulation object.

    Args:
        fed_name: Unique name for this federate in the HELICS federation.
        broker_address: Broker address (host or host:port or tcp://host:port);
            the broker's name for an in-process core (``"inproc"``).
        core_type: HELICS core transport (e.g. ``"zmq"``).
        time_offset_s: HELICS time offset in seconds. Use a positive offset
            (e.g. ``1.0``) so that this federate steps *after* an aggregator
            federate at the same granted time, allowing the aggregator to
            publish control signals before this federate reads them.
        connect_timeout_s: Wall-clock seconds allowed for broker registration
            and for entering executing mode. A stale or unreachable broker
            raises within this budget instead of hanging indefinitely.
        grant_timeout_s: Wall-clock seconds allowed for each HELICS time
            grant. A stalled peer federate raises ``TimeoutError`` instead of
            blocking ``run()`` forever.
        max_time_drift_tolerance_s: Cumulative absolute time drift in seconds
            the federate tolerates before raising. ``None`` (default) leaves
            the drift unbounded and only accumulated.
    """

    def __init__(
        self,
        fed_name: str,
        broker_address: str = "localhost",
        core_type: str = "zmq",
        time_offset_s: float = 0.0,
        connect_timeout_s: float = DEFAULT_CONNECT_TIMEOUT_S,
        grant_timeout_s: float = DEFAULT_GRANT_TIMEOUT_S,
        max_time_drift_tolerance_s: float | None = None,
    ) -> None:
        self._fed_name = fed_name
        self._core_type = core_type
        self._time_offset_s = time_offset_s
        self._connect_timeout_s = validate_timeout(connect_timeout_s, "connect_timeout_s")
        self._grant_timeout_s = validate_timeout(grant_timeout_s, "grant_timeout_s")

        self._fed: HelicsFederateLike = create_value_federate(
            fed_name, core_type, broker_address, self._connect_timeout_s, self._federate_info
        )
        try:
            self._set_flag(helics.HELICS_FLAG_TERMINATE_ON_ERROR, True)
        except BaseException as failure:
            self._disconnect_after_constructor_failure(failure)
            raise

        self._publication_configs: list[HELICSPublicationConfig] = []
        self._subscription_configs: list[HELICSSubscriptionConfig] = []
        self._finalized = False
        self._federation_terminated = False
        self._last_price_negative = False
        self._last_price_non_finite = False
        self._last_frequency_out_of_range = False
        self._control_clamped = 0
        self._range_violations_total = 0
        self._stale_counts: dict[str, int] = {}
        self._update_mask = 0
        self._stale_subscription_count = 0
        self._required_publication_keys: set[str] = set()
        self._required_subscription_keys: set[str] = set()
        self._max_time_drift_tolerance_s = max_time_drift_tolerance_s
        self._time_drift_cumulative_s = 0.0

    @property
    def _logger(self) -> logging.Logger:
        """The subclass module's logger, so base primitives log under the
        federate's own logger name (``hares.helics.dwelling`` or
        ``hares.helics.fleet``)."""
        return logging.getLogger(type(self).__module__)

    def _disconnect_after_constructor_failure(self, failure: BaseException) -> None:
        """Release a new federate without replacing the construction error."""
        try:
            self._fed.disconnect()
        except helics.HelicsException as cleanup:
            failure.add_note(
                f"disconnecting federate '{self._fed_name}' after constructor failure "
                f"also failed: {cleanup}"
            )

    def finalize(self) -> None:
        """Disconnect the federate explicitly (idempotent)."""
        if self._finalized:
            return
        self._fed.disconnect()
        self._finalized = True

    def _enter_executing_mode(self) -> None:
        """Enter executing mode with a wall-clock deadline.

        On timeout the federate has already been torn down with a
        non-blocking disconnect, so ``finalize()`` must not issue a blocking
        ``disconnect()`` afterwards: it could hang on the same stale broker.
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

    def _prepare_run(self) -> None:
        """Enter executing mode and verify the registration surface."""
        self._enter_executing_mode()
        self._verify_registration_completeness()
        self._verify_helics_counts()

    def _request_step_grant(
        self, exit_time_s: float, handle_time_grant: Callable[[float, float], bool]
    ) -> float:
        """Request a step's exit time, republishing on intermediate grants.

        A grant before the requested time is an intermediate grant from a
        faster federate: publish the current results and re-request the same
        exit time until the grant reaches it. Returns the final grant.
        """
        granted = self._request_time(exit_time_s)
        while not handle_time_grant(exit_time_s, granted):
            self._publish_results()
            granted = self._request_time(exit_time_s)
        return granted

    def _record_step_drift(self, exit_time_s: float, granted: float, step_index: int) -> None:
        """Accumulate this step's absolute time drift, log it every 1,000
        steps, and raise when the cumulative drift exceeds the tolerance."""
        self._time_drift_cumulative_s += abs(granted - exit_time_s)
        if step_index % 1000 == 0:
            self._logger.info(
                "Time drift at step %d: %.9f seconds",
                step_index,
                self._time_drift_cumulative_s,
            )
        if (
            self._max_time_drift_tolerance_s is not None
            and self._time_drift_cumulative_s > self._max_time_drift_tolerance_s
        ):
            raise RuntimeError(
                f"Time drift {self._time_drift_cumulative_s:.9f}s "
                f"exceeds tolerance {self._max_time_drift_tolerance_s:.9f}s "
                f"at step {step_index}"
            )

    def _signal_completion(self) -> None:
        """Tell the federation this federate has no further time steps.

        A federate with no further steps must inform the broker so it can
        coordinate clean shutdown; otherwise peers stall at their next
        request_time() until the broker detects the drop. Best-effort: the
        broker detects the disconnect regardless.
        """
        try:
            self._logger.info(
                "HELICS federate %s signalling completion via "
                "request_time(HELICS_TIME_MAXTIME)",
                self._fed_name,
            )
            self._request_time(helics.HELICS_TIME_MAXTIME)
        except Exception:
            self._logger.warning(
                "HELICS federate %s request_time(HELICS_TIME_MAXTIME) failed "
                "during completion signalling",
                self._fed_name,
                exc_info=True,
            )

    def _verify_registration_completeness(self) -> tuple[set[str], set[str]]:
        """Check that every required publication and subscription key is registered.

        Logs an error for each required key that was not registered. This is a
        no-op when no required keys were configured.

        Returns:
            (missing_publications, missing_subscriptions): the sets of required
            keys that were not registered. Callers can inspect these to verify
            completeness without capturing log output.
        """
        registered_pub_keys: set[str] = {c.key for c in self._publication_configs}
        missing_pubs = self._required_publication_keys - registered_pub_keys
        for key in sorted(missing_pubs):
            self._logger.error(
                "Required publication '%s' was not registered; "
                "external federates subscribing to this topic will receive defaults",
                key,
            )

        registered_sub_keys: set[str] = {c.key for c in self._subscription_configs}
        missing_subs = self._required_subscription_keys - registered_sub_keys
        for key in sorted(missing_subs):
            self._logger.error(
                "Required subscription '%s' was not registered; "
                "incoming data on this topic will not reach the dwelling model",
                key,
            )

        return missing_pubs, missing_subs

    def _verify_helics_counts(self) -> None:
        """Query HELICS for actual publication and input counts.

        Compares the HELICS-reported counts against the configured config
        lists and logs a warning on mismatch. Degrades silently when the
        query API is missing or raises: the count query is diagnostic only.
        """
        try:
            actual_pub_count = helics.helicsFederateGetPublicationCount(self._fed)
        except Exception:  # noqa: BLE001 - the count query is diagnostic only; degrade silently
            return

        expected_pub_count = len(self._publication_configs)
        if actual_pub_count != expected_pub_count:
            self._logger.warning(
                "HELICS publication count mismatch: expected %d, HELICS reports %d",
                expected_pub_count,
                actual_pub_count,
            )

        try:
            actual_input_count = helics.helicsFederateGetInputCount(self._fed)
        except Exception:  # noqa: BLE001 - the count query is diagnostic only; degrade silently
            return

        expected_input_count = len(self._subscription_configs)
        if actual_input_count != expected_input_count:
            self._logger.warning(
                "HELICS subscription (input) count mismatch: expected %d, HELICS reports %d",
                expected_input_count,
                actual_input_count,
            )

    def _reset_diagnostics(self) -> None:
        """Clear the per-timestep diagnostic accumulators before polling."""
        self._last_price_negative = False
        self._last_price_non_finite = False
        self._last_frequency_out_of_range = False
        self._control_clamped = 0
        self._update_mask = 0
        self._stale_subscription_count = 0

    def _track_subscription_updates(
        self, sub_objs: list[HelicsSubscriptionLike]
    ) -> dict[HelicsSubscriptionLike, bool]:
        """Poll each subscription's update flag exactly once and fold the
        result into the stale counts and update mask.

        Returns the per-subscription update result for the caller's business
        logic, so stale tracking and application share one ``is_updated()``
        call. ``sub_objs`` is in ``_subscription_configs`` order.
        """
        updates = [sub.is_updated() for sub in sub_objs]
        update_by_sub = dict(zip(sub_objs, updates, strict=True))
        for bit_idx, (config, _sub_obj, updated) in enumerate(
            zip(self._subscription_configs, sub_objs, updates, strict=True)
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
                        self._logger.warning(
                            "Subscription '%s' has gone %d consecutive timesteps without data",
                            topic,
                            count,
                        )
        return update_by_sub

    def _record_range_violations(self, voltage_violations: int) -> None:
        """Fold this timestep's refusals into the cumulative violation count."""
        if self._control_clamped > 0:
            self._range_violations_total += self._control_clamped
        self._range_violations_total += voltage_violations
        if self._last_price_negative or self._last_price_non_finite:
            self._range_violations_total += 1
        if self._last_frequency_out_of_range:
            self._range_violations_total += 1

    def _apply_voltage(
        self,
        sub: HelicsSubscriptionLike,
        label: str,
        apply_value: Callable[[float], None],
        on_refuse: Callable[[], None],
    ) -> None:
        """Read and apply one voltage subscription.

        The contract's admitted set (docs/cosim.md): exactly 0.0 is the
        utility-outage signal and a finite value in [0.5, 1.5] pu is a
        connected grid voltage. An out-of-contract value is warned, never
        applied, and sets the caller's refusal flag. An unreadable value is
        warned and never applied.
        """
        try:
            voltage_pu = float(sub.double)
            if voltage_pu_admitted(voltage_pu):
                apply_value(voltage_pu)
                return
            on_refuse()
            self._logger.warning(
                "%s %r pu outside the contract (exactly 0.0 = utility outage, or a "
                "finite value in [%.1f, %.1f] pu); check that the external federate "
                "publishes per-unit (not volts). Value not applied; keeping last "
                "valid voltage.",
                label,
                voltage_pu,
                VOLTAGE_PU_MIN,
                VOLTAGE_PU_MAX,
            )
        except Exception as exc:  # noqa: BLE001 - a rejected voltage must not abort the step
            self._logger.warning("Failed to apply %s: %s", label, exc)

    def _apply_frequency(
        self, sub: HelicsSubscriptionLike, apply_value: Callable[[float], None]
    ) -> None:
        """Read and apply a grid-frequency subscription.

        A finite value in [40, 80] Hz is applied; an out-of-band or
        non-finite value is warned, counted, and never applied, so the
        caller keeps its last valid frequency.
        """
        try:
            frequency_hz = float(sub.double)
            if frequency_hz_admitted(frequency_hz):
                apply_value(frequency_hz)
                return
            self._last_frequency_out_of_range = True
            self._logger.warning(
                "Grid frequency %r Hz outside expected range [%.1f, %.1f]; "
                "value not applied; keeping last valid frequency.",
                frequency_hz,
                FREQUENCY_HZ_MIN,
                FREQUENCY_HZ_MAX,
            )
        except Exception as exc:  # noqa: BLE001 - a rejected frequency must not abort the step
            self._logger.warning("Failed to apply grid frequency: %s", exc)

    def _apply_price_field(
        self,
        sub: HelicsSubscriptionLike,
        key: str,
        units: str,
        apply_value: Callable[[dict[str, float | None]], None],
    ) -> None:
        """Apply one price channel field: the channel's one boundary behavior.

        A non-finite value (NaN or infinity) is refused before the setter,
        never applied, and counted: the engine's own setter rejects it (a NaN
        price's comparisons are always false, so the price actors'
        conditionals silently stop firing), and the one-sided negative check
        cannot catch it. A negative value is a real scenario: warned,
        counted, and applied. The named field applies alone, so the other
        fields' stored values are preserved (docs/cosim.md's subscription
        table).
        """
        try:
            value = float(sub.double)
            if not math.isfinite(value):
                self._last_price_non_finite = True
                self._logger.warning(
                    "The %s signal %r is not finite; expected a finite value in %s. "
                    "Value not applied; keeping last valid value.",
                    key,
                    value,
                    units,
                )
            else:
                if value < 0.0:
                    self._last_price_negative = True
                    self._logger.warning(
                        "The %s signal %.3f is negative; expected >= 0 %s",
                        key,
                        value,
                        units,
                    )
                apply_value({key: value})
        except Exception as exc:  # noqa: BLE001 - one bad channel must not abort the step
            self._logger.warning("Failed to apply the %s signal: %s", key, exc)

    def _publish_results(self) -> None:
        """Publish the current telemetry to the federation (subclass-provided)."""
        raise NotImplementedError("subclasses must implement _publish_results()")

    def _create_federate_info(self) -> HelicsFederateInfoLike:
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
        # at any time, including intermediate grants from faster federates in
        # multi-rate co-simulations. The federate's actual step cadence is
        # controlled by its own stepping loop, not by this property. A non-zero
        # period would prevent grants at non-period-aligned times, foreclosing
        # the intermediate-grant branch of _request_step_grant.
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
        """Cumulative count of range violations (voltage, price, frequency,
        control) across the run."""
        return self._range_violations_total

    @property
    def time_drift_cumulative_s(self) -> float:
        """Cumulative absolute time drift in seconds accumulated across the run."""
        return self._time_drift_cumulative_s
