"""Tests for SteppableFleet zero-copy buffer stepping, observation plans, and voltages."""

from __future__ import annotations

import math
import struct
import sys
import threading
from array import array
from collections.abc import Buffer, Callable
from typing import assert_type

import numpy as np
import pytest
from steppable_fleet_helpers import (
    BASE_HPXML,
    BATCH_VOLTAGES,
    BEOPT_SCHEDULE,
    DENVER_EPW,
    EXAMPLES,
    PACKAGED_DEFAULTS,
    batch_fleet,
    entry_key,
)

from hares import (
    ActionPlan,
    ControlSignal,
    DwellingConfig,
    FleetObservationPlan,
    FleetStepError,
    HealthPolicy,
    ParsedHpxml,
    SimulationConfig,
    SteppableFleet,
)
from hares._hares import HaresSimulationError

_BUFFER_FIELDS = ["total_power_w", "reactive_power_var", "gas_power_w"]
_SETPOINT_PLAN = ActionPlan(
    [("Gas Furnace", "heating_setpoint_c")],
    {"Gas Furnace": "ThermalSetpoint"},
    [(-50.0, 80.0)],
)
_BLANK_ACTION_PLAN = ActionPlan([], {}, [])


def _buffer_config(
    bldg_id: int,
    *,
    duration: int = 300,
    time_res: int = 60,
    start_time: str = "2019-01-01T00:00:00",
    hpxml: str | ParsedHpxml = str(BASE_HPXML),
    defaults: str | None = None,
    overrides: dict[str, object] | None = None,
    health_policy: HealthPolicy | None = None,
) -> DwellingConfig:
    if health_policy is None:
        config = SimulationConfig(
            start_time=start_time, duration=duration, time_res=time_res
        )
    else:
        config = SimulationConfig(
            start_time=start_time,
            duration=duration,
            time_res=time_res,
            health_policy=health_policy,
        )
    return DwellingConfig(
        hpxml=hpxml,
        schedule=str(BEOPT_SCHEDULE),
        weather=str(DENVER_EPW),
        config=config,
        bldg_id=bldg_id,
        defaults=defaults,
        overrides=overrides,
    )


def _mixed_roster_fleet() -> SteppableFleet:
    return SteppableFleet.from_configs(
        [
            _buffer_config(
                1,
                duration=7200,
                time_res=900,
                start_time="2019-07-01T12:00:00",
            ),
            _buffer_config(
                2,
                duration=7200,
                time_res=900,
                start_time="2019-07-01T12:00:00",
                hpxml=str(EXAMPLES / "pv_battery_example.xml"),
                defaults=str(PACKAGED_DEFAULTS),
                overrides={"Battery": {"bms_mode": "Manual"}},
            ),
        ],
        n_threads=0,
    )


def _buffered_pair() -> tuple[SteppableFleet, SteppableFleet]:
    """Two identical two-home fleets on the same span and timestep."""
    configs = [
        _buffer_config(1, duration=600, time_res=60),
        _buffer_config(2, duration=600, time_res=60),
    ]
    return (
        SteppableFleet.from_configs(configs, n_threads=0),
        SteppableFleet.from_configs(
            [
                _buffer_config(1, duration=600, time_res=60),
                _buffer_config(2, duration=600, time_res=60),
            ],
            n_threads=0,
        ),
    )


def _snapshot(buffer: Buffer) -> bytes:
    if isinstance(buffer, np.ndarray):
        return buffer.tobytes()
    return memoryview(buffer).tobytes()


def _rows(buffer: Buffer, n_rows: int, width: int) -> list[list[float]]:
    values = np.asarray(buffer, dtype=np.float64).reshape(n_rows, width)
    return [[float(value) for value in row] for row in values]


def _assert_bits_equal(actual: float, expected: float, label: str) -> None:
    if math.isnan(actual) and math.isnan(expected):
        return
    assert struct.pack("<d", actual) == struct.pack("<d", expected), (
        f"{label}: expected {expected!r}, got {actual!r}"
    )


def _assert_row_bits_equal(
    actual: list[float], expected: list[float], label: str
) -> None:
    assert len(actual) == len(expected), f"{label}: width"
    for slot, (a, b) in enumerate(zip(actual, expected, strict=True)):
        _assert_bits_equal(a, b, f"{label} slot {slot}")


def _misaligned_f64_view(n_items: int) -> memoryview[float]:
    raw = bytearray(1 + 8 * n_items)
    return memoryview(raw)[1 : 1 + 8 * n_items].cast("d")


def _assert_step_refused(
    fleet: SteppableFleet,
    call: Callable[[], object],
    *,
    buffers: tuple[Buffer, ...] = (),
    match: str,
    label: str = "step",
) -> None:
    before = [_snapshot(buffer) for buffer in buffers]
    step_before = fleet.current_step()
    with pytest.raises(ValueError, match=match):
        call()
    assert fleet.current_step() == step_before, f"{label}: the step counter moved"
    assert [_snapshot(buffer) for buffer in buffers] == before, (
        f"{label}: a refused call changed a buffer"
    )


