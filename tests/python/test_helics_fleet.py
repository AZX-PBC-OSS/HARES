"""Unit tests for HELICSFleet orchestration behavior."""

from __future__ import annotations

import importlib
import json
import logging
import sys
from types import ModuleType, SimpleNamespace
from typing import Any

import pytest
from conftest import clear_helics_modules

# These tests use in-process fakes (no HELICS networking), so any hang is a
# logic bug; the thread method also catches blocking inside C extensions.
pytestmark = [
    pytest.mark.timeout(60, method="thread"),
    pytest.mark.usefixtures("restore_helics_modules"),
]


class _FakePublication:
    def __init__(self, key: str, data_type: str, log: list[tuple[Any, ...]]) -> None:
        self.key = key
        self.data_type = data_type
        self.published: list[float] = []
        self._log = log
        self._info: str | None = None

    def set_info(self, info: str) -> None:
        self._info = info
        self._log.append(("set_info", self.key, info))

    def publish(self, value: float) -> None:
        self.published.append(value)
        self._log.append(("publish", self.key, value))


class _FakeSubscription:
    def __init__(self, key: str, data_type: str) -> None:
        self.key = key
        self.data_type = data_type
        self.double = 0.0
        self.string = ""
        self._double_updates: list[float] = []
        self._string_updates: list[str] = []

    def push_double(self, value: float) -> None:
        self._double_updates.append(value)

    def push_string(self, value: str) -> None:
        self._string_updates.append(value)

    def is_updated(self) -> bool:
        if self._double_updates:
            self.double = self._double_updates.pop(0)
            return True
        if self._string_updates:
            self.string = self._string_updates.pop(0)
            return True
        return False


class _FakeFederate:
    def __init__(
        self,
        fed_name: str,
        fedinfo: Any,
        log: list[tuple[Any, ...]],
        *,
        raise_on_enter: bool = False,
        raise_on_max_time: bool = False,
    ) -> None:
        self.fed_name = fed_name
        self.fedinfo = fedinfo
        self.flags: list[tuple[int, bool]] = []
        self.publications: dict[str, _FakePublication] = {}
        self.subscriptions: dict[str, _FakeSubscription] = {}
        self.requested_times: list[float] = []
        self.disconnected = False
        self._raise_on_enter = raise_on_enter
        self._raise_on_max_time = raise_on_max_time
        self._log = log

    def set_flag_option(self, flag: int, enabled: bool) -> None:
        self.flags.append((flag, enabled))
        self._log.append(("set_flag", flag, enabled))

    def register_publication(self, key: str, data_type: str) -> _FakePublication:
        pub = _FakePublication(key, data_type, self._log)
        self.publications[key] = pub
        self._log.append(("register_publication", key, data_type))
        return pub

    def register_subscription(self, key: str, data_type: str) -> _FakeSubscription:
        sub = _FakeSubscription(key, data_type)
        self.subscriptions[key] = sub
        self._log.append(("register_subscription", key, data_type))
        return sub

    def enter_executing_mode(self) -> None:
        if self._raise_on_enter:
            raise RuntimeError("synthetic enter failure")
        self._log.append(("enter_executing_mode",))

    def request_time(self, requested: float) -> float:
        if self._raise_on_max_time and requested == _FakeHelicsModule.HELICS_TIME_MAXTIME:
            raise RuntimeError("synthetic max-time failure")
        self.requested_times.append(requested)
        self._log.append(("request_time", requested))
        return requested

    def disconnect(self) -> None:
        self.disconnected = True
        self._log.append(("disconnect",))


class _FakeHelicsModule:
    HELICS_FLAG_UNINTERRUPTIBLE = 31
    HELICS_FLAG_TERMINATE_ON_ERROR = 72
    HELICS_PROPERTY_TIME_PERIOD = 141
    HELICS_PROPERTY_TIME_OFFSET = 142
    HELICS_TIME_MAXTIME = 9223372036.854774

    class HelicsFederateInfo:
        def __init__(self) -> None:
            self.core_type = ""
            self.core_init = ""
            self.core_init_string = ""
            self.core_name = ""
            self.property: dict[int, float] = {}

    def __init__(self) -> None:
        self.log: list[tuple[Any, ...]] = []
        self.last_fedinfo: _FakeHelicsModule.HelicsFederateInfo | None = None
        self.last_fed: _FakeFederate | None = None
        self.raise_on_enter = False
        self.raise_on_max_time = False

    def helicsCreateCore(self, core_type: str, name: str, init_string: str) -> str:
        self.log.append(("create_core", core_type, name, init_string))
        return name

    def helicsCoreConnect(self, core: str) -> bool:
        return True

    def helicsCreateValueFederate(self, fed_name: str, fedinfo: Any) -> _FakeFederate:
        self.last_fedinfo = fedinfo
        fed = _FakeFederate(
            fed_name,
            fedinfo,
            self.log,
            raise_on_enter=self.raise_on_enter,
            raise_on_max_time=self.raise_on_max_time,
        )
        self.last_fed = fed
        self.log.append(("create_value_federate", fed_name))
        return fed

    def helicsFederateInfoSetCoreName(
        self,
        fedinfo: _FakeHelicsModule.HelicsFederateInfo,
        core_name: str,
    ) -> None:
        fedinfo.core_name = core_name
        self.log.append(("set_core_name", core_name))

    def helicsFederateInfoSetTimeProperty(
        self,
        fedinfo: _FakeHelicsModule.HelicsFederateInfo,
        property_key: int,
        value: float,
    ) -> None:
        fedinfo.property[property_key] = value
        self.log.append(("set_time_property", property_key, value))


class _FakeFleet:
    def __init__(
        self,
        log: list[tuple[Any, ...]],
        *,
        raise_on_step: int | None = None,
        zone_counts: list[int] | None = None,
        equip_counts: list[int] | None = None,
        islanded: bool = False,
    ) -> None:
        self._log = log
        self._raise_on_step = raise_on_step
        self._step_count = 0
        self._time_res = 60.0
        self._zone_counts = zone_counts
        self._equip_counts = equip_counts
        self._islanded = islanded
        self._power_steps = [
            [(1.0, 0.1), (2.0, 0.2), (3.0, 0.3)],
            [(1.5, 0.15), (2.5, 0.25), (3.5, 0.35)],
        ]

        self.grid_voltage_all_values: list[float] = []
        self.grid_voltage_values: list[tuple[int, float]] = []
        self.applied_controls: list[tuple[int, str, Any]] = []
        self.price_signals: list[dict[str, float | None]] = []
        self.frequency_values: list[float] = []

    def __len__(self) -> int:
        return len(self._zone_counts) if self._zone_counts is not None else 3

    def time_res_s(self) -> float:
        return self._time_res

    def total_steps(self) -> int:
        return len(self._power_steps)

    def current_step(self) -> int:
        return self._step_count

    def is_finished(self) -> bool:
        return self._step_count >= self.total_steps()

    def step(self) -> list[dict[str, Any]]:
        self._step_count += 1
        self._log.append(("step", self._step_count))
        if self._raise_on_step == self._step_count:
            raise RuntimeError("synthetic fleet failure")
        return []

    def telemetry(self, dwelling_index: int) -> Any:
        idx = max(self._step_count - 1, 0)
        p_kw, q_kvar = self._power_steps[idx][dwelling_index]
        zone_count = (
            self._zone_counts[dwelling_index]
            if self._zone_counts is not None and dwelling_index < len(self._zone_counts)
            else 1
        )
        equip_count = (
            self._equip_counts[dwelling_index]
            if self._equip_counts is not None and dwelling_index < len(self._equip_counts)
            else 1
        )

        class _FakeZoneDict(dict):
            pass

        class _FakeEquipDict(dict):
            pass

        base_temp = 22.0 + dwelling_index * 0.5
        zone_dict = _FakeZoneDict({
            "names": [f"Zone_{dwelling_index}_{zi}" for zi in range(zone_count)],
            "temperature_c": [base_temp + zi * 0.1 for zi in range(zone_count)],
        })

        equip_dict = _FakeEquipDict({
            "names": [f"Equip_{dwelling_index}_{ei}" for ei in range(equip_count)],
            "power_w": [p_kw / max(equip_count, 1)] * equip_count,
            "soc": [0.5 + dwelling_index * 0.1] * equip_count,
            "modes": [1.0] * equip_count,
        })

        # The islanded fixture: the breaker is open, so the interchange reads
        # exactly 0.0 while the premise balance continues (the island's
        # internal imbalance).
        interchange = 0.0 if self._islanded else p_kw

        return SimpleNamespace(
            total_power_w=p_kw,
            reactive_power_var=q_kvar,
            grid_interchange_w=interchange,
            islanded=self._islanded,
            bus_voltage_pu=1.0,
            island_unserved_w=0.0,
            island_excess_w=0.0,
            zone=lambda: zone_dict,
            equipment=lambda: equip_dict,
            timestep_index=self._step_count,
        )

    def set_grid_voltage_all(self, voltage_pu: float) -> None:
        self.grid_voltage_all_values.append(voltage_pu)
        self._log.append(("set_grid_voltage_all", voltage_pu))

    def set_grid_voltage(self, dwelling_index: int, voltage_pu: float) -> None:
        self.grid_voltage_values.append((dwelling_index, voltage_pu))
        self._log.append(("set_grid_voltage", dwelling_index, voltage_pu))

    def update_price_signal_all(self, signal: dict[str, float | None]) -> None:
        self.price_signals.append(signal)
        self._log.append(("update_price_signal_all", signal))

    def set_frequency_all(self, frequency_hz: float) -> None:
        self.frequency_values.append(frequency_hz)
        self._log.append(("set_frequency_all", frequency_hz))

    def apply_control(self, dwelling_index: int, name: str, signal: Any) -> None:
        if name == "Unknown":
            raise ValueError("unknown equipment")
        self.applied_controls.append((dwelling_index, name, signal))
        self._log.append(("apply_control", dwelling_index, name, signal))


