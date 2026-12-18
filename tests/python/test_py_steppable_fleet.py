"""Tests for SteppableFleet Python bindings."""

from __future__ import annotations

import math
import re
import shutil
import struct
import sys
import threading
import tomllib
from array import array
from collections.abc import Buffer, Callable
from pathlib import Path
from typing import assert_type

import numpy as np
import pytest

from hares import (
    ActionPlan,
    ControlSignal,
    DwellingBlueprint,
    DwellingConfig,
    FleetObservationPlan,
    FleetStepError,
    HealthPolicy,
    ParsedDefaults,
    ParsedHpxml,
    ParsedSchedule,
    ParsedWeather,
    SimulationConfig,
    SteppableFleet,
)
from hares._hares import HaresSimulationError
from hares._hares_types import FleetStepEntry

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "data" / "examples"
BASE_HPXML = ROOT / "tests" / "fixtures" / "hpxml" / "ochre_samples" / "base.xml"
BEOPT_HPXML = EXAMPLES / "BEopt_example.xml"
BEOPT_SCHEDULE = EXAMPLES / "BEopt_example_schedule.csv"
DENVER_EPW = EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw"
PACKAGED_DEFAULTS = ROOT / "python" / "hares" / "defaults"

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


def _home_config(hpxml: str | ParsedHpxml, bldg_id: int) -> DwellingConfig:
    return DwellingConfig(
        hpxml=hpxml,
        schedule=str(BEOPT_SCHEDULE),
        weather=str(DENVER_EPW),
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=3600, time_res=60),
        bldg_id=bldg_id,
    )


def _entry_key(entry: FleetStepEntry) -> tuple:
    """One step entry in a bitwise-comparable form: every float as its
    IEEE-754 bytes, so signed zero and every ULP are distinguished, not
    just ``==``-equal."""
    result = entry.get("result")
    assert result is not None, "every step of these fixtures succeeds"
    floats = tuple(
        sorted(
            (key, struct.pack("<d", value))
            for key, value in result.items()
            if isinstance(value, float)
        )
    )
    return (entry["bldg_id"], result["timestamp"], floats)


