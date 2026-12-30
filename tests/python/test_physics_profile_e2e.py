"""Assembled end-to-end physics-profile proof through the Python entry points.

Real TOML simulation configs drive ``Dwelling``, ``Fleet``, and
``SteppableFleet`` through their resolved physics read-back, stepping, run
provenance, v44 checkpoint continuation and cross-profile refusal, fleet
homogeneity, and the ResStock constructor.
"""

from __future__ import annotations

import json
import math

import pytest
from conftest import HARES_DEFAULTS, HPXML, ROOT, SCHEDULE, WEATHER
from steppable_fleet_helpers import step_keys, step_result_bits

from hares import (
    Dwelling,
    DwellingBlueprint,
    DwellingConfig,
    Fleet,
    FleetReport,
    Frequency,
    Selection,
    SimulationConfig,
    SteppableFleet,
)
from hares._hares import HaresSimulationError
from hares._hares_types import PhysicsProfileName

_EXPECTED_PHYSICS: dict[PhysicsProfileName, dict[str, str]] = {
    "accurate": {
        "profile": "accurate",
        "interior_longwave": "star_mesh_exact_t4",
        "interior_convection": "tarp_per_step",
        "window_interior_convection": "iso_15099",
    },
    "fast": {
        "profile": "fast",
        "interior_longwave": "star_mesh_linearized_293k",
        "interior_convection": "ashrae_simple_frozen",
        "window_interior_convection": "static_u_factor_film",
    },
}
_RESSTOCK_FIXTURES = ROOT / "tests" / "fixtures" / "resstock" / "2025.1"


def _sim_config_from_toml(
    profile: PhysicsProfileName, duration_s: int = 600
) -> SimulationConfig:
    return SimulationConfig.from_toml(
        f'start_time = "2019-01-01T00:00:00Z"\n'
        f"duration = {duration_s}\n"
        f"time_res = 60\n"
        f'warmup = "disabled"\n'
        f'physics_profile = "{profile}"\n'
    )


def _dwelling(
    profile: PhysicsProfileName, *, bldg_id: int = 7
) -> Dwelling:
    dwelling = Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=bldg_id,
        config=_sim_config_from_toml(profile),
    )
    dwelling.initialize()
    return dwelling


def _dwelling_config(profile: PhysicsProfileName, bldg_id: int) -> DwellingConfig:
    return DwellingConfig(
        hpxml=HPXML,
        schedule=SCHEDULE,
        weather=WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=bldg_id,
        config=_sim_config_from_toml(profile),
    )


def _profile_refusal_message(exc: BaseException) -> str:
    message = str(exc)
    assert "physics profile mismatch" in message
    assert "bldg_id 7" in message
    assert "'accurate'" in message and "'fast'" in message
    assert "save a new checkpoint" in message
    return message


@pytest.mark.parametrize("profile", ["accurate", "fast"])
def test_physics_profile_toml_dwelling_readback_and_provenance_e2e(
    profile: PhysicsProfileName,
) -> None:
    config = _sim_config_from_toml(profile)
    assert config.physics_profile == profile
    assert f'physics_profile = "{profile}"' in config.to_toml()

    dwelling = _dwelling(profile)
    assert dwelling.config().physics_profile == profile
    model = dwelling.resolved_model()
    assert "physics_profile" not in model
    assert model["physics"] == _EXPECTED_PHYSICS[profile]

    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=7,
        config=_sim_config_from_toml(profile),
    )
    assert blueprint.validate()["physics"] == _EXPECTED_PHYSICS[profile]

    step = dwelling.step()
    assert math.isfinite(step["net_electric_power_w"])
    assert math.isfinite(step["Temperature - Indoor (C)"])

    result = _dwelling(profile).simulate()
    assert result.provenance.config.physics_profile == profile
    assert f'physics_profile = "{profile}"' in result.provenance.config.to_toml()