@pytest.mark.parametrize("n_threads", [0, 1, 2, 8])
@pytest.mark.parametrize("buffer_kind", ["numpy", "array"])
def test_step_into_buffers_matches_scalar_stepping_bitwise(
    n_threads: int, buffer_kind: str
) -> None:
    """A buffer step with per-home voltages and action rows produces the same
    results bit for bit as scalar voltage, control and step calls, for every
    thread count and over both NumPy and stdlib array buffers."""
    batch = SteppableFleet.from_configs(
        [
            _buffer_config(1, duration=300, time_res=60),
            _buffer_config(2, duration=300, time_res=60),
        ],
        n_threads=n_threads,
    )
    scalar = SteppableFleet.from_configs(
        [
            _buffer_config(1, duration=300, time_res=60),
            _buffer_config(2, duration=300, time_res=60),
        ],
        n_threads=n_threads,
    )
    plan = batch.observation_plan(_BUFFER_FIELDS)
    first_draws: list[bytes] = []

    for step in range(4):
        voltages = [1.02 - 0.01 * step, 0.98 + 0.01 * step]
        setpoints = [20.0 + step, 19.0 + step]
        for index in range(2):
            scalar.set_grid_voltage(index, voltages[index])
            scalar.apply_control(
                index,
                "Gas Furnace",
                ControlSignal.thermal_setpoint(heat_c=setpoints[index]),
            )
        scalar_entries = scalar.step()

        if buffer_kind == "numpy":
            voltages_buffer: Buffer = np.array(voltages, dtype=np.float64)
            actions_buffer: Buffer = np.array(
                setpoints, dtype=np.float64
            ).reshape(2, 1)
            output_buffer: Buffer = np.zeros(
                (2, len(_BUFFER_FIELDS)), dtype=np.float64
            )
        else:
            voltages_buffer = array("d", voltages)
            actions_buffer = array("d", setpoints)
            output_buffer = array("d", [0.0] * (2 * len(_BUFFER_FIELDS)))

        failures = batch.step_into_buffers(
            [(plan, output_buffer)],
            actions=actions_buffer,
            action_plan=_SETPOINT_PLAN,
            voltages_pu=voltages_buffer,
        )
        assert failures == []
        rows = _rows(output_buffer, 2, len(_BUFFER_FIELDS))
        for index, entry in enumerate(scalar_entries):
            result = entry.get("result")
            assert result is not None
            reactive_power_var = result.get("reactive_power_var")
            assert reactive_power_var is not None
            _assert_row_bits_equal(
                rows[index],
                [
                    result["net_electric_power_w"],
                    reactive_power_var,
                    result["gas_power_w"],
                ],
                f"n_threads={n_threads} kind={buffer_kind} step={step} home={index}",
            )
        first_draws.append(struct.pack("<d", rows[0][0]))

    assert len(set(first_draws)) > 1, "the changing inputs must reach the physics"
    assert batch.current_step() == scalar.current_step() == 4


@pytest.mark.parametrize("buffer_kind", ["numpy", "array"])
def test_set_grid_voltages_matches_scalar_and_accepts_read_only(
    buffer_kind: str,
) -> None:
    fleet, scalar = _buffered_pair()
    voltages = [0.95, 1.05]
    if buffer_kind == "numpy":
        buffer: Buffer = np.array(voltages, dtype=np.float64)
    else:
        buffer = array("d", voltages)
    fleet.set_grid_voltages(buffer)
    for index, voltage in enumerate(voltages):
        scalar.set_grid_voltage(index, voltage)
    assert [entry_key(entry) for entry in fleet.step()] == [
        entry_key(entry) for entry in scalar.step()
    ]

    read_only, scalar = _buffered_pair()
    for index, voltage in enumerate(voltages):
        scalar.set_grid_voltage(index, voltage)
    read_only.set_grid_voltages(
        memoryview(array("d", voltages)).toreadonly()
    )
    assert [entry_key(entry) for entry in read_only.step()] == [
        entry_key(entry) for entry in scalar.step()
    ]


def test_set_grid_voltages_rejects_invalid_buffers_atomically() -> None:
    fleet, reference = _buffered_pair()
    for index in range(2):
        fleet.set_grid_voltage(index, 0.95)
        reference.set_grid_voltage(index, 0.95)

    cases: list[tuple[str, Buffer, str]] = [
        ("float32", np.array([1.0, 1.0], dtype=np.float32), "float64"),
        ("wrong-length", np.array([1.0], dtype=np.float64), "shape"),
        ("wrong-rank", np.array([[1.0, 1.0]], dtype=np.float64), "shape"),
        ("misaligned", _misaligned_f64_view(2), "aligned"),
        ("strided", np.zeros(4, dtype=np.float64)[::2], "C-contiguous"),
        ("late-nan", np.array([1.05, float("nan")], dtype=np.float64), "grid voltage"),
        ("late-out-of-band", np.array([1.05, 1.75], dtype=np.float64), "grid voltage"),
    ]
    for label, buffer, match in cases:
        with pytest.raises(ValueError, match=match):
            fleet.set_grid_voltages(buffer)
        assert [entry_key(entry) for entry in fleet.step()] == [
            entry_key(entry) for entry in reference.step()
        ], f"{label}: a refused vector must not mutate any dwelling's voltage"


