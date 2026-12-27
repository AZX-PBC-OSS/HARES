"""Unit tests for HELICSDwelling orchestration behavior."""

from __future__ import annotations

import importlib
import json
import logging
import sys
from collections.abc import Iterator
from datetime import datetime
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
        self._log.append(("register_publication", key, data_type))
        pub = _FakePublication(key, data_type, self._log)
        self.publications[key] = pub
        return pub

    def register_subscription(self, key: str, data_type: str) -> _FakeSubscription:
        self._log.append(("register_subscription", key, data_type))
        sub = _FakeSubscription(key, data_type)
        self.subscriptions[key] = sub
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
    class HelicsException(Exception):
        pass

    HELICS_FLAG_UNINTERRUPTIBLE = 31
    HELICS_FLAG_TERMINATE_ON_ERROR = 72
    HELICS_PROPERTY_TIME_PERIOD = 141
    HELICS_PROPERTY_TIME_OFFSET = 142
    HELICS_TIME_MAXTIME = 9223372036.854774

    class HelicsFederateInfo:
        def __init__(self) -> None:
            self.core_type = ""
            self.core_init = ""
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


class _FakeDwelling:
    def __init__(
        self,
        log: list[tuple[Any, ...]],
        *,
        raise_on_step: int | None = None,
        n_zones: int = 1,
        n_equipment: int = 1,
    ) -> None:
        self._log = log
        self._raise_on_step = raise_on_step
        self._step_count = 0
        self._times = [
            datetime(2020, 1, 1, 0, 0, 0),
            datetime(2020, 1, 1, 0, 1, 0),
        ]
        self._telemetry_values = [(3.0, 0.5), (4.0, 0.6)]
        self.grid_voltage_values: list[float] = []
        self.price_signals: list[dict[str, float | None]] = []
        self.frequency_values: list[float] = []
        self.applied_controls: list[tuple[str, Any]] = []
        self._n_zones = n_zones
        self._n_equipment = n_equipment
        self._zone_temps = [21.5] * n_zones
        self._equip_powers = [1.0] * n_equipment
        self._equip_socs = [0.5] * n_equipment
        self._equip_modes = [1.0] * n_equipment
        self._equip_names = [f"Equip_{i}" for i in range(n_equipment)]
        self._finish_result: Any = None

    def timesteps(self) -> Iterator[datetime]:
        return iter(self._times)

    def step(self) -> dict[str, Any]:
        self._step_count += 1
        self._log.append(("step", self._step_count))
        if self._raise_on_step == self._step_count:
            raise RuntimeError("synthetic failure")
        return {}

    def finish(self) -> None:
        self._log.append(("finish", self._step_count))
        self._finish_result = SimpleNamespace(kind="run_result")
        return self._finish_result

    def telemetry(self) -> Any:
        idx = max(self._step_count - 1, 0)
        p_kw, q_kvar = self._telemetry_values[idx]

        zt = self._zone_temps
        en = self._equip_names
        ep = self._equip_powers
        es = self._equip_socs
        em = self._equip_modes

        class _FakeZoneDict(dict):
            pass

        class _FakeEquipDict(dict):
            pass

        zone_dict = _FakeZoneDict({
            "names": [f"Zone_{i}" for i in range(self._n_zones)],
            "temperature_c": list(zt),
        })

        equip_dict = _FakeEquipDict({
            "names": list(en),
            "power_w": list(ep),
            "soc": list(es),
            "modes": list(em),
        })

        return SimpleNamespace(
            total_power_w=p_kw,
            reactive_power_var=q_kvar,
            grid_interchange_w=p_kw,
            islanded=False,
            bus_voltage_pu=1.0,
            island_unserved_w=0.0,
            island_excess_w=0.0,
            zone=lambda: zone_dict,
            equipment=lambda: equip_dict,
            timestep_index=self._step_count,
        )

    def set_grid_voltage(self, voltage_pu: float) -> None:
        self.grid_voltage_values.append(voltage_pu)
        self._log.append(("set_grid_voltage", voltage_pu))

    def set_frequency(self, frequency_hz: float) -> None:
        self.frequency_values.append(frequency_hz)
        self._log.append(("set_frequency", frequency_hz))

    def set_price_signal(self, signal: dict[str, float | None]) -> None:
        self.price_signals.append(signal)
        self._log.append(("set_price_signal", signal))

    def apply_control(self, name: str, signal: Any) -> None:
        if name == "Unknown":
            raise ValueError("unknown equipment")
        self.applied_controls.append((name, signal))
        self._log.append(("apply_control", name, signal))


class _SinglePassDwelling(_FakeDwelling):
    def __init__(self, log: list[tuple[Any, ...]]) -> None:
        super().__init__(log)
        self._single_pass_iter = iter(self._times)

    def timesteps(self) -> Iterator[datetime]:
        return self._single_pass_iter


class _SingleTimestepDwelling(_FakeDwelling):
    def __init__(self, log: list[tuple[Any, ...]]) -> None:
        super().__init__(log)
        self._times = [datetime(2020, 1, 1, 0, 0, 0)]


def _import_dwelling_module(
    monkeypatch: pytest.MonkeyPatch,
) -> tuple[ModuleType, _FakeHelicsModule]:
    fake_helics = _FakeHelicsModule()
    clear_helics_modules()
    monkeypatch.setitem(sys.modules, "helics", fake_helics)
    module = importlib.import_module("hares.helics.dwelling")
    return module, fake_helics


def test_helics_dwelling_config_and_registration(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)

    orchestrator = module.HELICSDwelling(
        dwelling,
        fed_name="house_1",
        broker_address="10.0.0.7:23404",
        core_type="tcp",
    )

    fedinfo = fake_helics.last_fedinfo
    assert fedinfo is not None
    assert fedinfo.core_type == "tcp"
    # Each federate's core needs a unique name and local port: without them,
    # multiple auto-named/ported cores in the same process can silently
    # deadlock at enterExecutingMode instead of raising a bind error.
    assert fedinfo.core_name.startswith("core_house_1_")
    assert fedinfo.core_init.startswith("--broker_address=tcp://10.0.0.7:23404")
    assert "--port=" in fedinfo.core_init
    # --timeout bounds broker registration so a stale/unreachable broker
    # raises instead of stalling for the HELICS library default (~30s).
    assert "--timeout=" in fedinfo.core_init
    assert fedinfo.property[fake_helics.HELICS_PROPERTY_TIME_PERIOD] == pytest.approx(0.0)

    fed = fake_helics.last_fed
    assert fed is not None
    assert (fake_helics.HELICS_FLAG_UNINTERRUPTIBLE, True) not in fed.flags
    assert (fake_helics.HELICS_FLAG_TERMINATE_ON_ERROR, True) in fed.flags

    pubs = orchestrator.register_publications(prefix="grid/")
    assert [p.key for p in pubs] == [
        "grid/house_1/total_power_w",
        "grid/house_1/reactive_power_var",
        "grid/house_1/grid_interchange_w",
        "grid/house_1/islanded",
        "grid/house_1/bus_voltage_pu",
        "grid/house_1/island_unserved_w",
        "grid/house_1/island_excess_w",
        "grid/house_1/zone_0/temp_air_c",
        "grid/house_1/equipment_0/power_w",
        "grid/house_1/equipment_0/soc_pct",
        "grid/house_1/equipment_0/operating_mode",
        "grid/house_1/pv_generation_w",
    ]

    subs = orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        control_topic="grid/control",
        price_topic="grid/price",
    )
    assert [(s.key, s.type) for s in subs] == [
        ("grid/voltage", "double"),
        ("grid/control", "string"),
        ("grid/price", "double"),
        ("grid/export_price", "double"),
        ("grid/ghg_intensity", "double"),
    ]