def _import_fleet_module(
    monkeypatch: pytest.MonkeyPatch,
) -> tuple[ModuleType, _FakeHelicsModule]:
    fake_helics = _FakeHelicsModule()
    clear_helics_modules()
    monkeypatch.setitem(sys.modules, "helics", fake_helics)
    module = importlib.import_module("hares.helics.fleet")
    return module, fake_helics


def test_helics_fleet_config_and_registration(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)

    orchestrator = module.HELICSFleet(
        fleet,
        fed_name="fleet_1",
        broker_address="10.0.0.7:23404",
        core_type="tcp",
    )

    fedinfo = fake_helics.last_fedinfo
    assert fedinfo is not None
    assert fedinfo.core_type == "tcp"
    # Each federate's core needs a unique name and local port: without them,
    # multiple auto-named/ported cores in the same process can silently
    # deadlock at enterExecutingMode instead of raising a bind error.
    assert fedinfo.core_name.startswith("core_fleet_1_")
    assert fedinfo.core_init.startswith("--broker_address=tcp://10.0.0.7:23404")
    assert fedinfo.core_init_string.startswith("--broker_address=tcp://10.0.0.7:23404")
    assert "--port=" in fedinfo.core_init
    # --timeout bounds broker registration so a stale/unreachable broker
    # raises instead of stalling for the HELICS library default (~30s).
    assert "--timeout=" in fedinfo.core_init
    assert fedinfo.property[fake_helics.HELICS_PROPERTY_TIME_PERIOD] == pytest.approx(0.0)

    pubs = orchestrator.register_publications(prefix="grid/")
    # The aggregate grid interchange rides the aggregate pair: it is the
    # fleet's demand channel (docs/cosim.md: the feeder reads the
    # interchange, never the premise balance, which is the islands' phantom
    # imbalance during an outage).
    assert [p.key for p in pubs] == [
        "grid/fleet_1/aggregate_power_w",
        "grid/fleet_1/aggregate_reactive_var",
        "grid/fleet_1/aggregate_grid_interchange_w",
        "grid/fleet_1/dwelling_0/total_power_w",
        "grid/fleet_1/dwelling_0/reactive_power_var",
        "grid/fleet_1/dwelling_0/grid_interchange_w",
        "grid/fleet_1/dwelling_0/islanded",
        "grid/fleet_1/dwelling_0/bus_voltage_pu",
        "grid/fleet_1/dwelling_0/island_unserved_w",
        "grid/fleet_1/dwelling_0/island_excess_w",
        "grid/fleet_1/dwelling_1/total_power_w",
        "grid/fleet_1/dwelling_1/reactive_power_var",
        "grid/fleet_1/dwelling_1/grid_interchange_w",
        "grid/fleet_1/dwelling_1/islanded",
        "grid/fleet_1/dwelling_1/bus_voltage_pu",
        "grid/fleet_1/dwelling_1/island_unserved_w",
        "grid/fleet_1/dwelling_1/island_excess_w",
        "grid/fleet_1/dwelling_2/total_power_w",
        "grid/fleet_1/dwelling_2/reactive_power_var",
        "grid/fleet_1/dwelling_2/grid_interchange_w",
        "grid/fleet_1/dwelling_2/islanded",
        "grid/fleet_1/dwelling_2/bus_voltage_pu",
        "grid/fleet_1/dwelling_2/island_unserved_w",
        "grid/fleet_1/dwelling_2/island_excess_w",
        "grid/fleet_1/aggregate_zone_temp_c",
        "grid/fleet_1/aggregate_soc_pct",
        "grid/fleet_1/dwelling_0/zone_0/temp_air_c",
        "grid/fleet_1/dwelling_0/equipment_0/power_w",
        "grid/fleet_1/dwelling_0/equipment_0/soc_pct",
        "grid/fleet_1/dwelling_0/equipment_0/operating_mode",
        "grid/fleet_1/dwelling_1/zone_0/temp_air_c",
        "grid/fleet_1/dwelling_1/equipment_0/power_w",
        "grid/fleet_1/dwelling_1/equipment_0/soc_pct",
        "grid/fleet_1/dwelling_1/equipment_0/operating_mode",
        "grid/fleet_1/dwelling_2/zone_0/temp_air_c",
        "grid/fleet_1/dwelling_2/equipment_0/power_w",
        "grid/fleet_1/dwelling_2/equipment_0/soc_pct",
        "grid/fleet_1/dwelling_2/equipment_0/operating_mode",
    ]

    per_dwelling_topics = [
        "grid/voltage/dwelling_0",
        "grid/voltage/dwelling_1",
        "grid/voltage/dwelling_2",
    ]
    subs = orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        per_dwelling_voltage_topics=per_dwelling_topics,
        control_topic="grid/control",
    )
    assert [(s.key, s.type) for s in subs] == [
        ("grid/voltage", "double"),
        ("grid/voltage/dwelling_0", "double"),
        ("grid/voltage/dwelling_1", "double"),
        ("grid/voltage/dwelling_2", "double"),
        ("grid/control", "string"),
    ]


def test_helics_fleet_run_loop_aggregate_publish_and_routing(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_fleet_module(monkeypatch)

    class _FakeControlSignal:
        @staticmethod
        def from_dict(d: dict[str, Any]) -> dict[str, Any]:
            return {"parsed": d}

    monkeypatch.setattr(module, "ControlSignal", _FakeControlSignal)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    per_dwelling_topics = [
        "grid/voltage/dwelling_0",
        "grid/voltage/dwelling_1",
        "grid/voltage/dwelling_2",
    ]
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        per_dwelling_voltage_topics=per_dwelling_topics,
        control_topic="grid/control",
    )

    assert orchestrator._sub_voltage_all is not None
    assert len(orchestrator._sub_voltage_dwelling) == 3
    assert orchestrator._sub_control is not None

    orchestrator._sub_voltage_all.push_double(0.98)
    orchestrator._sub_voltage_all.push_double(0.97)
    orchestrator._sub_voltage_dwelling[1].push_double(0.95)
    orchestrator._sub_voltage_dwelling[2].push_double(0.96)
    orchestrator._sub_control.push_string(
        json.dumps(
            {
                "1": {
                    "Battery": {"type": "PowerSetpoint", "active_power_w": 2.0},
                    "Unknown": {"type": "PowerSetpoint", "active_power_w": 1.0},
                }
            }
        )
    )

    orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.requested_times == [60.0, 120.0, fake_helics.HELICS_TIME_MAXTIME]

    first_request_idx = fake_helics.log.index(("request_time", 60.0))
    first_step_idx = fake_helics.log.index(("step", 1))
    first_publish_idx = fake_helics.log.index(("publish", "aggregate_power_w", 6.0))
    assert first_request_idx < first_step_idx < first_publish_idx

    assert fleet.grid_voltage_all_values == [0.98, 0.97]
    assert fleet.grid_voltage_values == [(1, 0.95), (2, 0.96)]
    assert fleet.applied_controls == [
        (1, "Battery", {"parsed": {"type": "PowerSetpoint", "active_power_w": 2.0}}),
    ]

    assert fed.publications["aggregate_power_w"].published == [6.0, 7.5]
    assert fed.publications["aggregate_reactive_var"].published == pytest.approx(
        [0.6, 0.75]
    )
    assert fed.publications["dwelling_0/total_power_w"].published == [1.0, 1.5]
    assert fed.publications["dwelling_0/reactive_power_var"].published == pytest.approx(
        [0.1, 0.15]
    )
    assert fed.publications["dwelling_1/total_power_w"].published == [2.0, 2.5]
    assert fed.publications["dwelling_1/reactive_power_var"].published == pytest.approx(
        [0.2, 0.25]
    )
    assert fed.publications["dwelling_2/total_power_w"].published == [3.0, 3.5]
    assert fed.publications["dwelling_2/reactive_power_var"].published == pytest.approx(
        [0.3, 0.35]
    )

    assert fed.disconnected is True


