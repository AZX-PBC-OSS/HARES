"""Tests for SteppableFleet Python bindings."""

from __future__ import annotations

import re
import shutil
import struct
import sys
import threading
import tomllib
from collections.abc import Callable
from pathlib import Path

import pytest

from hares import (
    ControlSignal,
    DwellingBlueprint,
    DwellingConfig,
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
