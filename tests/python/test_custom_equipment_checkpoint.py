"""Checkpointing a dwelling that carries Python-implemented custom equipment.

The round-trip resume, the adversarial envelope rejections that must fail
closed before the subclass's ``load_state`` sees its bytes, atomic rollback,
warm-up participation, multi-segment ``SimulationPlan`` runs and the eager
pickle refusal.

The adapter's envelope primitives (bad magic, invalid restored ``CoreOutput``,
non-finite restored telemetry) are exercised in
``crates/hares-python/src/py_custom_equipment.rs`` where a crafted
``PyEquipmentBlob`` can be serialized directly; a Python test cannot produce a
valid-CRC envelope for an arbitrary payload without re-implementing
CRC-32/ISCSI.
"""

from __future__ import annotations

import json
import math
import pickle
import traceback
from collections.abc import Sequence
from datetime import datetime, timedelta
from typing import Any, NamedTuple, TypedDict

import numpy as np
import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER, reports_for

from hares import (
    CoreCapabilities,
    CoreOutput,
    CustomEquipment,
    Dwelling,
    DwellingBlueprint,
    EndUse,
    EquipmentDescriptor,
    Mode,
    PortDeclaration,
    ReportSpec,
    ResolvedElectricalServiceDict,
    SimulationConfig,
    TelemetryField,
    ThermalCategory,
)
from hares._hares import (
    HaresCallbackError,
    HaresConfigError,
    HaresEquipmentError,
    HaresSimulationError,
)
from hares.rl.vec_env import VecDwellingGymEnv
from hares.simulation_plan import SimulationPlan


class StoreFailure(RuntimeError):
    """A custom equipment hook failure with a distinctive type and args."""


class _StatePair(NamedTuple):
    left: int
    right: int


class _StoreSpec(TypedDict, total=False):
    """The keyword arguments one ``StatefulStore`` factory carries."""

    name: str
    checkpoint_version: int
    equipment_type: str
    fail_save: bool
    fail_load_once: bool
    fail_load_always: bool
    invalid_save: bool


class StatefulStore(CustomEquipment):
    """A stateful custom store.

    Its Python-side ``energy_j`` advances every step, it publishes a telemetry
    channel, sets a stored energy and reports a charging mode, so a checkpoint
    that loses any of those diverges on the next step. ``draws`` is its
    stochastic state, reset by ``reset_stochastic_state``; ``load_state``
    records every payload it receives so a test can prove the adapter rejected
    a blob before calling it.
    """

    def __init__(
        self,
        captured: dict[str, StatefulStore],
        *,
        name: str = "PyStore",
        checkpoint_version: int = 1,
        equipment_type: str = "PyStore",
        fail_save: bool = False,
        fail_load_once: bool = False,
        fail_load_always: bool = False,
        invalid_save: bool = False,
    ) -> None:
        super().__init__()
        self._captured = captured
        self.instance_name = name
        self._checkpoint_version = checkpoint_version
        self._equipment_type = equipment_type
        self.fail_save = fail_save
        self.fail_load_once = fail_load_once
        self.fail_load_always = fail_load_always
        self.fail_load_on_payload: float | None = None
        self.invalid_save = invalid_save
        self.energy_j = 0.0
        self.draws = 0
        self.load_state_payloads: list[bytes] = []

    def descriptor(self) -> EquipmentDescriptor:
        return EquipmentDescriptor(
            name=self.instance_name,
            end_use=EndUse.OTHER,
            equipment_type=self._equipment_type,
            core_capabilities=CoreCapabilities.ELECTRIC | CoreCapabilities.HAS_MODE,
            telemetry_fields=[TelemetryField("charge", "W", "power")],
        )

    def ports(self):
        return [PortDeclaration.electrical(), PortDeclaration.thermal(1)]

    def init(self, context):
        self._captured[self.instance_name] = self
        return CoreOutput(
            electric_w=0.0,
            electric_convention="consumption",
            operating_mode=Mode.Off,
        )

    def step(self, env, dt_s, ports):
        self.energy_j += 250.0 * dt_s
        self.draws += 1
        ports.add_electrical(active_power_w=250.0)
        ports.add_thermal(zone=1, sensible_w=250.0, category=ThermalCategory.InternalGain)
        self.set_output("charge", self.energy_j)
        self.set_stored_energy_j(self.energy_j)
        return CoreOutput(
            electric_w=250.0,
            electric_convention="consumption",
            operating_mode=Mode.Charging,
        )

    # `Any` because the invalid-return case deliberately breaks the base
    # `-> bytes` contract to exercise the adapter's extraction failure.
    def save_state(self) -> Any:
        if self.fail_save:
            raise StoreFailure("save_state failed", 1)
        if self.invalid_save:
            return 7
        return repr(self.energy_j).encode()

    def load_state(self, state: bytes) -> None:
        self.load_state_payloads.append(bytes(state))
        # Mutate first: a raising load must be rolled back, not merely
        # skipped.
        self.energy_j = -1.0
        restored_energy = float(state.decode())
        if self.fail_load_once or self.fail_load_always:
            self.fail_load_once = False
            raise StoreFailure("load_state failed", 2)
        if restored_energy == self.fail_load_on_payload:
            raise StoreFailure("load_state rollback failed", 3)
        self.energy_j = restored_energy

    def checkpoint_version(self) -> int:
        return self._checkpoint_version

    def reset_stochastic_state(self) -> None:
        self.draws = 0


def _blueprint(
    *, reports: Sequence[ReportSpec] = (), disable_warmup: bool = True
) -> DwellingBlueprint:
    kwargs = {
        "start_time": "2019-01-01T00:00:00",
        "duration": 600,
        "time_res": 60,
        "master_seed": 0,
        "reports": list(reports),
    }
    if disable_warmup:
        kwargs["warmup"] = None
    return DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(**kwargs),
    )


def _build(
    *,
    reports: Sequence[ReportSpec] = (),
    specs: Sequence[_StoreSpec] | None = None,
    disable_warmup: bool = True,
):
    """Builds a dwelling with one ``StatefulStore`` per spec, returning the
    dwelling and a name-keyed map of the live instances."""
    captured: dict[str, StatefulStore] = {}
    bp = _blueprint(reports=reports, disable_warmup=disable_warmup)
    effective_specs: list[_StoreSpec] = list(specs) if specs is not None else [{}]
    for spec in effective_specs:
        bp.add_custom_equipment(lambda spec=spec: StatefulStore(captured, **spec))
    dw = bp.build()
    dw.initialize()
    return dw, captured


