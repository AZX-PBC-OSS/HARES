"""Tests for the Rust RL batch entrypoints (py_gym.rs): legacy ``batch_step``
and the precompiled ``ActionPlan`` + ``batch_step_with_plan``.

Lives outside test_gym_env.py because ``batch_step`` needs neither numpy nor
gymnasium, so these tests must run even where those optional deps are absent.
The batch's observations are read into the caller's own buffer through its
buffer protocol, so every call here passes a stdlib ``array.array('d')``
buffer: the same protocol a numpy array exposes, without numpy. The actions
are the same channel in reverse: a flat ``array.array('d')`` of one
``(n_envs, n_actions)`` C-contiguous float64 row set, or ``None`` for no
actions.
"""

from __future__ import annotations

import traceback
from array import array
from typing import TYPE_CHECKING

import pytest
from conftest import (
    HARES_DEFAULTS,
    HPXML,
    ROOT,
    SCHEDULE,
    WEATHER,
    CustomEquipmentFailure,
    make_dwelling,
    make_raising_custom_equipment_dwelling,
)

if TYPE_CHECKING:
    from hares import SimulationConfig

_OBS_FIELDS = ["total_power_w", "outdoor_temp"]
_SETPOINT_BOUNDS = [(-50.0, 80.0)]


def _zero_buffer(n_rows: int, width: int) -> array:
    """A zeroed float64 buffer for ``n_rows`` environments of ``width``
    observation fields: any writable C-contiguous float64 buffer protocol
    view is accepted, a numpy array among them."""
    return array("d", bytes(8 * width * n_rows))


def _plan(dwelling, fields=_OBS_FIELDS):
    return dwelling.observation_plan(fields)


def test_batch_step_clips_a_deadband_to_the_bounds_it_is_given():
    """The environment resolves the furnace's band range once; a 30 C band
    clipped to it reaches the furnace as a valid band, so nothing is
    rejected."""
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    # The fixture's construction notice (base.xml's Foundation Wall R9
    # envelope LUT miss) is not a step's warning.
    dwelling.take_warnings()
    band = dwelling.thermostat_band_range("Gas Furnace")
    assert band is not None
    results = batch_step(
        [dwelling],
        array("d", [30.0, 21.0]),
        [_plan(dwelling)],
        [("Gas Furnace", "deadband_c"), ("Gas Furnace", "heat_c")],
        {"Gas Furnace": "ThermalSetpoint"},
        [band, (-50.0, 80.0)],
        _zero_buffer(1, len(_OBS_FIELDS)),
    )
    assert results[0]["info"]["warning_count"] == 0


def test_batch_step_refuses_bounds_that_do_not_match_the_layout():
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    with pytest.raises(ValueError, match="action_bounds length"):
        batch_step(
            [dwelling],
            array("d", [21.0]),
            [_plan(dwelling)],
            [("Gas Furnace", "heat_c")],
            {"Gas Furnace": "ThermalSetpoint"},
            [],
            _zero_buffer(1, len(_OBS_FIELDS)),
        )


@pytest.mark.parametrize(
    ("pair", "reason"),
    [
        ((30.0, 10.0), "low above high"),
        ((float("nan"), 80.0), "not finite"),
        ((-50.0, float("inf")), "not finite"),
    ],
)
def test_batch_step_refuses_a_bad_bounds_pair(pair, reason):
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    with pytest.raises(ValueError, match=reason):
        batch_step(
            [dwelling],
            array("d", [21.0]),
            [_plan(dwelling)],
            [("Gas Furnace", "heat_c")],
            {"Gas Furnace": "ThermalSetpoint"},
            [pair],
            _zero_buffer(1, len(_OBS_FIELDS)),
        )


def test_batch_step_refuses_deadband_bounds_wider_than_a_dwellings_band():
    """The bounds are per call: a storage-tank band range on a furnace's
    deadband column is wider than the furnace holds, so it is refused."""
    from hares._hares import MAX_TANK_THERMOSTAT_BAND_C, batch_step

    dwelling = make_dwelling(duration_s=600)
    band = dwelling.thermostat_band_range("Gas Furnace")
    assert band is not None
    low, _ = band
    with pytest.raises(ValueError, match="band range of its thermostat"):
        batch_step(
            [dwelling],
            array("d", [1.0, 21.0]),
            [_plan(dwelling)],
            [("Gas Furnace", "deadband_c"), ("Gas Furnace", "heat_c")],
            {"Gas Furnace": "ThermalSetpoint"},
            [(low, MAX_TANK_THERMOSTAT_BAND_C), (-50.0, 80.0)],
            _zero_buffer(1, len(_OBS_FIELDS)),
        )


def test_clip_action_refuses_a_non_finite_action():
    """The single-dwelling clip path refuses a non-finite action the way the
    batch path does: a rejected call that records nothing, not a clamp."""
    from hares._hares import clip_action

    dwelling = make_dwelling(duration_s=600)
    with pytest.raises(ValueError, match="not finite"):
        clip_action(dwelling, [float("nan")], [("Gas Furnace", "heat_c")])
    with pytest.raises(ValueError, match="not finite"):
        clip_action(dwelling, [float("inf")], [("Gas Furnace", "heat_c")])


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_refusal_reaches_no_dwelling(use_plan):
    """A non-finite action in the second dwelling refuses either batch path
    before the valid first dwelling is controlled, stepped, or observed."""
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    first, second, untouched = (make_dwelling(duration_s=600) for _ in range(3))
    layout = [("Gas Furnace", "heat_c")]
    signal_types = {"Gas Furnace": "ThermalSetpoint"}
    buffer = array("d", [41.0]) * (2 * len(_OBS_FIELDS))
    before = bytes(buffer)
    args = (
        [first, second],
        array("d", [27.0, float("nan")]),
        [_plan(first), _plan(second)],
    )

    with pytest.raises(ValueError, match="not finite"):
        if use_plan:
            batch_step_with_plan(
                *args,
                ActionPlan(layout, signal_types, _SETPOINT_BOUNDS),
                buffer,
                False,
            )
        else:
            batch_step(
                *args,
                layout,
                signal_types,
                _SETPOINT_BOUNDS,
                buffer,
                False,
            )

    assert bytes(buffer) == before
    assert first.telemetry().timestep_index == 0
    assert second.telemetry().timestep_index == 0
    first.step()
    untouched.step()
    assert _furnace_heating_setpoint(first) == _furnace_heating_setpoint(untouched)
    assert _furnace_heating_setpoint(first) != 27.0
    assert not any("control apply failed" in w for w in first.take_warnings())


def _furnace_heating_setpoint(dwelling) -> float:
    furnace = next(eq for eq in dwelling.equipment() if eq.name == "Gas Furnace")
    return furnace.telemetry()["heating_setpoint_c"]


def test_batch_step_refuses_a_missing_unit_before_any_dwelling_changes():
    """The second home has no furnace, so its action is refused, and the
    first home's furnace never takes the 27 C setpoint: after a step it
    heats to the same setpoint as a home that was never sent anything."""
    from hares._hares import batch_step

    first, second, untouched = (make_dwelling(duration_s=600) for _ in range(3))
    second.remove_equipment("Gas Furnace")
    with pytest.raises(ValueError, match="not found"):
        batch_step(
            [first, second],
            array("d", [27.0, 27.0]),
            [_plan(first), _plan(second)],
            [("Gas Furnace", "heat_c")],
            {"Gas Furnace": "ThermalSetpoint"},
            _SETPOINT_BOUNDS,
            _zero_buffer(2, len(_OBS_FIELDS)),
        )
    first.step()
    untouched.step()
    assert _furnace_heating_setpoint(first) == _furnace_heating_setpoint(untouched)
    assert _furnace_heating_setpoint(first) != 27.0


def test_batch_step_with_no_actions_steps_every_dwelling():
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    results = batch_step(
        [dwelling], None, [_plan(dwelling)], [], {}, [], _zero_buffer(1, len(_OBS_FIELDS))
    )
    assert len(results) == 1


def test_legacy_batch_step_keeps_duplicate_dwelling_compatibility():
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    results = batch_step(
        [dwelling, dwelling],
        None,
        [_plan(dwelling), _plan(dwelling)],
        [],
        {},
        [],
        _zero_buffer(2, len(_OBS_FIELDS)),
        False,
    )

    assert len(results) == 2
    assert dwelling.telemetry().timestep_index == 2


def test_a_failed_row_carries_the_last_observation():
    """A failed step's row carries the dwelling's last observation, the same
    width as a living row's: the batch stays rectangular and the failed
    step's reward contract stays reachable in a multi-dwelling fleet."""
    from hares._hares import batch_step

    short, living = make_dwelling(duration_s=120), make_dwelling(duration_s=600)
    plans = [_plan(short), _plan(living)]
    buffer = _zero_buffer(2, len(_OBS_FIELDS))
    args = (
        plans,
        [("Gas Furnace", "heat_c")],
        {"Gas Furnace": "ThermalSetpoint"},
        _SETPOINT_BOUNDS,
    )
    actions = array("d", [21.0, 21.0])

    # The short home's sim holds two steps of 60 s; both homes step them.
    batch_step([short, living], actions, *args, buffer, True)
    second = batch_step([short, living], actions, *args, buffer, True)
    assert second[0]["step"] is not None
    last_obs = bytes(buffer)

    # The third step fails the short home (past its end) while the living
    # home steps on.
    third = batch_step([short, living], actions, *args, buffer, True)
    failed, ok = third
    assert failed["step"] is None
    assert failed["terminated"] is True
    assert ok["step"] is not None
    assert ok["terminated"] is False
    width = len(_OBS_FIELDS)
    failed_row = buffer[:width]
    second_row = array("d", last_obs[: 8 * width])
    assert failed_row == second_row, (
        "the failed row's observation must be the dwelling's last "
        "observation: the failed step changed nothing"
    )


def test_batch_step_rows_carry_no_reward_key():
    """A row carries the step dict when it is asked for, never a
    Rust-computed reward: the reward is the environment's ``reward_fn``
    decision, on one contract for both step paths."""
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    dwelling.take_warnings()
    results = batch_step(
        [dwelling],
        array("d", [21.0]),
        [_plan(dwelling)],
        [("Gas Furnace", "heat_c")],
        {"Gas Furnace": "ThermalSetpoint"},
        _SETPOINT_BOUNDS,
        _zero_buffer(1, len(_OBS_FIELDS)),
        True,
    )
    row = results[0]
    assert "reward" not in row
    assert "step" in row


def test_batch_step_builds_no_step_dict_unless_asked():
    """The default batch step pays for no dicts: the row carries
    ``terminated``, ``truncated`` and ``info`` and no ``step`` dict, and
    ``include_step_dict=True`` builds it. The info's ``warning_count`` is
    an int on both paths through the row."""
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    dwelling.take_warnings()
    unasked = batch_step(
        [dwelling],
        array("d", [21.0]),
        [_plan(dwelling)],
        [("Gas Furnace", "heat_c")],
        {"Gas Furnace": "ThermalSetpoint"},
        _SETPOINT_BOUNDS,
        _zero_buffer(1, len(_OBS_FIELDS)),
    )
    row = unasked[0]
    assert "step" not in row
    assert row["terminated"] is False
    assert row["truncated"] is False
    assert isinstance(row["info"]["warning_count"], int)
    assert row["info"]["warning_count"] == 0

    asked = batch_step(
        [dwelling],
        array("d", [21.0]),
        [_plan(dwelling)],
        [("Gas Furnace", "heat_c")],
        {"Gas Furnace": "ThermalSetpoint"},
        _SETPOINT_BOUNDS,
        _zero_buffer(1, len(_OBS_FIELDS)),
        True,
    )
    assert asked[0]["step"] is not None


def test_batch_step_dict_content_matches_the_single_step_dict():
    """The content pin: when the batch is asked for the step dict, the
    row's dict is the single-step path's own dict. Both dwellings take the
    same action and step once from the same fixture state; the pin holds
    the keys, the values and the key order identical, which the one shared
    conversion both paths build through gives them."""
    from hares._hares import batch_step
    from hares.rl.gym_env import build_control_signal

    single, batched = make_dwelling(duration_s=600), make_dwelling(duration_s=600)
    signal = build_control_signal("ThermalSetpoint", {"heat_c": 21.0})
    single.apply_control("Gas Furnace", signal)
    single_dict = single.step()

    results = batch_step(
        [batched],
        array("d", [21.0]),
        [_plan(batched)],
        [("Gas Furnace", "heat_c")],
        {"Gas Furnace": "ThermalSetpoint"},
        _SETPOINT_BOUNDS,
        _zero_buffer(1, len(_OBS_FIELDS)),
        True,
    )
    batch_dict = results[0]["step"]

    assert list(single_dict.keys()) == list(batch_dict.keys()), (
        "the same keys in the same order"
    )
    assert list(single_dict.items()) == list(batch_dict.items()), (
        "the same key-value pairs in the same order"
    )
    assert repr(single_dict) == repr(batch_dict), (
        "the step dicts are byte-identical: keys, values and order"
    )


