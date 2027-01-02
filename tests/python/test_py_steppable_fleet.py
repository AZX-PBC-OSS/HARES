"""Tests for SteppableFleet scalar stepping, snapshot/restore, and concurrency."""

from __future__ import annotations

import math
import struct
import sys
import threading
from typing import Any, cast

import pytest
from conftest import (
    HARES_DEFAULTS,
    SCHEDULE,
    WEATHER,
    multizone_hpxml,
    multizone_manifest,
)
from steppable_fleet_helpers import (
    BASE_HPXML,
    BEOPT_HPXML,
    BEOPT_SCHEDULE,
    DENVER_EPW,
    EXAMPLES,
    PACKAGED_DEFAULTS,
    ROOT,
    step_keys,
)

from hares import (
    ControlSignal,
    DwellingConfig,
    FleetMemoryUsage,
    ParsedHpxml,
    ProcessMemory,
    SimulationConfig,
    SteppableFleet,
)
from hares._hares import HaresSimulationError
from hares._hares_types import FleetStepEntry, PhysicsProfileName

# A probability-driven event load, injected into the base home's appliance
# section so a restored dwelling's reseeded stream reaches observable
# physics. The extension fields are the event load's own contract.
_MICROWAVE_EVENT = (
    "<Microwave><SystemIdentifier id='Microwave1'/><extension>"
    "<active_power_w>1000.0</active_power_w>"
    "<active_duration_s>1800</active_duration_s>"
    "<cooldown_duration_s>900</cooldown_duration_s>"
    "<event_window_source>constant</event_window_source>"
    "<event_probability_source>constant</event_probability_source>"
    "<event_probability_constant>0.3</event_probability_constant>"
    "<sensible_gain_fraction>0.0</sensible_gain_fraction>"
    "<latent_gain_fraction>0.0</latent_gain_fraction>"
    "</extension></Microwave>"
)


def _build_valid_config(bldg_id: int = 1) -> DwellingConfig:
    return _home_config(str(BEOPT_HPXML), bldg_id)


def _build_thermostat_config(bldg_id: int = 1) -> DwellingConfig:
    """A home whose gas furnace responds to a thermostat control, so a
    queued control reaches observable physics."""
    return _home_config(str(BASE_HPXML), bldg_id)


def _build_stochastic_event_config(bldg_id: int = 1) -> DwellingConfig:
    """A home with a probability-driven event load, so a restored
    dwelling's reseeded stream reaches its next steps."""
    text = BASE_HPXML.read_text()
    injected = text.replace("</Appliances>", _MICROWAVE_EVENT + "</Appliances>")
    assert injected != text, "the fixture declares an Appliances section"
    return _home_config(ParsedHpxml.from_text(injected), bldg_id)


def _build_missing_config(bldg_id: int = 2) -> DwellingConfig:
    """A config whose HPXML path does not exist, so the home fails to
    build and the fleet reports it in ``build_errors``."""
    return _home_config(str(EXAMPLES / "missing_building.xml"), bldg_id)


def _home_config(
    hpxml: str | ParsedHpxml,
    bldg_id: int,
    physics_profile: PhysicsProfileName = "accurate",
) -> DwellingConfig:
    return DwellingConfig(
        hpxml=hpxml,
        schedule=str(BEOPT_SCHEDULE),
        weather=str(DENVER_EPW),
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=3600,
            time_res=60,
            physics_profile=physics_profile,
        ),
        bldg_id=bldg_id,
    )


@pytest.mark.parametrize("n_threads", [0, 2], ids=["serial", "parallel"])
def test_from_configs_rejects_mixed_physics_profiles(n_threads: int) -> None:
    """One steppable fleet aggregates one profile: the first differing pair
    is reported deterministically with both homes and both profiles."""
    configs = [
        _home_config(str(BEOPT_HPXML), bldg_id=1),
        _home_config(str(BEOPT_HPXML), bldg_id=2, physics_profile="fast"),
    ]

    with pytest.raises(ValueError) as exc:
        SteppableFleet.from_configs(configs, n_threads=n_threads)
    message = str(exc.value)
    assert "different physics profiles" in message
    assert "index 0 (bldg_id 1, physics profile 'accurate')" in message
    assert "index 1 (bldg_id 2, physics profile 'fast')" in message


def test_steppable_fleet_exposes_build_errors() -> None:
    fleet = SteppableFleet.from_configs(
        [_build_valid_config(bldg_id=1), _build_missing_config(bldg_id=2)], n_threads=0
    )

    assert len(fleet) == 1
    assert len(fleet.build_errors) == 1
    assert fleet.build_errors[0]["bldg_id"] == 2
    assert isinstance(fleet.build_errors[0]["error"], str)
    assert fleet.build_errors[0]["error"]


def test_steppable_fleet_step_includes_reactive_power() -> None:
    valid = _build_valid_config(bldg_id=1)
    fleet = SteppableFleet.from_configs([valid], n_threads=0)

    entries = fleet.step()
    assert len(entries) == 1
    assert entries[0]["ok"] is True

    result = entries[0].get("result")
    assert result is not None
    assert "reactive_power_var" in result
    assert isinstance(result["reactive_power_var"], float)