def test_observation_plan_mixed_roster_metadata_placeholders_and_rejections() -> None:
    fleet = _mixed_roster_fleet()
    fields = [
        "battery_soc",
        "equipment_power[Battery]",
        "end_use_electric_w[pv]",
        "zone_temp[Indoor]",
        "total_power_w",
        "clock_step",
    ]
    plan = fleet.observation_plan(fields)
    assert isinstance(plan, FleetObservationPlan)
    assert plan.n_dwellings == 2
    assert plan.n_fields == len(fields)
    assert plan.fields == fields
    assert plan.field_units == ["fraction", "W", "W", "C", "W", "count"]

    output = np.zeros((2, len(fields)), dtype=np.float64)
    assert fleet.step_into_buffers([(plan, output)]) == []
    rows = _rows(output, 2, len(fields))
    plain, battery = rows
    assert math.isnan(plain[0]), "the plain home lacks a battery SoC"
    assert plain[1] == 0.0, "an absent battery carries no power flow"
    assert plain[2] == 0.0, "an absent PV end use carries no power"
    assert battery[0] == battery[0] and 0.0 <= battery[0] <= 1.0
    assert math.isfinite(battery[1]) and math.isfinite(battery[2])
    assert all(math.isfinite(row[3]) and math.isfinite(row[4]) for row in rows)
    assert [row[5] for row in rows] == [1.0, 1.0]

    with pytest.raises(ValueError, match="total_power_kwx"):
        fleet.observation_plan(["total_power_kwx"])
    with pytest.raises(ValueError, match=r"zone_temp\[Zone9\]"):
        fleet.observation_plan(["zone_temp[Zone9]"])
    with pytest.raises(ValueError, match="BatteryManagementActor:Battery.soc"):
        fleet.observation_plan(["BatteryManagementActor:Battery.soc"])

    battery_overrides: dict[str, object] = {
        "Battery": {
            "bms_mode": {
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 1.0,
                    "solar_only_charging": False,
                }
            }
        }
    }
    battery_fleet = SteppableFleet.from_configs(
        [
            _buffer_config(
                1,
                duration=7200,
                time_res=900,
                start_time="2019-07-01T12:00:00",
                hpxml=str(EXAMPLES / "pv_battery_example.xml"),
                defaults=str(PACKAGED_DEFAULTS),
                overrides=battery_overrides,
            ),
            _buffer_config(
                2,
                duration=7200,
                time_res=900,
                start_time="2019-07-01T12:00:00",
                hpxml=str(EXAMPLES / "pv_battery_example.xml"),
                defaults=str(PACKAGED_DEFAULTS),
                overrides=battery_overrides,
            ),
        ],
        n_threads=0,
    )
    actor_field = "BatteryManagementActor:Battery.soc"
    actor_plan = battery_fleet.observation_plan([actor_field])
    assert actor_plan.fields == [actor_field]
    assert actor_plan.field_units == [""]
    actor_output = np.zeros((2, 1), dtype=np.float64)
    assert battery_fleet.step_into_buffers([(actor_plan, actor_output)]) == []
    for row in _rows(actor_output, 2, 1):
        assert math.isfinite(row[0]) and 0.0 <= row[0] <= 1.0


def test_step_into_buffers_fills_dual_outputs_and_accepts_empty_shapes() -> None:
    fleet, scalar = _buffered_pair()
    meter = fleet.observation_plan(["total_power_w", "clock_step"])
    diagnostic = fleet.observation_plan(["zone_temp[Indoor]", "gas_power_w"])
    empty = fleet.observation_plan([])
    assert empty.n_fields == 0
    assert empty.fields == []
    assert empty.field_units == []

    meter_buffer = np.zeros((2, 2), dtype=np.float64)
    diagnostic_buffer = array("d", [0.0] * 4)
    empty_buffer = np.zeros((2, 0), dtype=np.float64)
    flat_empty_buffer = array("d")
    failures = fleet.step_into_buffers(
        [
            (meter, meter_buffer),
            (diagnostic, diagnostic_buffer),
            (empty, empty_buffer),
            (empty, flat_empty_buffer),
        ],
        actions=array("d"),
        action_plan=_BLANK_ACTION_PLAN,
    )
    assert failures == []
    assert empty_buffer.size == 0
    assert len(flat_empty_buffer) == 0

    scalar_entries = scalar.step()
    meter_rows = _rows(meter_buffer, 2, 2)
    diagnostic_rows = _rows(diagnostic_buffer, 2, 2)
    for index, entry in enumerate(scalar_entries):
        result = entry.get("result")
        assert result is not None
        _assert_bits_equal(
            meter_rows[index][0],
            result["net_electric_power_w"],
            f"meter home {index}",
        )
        assert meter_rows[index][1] == 1.0
        assert math.isfinite(diagnostic_rows[index][0])
        _assert_bits_equal(
            diagnostic_rows[index][1],
            result["gas_power_w"],
            f"diagnostic home {index}",
        )


def _guard_fleet() -> tuple[SteppableFleet, FleetObservationPlan]:
    fleet = SteppableFleet.from_configs(
        [
            _buffer_config(1, duration=300, time_res=60),
            _buffer_config(2, duration=300, time_res=60),
        ],
        n_threads=0,
    )
    return fleet, fleet.observation_plan(["total_power_w", "clock_step"])


def test_step_into_buffers_rejects_invalid_output_buffers() -> None:
    fleet, plan = _guard_fleet()
    non_native_float64 = (
        np.dtype(">f8") if sys.byteorder == "little" else np.dtype("<f8")
    )
    read_only = np.zeros((2, 2), dtype=np.float64)
    read_only.setflags(write=False)
    strided = np.zeros((2, 4), dtype=np.float64)[:, ::2]
    cases: list[tuple[str, Buffer, str]] = [
        ("read-only", read_only, "writable"),
        ("float32", np.zeros((2, 2), dtype=np.float32), "float64"),
        ("int64", np.zeros((2, 2), dtype=np.int64), "float64"),
        ("non-native", np.zeros((2, 2), dtype=non_native_float64), "float64"),
        ("rank-3", np.zeros((2, 1, 2), dtype=np.float64), "shape"),
        ("wrong-2d-shape", np.zeros((1, 4), dtype=np.float64), "shape"),
        ("wrong-flat-count", np.zeros(3, dtype=np.float64), "shape"),
        ("misaligned", _misaligned_f64_view(4), "aligned"),
        ("fortran", np.asfortranarray(np.zeros((2, 2), dtype=np.float64)), "C-contiguous"),
        ("strided", strided, "C-contiguous"),
    ]
    for label, buffer, match in cases:
        _assert_step_refused(
            fleet,
            lambda buffer=buffer: fleet.step_into_buffers([(plan, buffer)]),
            buffers=(buffer,),
            match=match,
            label=label,
        )
    assert fleet.current_step() == 0