def test_batch_step_info_reports_zero_warnings_on_clean_step():
    """A clean step surfaces warning_count == 0 and omits the messages list."""
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    # The fixture's construction notice (base.xml's Foundation Wall R9
    # envelope LUT miss) is not a step's warning.
    dwelling.take_warnings()
    results = batch_step(
        [dwelling],
        array("d", [21.0]),
        [_plan(dwelling)],
        [("Gas Furnace", "heat_c")],
        {"Gas Furnace": "ThermalSetpoint"},
        _SETPOINT_BOUNDS,
        _zero_buffer(1, len(_OBS_FIELDS)),
    )
    info = results[0]["info"]
    assert info["warning_count"] == 0
    assert "warnings" not in info


def test_batch_step_surfaces_rejected_control_signal_in_info():
    """An equipment-specific rejection at dispatch appears in step info so
    RL callers see it without polling the dwelling's warning queue."""
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    # A cooling setpoint of 25 C passes central numeric validation ([0, 60] C)
    # and the water heater's THERMAL_SETPOINT capability check, then fails at
    # dispatch because a water heater has no cooling setpoint.
    results = batch_step(
        [dwelling],
        array("d", [25.0]),
        [_plan(dwelling)],
        [("Electric Resistance Water Heater", "cool_c")],
        {"Electric Resistance Water Heater": "ThermalSetpoint"},
        [(0.0, 60.0)],
        _zero_buffer(1, len(_OBS_FIELDS)),
    )
    info = results[0]["info"]
    assert info["warning_count"] >= 1
    assert any("control apply failed" in w for w in info["warnings"])
    assert any("Electric Resistance Water Heater" in w for w in info["warnings"])
    assert dwelling.take_warnings() == []


def test_batch_step_refuses_cross_column_invalid_control_before_stepping():
    """A cross-column invalid tuple inside every column's bounds is refused
    during Phase-1 validation, before the dwelling steps, clamps anything, or
    writes the observation buffer."""
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    dwelling = make_dwelling(duration_s=600)
    layout = [
        ("Gas Furnace", "cool_c"),
        ("Gas Furnace", "deadband_c"),
        ("Gas Furnace", "heat_c"),
    ]
    signal_types = {"Gas Furnace": "ThermalSetpoint"}
    band = dwelling.thermostat_band_range("Gas Furnace")
    assert band is not None
    bounds = [(0.0, 60.0), band, (-50.0, 80.0)]
    action = array("d", [23.0, 4.0, 21.0])
    before_state = bytes(dwelling.save_state())
    buffer = _zero_buffer(1, len(_OBS_FIELDS))
    before_buffer = bytes(buffer)

    for use_plan in (False, True):
        with pytest.raises(ValueError, match="deadband_c"):
            if use_plan:
                batch_step_with_plan(
                    [dwelling],
                    action,
                    [_plan(dwelling)],
                    ActionPlan(layout, signal_types, bounds),
                    buffer,
                    False,
                )
            else:
                batch_step(
                    [dwelling],
                    action,
                    [_plan(dwelling)],
                    layout,
                    signal_types,
                    bounds,
                    buffer,
                    False,
                )
        assert bytes(buffer) == before_buffer
        assert dwelling.telemetry().timestep_index == 0
        assert dwelling.health().clamped_actions == 0
        assert bytes(dwelling.save_state()) == before_state

# The multi-zone fixture: the PV+battery example's home resolves to zones
# 1 and 2 and no zone 0, so a step dict's zone keys are the two Zone_N
# keys in zone order and no "Temperature - Indoor (C)" at all: the list a
# single-zone dwelling's cache build would produce is absent, so a cache
# built from the wrong dwelling's shape fails the pin. The battery's
# bms_mode is the declaration its HPXML omits (a construction error
# without it).
_PV_BATTERY_HPXML = ROOT / "data" / "examples" / "pv_battery_example.xml"
_BATTERY_BMS_MODE = (
    '{"SelfConsumption": {"min_soc": 0.1, "max_soc": 1.0, '
    '"solar_only_charging": false, "surplus_deadband_w": 0}}'
)
_ZONE_KEYS = [
    "Temperature - Zone_1 (C)",
    "Temperature - Zone_2 (C)",
]


def _multi_zone_dwelling():
    from hares import Dwelling, SimulationConfig

    dwelling = Dwelling.from_hpxml(
        str(_PV_BATTERY_HPXML),
        str(SCHEDULE),
        str(WEATHER),
        config=SimulationConfig(
            start_time="2019-07-01T12:00:00",
            duration=1800,
            time_res=900,
            master_seed=42,
        ),
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        overrides={"Battery": {"bms_mode": _BATTERY_BMS_MODE}},
    )
    dwelling.initialize()
    return dwelling


def test_batch_step_zone_keys_cache_on_a_two_zone_batch():
    """The per-dwelling zone-key cache is shared by the batch and the
    single-step dict builds: a two-dwelling multi-zone batch carries the
    full zone key list in zone order, the same dwelling's single step()
    taken after the batch filled its cache carries the same keys, and the
    batch row's zone values are the step's own (a fresh copy's first
    single step, taken through its own cache, is byte-identical to the
    batch's row). A cache indexed by anything other than the dwelling, a
    single-zone key build, or a rebuild that reorders the keys fails this
    pin."""
    from hares._hares import batch_step

    first, second, fresh = (
        _multi_zone_dwelling() for _ in range(3)
    )
    buffer = _zero_buffer(2, 1)
    plans = [_plan(first, ["total_power_w"]), _plan(second, ["total_power_w"])]
    rows = batch_step([first, second], None, plans, [], {}, [], buffer, True)
    for row in rows:
        assert row["step"] is not None
        assert list(row["step"].keys())[-len(_ZONE_KEYS):] == _ZONE_KEYS

    # The shared-cache sequence the single-zone pins never run: the batch
    # built this dwelling's cache, the single step() reuses it.
    after = first.step()
    assert list(after.keys())[-len(_ZONE_KEYS):] == _ZONE_KEYS

    # The values are the step's own: the fresh copy's first step is the
    # same state the batch's first row stepped, so a mis-indexed cache
    # (zone temperatures under the wrong keys) moves the repr.
    assert repr(fresh.step()) == repr(rows[0]["step"]), (
        "the batch row's step dict is the single-step dict's own bytes, "
        "zone keys and values included"
    )


# ---------------------------------------------------------------------------
# The planned path: ActionPlan + batch_step_with_plan
# ---------------------------------------------------------------------------

_HEATING_LAYOUT = [("Gas Furnace", "heat_c")]
_THERMAL_SIGNAL_TYPES = {"Gas Furnace": "ThermalSetpoint"}


def _heating_plan():
    from hares._hares import ActionPlan

    return ActionPlan(_HEATING_LAYOUT, _THERMAL_SIGNAL_TYPES, _SETPOINT_BOUNDS)


def _run_batch(stepper, actions, include_step_dict=True, **kwargs):
    """Run one batch on two fresh, identically seeded homes and return the
    observation bytes and the row reprs, so two paths compare bitwise."""
    dwellings = [make_dwelling(duration_s=600, seed=index) for index in range(2)]
    buffer = _zero_buffer(2, len(_OBS_FIELDS))
    plans = [_plan(dwelling) for dwelling in dwellings]
    rows = stepper(
        dwellings,
        actions,
        plans,
        **kwargs,
        obs_out=buffer,
        include_step_dict=include_step_dict,
    )
    return bytes(buffer), [repr(row) for row in rows]


def test_action_plan_is_exported_and_exposes_its_layout():
    import hares
    from hares._hares import ActionPlan, batch_step_with_plan

    assert hares.ActionPlan is ActionPlan
    assert hares.batch_step_with_plan is batch_step_with_plan
    plan = _heating_plan()
    assert plan.n_actions == 1
    assert plan.layout == _HEATING_LAYOUT
    assert repr(plan) == "ActionPlan(n_actions=1)"


def test_action_plan_is_immutable_and_copies_its_layout():
    plan = _heating_plan()

    returned_layout = plan.layout
    returned_layout[0] = ("Other", "cool_c")

    assert plan.layout == _HEATING_LAYOUT
    with pytest.raises(AttributeError):
        plan.n_actions = 2  # pyright: ignore[reportAttributeAccessIssue]  # verify read-only runtime contract


def test_action_plan_rejects_a_case_variant_duplicate_field():
    from hares._hares import ActionPlan

    with pytest.raises(ValueError, match="duplicate action layout entries"):
        ActionPlan(
            [("Gas Furnace", "heat_c"), ("Gas Furnace", "HEAT_C")],
            _THERMAL_SIGNAL_TYPES,
            _SETPOINT_BOUNDS * 2,
        )


def test_action_plan_rejects_a_deadband_without_a_setpoint():
    from hares._hares import ActionPlan

    with pytest.raises(ValueError, match="names no setpoint"):
        ActionPlan(
            [("Gas Furnace", "deadband_c")],
            _THERMAL_SIGNAL_TYPES,
            _SETPOINT_BOUNDS,
        )


def test_action_plan_exposes_the_mode_release_value():
    from hares._hares import ActionPlan

    assert ActionPlan.MODE_RELEASE == -1.0