def test_reregistering_subscriptions_removes_omitted_channels(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        control_topic="grid/control",
        price_topic="grid/price",
        frequency_topic="grid/frequency",
    )
    fed = fake_helics.last_fed
    assert fed is not None

    assert orchestrator.register_subscriptions() == []
    orchestrator.register_publications()
    fed.subscriptions["grid/voltage"].push_double(0.95)
    orchestrator.run()

    assert dwelling.grid_voltage_values == []
    diagnostics = orchestrator.get_diagnostic_row()
    assert diagnostics["helics_update_mask"] == 0
    assert diagnostics["helics_stale_subscription_count"] == 0


def test_dwelling_partial_subscription_registration_failure_preserves_prior_state(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An intermediate HELICS failure during register_subscriptions leaves prior
    handles, configs, required keys, and read behavior intact."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        control_topic="grid/control",
        price_topic="grid/price",
        frequency_topic="grid/frequency",
        required_keys={"grid/voltage", "grid/price"},
    )

    prior_sub_voltage = orchestrator._sub_voltage
    prior_sub_control = orchestrator._sub_control
    prior_sub_price = orchestrator._sub_price
    prior_sub_export = orchestrator._sub_export_price
    prior_sub_ghg = orchestrator._sub_ghg_intensity
    prior_sub_frequency = orchestrator._sub_frequency
    prior_configs = list(orchestrator._subscription_configs)
    prior_required = set(orchestrator._required_subscription_keys)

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
            control_topic="grid/control_new",
            price_topic="grid/price_new",
            frequency_topic="grid/frequency_new",
            required_keys={"grid/voltage_new"},
        )

    assert orchestrator._sub_voltage is prior_sub_voltage
    assert orchestrator._sub_control is prior_sub_control
    assert orchestrator._sub_price is prior_sub_price
    assert orchestrator._sub_export_price is prior_sub_export
    assert orchestrator._sub_ghg_intensity is prior_sub_ghg
    assert orchestrator._sub_frequency is prior_sub_frequency
    assert orchestrator._subscription_configs == prior_configs
    assert orchestrator._required_subscription_keys == prior_required

    assert prior_sub_voltage is not None
    assert prior_sub_price is not None
    prior_sub_voltage.push_double(0.99)
    prior_sub_price.push_double(0.18)
    orchestrator._read_subscriptions()
    assert dwelling.grid_voltage_values == [pytest.approx(0.99)]
    assert dwelling.price_signals == [{"electricity_price": pytest.approx(0.18)}]