def _step_keys(fleet: SteppableFleet) -> list[tuple]:
    return [_entry_key(entry) for entry in fleet.step()]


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
    forward = [_step_keys(fleet) for _ in range(3)]

    fleet.restore_state(state)
    assert fleet.current_step() == 2, "a full restore rewinds the fleet clock"
    replayed = [_step_keys(fleet) for _ in range(3)]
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
        return _step_keys(reference)

    clean = stepped_then_control(both=False)
    dirty = stepped_then_control(both=True)
    assert dirty != clean, "the queued control changes the selected home's step"
    assert _step_keys(fleet) == clean, (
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
    forward = [_step_keys(fleet) for _ in range(2)]
    fleet.restore_state(full)
    assert [_step_keys(fleet) for _ in range(2)] == forward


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
    divergent = [_step_keys(twin) for _ in range(3)]
    assert twin.telemetry(0).grid_frequency_hz == pytest.approx(61.0)

    # Branch B: restore and step in lockstep with the continuous reference.
    twin.restore_state(state)
    assert twin.current_step() == 2
    assert twin.telemetry(0).grid_frequency_hz == pytest.approx(59.8), (
        "the restore puts the captured frequency override back"
    )
    restored = [_step_keys(twin) for _ in range(3)]
    continuous = [_step_keys(reference) for _ in range(3)]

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
    seven_a = [_step_keys(fleet) for _ in range(5)]
    fleet.restore_state(state, seed=7)
    assert [_step_keys(fleet) for _ in range(5)] == seven_a, "equal seeds resume alike"

    fleet.restore_state(state, seed=8)
    assert [_step_keys(fleet) for _ in range(5)] != seven_a, "distinct seeds diverge"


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
    assert [_step_keys(target) for _ in range(3)] == [
        _step_keys(reference) for _ in range(3)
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
    forward = [_step_keys(fleet) for _ in range(2)]
    fleet.restore_state(state)
    assert [_step_keys(fleet) for _ in range(2)] == forward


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


# ---------------------------------------------------------------------------
# SteppableFleet.from_hpxml_batch
# ---------------------------------------------------------------------------

_BATCH_VOLTAGES = (0.95, 1.00, 1.05)
_TWO_HOMES = [str(BEOPT_HPXML), str(BEOPT_HPXML)]
_BATCH_START = "2019-01-01T00:00:00"

# An always-on event load, so a custom defaults row for the Microwave class
# reaches active power on the first step without a random draw.
_ALWAYS_ON_MICROWAVE = (
    "<Microwave><SystemIdentifier id='Microwave1'/><extension>"
    "<active_power_w>1000.0</active_power_w>"
    "<active_duration_s>1800</active_duration_s>"
    "<cooldown_duration_s>0</cooldown_duration_s>"
    "<event_window_source>constant</event_window_source>"
    "<event_probability_source>constant</event_probability_source>"
    "<event_probability_constant>1.0</event_probability_constant>"
    "<sensible_gain_fraction>0.0</sensible_gain_fraction>"
    "<latent_gain_fraction>0.0</latent_gain_fraction>"
    "</extension></Microwave>"
)


def _hvac_free_hpxml_text() -> str:
    """The base home with its HVAC system removed: a free-floating home
    whose electric response is the ZIP class table alone. A home with HVAC
    also carries documented physical voltage terms (fan/pump motor rows and
    resistive ``P = V^2/R`` deep-sag), which the defaults-level toggle does
    not and must not rewrite."""
    text = BASE_HPXML.read_text()
    stripped = re.sub(r"<HVAC>.*?</HVAC>", "", text, flags=re.S)
    assert stripped != text, "the fixture declares an HVAC system"
    return stripped


def _batch_fleet(*, enable_zip_voltage: bool = True) -> SteppableFleet:
    return SteppableFleet.from_hpxml_batch(
        [ParsedHpxml.from_text(_hvac_free_hpxml_text())],
        str(DENVER_EPW),
        start_time=_BATCH_START,
        duration=3600,
        enable_zip_voltage=enable_zip_voltage,
    )


def _voltage_sweep(fleet: SteppableFleet, dwelling_index: int = 0) -> list[tuple[float, float]]:
    """The dwelling's active and reactive power at each voltage, each step
    run from the same captured state so the bus voltage is the only
    difference between readings."""
    state = fleet.snapshot_state()
    readings: list[tuple[float, float]] = []
    for voltage in _BATCH_VOLTAGES:
        fleet.restore_state(state)
        fleet.set_grid_voltage_all(voltage)
        result = fleet.step()[dwelling_index].get("result")
        assert result is not None, "the batch fixture's first step succeeds"
        assert "reactive_power_var" in result
        readings.append((result["net_electric_power_w"], result["reactive_power_var"]))
    return readings


def _equipment_power_w(fleet: SteppableFleet, dwelling_index: int, name: str) -> float:
    equipment = fleet.telemetry(dwelling_index).equipment()
    names = equipment["names"]
    assert name in names, f"the fixture builds {name}"
    return float(equipment["power_w"][names.index(name)])


def _defaults_with_voltage_dependent_microwave() -> ParsedDefaults:
    """The packaged table with every canonical row at constant power and one
    voltage-dependent custom row for the Microwave class, which is not a
    canonical ZIP class: only the custom row can drive a CVR response."""
    rows = tomllib.loads((PACKAGED_DEFAULTS / "zip_parameters.toml").read_text())
    constant = {"zp": 0.0, "ip": 0.0, "pp": 1.0, "zq": 0.0, "iq": 0.0, "pq": 1.0}
    for row in rows.values():
        row.update(constant)
    rows["microwave"] = {
        "zp": 0.5,
        "ip": 0.5,
        "pp": 0.0,
        "zq": 0.5,
        "iq": 0.5,
        "pq": 0.0,
        "pf": 0.9,
    }
    text = "\n\n".join(
        "\n".join([f"[{name}]", *(f"{field} = {value}" for field, value in row.items())])
        for name, row in rows.items()
    )
    return ParsedDefaults(str(PACKAGED_DEFAULTS), {"zip_parameters.toml": text})


def _microwave_fleet(*, enable_zip_voltage: bool) -> SteppableFleet:
    text = _hvac_free_hpxml_text()
    injected = text.replace("</Appliances>", _ALWAYS_ON_MICROWAVE + "</Appliances>")
    assert injected != text, "the fixture declares an Appliances section"
    return SteppableFleet.from_hpxml_batch(
        [ParsedHpxml.from_text(injected)],
        str(DENVER_EPW),
        start_time=_BATCH_START,
        duration=3600,
        defaults=_defaults_with_voltage_dependent_microwave(),
        enable_zip_voltage=enable_zip_voltage,
    )


def _microwave_voltage_sweep(fleet: SteppableFleet) -> list[tuple[float, float]]:
    state = fleet.snapshot_state()
    readings: list[tuple[float, float]] = []
    for voltage in _BATCH_VOLTAGES:
        fleet.restore_state(state)
        fleet.set_grid_voltage_all(voltage)
        result = fleet.step()[0].get("result")
        assert result is not None, "the batch fixture's first step succeeds"
        assert "reactive_power_var" in result
        readings.append(
            (_equipment_power_w(fleet, 0, "Microwave"), result["reactive_power_var"])
        )
    return readings


def test_from_hpxml_batch_zip_voltage_toggle_drives_active_and_reactive_cvr() -> None:
    """The default ZIP table responds to voltage in both active and reactive
    power; ``enable_zip_voltage=False`` makes every class constant power, so
    the identical sweep leaves both readings unchanged."""
    cvr = _voltage_sweep(_batch_fleet(enable_zip_voltage=True))
    flat = _voltage_sweep(_batch_fleet(enable_zip_voltage=False))
    defaulted = _voltage_sweep(
        SteppableFleet.from_hpxml_batch(
            [ParsedHpxml.from_text(_hvac_free_hpxml_text())],
            str(DENVER_EPW),
            start_time=_BATCH_START,
            duration=3600,
        )
    )
    assert defaulted == cvr, "enable_zip_voltage defaults to the voltage-dependent table"

    active = [reading[0] for reading in cvr]
    reactive = [reading[1] for reading in cvr]
    assert active[0] < active[1] < active[2], f"active CVR response: {active}"
    assert len(set(reactive)) == 3, f"reactive CVR response: {reactive}"

    assert len({reading[0] for reading in flat}) == 1, f"constant active power: {flat}"
    assert len({reading[1] for reading in flat}) == 1, f"constant reactive power: {flat}"
    assert flat != cvr, "the toggle changed the fleet's voltage response"


def test_from_hpxml_batch_zip_toggle_covers_a_custom_defaults_row() -> None:
    """A custom ``zip_parameters.toml`` row (Microwave, not a canonical ZIP
    class) drives the CVR response when voltage dependence is enabled and is
    rewritten to constant active and reactive power when it is disabled."""
    cvr = _microwave_voltage_sweep(_microwave_fleet(enable_zip_voltage=True))
    flat = _microwave_voltage_sweep(_microwave_fleet(enable_zip_voltage=False))

    microwave = [reading[0] for reading in cvr]
    reactive = [reading[1] for reading in cvr]
    assert microwave[0] > 0.0, "the custom row's equipment draws power"
    assert microwave[0] < microwave[1] < microwave[2], f"custom-row CVR response: {microwave}"
    assert len(set(reactive)) == 3, f"custom-row reactive response: {reactive}"

    assert len({reading[0] for reading in flat}) == 1, f"constant custom-row power: {flat}"
    assert len({reading[1] for reading in flat}) == 1, f"constant reactive power: {flat}"
    assert flat[0][1] > 0.0, "reactive power is present, so its constancy is meaningful"


@pytest.mark.parametrize("handle", [False, True], ids=["path", "parsed-handle"])
def test_from_hpxml_batch_broadcasts_one_weather_over_every_home(handle: bool) -> None:
    weather: str | ParsedWeather = (
        ParsedWeather.from_path(str(DENVER_EPW)) if handle else str(DENVER_EPW)
    )
    fleet = SteppableFleet.from_hpxml_batch(
        _TWO_HOMES, weather, start_time=_BATCH_START, duration=1800
    )

    assert len(fleet) == 2
    entries = fleet.step()
    assert [entry["bldg_id"] for entry in entries] == [0, 1]
    assert all(entry["ok"] for entry in entries)


def test_from_hpxml_batch_accepts_a_per_home_weather_sequence() -> None:
    fleet = SteppableFleet.from_hpxml_batch(
        _TWO_HOMES,
        [str(DENVER_EPW), ParsedWeather.from_path(str(DENVER_EPW))],
        start_time=_BATCH_START,
        duration=1800,
    )

    assert len(fleet) == 2
    entries = fleet.step()
    assert [entry["bldg_id"] for entry in entries] == [0, 1]
    assert all(entry["ok"] for entry in entries)


@pytest.mark.parametrize(
    "detached_source",
    ["hpxml", "weather", "schedule", "defaults"],
)
@pytest.mark.parametrize("enable_zip_voltage", [True, False])
def test_from_hpxml_batch_reuses_parsed_handles_after_source_removal(
    tmp_path: Path, detached_source: str, enable_zip_voltage: bool
) -> None:
    """A parsed handle owns its parse, so batch construction does not read
    the path it was parsed from again, with either voltage setting."""
    hpxml: list[str | ParsedHpxml] = [str(BEOPT_HPXML)]
    weather: str | ParsedWeather = str(DENVER_EPW)
    schedule: str | ParsedSchedule = str(BEOPT_SCHEDULE)
    defaults: str | ParsedDefaults = str(PACKAGED_DEFAULTS)

    if detached_source == "hpxml":
        source = tmp_path / "home.xml"
        shutil.copy(BEOPT_HPXML, source)
        handle = ParsedHpxml.from_path(str(source))
        source.unlink()
        hpxml = [handle]
    elif detached_source == "weather":
        source = tmp_path / "weather.epw"
        shutil.copy(DENVER_EPW, source)
        handle = ParsedWeather.from_path(str(source))
        source.unlink()
        weather = handle
    elif detached_source == "schedule":
        source = tmp_path / "schedule.csv"
        shutil.copy(BEOPT_SCHEDULE, source)
        handle = ParsedSchedule.from_path(
            str(source), weather_meta=ParsedWeather.from_path(str(DENVER_EPW))
        )
        source.unlink()
        schedule = handle
    else:
        source = tmp_path / "defaults"
        shutil.copytree(PACKAGED_DEFAULTS, source)
        handle = ParsedDefaults(str(source))
        shutil.rmtree(source)
        defaults = handle

    fleet = SteppableFleet.from_hpxml_batch(
        hpxml,
        weather,
        schedule_paths=schedule,
        defaults=defaults,
        start_time=_BATCH_START,
        duration=1800,
        enable_zip_voltage=enable_zip_voltage,
    )

    assert len(fleet) == 1
    assert fleet.step()[0]["ok"] is True


def test_from_hpxml_batch_accepts_a_generated_schedule_handle() -> None:
    """A generated schedule exposed by a blueprint is a valid
    ``ParsedSchedule``, not an empty CSV source."""
    config = SimulationConfig(start_time=_BATCH_START, duration=1800)
    dwelling = DwellingBlueprint.from_hpxml(
        str(BEOPT_HPXML), None, str(DENVER_EPW), config
    ).build()
    schedule = dwelling.blueprint().parsed_inputs().schedule

    fleet = SteppableFleet.from_hpxml_batch(
        [str(BEOPT_HPXML)],
        str(DENVER_EPW),
        schedule_paths=schedule,
        config=config,
    )

    assert len(fleet) == 1
    assert fleet.step()[0]["ok"] is True


def test_from_hpxml_batch_keeps_valid_homes_when_one_source_fails() -> None:
    """One unreadable home is reported in ``build_errors`` without
    discarding the other homes, matching ``from_configs`` partial success."""
    fleet = SteppableFleet.from_hpxml_batch(
        [str(BEOPT_HPXML), str(EXAMPLES / "missing_building.xml")],
        str(DENVER_EPW),
        schedule_paths=str(BEOPT_SCHEDULE),
        start_time=_BATCH_START,
        duration=1800,
        bldg_ids=[7, 8],
    )

    assert len(fleet) == 1
    assert [entry["bldg_id"] for entry in fleet.step()] == [7]
    assert len(fleet.build_errors) == 1
    assert fleet.build_errors[0]["bldg_id"] == 8
    assert "missing_building.xml" in fleet.build_errors[0]["error"]


def test_from_hpxml_batch_all_failed_error_keeps_every_cause() -> None:
    """When no home survives, source and blueprint failures both remain
    visible in the aggregate construction error."""
    with pytest.raises(ValueError) as exc_info:
        SteppableFleet.from_hpxml_batch(
            [
                str(EXAMPLES / "missing_building.xml"),
                str(EXAMPLES / "pv_battery_example.xml"),
            ],
            str(DENVER_EPW),
            schedule_paths=str(BEOPT_SCHEDULE),
            start_time=_BATCH_START,
            duration=1800,
            bldg_ids=[7, 8],
            overrides=[None, {"Battery": {"totally_unknown": 1.0}}],
        )

    message = str(exc_info.value)
    assert "all dwellings failed to initialize (2 failure(s))" in message
    assert "dwelling 7:" in message
    assert "missing_building.xml" in message
    assert "dwelling 8:" in message
    assert "totally_unknown" in message


def test_from_hpxml_batch_forwards_bldg_ids_schedules_and_overrides() -> None:
    """The batch constructor forwards each per-home input to its home: the
    result is bitwise the fleet the same ``DwellingConfig`` list builds
    through ``from_configs``, and a dropped override would fail the battery's
    build outright."""
    hpxml = str(EXAMPLES / "pv_battery_example.xml")
    schedule = str(BEOPT_SCHEDULE)
    weather = str(DENVER_EPW)
    config = SimulationConfig(start_time="2019-07-01T12:00:00", duration=7200, time_res=900)
    overrides: list[dict[str, object]] = [
        {"Battery": {"bms_mode": "Manual"}},
        {
            "Battery": {
                "bms_mode": {
                    "SelfConsumption": {
                        "min_soc": 0.1,
                        "max_soc": 0.95,
                        "solar_only_charging": False,
                    }
                }
            }
        },
    ]
    bldg_ids = [7, 8]

    batch = SteppableFleet.from_hpxml_batch(
        [hpxml, hpxml],
        weather,
        schedule_paths=schedule,
        config=config,
        defaults=str(PACKAGED_DEFAULTS),
        bldg_ids=bldg_ids,
        overrides=overrides,
    )
    reference = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=hpxml,
                schedule=schedule,
                weather=weather,
                config=config,
                defaults=str(PACKAGED_DEFAULTS),
                bldg_id=bldg_id,
                overrides=home_overrides,
            )
            for bldg_id, home_overrides in zip(bldg_ids, overrides, strict=True)
        ],
        n_threads=0,
    )

    assert batch.build_errors == []
    batch_first = batch.step()
    reference_first = reference.step()
    assert [entry["bldg_id"] for entry in batch_first] == bldg_ids
    assert [_entry_key(entry) for entry in batch_first] == [
        _entry_key(entry) for entry in reference_first
    ]
    assert _step_keys(batch) == _step_keys(reference)