def test_action_plan_rejects_an_unknown_reactive_setpoint_field():
    from hares._hares import ActionPlan

    with pytest.raises(ValueError, match="unsupported ReactiveSetpoint field"):
        ActionPlan(
            [("Battery", "var"), ("Battery", "active_power_w")],
            {"Battery": "ReactiveSetpoint"},
            [(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )


def test_action_plan_compiles_with_and_without_the_reactive_release_column():
    from hares._hares import ActionPlan

    var_only = ActionPlan(
        [("Battery", "var")],
        {"Battery": "ReactiveSetpoint"},
        [(-1.0e6, 1.0e6)],
    )
    assert var_only.n_actions == 1

    with_release = ActionPlan(
        [("Battery", "var"), ("Battery", "release")],
        {"Battery": "ReactiveSetpoint"},
        [(-1.0e6, 1.0e6), (0.0, 1.0)],
    )
    assert with_release.n_actions == 2
    assert with_release.layout == [("Battery", "var"), ("Battery", "release")]


def test_action_plan_rejects_a_reactive_setpoint_without_its_var_column():
    from hares._hares import ActionPlan

    with pytest.raises(ValueError, match='requires a "var" field'):
        ActionPlan(
            [("Battery", "release")],
            {"Battery": "ReactiveSetpoint"},
            [(0.0, 1.0)],
        )


@pytest.mark.parametrize(
    ("release", "reason"),
    [
        (0.5, "must be an exact integer"),
        (2.0, "outside its declared bounds"),
        (-1.0, "outside its declared bounds"),
    ],
    ids=["fractional", "above-one", "negative"],
)
def test_batch_step_with_plan_refuses_a_bad_release_action(release, reason):
    """The `release` column is discrete: a fractional or out-of-range action
    is refused before any dwelling changes."""
    from hares._hares import ActionPlan, batch_step_with_plan

    dwelling = _multi_zone_dwelling()
    plan = ActionPlan(
        [("Battery", "var"), ("Battery", "release")],
        {"Battery": "ReactiveSetpoint"},
        [(-1.0e6, 1.0e6), (0.0, 1.0)],
    )
    buffer = _zero_buffer(1, len(_OBS_FIELDS))
    before = bytes(buffer)
    with pytest.raises(ValueError, match=reason):
        batch_step_with_plan(
            [dwelling],
            array("d", [250.0, release]),
            [_plan(dwelling)],
            plan,
            buffer,
            False,
        )
    assert bytes(buffer) == before
    assert dwelling.telemetry().timestep_index == 0


def test_batch_step_with_plan_dispatches_reactive_release_and_setpoint():
    from hares import (
        ControlCapabilities,
        CoreOutput,
        CustomEquipment,
        EndUse,
        EquipmentDescriptor,
        Signal,
    )
    from hares._hares import ActionPlan, batch_step_with_plan

    applied = []

    class ReactiveRecorder(CustomEquipment):
        def descriptor(self):
            return EquipmentDescriptor(
                name="PyReactiveRecorder",
                end_use=EndUse.OTHER,
                equipment_type="PyReactiveRecorder",
                control_capabilities=ControlCapabilities.REACTIVE_SETPOINT,
            )

        def apply_control(self, signal):
            applied.append(signal)

        def step(self, env, dt_s, ports):
            return CoreOutput()

    dwelling = make_dwelling(duration_s=600)
    dwelling.add_custom_equipment(ReactiveRecorder())
    dwelling.take_warnings()
    action_plan = ActionPlan(
        [
            ("PyReactiveRecorder", "reactive_power_var"),
            ("PyReactiveRecorder", "release"),
        ],
        {"PyReactiveRecorder": "ReactiveSetpoint"},
        [(-1.0e6, 1.0e6), (0.0, 1.0)],
    )
    observation_plan = _plan(dwelling)
    buffer = _zero_buffer(1, len(_OBS_FIELDS))

    for release in (1.0, 0.0):
        rows = batch_step_with_plan(
            [dwelling],
            array("d", [250.0, release]),
            [observation_plan],
            action_plan,
            buffer,
            False,
        )
        assert rows[0]["info"]["warning_count"] == 0

    assert len(applied) == 2
    assert isinstance(applied[0], Signal.ReactiveModeRelease)
    match applied[1]:
        case Signal.ReactiveSetpoint(var=250.0):
            pass
        case _:
            pytest.fail("release == 0 must dispatch the row's reactive var setpoint")


def test_action_plan_rejects_duration_present_without_a_duration():
    from hares._hares import ActionPlan

    with pytest.raises(ValueError, match="duration_s_present without a duration_s"):
        ActionPlan(
            [
                ("Electric Resistance Water Heater", "level"),
                ("Electric Resistance Water Heater", "duration_s_present"),
            ],
            {"Electric Resistance Water Heater": "DemandResponse"},
            [(0.0, 4.0), (0.0, 1.0)],
        )


def test_action_plan_rejects_a_missing_required_discrete_field():
    from hares._hares import ActionPlan

    with pytest.raises(ValueError, match='requires a "level" field'):
        ActionPlan(
            [("Electric Resistance Water Heater", "duration_s")],
            {"Electric Resistance Water Heater": "DemandResponse"},
            [(0.0, 1.0e6)],
        )


@pytest.mark.parametrize(
    ("action", "reason"),
    [
        (3.5, "must be an exact integer"),
        (13.0, "outside its declared bounds"),
        (-2.0, "outside its declared bounds"),
    ],
)
def test_batch_step_with_plan_refuses_a_bad_discrete_action(action, reason):
    """A discrete `mode` is never clamped: a fractional or out-of-bounds
    action is refused before any dwelling changes."""
    from hares._hares import ActionPlan, batch_step_with_plan

    dwelling = make_dwelling(duration_s=600)
    plan = ActionPlan(
        [("Electric Resistance Water Heater", "mode")],
        {"Electric Resistance Water Heater": "ModeOverride"},
        [(-1.0, 12.0)],
    )
    buffer = _zero_buffer(1, len(_OBS_FIELDS))
    before = bytes(buffer)
    with pytest.raises(ValueError, match=reason):
        batch_step_with_plan(
            [dwelling],
            array("d", [action]),
            [_plan(dwelling)],
            plan,
            buffer,
            False,
        )
    assert bytes(buffer) == before
    assert dwelling.telemetry().timestep_index == 0


@pytest.mark.parametrize(
    ("signal_type", "field", "bounds"),
    [
        ("ModeOverride", "mode", (-10.0, 20.0)),
        ("DemandResponse", "level", (-1.0, 5.0)),
        ("ReactiveSetpoint", "release", (0.5, 0.5)),
    ],
    ids=["mode", "demand-response", "release-no-code"],
)
def test_action_plan_rejects_discrete_bounds_outside_the_code_domain(
    signal_type, field, bounds
):
    """Declared clip bounds cannot extend past a discrete field's canonical
    code domain or contain no valid integer code."""
    from hares._hares import ActionPlan

    equipment = "Electric Resistance Water Heater"
    fields = ["var", field] if signal_type == "ReactiveSetpoint" else [field]
    budget_bounds = [(-1.0e6, 1.0e6), bounds] if signal_type == "ReactiveSetpoint" else [bounds]
    with pytest.raises(ValueError, match="outside the allowed domain"):
        ActionPlan(
            [(equipment, field_name) for field_name in fields],
            {equipment: signal_type},
            budget_bounds,
        )

@pytest.mark.parametrize(
    ("signal_type", "field", "bounds"),
    [
        ("ThermalSetpoint", "cool_c", (-50.0, 80.0)),
        ("ThermalSetpoint", "heating_setpoint_c", (-51.0, 80.0)),
        ("PowerLimit", "max_power_w", (-1.0, 100.0)),
        ("SOCTarget", "target_soc", (0.0, 1.5)),
        ("UsageMultiplier", "multiplier", (-0.5, 2.0)),
    ],
    ids=["cool_c", "heating_setpoint", "max_power", "target_soc", "multiplier"],
)
def test_action_plan_rejects_continuous_bounds_outside_the_numeric_domain(
    signal_type, field, bounds
):
    from hares._hares import ActionPlan

    with pytest.raises(ValueError, match="outside the allowed domain"):
        ActionPlan([("EQ", field)], {"EQ": signal_type}, [bounds])


@pytest.mark.parametrize(
    ("kind", "field", "value"),
    [
        ("ThermalSetpoint", "heating_setpoint_c", 21.0),
        ("PowerSetpoint", "active_power_w", 1000.0),
        ("ReactiveSetpoint", "var", -250.0),
        ("PowerLimit", "max_power_w", 5000.0),
        ("SOCTarget", "target_soc", 0.5),
        ("LoadFraction", "fraction", 0.5),
        ("DutyCycle", "on_fraction", 0.5),
        ("HumiditySetpoint", "target_rh", 0.5),
        ("GridConnect", "connected", 1.0),
        ("SelfConsumption", "enabled", 1.0),
        ("ModeOverride", "mode", 2.0),
        ("DemandResponse", "level", 2.0),
        ("UsageMultiplier", "multiplier", 2.0),
        ("OccupancyMultiplier", "occupancy_multiplier", 2.0),
        ("NaturalVentilationOpenFraction", "open_fraction", 0.5),
    ],
    ids=[
        "ThermalSetpoint",
        "PowerSetpoint",
        "ReactiveSetpoint",
        "PowerLimit",
        "SOCTarget",
        "LoadFraction",
        "DutyCycle",
        "HumiditySetpoint",
        "GridConnect",
        "SelfConsumption",
        "ModeOverride",
        "DemandResponse",
        "UsageMultiplier",
        "OccupancyMultiplier",
        "NaturalVentilationOpenFraction",
    ],
)
def test_schema_helpers_cover_all_fifteen_signal_kinds(kind, field, value):
    """The engine's inference, direct builder, and schema rejection agree
    over all fifteen signal kinds."""
    from hares._hares import ActionPlan, build_control_signal, infer_signal_type

    assert infer_signal_type([field]) == kind
    with pytest.raises(ValueError, match="unsupported"):
        build_control_signal(kind, {field: value, "mystery_field": 1.0})
    if kind in {"OccupancyMultiplier", "NaturalVentilationOpenFraction"}:
        with pytest.raises(ValueError, match="unsupported signal type"):
            build_control_signal(kind, {field: value})
    else:
        signal = build_control_signal(kind, {field: value})
        assert signal.to_dict()["type"] == kind
    target = (
        "@occupancy"
        if kind == "OccupancyMultiplier"
        else "@natural_ventilation"
        if kind == "NaturalVentilationOpenFraction"
        else "EQ"
    )
    from hares._hares import field_bounds

    bounds = [field_bounds(field)]
    plan = ActionPlan([(target, field)], {target: kind}, bounds)
    assert plan.n_actions == 1

def test_schema_builder_accepts_a_read_only_mapping():
    """The public helper honors its Mapping-typed input contract."""
    from types import MappingProxyType

    from hares._hares import build_control_signal

    values = MappingProxyType({"active_power_w": 1000.0, "min_soc": 0.2})
    signal = build_control_signal("PowerSetpoint", values)

    assert signal.to_dict() == {
        "type": "PowerSetpoint",
        "active_power_w": 1000.0,
        "min_soc": 0.2,
    }


def test_batch_step_with_plan_dispatches_the_expanded_signals():
    """The expanded vocabulary reaches the real equipment through the
    precompiled plan without a control rejection. The exact `ControlSignal`
    each column builds (SOC window, reactive var, mode release, DR level) is
    pinned in the `hares-core` `action_plan` unit tests; this proves the
    Python plan path wires those columns to the dwellings."""
    from hares._hares import ActionPlan, batch_step_with_plan

    cases = [
        (
            ActionPlan(
                [
                    ("Battery", "active_power_w"),
                    ("Battery", "min_soc"),
                    ("Battery", "max_soc"),
                ],
                {"Battery": "PowerSetpoint"},
                [(-1.0e6, 1.0e6), (0.0, 1.0), (0.0, 1.0)],
            ),
            [-1000.0, 0.1, 0.9],
        ),
        (
            ActionPlan(
                [("Battery", "var")],
                {"Battery": "ReactiveSetpoint"},
                [(-1.0e6, 1.0e6)],
            ),
            [250.0],
        ),
        (
            ActionPlan(
                [("Electric Resistance Water Heater", "level")],
                {"Electric Resistance Water Heater": "DemandResponse"},
                [(0.0, 4.0)],
            ),
            [4.0],
        ),
        (
            ActionPlan(
                [("Electric Resistance Water Heater", "mode")],
                {"Electric Resistance Water Heater": "ModeOverride"},
                [(-1.0, 12.0)],
            ),
            [-1.0],
        ),
    ]
    for plan, action in cases:
        dwelling = _multi_zone_dwelling()
        # Drain construction notices so warning_count reflects only this step's
        # dispatch and execution.
        dwelling.take_warnings()
        rows = batch_step_with_plan(
            [dwelling],
            array("d", action),
            [_plan(dwelling, ["total_power_w"])],
            plan,
            _zero_buffer(1, 1),
            True,
        )
        assert rows[0]["info"].get("error_msg") is None, (plan.layout, rows[0])
        assert rows[0]["info"]["warning_count"] == 0, (plan.layout, rows[0])
        assert "control apply failed" not in " ".join(rows[0]["info"].get("warnings", ())), (
            plan.layout,
            rows[0],
        )


def _cold_water_heater_pair():
    from hares import SimulationConfig

    overrides = {"Electric Resistance Water Heater": {"initial_tank_temp_c": 38.0}}
    config = SimulationConfig(
        start_time="2019-01-01T00:00:00", duration=600, time_res=60, warmup=None
    )
    return (
        make_dwelling(sim_config=config, overrides=overrides),
        make_dwelling(sim_config=config, overrides=overrides),
    )


def _water_heater_power_w(dwelling) -> float:
    equipment = "Electric Resistance Water Heater"
    heater = next(eq for eq in dwelling.equipment() if eq.name == equipment)
    power = heater.core_output.electric_w
    assert power is not None
    return power


def test_action_plan_demand_response_locks_out_and_releases_the_water_heater():
    """GridEmergency suppresses a cold tank's element through the real plan
    path, and Normal on the next step restores its heat call."""
    from hares._hares import ActionPlan, batch_step_with_plan

    controlled, baseline = _cold_water_heater_pair()
    equipment = "Electric Resistance Water Heater"
    plan = ActionPlan(
        [(equipment, "level")], {equipment: "DemandResponse"}, [(0.0, 4.0)]
    )

    def step(level: float) -> None:
        rows = batch_step_with_plan(
            [controlled],
            array("d", [level]),
            [_plan(controlled, ["total_power_w"])],
            plan,
            _zero_buffer(1, 1),
            False,
        )
        assert rows[0]["info"]["warning_count"] == 0

    step(4.0)
    baseline.step()
    assert _water_heater_power_w(baseline) > 0.0, "the cold control tank must call for heat"
    assert _water_heater_power_w(controlled) == 0.0

    step(0.0)
    assert _water_heater_power_w(controlled) > 0.0


def test_action_plan_mode_override_and_release_control_the_water_heater():
    """Mode Off suppresses a cold tank's element, and MODE_RELEASE restores
    the heater's own thermostat on the next planned step."""
    from hares._hares import ActionPlan, batch_step_with_plan

    controlled, baseline = _cold_water_heater_pair()
    equipment = "Electric Resistance Water Heater"
    plan = ActionPlan(
        [(equipment, "mode")], {equipment: "ModeOverride"}, [(-1.0, 12.0)]
    )

    def step(mode: float) -> None:
        rows = batch_step_with_plan(
            [controlled],
            array("d", [mode]),
            [_plan(controlled, ["total_power_w"])],
            plan,
            _zero_buffer(1, 1),
            False,
        )
        assert rows[0]["info"]["warning_count"] == 0

    step(0.0)
    baseline.step()
    assert _water_heater_power_w(baseline) > 0.0, "the cold control tank must call for heat"
    assert _water_heater_power_w(controlled) == 0.0

    step(ActionPlan.MODE_RELEASE)
    assert _water_heater_power_w(controlled) > 0.0


def test_batch_step_with_plan_rejects_an_inverted_battery_soc_window_atomically():
    """The plan's SOC columns reach Battery validation, which refuses an
    inverted window before the dwelling steps or the observation is written."""
    from hares._hares import ActionPlan, batch_step_with_plan

    dwelling = _multi_zone_dwelling()
    plan = ActionPlan(
        [("Battery", "active_power_w"), ("Battery", "min_soc"), ("Battery", "max_soc")],
        {"Battery": "PowerSetpoint"},
        [(-1.0e6, 1.0e6), (0.0, 1.0), (0.0, 1.0)],
    )
    buffer = _zero_buffer(1, 1)
    before = bytes(buffer)

    with pytest.raises(ValueError, match="min_soc.*must be < max_soc"):
        batch_step_with_plan(
            [dwelling],
            array("d", [-1000.0, 0.9, 0.1]),
            [_plan(dwelling, ["total_power_w"])],
            plan,
            buffer,
            False,
        )

    assert bytes(buffer) == before
    assert dwelling.telemetry().timestep_index == 0


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_accepts_a_read_only_action_buffer(use_plan):
    """Both batch paths only read the action buffer, so a read-only view (a
    frozen array, a read-only memoryview) is accepted without a copy."""
    from hares._hares import batch_step, batch_step_with_plan

    dwelling = make_dwelling(duration_s=600)
    action = memoryview(array("d", [21.0])).toreadonly()
    args = ([dwelling], action, [_plan(dwelling)])
    if use_plan:
        rows = batch_step_with_plan(
            *args, _heating_plan(), _zero_buffer(1, len(_OBS_FIELDS)), False
        )
    else:
        rows = batch_step(
            *args,
            _HEATING_LAYOUT,
            _THERMAL_SIGNAL_TYPES,
            _SETPOINT_BOUNDS,
            _zero_buffer(1, len(_OBS_FIELDS)),
            False,
        )
    assert rows[0]["info"]["warning_count"] == 0


def test_batch_step_refuses_overlapping_action_and_observation_buffers():
    """The batch reads the action row while writing the observation row, so
    one buffer cannot serve both."""
    from hares._hares import batch_step

    dwelling = make_dwelling(duration_s=600)
    buffer = array("d", [21.0])
    with pytest.raises(ValueError, match="must not overlap"):
        batch_step(
            [dwelling],
            buffer,
            [_plan(dwelling, ["total_power_w"])],
            _HEATING_LAYOUT,
            _THERMAL_SIGNAL_TYPES,
            _SETPOINT_BOUNDS,
            buffer,
        )
    assert dwelling.telemetry().timestep_index == 0


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_refuses_partially_overlapping_action_and_observation_buffers(use_plan):
    """Overlap anywhere in the two ranges is refused before either home steps."""
    from hares._hares import batch_step, batch_step_with_plan

    dwellings = [make_dwelling(duration_s=600) for _ in range(2)]
    backing = array("d", [21.0, 21.0, 0.0])
    actions = memoryview(backing)[:2]
    observations = memoryview(backing)[1:]
    plans = [_plan(dwelling, ["total_power_w"]) for dwelling in dwellings]

    with pytest.raises(ValueError, match="must not overlap"):
        if use_plan:
            batch_step_with_plan(
                dwellings, actions, plans, _heating_plan(), observations, False
            )
        else:
            batch_step(
                dwellings,
                actions,
                plans,
                _HEATING_LAYOUT,
                _THERMAL_SIGNAL_TYPES,
                _SETPOINT_BOUNDS,
                observations,
                False,
            )

    assert all(dwelling.telemetry().timestep_index == 0 for dwelling in dwellings)


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_allows_an_empty_observation_view_inside_action_allocation(use_plan):
    """A zero-length observation view spans no bytes even when its pointer
    lies inside the action allocation, so it cannot alias the actions."""
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    dwelling = make_dwelling(duration_s=600)
    backing = array("d", [21.0, 24.0])
    empty_observation = memoryview(backing)[1:1]
    layout = [("Gas Furnace", "heat_c"), ("Gas Furnace", "cool_c")]
    signal_types = {"Gas Furnace": "ThermalSetpoint"}
    bounds = [(-50.0, 80.0), (0.0, 60.0)]

    if use_plan:
        rows = batch_step_with_plan(
            [dwelling],
            backing,
            [_plan(dwelling, [])],
            ActionPlan(layout, signal_types, bounds),
            empty_observation,
            False,
        )
    else:
        rows = batch_step(
            [dwelling],
            backing,
            [_plan(dwelling, [])],
            layout,
            signal_types,
            bounds,
            empty_observation,
            False,
        )

    assert len(rows) == 1
    assert dwelling.telemetry().timestep_index == 1


def test_batch_step_with_plan_matches_the_legacy_path_bitwise():
    from hares._hares import batch_step, batch_step_with_plan

    actions = array("d", [21.0, 23.0])
    legacy = _run_batch(
        batch_step,
        actions,
        action_layout=_HEATING_LAYOUT,
        signal_type_by_equipment=_THERMAL_SIGNAL_TYPES,
        action_bounds=_SETPOINT_BOUNDS,
    )
    planned = _run_batch(batch_step_with_plan, actions, plan=_heating_plan())
    assert planned == legacy, (
        "the planned path's observations and rows are the legacy path's own"
    )


def test_batch_step_with_plan_refuses_duplicate_dwelling_handles():
    from hares._hares import batch_step_with_plan

    dwelling = make_dwelling(duration_s=600)
    buffer = array("d", [41.0]) * (2 * len(_OBS_FIELDS))
    before = bytes(buffer)
    with pytest.raises(ValueError, match="unique dwelling handles"):
        batch_step_with_plan(
            [dwelling, dwelling],
            array("d", [21.0, 21.0]),
            [_plan(dwelling), _plan(dwelling)],
            _heating_plan(),
            buffer,
            False,
        )
    assert bytes(buffer) == before
    assert dwelling.telemetry().timestep_index == 0


def test_batch_step_with_plan_refuses_a_clamped_action_limit():
    from hares import HealthPolicy, SimulationConfig
    from hares._hares import batch_step_with_plan

    config = SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=600,
        time_res=60,
        health_policy=HealthPolicy(max_clamped_actions=1),
    )
    dwelling = make_dwelling(duration_s=600, sim_config=config)
    buffer = array("d", [41.0]) * len(_OBS_FIELDS)
    before = bytes(buffer)
    with pytest.raises(ValueError, match="max_clamped_actions"):
        batch_step_with_plan(
            [dwelling],
            array("d", [21.0]),
            [_plan(dwelling)],
            _heating_plan(),
            buffer,
            False,
        )
    assert bytes(buffer) == before
    assert dwelling.telemetry().timestep_index == 0


def test_batch_step_with_plan_refuses_a_missing_unit_before_any_step():
    from hares._hares import batch_step_with_plan

    dwelling = make_dwelling(duration_s=600)
    plan = _heating_plan()
    dwelling.remove_equipment("Gas Furnace")
    buffer = array("d", [41.0]) * len(_OBS_FIELDS)
    before = bytes(buffer)
    with pytest.raises(ValueError, match="not found"):
        batch_step_with_plan(
            [dwelling],
            array("d", [21.0]),
            [_plan(dwelling)],
            plan,
            buffer,
            False,
        )
    assert bytes(buffer) == before
    assert dwelling.telemetry().timestep_index == 0, (
        "a refused row steps no dwelling"
    )


def test_batch_step_with_plan_reports_the_lowest_index_error_first():
    from hares._hares import batch_step_with_plan

    missing = make_dwelling(duration_s=600)
    missing.remove_equipment("Gas Furnace")
    nan_row = make_dwelling(duration_s=600)
    buffer = array("d", [41.0]) * (2 * len(_OBS_FIELDS))
    before = bytes(buffer)
    with pytest.raises(ValueError, match="not found") as excinfo:
        batch_step_with_plan(
            [missing, nan_row],
            array("d", [21.0, float("nan")]),
            [_plan(missing), _plan(nan_row)],
            _heating_plan(),
            buffer,
            False,
        )
    assert "not finite" not in str(excinfo.value), (
        "environment 0's missing target wins over environment 1's NaN"
    )
    assert bytes(buffer) == before
    assert missing.telemetry().timestep_index == 0
    assert nan_row.telemetry().timestep_index == 0


def test_batch_step_with_plan_without_step_dict_matches_legacy_over_repeated_steps():
    from hares._hares import batch_step, batch_step_with_plan

    legacy_dwellings = [make_dwelling(duration_s=600, seed=index) for index in range(2)]
    planned_dwellings = [make_dwelling(duration_s=600, seed=index) for index in range(2)]
    legacy_buffer = _zero_buffer(2, len(_OBS_FIELDS))
    planned_buffer = _zero_buffer(2, len(_OBS_FIELDS))
    legacy_plans = [_plan(dwelling) for dwelling in legacy_dwellings]
    planned_plans = [_plan(dwelling) for dwelling in planned_dwellings]
    action_plan = _heating_plan()

    for actions in (array("d", [21.0, 23.0]), array("d", [100.0, 22.0])):
        legacy_rows = batch_step(
            legacy_dwellings,
            actions,
            legacy_plans,
            _HEATING_LAYOUT,
            _THERMAL_SIGNAL_TYPES,
            _SETPOINT_BOUNDS,
            legacy_buffer,
            False,
        )
        planned_rows = batch_step_with_plan(
            planned_dwellings,
            actions,
            planned_plans,
            action_plan,
            planned_buffer,
            False,
        )

        assert bytes(planned_buffer) == bytes(legacy_buffer)
        assert [repr(row) for row in planned_rows] == [repr(row) for row in legacy_rows]
        assert all("step" not in row for row in planned_rows)


@pytest.mark.parametrize("empty_action_buffer", [False, True], ids=["none", "zero-width"])
def test_batch_step_with_plan_no_action_forms_match_legacy(empty_action_buffer):
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    legacy_dwelling = make_dwelling(duration_s=600)
    planned_dwelling = make_dwelling(duration_s=600)
    actions = array("d") if empty_action_buffer else None
    layout = [] if empty_action_buffer else _HEATING_LAYOUT
    signal_types = {} if empty_action_buffer else _THERMAL_SIGNAL_TYPES
    bounds = [] if empty_action_buffer else _SETPOINT_BOUNDS
    action_plan = (
        ActionPlan([], {}, []) if empty_action_buffer else _heating_plan()
    )
    legacy_buffer = _zero_buffer(1, len(_OBS_FIELDS))
    planned_buffer = _zero_buffer(1, len(_OBS_FIELDS))

    legacy_rows = batch_step(
        [legacy_dwelling],
        actions,
        [_plan(legacy_dwelling)],
        layout,
        signal_types,
        bounds,
        legacy_buffer,
        False,
    )
    planned_rows = batch_step_with_plan(
        [planned_dwelling],
        actions,
        [_plan(planned_dwelling)],
        action_plan,
        planned_buffer,
        False,
    )

    assert bytes(planned_buffer) == bytes(legacy_buffer)
    assert [repr(row) for row in planned_rows] == [repr(row) for row in legacy_rows]
    assert planned_dwelling.telemetry().timestep_index == 1


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_refuses_an_observation_buffer_with_the_wrong_shape(use_plan):
    """A contiguous buffer with the right element count but the wrong matrix
    shape is not an environment-by-field observation buffer."""
    from hares._hares import batch_step, batch_step_with_plan

    dwellings = [make_dwelling(duration_s=600) for _ in range(2)]
    buffer = (
        memoryview(_zero_buffer(2, len(_OBS_FIELDS)))
        .cast("B")
        .cast("d", shape=[1, 2 * len(_OBS_FIELDS)])
    )
    before = buffer.tobytes()
    args = (
        dwellings,
        array("d", [21.0, 21.0]),
        [_plan(dwelling) for dwelling in dwellings],
    )

    with pytest.raises(ValueError, match="observation buffer.*shape"):
        if use_plan:
            batch_step_with_plan(*args, _heating_plan(), buffer, False)
        else:
            batch_step(
                *args,
                _HEATING_LAYOUT,
                _THERMAL_SIGNAL_TYPES,
                _SETPOINT_BOUNDS,
                buffer,
                False,
            )

    assert buffer.tobytes() == before
    assert all(dwelling.telemetry().timestep_index == 0 for dwelling in args[0])


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
@pytest.mark.parametrize(
    ("first_fields", "second_fields"),
    [
        (["total_power_w"], ["outdoor_temp"]),
        (["total_power_w", "outdoor_temp"], ["outdoor_temp", "total_power_w"]),
    ],
    ids=["disjoint-fields", "reordered-fields"],
)
def test_batch_step_refuses_mismatched_observation_fields(
    use_plan, first_fields, second_fields
):
    """Equal-width plans still must describe one shared ordered observation schema."""
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    dwellings = [make_dwelling(duration_s=600) for _ in range(2)]
    plans = [
        _plan(dwellings[0], first_fields),
        _plan(dwellings[1], second_fields),
    ]
    buffer = _zero_buffer(2, len(first_fields))
    before = bytes(buffer)

    with pytest.raises(ValueError, match="same field list"):
        if use_plan:
            batch_step_with_plan(
                dwellings, None, plans, ActionPlan([], {}, []), buffer, False
            )
        else:
            batch_step(dwellings, None, plans, [], {}, [], buffer, False)

    assert bytes(buffer) == before
    assert all(dwelling.telemetry().timestep_index == 0 for dwelling in dwellings)


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_refuses_strided_action_and_observation_buffers(use_plan):
    """Non-C-contiguous (strided) float64 views are refused for both action and
    observation buffers before any dwelling steps."""
    np = pytest.importorskip("numpy")
    from hares._hares import batch_step, batch_step_with_plan

    dwellings = [make_dwelling(duration_s=600) for _ in range(2)]
    plans = [_plan(dwelling) for dwelling in dwellings]
    valid_actions = np.array([[21.0], [21.0]], dtype=np.float64)
    strided_actions = np.full((2, 2), 21.0, dtype=np.float64)[:, ::2]
    assert not strided_actions.flags.c_contiguous

    valid_obs = np.zeros((2, len(_OBS_FIELDS)), dtype=np.float64)
    strided_obs = np.zeros((2, 2 * len(_OBS_FIELDS)), dtype=np.float64)[:, ::2]
    assert not strided_obs.flags.c_contiguous

    with pytest.raises(ValueError, match="C-contiguous"):
        if use_plan:
            batch_step_with_plan(
                dwellings, strided_actions, plans, _heating_plan(), valid_obs, False
            )
        else:
            batch_step(
                dwellings,
                strided_actions,
                plans,
                _HEATING_LAYOUT,
                _THERMAL_SIGNAL_TYPES,
                _SETPOINT_BOUNDS,
                valid_obs,
                False,
            )

    with pytest.raises(ValueError, match="C-contiguous"):
        if use_plan:
            batch_step_with_plan(
                dwellings, valid_actions, plans, _heating_plan(), strided_obs, False
            )
        else:
            batch_step(
                dwellings,
                valid_actions,
                plans,
                _HEATING_LAYOUT,
                _THERMAL_SIGNAL_TYPES,
                _SETPOINT_BOUNDS,
                strided_obs,
                False,
            )

    assert all(dwelling.telemetry().timestep_index == 0 for dwelling in dwellings)


def test_empty_action_and_observation_buffers_are_supported():
    """Zero-width buffers are valid buffer-protocol inputs, including an
    empty observation plan, without constructing a raw slice from a null buffer pointer."""
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    legacy_dwelling = make_dwelling(duration_s=600)
    planned_dwelling = make_dwelling(duration_s=600)
    legacy_rows = batch_step(
        [legacy_dwelling],
        array("d"),
        [_plan(legacy_dwelling, [])],
        [],
        {},
        [],
        array("d"),
        False,
    )
    planned_rows = batch_step_with_plan(
        [planned_dwelling],
        array("d"),
        [_plan(planned_dwelling, [])],
        ActionPlan([], {}, []),
        array("d"),
        False,
    )
    planned_dwelling.observe_into(_plan(planned_dwelling, []), array("d"))

    assert len(legacy_rows) == len(planned_rows) == 1
    assert legacy_dwelling.telemetry().timestep_index == 1
    assert planned_dwelling.telemetry().timestep_index == 1


def _misaligned_f64_view(n_items: int) -> memoryview[float]:
    """Return a writable C-contiguous float64 memoryview whose base address is
    1-byte misaligned regardless of platform allocator or Python build."""
    raw = bytearray(1 + 8 * n_items)
    return memoryview(raw)[1 : 1 + 8 * n_items].cast("d")


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_empty_misaligned_action_and_observation_buffers_are_accepted(use_plan: bool) -> None:
    """Zero-element float64 views with misaligned base pointers must succeed on
    both action and observation buffers, matching CPython empty array('d')
    exports whose static dummy pointer alignment is linker-dependent."""
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    dwelling = make_dwelling(duration_s=600)
    empty_actions = _misaligned_f64_view(0)
    empty_obs = _misaligned_f64_view(0)

    if use_plan:
        rows = batch_step_with_plan(
            [dwelling],
            empty_actions,
            [_plan(dwelling, [])],
            ActionPlan([], {}, []),
            empty_obs,
            False,
        )
    else:
        rows = batch_step(
            [dwelling],
            empty_actions,
            [_plan(dwelling, [])],
            [],
            {},
            [],
            empty_obs,
            False,
        )

    assert len(rows) == 1
    assert dwelling.telemetry().timestep_index == 1


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_misaligned_non_empty_action_buffer_is_rejected(use_plan: bool) -> None:
    """Non-empty float64 action views with misaligned base pointers must still
    be rejected with ValueError before any dwelling steps."""
    from hares._hares import batch_step, batch_step_with_plan

    dwellings = [make_dwelling(duration_s=600) for _ in range(2)]
    misaligned_actions = _misaligned_f64_view(2)
    obs_buffer = array("d", [41.0]) * (2 * len(_OBS_FIELDS))
    before = bytes(obs_buffer)
    plans = [_plan(dwelling) for dwelling in dwellings]

    with pytest.raises(ValueError, match="aligned"):
        if use_plan:
            batch_step_with_plan(
                dwellings,
                misaligned_actions,
                plans,
                _heating_plan(),
                obs_buffer,
                False,
            )
        else:
            batch_step(
                dwellings,
                misaligned_actions,
                plans,
                _HEATING_LAYOUT,
                _THERMAL_SIGNAL_TYPES,
                _SETPOINT_BOUNDS,
                obs_buffer,
                False,
            )

    assert bytes(obs_buffer) == before
    assert all(dwelling.telemetry().timestep_index == 0 for dwelling in dwellings)


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_misaligned_non_empty_observation_buffer_is_rejected(use_plan: bool) -> None:
    """Non-empty float64 observation views with misaligned base pointers must
    still be rejected with ValueError before any dwelling steps."""
    from hares._hares import batch_step, batch_step_with_plan

    dwelling = make_dwelling(duration_s=600)
    misaligned_obs = _misaligned_f64_view(len(_OBS_FIELDS))
    before = misaligned_obs.tobytes()

    with pytest.raises(ValueError, match="aligned"):
        if use_plan:
            batch_step_with_plan(
                [dwelling],
                array("d", [21.0]),
                [_plan(dwelling)],
                _heating_plan(),
                misaligned_obs,
                False,
            )
        else:
            batch_step(
                [dwelling],
                array("d", [21.0]),
                [_plan(dwelling)],
                _HEATING_LAYOUT,
                _THERMAL_SIGNAL_TYPES,
                _SETPOINT_BOUNDS,
                misaligned_obs,
                False,
            )

    assert misaligned_obs.tobytes() == before
    assert dwelling.telemetry().timestep_index == 0


def test_observe_into_accepts_empty_misaligned_row_and_rejects_non_empty_misaligned_row() -> None:
    """Single-dwelling observe_into follows the same alignment contract:
    0-element misaligned views succeed and non-empty misaligned views fail."""
    dwelling = make_dwelling(duration_s=600)

    dwelling.observe_into(_plan(dwelling, []), _misaligned_f64_view(0))

    misaligned_row = _misaligned_f64_view(len(_OBS_FIELDS))
    before = misaligned_row.tobytes()
    with pytest.raises(ValueError, match="aligned"):
        dwelling.observe_into(_plan(dwelling), misaligned_row)
    assert misaligned_row.tobytes() == before


def test_batch_step_with_plan_failed_step_keeps_the_last_observation_without_step_dict():
    from hares._hares import batch_step_with_plan

    short, living = make_dwelling(duration_s=120), make_dwelling(duration_s=600)
    dwellings = [short, living]
    plans = [_plan(short), _plan(living)]
    action_plan = _heating_plan()
    buffer = _zero_buffer(2, len(_OBS_FIELDS))

    for _ in range(2):
        rows = batch_step_with_plan(
            dwellings,
            array("d", [21.0, 21.0]),
            plans,
            action_plan,
            buffer,
            False,
        )
        assert all(row["terminated"] is False for row in rows)
    last_observation = bytes(buffer)

    failed, ok = batch_step_with_plan(
        dwellings,
        array("d", [21.0, 21.0]),
        plans,
        action_plan,
        buffer,
        False,
    )

    assert failed["terminated"] is True
    assert "step" not in failed
    assert ok["terminated"] is False
    assert bytes(buffer[: len(_OBS_FIELDS)]) == last_observation[: 8 * len(_OBS_FIELDS)]


def test_batch_step_with_plan_records_the_clamp_count_on_health():
    from hares._hares import batch_step_with_plan

    dwelling = make_dwelling(duration_s=600)
    buffer = _zero_buffer(1, len(_OBS_FIELDS))
    batch_step_with_plan(
        [dwelling],
        array("d", [100.0]),
        [_plan(dwelling)],
        _heating_plan(),
        buffer,
        False,
    )
    assert dwelling.health().clamped_actions == 1, (
        "the planned path records the clamped value on the acting dwelling"
    )


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
@pytest.mark.parametrize("failure_hook", ["step", "update_control", "apply_control"])
def test_batch_step_preserves_a_custom_equipments_original_exception(
    use_plan, failure_hook
):
    """A custom equipment failure ends only its own environment. The row
    carries the exact exception object and its model traceback, and a latched
    failure re-raises that same object on the next batch call."""
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    original = CustomEquipmentFailure("the model failed", 17)
    failing, state = make_raising_custom_equipment_dwelling(
        failure_hook=failure_hook, exception=original
    )
    sibling, _sibling_state = make_raising_custom_equipment_dwelling(seed=1)
    state["fail"] = True
    if failure_hook == "apply_control":
        layout = [("PyRaising", "active_power_w")]
        signal_types = {"PyRaising": "PowerSetpoint"}
        bounds = [(-1_000_000.0, 1_000_000.0)]
    else:
        layout = _HEATING_LAYOUT
        signal_types = _THERMAL_SIGNAL_TYPES
        bounds = _SETPOINT_BOUNDS
    action_plan = ActionPlan(layout, signal_types, bounds)

    def run_step(dwellings, buffer):
        actions = array("d", [21.0] * len(dwellings))
        plans = [_plan(dwelling) for dwelling in dwellings]
        if use_plan:
            return batch_step_with_plan(
                dwellings, actions, plans, action_plan, buffer, True
            )
        return batch_step(
            dwellings,
            actions,
            plans,
            layout,
            signal_types,
            bounds,
            buffer,
            True,
        )

    failed, ok = run_step(
        [failing, sibling], _zero_buffer(2, len(_OBS_FIELDS))
    )
    assert failed["terminated"] is True
    assert failed["step"] is None
    assert failed["info"]["error"] == 1.0
    assert failed["info"]["error_msg"]
    exception = failed["info"]["step_exception"]
    assert exception is original
    assert exception.args == ("the model failed", 17)
    frames = [frame.name for frame in traceback.extract_tb(exception.__traceback__)]
    assert failure_hook in frames, (
        f"the traceback points at the model's {failure_hook} frame: {frames}"
    )

    assert ok["terminated"] is False
    assert ok["step"] is not None
    assert "step_exception" not in ok["info"]

    repeated = run_step([failing], _zero_buffer(1, len(_OBS_FIELDS)))
    assert repeated[0]["info"]["step_exception"] is exception, (
        "a latched custom failure re-raises the same object on every batch call"
    )


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_does_not_reuse_a_queue_time_exception_for_a_step_failure(use_plan):
    """A refused control leaves the run usable. A later model step failure
    carries its own exception, not the exception recorded for the earlier
    whole-batch queue-time refusal."""
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    dwelling, state = make_raising_custom_equipment_dwelling()
    layout = [("PyRaising", "active_power_w")]
    signal_types = {"PyRaising": "PowerSetpoint"}
    bounds = [(-1_000_000.0, 1_000_000.0)]
    actions = array("d", [100.0])
    state["fail_validation"] = True

    with pytest.raises(ValueError, match="control validation failed"):
        if use_plan:
            batch_step_with_plan(
                [dwelling],
                actions,
                [_plan(dwelling)],
                ActionPlan(layout, signal_types, bounds),
                _zero_buffer(1, len(_OBS_FIELDS)),
                True,
            )
        else:
            batch_step(
                [dwelling],
                actions,
                [_plan(dwelling)],
                layout,
                signal_types,
                bounds,
                _zero_buffer(1, len(_OBS_FIELDS)),
                True,
            )

    state["fail_validation"] = False
    state["fail"] = True
    if use_plan:
        rows = batch_step_with_plan(
            [dwelling],
            actions,
            [_plan(dwelling)],
            ActionPlan(layout, signal_types, bounds),
            _zero_buffer(1, len(_OBS_FIELDS)),
            True,
        )
    else:
        rows = batch_step(
            [dwelling],
            actions,
            [_plan(dwelling)],
            layout,
            signal_types,
            bounds,
            _zero_buffer(1, len(_OBS_FIELDS)),
            True,
        )

    exception = rows[0]["info"]["step_exception"]
    assert isinstance(exception, CustomEquipmentFailure)
    assert exception.args == ("the model failed", 17)
    assert "step" in [frame.name for frame in traceback.extract_tb(exception.__traceback__)]


def _make_apply_failure_dwelling(
    *,
    terminal_exception: CustomEquipmentFailure | None = None,
    control_exception: CustomEquipmentFailure | None = None,
):
    """A dwelling whose second control validation and optional step fail."""
    from hares import (
        ControlCapabilities,
        CoreOutput,
        CustomEquipment,
        EndUse,
        EquipmentDescriptor,
    )

    state = {"validation_calls": 0, "fail_step": False}

    class ApplyFailure(CustomEquipment):
        def descriptor(self) -> EquipmentDescriptor:
            return EquipmentDescriptor(
                name="PyApplyFailure",
                end_use=EndUse.OTHER,
                equipment_type="PyApplyFailure",
                control_capabilities=ControlCapabilities.POWER_SETPOINT,
            )

        def validate_control(self, signal) -> None:
            state["validation_calls"] += 1
            if state["validation_calls"] == 2:
                raise control_exception or CustomEquipmentFailure("control apply failed", 29)

        def apply_control(self, signal) -> None:
            pass

        def step(self, env, dt_s, ports) -> CoreOutput:
            if state["fail_step"]:
                raise terminal_exception or CustomEquipmentFailure("the model failed", 17)
            return CoreOutput()

    dwelling = make_dwelling(duration_s=600)
    dwelling.add_custom_equipment(ApplyFailure())
    return dwelling, state


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_does_not_reuse_an_apply_time_exception_for_a_step_failure(use_plan):
    """A control hook that fails on its second call gets past queue-time
    validation and fails during apply. The next call's step failure carries
    its own exception on both the whole-batch legacy and per-row planned paths."""
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    dwelling, state = _make_apply_failure_dwelling()
    layout = [("PyApplyFailure", "active_power_w")]
    signal_types = {"PyApplyFailure": "PowerSetpoint"}
    bounds = [(-1_000_000.0, 1_000_000.0)]

    def run_step():
        if use_plan:
            return batch_step_with_plan(
                [dwelling],
                array("d", [100.0]),
                [_plan(dwelling)],
                ActionPlan(layout, signal_types, bounds),
                _zero_buffer(1, len(_OBS_FIELDS)),
                True,
            )
        return batch_step(
            [dwelling],
            array("d", [100.0]),
            [_plan(dwelling)],
            layout,
            signal_types,
            bounds,
            _zero_buffer(1, len(_OBS_FIELDS)),
            True,
        )

    if use_plan:
        apply_failure = run_step()[0]["info"]["step_exception"]
        assert apply_failure.args == ("control apply failed", 29)
    else:
        with pytest.raises(ValueError, match="control apply failed"):
            run_step()

    state["fail_step"] = True
    exception = run_step()[0]["info"]["step_exception"]
    assert exception.args == ("the model failed", 17)
    assert "step" in [frame.name for frame in traceback.extract_tb(exception.__traceback__)]


@pytest.mark.parametrize("terminal_kind", ["native", "custom"])
def test_planned_batch_scopes_control_failures_from_terminal_exceptions(terminal_kind):
    """A control failure on an already-ended run carries its own object
    without replacing the exception the ended run latched."""
    from hares._hares import (
        ActionPlan,
        HaresCallbackError,
        HaresSimulationError,
        batch_step_with_plan,
    )

    terminal_exception = CustomEquipmentFailure("terminal step failed", 31)
    control_exception = CustomEquipmentFailure("control apply failed", 29)
    dwelling, state = _make_apply_failure_dwelling(
        terminal_exception=terminal_exception,
        control_exception=control_exception,
    )
    layout = [("PyApplyFailure", "active_power_w")]
    signal_types = {"PyApplyFailure": "PowerSetpoint"}
    bounds = [(-1_000_000.0, 1_000_000.0)]
    action_plan = ActionPlan(layout, signal_types, bounds)

    def run_step(actions):
        return batch_step_with_plan(
            [dwelling],
            actions,
            [_plan(dwelling)],
            action_plan,
            _zero_buffer(1, len(_OBS_FIELDS)),
            True,
        )

    if terminal_kind == "native":

        def fail_callback(info, batch) -> None:
            raise RuntimeError("native callback failed")

        dwelling.attach_callback("frame", fail_callback)
        dwelling.step()
        with pytest.raises(HaresCallbackError, match="native callback failed"):
            dwelling.finish()
    else:
        state["fail_step"] = True
        assert run_step(None)[0]["info"]["step_exception"] is terminal_exception
        state["validation_calls"] = 0

    control_failure = run_step(array("d", [100.0]))[0]["info"]["step_exception"]
    assert control_failure is control_exception

    latched = run_step(None)[0]["info"]["step_exception"]
    if terminal_kind == "native":
        assert isinstance(latched, HaresSimulationError)
        assert "native callback failed" in str(latched)
    else:
        assert latched is terminal_exception


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_maps_a_native_step_failure_to_its_step_exception(use_plan):
    """A native (non-custom) step failure carries the same mapped Python
    exception the single-dwelling path raises under
    ``info["step_exception"]``: stepping past the configured end is a
    ``HaresSimulationError``, and the row's ``error_msg`` is its message."""
    from hares._hares import HaresSimulationError, batch_step, batch_step_with_plan

    short = make_dwelling(duration_s=120)
    living = make_dwelling(duration_s=600)
    buffer = _zero_buffer(2, len(_OBS_FIELDS))
    plans = [_plan(short), _plan(living)]
    actions = array("d", [21.0, 21.0])
    plan = _heating_plan()

    for _ in range(2):
        if use_plan:
            batch_step_with_plan([short, living], actions, plans, plan, buffer, True)
        else:
            batch_step(
                [short, living],
                actions,
                plans,
                _HEATING_LAYOUT,
                _THERMAL_SIGNAL_TYPES,
                _SETPOINT_BOUNDS,
                buffer,
                True,
            )

    if use_plan:
        rows = batch_step_with_plan([short, living], actions, plans, plan, buffer, True)
    else:
        rows = batch_step(
            [short, living],
            actions,
            plans,
            _HEATING_LAYOUT,
            _THERMAL_SIGNAL_TYPES,
            _SETPOINT_BOUNDS,
            buffer,
            True,
        )

    failed, ok = rows
    assert failed["terminated"] is True
    exception = failed["info"]["step_exception"]
    assert isinstance(exception, HaresSimulationError), (
        f"the native failure maps to the single-dwelling path's exception: {exception!r}"
    )
    assert str(exception) == failed["info"]["error_msg"]
    assert ok["terminated"] is False
    assert "step_exception" not in ok["info"]


def test_batch_step_keeps_the_health_policy_exception_for_a_clamp_limit():
    """The legacy batch apply records the clamp count through the same
    health-policy mapping the single-dwelling path uses, so a crossing raises
    HaresHealthPolicyError, not a bare ValueError."""
    from hares import HealthPolicy, SimulationConfig
    from hares._hares import HaresHealthPolicyError, batch_step

    config = SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=600,
        time_res=60,
        health_policy=HealthPolicy(max_clamped_actions=0),
    )
    dwelling = make_dwelling(duration_s=600, sim_config=config)
    with pytest.raises(HaresHealthPolicyError):
        batch_step(
            [dwelling],
            array("d", [100.0]),
            [_plan(dwelling)],
            _HEATING_LAYOUT,
            _THERMAL_SIGNAL_TYPES,
            _SETPOINT_BOUNDS,
            _zero_buffer(1, len(_OBS_FIELDS)),
            False,
        )