def test_step_into_buffers_rejects_overlapping_buffers() -> None:
    fleet, plan = _guard_fleet()
    single_plan = fleet.observation_plan(["total_power_w"])

    shared = np.zeros((2, 2), dtype=np.float64)
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers([(plan, shared), (plan, shared)]),
        buffers=(shared,),
        match="must not overlap",
    )

    backing = np.zeros(5, dtype=np.float64)
    first_slice = backing[:4]
    second_slice = backing[1:5]
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(plan, first_slice), (plan, second_slice)]
        ),
        buffers=(backing,),
        match="must not overlap",
    )

    shared_single = np.zeros(2, dtype=np.float64)
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(single_plan, shared_single)],
            actions=memoryview(shared_single),
            action_plan=_SETPOINT_PLAN,
        ),
        buffers=(shared_single,),
        match="must not overlap",
    )

    shared_voltage = np.array([1.0, 1.0], dtype=np.float64)
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(single_plan, shared_voltage)],
            voltages_pu=memoryview(shared_voltage),
        ),
        buffers=(shared_voltage,),
        match="must not overlap",
    )

    partial_backing = np.zeros(3, dtype=np.float64)
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(single_plan, partial_backing[:2])],
            actions=memoryview(partial_backing)[1:3],
            action_plan=_SETPOINT_PLAN,
        ),
        buffers=(partial_backing,),
        match="must not overlap",
    )

    output = np.zeros(2, dtype=np.float64)
    shared_inputs = np.array([1.0, 1.0], dtype=np.float64)
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(single_plan, output)],
            actions=shared_inputs,
            action_plan=_SETPOINT_PLAN,
            voltages_pu=shared_inputs,
        ),
        buffers=(shared_inputs, output),
        match="must not overlap",
    )


def test_step_into_buffers_accepts_disjoint_views_of_one_allocation() -> None:
    """The alias guard compares each view's byte range, not its base owner."""
    fleet, plan = _guard_fleet()
    backing = np.zeros(8, dtype=np.float64)
    first = backing[:4]
    second = backing[4:]

    assert fleet.step_into_buffers([(plan, first), (plan, second)]) == []

    assert np.isfinite(backing).all()
    assert np.array_equal(first, second), "both outputs observe the same step"


def test_step_into_buffers_validates_input_pairing_and_buffer_shapes() -> None:
    fleet, plan = _guard_fleet()
    single_plan = fleet.observation_plan(["total_power_w"])
    output = np.zeros(2, dtype=np.float64)
    actions = np.array([21.0, 21.0], dtype=np.float64)

    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(single_plan, output)], actions=actions
        ),
        buffers=(output,),
        match="action_plan",
    )
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(single_plan, output)], action_plan=_SETPOINT_PLAN
        ),
        buffers=(output,),
        match="action_plan",
    )

    voltage_cases: list[tuple[str, Buffer, str]] = [
        ("length", np.zeros(3, dtype=np.float64), "shape"),
        ("rank-2", np.zeros((1, 2), dtype=np.float64), "shape"),
        ("float32", np.zeros(2, dtype=np.float32), "float64"),
        ("misaligned", _misaligned_f64_view(2), "aligned"),
        ("strided", np.zeros(4, dtype=np.float64)[::2], "C-contiguous"),
    ]
    for label, buffer, match in voltage_cases:
        _assert_step_refused(
            fleet,
            lambda buffer=buffer: fleet.step_into_buffers(
                [(single_plan, output)], voltages_pu=buffer
            ),
            buffers=(output,),
            match=match,
            label=label,
        )

    action_cases: list[tuple[str, Buffer, str]] = [
        ("length", np.zeros(3, dtype=np.float64), "shape"),
        ("wrong-2d-shape", np.zeros((1, 2), dtype=np.float64), "shape"),
        ("float32", np.zeros((2, 1), dtype=np.float32), "float64"),
        ("misaligned", _misaligned_f64_view(2), "aligned"),
        ("strided", np.zeros((2, 2), dtype=np.float64)[:, ::2], "C-contiguous"),
    ]
    for label, buffer, match in action_cases:
        _assert_step_refused(
            fleet,
            lambda buffer=buffer: fleet.step_into_buffers(
                [(single_plan, output)],
                actions=buffer,
                action_plan=_SETPOINT_PLAN,
            ),
            buffers=(output,),
            match=match,
            label=label,
        )
    assert fleet.current_step() == 0

    read_only_actions = memoryview(array("d", [21.0, 21.0])).toreadonly()
    read_only_voltages = memoryview(array("d", [1.0, 1.0])).toreadonly()
    assert (
        fleet.step_into_buffers(
            [(single_plan, output)],
            actions=read_only_actions,
            action_plan=_SETPOINT_PLAN,
            voltages_pu=read_only_voltages,
        )
        == []
    )
    assert all(math.isfinite(value) for value in output.tolist())


def test_step_into_buffers_accepts_explicit_native_float64() -> None:
    """An explicit native-endian marker is as valid as the bare ``d`` format."""
    fleet, plan = _guard_fleet()
    single_plan = fleet.observation_plan(["total_power_w"])
    native_dtype = np.dtype("<f8" if sys.byteorder == "little" else ">f8")
    output = np.zeros(2, dtype=native_dtype)
    actions = np.array([21.0, 21.0], dtype=native_dtype)
    voltages = np.array([1.0, 1.0], dtype=native_dtype)

    assert (
        fleet.step_into_buffers(
            [(single_plan, output)],
            actions=actions,
            action_plan=_SETPOINT_PLAN,
            voltages_pu=voltages,
        )
        == []
    )
    assert np.isfinite(output).all()