def test_from_hpxml_batch_forwards_distinct_per_home_schedules(
    tmp_path: Path,
) -> None:
    """A schedule sequence keeps each path or handle on its own home,
    rather than broadcasting one entry or letting parsed handles change the
    positional mapping."""
    rows = BEOPT_SCHEDULE.read_text().splitlines()
    for index, row in enumerate(rows[1:], start=1):
        fields = row.split(",")
        fields[1] = "1.0"
        rows[index] = ",".join(fields)
    high_schedule = tmp_path / "high_cooking_schedule.csv"
    high_schedule.write_text("\n".join(rows) + "\n")
    weather = ParsedWeather.from_path(str(DENVER_EPW))
    high_handle = ParsedSchedule.from_path(str(high_schedule), weather_meta=weather)
    config = SimulationConfig(
        start_time=_BATCH_START,
        duration=3600,
        time_res=60,
        schedule_diversity="off",
    )

    batch = SteppableFleet.from_hpxml_batch(
        _TWO_HOMES,
        weather,
        schedule_paths=[str(BEOPT_SCHEDULE), high_handle],
        config=config,
        bldg_ids=[7, 8],
    )
    low_reference = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=str(BEOPT_HPXML),
                schedule=str(BEOPT_SCHEDULE),
                weather=str(DENVER_EPW),
                config=config,
                bldg_id=7,
            )
        ]
    )
    high_reference = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=str(BEOPT_HPXML),
                schedule=str(high_schedule),
                weather=str(DENVER_EPW),
                config=config,
                bldg_id=8,
            )
        ]
    )

    entries = batch.step()
    assert _entry_key(entries[0]) == _entry_key(low_reference.step()[0])
    assert _entry_key(entries[1]) == _entry_key(high_reference.step()[0])
    low_result = entries[0].get("result")
    high_result = entries[1].get("result")
    assert low_result is not None and high_result is not None
    assert high_result["net_electric_power_w"] > low_result["net_electric_power_w"]