def _snapshot(dw: Dwelling, name: str) -> tuple[float | None, str | None, dict[str, float]]:
    equipment = next(eq for eq in dw.equipment() if eq.name == name)
    return (
        equipment.core_output.electric_w,
        equipment.core_output.operating_mode,
        dict(equipment.telemetry()),
    )


def _custom_blob(
    state: bytes, name: str = "PyStore"
) -> tuple[dict[str, Any], dict[str, Any]]:
    """The outer checkpoint document and the named equipment's state entry."""
    document = json.loads(state)
    entry = next(e for e in document["equipment_states"] if e["name"] == name)
    return document, entry


def _load_document(dw: Dwelling, document: dict[str, Any]) -> None:
    dw.load_state(json.dumps(document).encode())


# ---------------------------------------------------------------------------
# Round-trip resume
# ---------------------------------------------------------------------------


def test_round_trip_resumes_state_caches_and_outputs():
    continuous, continuous_stores = _build(reports=reports_for(0))
    for _ in range(3):
        continuous.step()
    state = bytes(continuous.save_state())
    continuous_store = continuous_stores["PyStore"]
    saved_energy = continuous_store.energy_j

    resumed, resumed_stores = _build(reports=reports_for(0))
    resumed.load_state(state)
    resumed_store = resumed_stores["PyStore"]

    # The cached CoreOutput, telemetry, mode and Python state restore before
    # the next step runs.
    assert _snapshot(resumed, "PyStore") == _snapshot(continuous, "PyStore")
    assert resumed_store.energy_j == saved_energy

    continuous_steps = [continuous.step() for _ in range(3)]
    resumed_steps = [resumed.step() for _ in range(3)]
    assert resumed_steps == continuous_steps
    assert resumed_store.energy_j == continuous_store.energy_j
    assert _snapshot(resumed, "PyStore") == _snapshot(continuous, "PyStore")

    continuous_frame = continuous.finish().reports[0].table()
    resumed_frame = resumed.finish().reports[0].table()
    assert continuous_frame.columns == resumed_frame.columns
    for column in continuous_frame.columns:
        assert continuous_frame[column].to_list() == resumed_frame[column].to_list(), column


def test_binary_checkpoint_round_trips_custom_equipment_and_preserves_hook_errors():
    continuous, continuous_stores = _build(reports=reports_for(0))
    for _ in range(3):
        continuous.step()
    state = bytes(continuous.save_checkpoint(format="binary"))
    assert state.startswith(b"HARESDC\0")
    saved_energy = continuous_stores["PyStore"].energy_j

    resumed, resumed_stores = _build(reports=reports_for(0))
    resumed.load_state(state)
    assert resumed_stores["PyStore"].energy_j == saved_energy
    assert _snapshot(resumed, "PyStore") == _snapshot(continuous, "PyStore")
    for _ in range(3):
        assert resumed.step() == continuous.step()
    assert resumed_stores["PyStore"].energy_j == continuous_stores["PyStore"].energy_j

    failing, _ = _build(specs=[{"fail_save": True}])
    failing.step()
    with pytest.raises(StoreFailure) as excinfo:
        failing.save_state(format="binary")
    assert excinfo.value.args == ("save_state failed", 1)


def test_nullable_telemetry_withdrawal_round_trips_checkpoint():
    class NullableStore(StatefulStore):
        def descriptor(self) -> EquipmentDescriptor:
            return EquipmentDescriptor(
                name="PyNullableStore",
                end_use=EndUse.OTHER,
                equipment_type="PyNullableStore",
                core_capabilities=CoreCapabilities.ELECTRIC | CoreCapabilities.HAS_MODE,
                telemetry_fields=[
                    TelemetryField("charge", "W", "power", nullable=True)
                ],
            )

        def step(self, env, dt_s, ports):
            self.energy_j += 250.0 * dt_s
            ports.add_electrical(active_power_w=250.0)
            self.clear_output("charge")
            return CoreOutput(
                electric_w=250.0,
                electric_convention="consumption",
                operating_mode=Mode.Charging,
            )

    def build():
        captured: dict[str, StatefulStore] = {}
        bp = _blueprint(reports=reports_for(0))

        def factory() -> NullableStore:
            instance = NullableStore(captured)
            instance.instance_name = "PyNullableStore"
            return instance

        bp.add_custom_equipment(factory)
        dw = bp.build()
        dw.initialize()
        return dw, captured

    continuous, continuous_stores = build()
    continuous.step()
    state = bytes(continuous.save_state())

    resumed, resumed_stores = build()
    resumed.load_state(state)
    resumed_snapshot = _snapshot(resumed, "PyNullableStore")
    continuous_snapshot = _snapshot(continuous, "PyNullableStore")
    assert resumed_snapshot[:2] == continuous_snapshot[:2]
    assert math.isnan(resumed_snapshot[2]["charge"])
    assert math.isnan(continuous_snapshot[2]["charge"])

    assert resumed.step() == continuous.step()
    assert resumed_stores["PyNullableStore"].energy_j == continuous_stores[
        "PyNullableStore"
    ].energy_j
    continuous_frame = continuous.finish().reports[0].table()
    resumed_frame = resumed.finish().reports[0].table()
    column = "equipment:PyNullableStore:charge"
    assert resumed_frame[column].to_list() == continuous_frame[column].to_list()
    assert resumed_frame[column].null_count() == 2


def test_successful_steps_refresh_the_base_mode_seen_by_update_control():
    instances = []

    class ModeTransitions(CustomEquipment):
        def __init__(self):
            super().__init__()
            self.inherited_modes = []
            self.requested_mode = Mode.Standby

        def descriptor(self):
            return EquipmentDescriptor(
                name="PyModeTransitions",
                end_use=EndUse.OTHER,
                equipment_type="PyModeTransitions",
                core_capabilities=CoreCapabilities.ELECTRIC | CoreCapabilities.HAS_MODE,
            )

        def ports(self):
            return [PortDeclaration.electrical()]

        def init(self, context):
            return CoreOutput(
                electric_w=1.0,
                electric_convention="consumption",
                operating_mode=Mode.Charging,
            )

        def update_control(self, env):
            inherited = super().update_control(env)
            self.inherited_modes.append(inherited)
            return self.requested_mode

        def step(self, env, dt_s, ports):
            return CoreOutput(
                electric_w=0.0,
                electric_convention="consumption",
                operating_mode=self.requested_mode,
            )

    bp = _blueprint()

    def factory():
        instance = ModeTransitions()
        instances.append(instance)
        return instance

    bp.add_custom_equipment(factory)
    dw = bp.build()
    dw.initialize()
    model = instances[-1]

    dw.step()
    dw.step()

    assert model.inherited_modes == [Mode.Charging, Mode.Standby]


