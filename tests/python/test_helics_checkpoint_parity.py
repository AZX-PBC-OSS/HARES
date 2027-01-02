"""Checkpoint and restore parity across HELICS federate time barriers."""

from __future__ import annotations

import importlib
import struct
import sys
from types import ModuleType
from typing import Any

import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER, clear_helics_modules

# In-process fakes stand in for the HELICS wheel; a hang here is a logic bug.
pytestmark = [
    pytest.mark.timeout(60, method="thread"),
    pytest.mark.usefixtures("restore_helics_modules"),
]


class _RecordingPublication:
    def __init__(self, key: str) -> None:
        self.key = key
        self.values: list[float | str] = []

    def set_info(self, info: str) -> None:
        pass

    def publish(self, value: float | str) -> None:
        self.values.append(value)


class _FakeSubscription:
    def __init__(self) -> None:
        self.double = 0.0
        self.string = ""
        self.pending_update = False

    def is_updated(self) -> bool:
        updated = self.pending_update
        self.pending_update = False
        return updated


class _FakeFederate:
    def __init__(self, fed_name: str, fedinfo: Any) -> None:
        self.fed_name = fed_name
        self.fedinfo = fedinfo
        self.publications: dict[str, _RecordingPublication] = {}
        self.subscriptions: dict[str, _FakeSubscription] = {}
        self.requested_times: list[float] = []
        self.disconnected = False

    def set_flag_option(self, flag: int, enabled: bool) -> None:
        pass

    def register_publication(self, key: str, data_type: str) -> _RecordingPublication:
        publication = _RecordingPublication(key)
        self.publications[key] = publication
        return publication

    def register_subscription(self, key: str, data_type: str) -> _FakeSubscription:
        subscription = _FakeSubscription()
        self.subscriptions[key] = subscription
        return subscription

    def enter_executing_mode(self) -> None:
        pass

    def request_time(self, requested: float) -> float:
        self.requested_times.append(requested)
        return requested

    def disconnect(self) -> None:
        self.disconnected = True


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
            self.core_init_string = ""
            self.core_name = ""
            self.property: dict[int, float] = {}

    def __init__(self) -> None:
        self.last_fed: _FakeFederate | None = None

    def helicsCreateCore(self, core_type: str, name: str, init_string: str) -> str:
        return name

    def helicsCoreConnect(self, core: str) -> bool:
        return True

    def helicsCreateValueFederate(self, fed_name: str, fedinfo: Any) -> _FakeFederate:
        federate = _FakeFederate(fed_name, fedinfo)
        self.last_fed = federate
        return federate

    def helicsFederateInfoSetCoreName(self, fedinfo: Any, core_name: str) -> None:
        fedinfo.core_name = core_name

    def helicsFederateInfoSetTimeProperty(
        self, fedinfo: Any, property_key: int, value: float
    ) -> None:
        fedinfo.property[property_key] = value


def _import_helics_modules(
    monkeypatch: pytest.MonkeyPatch,
) -> tuple[ModuleType, ModuleType, _FakeHelicsModule]:
    fake_helics = _FakeHelicsModule()
    clear_helics_modules()
    monkeypatch.setitem(sys.modules, "helics", fake_helics)
    dwelling_module = importlib.import_module("hares.helics.dwelling")
    fleet_module = importlib.import_module("hares.helics.fleet")
    return dwelling_module, fleet_module, fake_helics