def test_observation_plan_exposes_field_units() -> None:
    """The plan reports each field's SI unit symbol in plan order, the same
    vocabulary the catalogue uses, so a caller can label every column
    without re-deriving it from the field name."""
    dwelling = make_dwelling(duration_s=600)
    plan = _plan(
        dwelling,
        [
            "outdoor_temp",
            "total_power_w",
            "conditioned_living_air_temp_c",
            "islanded",
            "aux_strip_frac",
            "gas_power_w",
        ],
    )
    assert plan.fields == [
        "outdoor_temp",
        "total_power_w",
        "conditioned_living_air_temp_c",
        "islanded",
        "aux_strip_frac",
        "gas_power_w",
    ]
    assert plan.field_units == ["C", "W", "C", "bool", "fraction", "W"]


def test_observe_into_reads_the_expanded_si_channels() -> None:
    """The expanded channels resolve and read: the step-derived ones are NaN
    before the first step and finite after, an absent end use is exactly
    0.0, and the fixture's lack of electric backup makes aux_strip_frac
    NaN."""
    import math

    dwelling = make_dwelling(duration_s=600)
    fields = [
        "gas_power_w",
        "conditioned_living_air_temp_c",
        "aux_strip_frac",
        "heat_flow[wall]",
        "end_use_electric_w[spa_heater]",
        "end_use_fuel_w[spa_heater]",
    ]
    plan = _plan(dwelling, fields)

    before = array("d", bytes(8 * len(fields)))
    dwelling.observe_into(plan, before)
    assert all(math.isnan(v) for v in before), "step 0 is the all-NaN row"

    dwelling.step()
    after = array("d", bytes(8 * len(fields)))
    dwelling.observe_into(plan, after)
    assert math.isfinite(after[0]), "gas_power_w is finite after a step"
    assert math.isfinite(after[1]), "the conditioned living-air channel is finite"
    assert math.isfinite(after[3]), "heat_flow[wall] is finite after a step"
    assert math.isnan(after[2]), "no electric backup hardware: aux_strip_frac is NaN"
    assert after[4] == 0.0, "an absent end use reads exactly 0.0"
    assert after[5] == 0.0, "an absent end use reads exactly 0.0"