def test_restore_updates_the_base_mode_seen_by_update_control():
    instances = []

    class ModeReader(CustomEquipment):
        def __init__(self):
            super().__init__()
            self.requested_mode = Mode.Off
            self.inherited_modes = []

        def descriptor(self):
            return EquipmentDescriptor(
                name="PyModeReader",
                end_use=EndUse.OTHER,
                equipment_type="PyModeReader",
                core_capabilities=CoreCapabilities.HAS_MODE,
            )

        def init(self, context):
            return CoreOutput(operating_mode=Mode.Off)

        def update_control(self, env):
            inherited = super().update_control(env)
            self.inherited_modes.append(inherited)
            return self.requested_mode

        def step(self, env, dt_s, ports):
            return CoreOutput(operating_mode=self.requested_mode)

    def build() -> Dwelling:
        bp = _blueprint()

        def factory() -> ModeReader:
            instance = ModeReader()
            instances.append(instance)
            return instance

        bp.add_custom_equipment(factory)
        dw = bp.build()
        dw.initialize()
        return dw

    continuous = build()
    continuous_model = instances[-1]
    continuous_model.requested_mode = Mode.Standby
    continuous.step()
    state = bytes(continuous.save_state())

    resumed = build()
    resumed_model = instances[-1]
    resumed_model.requested_mode = Mode.Standby
    resumed.load_state(state)
    assert _snapshot(resumed, "PyModeReader")[1] == "Standby"

    continuous.step()
    resumed.step()

    assert continuous_model.inherited_modes[-1] == Mode.Standby
    assert resumed_model.inherited_modes[-1] == continuous_model.inherited_modes[-1]


def test_snapshot_state_and_restore_state_round_trip():
    dw, stores = _build()
    for _ in range(2):
        dw.step()
    saved_energy = stores["PyStore"].energy_j
    saved_snapshot = _snapshot(dw, "PyStore")
    snapshot = bytes(dw.snapshot_state())

    for _ in range(3):
        dw.step()
    assert stores["PyStore"].energy_j != saved_energy

    dw.restore_state(snapshot)
    assert stores["PyStore"].energy_j == saved_energy
    assert _snapshot(dw, "PyStore") == saved_snapshot


def test_save_checkpoint_matches_save_state():
    dw, _stores = _build()
    dw.step()
    assert bytes(dw.save_checkpoint()) == bytes(dw.save_state())


# ---------------------------------------------------------------------------
# Adversarial rejection before the subclass sees its bytes
# ---------------------------------------------------------------------------


def test_corrupted_crc_fails_closed_before_python_load_state():
    donor, donor_stores = _build()
    for _ in range(2):
        donor.step()
    state = bytes(donor.save_state())
    checkpoint_payload = donor_stores["PyStore"].save_state()

    document, entry = _custom_blob(state)
    # Past the 4-byte version prefix: the postcard payload's CRC-32/ISCSI
    # suffix must catch the flip.
    entry["blob"][6] ^= 0x01

    resumed, resumed_stores = _build()
    with pytest.raises(HaresEquipmentError, match="deserialization failed"):
        _load_document(resumed, document)
    # The core's rollback reloads the pre-restore snapshot, so the hook did
    # run once with trusted bytes and never with the checkpoint's.
    assert resumed_stores["PyStore"].load_state_payloads
    assert checkpoint_payload not in resumed_stores["PyStore"].load_state_payloads


def test_truncated_blob_fails_closed():
    donor, _donor_stores = _build()
    donor.step()
    state = bytes(donor.save_state())

    document, entry = _custom_blob(state)
    entry["blob"] = entry["blob"][:3]

    resumed, _resumed_stores = _build()
    with pytest.raises(HaresEquipmentError, match="too short"):
        _load_document(resumed, document)


def test_user_checkpoint_version_mismatch_fails_closed():
    donor, donor_stores = _build()
    for _ in range(2):
        donor.step()
    state = bytes(donor.save_state())
    checkpoint_payload = donor_stores["PyStore"].save_state()

    resumed, resumed_stores = _build(specs=[{"checkpoint_version": 2}])
    with pytest.raises(HaresEquipmentError, match="version mismatch"):
        resumed.load_state(state)
    assert resumed_stores["PyStore"].load_state_payloads
    assert checkpoint_payload not in resumed_stores["PyStore"].load_state_payloads
    assert resumed_stores["PyStore"].energy_j == 0.0


def test_descriptor_fingerprint_mismatch_fails_closed():
    donor, donor_stores = _build()
    for _ in range(2):
        donor.step()
    state = bytes(donor.save_state())
    checkpoint_payload = donor_stores["PyStore"].save_state()

    # Same name and id, a different declaration: the fingerprint, not the
    # identity match, is what rejects it.
    resumed, resumed_stores = _build(specs=[{"equipment_type": "PyStoreV2"}])
    with pytest.raises(HaresEquipmentError, match="fingerprint"):
        resumed.load_state(state)
    assert resumed_stores["PyStore"].load_state_payloads
    assert checkpoint_payload not in resumed_stores["PyStore"].load_state_payloads


def test_restoring_missing_custom_equipment_fails_closed():
    donor, _donor_stores = _build()
    donor.step()
    state = bytes(donor.save_state())

    # No custom equipment at all: the equipment-count match fails.
    resumed, _resumed_stores = _build(specs=[])
    with pytest.raises(HaresConfigError, match="equipment count mismatch"):
        resumed.load_state(state)


def test_restoring_mismatched_custom_equipment_name_fails_closed():
    donor, _donor_stores = _build()
    donor.step()
    state = bytes(donor.save_state())

    resumed, resumed_stores = _build(specs=[{"name": "PyOtherStore"}])
    with pytest.raises(HaresConfigError, match="missing equipment state"):
        resumed.load_state(state)
    assert resumed_stores["PyOtherStore"].load_state_payloads == []


# ---------------------------------------------------------------------------
# Atomic rollback and traceback preservation
# ---------------------------------------------------------------------------


def test_load_state_exception_preserves_traceback_and_rolls_back():
    dw, stores = _build()
    for _ in range(2):
        dw.step()
    state = bytes(dw.save_state())
    store = stores["PyStore"]
    pre_restore = store.energy_j
    store.fail_load_once = True

    with pytest.raises(StoreFailure) as excinfo:
        dw.load_state(state)

    assert excinfo.value.args == ("load_state failed", 2)
    frames = [frame.name for frame in traceback.extract_tb(excinfo.tb)]
    assert "load_state" in frames
    # The failed restore rolled the partially mutated state back.
    assert store.energy_j == pre_restore