def test_steppable_fleet_step_keys_are_zone_map_backed() -> None:
    """SteppableFleet step dictionaries consume the same dwelling-owned
    ZoneMap label cache as Dwelling.step: a legacy single-zone home emits
    canonical Indoor/Attic keys and a manifest multi-zone home emits its
    zone labels identically on both paths."""
    from hares import Dwelling

    single = SteppableFleet.from_configs([_build_valid_config(bldg_id=1)], n_threads=0)
    single_step = single.step()[0].get("result")
    assert single_step is not None
    assert "Temperature - Indoor (C)" in single_step
    assert "Temperature - Zone_1 (C)" not in single_step

    config = SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=600,
        time_res=600,
        warmup=None,
    )
    dwelling = Dwelling.from_hpxml(
        multizone_hpxml(),
        SCHEDULE,
        WEATHER,
        config=config,
        defaults=str(HARES_DEFAULTS),
        bldg_id=8,
        zone_manifest=multizone_manifest(),
    )
    dwelling.initialize()
    expected = [
        key
        for key in dwelling.step()
        if key.startswith("Temperature - ")
    ]
    fleet = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=multizone_hpxml(),
                schedule=SCHEDULE,
                weather=WEATHER,
                config=config,
                defaults=str(HARES_DEFAULTS),
                bldg_id=8,
                zone_manifest=multizone_manifest(),
            )
        ],
        n_threads=0,
    )
    assert fleet.build_errors == []
    result = fleet.step()[0].get("result")
    assert result is not None
    actual = [key for key in result if key.startswith("Temperature - ")]
    assert actual == expected == [
        "Temperature - Living (C)",
        "Temperature - Sunroom (C)",
        "Temperature - attic (C)",
    ]


def test_steppable_fleet_step_after_finish_raises() -> None:
    fleet = SteppableFleet.from_configs([_build_valid_config(bldg_id=1)], n_threads=0)

    while not fleet.is_finished():
        entries = fleet.step()
        assert all(entry["ok"] for entry in entries)

    with pytest.raises(HaresSimulationError) as exc_info:
        fleet.step()
    assert str(fleet.total_steps()) in str(exc_info.value)


def test_steppable_fleet_telemetry_out_of_range_raises_index_error() -> None:
    fleet = SteppableFleet.from_configs([_build_valid_config(bldg_id=1)], n_threads=0)

    with pytest.raises(IndexError):
        fleet.telemetry(len(fleet))


def _step_truth() -> dict[tuple[int, object], tuple[float, float]]:
    """Steps one solo fleet and records each step's own scalars.

    The engine is deterministic, so the ``(bldg_id, timestamp)`` key
    fixes every scalar the result dict carries for any identically built
    fleet, however its steps interleave with other callers'.
    """
    fleet = SteppableFleet.from_configs([_build_valid_config(bldg_id=1)], n_threads=0)
    truth: dict[tuple[int, object], tuple[float, float]] = {}
    while not fleet.is_finished():
        for entry in fleet.step():
            result = entry.get("result")
            assert result is not None, "the solo fleet's steps all succeed"
            assert "reactive_power_var" in result
            truth[(entry["bldg_id"], result["timestamp"])] = (
                result["net_electric_power_w"],
                result["reactive_power_var"],
            )
    return truth


def test_concurrent_steps_return_one_steps_own_results() -> None:
    """Two threads stepping one fleet concurrently each get one step's
    own results: every returned dict's reactive power pairs with the
    step its own timestamp names, and the two threads together see the
    whole episode exactly once.

    The regression: the binding released the fleet's locks after the
    step and re-read the reused results buffer while building the dicts,
    so with ``step`` taking ``&self`` and the GIL released across the
    step, a second Python thread could step in between and the first
    thread's dicts carried that thread's results paired with the first
    thread's telemetry reads. The binding now copies each dwelling's
    step data out under the locks and builds the dicts from the owned
    copies; the single-step binding takes ``&mut self``, so Python
    cannot share it across threads and it needs no copy.
    """
    truth = _step_truth()
    # The pairing check has teeth only if the scalars move across steps.
    assert len({reactive for _, reactive in truth.values()}) > 1, (
        "the fixture's reactive power must vary across steps for the "
        "pairing check to bite"
    )

    fleet = SteppableFleet.from_configs([_build_valid_config(bldg_id=1)], n_threads=0)
    collected: list[FleetStepEntry] = []
    collected_lock = threading.Lock()

    def step_until_finished() -> None:
        while True:
            try:
                entries = fleet.step()
            except HaresSimulationError:
                # The other thread stepped the episode past its end
                # between this thread's check and its step.
                return
            with collected_lock:
                collected.extend(entries)

    threads = [
        threading.Thread(target=step_until_finished, name=f"fleet-stepper-{n}")
        for n in range(2)
    ]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    # Every step of the episode came back exactly once across the two
    # threads, and each dict pairs its own step's scalars.
    assert len(collected) == len(truth), (
        f"the two threads returned {len(collected)} dicts for the "
        f"{len(truth)}-step episode"
    )
    seen: set[tuple[int, object]] = set()
    for entry in collected:
        result = entry.get("result")
        assert result is not None, "every window step succeeds in this fixture"
        key = (entry["bldg_id"], result["timestamp"])
        assert key in truth, f"step {key} is not one of the fleet's own steps"
        assert "reactive_power_var" in result
        net_electric_power_w, reactive_power_var = truth[key]
        assert result["net_electric_power_w"] == net_electric_power_w
        assert result["reactive_power_var"] == reactive_power_var
        seen.add(key)
    assert len(seen) == len(truth), "a step came back twice across the threads"