def test_step_into_buffers_late_invalid_inputs_leave_fleet_and_outputs_unchanged() -> None:
    fleet, reference = _buffered_pair()
    plan = fleet.observation_plan(["total_power_w", "clock_step"])
    fleet.set_grid_voltages(np.array([0.95, 0.95], dtype=np.float64))
    reference.set_grid_voltages(np.array([0.95, 0.95], dtype=np.float64))

    output = np.full((2, 2), 7.0, dtype=np.float64)
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(plan, output)],
            voltages_pu=np.array([1.05, float("nan")], dtype=np.float64),
        ),
        buffers=(output,),
        match="grid voltage",
    )

    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(plan, output)],
            actions=np.array([21.0, float("nan")], dtype=np.float64),
            action_plan=_SETPOINT_PLAN,
        ),
        buffers=(output,),
        match="not finite",
    )

    fleet_output = np.zeros((2, 2), dtype=np.float64)
    reference_output = np.zeros((2, 2), dtype=np.float64)
    assert fleet.step_into_buffers([(plan, fleet_output)]) == []
    reference_plan = reference.observation_plan(["total_power_w", "clock_step"])
    assert reference.step_into_buffers([(reference_plan, reference_output)]) == []
    assert _snapshot(fleet_output) == _snapshot(reference_output)
    assert fleet.current_step() == reference.current_step() == 1


def test_step_into_buffers_refuses_clamped_action_policy_atomically() -> None:
    fleet = SteppableFleet.from_configs(
        [
            _buffer_config(1, duration=300, time_res=60),
            _buffer_config(
                2,
                duration=300,
                time_res=60,
                health_policy=HealthPolicy(max_clamped_actions=1),
            ),
        ],
        n_threads=0,
    )
    plan = fleet.observation_plan(["total_power_w"])
    output = np.full((2, 1), 0.25, dtype=np.float64)
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(plan, output)],
            actions=np.array([21.0, 21.0], dtype=np.float64),
            action_plan=_SETPOINT_PLAN,
        ),
        buffers=(output,),
        match="max_clamped_actions",
    )
    assert fleet.step_into_buffers([(plan, output)]) == []
    assert np.isfinite(output).all()


def test_step_into_buffers_rejects_a_plan_from_another_fleet() -> None:
    first, second = _buffered_pair()
    plan = first.observation_plan(["total_power_w"])
    output = np.full((2, 1), 3.5, dtype=np.float64)
    with pytest.raises(ValueError, match="belongs to fleet"):
        second.step_into_buffers([(plan, output)])
    assert second.current_step() == 0
    assert np.array_equal(output, np.full((2, 1), 3.5, dtype=np.float64))


def test_step_into_buffers_rejects_a_finished_fleet() -> None:
    fleet = SteppableFleet.from_configs(
        [
            _buffer_config(1, duration=60, time_res=60),
            _buffer_config(2, duration=60, time_res=60),
        ],
        n_threads=0,
    )
    plan = fleet.observation_plan(["total_power_w"])
    output = np.zeros((2, 1), dtype=np.float64)
    assert fleet.step_into_buffers([(plan, output)]) == []
    output.fill(9.0)
    before = output.copy()
    with pytest.raises(HaresSimulationError, match="finished"):
        fleet.step_into_buffers([(plan, output)])
    assert fleet.current_step() == 1
    assert np.array_equal(output, before)


def test_step_into_buffers_isolates_a_failed_home() -> None:
    fleet = SteppableFleet.from_configs(
        [
            _buffer_config(1, duration=600, time_res=60),
            _buffer_config(
                2,
                duration=600,
                time_res=60,
                health_policy=HealthPolicy(max_rejected_control_signals=0),
            ),
        ],
        n_threads=0,
    )
    plan = fleet.observation_plan(["total_power_w", "clock_step"])
    fleet.apply_control(
        1,
        "Electric Resistance Water Heater",
        ControlSignal.thermal_setpoint(cool_c=25.0),
    )
    output = np.full((2, 2), 0.5, dtype=np.float64)
    failures = fleet.step_into_buffers([(plan, output)])
    assert len(failures) == 1, failures
    assert_type(failures[0], FleetStepError)
    failure = failures[0]
    assert isinstance(failure, dict)
    assert set(failure) == {
        "dwelling_index",
        "bldg_id",
        "error",
        "skipped",
        "observation_index",
    }
    assert failure["dwelling_index"] == 1
    assert failure["bldg_id"] == 2
    assert isinstance(failure["error"], str)
    assert "RejectedControlSignal" in failure["error"]
    assert failure["skipped"] is False
    assert failure["observation_index"] is None

    rows = _rows(output, 2, 2)
    assert math.isfinite(rows[0][0]) and rows[0][1] == 1.0
    assert math.isnan(rows[1][0]) and math.isnan(rows[1][1]), (
        "the failed home's row is NaN, never the previous or sentinel value"
    )
    assert fleet.current_step() == 1

    output.fill(0.5)
    repeated = fleet.step_into_buffers([(plan, output)])
    assert len(repeated) == 1, repeated
    assert repeated[0]["dwelling_index"] == 1
    rows = _rows(output, 2, 2)
    assert math.isfinite(rows[0][0])
    assert math.isnan(rows[1][0]) and math.isnan(rows[1][1])


def test_step_into_buffers_healthy_step_returns_an_empty_list() -> None:
    fleet, _ = _buffered_pair()
    plan = fleet.observation_plan(_BUFFER_FIELDS)
    output = np.zeros((2, len(_BUFFER_FIELDS)), dtype=np.float64)
    result = fleet.step_into_buffers([(plan, output)])
    assert result == []
    assert isinstance(result, list)