def test_failed_rollback_preserves_container_subclass_bindings():
    class TupleStore(StatefulStore):
        def __init__(self, captured: dict[str, StatefulStore]) -> None:
            super().__init__(captured)
            self.pair = _StatePair(1, 2)

        def load_state(self, state: bytes) -> None:
            raise StoreFailure("load_state failed", 2)

    captured: dict[str, StatefulStore] = {}
    bp = _blueprint()
    bp.add_custom_equipment(lambda: TupleStore(captured))
    dw = bp.build()
    dw.initialize()
    store = captured["PyStore"]
    assert isinstance(store, TupleStore)

    with pytest.raises(StoreFailure, match="load_state failed"):
        dw.load_state(bytes(dw.save_state()))

    assert store.pair == _StatePair(1, 2)
    assert isinstance(store.pair, _StatePair)


def test_persistent_load_state_failure_rolls_back_the_python_state():
    dw, stores = _build(specs=[{"fail_load_always": True}])
    for _ in range(2):
        dw.step()
    state = bytes(dw.save_state())
    store = stores["PyStore"]
    pre_restore = store.energy_j
    pre_restore_payloads = list(store.load_state_payloads)

    with pytest.raises(StoreFailure, match="load_state failed"):
        dw.load_state(state)

    assert store.energy_j == pre_restore
    assert store.load_state_payloads == pre_restore_payloads


def test_companion_failure_restores_custom_state_when_rollback_hook_fails():
    dw, stores = _build(specs=[{"name": "PyStore"}, {"name": "PyCompanion"}])
    for _ in range(3):
        dw.step()
    state = bytes(dw.save_state())
    for _ in range(2):
        dw.step()
    store = stores["PyStore"]
    pre_restore = store.energy_j
    pre_restore_snapshot = _snapshot(dw, "PyStore")
    store.fail_load_on_payload = pre_restore

    document, companion = _custom_blob(state, "PyCompanion")
    companion["blob"][6] ^= 0x01

    with pytest.raises(StoreFailure, match="load_state rollback failed"):
        _load_document(dw, document)
    # The incoming load committed the checkpoint's caches before the rollback
    # hook failed, so both the Python state and the adapter's caches must be
    # restored to the whole-transaction pre-restore point.
    assert store.energy_j == pre_restore
    assert _snapshot(dw, "PyStore") == pre_restore_snapshot


def test_failed_rollback_does_not_strand_later_custom_equipment():
    dw, stores = _build(
        specs=[
            {"name": "PyStore"},
            {"name": "PyMiddle"},
            {"name": "PyCompanion"},
        ]
    )
    for _ in range(3):
        dw.step()
    state = bytes(dw.save_state())
    checkpoint_energy = stores["PyMiddle"].energy_j
    for _ in range(2):
        dw.step()
    pre_restore = stores["PyMiddle"].energy_j
    stores["PyStore"].fail_load_on_payload = stores["PyStore"].energy_j

    document, companion = _custom_blob(state, "PyCompanion")
    companion["blob"][6] ^= 0x01

    with pytest.raises(StoreFailure, match="load_state rollback failed"):
        _load_document(dw, document)

    assert stores["PyMiddle"].energy_j == pre_restore
    assert stores["PyMiddle"].energy_j != checkpoint_energy


def test_failed_rollback_restores_the_base_mode_seen_by_update_control():
    captured: dict[str, Any] = {}

    class ModeStore(CustomEquipment):
        """Records the base mode its ``super().update_control()`` call reads."""

        def __init__(self) -> None:
            super().__init__()
            self.energy_j = 0.0
            self.requested_mode = Mode.Off
            self.inherited_modes: list[Mode] = []
            self.fail_load_on_payload: float | None = None

        def descriptor(self) -> EquipmentDescriptor:
            return EquipmentDescriptor(
                name="PyModeStore",
                end_use=EndUse.OTHER,
                equipment_type="PyModeStore",
                core_capabilities=CoreCapabilities.ELECTRIC | CoreCapabilities.HAS_MODE,
            )

        def ports(self):
            return [PortDeclaration.electrical()]

        def init(self, context):
            captured["PyModeStore"] = self
            return CoreOutput(
                electric_w=0.0,
                electric_convention="consumption",
                operating_mode=Mode.Off,
            )

        def update_control(self, env):
            inherited = super().update_control(env)
            self.inherited_modes.append(inherited)
            return self.requested_mode

        def step(self, env, dt_s, ports):
            self.energy_j += 250.0 * dt_s
            ports.add_electrical(active_power_w=250.0)
            return CoreOutput(
                electric_w=250.0,
                electric_convention="consumption",
                operating_mode=self.requested_mode,
            )

        def save_state(self):
            return repr(self.energy_j).encode()

        def load_state(self, state: bytes) -> None:
            self.energy_j = float(state.decode())
            if self.fail_load_on_payload == self.energy_j:
                raise StoreFailure("load_state rollback failed", 3)

        def checkpoint_version(self) -> int:
            return 1

    bp = _blueprint()
    bp.add_custom_equipment(lambda: ModeStore())
    bp.add_custom_equipment(lambda: StatefulStore(captured, name="PyCompanion"))
    dw = bp.build()
    dw.initialize()
    store: ModeStore = captured["PyModeStore"]

    # The checkpoint records Standby; the live run then advances to Charging.
    store.requested_mode = Mode.Standby
    dw.step()
    state = bytes(dw.save_state())
    store.requested_mode = Mode.Charging
    dw.step()
    store.fail_load_on_payload = store.energy_j

    # The incoming load succeeds and mirrors the checkpoint's Standby mode; the
    # corrupted companion then makes the core's rollback reload fail on this
    # store's pre-restore payload.
    document, companion = _custom_blob(state, "PyCompanion")
    companion["blob"][6] ^= 0x01

    with pytest.raises(StoreFailure, match="load_state rollback failed"):
        _load_document(dw, document)

    dw.step()
    assert store.inherited_modes[-1] == Mode.Charging


def test_another_component_failure_rolls_back_custom_equipment():
    dw, stores = _build(specs=[{"name": "PyStore"}, {"name": "PyCompanion"}])
    for _ in range(3):
        dw.step()
    state = bytes(dw.save_state())
    # Advance past the checkpoint so the pre-restore state differs from it.
    for _ in range(2):
        dw.step()
    pre_restore = stores["PyStore"].energy_j

    document, companion = _custom_blob(state, "PyCompanion")
    companion["blob"][6] ^= 0x01

    with pytest.raises(HaresEquipmentError, match="deserialization failed"):
        _load_document(dw, document)
    assert stores["PyStore"].energy_j == pre_restore
    assert _snapshot(dw, "PyStore")[2]["charge"] == pre_restore