def test_from_hpxml_batch_defaults_the_timestep_to_900_seconds() -> None:
    assert _batch_fleet().time_res_s() == 900.0


def test_from_hpxml_batch_honours_an_explicit_timestep() -> None:
    fleet = SteppableFleet.from_hpxml_batch(
        [str(BEOPT_HPXML)],
        str(DENVER_EPW),
        start_time=_BATCH_START,
        duration=3600,
        dt_seconds=1800.0,
    )
    assert fleet.time_res_s() == 1800.0


def test_from_hpxml_batch_uses_a_supplied_config_verbatim() -> None:
    config = SimulationConfig(
        start_time=_BATCH_START,
        duration=3600,
        time_res=300,
        master_seed=42,
        schedule_diversity="off",
        warmup=None,
    )
    fleet = SteppableFleet.from_hpxml_batch(
        [str(BEOPT_HPXML)], str(DENVER_EPW), config=config
    )
    reference = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=str(BEOPT_HPXML),
                schedule=None,
                weather=str(DENVER_EPW),
                config=config,
            )
        ]
    )

    assert fleet.time_res_s() == 300.0
    assert fleet.total_steps() == 12
    assert _step_keys(fleet) == _step_keys(reference)


def test_from_hpxml_batch_requires_the_span_without_a_config() -> None:
    with pytest.raises(ValueError, match="start_time is required"):
        SteppableFleet.from_hpxml_batch(
            [str(BEOPT_HPXML)], str(DENVER_EPW), duration=3600
        )
    with pytest.raises(ValueError, match="duration is required"):
        SteppableFleet.from_hpxml_batch(
            [str(BEOPT_HPXML)], str(DENVER_EPW), start_time=_BATCH_START
        )