def _bitwise(value: Any) -> Any:
    """Convert float leaves to IEEE-754 bytes so signed zero and every ULP count."""
    if isinstance(value, float):
        return struct.pack("<d", value)
    if isinstance(value, dict):
        return {key: _bitwise(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return tuple(_bitwise(item) for item in value)
    return value


def _publication_snapshot(federate: _FakeFederate) -> dict[str, Any]:
    return {
        key: _bitwise(publication.values[-1])
        for key, publication in federate.publications.items()
        if publication.values
    }


def _equipment_telemetry(dwelling: Any, name: str) -> dict[str, Any]:
    equipment = next(entry for entry in dwelling.equipment() if entry.name == name)
    return equipment.telemetry()


def _thermal_observable_state(dwelling: Any) -> dict[str, Any]:
    return _bitwise(
        {
            "zones": dwelling.latest_env()["zones"],
            "temperature_c": dwelling.telemetry().zone()["temperature_c"],
        }
    )


def _grid_signal_state(dwelling: Any) -> dict[str, Any]:
    environment = dwelling.latest_env()
    return _bitwise(
        {
            "grid_voltage_pu": environment["grid_voltage_pu"],
            "grid_frequency_hz": environment["grid_frequency_hz"],
            "electricity_price": environment["electricity_price"],
            "export_price": environment["export_price"],
            "ghg_intensity": environment["ghg_intensity"],
        }
    )


def _build_base_dwelling(
    *, start_time: str, duration_s: int, time_res_s: int
) -> Any:
    from conftest import make_dwelling

    return make_dwelling(
        start_time=start_time,
        duration_s=duration_s,
        time_res_s=time_res_s,
    )


def _build_hvac_dwelling(
    equipment_class: type,
    *,
    name: str,
    min_on_time_s: float,
    min_off_time_s: float,
    start_time: str,
    duration_s: int,
    time_res_s: int,
) -> Any:
    from conftest import reports_for

    from hares import (
        DwellingBlueprint,
        ElectricBaseboard,
        EndUse,
        GasBoiler,
        SimulationConfig,
    )

    overrides = {
        name: {
            "setpoint": {
                "min_on_time_s": min_on_time_s,
                "min_off_time_s": min_off_time_s,
            }
        }
    }
    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        overrides=overrides,
        config=SimulationConfig(
            start_time=start_time,
            duration=duration_s,
            time_res=time_res_s,
            master_seed=0,
            metrics=True,
            reports=reports_for(0),
        ),
    )
    blueprint.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING])
    if equipment_class is ElectricBaseboard:
        equipment = equipment_class(
            name,
            autosize=False,
            capacity_w=3000.0,
            eir=1.0,
            zone_id=1,
            heating_setpoint_c=21.0,
        )
    else:
        if equipment_class is GasBoiler:
            equipment = equipment_class(
                name,
                autosize=False,
                capacity_w=20000.0,
                afue=0.9,
                zone_id=1,
                heating_setpoint_c=21.0,
            )
        else:
            equipment = equipment_class(
                name,
                autosize=False,
                capacity_w=20000.0,
                eir=1.0,
                zone_id=1,
                heating_setpoint_c=21.0,
            )
    blueprint.add_equipment(equipment)
    dwelling = blueprint.build()
    dwelling.initialize()
    return dwelling


def _assert_report_parity(continuous: Any, resumed: Any) -> None:
    from test_py_replay import assert_frames_bitwise_equal, assert_metrics_bitwise_equal

    continuous_frames = continuous.reports[0].table()
    resumed_frames = resumed.reports[0].table()
    assert_frames_bitwise_equal(continuous_frames, resumed_frames)
    assert continuous.metrics is not None
    assert resumed.metrics is not None
    assert_metrics_bitwise_equal(continuous.metrics, resumed.metrics)


def _assert_tail_parity(
    continuous_snapshots: dict[int, dict[str, Any]],
    resumed_snapshots: dict[int, dict[str, Any]],
    barrier: int,
) -> None:
    expected = {
        step: snapshot
        for step, snapshot in continuous_snapshots.items()
        if step > barrier
    }
    assert expected, "the uninterrupted run must have steps after the barrier"
    assert set(resumed_snapshots) == set(expected)
    for step, snapshot in expected.items():
        assert resumed_snapshots[step] == snapshot, f"publications differ at step {step}"


_ENVELOPE_HEADER = struct.Struct("<8sHQQ")
_ENVELOPE_MAGIC = b"HARESHD\0"
_ENVELOPE_VERSION = 1