@pytest.mark.parametrize("method_name", ["save_state", "save_checkpoint", "snapshot_state"])
def test_save_state_exception_preserves_traceback(method_name):
    dw, _stores = _build(specs=[{"fail_save": True}])
    dw.step()

    with pytest.raises(StoreFailure) as excinfo:
        getattr(dw, method_name)()

    assert excinfo.value.args == ("save_state failed", 1)
    frames = [frame.name for frame in traceback.extract_tb(excinfo.tb)]
    assert "save_state" in frames


def test_save_state_invalid_return_type_fails_closed():
    dw, _stores = _build(specs=[{"invalid_save": True}])
    dw.step()
    with pytest.raises(TypeError, match="must return bytes"):
        dw.save_state()


def test_save_state_rejects_a_sequence_instead_of_bytes():
    class SequenceStore(StatefulStore):
        def save_state(self) -> Any:
            return [1, 2, 3]

    captured: dict[str, StatefulStore] = {}
    bp = _blueprint()
    bp.add_custom_equipment(lambda: SequenceStore(captured))
    dw = bp.build()
    dw.initialize()

    with pytest.raises(TypeError, match="bytes"):
        dw.save_state()


def test_checkpoint_namespace_access_refuses_reentry_without_deadlocking():
    captured: dict[str, Any] = {}

    class ReentrantNamespace(StatefulStore):
        def __getattribute__(self, name: str):
            if name == "__dict__":
                reads = captured.get("namespace_reads", 0) + 1
                captured["namespace_reads"] = reads
                if reads in (1, 4):
                    captured["dwelling"].health()
            return super().__getattribute__(name)

    bp = _blueprint()
    bp.add_custom_equipment(lambda: ReentrantNamespace(captured))
    dw = bp.build()
    dw.initialize()
    captured["dwelling"] = dw

    with pytest.raises(HaresCallbackError, match="re-enter"):
        dw.save_state()

    store = captured["PyStore"]
    store.fail_load_once = True
    with pytest.raises(StoreFailure, match="load_state failed"):
        dw.load_state(bytes(dw.save_state()))


# ---------------------------------------------------------------------------
# Warm-up and multi-segment runs
# ---------------------------------------------------------------------------


def test_warmup_resets_stochastic_state_and_preserves_physical_state():
    dw, stores = _build(disable_warmup=False)
    assert dw.health().warmup.outcome == "ran"
    store = stores["PyStore"]
    assert store.draws == 0, "warm-up must reset the stochastic state"
    assert store.energy_j > 0.0, "warm-up's physical state is preserved"


def test_simulation_plan_runs_custom_equipment_across_segments():
    """A multi-segment ``SimulationPlan`` rebuilds its equipment per segment
    by design (segments may swap equipment) and transfers the building state
    through ``restore_building_state``, so each segment's factory gets a
    fresh instance and the plan's frame carries the equipment's declared
    telemetry column for every segment."""
    captured: dict[str, StatefulStore] = {}
    instances: list[StatefulStore] = []

    def setup(bp: DwellingBlueprint) -> None:
        def factory() -> StatefulStore:
            instance = StatefulStore(captured)
            instances.append(instance)
            return instance

        bp.add_custom_equipment(factory)

    plan = SimulationPlan(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        time_res_s=60,
        warmup=None,
    )
    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 0),
        end=datetime(2024, 1, 1, 0, 10),
        setup=setup,
    )
    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 10),
        end=datetime(2024, 1, 1, 0, 20),
        setup=setup,
    )
    results = plan.run()

    assert sorted(results["segment"].unique().to_list()) == [0, 1]
    assert len(instances) == 2
    assert instances[0] is not instances[1]
    assert [instance.energy_j for instance in instances] == [150_000.0, 150_000.0]
    assert [instance.draws for instance in instances] == [10, 10]

    # The default verbosity-0 report carries the declared telemetry column,
    # and each segment's charge advances from its own fresh instance.
    charge_column = "equipment:PyStore:charge"
    assert charge_column in results.columns
    assert results[charge_column].to_list() == [
        15_000.0 * (step + 1) for step in range(10)
    ] * 2


def test_assembled_checkpoint_resume_matches_uninterrupted_run():
    """A warmed-up dwelling carrying a factory-registered stateful custom
    equipment checkpoints and resumes into a fresh dwelling whose subsequent
    steps and finished frame match the uninterrupted run exactly, the custom
    equipment's Python state included."""
    continuous, continuous_stores = _build(
        reports=reports_for(0), disable_warmup=False
    )
    for _ in range(3):
        continuous.step()
    state = bytes(continuous.save_state())
    saved_energy = continuous_stores["PyStore"].energy_j

    resumed, resumed_stores = _build(reports=reports_for(0), disable_warmup=False)
    resumed.load_state(state)
    assert resumed_stores["PyStore"].energy_j == saved_energy
    assert _snapshot(resumed, "PyStore") == _snapshot(continuous, "PyStore")

    for _ in range(3):
        assert resumed.step() == continuous.step()
    assert resumed_stores["PyStore"].energy_j == continuous_stores["PyStore"].energy_j

    continuous_frame = continuous.finish().reports[0].table()
    resumed_frame = resumed.finish().reports[0].table()
    assert continuous_frame.columns == resumed_frame.columns
    for column in continuous_frame.columns:
        assert continuous_frame[column].to_list() == resumed_frame[column].to_list(), column


def test_deeply_nested_namespace_checkpoints_and_rolls_back():
    """Checkpoint save, load, and rollback succeed on deeply nested built-in
    containers without exhausting the native thread stack."""
    depth = 2_500

    class DeepStore(StatefulStore):
        def __init__(self, captured: dict[str, StatefulStore]) -> None:
            super().__init__(captured)
            self.leaf: list[int] = [1]
            nested: Any = self.leaf
            for level in range(depth):
                nested = {"next": nested} if level % 2 == 0 else [nested]
            self.deep_state: Any = nested
            self.corrupt_and_fail = False

        def load_state(self, state: bytes) -> None:
            if self.corrupt_and_fail:
                self.corrupt_and_fail = False
                self.leaf.append(999)
                raise StoreFailure("load_state failed", 2)
            super().load_state(state)

    captured: dict[str, StatefulStore] = {}
    bp = _blueprint()
    bp.add_custom_equipment(lambda: DeepStore(captured))
    dw = bp.build()
    dw.initialize()
    store = captured["PyStore"]
    assert isinstance(store, DeepStore)
    dw.step()

    snapshot = bytes(dw.save_state())

    # Trigger a partial in-place mutation of the deepest leaf inside a failing
    # load_state; rollback must restore the detached deep snapshot cleanly.
    store.corrupt_and_fail = True
    with pytest.raises(StoreFailure, match="load_state failed"):
        dw.load_state(snapshot)

    cursor = store.deep_state
    for level in range(depth - 1, -1, -1):
        cursor = cursor["next"] if level % 2 == 0 else cursor[0]
    assert cursor == [1], "rollback restores the detached deep container snapshot"

    # A subsequent valid load_state also succeeds with the deep namespace
    # (clear the rolled-back failure flag first).
    store.corrupt_and_fail = False
    dw.load_state(snapshot)