def test_full_snapshot_restore_reproduces_the_captured_trajectory_bitwise() -> None:
    """A full capture rewinds the fleet clock and resumes the captured
    trajectory bitwise, including a control queued before the capture."""
    fleet = SteppableFleet.from_configs(
        [_build_thermostat_config(1), _build_thermostat_config(2)], n_threads=0
    )
    fleet.set_grid_voltage_all(0.95)
    fleet.set_frequency_all(59.8)
    fleet.set_price_signal_all(0.42)
    for _ in range(2):
        fleet.step()
    fleet.apply_control(0, "Gas Furnace", ControlSignal.thermal_setpoint(heat_c=25.0))

    state = fleet.snapshot_state()
    assert isinstance(state, bytes)
    forward = [step_keys(fleet) for _ in range(3)]

    fleet.restore_state(state)
    assert fleet.current_step() == 2, "a full restore rewinds the fleet clock"
    replayed = [step_keys(fleet) for _ in range(3)]
    assert replayed == forward, "the restored trajectory is bitwise the captured one"


def test_subset_snapshot_restore_leaves_unselected_dwellings_untouched() -> None:
    """A same-step subset restore resets only the selected dwelling: a
    control queued on the unselected dwelling after the capture survives,
    and the selected dwelling's is wiped."""
    fleet = SteppableFleet.from_configs(
        [_build_thermostat_config(1), _build_thermostat_config(2)], n_threads=0
    )
    for _ in range(3):
        fleet.step()
    subset = fleet.snapshot_state([1])

    control = ControlSignal.thermal_setpoint(heat_c=25.0)
    fleet.apply_control(0, "Gas Furnace", control)
    fleet.apply_control(1, "Gas Furnace", control)
    fleet.restore_state(subset)
    assert fleet.current_step() == 3, "a subset restore keeps the fleet step"

    # The reference queued the control on the unselected home only. The
    # dirty reference keeps it on both, so the comparison has teeth.
    def stepped_then_control(both: bool) -> list[tuple]:
        reference = SteppableFleet.from_configs(
            [_build_thermostat_config(1), _build_thermostat_config(2)], n_threads=0
        )
        for _ in range(3):
            reference.step()
        reference.apply_control(0, "Gas Furnace", control)
        if both:
            reference.apply_control(1, "Gas Furnace", control)
        return step_keys(reference)

    clean = stepped_then_control(both=False)
    dirty = stepped_then_control(both=True)
    assert dirty != clean, "the queued control changes the selected home's step"
    assert step_keys(fleet) == clean, (
        "the subset restore wiped the selected home's control and left the "
        "unselected home's queued control in place"
    )


def test_snapshot_indices_accept_sequence_forms_and_unsorted_order() -> None:
    """The selection accepts list, tuple and range sequences, sorted or
    not, and canonicalizes them into ascending order."""
    fleet = SteppableFleet.from_configs(
        [_build_valid_config(1), _build_valid_config(2), _build_valid_config(3)],
        n_threads=0,
    )
    for _ in range(2):
        fleet.step()
    for indices in ([0, 2], (2, 0), (0, 2), [2, 0, 1], range(2, -1, -1)):
        state = fleet.snapshot_state(indices)
        assert isinstance(state, bytes)
        fleet.restore_state(state)

    full = fleet.snapshot_state()
    forward = [step_keys(fleet) for _ in range(2)]
    fleet.restore_state(full)
    assert [step_keys(fleet) for _ in range(2)] == forward


def test_build_errors_survive_snapshot_and_restore() -> None:
    fleet = SteppableFleet.from_configs(
        [_build_valid_config(bldg_id=1), _build_missing_config(bldg_id=2)], n_threads=0
    )
    before = list(fleet.build_errors)
    assert len(before) == 1

    fleet.step()
    state = fleet.snapshot_state()
    fleet.restore_state(state)
    assert list(fleet.build_errors) == before, "the build errors are untouched"


def test_counterfactual_branching_matches_the_continuous_reference_bitwise() -> None:
    """A divergent branch that is restored reproduces the continuous
    reference bitwise, including the grid, frequency and price overrides
    and a control queued before the capture."""

    def build() -> SteppableFleet:
        return SteppableFleet.from_configs(
            [_build_thermostat_config(1), _build_thermostat_config(2)], n_threads=0
        )

    reference = build()
    twin = build()
    for fleet in (reference, twin):
        fleet.set_grid_voltage_all(0.95)
        fleet.set_frequency_all(59.8)
        fleet.set_price_signal_all(0.42)
        for _ in range(2):
            fleet.step()
        # Queued before the capture: the control must ride the snapshot.
        fleet.apply_control(0, "Gas Furnace", ControlSignal.thermal_setpoint(heat_c=15.0))

    state = twin.snapshot_state()

    # Divergent Branch A: a different setpoint and grid overrides.
    twin.apply_control(0, "Gas Furnace", ControlSignal.thermal_setpoint(heat_c=25.0))
    twin.set_grid_voltage_all(1.05)
    twin.set_frequency_all(61.0)
    twin.set_price_signal_all(0.9)
    divergent = [step_keys(twin) for _ in range(3)]
    assert twin.telemetry(0).grid_frequency_hz == pytest.approx(61.0)

    # Branch B: restore and step in lockstep with the continuous reference.
    twin.restore_state(state)
    assert twin.current_step() == 2
    assert twin.telemetry(0).grid_frequency_hz == pytest.approx(59.8), (
        "the restore puts the captured frequency override back"
    )
    restored = [step_keys(twin) for _ in range(3)]
    continuous = [step_keys(reference) for _ in range(3)]

    assert divergent != restored, "the divergent branch left the captured trajectory"
    assert restored == continuous, "the restored branch matches the continuous reference"