def test_concurrent_step_into_buffers_preserves_step_ownership() -> None:
    fields = ["clock_step", "total_power_w"]
    reference = SteppableFleet.from_configs(
        [
            _buffer_config(1, duration=600, time_res=60),
            _buffer_config(2, duration=600, time_res=60),
        ],
        n_threads=0,
    )
    reference_plan = reference.observation_plan(fields)
    expected: dict[int, bytes] = {}
    while not reference.is_finished():
        output = np.zeros((2, len(fields)), dtype=np.float64)
        assert reference.step_into_buffers([(reference_plan, output)]) == []
        rows = _rows(output, 2, len(fields))
        assert rows[0][0] == rows[1][0]
        expected[int(rows[0][0])] = _snapshot(output)
    assert len(expected) == reference.total_steps()

    shared = SteppableFleet.from_configs(
        [
            _buffer_config(1, duration=600, time_res=60),
            _buffer_config(2, duration=600, time_res=60),
        ],
        n_threads=2,
    )
    plan = shared.observation_plan(fields)
    collected: dict[int, bytes] = {}
    failures: list[BaseException] = []
    collected_lock = threading.Lock()

    def worker() -> None:
        output = np.zeros((2, len(fields)), dtype=np.float64)
        try:
            while True:
                try:
                    errors = shared.step_into_buffers([(plan, output)])
                except HaresSimulationError:
                    return
                assert errors == []
                rows = _rows(output, 2, len(fields))
                assert rows[0][0] == rows[1][0]
                step = int(rows[0][0])
                snapshot = _snapshot(output)
                with collected_lock:
                    assert step not in collected, f"step {step} returned twice"
                    collected[step] = snapshot
        except BaseException as exc:  # noqa: BLE001  # thread worker records any failure for the main thread
            failures.append(exc)

    threads = [
        threading.Thread(target=worker, name=f"buffer-stepper-{index}", daemon=True)
        for index in range(4)
    ]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(timeout=60)
    assert not any(thread.is_alive() for thread in threads), "no thread deadlocked"
    assert failures == [], f"worker failures: {failures!r}"
    assert set(collected) == set(expected)
    for step, snapshot in collected.items():
        assert snapshot == expected[step], (
            f"step {step} does not match the serialized fleet's step"
        )
    assert shared.current_step() == shared.total_steps()


# ---------------------------------------------------------------------------
# Assembled batch buffer workflow
# ---------------------------------------------------------------------------

_ASSEMBLED_METER_FIELDS = [
    "total_power_w",
    "reactive_power_var",
    "gas_power_w",
    "clock_step",
]
_ASSEMBLED_DIAGNOSTIC_FIELDS = [
    "battery_soc",
    "equipment_power[Battery]",
    "end_use_electric_w[pv]",
    "zone_temp[Indoor]",
    "equipment_power[Gas Furnace]",
]


def _assembled_mixedbatch_fleet(*, enable_zip_voltage: bool) -> SteppableFleet:
    overrides: list[dict[str, object] | None] = [
        None,
        {"Battery": {"bms_mode": "Manual"}},
    ]
    return SteppableFleet.from_hpxml_batch(
        [str(BASE_HPXML), str(EXAMPLES / "pv_battery_example.xml")],
        str(DENVER_EPW),
        schedule_paths=str(BEOPT_SCHEDULE),
        start_time="2019-07-01T12:00:00",
        duration=3600,
        dt_seconds=900,
        defaults=str(PACKAGED_DEFAULTS),
        overrides=overrides,
        enable_zip_voltage=enable_zip_voltage,
        n_threads=2,
    )


@pytest.mark.parametrize("enable_zip_voltage", [True, False])
def test_assembled_batch_buffer_pipeline_round_trips_snapshot_with_plan(
    enable_zip_voltage: bool,
) -> None:
    """The complete public batch workflow over a mixed roster: HPXML batch
    construction, dual meter and diagnostic observation plans, an ActionPlan,
    per-home voltage setting, buffer stepping, and a HARESFS snapshot whose
    restore keeps the existing plans valid and reproduces the buffer outputs
    bitwise."""
    fleet = _assembled_mixedbatch_fleet(enable_zip_voltage=enable_zip_voltage)
    assert fleet.build_errors == []
    meter = fleet.observation_plan(_ASSEMBLED_METER_FIELDS)
    diagnostic = fleet.observation_plan(_ASSEMBLED_DIAGNOSTIC_FIELDS)
    assert meter.n_dwellings == diagnostic.n_dwellings == len(fleet) == 2
    assert meter.fields == _ASSEMBLED_METER_FIELDS
    assert diagnostic.fields == _ASSEMBLED_DIAGNOSTIC_FIELDS
    assert meter.field_units == ["W", "var", "W", "count"]

    actions = np.array([[21.0], [20.0]], dtype=np.float64)
    voltages = np.array([0.97, 1.03], dtype=np.float64)
    meter_out = np.zeros((2, meter.n_fields), dtype=np.float64)
    diagnostic_out = np.zeros((2, diagnostic.n_fields), dtype=np.float64)

    def step_once() -> None:
        fleet.set_grid_voltages(voltages)
        failures = fleet.step_into_buffers(
            [(meter, meter_out), (diagnostic, diagnostic_out)],
            actions=actions,
            action_plan=_SETPOINT_PLAN,
        )
        assert failures == []

    step_once()
    meter_rows = _rows(meter_out, 2, meter.n_fields)
    diagnostic_rows = _rows(diagnostic_out, 2, diagnostic.n_fields)
    assert [row[3] for row in meter_rows] == [1.0, 1.0]
    assert all(math.isfinite(value) for row in meter_rows for value in row[:3])
    plain, battery_home = diagnostic_rows
    assert math.isnan(plain[0]), "the plain home lacks a battery SoC"
    assert plain[1] == 0.0, "an absent battery carries no power flow"
    assert plain[2] == 0.0, "an absent PV end use carries no power"
    assert 0.0 <= battery_home[0] <= 1.0
    assert all(math.isfinite(value) for value in (*plain[3:], *battery_home[1:]))

    state = fleet.snapshot_state()
    assert state.startswith(b"HARESFS\0")
    forward: list[tuple[bytes, bytes]] = []
    for _ in range(2):
        step_once()
        forward.append((_snapshot(meter_out), _snapshot(diagnostic_out)))
    assert fleet.current_step() == 3

    fleet.restore_state(state)
    assert fleet.current_step() == 1
    # Poison the output slots so the replay proves the existing plans write
    # every value rather than leaving the captured step's stale bytes.
    meter_out.fill(123.0)
    diagnostic_out.fill(-45.0)
    replayed: list[tuple[bytes, bytes]] = []
    for _ in range(2):
        step_once()
        replayed.append((_snapshot(meter_out), _snapshot(diagnostic_out)))
    assert fleet.current_step() == 3
    assert replayed == forward