def test_failed_rollback_namespace_restore_corrupts_dwelling_and_fails_closed():
    """If both the rollback hook and detached RollbackPoint restoration fail,
    the dwelling latches DwellingCorrupted with the hook exception chained as
    ``__cause__`` and fails closed on every later operation."""
    captured: dict[str, StatefulStore] = {}

    class BrokenRollbackStore(StatefulStore):
        def __init__(self, store_map: dict[str, StatefulStore]) -> None:
            super().__init__(store_map, fail_load_always=True)
            self.break_namespace_restore = False

        def __getattribute__(self, name: str):
            if name == "__dict__" and object.__getattribute__(
                self, "break_namespace_restore"
            ):
                raise RuntimeError("namespace restore failed")
            return super().__getattribute__(name)

        def load_state(self, state: bytes) -> None:
            self.energy_j = -1.0
            self.break_namespace_restore = True
            raise StoreFailure("load_state failed", 2)

    bp = _blueprint()
    bp.add_custom_equipment(lambda: BrokenRollbackStore(captured))
    dw = bp.build()
    dw.initialize()
    dw.step()
    snapshot = bytes(dw.save_state())
    dw.step()

    # The pre-restore save_state succeeds (break_namespace_restore is False),
    # then load_state mutates energy_j, flips break_namespace_restore, and
    # raises StoreFailure. Both the incoming load and the rollback pass then
    # fail to restore __dict__, so the dwelling latches DwellingCorrupted.
    with pytest.raises(HaresSimulationError, match="reloading the previous") as excinfo:
        dw.load_state(snapshot)
    assert isinstance(excinfo.value.__cause__, StoreFailure)
    assert "load_state" in [
        frame.name for frame in traceback.extract_tb(excinfo.value.__cause__.__traceback__)
    ]

    # Every later operation fails closed with the latched corruption error.
    with pytest.raises(HaresSimulationError, match="reloading the previous"):
        dw.step()
    with pytest.raises(HaresSimulationError, match="reloading the previous") as checkpoint_exc:
        dw.save_state()
    with pytest.raises(HaresSimulationError, match="reloading the previous") as runtime_exc:
        dw.save_runtime_state()
    assert str(runtime_exc.value) == str(checkpoint_exc.value)
    assert runtime_exc.value.__cause__ is checkpoint_exc.value.__cause__
    with pytest.raises(HaresSimulationError, match="reloading the previous"):
        dw.load_state(snapshot)
    with pytest.raises(HaresSimulationError, match="reloading the previous"):
        dw.finish()


def test_slots_only_custom_equipment_rollback_distinguishes_clean_from_corrupted():
    """A ``__slots__``-only subclass has no ``__dict__`` snapshot: a rollback
    whose ``load_state`` succeeds leaves the dwelling healthy, whereas a
    rollback whose ``load_state`` raises latches DwellingCorrupted fail-closed."""

    class SlotsStore(CustomEquipment):
        __slots__ = ("_captured", "instance_name", "energy_j", "fail_load")

        def __init__(
            self,
            captured: dict[str, SlotsStore],
            *,
            name: str = "SlotsStore",
            fail_load: bool = False,
        ) -> None:
            super().__init__()
            self._captured = captured
            self.instance_name = name
            self.energy_j = 0.0
            self.fail_load = fail_load

        def descriptor(self) -> EquipmentDescriptor:
            return EquipmentDescriptor(
                name=self.instance_name,
                end_use=EndUse.OTHER,
                equipment_type="SlotsStore",
                core_capabilities=CoreCapabilities.ELECTRIC | CoreCapabilities.HAS_MODE,
                telemetry_fields=[TelemetryField("charge", "W", "power")],
            )

        def ports(self):
            return [PortDeclaration.electrical(), PortDeclaration.thermal(1)]

        def init(self, context):
            self._captured[self.instance_name] = self
            return CoreOutput(
                electric_w=0.0,
                electric_convention="consumption",
                operating_mode=Mode.Off,
            )

        def step(self, env, dt_s, ports):
            self.energy_j += 250.0 * dt_s
            ports.add_electrical(active_power_w=250.0)
            ports.add_thermal(
                zone=1, sensible_w=250.0, category=ThermalCategory.InternalGain
            )
            self.set_output("charge", self.energy_j)
            self.set_stored_energy_j(self.energy_j)
            return CoreOutput(
                electric_w=250.0,
                electric_convention="consumption",
                operating_mode=Mode.Charging,
            )

        def save_state(self) -> bytes:
            return repr(self.energy_j).encode()

        def load_state(self, state: bytes) -> None:
            self.energy_j = -1.0
            if self.fail_load:
                raise StoreFailure("slots load_state failed", 4)
            self.energy_j = float(state.decode())

        def checkpoint_version(self) -> int:
            return 1

    # 1. Clean rollback of a __slots__-only subclass (triggered by a second
    #    equipment rejecting the incoming load) keeps the dwelling intact.
    slots_captured: dict[str, SlotsStore] = {}
    failing_captured: dict[str, StatefulStore] = {}
    bp_ok = _blueprint()
    bp_ok.add_custom_equipment(lambda: SlotsStore(slots_captured, name="SlotsA"))
    bp_ok.add_custom_equipment(
        lambda: StatefulStore(failing_captured, name="FailingB", fail_load_once=True)
    )
    dw_ok = bp_ok.build()
    dw_ok.initialize()
    dw_ok.step()
    snap_ok = bytes(dw_ok.save_state())
    dw_ok.step()
    pre_restore_energy = slots_captured["SlotsA"].energy_j
    assert not hasattr(slots_captured["SlotsA"], "__dict__")

    with pytest.raises(StoreFailure, match="load_state failed"):
        dw_ok.load_state(snap_ok)
    assert slots_captured["SlotsA"].energy_j == pre_restore_energy
    dw_ok.step()

    # 2. A __slots__-only subclass that raises during rollback has no __dict__
    #    snapshot to undo its slot mutation, so the dwelling latches
    #    DwellingCorrupted and fails closed on every subsequent call.
    corrupt_captured: dict[str, SlotsStore] = {}
    bp_corrupt = _blueprint()
    bp_corrupt.add_custom_equipment(
        lambda: SlotsStore(corrupt_captured, name="SlotsBroken", fail_load=True)
    )
    dw_corrupt = bp_corrupt.build()
    dw_corrupt.initialize()
    dw_corrupt.step()
    snap_corrupt = bytes(dw_corrupt.save_state())
    dw_corrupt.step()

    with pytest.raises(HaresSimulationError, match="reloading the previous") as excinfo:
        dw_corrupt.load_state(snap_corrupt)
    assert "__slots__-only" in str(excinfo.value)
    assert isinstance(excinfo.value.__cause__, StoreFailure)
    assert "load_state" in [
        frame.name for frame in traceback.extract_tb(excinfo.value.__cause__.__traceback__)
    ]

    with pytest.raises(HaresSimulationError, match="reloading the previous"):
        dw_corrupt.step()
    with pytest.raises(HaresSimulationError, match="reloading the previous"):
        dw_corrupt.save_state()
    with pytest.raises(HaresSimulationError, match="reloading the previous"):
        dw_corrupt.load_state(snap_corrupt)
    with pytest.raises(HaresSimulationError, match="reloading the previous"):
        dw_corrupt.finish()