def _unpack_envelope(state: bytes) -> tuple[bytes, bytes]:
    magic, version, model_len, runtime_len = _ENVELOPE_HEADER.unpack_from(state)
    assert magic == _ENVELOPE_MAGIC
    assert version == _ENVELOPE_VERSION
    header_size = _ENVELOPE_HEADER.size
    assert len(state) == header_size + model_len + runtime_len
    model_end = header_size + model_len
    return state[header_size:model_end], state[model_end:]


def _pack_envelope(model: bytes, runtime: bytes, version: int = _ENVELOPE_VERSION) -> bytes:
    return (
        _ENVELOPE_HEADER.pack(_ENVELOPE_MAGIC, version, len(model), len(runtime))
        + model
        + runtime
    )


def _set_subscription_value(
    federate: _FakeFederate, topic: str, value: float
) -> None:
    subscription = federate.subscriptions[topic]
    subscription.double = value
    subscription.pending_update = True


def _signal_value(signals: dict[str, Any], key: str) -> float:
    return struct.unpack("<d", signals[key])[0]


def test_dwelling_checkpoint_resumes_thermal_and_ground_boundary_state(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A dwelling checkpointed mid-transient resumes the thermal and
    ground-coupled slab/foundation state across a HELICS step barrier."""
    dwelling_module, _fleet_module, fake_helics = _import_helics_modules(monkeypatch)
    barrier = 3

    def build() -> Any:
        return _build_base_dwelling(
            start_time="2019-01-01T00:00:00",
            duration_s=1800,
            time_res_s=300,
        )

    continuous_dwelling = build()
    resolved = continuous_dwelling.resolved_model()
    assert any(
        boundary["kind"] == "Slab" and boundary["c_j_k"] > 0.0
        for boundary in resolved["boundaries"]
    ), "the fixture must carry the ground-coupled slab capacitance"

    continuous = dwelling_module.HELICSDwelling(continuous_dwelling, fed_name="house_1")
    continuous.register_publications()
    continuous_fed = fake_helics.last_fed
    assert continuous_fed is not None

    continuous_snapshots: dict[int, dict[str, Any]] = {}
    checkpoint: dict[str, Any] = {}

    def on_continuous_boundary(step_index: int) -> None:
        continuous_snapshots[step_index] = _publication_snapshot(continuous_fed)
        if step_index == barrier:
            checkpoint["state"] = continuous.save_checkpoint()
            checkpoint["observable"] = _thermal_observable_state(continuous_dwelling)

    continuous.run(on_step_boundary=on_continuous_boundary)
    assert "state" in checkpoint, "the barrier boundary must be reached"
    continuous_result = continuous.run_result
    assert continuous_result is not None

    resumed_dwelling = build()
    resumed = dwelling_module.HELICSDwelling(resumed_dwelling, fed_name="house_1")
    resumed.register_publications()
    resumed_fed = fake_helics.last_fed
    assert resumed_fed is not None
    resumed.restore_checkpoint(checkpoint["state"])
    assert _thermal_observable_state(resumed_dwelling) == checkpoint["observable"]

    resumed_snapshots: dict[int, dict[str, Any]] = {}
    resumed.run(
        on_step_boundary=lambda step_index: resumed_snapshots.__setitem__(
            step_index, _publication_snapshot(resumed_fed)
        )
    )
    resumed_result = resumed.run_result
    assert resumed_result is not None

    _assert_tail_parity(continuous_snapshots, resumed_snapshots, barrier)
    assert resumed_fed.requested_times == continuous_fed.requested_times[barrier:]
    _assert_report_parity(continuous_result, resumed_result)


def test_dwelling_checkpoint_preserves_applied_grid_signals(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Grid inputs applied before the barrier and a partial post-barrier
    update govern the resumed tail even when the replacement subscriptions
    receive no duplicate pre-barrier updates."""
    dwelling_module, _fleet_module, fake_helics = _import_helics_modules(monkeypatch)
    barrier = 2
    update_boundary = barrier + 1
    updated_voltage_pu = 1.04

    def build() -> Any:
        return _build_base_dwelling(
            start_time="2019-01-01T00:00:00",
            duration_s=1200,
            time_res_s=300,
        )

    continuous_dwelling = build()
    continuous = dwelling_module.HELICSDwelling(continuous_dwelling, fed_name="house_1")
    continuous.register_publications()
    continuous.register_subscriptions(
        voltage_topic="grid/voltage",
        price_topic="grid/price",
        frequency_topic="grid/frequency",
    )
    continuous_fed = fake_helics.last_fed
    assert continuous_fed is not None
    for topic, value in (
        ("grid/voltage", 0.95),
        ("grid/price", 0.21),
        ("grid/frequency", 59.5),
    ):
        _set_subscription_value(continuous_fed, topic, value)

    continuous_snapshots: dict[int, dict[str, Any]] = {}
    continuous_signals: dict[int, dict[str, Any]] = {}
    checkpoint: dict[str, bytes] = {}

    def on_continuous_boundary(step_index: int) -> None:
        continuous_snapshots[step_index] = _publication_snapshot(continuous_fed)
        continuous_signals[step_index] = _grid_signal_state(continuous_dwelling)
        if step_index == barrier:
            checkpoint["state"] = continuous.save_checkpoint()
        if step_index == update_boundary:
            _set_subscription_value(
                continuous_fed, "grid/voltage", updated_voltage_pu
            )

    continuous.run(on_step_boundary=on_continuous_boundary)
    assert "state" in checkpoint
    continuous_result = continuous.run_result
    assert continuous_result is not None

    resumed_dwelling = build()
    resumed = dwelling_module.HELICSDwelling(resumed_dwelling, fed_name="house_1")
    resumed.register_publications()
    resumed.register_subscriptions(
        voltage_topic="grid/voltage",
        price_topic="grid/price",
        frequency_topic="grid/frequency",
    )
    resumed_fed = fake_helics.last_fed
    assert resumed_fed is not None
    resumed.restore_checkpoint(checkpoint["state"])

    resumed_snapshots: dict[int, dict[str, Any]] = {}
    resumed_signals: dict[int, dict[str, Any]] = {}

    def on_resumed_boundary(step_index: int) -> None:
        resumed_snapshots[step_index] = _publication_snapshot(resumed_fed)
        resumed_signals[step_index] = _grid_signal_state(resumed_dwelling)
        if step_index == update_boundary:
            _set_subscription_value(resumed_fed, "grid/voltage", updated_voltage_pu)

    resumed.run(on_step_boundary=on_resumed_boundary)
    resumed_result = resumed.run_result
    assert resumed_result is not None

    expected_signals = {
        step: signals for step, signals in continuous_signals.items() if step > barrier
    }
    assert expected_signals
    first_post_barrier = expected_signals[min(expected_signals)]
    assert _signal_value(first_post_barrier, "grid_voltage_pu") == 0.95
    assert _signal_value(first_post_barrier, "electricity_price") == 0.21
    assert _signal_value(first_post_barrier, "grid_frequency_hz") == 59.5
    after_partial_update = expected_signals[update_boundary + 1]
    assert _signal_value(after_partial_update, "grid_voltage_pu") == updated_voltage_pu
    assert _signal_value(after_partial_update, "electricity_price") == 0.21
    assert _signal_value(after_partial_update, "grid_frequency_hz") == 59.5
    assert resumed_signals == expected_signals
    _assert_tail_parity(continuous_snapshots, resumed_snapshots, barrier)
    assert resumed_fed.requested_times == continuous_fed.requested_times[barrier:]
    _assert_report_parity(continuous_result, resumed_result)


def test_dwelling_checkpoint_at_final_step_finishes_resumed_run(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Restoring the final step's barrier still finalizes the restored run."""
    dwelling_module, _fleet_module, fake_helics = _import_helics_modules(monkeypatch)

    def build() -> Any:
        return _build_base_dwelling(
            start_time="2019-01-01T00:00:00",
            duration_s=900,
            time_res_s=300,
        )

    continuous_dwelling = build()
    continuous = dwelling_module.HELICSDwelling(continuous_dwelling, fed_name="house_1")
    continuous.register_publications()
    checkpoint: dict[str, bytes] = {}

    def save_at_final_step(step_index: int) -> None:
        if step_index == 3:
            checkpoint["state"] = continuous.save_checkpoint()

    continuous.run(on_step_boundary=save_at_final_step)
    assert "state" in checkpoint
    continuous_result = continuous.run_result
    assert continuous_result is not None

    resumed_dwelling = build()
    resumed = dwelling_module.HELICSDwelling(resumed_dwelling, fed_name="house_1")
    resumed.register_publications()
    resumed_fed = fake_helics.last_fed
    assert resumed_fed is not None
    resumed.restore_checkpoint(checkpoint["state"])

    resumed.run()

    resumed_result = resumed.run_result
    assert resumed_result is not None
    assert resumed_fed.requested_times == [fake_helics.HELICS_TIME_MAXTIME]
    _assert_report_parity(continuous_result, resumed_result)


@pytest.mark.parametrize(
    "corruption",
    [
        "short_header",
        "wrong_magic",
        "stale_version",
        "length_mismatch",
        "corrupt_inner_state",
    ],
)
def test_dwelling_restore_checkpoint_rejects_malformed_envelope_without_mutation(
    monkeypatch: pytest.MonkeyPatch, corruption: str
) -> None:
    """Malformed public checkpoint envelopes are rejected atomically, leaving
    the target's own model and runtime state byte-identical and runnable."""
    from hares._hares import HaresConfigError

    dwelling_module, _fleet_module, fake_helics = _import_helics_modules(monkeypatch)

    def build() -> Any:
        return _build_base_dwelling(
            start_time="2019-01-01T00:00:00",
            duration_s=600,
            time_res_s=300,
        )

    source_dwelling = build()
    source = dwelling_module.HELICSDwelling(source_dwelling, fed_name="house_1")
    source.register_publications()
    checkpoint: dict[str, bytes] = {}

    def save_after_first_step(step_index: int) -> None:
        if step_index == 1:
            checkpoint["state"] = source.save_checkpoint()

    source.run(on_step_boundary=save_after_first_step)
    assert "state" in checkpoint
    source_result = source.run_result
    assert source_result is not None
    valid = checkpoint["state"]

    if corruption == "short_header":
        malformed = valid[: _ENVELOPE_HEADER.size - 1]
        expected_error: type[Exception] = ValueError
        expected_match = "shorter than the 26-byte envelope header"
    elif corruption == "wrong_magic":
        malformed = b"BADMAGIC" + valid[8:]
        expected_error = ValueError
        expected_match = "invalid envelope magic"
    elif corruption == "stale_version":
        magic, _version, model_len, runtime_len = _ENVELOPE_HEADER.unpack_from(valid)
        malformed = _ENVELOPE_HEADER.pack(
            magic, _ENVELOPE_VERSION + 1, model_len, runtime_len
        ) + valid[_ENVELOPE_HEADER.size :]
        expected_error = ValueError
        expected_match = (
            f"unsupported HELICS dwelling checkpoint envelope version "
            f"{_ENVELOPE_VERSION + 1}; expected {_ENVELOPE_VERSION}"
        )
    elif corruption == "length_mismatch":
        malformed = valid + b"\0"
        expected_error = ValueError
        expected_match = "corrupt HELICS dwelling checkpoint envelope"
    else:
        model_state, runtime_state = _unpack_envelope(valid)
        malformed = _pack_envelope(b"!" + model_state[1:], runtime_state)
        expected_error = HaresConfigError
        expected_match = "checkpoint parse failed"

    target_dwelling = build()
    target = dwelling_module.HELICSDwelling(target_dwelling, fed_name="house_1")
    target.register_publications()
    model_before, runtime_before = _unpack_envelope(target.save_checkpoint())

    with pytest.raises(expected_error, match=expected_match):
        target.restore_checkpoint(malformed)

    model_after, runtime_after = _unpack_envelope(target.save_checkpoint())
    assert model_after == model_before
    assert runtime_after == runtime_before

    target.run()
    target_result = target.run_result
    assert target_result is not None
    _assert_report_parity(source_result, target_result)


def test_dwelling_checkpoint_resumes_equipment_timers(monkeypatch: pytest.MonkeyPatch) -> None:
    """An active cooling unit's running timers survive the barrier in the
    checkpoint and its post-barrier trajectory matches the uninterrupted run."""
    dwelling_module, _fleet_module, fake_helics = _import_helics_modules(monkeypatch)
    start_time = "2019-07-15T15:00:00"

    def build() -> Any:
        return _build_base_dwelling(
            start_time=start_time,
            duration_s=3600,
            time_res_s=300,
        )

    continuous_dwelling = build()
    continuous = dwelling_module.HELICSDwelling(continuous_dwelling, fed_name="cooling_1")
    continuous.register_publications()
    continuous_fed = fake_helics.last_fed
    assert continuous_fed is not None

    continuous_snapshots: dict[int, dict[str, Any]] = {}
    captured: dict[str, Any] = {}

    def on_continuous_boundary(step_index: int) -> None:
        continuous_snapshots[step_index] = _publication_snapshot(continuous_fed)
        timers = _equipment_telemetry(continuous_dwelling, "Air Conditioner")
        if "barrier" not in captured:
            if timers["operating_mode"] == 2.0 and timers["time_at_current_speed_s"] > 0.0:
                captured["barrier"] = step_index
                captured["pre_speed_s"] = timers["time_at_current_speed_s"]
                captured["state"] = continuous.save_checkpoint()
        elif step_index == captured["barrier"] + 1:
            captured["post_speed_s"] = timers["time_at_current_speed_s"]
            captured["post_timers"] = _bitwise(timers)

    continuous.run(on_step_boundary=on_continuous_boundary)
    assert "barrier" in captured, "the cooling unit must run long enough to accumulate timers"
    assert "post_timers" in captured
    barrier = captured["barrier"]
    assert captured["pre_speed_s"] > 0.0
    assert captured["post_speed_s"] > captured["pre_speed_s"]
    continuous_result = continuous.run_result
    assert continuous_result is not None

    resumed_dwelling = build()
    resumed = dwelling_module.HELICSDwelling(resumed_dwelling, fed_name="cooling_1")
    resumed.register_publications()
    resumed_fed = fake_helics.last_fed
    assert resumed_fed is not None
    resumed.restore_checkpoint(captured["state"])

    resumed_snapshots: dict[int, dict[str, Any]] = {}

    def on_resumed_boundary(step_index: int) -> None:
        resumed_snapshots[step_index] = _publication_snapshot(resumed_fed)
        if step_index == barrier + 1:
            resumed_timers = _bitwise(
                _equipment_telemetry(resumed_dwelling, "Air Conditioner")
            )
            assert resumed_timers == captured["post_timers"]

    resumed.run(on_step_boundary=on_resumed_boundary)
    resumed_result = resumed.run_result
    assert resumed_result is not None

    _assert_tail_parity(continuous_snapshots, resumed_snapshots, barrier)
    assert resumed_fed.requested_times == continuous_fed.requested_times[barrier:]
    _assert_report_parity(continuous_result, resumed_result)


@pytest.mark.parametrize(
    "equipment_class_name",
    ["ElectricBaseboard", "GasBoiler", "ElectricBoiler"],
    ids=["baseboard", "gas-boiler", "electric-boiler"],
)
def test_dwelling_checkpoint_preserves_mode_start_across_barrier(
    monkeypatch: pytest.MonkeyPatch, equipment_class_name: str
) -> None:
    """A baseboard/boiler checkpointed on a fresh mode start preserves the
    min-on/min-off clock so the paused continuation transitions on the same
    future step as the uninterrupted run."""
    import hares

    dwelling_module, _fleet_module, fake_helics = _import_helics_modules(monkeypatch)
    equipment_class = getattr(hares, equipment_class_name)
    name = "Barrier HVAC"
    min_mode_time_s = 1800.0
    time_res_s = 300
    restart_wait_steps = 7

    def build() -> Any:
        return _build_hvac_dwelling(
            equipment_class,
            name=name,
            min_on_time_s=min_mode_time_s,
            min_off_time_s=min_mode_time_s,
            start_time="2019-01-01T00:00:00",
            duration_s=14400,
            time_res_s=time_res_s,
        )

    high_setpoint = hares.ControlSignal.thermal_setpoint(
        heat_c=25.0, cool_c=35.0, deadband_c=0.5
    )
    low_setpoint = hares.ControlSignal.thermal_setpoint(
        heat_c=5.0, cool_c=35.0, deadband_c=0.5
    )
    continuous_dwelling = build()
    continuous_dwelling.apply_control(name, high_setpoint)
    continuous = dwelling_module.HELICSDwelling(continuous_dwelling, fed_name="hvac_1")
    continuous.register_publications()
    continuous_fed = fake_helics.last_fed
    assert continuous_fed is not None

    continuous_snapshots: dict[int, dict[str, Any]] = {}
    captured: dict[str, Any] = {"phase": "wait_heating", "phase_steps": 0}

    def on_continuous_boundary(step_index: int) -> None:
        continuous_snapshots[step_index] = _publication_snapshot(continuous_fed)
        mode = _equipment_telemetry(continuous_dwelling, name)["operating_mode"]
        phase = captured["phase"]
        if phase == "wait_heating":
            if mode == 1.0:
                continuous_dwelling.apply_control(name, low_setpoint)
                captured["phase"] = "wait_off"
        elif phase == "wait_off":
            if mode == 0.0:
                continuous_dwelling.apply_control(name, high_setpoint)
                captured["phase"] = "wait_reheat"
                captured["phase_steps"] = 0
        elif phase == "wait_reheat":
            captured["phase_steps"] += 1
            if captured["phase_steps"] >= restart_wait_steps:
                continuous_dwelling.apply_control(name, low_setpoint)
                captured["phase"] = "wait_hold"
        elif phase == "wait_hold" and mode == 4.0:
            captured["barrier"] = step_index
            captured["state"] = continuous.save_checkpoint()
            captured["phase"] = "done"

    continuous.run(on_step_boundary=on_continuous_boundary)
    assert "state" in captured, (
        "the mode cycle must reach a held heating call before the horizon ends"
    )
    barrier = captured["barrier"]
    continuous_result = continuous.run_result
    assert continuous_result is not None

    equipment_index = continuous_dwelling.equipment_names().index(name)
    mode_key = f"equipment_{equipment_index}/operating_mode"

    def published_mode(step_index: int) -> float:
        return struct.unpack("<d", continuous_snapshots[step_index][mode_key])[0]

    assert published_mode(barrier) == 4.0, "the barrier lands on a minimum-on hold step"
    assert published_mode(barrier + 1) == 4.0, (
        "the minimum-on hold must keep the heating call alive across the first post-barrier step"
    )
    post_barrier_modes = [
        published_mode(step_index)
        for step_index in sorted(continuous_snapshots)
        if step_index > barrier
    ]
    assert 0.0 in post_barrier_modes, "the heating call must release to deadband after the hold"
    release_step = next(
        step_index
        for step_index in sorted(continuous_snapshots)
        if step_index > barrier and published_mode(step_index) == 0.0
    )

    resumed_dwelling = build()
    resumed = dwelling_module.HELICSDwelling(resumed_dwelling, fed_name="hvac_1")
    resumed.register_publications()
    resumed_fed = fake_helics.last_fed
    assert resumed_fed is not None
    resumed.restore_checkpoint(captured["state"])

    resumed_snapshots: dict[int, dict[str, Any]] = {}
    resumed.run(
        on_step_boundary=lambda step_index: resumed_snapshots.__setitem__(
            step_index, _publication_snapshot(resumed_fed)
        )
    )
    assert struct.unpack("<d", resumed_snapshots[release_step][mode_key])[0] == 0.0
    resumed_result = resumed.run_result
    assert resumed_result is not None

    _assert_tail_parity(continuous_snapshots, resumed_snapshots, barrier)
    assert resumed_fed.requested_times == continuous_fed.requested_times[barrier:]
    _assert_report_parity(continuous_result, resumed_result)


def test_fleet_checkpoint_resumes_trajectory_and_publications(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A fleet snapshot restored into a fresh fleet across a HELICS barrier
    continues at the uninterrupted fleet's absolute time and publishes the same
    per-dwelling and aggregate tail."""
    from hares import SteppableFleet

    _dwelling_module, fleet_module, fake_helics = _import_helics_modules(monkeypatch)
    barrier = 3

    def build() -> Any:
        return SteppableFleet.from_hpxml_batch(
            [HPXML, HPXML],
            WEATHER,
            schedule_paths=SCHEDULE,
            defaults=str(HARES_DEFAULTS),
            start_time="2019-01-01T00:00:00",
            duration=1800,
            dt_seconds=300,
            n_threads=0,
            bldg_ids=[1, 2],
        )

    continuous_fleet = build()
    continuous = fleet_module.HELICSFleet(continuous_fleet, fed_name="fleet_1")
    continuous.register_publications()
    continuous_fed = fake_helics.last_fed
    assert continuous_fed is not None

    continuous_snapshots: dict[int, dict[str, Any]] = {}
    captured: dict[str, Any] = {}

    def on_continuous_boundary(step_index: int) -> None:
        continuous_snapshots[step_index] = _publication_snapshot(continuous_fed)
        if step_index == barrier:
            captured["state"] = continuous.save_checkpoint()

    continuous.run(on_step_boundary=on_continuous_boundary)
    assert "state" in captured
    assert continuous_fleet.current_step() == continuous_fleet.total_steps()
    continuous_requested = list(continuous_fed.requested_times)

    resumed_fleet = build()
    resumed = fleet_module.HELICSFleet(resumed_fleet, fed_name="fleet_1")
    resumed.register_publications()
    resumed_fed = fake_helics.last_fed
    assert resumed_fed is not None
    resumed.restore_checkpoint(captured["state"])
    assert int(resumed_fleet.current_step()) == barrier

    resumed_snapshots: dict[int, dict[str, Any]] = {}
    resumed.run(
        on_step_boundary=lambda step_index: resumed_snapshots.__setitem__(
            step_index, _publication_snapshot(resumed_fed)
        )
    )
    assert resumed_fleet.is_finished()
    assert resumed_fleet.current_step() == resumed_fleet.total_steps()

    _assert_tail_parity(continuous_snapshots, resumed_snapshots, barrier)
    assert resumed_fed.requested_times == continuous_requested[barrier:]


def test_helics_restore_accepts_json_and_binary_model_checkpoints(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The HELICS dwelling keeps the JSON checkpoint default and its restore
    auto-detects a binary model checkpoint packed in the same envelope."""
    dwelling_module, _fleet_module, _fake_helics = _import_helics_modules(monkeypatch)

    def build() -> Any:
        return _build_base_dwelling(
            start_time="2019-01-01T00:00:00",
            duration_s=1200,
            time_res_s=300,
        )

    source_dwelling = build()
    for _ in range(2):
        source_dwelling.step()
    json_state = bytes(source_dwelling.save_checkpoint())
    assert json_state.startswith(b"{")
    binary_state = bytes(source_dwelling.save_checkpoint(format="binary"))
    assert binary_state.startswith(b"HARESDC\0")
    runtime_state = bytes(source_dwelling.save_runtime_state())
    forward = _bitwise(source_dwelling.step())

    for label, model_state in (("json", json_state), ("binary", binary_state)):
        target_dwelling = build()
        target = dwelling_module.HELICSDwelling(target_dwelling, fed_name="house_1")
        target.restore_checkpoint(_pack_envelope(model_state, runtime_state))
        assert _bitwise(target_dwelling.step()) == forward, label