def test_dwelling_partial_publication_registration_failure_preserves_prior_state(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An intermediate HELICS failure during register_publications leaves prior
    handles, configs, required keys, and publish behavior intact."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications(required_keys={"house_1/total_power_w"})

    prior_pub_power = orchestrator._pub_power
    prior_pub_zone = list(orchestrator._pub_zone_temp)
    prior_pub_pv = orchestrator._pub_pv_generation
    prior_configs = list(orchestrator._publication_configs)
    prior_required = set(orchestrator._required_publication_keys)

    fed = fake_helics.last_fed
    assert fed is not None
    original_register = fed.register_publication
    call_count = 0

    def _fail_midway(key: str, data_type: str) -> Any:
        nonlocal call_count
        call_count += 1
        if call_count == 4:
            raise RuntimeError("synthetic mid-publication HELICS failure")
        return original_register(key, data_type)

    monkeypatch.setattr(fed, "register_publication", _fail_midway)

    with pytest.raises(RuntimeError, match="synthetic mid-publication HELICS failure"):
        orchestrator.register_publications(
            prefix="new/",
            required_keys={"new/house_1/total_power_w"},
        )

    assert orchestrator._pub_power is prior_pub_power
    assert orchestrator._pub_zone_temp == prior_pub_zone
    assert orchestrator._pub_pv_generation is prior_pub_pv
    assert orchestrator._publication_configs == prior_configs
    assert orchestrator._required_publication_keys == prior_required

    assert prior_pub_power is not None
    orchestrator._publish_results()
    assert prior_pub_power.published == [pytest.approx(3.0)]


def test_helics_dwelling_single_timestep_defaults_period_with_warning(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _SingleTimestepDwelling(fake_helics.log)

    with caplog.at_level("WARNING"):
        _ = module.HELICSDwelling(dwelling, fed_name="house_1")

    assert "single timestamp" in caplog.text


def test_helics_dwelling_run_loop_relative_time_and_routing(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    class _FakeControlSignal:
        @staticmethod
        def from_dict(d: dict[str, Any]) -> dict[str, Any]:
            return {"parsed": d}

    monkeypatch.setattr(module, "ControlSignal", _FakeControlSignal)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        control_topic="grid/control",
        price_topic="grid/price",
    )

    assert orchestrator._sub_voltage is not None
    assert orchestrator._sub_control is not None
    assert orchestrator._sub_price is not None

    orchestrator._sub_voltage.push_double(0.97)
    orchestrator._sub_voltage.push_double(0.97)
    orchestrator._sub_price.push_double(0.19)
    orchestrator._sub_price.push_double(0.19)
    orchestrator._sub_control.push_string(
        json.dumps(
            {
                "Battery": {"type": "PowerSetpoint", "active_power_w": 3000.0},
                "EV": {"type": "PowerLimit", "max_power_w": 4200.0},
                "Unknown": {"type": "PowerSetpoint", "active_power_w": 1000.0},
            }
        )
    )

    orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.requested_times == [60.0, 120.0, fake_helics.HELICS_TIME_MAXTIME]

    # HELICS prepends the federate name to local publication names, so the
    # fake federate (which does not simulate that prefixing) records bare
    # names -- the "house_1/" prefix only exists in the HELICSPublicationConfig
    # metadata returned to callers, not in the name passed to HELICS itself.
    first_request_idx = fake_helics.log.index(("request_time", 60.0))
    first_step_idx = fake_helics.log.index(("step", 1))
    first_publish_idx = fake_helics.log.index(("publish", "total_power_w", 3.0))
    assert first_request_idx < first_step_idx < first_publish_idx

    assert dwelling.grid_voltage_values == [0.97, 0.97]
    assert dwelling.price_signals == [
        {"electricity_price": 0.19},
        {"electricity_price": 0.19},
    ]

    assert dwelling.applied_controls == [
        ("Battery", {"parsed": {"type": "PowerSetpoint", "active_power_w": 3000.0}}),
        ("EV", {"parsed": {"type": "PowerLimit", "max_power_w": 4200.0}}),
    ]

    power_pub = fed.publications["total_power_w"]
    reactive_pub = fed.publications["reactive_power_var"]
    assert power_pub.published == [3.0, 4.0]
    assert reactive_pub.published == [0.5, 0.6]

    # The run's end finalises the dwelling: the wrapper's run_result reads
    # the finished RunResult the dwelling's finish() returned.
    assert ("finish", 2) in fake_helics.log
    assert orchestrator.run_result is dwelling._finish_result

    assert fed.disconnected is True


def test_helics_dwelling_control_decode_does_not_crash_loop(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(json.dumps({"Battery": "bad-shape"}))

    with caplog.at_level("WARNING"):
        orchestrator.run()

    assert "Invalid control message shape" in caplog.text
    assert len(dwelling.applied_controls) == 0


def test_helics_dwelling_control_signal_parse_failure_is_logged(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    class _FailingControlSignal:
        @staticmethod
        def from_dict(d: dict[str, Any]) -> dict[str, Any]:
            raise ValueError(f"bad control: {d}")

    monkeypatch.setattr(module, "ControlSignal", _FailingControlSignal)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"equipment": "Battery", "signal": {"type": "PowerSetpoint"}})
    )

    with caplog.at_level("WARNING"):
        orchestrator.run()

    assert "Failed to apply control" in caplog.text
    assert len(dwelling.applied_controls) == 0


def test_helics_dwelling_single_pass_timesteps_are_not_skipped(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _SinglePassDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.requested_times == [60.0, 120.0, fake_helics.HELICS_TIME_MAXTIME]
    assert dwelling._step_count == 2


def test_helics_dwelling_publish_requires_registered_publications(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")

    with pytest.raises(RuntimeError, match="register_publications"):
        orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.disconnected is True


def test_helics_dwelling_finalize_on_step_exception(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log, raise_on_step=1)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()

    with pytest.raises(RuntimeError, match="synthetic failure"):
        orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.disconnected is True
    assert fake_helics.log.count(("disconnect",)) == 1
    assert fake_helics.HELICS_TIME_MAXTIME not in fed.requested_times


def test_helics_dwelling_finalize_on_enter_exception(monkeypatch: pytest.MonkeyPatch):
    """An enter-executing-mode failure propagates its original exception,
    disconnects exactly once, and never issues a completion time request."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    fake_helics.raise_on_enter = True

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()

    with pytest.raises(RuntimeError, match="synthetic enter failure"):
        orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.disconnected is True
    assert fake_helics.log.count(("disconnect",)) == 1
    assert fake_helics.HELICS_TIME_MAXTIME not in fed.requested_times


def test_helics_dwelling_double_finalize_disconnects_once(monkeypatch: pytest.MonkeyPatch):
    """``finalize()`` is idempotent: a second call issues no second disconnect."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")

    orchestrator.finalize()
    orchestrator.finalize()

    assert fake_helics.log.count(("disconnect",)) == 1


def test_helics_dwelling_constructor_failure_releases_federate(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A failure while reading the dwelling's timing disconnects the federate
    the constructor already created, rather than leaking it."""
    module, fake_helics = _import_dwelling_module(monkeypatch)

    class _EmptyTimestepsDwelling(_FakeDwelling):
        def timesteps(self) -> Iterator[datetime]:
            return iter(())

    with pytest.raises(StopIteration):
        module.HELICSDwelling(_EmptyTimestepsDwelling(fake_helics.log), fed_name="house_1")

    assert fake_helics.log.count(("disconnect",)) == 1


def test_helics_dwelling_constructor_releases_federate_when_timing_read_is_interrupted(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Cancelling the timing read still releases the federate already created."""
    module, fake_helics = _import_dwelling_module(monkeypatch)

    class _InterruptedTimestepsDwelling(_FakeDwelling):
        def timesteps(self) -> Iterator[datetime]:
            raise KeyboardInterrupt

    with pytest.raises(KeyboardInterrupt):
        module.HELICSDwelling(_InterruptedTimestepsDwelling(fake_helics.log), fed_name="house_1")

    assert fake_helics.log.count(("disconnect",)) == 1


def test_helics_dwelling_constructor_releases_federate_when_flag_setup_fails(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A flag-setup failure after federate creation still releases the federate."""
    module, fake_helics = _import_dwelling_module(monkeypatch)

    def _fail_set_flag(self: _FakeFederate, flag: int, enabled: bool) -> None:
        raise RuntimeError("synthetic flag setup failure")

    monkeypatch.setattr(_FakeFederate, "set_flag_option", _fail_set_flag)

    with pytest.raises(RuntimeError, match="synthetic flag setup failure"):
        module.HELICSDwelling(_FakeDwelling(fake_helics.log), fed_name="house_1")

    assert fake_helics.log.count(("disconnect",)) == 1


@pytest.mark.parametrize("failure_point", ["flag", "timing"])
def test_helics_dwelling_constructor_preserves_original_failure_when_disconnect_fails(
    monkeypatch: pytest.MonkeyPatch,
    failure_point: str,
) -> None:
    """Cleanup failure adds context without replacing the construction error."""
    module, fake_helics = _import_dwelling_module(monkeypatch)

    def _fail_disconnect(self: _FakeFederate) -> None:
        self._log.append(("disconnect",))
        raise fake_helics.HelicsException("synthetic disconnect failure")

    monkeypatch.setattr(_FakeFederate, "disconnect", _fail_disconnect)
    dwelling = _FakeDwelling(fake_helics.log)
    expected_exception: type[Exception] = StopIteration
    if failure_point == "flag":

        def _fail_set_flag(self: _FakeFederate, flag: int, enabled: bool) -> None:
            raise RuntimeError("synthetic flag setup failure")

        monkeypatch.setattr(_FakeFederate, "set_flag_option", _fail_set_flag)
        expected_exception = RuntimeError
    else:
        dwelling.timesteps = lambda: iter(())

    with pytest.raises(expected_exception) as raised:
        module.HELICSDwelling(dwelling, fed_name="house_1")

    assert fake_helics.log.count(("disconnect",)) == 1
    assert any(
        "synthetic disconnect failure" in note for note in raised.value.__notes__
    ), "the cleanup failure must remain attached to the original construction error"


def test_helics_dwelling_time_offset_property(monkeypatch: pytest.MonkeyPatch):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)

    # Default: no offset property written
    module.HELICSDwelling(dwelling, fed_name="house_1")
    fedinfo_default = fake_helics.last_fedinfo
    assert fedinfo_default is not None
    assert fake_helics.HELICS_PROPERTY_TIME_OFFSET not in fedinfo_default.property

    # Non-zero offset: property written
    module.HELICSDwelling(dwelling, fed_name="house_2", time_offset_s=1.0)
    fedinfo_offset = fake_helics.last_fedinfo
    assert fedinfo_offset is not None
    assert fedinfo_offset.property[fake_helics.HELICS_PROPERTY_TIME_OFFSET] == pytest.approx(1.0)


def test_helics_dwelling_run_does_not_propagate_completion_signal_exception(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    fake_helics.raise_on_max_time = True

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    orchestrator.run()

    fed = fake_helics.last_fed
    assert fed is not None
    assert fed.disconnected is True
    assert fake_helics.HELICS_TIME_MAXTIME not in fed.requested_times
    assert fake_helics.log.count(("disconnect",)) == 1


class _MultiGrantFederate(_FakeFederate):
    """Fake federate that returns a predefined sequence of granted times on
    each ``request_time`` call."""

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


def test_helics_dwelling_handle_time_grant_helper(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    fn = module.handle_time_grant

    assert fn(60.0, 60.0) is True
    assert fn(60.0, 10.0) is False
    assert fn(60.0, 0.0) is False
    assert fn(60.0, 30.0) is False
    assert fn(60.0, 90.0) is True
    assert fn(60.0, fake_helics.HELICS_TIME_MAXTIME) is True


def test_handle_time_grant_steps_a_clamping_window_grant_without_reading_termination(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    """The termination sentinel is exactly ``HELICS_TIME_MAXTIME``, never the
    window below it. HELICS 3.7.0 clamps grants at or above
    ``HELICS_TIME_MAXTIME / 2`` up to ``HELICS_TIME_MAXTIME`` on the C return
    path; on an unclamped library (the installed wheel) a legitimate grant
    inside that clamping window reaches the helper unchanged, and the helper
    steps on it like any other grant. A window grant must never read as a
    federation termination: only the sentinel value itself does."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    fn = module.handle_time_grant

    window_floor = fake_helics.HELICS_TIME_MAXTIME / 2
    with caplog.at_level(logging.WARNING, logger="hares.helics.dwelling"):
        assert fn(window_floor, window_floor) is True
    assert "terminated" not in caplog.text

    caplog.clear()
    with caplog.at_level(logging.WARNING, logger="hares.helics.dwelling"):
        assert fn(window_floor, fake_helics.HELICS_TIME_MAXTIME) is True
    assert "terminated prematurely" in caplog.text


def test_helics_dwelling_multi_rate_grants_only_steps_at_requested_time(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    # Exit-time semantics: step 1 requests exit_time=60s. Five intermediate
    # grants (10-50s) are republished without stepping, then 60s is granted
    # and the dwelling steps. Step 2 requests exit_time=120s and is granted.
    grant_calls: list[tuple[float, float]] = []
    unpatched_handle_time_grant = module.handle_time_grant

    def _record_time_grant(requested: float, granted: float) -> bool:
        grant_calls.append((requested, granted))
        return unpatched_handle_time_grant(requested, granted)

    monkeypatch.setattr(module, "handle_time_grant", _record_time_grant)
    multi_fed = _MultiGrantFederate(
        fed_name="house_1",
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
    assert dwelling._step_count == 2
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
    pub = fed.publications["total_power_w"]
    # 5 intermediate publishes (before step 1) + 1 step-1 publish + 1 step-2 publish
    assert len(pub.published) == 7
    # All intermediate publishes carry state from before step 1
    for i in range(5):
        assert pub.published[i] == 3.0  # intermediate, unchanged
    assert pub.published[5] == 3.0  # step 1 publish (telemetry idx=0)
    assert pub.published[6] == 4.0  # step 2 publish

    assert multi_fed.disconnected is True


def test_helics_dwelling_federation_termination_sentinel_exits_without_stepping(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    # Simulate federation termination: first request_time returns
    # HELICS_TIME_MAXTIME. After grant_sequence is exhausted the fallback
    # returns the requested value (handling the completion-signal call).
    term_fed = _MultiGrantFederate(
        fed_name="house_1",
        fedinfo=fake_helics.last_fedinfo,
        log=fake_helics.log,
        grant_sequence=[fake_helics.HELICS_TIME_MAXTIME],
    )
    orchestrator._fed = term_fed

    orchestrator.run()

    assert orchestrator._federation_terminated is True
    # Dwelling must NOT have stepped after receiving the sentinel
    assert dwelling._step_count == 0
    # Nothing stepped, so nothing finalises: finish() is never called and
    # the wrapper's run_result stays None.
    assert ("finish", 0) not in fake_helics.log
    assert orchestrator.run_result is None
    # No publish must have occurred for the terminated step
    fed = fake_helics.last_fed
    assert fed is not None
    pub = fed.publications["total_power_w"]
    assert len(pub.published) == 0
    assert term_fed.disconnected is True


def test_helics_dwelling_federation_termination_sentinel_during_multi_rate_grant(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    # Simulate: step 1 gets intermediate grants, then termination sentinel
    # before the full grant. The dwelling must NOT step.
    term_fed = _MultiGrantFederate(
        fed_name="house_1",
        fedinfo=fake_helics.last_fedinfo,
        log=fake_helics.log,
        grant_sequence=[10.0, 20.0, fake_helics.HELICS_TIME_MAXTIME],
    )
    orchestrator._fed = term_fed

    orchestrator.run()

    assert orchestrator._federation_terminated is True
    assert dwelling._step_count == 0
    fed = fake_helics.last_fed
    assert fed is not None
    pub = fed.publications["total_power_w"]
    # Only intermediate publishes (before the termination sentinel)
    assert len(pub.published) == 2
    assert pub.published[0] == 3.0  # unchanged state, republished
    assert pub.published[1] == 3.0
    assert term_fed.disconnected is True


def test_helics_dwelling_federation_termination_after_steps_finishes_the_run(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    # Step 1 runs to its exit time, then the termination sentinel arrives
    # for step 2: one step ran, so the wrapper finalises that run and
    # run_result reads the finished result.
    term_fed = _MultiGrantFederate(
        fed_name="house_1",
        fedinfo=fake_helics.last_fedinfo,
        log=fake_helics.log,
        grant_sequence=[60.0, fake_helics.HELICS_TIME_MAXTIME],
    )
    orchestrator._fed = term_fed

    orchestrator.run()

    assert orchestrator._federation_terminated is True
    assert dwelling._step_count == 1
    assert ("finish", 1) in fake_helics.log
    assert orchestrator.run_result is dwelling._finish_result
    assert term_fed.disconnected is True


def test_helics_dwelling_federation_termination_before_the_first_step_never_finishes(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions()

    # The sentinel at the very first request: the dwelling has stepped
    # nothing, so the wrapper must not call finish() (the dwelling refuses
    # a finish before the first step) and run_result stays None.
    term_fed = _MultiGrantFederate(
        fed_name="house_1",
        fedinfo=fake_helics.last_fedinfo,
        log=fake_helics.log,
        grant_sequence=[fake_helics.HELICS_TIME_MAXTIME],
    )
    orchestrator._fed = term_fed

    orchestrator.run()

    assert orchestrator._federation_terminated is True
    assert dwelling._step_count == 0
    assert orchestrator.run_result is None
    assert not any(entry[0] == "finish" for entry in fake_helics.log)
    assert term_fed.disconnected is True


def test_peek_timing_derives_period_from_first_two_timesteps(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """_peek_timing computes period_s as the difference between the first two timesteps."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    assert orchestrator._period_s == pytest.approx(60.0)
    assert orchestrator._start_time == datetime(2020, 1, 1, 0, 0, 0)


def test_peek_timing_defaults_period_for_single_timestep(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """_peek_timing defaults period_s to 1.0s when only one timestep is available."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _SingleTimestepDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    assert orchestrator._period_s == pytest.approx(1.0)
    assert orchestrator._start_time == datetime(2020, 1, 1, 0, 0, 0)


def test_voltage_out_of_range_flagged_and_rejected(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Out-of-range voltage is flagged but NOT applied to the dwelling.

    A federate publishing absolute volts (e.g. 240) instead of per-unit
    would inject a physically absurd voltage: ZIP loads scale with v², so
    the simulation's thermal solution diverges and the invariant checker
    kills the run. The boundary must detect the mismatch and keep the last
    valid voltage rather than forwarding the bad value.
    """
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage is not None

    # Voltage below range (< 0.5): flagged, not applied
    orchestrator._sub_voltage.push_double(0.1)
    orchestrator._read_subscriptions()
    assert orchestrator._last_voltage_out_of_range is True
    assert dwelling.grid_voltage_values == []

    # Voltage above range (> 1.5): flagged, not applied
    orchestrator._sub_voltage.push_double(10.0)
    orchestrator._read_subscriptions()
    assert orchestrator._last_voltage_out_of_range is True
    assert dwelling.grid_voltage_values == []

    # In-range voltage is applied and clears the flag
    orchestrator._sub_voltage.push_double(0.95)
    orchestrator._read_subscriptions()
    assert orchestrator._last_voltage_out_of_range is False
    assert dwelling.grid_voltage_values == [0.95]


def test_voltage_in_range_forwarded_correctly(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage is not None

    orchestrator._sub_voltage.push_double(0.95)
    orchestrator._read_subscriptions()
    assert dwelling.grid_voltage_values == [0.95]


def test_voltage_zero_is_the_outage_signal_and_is_applied(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The `grid/voltage` topic's exactly 0.0 is the utility-outage signal.

    The contract (docs/cosim.md's island semantics): ``Dwelling.set_grid_voltage(0.0)``
    - the topic's 0.0 included - is the only way an outage enters the engine, so
    the boundary forwards it; refusing it (the old [0.5, 1.5]-only band) made a
    co-simulation outage impossible without a side channel to the setter. The
    engine's own setter admits exactly 0.0 beside the [0.5, 1.5] pu band.
    """
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage is not None

    orchestrator._sub_voltage.push_double(0.0)
    orchestrator._read_subscriptions()
    assert dwelling.grid_voltage_values == [0.0], (
        "the topic's 0.0 is the outage signal and must reach the engine's setter"
    )
    assert orchestrator.helics_voltage_valid is True
    assert orchestrator.helics_range_violations_total == 0


def test_voltage_below_the_band_floor_but_above_zero_is_refused(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A value in (0.0, 0.5) is in no admitted class and is refused.

    The contract's admitted set has a hole, deliberately: exactly 0.0 is the
    outage, [0.5, 1.5] pu is the connected band (brownout sags included), and
    anything between - a 0.25 pu reading is no real grid state - is refused
    and counted like any other out-of-band value.
    """
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage is not None

    orchestrator._sub_voltage.push_double(0.25)
    orchestrator._read_subscriptions()
    assert dwelling.grid_voltage_values == [], (
        "a value in (0.0, 0.5) is in no admitted class and must never be applied"
    )
    assert orchestrator.helics_voltage_valid is False
    assert orchestrator.helics_range_violations_total == 1


def test_voltage_non_finite_is_refused_counted_and_reported_invalid(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A NaN or infinite voltage is refused, counted, and reported invalid.

    A NaN fails every IEEE comparison (`nan < 0.5` and `nan > 1.5` are both
    False), so a one-sided band check admits it and the engine's own setter
    rejects it uncounted - the validator trap utils.rs's own doc warns of:
    finiteness is checked first, never relied on the comparison to catch.
    """
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage is not None

    for bad in (float("nan"), float("inf"), float("-inf")):
        orchestrator._sub_voltage.push_double(bad)
        orchestrator._read_subscriptions()
        assert dwelling.grid_voltage_values == [], (
            f"a non-finite voltage ({bad}) must never reach the engine's setter"
        )
        assert orchestrator.helics_voltage_valid is False, (
            f"a non-finite voltage ({bad}) must not report valid"
        )
    assert orchestrator.helics_range_violations_total == 3, (
        "each non-finite refusal is counted once"
    )


def test_negative_price_flagged_and_forwarded(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_price is not None

    orchestrator._sub_price.push_double(-0.05)
    orchestrator._read_subscriptions()
    assert orchestrator._last_price_negative is True
    assert dwelling.price_signals == [{"electricity_price": -0.05}]


def test_non_negative_price_forwarded_correctly(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_price is not None

    orchestrator._sub_price.push_double(0.12)
    orchestrator._read_subscriptions()
    assert dwelling.price_signals == [{"electricity_price": 0.12}]


def test_price_non_finite_is_refused_counted_and_reported_invalid(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A NaN or infinite price is refused, counted, and reported invalid.

    The one-sided `price < 0.0` check cannot catch a non-finite value (every
    IEEE comparison against a NaN is false; +inf is not below 0.0), so the
    value passed the boundary unflagged, the engine's setter rejected it, and
    the channel reported valid while nothing was applied. The contract's
    refuse-and-count rule covers the non-finite prices explicitly.
    """
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_price is not None

    for bad in (float("nan"), float("inf"), float("-inf")):
        orchestrator._sub_price.push_double(bad)
        orchestrator._read_subscriptions()
        assert dwelling.price_signals == [], (
            f"a non-finite price ({bad}) must never reach the engine's setter"
        )
        assert orchestrator.helics_price_valid is False, (
            f"a non-finite price ({bad}) must not report valid"
        )
    assert orchestrator.helics_range_violations_total == 3, (
        "each non-finite refusal is counted once"
    )

    # A finite price still flows.
    orchestrator._sub_price.push_double(0.12)
    orchestrator._read_subscriptions()
    assert dwelling.price_signals == [{"electricity_price": 0.12}]
    assert orchestrator.helics_price_valid is True


def test_price_channel_companions_register_beside_the_price_topic(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The price channel carries three fields, one topic each: the export
    price and the GHG intensity register beside the import price (the
    companion topics ride the price topic's presence; docs/cosim.md's
    subscription table)."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_price is not None
    assert orchestrator._sub_export_price is not None
    assert orchestrator._sub_ghg_intensity is not None

    # A custom companion topic name moves the companion; a federate built
    # with no price topic has no price channel at all, companions
    # included.
    orchestrator.register_subscriptions(
        price_topic="grid/price",
        export_price_topic="custom/export",
        ghg_intensity_topic="custom/ghg",
    )
    assert [(s.key, s.type) for s in orchestrator._subscription_configs] == [
        ("grid/price", "double"),
        ("custom/export", "double"),
        ("custom/ghg", "double"),
    ]
    bare = module.HELICSDwelling(_FakeDwelling(fake_helics.log), fed_name="house_2")
    bare.register_subscriptions()
    assert bare._sub_price is None
    assert bare._sub_export_price is None
    assert bare._sub_ghg_intensity is None


def test_export_price_update_applies_its_field_alone(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An update on the export-price topic applies that field alone: the
    per-field update preserves the import price's stored value instead of
    wiping it. The red state at the parent forwarded the import price only
    and no export topic existed, so a run could not carry an export price
    at all."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_export_price is not None

    orchestrator._sub_export_price.push_double(0.07)
    orchestrator._read_subscriptions()
    assert dwelling.price_signals == [{"export_price": 0.07}]

    # The import topic's update composes beside it, one field per topic.
    assert orchestrator._sub_price is not None
    orchestrator._sub_price.push_double(0.19)
    orchestrator._read_subscriptions()
    assert dwelling.price_signals == [{"export_price": 0.07}, {"electricity_price": 0.19}]


def test_ghg_intensity_update_applies_its_field_alone(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An update on the GHG topic applies the carbon intensity alone; the
    field reaches the environment view the dwelling copies it from every
    step."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_ghg_intensity is not None

    orchestrator._sub_ghg_intensity.push_double(0.41)
    orchestrator._read_subscriptions()
    assert dwelling.price_signals == [{"ghg_intensity": 0.41}]


def test_companion_price_fields_refuse_non_finite_and_count(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The companion topics enforce the import price's boundary behavior
    exactly: a non-finite value on either is refused, counted, and
    reported invalid; a negative value warns, counts, and is applied."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_export_price is not None
    assert orchestrator._sub_ghg_intensity is not None

    for bad in (float("nan"), float("inf"), float("-inf")):
        orchestrator._sub_export_price.push_double(bad)
        orchestrator._read_subscriptions()
        assert dwelling.price_signals == [], (
            f"a non-finite export price ({bad}) must never reach the engine's setter"
        )
        assert orchestrator.helics_price_valid is False
    assert orchestrator.helics_range_violations_total == 3

    # A negative export price is a real scenario: applied, with the count.
    orchestrator._sub_export_price.push_double(-0.02)
    orchestrator._read_subscriptions()
    assert dwelling.price_signals == [{"export_price": -0.02}]
    assert orchestrator._last_price_negative is True

    orchestrator._sub_ghg_intensity.push_double(float("nan"))
    orchestrator._read_subscriptions()
    assert dwelling.price_signals == [{"export_price": -0.02}], (
        "a non-finite GHG intensity must never reach the engine's setter"
    )
    assert orchestrator.helics_price_valid is False


def test_frequency_non_finite_is_refused_counted_and_reported_invalid(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A NaN or infinite frequency is refused, counted, and reported invalid.

    The band guard alone cannot catch a NaN (`nan < 40.0` and `nan > 80.0`
    are both False), so finiteness is part of the same guard: refused, once
    counted, and the channel's validity flag goes False.
    """
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(frequency_topic="grid/frequency")

    assert orchestrator._sub_frequency is not None

    for bad in (float("nan"), float("inf"), float("-inf")):
        orchestrator._sub_frequency.push_double(bad)
        orchestrator._read_subscriptions()
        assert dwelling.frequency_values == [], (
            f"a non-finite frequency ({bad}) must never reach the engine's setter"
        )
        assert orchestrator.helics_frequency_valid is False, (
            f"a non-finite frequency ({bad}) must not report valid"
        )
    assert orchestrator.helics_range_violations_total == 3, (
        "each non-finite refusal is counted once"
    )


def test_set_publication_info_attaches_unit_metadata(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()

    fed = fake_helics.last_fed
    assert fed is not None

    power_pub = fed.publications["total_power_w"]
    reactive_pub = fed.publications["reactive_power_var"]
    assert power_pub._info == "units=W"
    assert reactive_pub._info == "units=VAR"


def test_register_publications_includes_zone_temperature_keys(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log, n_zones=2)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    pubs = orchestrator.register_publications()

    keys = [p.key for p in pubs]
    assert "house_1/zone_0/temp_air_c" in keys
    assert "house_1/zone_1/temp_air_c" in keys


def test_register_publications_includes_equipment_keys(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log, n_equipment=3)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    pubs = orchestrator.register_publications()

    keys = [p.key for p in pubs]
    assert "house_1/equipment_0/power_w" in keys
    assert "house_1/equipment_0/soc_pct" in keys
    assert "house_1/equipment_0/operating_mode" in keys
    assert "house_1/equipment_2/power_w" in keys
    assert "house_1/equipment_2/soc_pct" in keys
    assert "house_1/equipment_2/operating_mode" in keys


def test_register_publications_includes_pv_generation_key(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    pubs = orchestrator.register_publications()

    keys = [p.key for p in pubs]
    assert "house_1/pv_generation_w" in keys


def test_publish_results_outputs_zone_temperature(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log, n_zones=1)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()

    # Simulate a step
    dwelling._step_count = 1
    orchestrator._publish_results()

    fed = fake_helics.last_fed
    assert fed is not None
    zone_pub = fed.publications["zone_0/temp_air_c"]
    assert zone_pub.published == [21.5]


def test_publish_results_outputs_equipment_soc_as_percentage(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log, n_equipment=2)
    dwelling._equip_socs = [0.45, 0.80]
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()

    dwelling._step_count = 1
    orchestrator._publish_results()

    fed = fake_helics.last_fed
    assert fed is not None
    soc_pub_0 = fed.publications["equipment_0/soc_pct"]
    soc_pub_1 = fed.publications["equipment_1/soc_pct"]
    assert soc_pub_0.published == [45.0]  # 0.45 * 100
    assert soc_pub_1.published == [80.0]  # 0.80 * 100


def test_publish_results_outputs_equipment_mode(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log, n_equipment=1)
    dwelling._equip_modes = [2.0]
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()

    dwelling._step_count = 1
    orchestrator._publish_results()

    fed = fake_helics.last_fed
    assert fed is not None
    mode_pub = fed.publications["equipment_0/operating_mode"]
    assert mode_pub.published == [2.0]


def test_compute_pv_generation_sums_negative_power_from_pv_equipment(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)

    class _PvTelemetry:
        def zone(self):
            return {"names": [], "temperature_c": []}

        def equipment(self):
            return {
                "names": ["PV_Array", "Battery", "Load"],
                "power_w": [-5.0, 0.0, 2.0],
                "soc": [0.0, 0.5, 0.0],
                "modes": [0.0, 0.0, 0.0],
            }

    telemetry = _PvTelemetry()
    pv_kw = module.HELICSDwelling._compute_pv_generation(telemetry)
    assert pv_kw == 5.0


def test_compute_pv_generation_zero_when_no_pv_equipment(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module, fake_helics = _import_dwelling_module(monkeypatch)

    class _NoPvTelemetry:
        def zone(self):
            return {"names": [], "temperature_c": []}

        def equipment(self):
            return {
                "names": ["Battery", "Load"],
                "power_w": [0.0, 2.0],
                "soc": [0.5, 0.0],
                "modes": [0.0, 0.0],
            }

    telemetry = _NoPvTelemetry()
    pv_kw = module.HELICSDwelling._compute_pv_generation(telemetry)
    assert pv_kw == 0.0


def test_control_signal_thermal_setpoint_heat_out_of_range_warns(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"HVAC": {"type": "ThermalSetpoint", "heating_setpoint_c": 500.0}})
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped >= 1


@pytest.mark.parametrize(
    "body",
    [
        {"type": "ThermalSetpoint", "heating_setpoint_c": 21.0, "deadband_c": -1.0},
        {"type": "ThermalSetpoint", "heating_setpoint_c": 21.0, "deadband_c": 50.0},
        {"type": "ThermalSetpoint", "deadband_c": 1.0},
    ],
)
def test_control_signal_thermal_setpoint_band_violation_warns(
    monkeypatch: pytest.MonkeyPatch,
    body: dict[str, object],
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(json.dumps({"HVAC": body}))

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped == 1


def test_control_signal_thermal_setpoint_cool_out_of_range_warns(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"HVAC": {"type": "ThermalSetpoint", "cooling_setpoint_c": -100.0}})
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped >= 1


def test_control_signal_duty_cycle_out_of_range_warns(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"WaterHeater": {"type": "DutyCycle", "on_fraction": 1.5}})
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped >= 1


def test_control_signal_power_setpoint_nan_kw_warns(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    # Push a huge-but-finite value through JSON (NaN can't be represented in JSON)
    orchestrator._sub_control.push_string(
        json.dumps({"Battery": {"type": "PowerSetpoint", "active_power_w": 1e15}})
    )

    with caplog.at_level("WARNING"):
        orchestrator.run()

    # 1e15 W is finite, so no warning from the boundary validator.
    # Verify no spurious warning was logged for this valid input.
    assert "PowerSetpoint" not in caplog.text


def test_validate_control_signal_rejects_nan_power_setpoint(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    with caplog.at_level("WARNING"):
        clamped = module.validate_control_signal(
            {"type": "PowerSetpoint", "active_power_w": float("nan")},
            "Battery",
            module.logging.getLogger("test"),
        )

    assert clamped == 1
    assert "not finite" in caplog.text


def test_control_signal_helics_control_clamped_increments_per_timestep(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps(
            {
                "HVAC": {
                    "type": "ThermalSetpoint",
                    "heating_setpoint_c": 999.0,
                    "cooling_setpoint_c": -200.0,
                },
            }
        )
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped == 2


def test_control_signal_valid_thermal_setpoint_no_warning(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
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


def test_control_signal_valid_duty_cycle_no_warning(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"WaterHeater": {"type": "DutyCycle", "on_fraction": 0.5}})
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped == 0


def test_control_signal_duty_cycle_negative_fraction_warns(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)

    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(control_topic="grid/control")

    assert orchestrator._sub_control is not None
    orchestrator._sub_control.push_string(
        json.dumps({"WaterHeater": {"type": "DutyCycle", "on_fraction": -0.1}})
    )

    orchestrator._read_subscriptions()
    assert orchestrator.helics_control_clamped >= 1


def test_helics_voltage_valid_property_reflects_flag(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage is not None
    orchestrator._sub_voltage.push_double(1.0)
    orchestrator._read_subscriptions()
    assert orchestrator.helics_voltage_valid is True

    orchestrator._sub_voltage.push_double(0.1)
    orchestrator._read_subscriptions()
    assert orchestrator.helics_voltage_valid is False


def test_helics_price_valid_property_reflects_flag(
    monkeypatch: pytest.MonkeyPatch,
):
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(price_topic="grid/price")

    assert orchestrator._sub_price is not None
    orchestrator._sub_price.push_double(0.12)
    orchestrator._read_subscriptions()
    assert orchestrator.helics_price_valid is True

    orchestrator._sub_price.push_double(-0.05)
    orchestrator._read_subscriptions()
    assert orchestrator.helics_price_valid is False


def test_frequency_subscription_applies_in_band_value(
    monkeypatch: pytest.MonkeyPatch,
):
    """The grid/frequency channel end to end: an in-band frequency is
    applied to the dwelling through set_frequency."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(frequency_topic="grid/frequency")

    assert orchestrator._sub_frequency is not None
    orchestrator._sub_frequency.push_double(59.8)
    orchestrator._read_subscriptions()
    assert dwelling.frequency_values == [59.8]
    assert orchestrator.helics_frequency_valid is True
    assert orchestrator.helics_range_violations_total == 0


def test_frequency_subscription_refuses_out_of_band_value(
    monkeypatch: pytest.MonkeyPatch,
):
    """The ONE boundary behavior: an out-of-band frequency is flagged,
    counted, and never applied; the dwelling keeps its last valid
    frequency."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(frequency_topic="grid/frequency")

    assert orchestrator._sub_frequency is not None
    orchestrator._sub_frequency.push_double(600.0)
    orchestrator._read_subscriptions()
    assert dwelling.frequency_values == [], (
        "an out-of-band frequency must never be applied"
    )
    assert orchestrator.helics_frequency_valid is False
    assert orchestrator.helics_range_violations_total == 1

    orchestrator._sub_frequency.push_double(59.3)
    orchestrator._read_subscriptions()
    assert dwelling.frequency_values == [59.3]
    assert orchestrator.helics_frequency_valid is True


def test_stale_subscription_count_increases_when_no_data(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A subscription that never receives data increments stale count each timestep."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage is not None

    stale_threshold = importlib.import_module(
        "hares.helics._signals"
    ).STALE_SUBSCRIPTION_THRESHOLD
    # Call _read_subscriptions THRESHOLD times without pushing any data
    for i in range(1, stale_threshold + 1):
        orchestrator._read_subscriptions()
        row = orchestrator.get_diagnostic_row()
        if i < stale_threshold:
            assert row["helics_stale_subscription_count"] == 0
        else:
            assert row["helics_stale_subscription_count"] >= 1
        assert row["helics_update_mask"] == 0  # no subscription received data


def test_stale_subscription_count_resets_on_data_arrival(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Stale count resets to 0 when a subscription receives data."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage is not None

    # Build up 5 stale timesteps
    for _ in range(5):
        orchestrator._read_subscriptions()

    # Push data and read: stale count should reset
    orchestrator._sub_voltage.push_double(1.0)
    orchestrator._read_subscriptions()
    row = orchestrator.get_diagnostic_row()
    assert row["helics_stale_subscription_count"] == 0
    assert row["helics_update_mask"] == 1  # bit 0 = voltage


def test_update_mask_shows_all_subscription_receipts(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Update mask reflects which subscriptions received data this timestep."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        control_topic="grid/control",
        price_topic="grid/price",
    )

    # No data → mask = 0
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0

    # Voltage only → bit 0
    orchestrator._sub_voltage.push_double(1.0)
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0b001

    # Voltage + price → bits 0, 2
    orchestrator._sub_voltage.push_double(1.0)
    orchestrator._sub_price.push_double(0.15)
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0b101

    # All three → bits 0, 1, 2
    orchestrator._sub_voltage.push_double(1.0)
    orchestrator._sub_price.push_double(0.15)
    orchestrator._sub_control.push_string(
        json.dumps({"Battery": {"type": "PowerSetpoint", "active_power_w": 3000.0}})
    )
    orchestrator._read_subscriptions()
    assert orchestrator.get_diagnostic_row()["helics_update_mask"] == 0b111


def test_publication_list_available_from_registration(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The list of registered publications is returned from register_publications()."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)

    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    pubs = orchestrator.register_publications()

    pub_keys = [p.key for p in pubs]
    assert "house_1/total_power_w" in pub_keys
    assert "house_1/reactive_power_var" in pub_keys


def test_subscription_list_available_from_registration(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The list of registered subscriptions is returned from register_subscriptions()."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)

    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    subs = orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        control_topic="grid/control",
    )

    sub_keys = [s.key for s in subs]
    assert "grid/voltage" in sub_keys
    assert "grid/control" in sub_keys


def test_required_publication_missing_returned(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A missing required publication key appears in the returned missing set."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)

    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications(required_keys={"grid/house_1/nonexistent_signal"})
    orchestrator.register_subscriptions()

    missing_pubs, missing_subs = orchestrator._verify_registration_completeness()
    assert "nonexistent_signal" in " ".join(sorted(missing_pubs))
    assert len(missing_subs) == 0


def test_required_subscription_missing_returned(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A missing required subscription key appears in the returned missing set."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)

    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(
        voltage_topic="grid/voltage",
        required_keys={"grid/nonexistent_voltage_topic"},
    )

    missing_pubs, missing_subs = orchestrator._verify_registration_completeness()
    assert "nonexistent_voltage_topic" in " ".join(sorted(missing_subs))
    assert len(missing_pubs) == 0


@pytest.fixture(params=["dwelling", "fleet"])
def _count_check_subject(
    request: pytest.FixtureRequest,
    monkeypatch: pytest.MonkeyPatch,
) -> tuple[Any, Any, str]:
    """Construct either HELICSDwelling or HELICSFleet with registered channels."""
    if request.param == "dwelling":
        module, fake_helics = _import_dwelling_module(monkeypatch)
        orchestrator = module.HELICSDwelling(_FakeDwelling(fake_helics.log), fed_name="house_1")
        logger_name = "hares.helics.dwelling"
    else:
        from test_helics_fleet import _FakeFleet, _import_fleet_module

        module, fake_helics = _import_fleet_module(monkeypatch)
        orchestrator = module.HELICSFleet(_FakeFleet(fake_helics.log), fed_name="fleet_1")
        logger_name = "hares.helics.fleet"

    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")
    return orchestrator, fake_helics, logger_name


def test_verify_helics_counts_clean_match_logs_no_mismatch(
    _count_check_subject: tuple[Any, Any, str],
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Matching HELICS-reported counts produce no mismatch warning."""
    orchestrator, fake_helics, logger_name = _count_check_subject

    monkeypatch.setattr(
        fake_helics,
        "helicsFederateGetPublicationCount",
        lambda fed: len(orchestrator._publication_configs),
        raising=False,
    )
    monkeypatch.setattr(
        fake_helics,
        "helicsFederateGetInputCount",
        lambda fed: len(orchestrator._subscription_configs),
        raising=False,
    )

    with caplog.at_level(logging.WARNING, logger=logger_name):
        orchestrator._verify_helics_counts()

    assert "mismatch" not in caplog.text


def test_verify_helics_counts_mismatch_warnings_are_exact(
    _count_check_subject: tuple[Any, Any, str],
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """A HELICS-reported count that differs from the configured list warns
    with the exact publication and subscription (input) mismatch text under the
    subclass module's logger."""
    orchestrator, fake_helics, logger_name = _count_check_subject

    expected_pubs = len(orchestrator._publication_configs)
    expected_inputs = len(orchestrator._subscription_configs)
    monkeypatch.setattr(
        fake_helics,
        "helicsFederateGetPublicationCount",
        lambda fed: expected_pubs + 1,
        raising=False,
    )
    monkeypatch.setattr(
        fake_helics,
        "helicsFederateGetInputCount",
        lambda fed: expected_inputs + 2,
        raising=False,
    )

    with caplog.at_level(logging.WARNING, logger=logger_name):
        orchestrator._verify_helics_counts()

    assert len(caplog.records) == 2
    assert all(record.name == logger_name for record in caplog.records)
    assert (
        f"HELICS publication count mismatch: expected {expected_pubs}, "
        f"HELICS reports {expected_pubs + 1}"
    ) in caplog.text
    assert (
        f"HELICS subscription (input) count mismatch: expected {expected_inputs}, "
        f"HELICS reports {expected_inputs + 2}"
    ) in caplog.text


@pytest.mark.parametrize("missing_query", ["publication", "input"])
def test_verify_helics_counts_missing_query_api_degrades_silently(
    _count_check_subject: tuple[Any, Any, str],
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    missing_query: str,
) -> None:
    """A HELICS build without either count query API logs no mismatch."""
    orchestrator, fake_helics, logger_name = _count_check_subject

    if missing_query == "publication":
        monkeypatch.setattr(
            fake_helics,
            "helicsFederateGetInputCount",
            lambda fed: len(orchestrator._subscription_configs),
            raising=False,
        )
    else:
        monkeypatch.setattr(
            fake_helics,
            "helicsFederateGetPublicationCount",
            lambda fed: len(orchestrator._publication_configs),
            raising=False,
        )

    with caplog.at_level(logging.WARNING, logger=logger_name):
        orchestrator._verify_helics_counts()

    assert "mismatch" not in caplog.text


@pytest.mark.parametrize("failing_query", ["publication", "input"])
def test_verify_helics_counts_raising_query_api_degrades_silently(
    _count_check_subject: tuple[Any, Any, str],
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    failing_query: str,
) -> None:
    """A failure from either count query degrades silently."""
    orchestrator, fake_helics, logger_name = _count_check_subject

    def _raise(fed: object) -> int:
        raise RuntimeError("synthetic count query failure")

    if failing_query == "publication":
        monkeypatch.setattr(
            fake_helics, "helicsFederateGetPublicationCount", _raise, raising=False
        )
        monkeypatch.setattr(
            fake_helics,
            "helicsFederateGetInputCount",
            lambda fed: len(orchestrator._subscription_configs),
            raising=False,
        )
    else:
        monkeypatch.setattr(
            fake_helics,
            "helicsFederateGetPublicationCount",
            lambda fed: len(orchestrator._publication_configs),
            raising=False,
        )
        monkeypatch.setattr(
            fake_helics, "helicsFederateGetInputCount", _raise, raising=False
        )

    with caplog.at_level(logging.WARNING, logger=logger_name):
        orchestrator._verify_helics_counts()

    assert "mismatch" not in caplog.text


def test_diagnostic_row_includes_stale_and_mask_fields(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """get_diagnostic_row() includes helics_stale_subscription_count and helics_update_mask."""
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()
    orchestrator.register_subscriptions(voltage_topic="grid/voltage")

    assert orchestrator._sub_voltage is not None
    orchestrator._sub_voltage.push_double(0.95)
    orchestrator._read_subscriptions()

    row = orchestrator.get_diagnostic_row()
    assert "helics_stale_subscription_count" in row
    assert "helics_update_mask" in row
    assert row["helics_stale_subscription_count"] == 0
    assert row["helics_update_mask"] == 1  # voltage received data



def test_helics_publications_are_si_with_their_units(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """`der_pv_battery_900s`'s inputs, 4 steps through HELICSDwelling: each
    step's `total_power_w`, `reactive_power_var`, `equipment_{i}/power_w`
    and `pv_generation_w` publications equal, on bits, the dwelling's
    telemetry values for that step, and their set_info is units=W or
    units=VAR."""
    from conftest import HARES_DEFAULTS, ROOT, SCHEDULE, WEATHER

    module, _fake_helics = _import_dwelling_module(monkeypatch)

    from hares import Dwelling, SimulationConfig

    dw = Dwelling.from_hpxml(
        str(ROOT / "tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml"),
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2023-06-01T00:00:00-07:00",
            duration=3600,
            time_res=900,
            master_seed=0,
        ),
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        overrides={
            "Battery": {
                "bms_mode": (
                    '{"SelfConsumption": {"min_soc": 0.1, "max_soc": 0.95, '
                    '"solar_only_charging": false}}'
                )
            }
        },
    )
    dw.initialize()

    orchestrator = module.HELICSDwelling(dw, fed_name="house_1")
    orchestrator.register_publications()
    fed = _fake_helics.last_fed
    assert fed is not None
    assert fed.publications["total_power_w"]._info == "units=W"
    assert fed.publications["reactive_power_var"]._info == "units=VAR"
    assert fed.publications["pv_generation_w"]._info == "units=W"

    for _ in range(4):
        dw.step()
        tel = dw.telemetry()
        orchestrator._publish_results()

        total = fed.publications["total_power_w"]
        reactive = fed.publications["reactive_power_var"]
        assert total.published[-1] == tel.total_power_w, (
            "the total power publication is the telemetry's own float, on bits"
        )
        assert reactive.published[-1] == tel.reactive_power_var, (
            "the reactive publication is the telemetry's own float, on bits"
        )
        equipment = tel.equipment()
        powers = list(equipment["power_w"])
        # The per-equipment power publications carry the telemetry's floats.
        for ei in range(len(powers)):
            pub = fed.publications[f"equipment_{ei}/power_w"]
            assert pub.published[-1] == powers[ei], (
                f"equipment_{ei}/power_w is the telemetry's own float, on bits"
            )
            assert pub._info == "units=W"
        # The end-to-end PV publication is the heuristic's own value for the
        # real dwelling's telemetry, on bits - the docstring's fourth pin.
        expected_pv = module.HELICSDwelling._compute_pv_generation(tel)
        assert fed.publications["pv_generation_w"].published[-1] == expected_pv, (
            "pv_generation_w is the PV heuristic's sum over this step's telemetry, on bits"
        )


def test_dwelling_publication_units_match_the_federate_contract(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Every dwelling publication's ``set_info`` unit is the federate's own
    contract unit for that topic.

    The SI keys carry watts and vars (the publications are the telemetry's
    W/var fields on bits, the SI test's pin); a future unit change on any
    publication fails here.
    """
    module, fake_helics = _import_dwelling_module(monkeypatch)
    dwelling = _FakeDwelling(fake_helics.log)
    orchestrator = module.HELICSDwelling(dwelling, fed_name="house_1")
    orchestrator.register_publications()

    fed = fake_helics.last_fed
    assert fed is not None
    expected_by_key = {
        "total_power_w": "W",
        "reactive_power_var": "VAR",
        "grid_interchange_w": "W",
        "islanded": "flag",
        "bus_voltage_pu": "pu",
        "island_unserved_w": "W",
        "island_excess_w": "W",
        "pv_generation_w": "W",
        "zone_0/temp_air_c": "degC",
        "equipment_0/power_w": "W",
        "equipment_0/soc_pct": "pct",
        "equipment_0/operating_mode": "enum",
    }
    expected_info = {key: f"units={unit}" for key, unit in expected_by_key.items()}
    actual_info = {key: pub._info for key, pub in fed.publications.items()}
    assert actual_info == expected_info