@pytest.mark.parametrize(
    "call",
    [
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                [str(BEOPT_HPXML)],
                str(DENVER_EPW),
                config=SimulationConfig(start_time=_BATCH_START, duration=3600),
                start_time=_BATCH_START,
            ),
            id="start_time",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                [str(BEOPT_HPXML)],
                str(DENVER_EPW),
                config=SimulationConfig(start_time=_BATCH_START, duration=3600),
                duration=3600,
            ),
            id="duration",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                [str(BEOPT_HPXML)],
                str(DENVER_EPW),
                config=SimulationConfig(start_time=_BATCH_START, duration=3600),
                dt_seconds=900.0,
            ),
            id="dt_seconds",
        ),
    ],
)
def test_from_hpxml_batch_config_excludes_the_span_keywords(
    call: Callable[[], SteppableFleet],
) -> None:
    with pytest.raises(ValueError, match="alongside config"):
        call()


@pytest.mark.parametrize(
    ("call", "match"),
    [
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                [], str(DENVER_EPW), start_time=_BATCH_START, duration=3600
            ),
            "at least one",
            id="empty-batch",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                str(BEOPT_HPXML), str(DENVER_EPW), start_time=_BATCH_START, duration=3600
            ),
            "hpxml_paths must be a sequence",
            id="single-string-batch",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                _TWO_HOMES, [str(DENVER_EPW)], start_time=_BATCH_START, duration=3600
            ),
            "expected one per HPXML document",
            id="weather_paths",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                _TWO_HOMES,
                str(DENVER_EPW),
                start_time=_BATCH_START,
                duration=3600,
                schedule_paths=[str(BEOPT_SCHEDULE)],
            ),
            "expected one per HPXML document",
            id="schedule_paths",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                _TWO_HOMES,
                str(DENVER_EPW),
                start_time=_BATCH_START,
                duration=3600,
                bldg_ids=[1],
            ),
            "expected one per HPXML document",
            id="bldg_ids",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                _TWO_HOMES,
                str(DENVER_EPW),
                start_time=_BATCH_START,
                duration=3600,
                overrides=[None],
            ),
            "expected one per HPXML document",
            id="overrides",
        ),
    ],
)
def test_from_hpxml_batch_rejects_malformed_batches(
    call: Callable[[], SteppableFleet], match: str
) -> None:
    with pytest.raises(ValueError, match=match):
        call()