def test_observation_plan_rejects_an_unknown_end_use() -> None:
    dwelling = make_dwelling(duration_s=600)
    with pytest.raises(RuntimeError, match="unknown end use"):
        _plan(dwelling, ["end_use_electric_w[not_an_end_use]"])


def test_observation_plan_rejects_an_unknown_mass_node() -> None:
    dwelling = make_dwelling(duration_s=600)
    with pytest.raises(RuntimeError, match="unknown RC mass node"):
        _plan(dwelling, ["mass_node_temp[999999]"])


# ---------------------------------------------------------------------------
# The assembled loop: one real PV+battery home carrying the zone metadata,
# the expanded SI observation vocabulary, the expanded action vocabulary and
# the checkpoint restore semantics together, through the production entry
# points only.
#
# The vector-environment test imports numpy: a base dependency of the
# package, and the one dependency VecDwellingGymEnv needs. The tests below
# still pass their buffers as stdlib ``array.array('d')``, the same
# protocol a numpy array exposes.
# ---------------------------------------------------------------------------

# The PV+battery example home resolves two zones (the conditioned Indoor
# zone and the unconditioned attic) and carries a gas furnace, an electric
# resistance water heater and a battery, so one dwelling reaches every
# surface the assembled loop exercises. The battery's bms_mode is the
# declaration its HPXML omits (a construction error without it); the bare
# "Manual" makes the battery follow the queued PowerSetpoint, so the SOC
# window is observable in its telemetry.
_ASSEMBLED_HPXML = ROOT / "data" / "examples" / "pv_battery_example.xml"
_ASSEMBLED_OVERRIDES = {"Battery": {"bms_mode": "Manual"}}
_ASSEMBLED_BATTERY = "Battery"
_ASSEMBLED_HEATER = "Electric Resistance Water Heater"
# Node 1000 is one of the fixture's assembled non-air RC mass nodes (the
# ids are assembly-stable per fixture); a plan naming a node the network
# does not carry fails closed at build, so a fixture change cannot pass
# silently.
_ASSEMBLED_FIELDS = [
    "gas_power_w",
    "conditioned_living_air_temp_c",
    "mass_node_temp[1000]",
    "aux_strip_frac",
    "ev_connected",
    "ev_connected_soc",
    "end_use_electric_w[battery]",
    "end_use_fuel_w[hvac_heating]",
    "heat_flow[wall]",
    "total_power_w",
]