def test_batch_buffer_step_observation_follows_zip_voltage_toggle() -> None:
    """The CVR versus constant-power toggle reaches the buffer outputs: with
    voltage dependence enabled the meter buffer's active power rises and its
    reactive power moves across the voltage sweep; disabled, both stay
    constant."""
    readings: dict[bool, list[tuple[float, float]]] = {}
    for enable_zip_voltage in (True, False):
        fleet = batch_fleet(enable_zip_voltage=enable_zip_voltage)
        plan = fleet.observation_plan(["total_power_w", "reactive_power_var"])
        state = fleet.snapshot_state()
        sweep: list[tuple[float, float]] = []
        for voltage in BATCH_VOLTAGES:
            fleet.restore_state(state)
            fleet.set_grid_voltages(np.array([voltage], dtype=np.float64))
            output = np.zeros((1, plan.n_fields), dtype=np.float64)
            failures = fleet.step_into_buffers([(plan, output)])
            assert failures == []
            sweep.append((float(output[0, 0]), float(output[0, 1])))
        readings[enable_zip_voltage] = sweep

    cvr = readings[True]
    flat = readings[False]
    active = [reading[0] for reading in cvr]
    reactive = [reading[1] for reading in cvr]
    assert active[0] < active[1] < active[2], f"active CVR response: {active}"
    assert len(set(reactive)) == 3, f"reactive CVR response: {reactive}"
    assert len({reading[0] for reading in flat}) == 1, f"constant active power: {flat}"
    assert len({reading[1] for reading in flat}) == 1, f"constant reactive power: {flat}"
    assert flat != cvr, "the toggle changed the buffer-observed voltage response"


def test_batch_buffer_step_reactive_setpoint_release_and_fail_closed() -> None:
    """SteppableFleet.step_into_buffers wires ActionPlan ReactiveSetpoint +
    release end to end: 0.0 commands an external var override, 1.0 emits
    ReactiveModeRelease returning to autonomous Volt-VAR, and invalid release
    codes or layouts fail closed atomically."""
    with pytest.raises(ValueError, match="release"):
        ActionPlan(
            [("Gas Furnace", "heating_setpoint_c"), ("Gas Furnace", "release")],
            {"Gas Furnace": "ThermalSetpoint"},
            [(-50.0, 80.0), (0.0, 1.0)],
        )

    der_hpxml = str(
        EXAMPLES.parents[1]
        / "tests"
        / "fixtures"
        / "hpxml"
        / "ochre_samples"
        / "base-pv-battery.xml"
    )
    profile = {
        "category": "II",
        "volt_var": {"open_loop_response_time_s": 0.0},
        "volt_watt": {"open_loop_response_time_s": 0.0},
    }
    overrides: dict[str, object] = {
        "Battery": {
            "bms_mode": '"Manual"',
            "inverter_capacity_va": 7000.0,
            "der_1547": profile,
        },
    }
    fleet = SteppableFleet.from_configs(
        [
            _buffer_config(
                101,
                start_time="2019-06-01T12:00:00",
                duration=3600,
                time_res=900,
                hpxml=der_hpxml,
                overrides=overrides,
            ),
            _buffer_config(
                102,
                start_time="2019-06-01T12:00:00",
                duration=3600,
                time_res=900,
                hpxml=der_hpxml,
                overrides=overrides,
            ),
        ],
        n_threads=1,
    )
    action_plan = ActionPlan(
        [("Battery", "var"), ("Battery", "release")],
        {"Battery": "ReactiveSetpoint"},
        [(-5000.0, 5000.0), (0.0, 1.0)],
    )
    obs_plan = fleet.observation_plan(["reactive_power_var"])
    out = np.zeros((2, obs_plan.n_fields), dtype=np.float64)
    voltages = np.array([1.08, 1.08], dtype=np.float64)

    # Step 1: release = 0.0 commands -1500 var on home 0 and +1000 var on home 1.
    # Identical twins at identical voltage differ only by their Battery Q command.
    failures = fleet.step_into_buffers(
        [(obs_plan, out)],
        voltages_pu=voltages,
        actions=np.array([[-1500.0, 0.0], [1000.0, 0.0]], dtype=np.float64),
        action_plan=action_plan,
    )
    assert failures == []
    assert fleet.current_step() == 1
    assert float(out[0, 0]) == fleet.telemetry(0).reactive_power_var
    assert float(out[1, 0]) == fleet.telemetry(1).reactive_power_var
    assert math.isclose(
        float(out[1, 0]) - float(out[0, 0]),
        1000.0 - (-1500.0),
        abs_tol=1e-6,
    )

    # Non-{0, 1} release fails closed without advancing the fleet or touching out.
    out_before = out.copy()
    for bad_release in (0.5, 2.0, -1.0, float("nan")):
        with pytest.raises(ValueError):
            fleet.step_into_buffers(
                [(obs_plan, out)],
                voltages_pu=voltages,
                actions=np.array([[0.0, 0.0], [0.0, bad_release]], dtype=np.float64),
                action_plan=action_plan,
            )
        assert fleet.current_step() == 1
        assert np.array_equal(out, out_before)

    # Step 2: release = 1.0 on home 0 returns Battery to autonomous Cat B Volt-VAR
    # (+0.44 * 7000 = +3080 var at V = 1.08 pu), while home 1 holds +1000 var.
    failures = fleet.step_into_buffers(
        [(obs_plan, out)],
        voltages_pu=voltages,
        actions=np.array([[0.0, 1.0], [1000.0, 0.0]], dtype=np.float64),
        action_plan=action_plan,
    )
    assert failures == []
    assert fleet.current_step() == 2
    assert float(out[0, 0]) == fleet.telemetry(0).reactive_power_var
    assert float(out[1, 0]) == fleet.telemetry(1).reactive_power_var
    assert math.isclose(
        float(out[0, 0]) - float(out[1, 0]),
        0.44 * 7000.0 - 1000.0,
        abs_tol=1e-6,
    )