def test_restore_seed_reproduces_equal_seeds_and_diverges_distinct_seeds() -> None:
    """The restore seed re-derives the restored dwellings' random streams:
    equal seeds resume identical trajectories, distinct seeds diverge."""
    fleet = SteppableFleet.from_configs(
        [_build_stochastic_event_config(1), _build_stochastic_event_config(2)], n_threads=0
    )
    for _ in range(2):
        fleet.step()
    state = fleet.snapshot_state()

    fleet.restore_state(state, seed=7)
    seven_a = [step_keys(fleet) for _ in range(5)]
    fleet.restore_state(state, seed=7)
    assert [step_keys(fleet) for _ in range(5)] == seven_a, "equal seeds resume alike"

    fleet.restore_state(state, seed=8)
    assert [step_keys(fleet) for _ in range(5)] != seven_a, "distinct seeds diverge"


@pytest.mark.parametrize(
    "index",
    [sys.maxsize + 1, -sys.maxsize - 2],
    ids=["above-native-range", "below-native-range"],
)
def test_snapshot_index_outside_native_integer_range_raises_index_error(index: int) -> None:
    fleet = SteppableFleet.from_configs([_build_valid_config(1)], n_threads=0)

    with pytest.raises(IndexError):
        fleet.snapshot_state([index])


@pytest.mark.parametrize(
    "index",
    [-1, sys.maxsize + 1],
    ids=["negative", "above-native-range"],
)
def test_indexed_mutations_reject_invalid_indices_with_index_error(index: int) -> None:
    fleet = SteppableFleet.from_configs([_build_thermostat_config(1)], n_threads=0)
    with pytest.raises(IndexError):
        fleet.set_grid_voltage(index, 1.0)
    with pytest.raises(IndexError):
        fleet.set_frequency(index, 60.0)
    with pytest.raises(IndexError):
        fleet.apply_control(index, "Gas Furnace", ControlSignal.thermal_setpoint(heat_c=21.0))


@pytest.mark.parametrize("physics_profile", ["accurate", "fast"])
def test_same_profile_snapshot_restore_matches_the_continuous_trajectory(
    physics_profile: PhysicsProfileName,
) -> None:
    def build() -> SteppableFleet:
        return SteppableFleet.from_configs(
            [_home_config(str(BEOPT_HPXML), bldg_id=1, physics_profile=physics_profile)],
            n_threads=0,
        )

    source = build()
    for _ in range(2):
        source.step()
    state = source.snapshot_state()
    forward = [step_keys(source) for _ in range(2)]

    restored = build()
    restored.restore_state(state)
    assert restored.current_step() == 2
    assert [step_keys(restored) for _ in range(2)] == forward


@pytest.mark.parametrize(
    ("source_profile", "target_profile"),
    [("fast", "accurate"), ("accurate", "fast")],
    ids=["fast-to-accurate", "accurate-to-fast"],
)
def test_cross_profile_snapshot_restore_is_rejected_before_mutation(
    source_profile: PhysicsProfileName, target_profile: PhysicsProfileName
) -> None:
    """A fleet snapshot from another profile is the caller's input error
    and leaves the target fleet's trajectory unmodified."""
    source = SteppableFleet.from_configs(
        [_home_config(str(BEOPT_HPXML), bldg_id=1, physics_profile=source_profile)],
        n_threads=0,
    )
    target = SteppableFleet.from_configs(
        [_home_config(str(BEOPT_HPXML), bldg_id=1, physics_profile=target_profile)],
        n_threads=0,
    )
    reference = SteppableFleet.from_configs(
        [_home_config(str(BEOPT_HPXML), bldg_id=1, physics_profile=target_profile)],
        n_threads=0,
    )
    source.step()
    target.step()
    reference.step()
    state = source.snapshot_state()

    with pytest.raises(ValueError) as exc:
        target.restore_state(state)
    message = str(exc.value)
    assert "physics profile mismatch" in message
    assert f"'{source_profile}'" in message
    assert f"'{target_profile}'" in message
    assert "bldg_id 1" in message
    assert target.current_step() == reference.current_step()
    assert [step_keys(target) for _ in range(2)] == [
        step_keys(reference) for _ in range(2)
    ]


def test_snapshot_restore_exception_mapping() -> None:
    fleet = SteppableFleet.from_configs(
        [_build_valid_config(1), _build_valid_config(2)], n_threads=0
    )
    fleet.step()

    with pytest.raises(IndexError):
        fleet.snapshot_state([-1])
    with pytest.raises(IndexError):
        fleet.snapshot_state([len(fleet)])
    with pytest.raises(ValueError):
        fleet.snapshot_state([])
    with pytest.raises(ValueError):
        fleet.snapshot_state([0, 0])

    with pytest.raises(ValueError):
        fleet.restore_state(b"")
    corrupted = bytearray(fleet.snapshot_state())
    corrupted[-1] ^= 0xFF
    with pytest.raises(ValueError):
        fleet.restore_state(bytes(corrupted))
    with pytest.raises(ValueError):
        fleet.restore_state(fleet.snapshot_state()[:-1])

    foreign = SteppableFleet.from_configs(
        [_build_valid_config(1), _build_valid_config(2), _build_valid_config(3)],
        n_threads=0,
    )
    foreign.step()
    with pytest.raises(ValueError):
        fleet.restore_state(foreign.snapshot_state())

    # A valid frame still restores after every refused one.
    state = fleet.snapshot_state()
    fleet.step()
    fleet.restore_state(state)
    assert fleet.current_step() == 1