@pytest.mark.parametrize("dt_seconds", [float("nan"), float("inf"), 0.0, -900.0, 60.5])
def test_from_hpxml_batch_rejects_an_invalid_timestep(dt_seconds: float) -> None:
    with pytest.raises(ValueError, match="dt_seconds"):
        SteppableFleet.from_hpxml_batch(
            [str(BEOPT_HPXML)],
            str(DENVER_EPW),
            start_time=_BATCH_START,
            duration=3600,
            dt_seconds=dt_seconds,
        )


def test_from_hpxml_batch_rejects_a_negative_thread_count() -> None:
    with pytest.raises(ValueError, match="n_threads"):
        SteppableFleet.from_hpxml_batch(
            [str(BEOPT_HPXML)],
            str(DENVER_EPW),
            start_time=_BATCH_START,
            duration=3600,
            n_threads=-1,
        )

# ---------------------------------------------------------------------------
# SteppableFleet zero-copy buffer stepping
# ---------------------------------------------------------------------------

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
    assert [_entry_key(entry) for entry in fleet.step()] == [
        _entry_key(entry) for entry in scalar.step()
    ]

    read_only, scalar = _buffered_pair()
    for index, voltage in enumerate(voltages):
        scalar.set_grid_voltage(index, voltage)
    read_only.set_grid_voltages(
        memoryview(array("d", voltages)).toreadonly()
    )
    assert [_entry_key(entry) for entry in read_only.step()] == [
        _entry_key(entry) for entry in scalar.step()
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
        assert [_entry_key(entry) for entry in fleet.step()] == [
            _entry_key(entry) for entry in reference.step()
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


def _assembled_mixed_batch_fleet(*, enable_zip_voltage: bool) -> SteppableFleet:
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
    fleet = _assembled_mixed_batch_fleet(enable_zip_voltage=enable_zip_voltage)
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
        fleet = _batch_fleet(enable_zip_voltage=enable_zip_voltage)
        plan = fleet.observation_plan(["total_power_w", "reactive_power_var"])
        state = fleet.snapshot_state()
        sweep: list[tuple[float, float]] = []
        for voltage in _BATCH_VOLTAGES:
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