_ALL_NORTH_HPXML = BASE_HPXML.parents[1] / "base-all-north.xml"
_FIVE_COLUMN_LAYOUT = [
    ("@plug_loads", "multiplier"),
    ("@appliances", "multiplier"),
    ("@water_heaters", "multiplier"),
    ("@occupancy", "occupancy_multiplier"),
    ("@natural_ventilation", "open_fraction"),
]
_FIVE_COLUMN_PLAN = ActionPlan(
    _FIVE_COLUMN_LAYOUT,
    {
        "@plug_loads": "UsageMultiplier",
        "@appliances": "UsageMultiplier",
        "@water_heaters": "UsageMultiplier",
        "@occupancy": "OccupancyMultiplier",
        "@natural_ventilation": "NaturalVentilationOpenFraction",
    },
    [(0.0, 10.0), (0.0, 10.0), (0.0, 10.0), (0.0, 10.0), (-1.0, 1.0)],
)


def test_step_into_buffers_five_column_matrix_scales_loads_occupancy_and_windows() -> None:
    config = DwellingConfig(
        hpxml=str(_ALL_NORTH_HPXML),
        schedule=None,
        weather=str(DENVER_EPW),
        defaults=str(PACKAGED_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=600,
            time_res=60,
            master_seed=0,
            schedule_diversity="off",
        ),
        overrides={
            "natural_ventilation": {
                "mode": "forced_open",
                "open_fraction": 0.5,
                "close_on_hvac": False,
            }
        },
    )
    fleet = SteppableFleet.from_configs([config, config], n_threads=0)
    assert fleet.build_errors == []
    fields = [
        "end_use_electric_w[plug_loads]",
        "end_use_electric_w[other]",
        "occupants_present",
        "heat_flow[natural_ventilation]",
    ]
    plan = fleet.observation_plan(fields)
    out = np.zeros((2, len(fields)), dtype=np.float64)
    actions = np.array(
        [
            [2.0, 2.0, 2.0, 2.0, 1.0],
            [1.0, 1.0, 1.0, 1.0, 0.0],
        ],
        dtype=np.float64,
    )
    failures = fleet.step_into_buffers(
        [(plan, out)], actions=actions, action_plan=_FIVE_COLUMN_PLAN
    )
    assert failures == []
    rows = np.asarray(out, dtype=np.float64)
    plug_loads = fields.index("end_use_electric_w[plug_loads]")
    appliance_loads = fields.index("end_use_electric_w[other]")
    occupants = fields.index("occupants_present")
    windows = fields.index("heat_flow[natural_ventilation]")
    assert rows[1, plug_loads] > 0.0
    assert rows[0, plug_loads] == rows[1, plug_loads] * 2.0
    assert rows[1, appliance_loads] > 0.0
    assert rows[0, appliance_loads] == rows[1, appliance_loads] * 2.0
    assert rows[1, occupants] > 0.0
    assert rows[0, occupants] == rows[1, occupants] * 2.0
    assert rows[1, windows] == 0.0
    assert abs(rows[0, windows]) > 0.0


def test_step_into_buffers_runtime_multipliers_survive_snapshot_restore() -> None:
    fleet = SteppableFleet.from_configs(
        [
            _buffer_config(1, duration=600, time_res=60),
            _buffer_config(2, duration=600, time_res=60),
        ],
        n_threads=0,
    )
    fields = ["total_power_w", "occupants_present", "gas_power_w"]
    plan = fleet.observation_plan(fields)
    out = np.zeros((2, len(fields)), dtype=np.float64)
    actions = np.array(
        [
            [1.25, 0.8, 1.1, 1.5, 0.4],
            [0.95, 1.2, 0.9, 0.8, -1.0],
        ],
        dtype=np.float64,
    )

    assert fleet.step_into_buffers(
        [(plan, out)], actions=actions, action_plan=_FIVE_COLUMN_PLAN
    ) == []
    state = fleet.snapshot_state()
    assert state.startswith(b"HARESFS\0")
    forward = [_snapshot(out)]
    for _ in range(2):
        assert fleet.step_into_buffers([(plan, out)]) == []
        forward.append(_snapshot(out))
    assert fleet.current_step() == 3

    fleet.restore_state(state)
    assert fleet.current_step() == 1
    out.fill(123.0)
    replay = []
    for _ in range(2):
        assert fleet.step_into_buffers([(plan, out)]) == []
        replay.append(_snapshot(out))
    assert fleet.current_step() == 3
    assert replay == forward[1:]


def test_step_into_buffers_rejects_invalid_natural_ventilation_negative_atomically() -> None:
    fleet = SteppableFleet.from_configs(
        [_buffer_config(1, duration=300, time_res=60)], n_threads=0
    )
    observation_plan = fleet.observation_plan(["total_power_w"])
    action_plan = ActionPlan(
        [("@natural_ventilation", "open_fraction")],
        {"@natural_ventilation": "NaturalVentilationOpenFraction"},
        [(-1.0, 1.0)],
    )
    output = np.full((1, 1), 7.0, dtype=np.float64)
    _assert_step_refused(
        fleet,
        lambda: fleet.step_into_buffers(
            [(observation_plan, output)],
            actions=np.array([[-0.5]], dtype=np.float64),
            action_plan=action_plan,
        ),
        buffers=(output,),
        match="only accepted negative value is -1",
    )
    assert (
        fleet.step_into_buffers(
            [(observation_plan, output)],
            actions=np.array([[-1.0]], dtype=np.float64),
            action_plan=action_plan,
        )
        == []
    )
    assert math.isfinite(float(output[0, 0]))