def test_incompatible_dwelling_restore_rolls_back_without_changing_the_trajectory() -> None:
    """A frame with matching fleet metadata but different dwelling equipment
    fails during prepare, rolls every home back, and leaves the target's own
    trajectory intact."""
    target = SteppableFleet.from_configs(
        [_build_thermostat_config(1), _build_thermostat_config(2)], n_threads=0
    )
    reference = SteppableFleet.from_configs(
        [_build_thermostat_config(1), _build_thermostat_config(2)], n_threads=0
    )
    source = SteppableFleet.from_configs(
        [_build_valid_config(1), _build_valid_config(2)], n_threads=0
    )
    for fleet in (target, reference, source):
        for _ in range(2):
            fleet.step()

    with pytest.raises(ValueError, match="restoring dwelling"):
        target.restore_state(source.snapshot_state())

    assert target.current_step() == 2
    assert [step_keys(target) for _ in range(3)] == [
        step_keys(reference) for _ in range(3)
    ]


def test_concurrent_step_snapshot_restore_do_not_corrupt() -> None:
    """Three threads stepping, snapshotting and restoring one fleet do not
    deadlock, panic or corrupt it, and the fleet still round-trips."""
    fleet = SteppableFleet.from_configs(
        [_build_valid_config(1), _build_valid_config(2)], n_threads=0
    )
    state = fleet.snapshot_state()
    failures: list[BaseException] = []

    def churn() -> None:
        # A thread worker records any failure for the main thread's
        # assertion, so a non-HaresSimulationError is not lost.
        try:
            for _ in range(12):
                fleet.snapshot_state()
                fleet.step()
                fleet.restore_state(state)
        except BaseException as exc:  # noqa: BLE001
            failures.append(exc)

    threads = [
        threading.Thread(target=churn, name=f"fleet-churn-{n}", daemon=True)
        for n in range(3)
    ]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(timeout=60)
    assert not any(thread.is_alive() for thread in threads), "no thread deadlocked"
    assert failures == [], "no thread saw an unexpected error"

    assert len(fleet) == 2
    assert fleet.current_step() <= fleet.total_steps()
    fleet.restore_state(state)
    forward = [step_keys(fleet) for _ in range(2)]
    fleet.restore_state(state)
    assert [step_keys(fleet) for _ in range(2)] == forward


def _pv_battery_config(bldg_id: int) -> DwellingConfig:
    """The PV+battery example home: a gas furnace (so the fuel diagnostic
    has a real port to read), an electric resistance water heater and a
    battery whose HPXML omits the required bms_mode declaration. The bare
    "Manual" makes the battery follow the queued PowerSetpoint, so a
    narrowed SOC window is observable in its telemetry."""
    return DwellingConfig(
        hpxml=str(EXAMPLES / "pv_battery_example.xml"),
        schedule=str(BEOPT_SCHEDULE),
        weather=str(DENVER_EPW),
        config=SimulationConfig(
            start_time="2019-07-01T12:00:00", duration=7200, time_res=900
        ),
        defaults=str(PACKAGED_DEFAULTS),
        bldg_id=bldg_id,
        overrides={"Battery": {"bms_mode": "Manual"}},
    )


def _battery_soc(fleet: SteppableFleet, dwelling_index: int) -> float:
    equipment = fleet.telemetry(dwelling_index).equipment()
    socs = equipment["soc"]
    assert socs is not None
    return float(socs[equipment["names"].index("Battery")])


def test_snapshot_restore_invalidates_the_gas_diagnostic_until_the_next_step() -> None:
    """The fuel diagnostic fails closed across a fleet restore: straight
    after ``restore_state`` the restored home's ``Telemetry.gas_power_w``
    reads NaN (never a plausible stale value), and the next completed step
    makes it finite again."""
    fleet = SteppableFleet.from_configs([_pv_battery_config(1)], n_threads=0)
    fleet.step()
    state = fleet.snapshot_state()

    fleet.step()
    assert fleet.telemetry(0).gas_power_w >= 0.0, "a completed step's fuel is valid"

    fleet.restore_state(state)
    gas_w = fleet.telemetry(0).gas_power_w
    assert gas_w != gas_w, "the restored home's fuel diagnostic is NaN, not stale"

    entries = fleet.step()
    assert entries[0].get("ok") is True
    assert fleet.telemetry(0).gas_power_w >= 0.0, "the next step revalidates the fuel"


def test_snapshot_restore_preserves_the_battery_soc_bounds() -> None:
    """The restored battery still follows a queued PowerSetpoint's narrowed
    SOC window: a hard discharge after the restore lands exactly on
    min_soc, and a hard charge afterwards stays exactly at max_soc."""
    fleet = SteppableFleet.from_configs([_pv_battery_config(1)], n_threads=0)
    fleet.step()
    entry_soc = _battery_soc(fleet, 0)
    floor = entry_soc - 0.05
    ceiling = floor + 0.03

    # Save the narrowed window itself. An idle setpoint stores it without
    # driving the pack toward either bound.
    fleet.apply_control(
        0,
        "Battery",
        ControlSignal.power_setpoint(
            active_power_w=0.0, min_soc=floor, max_soc=ceiling
        ),
    )
    fleet.step()
    state = fleet.snapshot_state()
    snapshot_soc = _battery_soc(fleet, 0)

    # A windowless discharge moves the pack; the restore puts it back on
    # the snapshot's SOC bitwise.
    fleet.apply_control(
        0, "Battery", ControlSignal.power_setpoint(active_power_w=-6000.0)
    )
    fleet.step()
    fleet.restore_state(state)
    assert _battery_soc(fleet, 0) == snapshot_soc

    # Neither later command redeclares the window. The restored floor and
    # ceiling must govern these unbounded commands, proving the snapshot
    # preserved them rather than the test supplying them again.
    fleet.apply_control(
        0, "Battery", ControlSignal.power_setpoint(active_power_w=-6000.0)
    )
    fleet.step()
    assert _battery_soc(fleet, 0) == floor

    fleet.apply_control(
        0, "Battery", ControlSignal.power_setpoint(active_power_w=6000.0)
    )
    fleet.step()
    assert _battery_soc(fleet, 0) == ceiling