# ---------------------------------------------------------------------------
# Electrical service validation
# ---------------------------------------------------------------------------


def test_load_state_validates_custom_equipment_with_checkpoint_service():
    calls: list[dict[str, Any]] = []

    class ServiceRecorder(CustomEquipment):
        def descriptor(self) -> EquipmentDescriptor:
            return EquipmentDescriptor(
                name="PyCheckpointServiceRecorder",
                end_use=EndUse.OTHER,
                equipment_type="PyCheckpointServiceRecorder",
            )

        def validate_electrical_service(self, service):
            calls.append(dict(service))

        def step(self, env, dt_s, ports):
            return CoreOutput()

    donor_bp = _blueprint()
    donor_bp.add_custom_equipment(ServiceRecorder)
    donor = donor_bp.build()
    donor.initialize()
    donor.step()
    snapshot = bytes(donor.save_state())

    resumed_bp = _blueprint()
    resumed_bp.add_custom_equipment(ServiceRecorder)
    resumed = resumed_bp.build()
    resumed.initialize()
    resumed.load_state(snapshot)

    expected = {
        "phase": "split_phase",
        "line_to_neutral_v": 120.0,
        "line_to_line_v": 240.0,
        "standard": "nec",
        "busbar_rule": "nec120_percent_opposite_ends",
        "main_breaker_a": None,
        "busbar_rating_a": None,
    }
    assert calls == [expected]
    assert resumed.resolved_model()["electrical_service"] == expected


def test_load_state_propagates_service_hook_exception_and_rolls_back():
    class ServiceRejection(RuntimeError):
        pass

    class RejectingServiceEquipment(CustomEquipment):
        def __init__(self, reject: bool) -> None:
            super().__init__()
            self.reject = reject
            self.marker = 0

        def descriptor(self) -> EquipmentDescriptor:
            return EquipmentDescriptor(
                name="PyCheckpointRejectingServiceEquipment",
                end_use=EndUse.OTHER,
                equipment_type="PyCheckpointRejectingServiceEquipment",
            )

        def validate_electrical_service(self, service):
            # Only the donor's restored marker rejects; validating before
            # load_state would incorrectly accept the target's marker.
            if self.reject and self.marker == 5:
                raise ServiceRejection("checkpoint service rejected", 11)

        def save_state(self) -> bytes:
            return str(self.marker).encode()

        def load_state(self, state: bytes) -> None:
            self.marker = int(state.decode())

        def step(self, env, dt_s, ports):
            return CoreOutput()

    models: dict[str, RejectingServiceEquipment] = {}

    def make_blueprint(reject: bool) -> DwellingBlueprint:
        bp = _blueprint()

        def factory() -> RejectingServiceEquipment:
            model = RejectingServiceEquipment(reject)
            models["resumed" if reject else "donor"] = model
            return model

        bp.add_custom_equipment(factory)
        return bp

    donor = make_blueprint(False).build()
    donor.initialize()
    models["donor"].marker = 5
    donor.step()
    snapshot = bytes(donor.save_state())

    resumed = make_blueprint(True).build()
    resumed.initialize()
    models["resumed"].marker = 1
    resumed.step()
    resumed.take_warnings()
    before_model = resumed.resolved_model()
    before_state = bytes(resumed.save_state())

    with pytest.raises(ServiceRejection, match="checkpoint service rejected") as excinfo:
        resumed.load_state(snapshot)

    assert type(excinfo.value) is ServiceRejection
    assert excinfo.value.args == ("checkpoint service rejected", 11)
    frames = [frame.name for frame in traceback.extract_tb(excinfo.tb)]
    assert "validate_electrical_service" in frames
    assert models["resumed"].marker == 1
    assert resumed.resolved_model() == before_model
    assert resumed.take_warnings() == []
    assert bytes(resumed.save_state()) == before_state
    resumed.step()


class _AssembledServiceRejection(RuntimeError):
    """The failure the assembled service gate raises on a refused candidate."""


class _AssembledServiceGate(CustomEquipment):
    """A custom equipment recording service pre-flights in the assembled RL
    test: a rejected candidate raises while the dwelling must stay unchanged."""

    def __init__(self) -> None:
        super().__init__()
        self.services: list[ResolvedElectricalServiceDict] = []
        self.reject = False
        self.marker = 0

    def descriptor(self) -> EquipmentDescriptor:
        return EquipmentDescriptor(
            name="PyAssembledServiceGate",
            end_use=EndUse.OTHER,
            equipment_type="PyAssembledServiceGate",
        )

    def validate_electrical_service(
        self, service: ResolvedElectricalServiceDict
    ) -> None:
        self.services.append(service)
        if self.reject:
            raise _AssembledServiceRejection("assembled service rejected")

    def save_state(self) -> bytes:
        return str(self.marker).encode()

    def load_state(self, state: bytes) -> None:
        self.marker = int(state.decode())

    def step(self, env, dt_s, ports) -> CoreOutput:
        return CoreOutput()


_ASSEMBLED_ACTION = np.array([[65.0, 23.0, 1.0, 21.0]], dtype=np.float64)
_ASSEMBLED_INVALID_ACTION = np.array([[65.0, 23.0, 4.0, 21.0]], dtype=np.float64)