def test_physics_profile_checkpoint_v44_and_cross_profile_refusal_e2e() -> None:
    for profile in ("accurate", "fast"):
        source = _dwelling(profile)
        for _ in range(2):
            source.step()
        checkpoint = bytes(source.save_checkpoint())
        header = json.loads(checkpoint)
        assert header["format_version"] == 44
        assert header["physics_profile"] == profile
        forward = [step_result_bits(source.step()) for _ in range(2)]

        restored = _dwelling(profile)
        restored.load_state(checkpoint)
        assert restored.resolved_model()["physics"]["profile"] == profile
        assert [step_result_bits(restored.step()) for _ in range(2)] == forward

    donor = _dwelling("accurate")
    donor.step()
    foreign = bytes(donor.save_checkpoint())

    target = _dwelling("fast")
    target.step()
    before = bytes(target.save_checkpoint())
    for restore in (
        target.load_state,
        target.restore_state,
        target.restore_building_state,
    ):
        with pytest.raises(HaresSimulationError) as exc:
            restore(foreign)
        _profile_refusal_message(exc.value)
        assert bytes(target.save_checkpoint()) == before, (
            f"a refused cross-profile restore through {restore.__name__} must leave "
            "the target unmodified"
        )
    assert target.resolved_model()["physics"]["profile"] == "fast"


def test_physics_profile_fleet_homogeneity_and_steppable_snapshot_e2e() -> None:
    accurate = [
        _dwelling_config("accurate", bldg_id=1),
        _dwelling_config("accurate", bldg_id=2),
    ]
    mixed = [*accurate, _dwelling_config("fast", bldg_id=3)]

    with pytest.raises(ValueError) as exc:
        Fleet.from_buildings(mixed)
    message = str(exc.value)
    assert "index 0 (bldg_id 1, physics profile 'accurate')" in message
    assert "index 2 (bldg_id 3, physics profile 'fast')" in message

    with pytest.raises(ValueError) as exc:
        SteppableFleet.from_configs(
            [_dwelling_config("accurate", bldg_id=1), _dwelling_config("fast", bldg_id=2)],
            n_threads=0,
        )
    message = str(exc.value)
    assert "index 0 (bldg_id 1, physics profile 'accurate')" in message
    assert "index 1 (bldg_id 2, physics profile 'fast')" in message

    def build_fleet(profile: PhysicsProfileName) -> SteppableFleet:
        return SteppableFleet.from_configs(
            [
                _dwelling_config(profile, bldg_id=1),
                _dwelling_config(profile, bldg_id=2),
            ],
            n_threads=0,
        )

    source = build_fleet("fast")
    for _ in range(2):
        source.step()
    snapshot = source.snapshot_state()
    forward = [step_keys(source) for _ in range(2)]

    restored = build_fleet("fast")
    restored.restore_state(snapshot)
    assert restored.current_step() == 2
    assert [step_keys(restored) for _ in range(2)] == forward

    foreign = build_fleet("accurate")
    foreign.step()
    before = foreign.snapshot_state()
    with pytest.raises(ValueError) as exc:
        foreign.restore_state(snapshot)
    message = str(exc.value)
    assert "physics profile mismatch" in message
    assert "'fast'" in message and "'accurate'" in message
    assert "bldg_id 1" in message
    assert foreign.current_step() == 1
    assert foreign.snapshot_state() == before


def test_physics_profile_from_resstock_reaches_simulation_e2e() -> None:
    def aggregate(profile: PhysicsProfileName):
        fleet = Fleet.from_resstock(
            str(_RESSTOCK_FIXTURES / "metadata_fleet3.parquet"),
            str(_RESSTOCK_FIXTURES),
            str(_RESSTOCK_FIXTURES / "weather"),
            duration_s=900,
            physics_profile=profile,
        )
        result = fleet.simulate(
            FleetReport(Selection.verbosity(0), Frequency.hourly()), n_threads=1
        )
        assert result.n_failed == 0
        assert result.n_succeeded >= 1
        assert result.homes.table().height == 3
        return result.aggregate.table()

    accurate = aggregate("accurate")
    fast = aggregate("fast")
    assert not fast.equals(accurate)