def _resstock_panel_config(bldg_id: int) -> DwellingConfig:
    resstock = ROOT / "tests" / "fixtures" / "resstock" / "2025.1"
    return DwellingConfig(
        hpxml=str(resstock / "bldg0176227" / "home.xml"),
        schedule=str(resstock / "bldg0176227" / "in.schedules.csv"),
        weather=str(resstock / "weather" / "G0600770_2018.csv"),
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=600, time_res=60
        ),
        bldg_id=bldg_id,
    )


def test_snapshot_restore_preserves_live_panel_headroom_bitwise() -> None:
    """A fleet of HPXML-panel homes snapshots and restores its electrical
    service: telemetry reads the same headroom bits immediately after
    restore, and a diverged branch rewinds to the captured trajectory."""
    fleet = SteppableFleet.from_configs(
        [_resstock_panel_config(1), _resstock_panel_config(2)], n_threads=0
    )
    fleet.step()
    initial = [fleet.telemetry(index) for index in range(len(fleet))]
    assert all(
        math.isfinite(telemetry.panel_headroom_w)
        and math.isfinite(telemetry.panel_headroom_va)
        for telemetry in initial
    ), "the declared HPXML panel gives each home a finite headroom"
    pre_headroom = [
        (
            struct.pack("<d", telemetry.panel_headroom_w),
            struct.pack("<d", telemetry.panel_headroom_va),
        )
        for telemetry in initial
    ]
    state = fleet.snapshot_state()
    forward = [step_keys(fleet) for _ in range(2)]

    fleet.set_grid_voltage_all(0.95)
    diverged = [step_keys(fleet) for _ in range(2)]
    assert diverged != forward, "the divergent branch changes the trajectory"

    fleet.restore_state(state)
    for index, expected in enumerate(pre_headroom):
        telemetry = fleet.telemetry(index)
        assert (
            struct.pack("<d", telemetry.panel_headroom_w),
            struct.pack("<d", telemetry.panel_headroom_va),
        ) == expected
    assert [step_keys(fleet) for _ in range(2)] == forward


def _fleet_config(
    hpxml: str, bldg_id: int, overrides: dict | None = None
) -> DwellingConfig:
    return DwellingConfig(
        hpxml=hpxml,
        schedule=str(EXAMPLES / "BEopt_example_schedule.csv"),
        weather=str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        config=SimulationConfig(
            start_time="2019-07-15T12:00:00", duration=7200, time_res=900
        ),
        defaults=str(ROOT / "python" / "hares" / "defaults"),
        bldg_id=bldg_id,
        overrides=overrides,
    )


def _der_pv_battery_config(bldg_id: int) -> DwellingConfig:
    """A fleet home with configured PV and Battery DERs: Cat B Volt-VAR and
    Volt-Watt profiles and oversized apparent-power ratings."""
    return _fleet_config(
        str(
            ROOT
            / "tests"
            / "fixtures"
            / "hpxml"
            / "ochre_samples"
            / "base-pv-battery.xml"
        ),
        bldg_id,
        {
            "PV": {
                "inverter_capacity_va": 7000.0,
                "der_1547": {"category": "III", "volt_var": {}},
            },
            "Battery": {
                "bms_mode": "Manual",
                "inverter_capacity_va": 7000.0,
                "der_1547": {
                    "category": "III",
                    "volt_var": {},
                    "volt_watt": {},
                },
            },
        },
    )


def test_snapshot_restore_preserves_live_der_state_bitwise() -> None:
    """A DER-configured fleet's snapshot restores the live grid-code
    controller and apparent rating: the restored trajectory, including the
    reactive power, is bitwise the captured one."""
    fleet = SteppableFleet.from_configs([_der_pv_battery_config(1)], n_threads=0)
    assert fleet.build_errors == []
    fleet.set_grid_voltage_all(1.08)
    step0 = fleet.step()
    result0 = step0[0].get("result")
    assert result0 is not None
    q_var0 = result0.get("reactive_power_var")
    assert q_var0 is not None and q_var0 > 5000.0, (
        "precondition: 1.08 pu overvoltage must drive substantial Volt-VAR "
        f"reactive absorption across PV and Battery, got {q_var0}"
    )
    assert fleet.telemetry(0).reactive_power_var == q_var0
    der_types = {d.equipment_type for d in fleet.equipment_descriptors(0)}
    assert {"PV", "Battery"}.issubset(der_types), (
        f"precondition: fleet home must carry PV and Battery DERs, got {der_types}"
    )
    state = fleet.snapshot_state()
    forward = [step_keys(fleet) for _ in range(2)]
    fleet.restore_state(state)
    assert fleet.current_step() == 1
    assert [step_keys(fleet) for _ in range(2)] == forward