def _assembled_sim_config() -> SimulationConfig:
    from hares import SimulationConfig

    return SimulationConfig(
        start_time="2019-07-01T12:00:00",
        duration=5400,
        time_res=900,
        master_seed=42,
    )


def _assembled_dwelling(bldg_id: int = 1, *, with_ev: bool = True):
    """The assembled PV+battery home, built and initialized over the shared
    inputs. The Manual-driver EV joins by default, so the EV connection
    channels have hardware to read; its departure follows the schedule."""
    from hares import Dwelling

    dwelling = Dwelling.from_hpxml(
        str(_ASSEMBLED_HPXML),
        str(SCHEDULE),
        str(WEATHER),
        config=_assembled_sim_config(),
        defaults=str(HARES_DEFAULTS),
        bldg_id=bldg_id,
        overrides=_ASSEMBLED_OVERRIDES,
    )
    dwelling.initialize()
    if with_ev:
        from hares import EV, EvDriverMode

        dwelling.add_ev(
            EV(
                "EV1",
                capacity_j=270000000,
                max_charging_power_w=7200,
                initial_soc=0.5,
                battery_temp_c=20.0,
                driver_mode=EvDriverMode.Manual,
            )
        )
    return dwelling


def _assembled_equipment_soc(dwelling, name: str = _ASSEMBLED_BATTERY) -> float:
    """The equipment's physical SOC, read from its own telemetry."""
    for equipment in dwelling.equipment():
        if equipment.name == name:
            soc = equipment.telemetry()["soc"]
            assert soc is not None
            return float(soc)
    raise AssertionError(f"{name!r} is not in the assembled dwelling's roster")