def _assembled_branch_dwelling() -> tuple[Dwelling, _AssembledServiceGate]:
    """A dwelling with a simultaneous resistance water heater on an explicit
    30 A / 240 V branch circuit and a custom equipment service gate. The
    assembly-time overload warning is drained so each later warning is a new
    event, not the initial snapshot's log."""
    dwelling = Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=600,
            time_res=60,
            master_seed=0,
        ),
        overrides={
            "Electric Resistance Water Heater": {
                "element_priority_mode": "Simultaneous",
                "heating_capacity_w": 4500.0,
                "branch_circuit": {
                    "breaker_a": 30,
                    "voltage_v": 240.0,
                    "continuous_derate": 0.8,
                },
            }
        },
    )
    gate = _AssembledServiceGate()
    dwelling.add_custom_equipment(gate)
    dwelling.initialize()
    initial_warnings = dwelling.take_warnings()
    assert any("branch-circuit limit" in warning for warning in initial_warnings)
    return dwelling, gate


def _assembled_vec_env(dwelling: Dwelling) -> VecDwellingGymEnv:
    return VecDwellingGymEnv(
        dwellings=[dwelling],
        observation_fields=[
            "end_use_electric_w[water_heating]",
            "end_use_fuel_w[hvac_heating]",
            "total_power_w",
        ],
        action_space_config={
            "Electric Resistance Water Heater": ["setpoint_c"],
            "Gas Furnace": ["cool_c", "deadband_c", "heat_c"],
        },
        reward_fn=None,
        episode_length=timedelta(minutes=5),
    )


def test_assembled_vec_gym_reset_restores_without_duplicate_adequacy_warnings():
    """Repeated resets run checkpoint restore validation against the restored
    equipment state, discard its staged adequacy warnings, and leave the next
    RL step warning-free and finite on the EndUse-backed observations."""
    dwelling, gate = _assembled_branch_dwelling()
    env = _assembled_vec_env(dwelling)

    obs, _info = env.reset(seed=0)
    assert np.all(np.isnan(obs[0]))
    assert len(gate.services) == 1
    assert gate.services[0]["phase"] == "split_phase"
    obs, _rewards, _dones, _truncs, infos = env.step(_ASSEMBLED_ACTION)
    assert infos[0]["warning_count"] == 0
    assert np.all(np.isfinite(obs[0]))
    assert obs[0][0] > 0.0

    # A branch-relevant transition is compatible with the 240 V circuit but
    # emits one adequacy warning, leaving the heater's live service at IEC.
    dwelling.set_electrical_service("iec_single_phase_230v")
    assert len(gate.services) == 2
    live_warnings = dwelling.take_warnings()
    assert len(live_warnings) == 1
    assert "branch-circuit limit" in live_warnings[0]

    for seed in (1, 2):
        obs, _info = env.reset(seed=seed)
        assert np.all(np.isnan(obs[0]))
        assert dwelling.take_warnings() == []
        obs, _rewards, _dones, _truncs, step_infos = env.step(_ASSEMBLED_ACTION)
        assert step_infos[0]["warning_count"] == 0
        assert "warnings" not in step_infos[0]
        assert np.all(np.isfinite(obs[0]))

    assert len(gate.services) == 4
    assert gate.services[-1]["phase"] == "split_phase"
    assert dwelling.resolved_model()["electrical_service"]["phase"] == "split_phase"


def test_assembled_vec_gym_live_service_validation_fails_closed_and_valid_upgrade_steps():
    """Incompatible live service and panel mutations fail closed atomically
    against both the retained ResistanceWH branch circuit and the custom
    equipment hook, while valid service and panel upgrades preserve stepping."""
    dwelling, gate = _assembled_branch_dwelling()
    env = _assembled_vec_env(dwelling)
    env.reset(seed=0)
    env.step(_ASSEMBLED_ACTION)

    before_model = dwelling.resolved_model()
    before_state = bytes(dwelling.save_state())
    with pytest.raises(HaresEquipmentError, match="voltage_v"):
        dwelling.set_electrical_service("north_america_three_phase_208v")
    with pytest.raises(ValueError, match="busbar_rating_a"):
        dwelling.upgrade_panel(200, busbar_rating_a=150)
    gate.reject = True
    with pytest.raises(_AssembledServiceRejection, match="assembled service rejected"):
        dwelling.set_electrical_service("iec_single_phase_230v")
    gate.reject = False
    assert dwelling.resolved_model() == before_model
    assert bytes(dwelling.save_state()) == before_state
    assert dwelling.telemetry().timestep_index == 1
    assert dwelling.take_warnings() == []

    dwelling.set_electrical_service("iec_single_phase_230v")
    live_warnings = dwelling.take_warnings()
    assert len(live_warnings) == 1
    assert "branch-circuit limit" in live_warnings[0]

    dwelling.upgrade_panel(200, busbar_rating_a=225)
    assert dwelling.take_warnings() == []
    service = dwelling.resolved_model()["electrical_service"]
    assert service["phase"] == "single_phase"
    assert service["line_to_neutral_v"] == 230.0
    assert service["main_breaker_a"] == 200
    assert service["busbar_rating_a"] == 225

    obs, _rewards, _dones, _truncs, infos = env.step(_ASSEMBLED_ACTION)
    assert dwelling.telemetry().timestep_index == 2
    assert infos[0]["warning_count"] == 0
    assert np.all(np.isfinite(obs[0]))
    assert obs[0][0] > 0.0


def test_assembled_vec_gym_cross_column_action_fails_closed_before_stepping():
    """A cross-column invalid RL action tuple leaves the assembled dwelling
    untouched, while a valid action advances and fills finite EndUse-backed
    observation channels through the compiled ActionPlan."""
    dwelling, _gate = _assembled_branch_dwelling()
    env = _assembled_vec_env(dwelling)
    env.reset(seed=0)
    before_state = bytes(dwelling.save_state())

    with pytest.raises(ValueError, match="deadband_c"):
        env.step(_ASSEMBLED_INVALID_ACTION)
    assert dwelling.telemetry().timestep_index == 0
    assert dwelling.health().clamped_actions == 0
    assert bytes(dwelling.save_state()) == before_state
    assert dwelling.take_warnings() == []

    obs, _rewards, _dones, _truncs, infos = env.step(_ASSEMBLED_ACTION)
    assert infos[0]["warning_count"] == 0
    assert dwelling.telemetry().timestep_index == 1
    assert dwelling.health().clamped_actions == 0
    assert np.all(np.isfinite(obs[0]))
    assert obs[0][0] > 0.0
    assert obs[0][1] >= 0.0


# ---------------------------------------------------------------------------
# Eager pickle refusal
# ---------------------------------------------------------------------------


def test_pickling_a_dwelling_with_custom_equipment_fails_eagerly():
    dw, _stores = _build()
    dw.step()
    with pytest.raises(TypeError, match="cannot be pickled"):
        pickle.dumps(dw)