def test_failed_restore_rolls_back_and_preserves_der_state() -> None:
    """A snapshot this DER fleet cannot restore fails atomically, leaving
    the target's live DER state and trajectory untouched."""
    target = SteppableFleet.from_configs([_der_pv_battery_config(1)], n_threads=0)
    reference = SteppableFleet.from_configs(
        [_der_pv_battery_config(1)], n_threads=0
    )
    source = SteppableFleet.from_configs(
        [_fleet_config(str(BASE_HPXML), 1)], n_threads=0
    )
    for fleet in (target, reference):
        fleet.set_grid_voltage_all(1.08)
        for _ in range(2):
            fleet.step()
    source.set_grid_voltage_all(1.08)
    for _ in range(2):
        source.step()

    with pytest.raises(ValueError, match="restoring dwelling"):
        target.restore_state(source.snapshot_state())

    assert target.current_step() == 2
    assert [step_keys(target) for _ in range(3)] == [
        step_keys(reference) for _ in range(3)
    ]


def test_snapshot_frame_versions_and_bitwise_round_trip() -> None:
    fleet = SteppableFleet.from_configs([_build_thermostat_config(1)], n_threads=0)
    fleet.step()
    state = fleet.snapshot_state()
    assert state[:8] == b"HARESFS\0"
    assert struct.unpack_from("<H", state, 8)[0] == 4
    assert struct.unpack_from("<I", state, 12)[0] == 45
    forward = [step_keys(fleet) for _ in range(2)]
    fleet.restore_state(state)
    assert fleet.current_step() == 1
    assert [step_keys(fleet) for _ in range(2)] == forward
    fleet.restore_state(state)
    assert fleet.current_step() == 1
    assert [step_keys(fleet) for _ in range(2)] == forward


def test_from_configs_memory_budget_and_memory_usage_contract() -> None:
    configs = [_build_valid_config(bldg_id=1)]
    unbudgeted = SteppableFleet.from_configs(configs, n_threads=0)
    usage = unbudgeted.memory_usage()
    assert isinstance(usage, FleetMemoryUsage)
    assert usage.homes == 1
    assert usage.live_home_count == 1
    assert usage.live_home_bytes == usage.per_dwelling_charge_bytes
    assert usage.fold_bytes == 0
    assert usage.checkpoint_bytes == 0
    assert usage.fixed_reserve_bytes == 0
    assert usage.budget_bytes is None
    assert usage.accounted_bytes == (
        usage.shared_input_bytes
        + usage.live_home_bytes
        + usage.fold_bytes
        + usage.result_bytes
        + usage.checkpoint_bytes
    )
    assert isinstance(usage.process_memory, ProcessMemory)
    assert usage.process_memory.source in {"linux-proc-status", "unavailable"}
    for field in (
        "homes",
        "live_home_count",
        "per_dwelling_charge_bytes",
        "shared_input_bytes",
        "live_home_bytes",
        "fold_bytes",
        "result_bytes",
        "checkpoint_bytes",
        "accounted_bytes",
        "fixed_reserve_bytes",
        "budget_bytes",
        "has_unestimated_shared",
        "process_memory",
    ):
        with pytest.raises(AttributeError):
            setattr(usage, field, 0)

    budgeted = SteppableFleet.from_configs(
        configs,
        n_threads=0,
        memory_budget_bytes=1_000_000_000,
        per_dwelling_bytes=2_000_000,
        fixed_reserve_bytes=33_554_432,
    )
    budget_usage = budgeted.memory_usage()
    assert budget_usage.budget_bytes == 1_000_000_000
    assert budget_usage.per_dwelling_charge_bytes == 2_000_000
    assert budget_usage.fixed_reserve_bytes == 33_554_432
    assert budget_usage.live_home_bytes == 2_000_000
    assert budget_usage.accounted_bytes == (
        budget_usage.shared_input_bytes
        + budget_usage.live_home_bytes
        + budget_usage.result_bytes
    )
    assert budget_usage.accounted_bytes <= budget_usage.budget_bytes
    assert step_keys(budgeted) == step_keys(unbudgeted)


@pytest.mark.parametrize(
    "kwargs",
    [
        {"memory_budget_bytes": True},
        {"memory_budget_bytes": "100"},
        {"memory_budget_bytes": 100.5},
        {"memory_budget_bytes": 0},
        {"memory_budget_bytes": -5},
        {"memory_budget_bytes": 1 << 200},
        {"per_dwelling_bytes": 1000},
        {"fixed_reserve_bytes": 1000},
        {"memory_budget_bytes": 1000, "per_dwelling_bytes": 0},
        {"memory_budget_bytes": 1000, "per_dwelling_bytes": -1},
        {"memory_budget_bytes": 1000, "per_dwelling_bytes": True},
        {"memory_budget_bytes": 1000, "fixed_reserve_bytes": -1},
        {"memory_budget_bytes": 1000, "fixed_reserve_bytes": False},
        {"memory_budget_bytes": 1000, "fixed_reserve_bytes": None},
        {"memory_budget_bytes": 1000, "fixed_reserve_bytes": 1 << 200},
    ],
)
def test_from_configs_memory_budget_kwargs_reject_invalid_values_before_work(
    kwargs: dict[str, object],
) -> None:
    with pytest.raises(ValueError) as exc:
        SteppableFleet.from_configs(
            [_build_valid_config(1)], n_threads=0, **cast("dict[str, Any]", kwargs)
        )
    message = str(exc.value)
    assert any(
        name in message
        for name in ("memory_budget_bytes", "per_dwelling_bytes", "fixed_reserve_bytes")
    ), message
    for value in kwargs.values():
        if isinstance(value, int) and not isinstance(value, bool) and not (
            0 <= value <= (1 << 64) - 1
        ):
            assert "unsigned 64-bit integer" in message, message
            assert "18446744073709551615" in message, message