def test_assembled_zone_metadata_agrees_across_every_read_back():
    """One assembled home, four read-backs: the resolved model, the
    blueprint's validation, the live env and the telemetry all report the
    same conditioned and unconditioned zones in ascending zone-id order."""
    from hares import DwellingBlueprint

    blueprint = DwellingBlueprint.from_hpxml(
        str(_ASSEMBLED_HPXML),
        str(SCHEDULE),
        str(WEATHER),
        config=_assembled_sim_config(),
        defaults=str(HARES_DEFAULTS),
        overrides=_ASSEMBLED_OVERRIDES,
    )
    validated = blueprint.validate()
    dwelling = _assembled_dwelling()
    model = dwelling.resolved_model()

    signature = [
        (zone["id"], zone["zone_type"], zone["is_conditioned"])
        for zone in model["zones"]
    ]
    assert signature == [
        (1, "Conditioned", True),
        (2, "Attic", False),
    ]
    assert [dict(zone) for zone in validated["zones"]] == [
        dict(zone) for zone in model["zones"]
    ]
    assert [
        (zone["id"], zone["zone_type"], zone["is_conditioned"])
        for zone in dwelling.latest_env()["zones"]
    ] == signature

    zones = dwelling.telemetry().zone()
    assert zones["ids"] == [1, 2]
    assert zones["zone_types"] == ["Conditioned", "Attic"]
    assert zones["is_conditioned"] == [True, False]


def test_assembled_loop_dispatches_the_expanded_signal_vocabulary():
    """A multi-step loop drives every expanded action signal through the
    real precompiled plans: the battery's narrowed SOC window and reactive
    var, and the water heater's mode overrides and demand-response levels
    built from the canonical integer codes. Every step dispatches without
    a rejection, advances the clock, and leaves the expanded SI channels
    finite where the fixture has hardware."""
    import math

    from hares import DRLevel, Mode
    from hares._hares import ActionPlan, batch_step_with_plan

    dwelling = _assembled_dwelling()
    # Drain construction notices so each dispatched step's warning_count
    # catches any dispatch-time control rejection.
    dwelling.take_warnings()
    plan = dwelling.observation_plan(list(_ASSEMBLED_FIELDS))
    # Each assembled field carries its declared SI unit, in plan order.
    assert plan.field_units == [
        "W",
        "C",
        "C",
        "fraction",
        "bool",
        "fraction",
        "W",
        "W",
        "W",
        "W",
    ]
    battery_mode_plan = ActionPlan(
        [
            (_ASSEMBLED_BATTERY, "active_power_w"),
            (_ASSEMBLED_BATTERY, "min_soc"),
            (_ASSEMBLED_BATTERY, "max_soc"),
            (_ASSEMBLED_HEATER, "mode"),
        ],
        {_ASSEMBLED_BATTERY: "PowerSetpoint", _ASSEMBLED_HEATER: "ModeOverride"},
        [(-1.0e6, 1.0e6), (0.0, 1.0), (0.0, 1.0), (-1.0, 12.0)],
    )
    var_level_plan = ActionPlan(
        [(_ASSEMBLED_BATTERY, "var"), (_ASSEMBLED_HEATER, "level")],
        {_ASSEMBLED_BATTERY: "ReactiveSetpoint", _ASSEMBLED_HEATER: "DemandResponse"},
        [(-1.0e6, 1.0e6), (0.0, 4.0)],
    )

    # The canonical codes are the loop's own action values: dispatching
    # them through the plan is what pins the codes against the engine's
    # operating-mode vocabulary.
    assert Mode.Defrost.code == 3
    assert Mode.Standby.code == 4
    assert DRLevel.GridEmergency.code == 4
    assert DRLevel.Normal.code == 0

    loop = [
        (battery_mode_plan, [-1000.0, 0.2, 0.8, float(Mode.Defrost.code)]),
        (var_level_plan, [250.0, float(DRLevel.GridEmergency.code)]),
        (battery_mode_plan, [-1000.0, 0.2, 0.8, float(Mode.Standby.code)]),
        (battery_mode_plan, [-1000.0, 0.2, 0.8, float(ActionPlan.MODE_RELEASE)]),
        (var_level_plan, [0.0, float(DRLevel.Normal.code)]),
    ]
    buffer = _zero_buffer(1, len(_ASSEMBLED_FIELDS))
    for step_index, (action_plan, actions) in enumerate(loop):
        rows = batch_step_with_plan(
            [dwelling], array("d", actions), [plan], action_plan, buffer, True
        )
        row = rows[0]
        assert row["info"].get("error_msg") is None, (step_index, row["info"])
        assert row["info"]["warning_count"] == 0, (step_index, row["info"])
        assert "control apply failed" not in " ".join(row["info"].get("warnings", ())), (
            step_index,
            row["info"],
        )
        assert row["step"] is not None
        assert dwelling.telemetry().timestep_index == step_index + 1

    # The EV reads through the connection channels: the fixture's EV is
    # home and plugged in across the loop's window, so the connected-only
    # SOC is the EV's own physical SOC.
    values = dict(zip(_ASSEMBLED_FIELDS, buffer, strict=True))
    assert values["ev_connected"] == 1.0
    assert 0.0 <= values["ev_connected_soc"] <= 1.0
    assert values["ev_connected_soc"] == _assembled_equipment_soc(dwelling, "EV1")
    # The fixture has hardware for the rest: the furnace's fuel pathway,
    # the battery's end use, the envelope's wall flow and the state-backed
    # temperatures all read finite after the loop.
    for field in (
        "gas_power_w",
        "conditioned_living_air_temp_c",
        "mass_node_temp[1000]",
        "end_use_electric_w[battery]",
        "end_use_fuel_w[hvac_heating]",
        "heat_flow[wall]",
    ):
        assert math.isfinite(values[field]), field


def test_assembled_loop_rejects_bad_actions_without_touching_the_dwelling():
    """Mid-loop, an inverted SOC window and a fractional mode are both
    refused atomically: the call raises, the observation buffer keeps its
    bytes and the dwelling's clock does not move, and the loop continues
    from the same state afterwards."""
    from hares import Mode
    from hares._hares import ActionPlan, batch_step_with_plan

    dwelling = _assembled_dwelling()
    plan = dwelling.observation_plan(list(_ASSEMBLED_FIELDS))
    action_plan = ActionPlan(
        [
            (_ASSEMBLED_BATTERY, "active_power_w"),
            (_ASSEMBLED_BATTERY, "min_soc"),
            (_ASSEMBLED_BATTERY, "max_soc"),
            (_ASSEMBLED_HEATER, "mode"),
        ],
        {_ASSEMBLED_BATTERY: "PowerSetpoint", _ASSEMBLED_HEATER: "ModeOverride"},
        [(-1.0e6, 1.0e6), (0.0, 1.0), (0.0, 1.0), (-1.0, 12.0)],
    )
    buffer = _zero_buffer(1, len(_ASSEMBLED_FIELDS))

    def dispatch(actions):
        return batch_step_with_plan(
            [dwelling], array("d", actions), [plan], action_plan, buffer, True
        )

    dispatch([-1000.0, 0.2, 0.8, float(Mode.Defrost.code)])
    frozen = bytes(buffer)
    clock = dwelling.telemetry().timestep_index

    with pytest.raises(ValueError, match="must be < max_soc"):
        dispatch([-1000.0, 0.9, 0.2, 3.0])
    with pytest.raises(ValueError, match="must be an exact integer"):
        dispatch([-1000.0, 0.2, 0.8, 2.5])

    assert bytes(buffer) == frozen
    assert dwelling.telemetry().timestep_index == clock

    rows = dispatch([-1000.0, 0.2, 0.8, float(Mode.Defrost.code)])
    assert rows[0]["info"].get("error_msg") is None
    assert dwelling.telemetry().timestep_index == clock + 1


def test_assembled_vec_env_rows_match_the_caller_buffer_bitwise():
    """VecDwellingGymEnv steps its assembled dwellings through the
    extension's precompiled plan path, and every returned observation row
    is bitwise the read a caller-owned buffer produces through its own
    ObservationPlan for the same dwelling at the same step."""
    import struct
    from datetime import timedelta

    import numpy as np

    from hares.rl import VecDwellingGymEnv
    from hares.rl.gym_env import observation_field_bounds

    dwellings = [
        _assembled_dwelling(bldg_id=1, with_ev=True),
        _assembled_dwelling(bldg_id=2, with_ev=True),
    ]
    env = VecDwellingGymEnv(
        dwellings=dwellings,
        observation_fields=list(_ASSEMBLED_FIELDS),
        action_space_config={_ASSEMBLED_BATTERY: ["active_power_w", "min_soc", "max_soc"]},
        reward_fn=lambda ctx: -ctx["total_power_w"],
        episode_length=timedelta(hours=1),
    )
    env.reset(seed=0)
    # The env's action layout is sorted, so the columns run
    # active_power_w, max_soc, min_soc in that order.
    actions = np.array([[-1000.0, 0.8, 0.2], [500.0, 0.9, 0.1]], dtype=np.float64)
    plans = [dwelling.observation_plan(list(_ASSEMBLED_FIELDS)) for dwelling in dwellings]
    for _ in range(2):
        obs, _, _, _, _ = env.step(actions)
        for index, dwelling in enumerate(dwellings):
            mine = array("d", bytes(8 * len(_ASSEMBLED_FIELDS)))
            dwelling.observe_into(plans[index], mine)
            assert [
                struct.pack("<d", float(value)) for value in obs[index]
            ] == [struct.pack("<d", value) for value in mine], (
                f"env {index}'s observation row is not the plan's own read"
            )
            for field, value in zip(_ASSEMBLED_FIELDS, obs[index], strict=True):
                if np.isfinite(value):
                    low, high = observation_field_bounds(field)
                    assert low <= value <= high, (field, value, low, high)


