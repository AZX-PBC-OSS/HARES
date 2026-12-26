"""Kiva foundation soil volumetric heat capacity override and capacity mode:
physical HPXML defaults, the reserved envelope override's propagation and
transient-storage effect, the explicit energyplus_parity preset, fail-closed
invalid or conflicting values, and parity across both Python dwelling
construction entry points."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER

from hares import Dwelling, DwellingBlueprint, SimulationConfig
from hares._hares_types import StepResult

# HPXML site-soil units (crates/hares-physics/src/units.rs): conductivity is
# Btu/(h*ft*F), diffusivity is ft^2/hr.
BTU_HR_FT_F_TO_W_M_K = 1.730_734_666
FT2_H_TO_M2_DAY = 2.229_672_96
SECONDS_PER_DAY = 86_400.0
# Pinned OpenStudio-HPXML BaseMaterial.Soil values written into ResStock /
# EnergyPlus Foundation:Kiva:Settings inputs (not the EnergyPlus IDD defaults):
# 1842.3 kg/m^3 * 418.7 J/(kg*K) = 771,371.01 J/(m^3*K).
ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K = 1842.3 * 418.7


def _soil_hpxml(tmp_path: Path) -> tuple[str, float]:
    """The base HPXML with explicit Site Soil conductivity/diffusivity; returns
    the fixture path and the physical volumetric heat capacity k / alpha."""
    original = Path(HPXML).read_text()
    site = "<SiteType>suburban</SiteType>"
    injected = (
        "<SiteType>suburban</SiteType>\n"
        "          <Soil><Conductivity>1.1</Conductivity>"
        "<extension><Diffusivity>0.02288</Diffusivity></extension></Soil>"
    )
    assert original.count(site) == 1
    edited = original.replace(site, injected)
    path = tmp_path / "base-soil.xml"
    path.write_text(edited)
    k_w_m_k = 1.1 * BTU_HR_FT_F_TO_W_M_K
    alpha_m2_day = 0.02288 * FT2_H_TO_M2_DAY
    return str(path), k_w_m_k * SECONDS_PER_DAY / alpha_m2_day


def _sim_config() -> SimulationConfig:
    return SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=48 * 3600,
        time_res=3600,
        warmup=None,
        metrics=False,
    )


def _build(constructor: str, hpxml: str, overrides: dict[str, Any] | None):
    kwargs: dict[str, Any] = {
        "defaults": str(HARES_DEFAULTS),
        "bldg_id": 1,
        "overrides": overrides,
        "config": _sim_config(),
    }
    if constructor == "dwelling":
        return Dwelling.from_hpxml(hpxml, SCHEDULE, WEATHER, **kwargs)
    blueprint = DwellingBlueprint.from_hpxml(hpxml, SCHEDULE, WEATHER, **kwargs)
    return blueprint.build()


def _free_float_trajectory(
    constructor: str, hpxml: str, overrides: dict[str, Any] | None
) -> list[StepResult]:
    dwelling = _build(constructor, hpxml, overrides)
    dwelling.clear_equipment()
    dwelling.initialize()
    return [dwelling.step() for _ in range(48)]


def _indoor_temperature(step: StepResult) -> float:
    for key in ("Temperature - Indoor (C)", "Temperature - Zone_1 (C)"):
        if key in step:
            return float(step[key])
    raise AssertionError(f"no indoor temperature key in step keys: {sorted(step)}")


@pytest.mark.parametrize("constructor", ["dwelling", "blueprint"])
def test_default_soil_is_the_physical_hpxml_k_over_alpha(constructor: str, tmp_path: Path) -> None:
    """Absent an override, the Kiva domain uses the parsed site soil's physical
    k / alpha volumetric heat capacity: naming that exact capacity through the
    envelope override reproduces the default trajectory bitwise."""
    hpxml, physical_capacity = _soil_hpxml(tmp_path)
    default_steps = _free_float_trajectory(constructor, hpxml, None)
    physical_steps = _free_float_trajectory(
        constructor,
        hpxml,
        {"envelope": {"soil_volumetric_heat_capacity_j_m3_k": physical_capacity}},
    )
    assert default_steps == physical_steps, (
        "the default soil capacity must equal the physical HPXML k / alpha "
        f"({physical_capacity} J/(m^3*K)), not a fixed OpenStudio default"
    )
    assert all(
        _indoor_temperature(step) == _indoor_temperature(other)
        for step, other in zip(default_steps, physical_steps, strict=True)
    )


@pytest.mark.parametrize("constructor", ["dwelling", "blueprint"])
def test_valid_soil_override_changes_transient_storage_and_matches_across_entry_points(
    constructor: str, tmp_path: Path
) -> None:
    """The valid envelope soil override reaches the Kiva domain and changes the
    transient soil storage response; both exposed construction entry points
    produce the same trajectory for the same override."""
    hpxml, physical_capacity = _soil_hpxml(tmp_path)
    high_capacity = physical_capacity * 4.0
    overrides = {"envelope": {"soil_volumetric_heat_capacity_j_m3_k": high_capacity}}
    default_steps = _free_float_trajectory("dwelling", hpxml, None)
    overridden = _free_float_trajectory(constructor, hpxml, overrides)
    blueprint_overridden = _free_float_trajectory("blueprint", hpxml, overrides)

    assert overridden == blueprint_overridden, (
        "Dwelling and DwellingBlueprint construction must share the same "
        "Kiva soil-capacity override path"
    )
    default_temps = [_indoor_temperature(step) for step in default_steps]
    overridden_temps = [_indoor_temperature(step) for step in overridden]
    assert any(abs(a - b) > 1e-7 for a, b in zip(default_temps, overridden_temps, strict=True)), (
        "changing the soil volumetric heat capacity must change the transient "
        f"soil storage response: default={default_temps[-1]}, "
        f"overridden={overridden_temps[-1]}"
    )


@pytest.mark.parametrize("constructor", ["dwelling", "blueprint"])
def test_energyplus_parity_soil_mode_matches_the_pinned_numeric_capacity(
    constructor: str, tmp_path: Path
) -> None:
    """The explicit energyplus_parity mode resolves to exactly 771,371.01
    J/(m^3*K) while retaining the HPXML conductivity: it reproduces naming
    that capacity through the numeric override bitwise and differs from the
    physical HPXML k / alpha default."""
    hpxml, _ = _soil_hpxml(tmp_path)
    parity = _free_float_trajectory(
        constructor, hpxml, {"envelope": {"soil_capacity_mode": "energyplus_parity"}}
    )
    numeric = _free_float_trajectory(
        constructor,
        hpxml,
        {
            "envelope": {
                "soil_volumetric_heat_capacity_j_m3_k": (
                    ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K
                )
            }
        },
    )
    default_steps = _free_float_trajectory(constructor, hpxml, None)
    assert parity == numeric, (
        "energyplus_parity must resolve to exactly 1842.3 * 418.7 = "
        "771,371.01 J/(m^3*K), matching the explicit numeric capacity bitwise"
    )
    assert parity != default_steps, (
        "the parity soil capacity must differ from the physical HPXML k / alpha default"
    )


@pytest.mark.parametrize("constructor", ["dwelling", "blueprint"])
def test_parity_soil_mode_conflicts_with_numeric_capacity(constructor: str) -> None:
    """Combining energyplus_parity with the numeric capacity override fails
    closed naming both fields and the mode."""
    overrides = {
        "envelope": {
            "soil_capacity_mode": "energyplus_parity",
            "soil_volumetric_heat_capacity_j_m3_k": (
                ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K
            ),
        }
    }
    with pytest.raises(ValueError) as exc_info:
        _build(constructor, HPXML, overrides)
    message = str(exc_info.value)
    assert (
        "soil_capacity_mode" in message
        and "soil_volumetric_heat_capacity_j_m3_k" in message
        and "energyplus_parity" in message
    ), f"the conflict error must name both fields and the mode: {message}"


INVALID_SOIL_CAPACITY_MODES: list[tuple[str, Any]] = [
    ("unknown", "energy_plus_parity"),
    ("physical", "physical"),
    ("number", 1),
    ("bool", True),
    ("list", ["energyplus_parity"]),
    ("dict", {"mode": "energyplus_parity"}),
    ("none", None),
]


@pytest.mark.parametrize(
    ("label", "value"),
    INVALID_SOIL_CAPACITY_MODES,
    ids=[x[0] for x in INVALID_SOIL_CAPACITY_MODES],
)
@pytest.mark.parametrize("constructor", ["dwelling", "blueprint"])
def test_invalid_soil_capacity_mode_fails_closed(constructor: str, label: str, value: Any) -> None:
    """Unknown tokens and non-string soil capacity modes fail closed naming
    the mode field."""
    overrides = {"envelope": {"soil_capacity_mode": value}}
    with pytest.raises(ValueError) as exc_info:
        _build(constructor, HPXML, overrides)
    message = str(exc_info.value)
    assert "soil_capacity_mode" in message, (
        f"{label}/{constructor}: failure must name the mode field: {message}"
    )


INVALID_SOIL_CAPACITIES: list[tuple[str, Any]] = [
    ("nan", float("nan")),
    ("inf", float("inf")),
    ("neg_inf", float("-inf")),
    ("zero", 0.0),
    ("negative", -1.0),
    ("string", "5.0"),
    ("bool", True),
    ("list", [1.0]),
    ("dict", {"value": 1.0}),
    ("none", None),
]


@pytest.mark.parametrize(
    ("label", "value"),
    INVALID_SOIL_CAPACITIES,
    ids=[x[0] for x in INVALID_SOIL_CAPACITIES],
)
@pytest.mark.parametrize("constructor", ["dwelling", "blueprint"])
def test_invalid_soil_override_fails_closed(constructor: str, label: str, value: Any) -> None:
    """Non-finite, non-positive, and non-numeric soil capacity values fail
    closed through both construction entry points naming the offending value or
    field."""
    overrides = {"envelope": {"soil_volumetric_heat_capacity_j_m3_k": value}}
    with pytest.raises(ValueError) as exc_info:
        if constructor == "dwelling":
            _build("dwelling", HPXML, overrides)
        else:
            blueprint = DwellingBlueprint.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=1,
                overrides=overrides,
                config=_sim_config(),
            )
            blueprint.build()
    message = str(exc_info.value)
    assert (
        "soil_volumetric_heat_capacity_j_m3_k" in message
        or "non-finite" in message
        or "envelope" in message
    ), f"{label}/{constructor}: failure must name the offending field: {message}"