def test_memory_budget_refusal_is_structured_hares_simulation_error() -> None:
    configs = [_build_valid_config(1)]
    with pytest.raises(HaresSimulationError) as exc:
        SteppableFleet.from_configs(configs, n_threads=0, memory_budget_bytes=1)
    value = exc.value
    assert value.component == "live_homes"
    assert value.budget_bytes == 1
    assert value.fixed_reserve_bytes == 0
    assert value.home_index == 0
    assert value.bldg_id == 1
    assert value.homes_admitted == 0
    assert value.accounted_bytes == 0
    attempted_bytes = value.attempted_bytes
    assert attempted_bytes is not None
    assert attempted_bytes > 0

    usage = SteppableFleet.from_configs(configs, n_threads=0).memory_usage()
    fleet = SteppableFleet.from_configs(
        configs, n_threads=0, memory_budget_bytes=usage.accounted_bytes
    )
    assert fleet.memory_usage().accounted_bytes == usage.accounted_bytes
    with pytest.raises(HaresSimulationError) as snapshot_exc:
        fleet.snapshot_state()
    snapshot_value = snapshot_exc.value
    assert snapshot_value.component == "checkpoint"
    assert snapshot_value.budget_bytes == usage.accounted_bytes
    assert snapshot_value.accounted_bytes == usage.accounted_bytes
    snapshot_attempted = snapshot_value.attempted_bytes
    snapshot_accounted = snapshot_value.accounted_bytes
    assert snapshot_attempted is not None
    assert snapshot_accounted is not None
    assert snapshot_attempted > snapshot_accounted
    assert snapshot_value.homes_admitted == 1


def test_budgeted_snapshot_restore_matches_unbudgeted_trajectory() -> None:
    configs = [_build_valid_config(1), _build_valid_config(2)]
    unbudgeted = SteppableFleet.from_configs(configs, n_threads=0)
    budgeted = SteppableFleet.from_configs(
        configs,
        n_threads=0,
        memory_budget_bytes=1_000_000_000,
        fixed_reserve_bytes=1_048_576,
    )
    assert step_keys(budgeted) == step_keys(unbudgeted)
    unbudgeted_state = unbudgeted.snapshot_state()
    budgeted_state = budgeted.snapshot_state()
    assert budgeted_state[:8] == b"HARESFS\0"
    assert unbudgeted_state[:8] == b"HARESFS\0"
    assert budgeted.snapshot_state() == budgeted_state
    assert unbudgeted.snapshot_state() == unbudgeted_state

    forward = [step_keys(unbudgeted) for _ in range(2)]
    budgeted.restore_state(unbudgeted_state)
    assert [step_keys(budgeted) for _ in range(2)] == forward
    unbudgeted.restore_state(budgeted_state)
    assert [step_keys(unbudgeted) for _ in range(2)] == forward


def test_concurrent_budget_refusals_do_not_deadlock_the_gil() -> None:
    """A budget-refused snapshot or restore releases the fleet lock before
    mapping its Python error, so a thread holding the GIL while waiting on
    the fleet mutex cannot deadlock against it."""
    import subprocess

    script = r"""
import sys
import threading

root = sys.argv[1]
sys.path.insert(0, root + "/python")
from hares import DwellingConfig, SimulationConfig, SteppableFleet
from hares._hares import HaresSimulationError

examples = root + "/data/examples"
configs = [
    DwellingConfig(
        hpxml=examples + "/BEopt_example.xml",
        schedule=examples + "/BEopt_example_schedule.csv",
        weather=examples + "/USA_CO_Denver.Intl.AP.725650_TMY3.epw",
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=3600, time_res=60
        ),
        bldg_id=index + 1,
    )
    for index in range(2)
]
reference = SteppableFleet.from_configs(configs, n_threads=0)
frame = reference.snapshot_state()
usage = reference.memory_usage()
tight = SteppableFleet.from_configs(
    configs, n_threads=0, memory_budget_bytes=usage.accounted_bytes
)
for call in (lambda: tight.snapshot_state(), lambda: tight.restore_state(frame)):
    try:
        call()
    except HaresSimulationError as exc:
        assert exc.component == "checkpoint", exc.component
    else:
        raise AssertionError("budget refusal did not trigger")

rounds = 64
for operation in ("snapshot", "restore"):
    barrier = threading.Barrier(5)
    errors = []

    def worker(index: int) -> None:
        try:
            for _ in range(rounds):
                barrier.wait()
                if index == 0:
                    try:
                        if operation == "snapshot":
                            tight.snapshot_state()
                        else:
                            tight.restore_state(frame)
                    except HaresSimulationError:
                        pass
                else:
                    tight.current_step()
                barrier.wait()
        except BaseException as exc:
            errors.append(exc)
            barrier.abort()

    threads = [threading.Thread(target=worker, args=(index,)) for index in range(5)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert not errors, errors
"""
    completed = subprocess.run(
        [sys.executable, "-c", script, str(ROOT)],
        timeout=30,
        capture_output=True,
        text=True,
    )
    assert completed.returncode == 0, completed.stderr or completed.stdout