def test_assembled_checkpoint_restore_reports_nan_until_the_next_step():
    """The dwelling checkpoint keeps its wire version and fails closed:
    after a restore the step- and port-derived channels read NaN until the
    next completed step, the state-backed channels stay valid, and the
    battery's narrowed SOC window still clamps a hard discharge exactly on
    its floor."""
    import json
    import math

    from hares._hares import ActionPlan, batch_step_with_plan

    dwelling = _assembled_dwelling()
    plan = dwelling.observation_plan(list(_ASSEMBLED_FIELDS))
    step_derived = [
        "gas_power_w",
        "end_use_electric_w[battery]",
        "end_use_fuel_w[hvac_heating]",
        "heat_flow[wall]",
    ]
    state_backed = ["conditioned_living_air_temp_c", "mass_node_temp[1000]"]

    def observe():
        row = array("d", bytes(8 * len(_ASSEMBLED_FIELDS)))
        dwelling.observe_into(plan, row)
        return dict(zip(_ASSEMBLED_FIELDS, row, strict=True))

    windowed_plan = ActionPlan(
        [
            (_ASSEMBLED_BATTERY, "active_power_w"),
            (_ASSEMBLED_BATTERY, "min_soc"),
            (_ASSEMBLED_BATTERY, "max_soc"),
        ],
        {_ASSEMBLED_BATTERY: "PowerSetpoint"},
        [(-1.0e6, 1.0e6), (0.0, 1.0), (0.0, 1.0)],
    )
    unbounded_plan = ActionPlan(
        [(_ASSEMBLED_BATTERY, "active_power_w")],
        {_ASSEMBLED_BATTERY: "PowerSetpoint"},
        [(-1.0e6, 1.0e6)],
    )

    def dispatch_battery(actions, action_plan):
        return batch_step_with_plan(
            [dwelling],
            array("d", actions),
            [plan],
            action_plan,
            _zero_buffer(1, len(_ASSEMBLED_FIELDS)),
            False,
        )

    floor = _assembled_equipment_soc(dwelling) - 0.05
    dispatch_battery([-1000.0, floor, 1.0], windowed_plan)
    row = observe()
    for field in step_derived:
        assert math.isfinite(row[field]), field

    checkpoint = dwelling.save_checkpoint()
    assert json.loads(checkpoint)["format_version"] == 36

    # Move the pack without naming any bounds, then restore. The hard
    # discharge after the restore is unbounded too: landing on the saved
    # floor proves the checkpoint restored the window rather than the call
    # supplying it again.
    dispatch_battery([-6000.0], unbounded_plan)
    dwelling.restore_state(checkpoint)
    row = observe()
    for field in step_derived:
        assert math.isnan(row[field]), f"{field} must fail closed after the restore"
    for field in state_backed:
        assert math.isfinite(row[field]), field

    # The next step makes the diagnostics valid again, and the battery's
    # restored window governs an unbounded hard discharge exactly on min_soc.
    rows = dispatch_battery([-6000.0], unbounded_plan)
    assert rows[0]["info"].get("error_msg") is None
    row = observe()
    for field in step_derived:
        assert math.isfinite(row[field]), field
    assert _assembled_equipment_soc(dwelling) == floor


_RESERVED_LAYOUT = [
    ("@plug_loads", "multiplier"),
    ("@appliances", "multiplier"),
    ("@water_heaters", "multiplier"),
    ("@occupancy", "occupancy_multiplier"),
    ("@natural_ventilation", "open_fraction"),
]
_RESERVED_SIGNAL_TYPES = {
    "@plug_loads": "UsageMultiplier",
    "@appliances": "UsageMultiplier",
    "@water_heaters": "UsageMultiplier",
    "@occupancy": "OccupancyMultiplier",
    "@natural_ventilation": "NaturalVentilationOpenFraction",
}
_RESERVED_BOUNDS = [
    (0.0, 10.0),
    (0.0, 10.0),
    (0.0, 10.0),
    (0.0, 10.0),
    (-1.0, 1.0),
]


def _reserved_plan():
    from hares._hares import ActionPlan

    return ActionPlan(_RESERVED_LAYOUT, dict(_RESERVED_SIGNAL_TYPES), _RESERVED_BOUNDS)


def test_action_plan_exposes_nat_vent_release_and_reserved_vocabulary():
    from hares._hares import ActionPlan

    assert ActionPlan.MODE_RELEASE == -1.0
    assert ActionPlan.NAT_VENT_RELEASE == -1.0
    plan = _reserved_plan()
    assert plan.n_actions == len(_RESERVED_LAYOUT)

    with pytest.raises(ValueError, match="unknown reserved target"):
        ActionPlan([("@bogus", "multiplier")], {"@bogus": "UsageMultiplier"}, [(0.0, 1.0)])
    with pytest.raises(ValueError, match="requires signal type"):
        ActionPlan(
            [("@occupancy", "occupancy_multiplier")],
            {"@occupancy": "UsageMultiplier"},
            [(0.0, 1.0)],
        )
    with pytest.raises(ValueError, match="unsupported UsageMultiplier field"):
        ActionPlan(
            [("@plug_loads", "not_a_field")],
            {"@plug_loads": "UsageMultiplier"},
            [(0.0, 1.0)],
        )
    with pytest.raises(ValueError, match="natural_ventilation"):
        ActionPlan(
            [("@natural_ventilation", "open_fraction")],
            {"@natural_ventilation": "NaturalVentilationOpenFraction"},
            [(-0.5, 1.0)],
        )
    with pytest.raises(ValueError, match="non-negative"):
        ActionPlan(
            [("@plug_loads", "multiplier")],
            {"@plug_loads": "UsageMultiplier"},
            [(-0.1, 2.0)],
        )


def test_batch_step_five_column_matrix_scales_loads_and_windows():
    from hares._hares import batch_step_with_plan

    fields = [
        "end_use_electric_w[plug_loads]",
        "end_use_electric_w[other]",
        "heat_flow[natural_ventilation]",
    ]
    from hares import NaturalVentilationConfig

    plan = _reserved_plan()
    start = "2019-01-01T12:00:00"
    ventilation = NaturalVentilationConfig(
        mode="forced_open", open_fraction=0.5, close_on_hvac=False
    )

    baseline = make_dwelling(
        duration_s=600, start_time=start, natural_ventilation=ventilation
    )
    control = make_dwelling(
        duration_s=600, start_time=start, natural_ventilation=ventilation
    )
    baseline_buffer = _zero_buffer(1, len(fields))
    control_buffer = _zero_buffer(1, len(fields))
    baseline_rows = batch_step_with_plan(
        [baseline],
        array("d", [1.0, 1.0, 1.0, 1.0, -1.0]),
        [_plan(baseline, fields)],
        plan,
        baseline_buffer,
        False,
    )
    control_rows = batch_step_with_plan(
        [control],
        array("d", [2.0, 2.0, 1.0, 1.5, 1.0]),
        [_plan(control, fields)],
        plan,
        control_buffer,
        False,
    )
    assert baseline_rows[0]["info"]["warning_count"] == 0
    assert control_rows[0]["info"]["warning_count"] == 0
    assert control.occupancy_multiplier == 1.5
    assert control.natural_ventilation_open_fraction_override == 1.0
    assert baseline.natural_ventilation_open_fraction_override is None
    base_values = list(baseline_buffer)
    control_values = list(control_buffer)
    assert base_values[0] > 0.0 and control_values[0] == base_values[0] * 2.0
    assert base_values[1] > 0.0 and control_values[1] == base_values[1] * 2.0
    assert abs(control_values[2]) > abs(base_values[2])


def test_batch_step_water_heater_group_scales_the_draw_flow():
    from hares._hares import ActionPlan, batch_step_with_plan

    plan = ActionPlan(
        [("@water_heaters", "multiplier")],
        {"@water_heaters": "UsageMultiplier"},
        [(0.0, 10.0)],
    )
    start = "2019-01-01T10:00:00"
    baseline = make_dwelling(duration_s=600, start_time=start)
    controlled = make_dwelling(duration_s=600, start_time=start)
    buffer = _zero_buffer(1, len(_OBS_FIELDS))
    for dwelling, action in ((baseline, 1.0), (controlled, 2.0)):
        rows = batch_step_with_plan(
            [dwelling],
            array("d", [action]),
            [_plan(dwelling)],
            plan,
            buffer,
            False,
        )
        assert rows[0]["info"]["warning_count"] == 0
    baseline_draw = next(
        eq.telemetry()["draw_flow_rate_kg_s"]
        for eq in baseline.equipment()
        if "Water Heater" in eq.name
    )
    controlled_draw = next(
        eq.telemetry()["draw_flow_rate_kg_s"]
        for eq in controlled.equipment()
        if "Water Heater" in eq.name
    )
    assert baseline_draw > 0.0
    assert controlled_draw == baseline_draw * 2.0


@pytest.mark.parametrize("use_plan", [False, True], ids=["legacy", "planned"])
def test_batch_step_natural_ventilation_release_and_invalid_negative(use_plan):
    from hares._hares import ActionPlan, batch_step, batch_step_with_plan

    layout = [("@natural_ventilation", "open_fraction")]
    signal_types = {"@natural_ventilation": "NaturalVentilationOpenFraction"}
    bounds = [(-1.0, 1.0)]
    plan = ActionPlan(layout, signal_types, bounds)
    fields = ["heat_flow[natural_ventilation]"]
    start = "2019-07-01T12:00:00"

    def run(dwelling, buffer, value):
        if use_plan:
            return batch_step_with_plan(
                [dwelling],
                array("d", [value]),
                [_plan(dwelling, fields)],
                plan,
                buffer,
                False,
            )
        return batch_step(
            [dwelling],
            array("d", [value]),
            [_plan(dwelling, fields)],
            layout,
            signal_types,
            bounds,
            buffer,
            False,
        )

    baseline = make_dwelling(duration_s=600, start_time=start)
    baseline_buffer = _zero_buffer(1, len(fields))
    run(baseline, baseline_buffer, -1.0)
    assert baseline.telemetry().timestep_index == 1

    released = make_dwelling(duration_s=600, start_time=start)
    released.set_natural_ventilation_open_fraction_override(0.4)
    released_buffer = _zero_buffer(1, len(fields))
    rows = run(released, released_buffer, -1.0)
    assert rows[0]["info"]["warning_count"] == 0
    assert released.natural_ventilation_open_fraction_override is None
    assert released.health().clamped_actions == 0
    assert released_buffer.tobytes() == baseline_buffer.tobytes()

    invalid = make_dwelling(duration_s=600, start_time=start)
    invalid.set_natural_ventilation_open_fraction_override(0.4)
    invalid_buffer = _zero_buffer(1, len(fields))
    before = bytes(invalid_buffer)
    with pytest.raises(ValueError, match="only accepted negative value is -1"):
        run(invalid, invalid_buffer, -0.5)
    assert invalid.natural_ventilation_open_fraction_override == 0.4
    assert invalid.telemetry().timestep_index == 0
    assert invalid.health().clamped_actions == 0
    assert bytes(invalid_buffer) == before


def test_batch_step_reserved_targets_expand_heterogeneous_roster_and_empty_group():
    from hares import (
        DwellingBlueprint,
        EndUse,
        IndirectTank,
        ProtocolBridge,
        SimulationConfig,
    )
    from hares._hares import ActionPlan, batch_step_with_plan

    def build(*, indirect: bool, plug_loads: bool = True):
        bp = DwellingBlueprint.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T10:00:00",
                duration=600,
                time_res=60,
                master_seed=0,
            ),
        )
        if indirect:
            bp.remove_equipment_by_end_use([EndUse.WATER_HEATING])
            bp.add_equipment(
                IndirectTank(
                    "AutoIndirect",
                    autosize=True,
                    zone_id=1,
                    hx_ua_w_per_k=150.0,
                    avg_water_draw_l_per_day=200.0,
                )
            )
        if not plug_loads:
            bp.remove_equipment_by_end_use([EndUse.PLUG_LOADS])
        dwelling = bp.build()
        dwelling.initialize()
        dwelling.add_protocol_bridge(ProtocolBridge("Bridge"))
        return dwelling

    baseline = build(indirect=True)
    controlled = build(indirect=True)
    assert controlled.usage_group_targets("@water_heaters") == ["AutoIndirect"]
    for group in ("@plug_loads", "@appliances", "@water_heaters"):
        assert "Bridge" not in controlled.usage_group_targets(group)

    plan = ActionPlan(
        [("@water_heaters", "multiplier")],
        {"@water_heaters": "UsageMultiplier"},
        [(0.0, 10.0)],
    )
    buffer = _zero_buffer(1, len(_OBS_FIELDS))
    for dwelling, multiplier in ((baseline, 1.0), (controlled, 2.0)):
        rows = batch_step_with_plan(
            [dwelling], array("d", [multiplier]), [_plan(dwelling)], plan, buffer, False
        )
        assert rows[0]["info"]["warning_count"] == 0
    base_draw = next(
        eq.telemetry()["draw_flow_rate_kg_s"]
        for eq in baseline.equipment()
        if eq.name == "AutoIndirect"
    )
    scaled_draw = next(
        eq.telemetry()["draw_flow_rate_kg_s"]
        for eq in controlled.equipment()
        if eq.name == "AutoIndirect"
    )
    assert base_draw > 0.0
    assert scaled_draw == base_draw * 2.0

    empty_baseline = build(indirect=False, plug_loads=False)
    empty_control = build(indirect=False, plug_loads=False)
    assert empty_control.usage_group_targets("@plug_loads") == []
    plug_plan = ActionPlan(
        [("@plug_loads", "multiplier")],
        {"@plug_loads": "UsageMultiplier"},
        [(0.0, 10.0)],
    )
    fields = ["total_power_w", "gas_power_w"]
    base_buffer = _zero_buffer(1, len(fields))
    control_buffer = _zero_buffer(1, len(fields))
    for dwelling, multiplier, out in (
        (empty_baseline, 1.0, base_buffer),
        (empty_control, 2.0, control_buffer),
    ):
        rows = batch_step_with_plan(
            [dwelling],
            array("d", [multiplier]),
            [_plan(dwelling, fields)],
            plug_plan,
            out,
            False,
        )
        assert rows[0]["info"]["warning_count"] == 0
    assert base_buffer.tobytes() == control_buffer.tobytes()