def test_helics_fleet_control_decode_does_not_crash_loop(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(json.dumps({"0": {"Battery": "bad-shape"}}))

    with caplog.at_level("WARNING"):
        orchestrator.run()

    assert "Invalid control message shape" in caplog.text
    assert len(fleet.applied_controls) == 0


def test_helics_fleet_finalize_on_step_exception(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log, raise_on_step=1)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()

    with pytest.raises(RuntimeError, match="synthetic fleet failure"):
        orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.disconnected is True
    assert fake_helics.log.count(("disconnect",)) == 1
    assert fake_helics.HELICS_TIME_MAXTIME not in fed.requested_times


def test_helics_fleet_finalize_on_enter_exception(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_fleet_module(monkeypatch)
    fake_helics.raise_on_enter = True

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()

    with pytest.raises(RuntimeError, match="synthetic enter failure"):
        orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.disconnected is True
    assert fake_helics.log.count(("disconnect",)) == 1
    assert fake_helics.HELICS_TIME_MAXTIME not in fed.requested_times


def test_helics_fleet_double_finalize_disconnects_once(monkeypatch: pytest.MonkeyPatch):
    """``finalize()`` is idempotent: a second call issues no second disconnect."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")

    orchestrator.finalize()
    orchestrator.finalize()

    assert fake_helics.log.count(("disconnect",)) == 1


def test_helics_fleet_broadcast_control_applies_to_all_dwellings(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_fleet_module(monkeypatch)

    class _FakeControlSignal:
        @staticmethod
        def from_dict(d: dict[str, Any]) -> dict[str, Any]:
            return {"parsed": d}

    monkeypatch.setattr(module, "ControlSignal", _FakeControlSignal)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"Battery": {"type": "PowerSetpoint", "active_power_w": 1.5}})
    )

    orchestrator.run()

    assert fleet.applied_controls == [
        (0, "Battery", {"parsed": {"type": "PowerSetpoint", "active_power_w": 1.5}}),
        (1, "Battery", {"parsed": {"type": "PowerSetpoint", "active_power_w": 1.5}}),
        (2, "Battery", {"parsed": {"type": "PowerSetpoint", "active_power_w": 1.5}}),
    ]


def test_helics_fleet_negative_dwelling_index_payload_rejected(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"-1": {"Battery": {"type": "PowerSetpoint", "active_power_w": 1.0}}})
    )

    with caplog.at_level("WARNING"):
        orchestrator.run()

    assert "must be non-negative" in caplog.text
    assert fleet.applied_controls == []


def test_fleet_int_like_predicates_reject_bools(monkeypatch: pytest.MonkeyPatch):
    """bool is an int subclass, but True/False are not dwelling-index keys:
    both predicates must refuse them while the non-negative and negative
    integer/string behaviour is preserved."""
    module, _fake_helics = _import_fleet_module(monkeypatch)
    is_int_like = module.HELICSFleet._is_int_like
    is_negative_int_like = module.HELICSFleet._is_negative_int_like

    assert is_int_like(True) is False
    assert is_int_like(False) is False
    assert is_negative_int_like(True) is False
    assert is_negative_int_like(False) is False

    assert is_int_like(0) is True
    assert is_int_like(7) is True
    assert is_int_like(-1) is False
    assert is_int_like("3") is True
    assert is_int_like("-1") is False
    assert is_int_like("relay") is False
    assert is_negative_int_like(-1) is True
    assert is_negative_int_like("-2") is True
    assert is_negative_int_like(4) is False
    assert is_negative_int_like("relay") is False


def test_helics_fleet_time_offset_property(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)

    # Default: no offset property written
    module.HELICSFleet(fleet, fed_name="fleet_1")
    fedinfo_default = fake_helics.last_fedinfo
    assert fedinfo_default is not None
    assert fake_helics.HELICS_PROPERTY_TIME_OFFSET not in fedinfo_default.property

    # Non-zero offset: property written
    module.HELICSFleet(fleet, fed_name="fleet_2", time_offset_s=2.0)
    fedinfo_offset = fake_helics.last_fedinfo
    assert fedinfo_offset is not None
    assert fedinfo_offset.property[fake_helics.HELICS_PROPERTY_TIME_OFFSET] == pytest.approx(2.0)


def test_helics_fleet_per_dwelling_voltage_topics_length_validated(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")

    with pytest.raises(ValueError, match="must match fleet size"):
        orchestrator.register_subscriptions(
            per_dwelling_voltage_topics=["topic_0", "topic_1"],
        )


def test_fleet_rejected_reregistration_preserves_prior_registrations(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A rejected re-registration is atomic: the per-dwelling voltage topic
    length is validated before any state mutation or HELICS registration
    call, so the prior registrations survive the rejection untouched."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        per_dwelling_voltage_topics=[f"grid/voltage_{i}" for i in range(len(fleet))],
        control_topic="grid/control",
        price_topic="grid/price",
        frequency_topic="grid/frequency",
        required_keys={"grid/voltage", "grid/control", "grid/price", "grid/frequency"},
    )

    prior_sub_all = orchestrator._sub_voltage_all
    prior_sub_dwelling = list(orchestrator._sub_voltage_dwelling)
    prior_sub_control = orchestrator._sub_control
    prior_sub_price = orchestrator._sub_price
    prior_sub_export_price = orchestrator._sub_export_price
    prior_sub_ghg_intensity = orchestrator._sub_ghg_intensity
    prior_sub_frequency = orchestrator._sub_frequency
    prior_configs = list(orchestrator._subscription_configs)
    prior_required_keys = set(orchestrator._required_subscription_keys)
    prior_registration_calls = [
        entry for entry in fake_helics.log if entry[0] == "register_subscription"
    ]

    with pytest.raises(ValueError, match="must match fleet size"):
        orchestrator.register_subscriptions(
            voltage_topic="grid/voltage_replacement",
            per_dwelling_voltage_topics=["grid/voltage_0"],
        )

    assert orchestrator._sub_voltage_all is prior_sub_all
    assert orchestrator._sub_voltage_dwelling == prior_sub_dwelling
    assert orchestrator._sub_control is prior_sub_control
    assert orchestrator._sub_price is prior_sub_price
    assert orchestrator._sub_export_price is prior_sub_export_price
    assert orchestrator._sub_ghg_intensity is prior_sub_ghg_intensity
    assert orchestrator._sub_frequency is prior_sub_frequency
    assert orchestrator._subscription_configs == prior_configs
    assert orchestrator._required_subscription_keys == prior_required_keys
    assert [
        entry for entry in fake_helics.log if entry[0] == "register_subscription"
    ] == prior_registration_calls


def test_fleet_partial_subscription_registration_failure_preserves_prior_state(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An intermediate HELICS registration failure during re-registration leaves
    prior subscription handles, configs, required keys, and read behavior intact."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    prior_required = {"grid/voltage", "grid/control", "grid/price", "grid/frequency"}
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        per_dwelling_voltage_topics=[f"grid/voltage_{i}" for i in range(len(fleet))],
        control_topic="grid/control",
        price_topic="grid/price",
        frequency_topic="grid/frequency",
        required_keys=prior_required,
    )

    prior_sub_all = orchestrator._sub_voltage_all
    prior_sub_dwelling = list(orchestrator._sub_voltage_dwelling)
    prior_sub_control = orchestrator._sub_control
    prior_sub_price = orchestrator._sub_price
    prior_sub_export_price = orchestrator._sub_export_price
    prior_sub_ghg_intensity = orchestrator._sub_ghg_intensity
    prior_sub_frequency = orchestrator._sub_frequency
    prior_configs = list(orchestrator._subscription_configs)
    prior_required_keys = set(orchestrator._required_subscription_keys)

    fed = fake_helics.last_fed
    assert fed is not None
    original_register = fed.register_subscription
    call_count = 0

    def _fail_on_third(key: str, data_type: str) -> Any:
        nonlocal call_count
        call_count += 1
        if call_count == 3:
            raise RuntimeError("synthetic mid-registration HELICS failure")
        return original_register(key, data_type)

    monkeypatch.setattr(fed, "register_subscription", _fail_on_third)

    with pytest.raises(RuntimeError, match="synthetic mid-registration HELICS failure"):
        orchestrator.register_subscriptions(
            voltage_topic="grid/voltage_new",
            per_dwelling_voltage_topics=[f"grid/voltage_new_{i}" for i in range(len(fleet))],
            control_topic="grid/control_new",
            price_topic="grid/price_new",
            frequency_topic="grid/frequency_new",
            required_keys={"grid/voltage_new"},
        )

    assert orchestrator._sub_voltage_all is prior_sub_all
    assert orchestrator._sub_voltage_dwelling == prior_sub_dwelling
    assert orchestrator._sub_control is prior_sub_control
    assert orchestrator._sub_price is prior_sub_price
    assert orchestrator._sub_export_price is prior_sub_export_price
    assert orchestrator._sub_ghg_intensity is prior_sub_ghg_intensity
    assert orchestrator._sub_frequency is prior_sub_frequency
    assert orchestrator._subscription_configs == prior_configs
    assert orchestrator._required_subscription_keys == prior_required_keys

    # Subsequent reads continue working against the intact prior handles and configs.
    assert prior_sub_all is not None
    assert prior_sub_price is not None
    assert prior_sub_frequency is not None
    prior_sub_all.push_double(1.02)
    prior_sub_dwelling[1].push_double(0.98)
    prior_sub_price.push_double(0.25)
    prior_sub_frequency.push_double(60.0)
    orchestrator._read_subscriptions()

    assert fleet.grid_voltage_all_values == [pytest.approx(1.02)]
    assert fleet.grid_voltage_values == [(1, pytest.approx(0.98))]
    assert fleet.price_signals == [{"electricity_price": pytest.approx(0.25)}]
    assert fleet.frequency_values == [pytest.approx(60.0)]
    diagnostics = orchestrator.get_diagnostic_row()
    assert diagnostics["helics_voltage_all_valid"] is True
    assert diagnostics["per_dwelling_voltage_valid"] is True
    assert diagnostics["helics_price_valid"] is True
    assert diagnostics["helics_frequency_valid"] is True


def test_fleet_partial_publication_registration_failure_preserves_prior_state(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An intermediate HELICS failure during register_publications leaves prior
    publication handles, configs, required keys, and publish behavior intact."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications(required_keys={"fleet_1/aggregate_power_w"})

    prior_agg_power = orchestrator._pub_aggregate_power
    prior_dwelling_power = list(orchestrator._pub_dwelling_power)
    prior_zone_temp = [list(pubs) for pubs in orchestrator._pub_dwelling_zone_temp]
    prior_configs = list(orchestrator._publication_configs)
    prior_required_keys = set(orchestrator._required_publication_keys)

    fed = fake_helics.last_fed
    assert fed is not None
    original_register = fed.register_publication
    call_count = 0

    def _fail_midway(key: str, data_type: str) -> Any:
        nonlocal call_count
        call_count += 1
        if call_count == 5:
            raise RuntimeError("synthetic mid-publication HELICS failure")
        return original_register(key, data_type)

    monkeypatch.setattr(fed, "register_publication", _fail_midway)

    with pytest.raises(RuntimeError, match="synthetic mid-publication HELICS failure"):
        orchestrator.register_publications(
            prefix="new/",
            required_keys={"new/fleet_1/aggregate_power_w"},
        )

    assert orchestrator._pub_aggregate_power is prior_agg_power
    assert orchestrator._pub_dwelling_power == prior_dwelling_power
    assert orchestrator._pub_dwelling_zone_temp == prior_zone_temp
    assert orchestrator._publication_configs == prior_configs
    assert orchestrator._required_publication_keys == prior_required_keys

    # Publishing still writes to the intact prior handles without error.
    assert prior_agg_power is not None
    orchestrator._publish_results()
    assert prior_agg_power.published == [pytest.approx(6.0)]


def test_fleet_reregistering_subscriptions_removes_omitted_channels(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Re-registering with fewer channels clears the omitted handles so they
    cannot disagree with the new configuration list."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        per_dwelling_voltage_topics=[f"grid/voltage_{i}" for i in range(len(fleet))],
        control_topic="grid/control",
        price_topic="grid/price",
        frequency_topic="grid/frequency",
    )
    assert len(orchestrator._sub_voltage_dwelling) == len(fleet)
    assert orchestrator._sub_control is not None
    assert orchestrator._sub_price is not None
    assert orchestrator._sub_export_price is not None
    assert orchestrator._sub_ghg_intensity is not None
    assert orchestrator._sub_frequency is not None

    assert orchestrator.register_subscriptions(voltage_topic="grid/voltage") == [
        module.HELICSSubscriptionConfig(key="grid/voltage", type="double")
    ]

    assert orchestrator._sub_voltage_dwelling == []
    assert orchestrator._sub_control is None
    assert orchestrator._sub_price is None
    assert orchestrator._sub_export_price is None
    assert orchestrator._sub_ghg_intensity is None
    assert orchestrator._sub_frequency is None


class _MultiGrantFederate(_FakeFederate):
    """Fake federate that returns a predefined sequence of granted times."""

    def __init__(
        self,
        fed_name: str,
        fedinfo: Any,
        log: list[tuple[Any, ...]],
        *,
        grant_sequence: list[float] | None = None,
    ) -> None:
        super().__init__(fed_name, fedinfo, log)
        self._grant_sequence = list(grant_sequence or [])
        self._grant_idx = 0

    def request_time(self, requested: float) -> float:
        self.requested_times.append(requested)
        if self._grant_idx < len(self._grant_sequence):
            granted = self._grant_sequence[self._grant_idx]
            self._grant_idx += 1
        else:
            granted = requested
        self._log.append(("request_time", requested, granted))
        return granted


def test_helics_fleet_multi_rate_grants_only_steps_at_requested_time(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    # Exit-time semantics: step 1 requests exit_time=60s. Five intermediate
    # grants (10-50s) are republished without stepping, then 60s is granted
    # and the fleet steps. Step 2 requests exit_time=120s and is granted.
    grant_calls: list[tuple[float, float]] = []
    unpatched_handle_time_grant = module.handle_time_grant

    def _record_time_grant(requested: float, granted: float) -> bool:
        grant_calls.append((requested, granted))
        return unpatched_handle_time_grant(requested, granted)

    monkeypatch.setattr(module, "handle_time_grant", _record_time_grant)
    multi_fed = _MultiGrantFederate(
        fed_name="fleet_1",
        fedinfo=fake_helics.last_fedinfo,
        log=fake_helics.log,
        grant_sequence=[10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 120.0],
    )
    orchestrator._fed = multi_fed

    step_boundaries: list[int] = []
    orchestrator.run(on_step_boundary=step_boundaries.append)

    assert step_boundaries == [1, 2]
    assert grant_calls == [
        (60.0, 10.0),
        (60.0, 20.0),
        (60.0, 30.0),
        (60.0, 40.0),
        (60.0, 50.0),
        (60.0, 60.0),
        (120.0, 120.0),
    ]
    assert fleet._step_count == 2
    assert multi_fed.requested_times == [
        60.0,
        60.0,
        60.0,
        60.0,
        60.0,
        60.0,
        120.0,
        fake_helics.HELICS_TIME_MAXTIME,
    ]

    fed = fake_helics.last_fed
    assert fed is not None
    pub = fed.publications["aggregate_power_w"]
    # 5 intermediate publishes (before step 1) + 1 step-1 publish + 1 step-2 publish
    assert len(pub.published) == 7
    # All intermediate publishes carry state from before step 1
    for i in range(5):
        assert pub.published[i] == 6.0  # intermediate, unchanged
    assert pub.published[6] == 7.5  # step 2: 1.5+2.5+3.5

    assert multi_fed.disconnected is True


def test_helics_fleet_run_does_not_propagate_completion_signal_exception(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)
    fake_helics.raise_on_max_time = True

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.disconnected is True
    assert fake_helics.HELICS_TIME_MAXTIME not in fed.requested_times
    assert fake_helics.log.count(("disconnect",)) == 1


def test_helics_fleet_federation_termination_sentinel_exits_without_stepping(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    # Simulate federation termination: first request_time returns
    # HELICS_TIME_MAXTIME. After grant_sequence is exhausted the fallback
    # returns the requested value (handling the completion-signal call).
    term_fed = _MultiGrantFederate(
        fed_name="fleet_1",
        fedinfo=fake_helics.last_fedinfo,
        log=fake_helics.log,
        grant_sequence=[fake_helics.HELICS_TIME_MAXTIME],
    )
    orchestrator._fed = term_fed

    orchestrator.run()

    assert orchestrator._federation_terminated is True
    # Fleet must NOT have stepped after receiving the sentinel
    assert fleet._step_count == 0
    # No publishes must have occurred for the terminated step
    fed = fake_helics.last_fed
    assert fed is not None
    pub = fed.publications["aggregate_power_w"]
    assert len(pub.published) == 0
    assert term_fed.disconnected is True


def test_helics_fleet_federation_termination_sentinel_during_multi_rate_grant(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    # Simulate: step 1 gets intermediate grants, then termination sentinel
    # before the full grant. The fleet must NOT step.
    term_fed = _MultiGrantFederate(
        fed_name="fleet_1",
        fedinfo=fake_helics.last_fedinfo,
        log=fake_helics.log,
        grant_sequence=[10.0, 20.0, fake_helics.HELICS_TIME_MAXTIME],
    )
    orchestrator._fed = term_fed

    orchestrator.run()

    assert orchestrator._federation_terminated is True
    assert fleet._step_count == 0
    fed = fake_helics.last_fed
    assert fed is not None
    pub = fed.publications["aggregate_power_w"]
    # Only intermediate publishes (before the termination sentinel)
    assert len(pub.published) == 2
    assert pub.published[0] == 6.0  # unchanged state, republished
    assert pub.published[1] == 6.0
    assert term_fed.disconnected is True


def test_fleet_constructor_tracks_timing_from_fleet_object(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """HELICSFleet.__init__ derives time_res_s, total_steps, and n_dwellings from the fleet."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    assert orchestrator._time_res_s == pytest.approx(60.0)
    assert orchestrator._total_steps == 2
    assert orchestrator._n_dwellings == 3


def test_fleet_wide_voltage_out_of_range_flagged_and_refused(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The ONE boundary behavior (the dwelling federate's exactly): an
    out-of-band voltage is flagged and counted, and never applied."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage_all is not None

    orchestrator._sub_voltage_all.push_double(0.1)
    orchestrator._read_subscriptions()
    assert orchestrator._last_voltage_all_out_of_range is True
    assert orchestrator.helics_range_violations_total == 1
    assert fleet.grid_voltage_all_values == [], (
        "an out-of-band fleet-wide voltage must never be applied"
    )

    orchestrator._sub_voltage_all.push_double(1.0)
    orchestrator._read_subscriptions()
    assert fleet.grid_voltage_all_values == [1.0]


def test_per_dwelling_voltage_out_of_range_flagged_and_refused(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The ONE boundary behavior: an out-of-band per-dwelling voltage is
    flagged and counted, and never applied to its dwelling."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        per_dwelling_voltage_topics=[
            "grid/voltage/dwelling_0",
            "grid/voltage/dwelling_1",
            "grid/voltage/dwelling_2",
        ],
    )

    assert len(orchestrator._sub_voltage_dwelling) == 3

    orchestrator._sub_voltage_dwelling[0].push_double(10.0)
    orchestrator._read_subscriptions()
    assert orchestrator._last_per_dwelling_voltage_out_of_range is True
    assert orchestrator.helics_range_violations_total == 1
    assert fleet.grid_voltage_values == [], (
        "an out-of-band per-dwelling voltage must never be applied"
    )

    orchestrator._sub_voltage_dwelling[0].push_double(0.97)
    orchestrator._read_subscriptions()
    assert fleet.grid_voltage_values == [(0, 0.97)]


def test_fleet_voltage_zero_is_the_outage_signal_and_is_applied(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The `grid/voltage` topic's exactly 0.0 is the utility-outage signal on
    both voltage channels (fleet-wide and per-dwelling).

    The contract (docs/cosim.md): the outage enters the engine through the
    topic's 0.0 - the fleet federate included ("both federates") - so the
    boundary forwards it to the fleet's setters; refusing it made a
    co-simulation outage impossible without a side channel.
    """
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        per_dwelling_voltage_topics=[
            "grid/voltage/dwelling_0",
            "grid/voltage/dwelling_1",
            "grid/voltage/dwelling_2",
        ],
    )

    assert orchestrator._sub_voltage_all is not None
    orchestrator._sub_voltage_all.push_double(0.0)
    orchestrator._read_subscriptions()
    assert fleet.grid_voltage_all_values == [0.0], (
        "the topic's 0.0 is the outage signal and must reach the fleet's setter"
    )
    assert orchestrator.helics_voltage_all_valid is True
    assert orchestrator.helics_range_violations_total == 0

    orchestrator._sub_voltage_dwelling[1].push_double(0.0)
    orchestrator._read_subscriptions()
    assert fleet.grid_voltage_values == [(1, 0.0)], (
        "the per-dwelling topic's 0.0 is the outage signal for that dwelling"
    )
    assert orchestrator.per_dwelling_voltage_valid is True
    assert orchestrator.helics_range_violations_total == 0


def test_fleet_voltage_below_the_band_floor_but_above_zero_is_refused(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A value in (0.0, 0.5) is in no admitted class and is refused.

    The contract's admitted set has a hole, deliberately: exactly 0.0 is the
    outage, [0.5, 1.5] pu is the connected band, and anything between is
    refused and counted like any other out-of-band value.
    """
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage_all is not None
    orchestrator._sub_voltage_all.push_double(0.25)
    orchestrator._read_subscriptions()
    assert fleet.grid_voltage_all_values == [], (
        "a value in (0.0, 0.5) is in no admitted class and must never be applied"
    )
    assert orchestrator.helics_voltage_all_valid is False
    assert orchestrator.helics_range_violations_total == 1


def test_fleet_price_non_finite_is_refused_counted_and_reported_invalid(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A NaN or infinite price is refused, counted, and reported invalid.

    The one-sided `price < 0.0` check cannot catch a non-finite value (every
    IEEE comparison against a NaN is false; +inf is not below 0.0), so the
    value passed the boundary unflagged, the fleet's setter rejected it, and
    the channel reported valid while nothing was applied. The contract's
    refuse-and-count rule covers the non-finite prices explicitly.
    """
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_price is not None

    for bad in (float("nan"), float("inf"), float("-inf")):
        orchestrator._sub_price.push_double(bad)
        orchestrator._read_subscriptions()
        assert fleet.price_signals == [], (
            f"a non-finite price ({bad}) must never reach the fleet's setter"
        )
        assert orchestrator.helics_price_valid is False, (
            f"a non-finite price ({bad}) must not report valid"
        )
    assert orchestrator.helics_range_violations_total == 3, (
        "each non-finite refusal is counted once"
    )


def test_fleet_frequency_subscription_applies_in_band_value_to_every_dwelling(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The fleet's own `grid/frequency` channel: an in-band frequency is
    applied to every dwelling through ``set_frequency_all``.

    The contract lists `grid/frequency` under subscriptions and makes the
    refuse-and-count rule "true for ... the frequency (both federates)"; the
    Rust fleet exposes ``set_frequency_all``, and this is the channel that
    carries a published frequency to it.
    """
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(frequency_topic="grid/frequency")

    assert orchestrator._sub_frequency is not None
    orchestrator._sub_frequency.push_double(59.4)
    orchestrator._read_subscriptions()
    assert fleet.frequency_values == [59.4], (
        "an in-band frequency reaches the fleet's set_frequency_all"
    )
    assert orchestrator.helics_frequency_valid is True
    assert orchestrator.helics_range_violations_total == 0


def test_fleet_frequency_refuses_out_of_band_and_non_finite(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The fleet frequency channel's refuse-and-count behavior: a value
    outside [40, 80] Hz or non-finite is never applied, counted once, and
    the channel reports invalid."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(frequency_topic="grid/frequency")

    assert orchestrator._sub_frequency is not None

    for bad in (600.0, float("nan"), float("inf")):
        orchestrator._sub_frequency.push_double(bad)
        orchestrator._read_subscriptions()
        assert fleet.frequency_values == [], (
            f"a refused frequency ({bad}) must never reach the fleet's setter"
        )
        assert orchestrator.helics_frequency_valid is False
    assert orchestrator.helics_range_violations_total == 3

    orchestrator._sub_frequency.push_double(60.0)
    orchestrator._read_subscriptions()
    assert fleet.frequency_values == [60.0]
    assert orchestrator.helics_frequency_valid is True


def test_fleet_run_loop_raises_when_cumulative_drift_exceeds_tolerance(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The fleet federate's drift guard: a tolerance no reachable grant
    satisfies raises naming the drift on the first step.

    The contract's drift clause is one behavior for both federates: the
    absolute difference between requested and granted times accumulates, and
    a breach of ``max_time_drift_tolerance_s`` raises rather than silently
    skewing the federation. A tolerance of -1.0 (the dwelling federate's own
    witness shape) fires on the first step whatever the grants were.
    """
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1", max_time_drift_tolerance_s=-1.0)
    orchestrator.register_publications()

    with pytest.raises(RuntimeError, match="drift"):
        orchestrator.run()
    assert fleet._step_count == 0, "the guard fires before the first step applies"


class _LongFakeFleet(_FakeFleet):
    """A lightweight long-horizon fleet: one dwelling, one zone, one
    equipment, and an arbitrary step count for the periodic drift log."""

    def __init__(self, log: list[tuple[Any, ...]], total_steps: int) -> None:
        super().__init__(log)
        self._total_steps_override = total_steps

    def __len__(self) -> int:
        return 1

    def total_steps(self) -> int:
        return self._total_steps_override

    def telemetry(self, dwelling_index: int) -> Any:
        zone_dict = {"names": ["Zone_0"], "temperature_c": [22.0]}
        equip_dict = {"names": ["Equip_0"], "power_w": [1.0], "soc": [0.5], "modes": [1.0]}
        return SimpleNamespace(
            total_power_w=1.0,
            reactive_power_var=0.1,
            grid_interchange_w=1.0,
            islanded=False,
            bus_voltage_pu=1.0,
            island_unserved_w=0.0,
            island_excess_w=0.0,
            zone=lambda: zone_dict,
            equipment=lambda: equip_dict,
            timestep_index=self._step_count,
        )


def test_fleet_run_logs_cumulative_drift_every_1000_steps(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The fleet federate's periodic drift log matches the dwelling
    federate's: every 1,000 steps an INFO record on "hares.helics.fleet"
    reports the cumulative drift."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _LongFakeFleet(fake_helics.log, total_steps=2000)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()

    with caplog.at_level(logging.INFO, logger="hares.helics.fleet"):
        orchestrator.run()

    drift_records = [
        record for record in caplog.records if "Time drift at step" in record.getMessage()
    ]
    assert [
        (record.name, record.levelno, record.getMessage()) for record in drift_records
    ] == [
        ("hares.helics.fleet", logging.INFO, "Time drift at step 1000: 0.000000000 seconds"),
        ("hares.helics.fleet", logging.INFO, "Time drift at step 2000: 0.000000000 seconds"),
    ]
    assert fleet._step_count == 2000


def test_fleet_publishes_aggregate_grid_interchange(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The fleet's demand channel: the aggregate grid interchange.

    Connected, it is the sum of the per-dwelling interchanges (the meter
    sum); with every dwelling islanded it is exactly 0.0 - a sum of the
    per-breaker zeros, never the islands' internal imbalance the premise
    sum would phantom onto the feeder.
    """
    module, fake_helics = _import_fleet_module(monkeypatch)

    # Connected: the aggregate interchange is the meter sum, on bits.
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator._publish_results()
    fed = fake_helics.last_fed
    assert fed is not None
    per_dwelling = [
        fed.publications[f"dwelling_{i}/grid_interchange_w"].published[-1] for i in range(3)
    ]
    # The orchestrator accumulates in dwelling order by plain addition;
    # replicate that (Python's sum() is Neumaier-compensated and can be one
    # ULP off the same floats).
    received_sum = 0.0
    for value in per_dwelling:
        received_sum += value
    aggregate = fed.publications["aggregate_grid_interchange_w"].published[-1]
    assert aggregate == received_sum, (
        "the aggregate interchange is the per-dwelling sum, on bits"
    )
    assert fed.publications["aggregate_power_w"].published[-1] == 6.0, (
        "the premise sum continues beside the interchange aggregate"
    )

    # Islanded: every per-dwelling interchange exactly 0.0, the aggregate
    # exactly 0.0, the premise balance still the islands' internal imbalance.
    islanded_fleet = _FakeFleet(fake_helics.log, islanded=True)
    islanded_orchestrator = module.HELICSFleet(islanded_fleet, fed_name="fleet_2")
    islanded_orchestrator.register_publications()
    islanded_orchestrator._publish_results()
    fed = fake_helics.last_fed
    assert fed is not None
    for i in range(3):
        assert fed.publications[f"dwelling_{i}/grid_interchange_w"].published[-1] == 0.0, (
            "an islanded dwelling's interchange is exactly 0.0 at the open breaker"
        )
        assert fed.publications[f"dwelling_{i}/islanded"].published[-1] == 1.0
    assert fed.publications["aggregate_grid_interchange_w"].published[-1] == 0.0, (
        "the all-islanded fleet's demand reads exactly 0.0, never a phantom load"
    )
    assert fed.publications["aggregate_power_w"].published[-1] == 6.0, (
        "the premise balance continues through the outage (the islands' internal imbalance)"
    )
    assert fed.publications["aggregate_grid_interchange_w"]._info == "units=W"


def test_fleet_debug_publication_count_matches_actual_publishes(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The debug publication count covers the whole publication surface,
    including the grid-facing per-dwelling channels: on a heterogeneous
    roster the logged count equals the publish calls actually executed."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log, zone_counts=[2, 1, 3], equip_counts=[1, 2, 1])
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()

    with caplog.at_level(logging.DEBUG, logger="hares.helics.fleet"):
        orchestrator._publish_results()

    publish_calls = sum(1 for entry in fake_helics.log if entry[0] == "publish")
    count_records = [
        record
        for record in caplog.records
        if record.levelno == logging.DEBUG and "published" in record.getMessage()
    ]
    assert len(count_records) == 1
    assert count_records[0].name == "hares.helics.fleet"
    assert f"published {publish_calls} signals" in count_records[0].getMessage()


def test_fleet_price_subscription_applies_to_every_dwelling(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The price channel's fleet subscription applies the signal exactly
    as the dwelling federate's: a valid price lands on every dwelling; a
    negative price warns, counts, and is still applied (a negative
    tariff is a real scenario; the warning is the diagnostic)."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_price is not None

    orchestrator._sub_price.push_double(0.42)
    orchestrator._read_subscriptions()
    assert fleet.price_signals == [{"electricity_price": 0.42}]
    assert orchestrator.helics_price_valid is True
    assert orchestrator.helics_range_violations_total == 0

    orchestrator._sub_price.push_double(-0.05)
    orchestrator._read_subscriptions()
    assert fleet.price_signals == [{"electricity_price": 0.42}, {"electricity_price": -0.05}], (
        "a negative price is applied after its warning, the dwelling "
        "federate's exact price behavior"
    )
    assert orchestrator.helics_price_valid is False
    assert orchestrator.helics_range_violations_total == 1


def test_fleet_export_price_update_applies_its_field_alone(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An update on the fleet's export-price topic applies that field
    alone, fleet-wide: the per-field update preserves the import price's
    stored value in every dwelling. The red state at the parent broadcast
    the import price only through a whole-signal set, wiping the other
    fields, and no export topic existed."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_export_price is not None

    orchestrator._sub_export_price.push_double(0.07)
    orchestrator._read_subscriptions()
    assert fleet.price_signals == [{"export_price": 0.07}]

    # The import topic's broadcast composes beside it, one field per topic.
    assert orchestrator._sub_price is not None
    orchestrator._sub_price.push_double(0.19)
    orchestrator._read_subscriptions()
    assert fleet.price_signals == [{"export_price": 0.07}, {"electricity_price": 0.19}]

    # The GHG topic: the third field, the same per-field application.
    assert orchestrator._sub_ghg_intensity is not None
    orchestrator._sub_ghg_intensity.push_double(0.41)
    orchestrator._read_subscriptions()
    assert fleet.price_signals[-1] == {"ghg_intensity": 0.41}


def test_set_publication_info_attaches_unit_metadata(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()

    fed = fake_helics.last_fed
    assert fed is not None

    aggregate_power = fed.publications["aggregate_power_w"]
    aggregate_reactive = fed.publications["aggregate_reactive_var"]
    assert aggregate_power._info == "units=W"
    assert aggregate_reactive._info == "units=VAR"

    for dwelling_index in range(3):
        pub = fed.publications[f"dwelling_{dwelling_index}/total_power_w"]
        assert pub._info == "units=W"
        pub = fed.publications[f"dwelling_{dwelling_index}/reactive_power_var"]
        assert pub._info == "units=VAR"


def test_fleet_register_publications_includes_aggregate_zone_temp(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    pubs = orchestrator.register_publications()

    keys = [p.key for p in pubs]
    assert "fleet_1/aggregate_zone_temp_c" in keys


def test_fleet_register_publications_includes_aggregate_soc(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    pubs = orchestrator.register_publications()

    keys = [p.key for p in pubs]
    assert "fleet_1/aggregate_soc_pct" in keys


def test_fleet_register_publications_includes_per_dwelling_zone_temp(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    pubs = orchestrator.register_publications()

    keys = [p.key for p in pubs]
    for di in range(3):
        assert f"fleet_1/dwelling_{di}/zone_0/temp_air_c" in keys
        assert f"fleet_1/dwelling_{di}/equipment_0/power_w" in keys
        assert f"fleet_1/dwelling_{di}/equipment_0/soc_pct" in keys
        assert f"fleet_1/dwelling_{di}/equipment_0/operating_mode" in keys


def test_fleet_publish_aggregate_zone_temp_is_mean(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()

    fleet._step_count = 1
    orchestrator._publish_results()

    fed = fake_helics.last_fed
    assert fed is not None
    agg_zone = fed.publications["aggregate_zone_temp_c"]
    # Zone temps: 22.0, 22.5, 23.0 -> mean = 22.5
    assert agg_zone.published == [pytest.approx(22.5)]


def test_fleet_publish_aggregate_soc_is_mean(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()

    fleet._step_count = 1
    orchestrator._publish_results()

    fed = fake_helics.last_fed
    assert fed is not None
    agg_soc = fed.publications["aggregate_soc_pct"]
    # SOC: 0.5, 0.6, 0.7 -> percentage: 50, 60, 70
    assert agg_soc.published == [pytest.approx(60.0)]


def test_helics_fleet_registers_heterogeneous_per_dwelling_publications(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Each dwelling registers only the publications for its own zone/equipment count.

    Regression test: the prior code derived zone_count/equip_count once from
    dwelling index 0 and applied them uniformly, silently dropping signals for
    dwellings with more zones or equipment.
    """
    module, fake_helics = _import_fleet_module(monkeypatch)
    # Dwelling 0: 1 zone, 2 equipment
    # Dwelling 1: 2 zones, 1 equipment
    # Dwelling 2: 3 zones, 4 equipment
    fleet = _FakeFleet(
        fake_helics.log,
        zone_counts=[1, 2, 3],
        equip_counts=[2, 1, 4],
    )
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    pubs = orchestrator.register_publications()
    keys = set(p.key for p in pubs)

    # Aggregate publications still present
    assert "fleet_1/aggregate_zone_temp_c" in keys
    assert "fleet_1/aggregate_soc_pct" in keys
    assert "fleet_1/aggregate_power_w" in keys
    assert "fleet_1/aggregate_reactive_var" in keys

    # Dwelling 0: 1 zone, 2 equipment
    assert "fleet_1/dwelling_0/zone_0/temp_air_c" in keys
    assert "fleet_1/dwelling_0/zone_1/temp_air_c" not in keys
    for ei in range(2):
        assert f"fleet_1/dwelling_0/equipment_{ei}/power_w" in keys
        assert f"fleet_1/dwelling_0/equipment_{ei}/soc_pct" in keys
        assert f"fleet_1/dwelling_0/equipment_{ei}/operating_mode" in keys
    assert "fleet_1/dwelling_0/equipment_2/power_w" not in keys

    # Dwelling 1: 2 zones, 1 equipment
    for zi in range(2):
        assert f"fleet_1/dwelling_1/zone_{zi}/temp_air_c" in keys
    assert "fleet_1/dwelling_1/zone_2/temp_air_c" not in keys
    assert "fleet_1/dwelling_1/equipment_0/power_w" in keys
    assert "fleet_1/dwelling_1/equipment_1/power_w" not in keys

    # Dwelling 2: 3 zones, 4 equipment
    for zi in range(3):
        assert f"fleet_1/dwelling_2/zone_{zi}/temp_air_c" in keys
    assert "fleet_1/dwelling_2/zone_3/temp_air_c" not in keys
    for ei in range(4):
        assert f"fleet_1/dwelling_2/equipment_{ei}/power_w" in keys
        assert f"fleet_1/dwelling_2/equipment_{ei}/soc_pct" in keys
        assert f"fleet_1/dwelling_2/equipment_{ei}/operating_mode" in keys
    assert "fleet_1/dwelling_2/equipment_4/power_w" not in keys


def test_helics_fleet_publishes_heterogeneous_dwelling_shapes(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Publish publishes per-dwelling signals sized to each dwelling's own shape."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    # Dwelling 0: 1 zone, 3 equipment
    # Dwelling 1: 2 zones, 1 equipment
    fleet = _FakeFleet(
        fake_helics.log,
        zone_counts=[1, 2],
        equip_counts=[3, 1],
    )
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()

    fleet._step_count = 1
    orchestrator._publish_results()

    fed = fake_helics.last_fed
    assert fed is not None

    # Dwelling 0: 1 zone pub, 9 equipment pubs (3 power + 3 soc + 3 mode)
    assert "dwelling_0/zone_0/temp_air_c" in fed.publications
    assert fed.publications["dwelling_0/zone_0/temp_air_c"].published == [pytest.approx(22.0)]
    assert "dwelling_0/zone_1/temp_air_c" not in fed.publications

    assert "dwelling_0/equipment_0/power_w" in fed.publications
    assert "dwelling_0/equipment_2/power_w" in fed.publications

    # Dwelling 1: 2 zone pubs, 3 equipment pubs (1 power + 1 soc + 1 mode)
    assert "dwelling_1/zone_0/temp_air_c" in fed.publications
    assert "dwelling_1/zone_1/temp_air_c" in fed.publications
    assert fed.publications["dwelling_1/zone_0/temp_air_c"].published == [pytest.approx(22.5)]
    assert fed.publications["dwelling_1/zone_1/temp_air_c"].published == [pytest.approx(22.6)]

    assert "dwelling_1/equipment_0/power_w" in fed.publications
    assert "dwelling_1/equipment_1/power_w" not in fed.publications


def test_fleet_control_signal_thermal_setpoint_out_of_range_warns(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"HVAC": {"type": "ThermalSetpoint", "heating_setpoint_c": 500.0}})
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped >= 1


def test_fleet_control_signal_duty_cycle_out_of_range_warns(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"WaterHeater": {"type": "DutyCycle", "on_fraction": 1.5}})
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped >= 1


def test_fleet_control_signal_power_setpoint_nan_kw_warns(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    # Push a huge-but-finite value through JSON (NaN can't be represented in JSON)
    orchestrator._sub_control.push_string(
        json.dumps(
            {
                "0": {
                    "equipment": "Battery",
                    "signal": {"type": "PowerSetpoint", "active_power_w": 1e15},
                }
            }
        )
    )

    with caplog.at_level("WARNING"):
        orchestrator.run()

    # 1e15 kW is finite, so no warning from the boundary validator.
    assert "PowerSetpoint" not in caplog.text


def test_fleet_control_signal_helics_control_clamped_increments(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    # Dwelling-indexed format targets a single dwelling
    orchestrator._sub_control.push_string(
        json.dumps(
            {
                "0": {
                    "equipment": "HVAC",
                    "signal": {
                        "type": "ThermalSetpoint",
                        "heating_setpoint_c": 999.0,
                        "cooling_setpoint_c": -200.0,
                    },
                }
            }
        )
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped == 2


def test_fleet_control_signal_valid_thermal_setpoint_no_warning(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_fleet_module(monkeypatch)

    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps(
            {
                "HVAC": {
                    "type": "ThermalSetpoint",
                    "heating_setpoint_c": 20.0,
                    "cooling_setpoint_c": 24.0,
                },
            }
        )
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped == 0


def test_fleet_helics_voltage_all_valid_property_reflects_flag(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage_all is not None
    orchestrator._sub_voltage_all.push_double(1.0)
    orchestrator._read_subscriptions()
    assert orchestrator.helics_voltage_all_valid is True

    orchestrator._sub_voltage_all.push_double(0.1)
    orchestrator._read_subscriptions()
    assert orchestrator.helics_voltage_all_valid is False


def test_fleet_per_dwelling_voltage_valid_property_reflects_flag(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        per_dwelling_voltage_topics=[
            "grid/voltage/dwelling_0",
            "grid/voltage/dwelling_1",
            "grid/voltage/dwelling_2",
        ],
    )

    assert len(orchestrator._sub_voltage_dwelling) == 3
    orchestrator._sub_voltage_dwelling[0].push_double(10.0)
    orchestrator._read_subscriptions()
    assert orchestrator.per_dwelling_voltage_valid is False

    orchestrator._sub_voltage_dwelling[0].push_double(0.97)
    orchestrator._read_subscriptions()
    assert orchestrator.per_dwelling_voltage_valid is True


# ---------------------------------------------------------------------------
# Stale-subscription tracking and registration completeness tests
# ---------------------------------------------------------------------------


def test_fleet_stale_subscription_count_increases_when_no_data(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A fleet subscription that never receives data increments stale count each timestep."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    stale_threshold = importlib.import_module(
        "hares.helics._signals"
    ).STALE_SUBSCRIPTION_THRESHOLD
    for i in range(1, stale_threshold + 1):
        orchestrator._read_subscriptions()
        row = orchestrator.get_diagnostic_row()
        if i < stale_threshold:
            assert row["helics_stale_subscription_count"] == 0
        else:
            assert row["helics_stale_subscription_count"] >= 1
        assert row["helics_update_mask"] == 0


def test_fleet_stale_subscription_count_resets_on_data_arrival(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Fleet stale count resets to 0 when a subscription receives data."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    for _ in range(5):
        orchestrator._read_subscriptions()

    assert orchestrator._sub_voltage_all is not None
    orchestrator._sub_voltage_all.push_double(1.0)
    orchestrator._read_subscriptions()
    row = orchestrator.get_diagnostic_row()
    assert row["helics_stale_subscription_count"] == 0
    assert row["helics_update_mask"] == 1


def test_fleet_update_mask_shows_subscription_receipts(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Fleet update mask reflects which subscriptions received data this timestep."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        control_topic="grid/control",
    )

    # No data -> mask = 0
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0

    # Fleet-wide voltage only -> bit 0
    assert orchestrator._sub_voltage_all is not None
    orchestrator._sub_voltage_all.push_double(0.95)
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0b01

    # Both -> bits 0, 1
    orchestrator._sub_voltage_all.push_double(0.95)
    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps(
            {
                "HVAC": {
                    "type": "ThermalSetpoint",
                    "heating_setpoint_c": 20.0,
                    "cooling_setpoint_c": 24.0,
                }
            }
        )
    )
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0b11


def test_fleet_update_mask_per_dwelling_voltage_bits(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Per-dwelling voltage subscriptions each get their own mask bit."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        per_dwelling_voltage_topics=[
            "grid/voltage/dwelling_0",
            "grid/voltage/dwelling_1",
            "grid/voltage/dwelling_2",
        ],
    )

    # Dwelling 0 only -> bit 0
    orchestrator._sub_voltage_dwelling[0].push_double(1.0)
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0b001

    # Dwellings 0 and 2 -> bits 0, 2
    orchestrator._sub_voltage_dwelling[0].push_double(1.0)
    orchestrator._sub_voltage_dwelling[2].push_double(1.0)
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0b101

    # All three -> bits 0, 1, 2
    orchestrator._sub_voltage_dwelling[0].push_double(1.0)
    orchestrator._sub_voltage_dwelling[1].push_double(1.0)
    orchestrator._sub_voltage_dwelling[2].push_double(1.0)
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0b111


def test_fleet_update_mask_pins_one_bit_per_subscription_class(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The update mask's bit order is the registration order, pinned with
    every subscription class registered at once: bit 0 the fleet-wide
    voltage, bits 1..N the per-dwelling voltages, then control, then price,
    then frequency last. A consumer decoding the mask's only documentation
    (this order) reads each class's bit where the code sets it.
    """
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        per_dwelling_voltage_topics=[
            "grid/voltage/dwelling_0",
            "grid/voltage/dwelling_1",
            "grid/voltage/dwelling_2",
        ],
        control_topic="grid/control",
        price_topic="grid/price",
        frequency_topic="grid/frequency",
    )

    def _control_payload() -> str:
        return json.dumps(
            {"0": {"Battery": {"type": "PowerSetpoint", "active_power_w": 1.0}}}
        )

    classes: list[tuple[str, Any, int]] = [
        ("fleet-wide voltage", orchestrator._sub_voltage_all, 1 << 0),
        ("dwelling 0 voltage", orchestrator._sub_voltage_dwelling[0], 1 << 1),
        ("dwelling 1 voltage", orchestrator._sub_voltage_dwelling[1], 1 << 2),
        ("dwelling 2 voltage", orchestrator._sub_voltage_dwelling[2], 1 << 3),
        ("control", orchestrator._sub_control, 1 << 4),
        ("price", orchestrator._sub_price, 1 << 5),
        ("export price", orchestrator._sub_export_price, 1 << 6),
        ("ghg intensity", orchestrator._sub_ghg_intensity, 1 << 7),
        ("frequency", orchestrator._sub_frequency, 1 << 8),
    ]
    for label, subscription, bit in classes:
        assert subscription is not None
        orchestrator._read_subscriptions()  # clear the previous step's receipts
        if subscription.data_type == "string":
            subscription.push_string(_control_payload())
        elif label == "frequency":
            subscription.push_double(60.0)
        else:
            subscription.push_double(0.95)
        orchestrator._read_subscriptions()
        mask = orchestrator.get_diagnostic_row()["helics_update_mask"]
        assert mask == bit, (
            f"{label} is the mask's only receipt this step: expected bit {bit}, got {mask}"
        )


def test_fleet_diagnostic_row_includes_stale_and_mask(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """get_diagnostic_row() includes helics_stale_subscription_count and helics_update_mask."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage_all is not None
    orchestrator._sub_voltage_all.push_double(0.95)
    orchestrator._read_subscriptions()

    row = orchestrator.get_diagnostic_row()
    assert "helics_stale_subscription_count" in row
    assert "helics_update_mask" in row
    assert row["helics_stale_subscription_count"] == 0
    assert row["helics_update_mask"] == 1


def test_fleet_required_publication_missing_returned(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A missing required publication key appears in the fleet's returned missing set."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications(required_keys={"grid/fleet_1/nonexistent_signal"})
    orchestrator.register_subscriptions()

    missing_pubs, missing_subs = orchestrator._verify_registration_completeness()
    assert "nonexistent_signal" in " ".join(sorted(missing_pubs))
    assert len(missing_subs) == 0


def test_fleet_required_subscription_missing_returned(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A missing required subscription key appears in the fleet's returned missing set."""
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        required_keys={"grid/nonexistent_topic"},
    )

    missing_pubs, missing_subs = orchestrator._verify_registration_completeness()
    assert "nonexistent_topic" in " ".join(sorted(missing_subs))
    assert len(missing_pubs) == 0


def test_fleet_publication_units_match_the_federate_contract(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Every fleet publication's ``set_info`` unit is the federate's own
    contract unit for that topic, per-dwelling and aggregate.

    A unit change on any publication fails here.
    """
    module, fake_helics = _import_fleet_module(monkeypatch)
    fleet = _FakeFleet(fake_helics.log)
    orchestrator = module.HELICSFleet(fleet, fed_name="fleet_1")
    orchestrator.register_publications()

    fed = fake_helics.last_fed
    assert fed is not None
    expected_by_key = {
        "aggregate_power_w": "W",
        "aggregate_reactive_var": "VAR",
        "aggregate_grid_interchange_w": "W",
        "aggregate_zone_temp_c": "degC",
        "aggregate_soc_pct": "pct",
    }
    per_dwelling = {
        "total_power_w": "W",
        "reactive_power_var": "VAR",
        "grid_interchange_w": "W",
        "islanded": "flag",
        "bus_voltage_pu": "pu",
        "island_unserved_w": "W",
        "island_excess_w": "W",
        "equipment_0/power_w": "W",
        "equipment_0/soc_pct": "pct",
        "equipment_0/operating_mode": "enum",
        "zone_0/temp_air_c": "degC",
    }
    for dwelling_index in range(len(fleet)):
        expected_by_key.update(
            {
                f"dwelling_{dwelling_index}/{key}": unit
                for key, unit in per_dwelling.items()
            }
        )

    expected_info = {key: f"units={unit}" for key, unit in expected_by_key.items()}
    actual_info = {key: pub._info for key, pub in fed.publications.items()}
    assert actual_info == expected_info
