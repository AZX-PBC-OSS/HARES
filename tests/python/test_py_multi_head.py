"""Behavioural tests for the Python multi-head mini-split surface.

Covers the strict 3-object construction API, validation failures, the
pre-build and post-autosize stage-table inspection dicts, zone-scoped control
signals on a running dwelling, dual HVAC accounting and per-zone multi-head
metrics, and the live add/replace fail-closed boundary.
"""

from __future__ import annotations

from typing import Any

import pytest
from conftest import (
    HARES_DEFAULTS,
    MULTI_HEAD_HPXML,
    ROOT,
    SCHEDULE,
    WEATHER,
    as_float,
    multi_head_manifest,
)

import hares
from hares import (
    ControlSignal,
    Destination,
    Dwelling,
    DwellingBlueprint,
    Mode,
    MshpCombinationRatioCurve,
    MSHPHead,
    MshpOutdoorAxis,
    MSHPOutdoorUnit,
    MultiHeadMiniSplit,
    ParsedHpxml,
    ReportSpec,
    RunMetrics,
    RunResult,
    Selection,
    SimulationConfig,
)
from hares._hares import HaresEquipmentError
from hares._hares_types import SpaceKindName, ZoneManifestDict

BASE_HPXML = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml")
NAME = "Multi Head Mini Split"
EQUIPMENT = "Programmatic-MSH"


BAD_ALLOCATION: Any = "bogus"
BAD_DEFROST_CONTROL: Any = "bogus"
BAD_SPEED_CONTROL_MODE: Any = "single_speed"


def _hpxml_without_composite() -> ParsedHpxml:
    xml = MULTI_HEAD_HPXML.read_text()
    start = xml.index("<HeatPump>")
    end = xml.index("</HeatPump>") + len("</HeatPump>")
    return ParsedHpxml.from_text(xml[:start] + xml[end:])


def _named_report(equipment: str = NAME) -> ReportSpec:
    return ReportSpec(
        "multi",
        Selection.named(
            [
                f"{equipment} Electric Power (kW)",
                "HVAC Heating End Use Electric Power (kW)",
                "HVAC Cooling End Use Electric Power (kW)",
                "Multi-Head HVAC Electric Power - Living (W)",
                "Multi-Head HVAC Electric Power - Bedroom (W)",
            ]
        ),
        Destination.memory(),
    )


def _config(
    start_time: str,
    *,
    duration_s: int = 8 * 900,
    reports: list[ReportSpec] | None = None,
) -> SimulationConfig:
    return SimulationConfig(
        start_time=start_time,
        duration=duration_s,
        time_res=900,
        reports=(
            reports
            if reports is not None
            else [ReportSpec("frame", Selection.verbosity(8), Destination.memory())]
        ),
        metrics=True,
        warmup=None,
    )


def _blueprint(
    *, manifest: ZoneManifestDict | None = None, config: SimulationConfig | None = None
) -> DwellingBlueprint:
    return DwellingBlueprint.from_hpxml(
        _hpxml_without_composite(),
        SCHEDULE,
        WEATHER,
        config or _config("2023-01-01T00:00:00"),
        defaults=str(HARES_DEFAULTS),
        zone_manifest=manifest or multi_head_manifest(),
    )


def _rating_outdoor(*, autosize: bool = False) -> MSHPOutdoorUnit:
    expensive: MshpOutdoorAxis = (
        {"rating": {"kind": "SEER2", "value": 18.0}, "rated_capacity_w": 8000.0}
        if not autosize
        else {"rating": {"kind": "SEER2", "value": 18.0}}
    )
    efficient: MshpOutdoorAxis = (
        {"rating": {"kind": "HSPF2", "value": 9.0}, "rated_capacity_w": 8000.0}
        if not autosize
        else {"rating": {"kind": "HSPF2", "value": 9.0}}
    )
    return MSHPOutdoorUnit(cooling=expensive, heating=efficient)


def _vrf_outdoor(*, rated_capacity_w: float = 8000.0) -> MSHPOutdoorUnit:
    return MSHPOutdoorUnit(
        cooling={
            "vrf_sys_curve": {
                "rated_capacity_w": rated_capacity_w,
                "rated_eir": 0.3,
                "cap_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            }
        },
        heating={
            "vrf_sys_curve": {
                "rated_capacity_w": rated_capacity_w,
                "rated_eir": 0.35,
            }
        },
        mode_priority="master_zone",
        master_head_id="h_liv",
    )


def _heads(*, autosize: bool = False) -> list[MSHPHead]:
    if autosize:
        living = MSHPHead("h_liv", "living", rated_shr=0.8, fan_power_w=30.0, priority=1)
        bedroom = MSHPHead("h_bed", "bedroom", rated_shr=0.8, fan_power_w=25.0, priority=2)
        return [living, bedroom]
    living = MSHPHead(
        "h_liv",
        "living",
        rated_shr=0.8,
        fan_power_w=30.0,
        priority=1,
        heating_capacity_w=3000.0,
        cooling_capacity_w=3000.0,
    )
    bedroom = MSHPHead(
        "h_bed",
        "bedroom",
        rated_shr=0.8,
        fan_power_w=25.0,
        priority=2,
        heating_capacity_w=2500.0,
        cooling_capacity_w=2500.0,
    )
    return [living, bedroom]


def _heads_with_setpoints(heating_c: float, cooling_c: float) -> list[MSHPHead]:
    return [
        MSHPHead(
            "h_liv",
            "living",
            rated_shr=0.8,
            fan_power_w=30.0,
            heating_capacity_w=3000.0,
            cooling_capacity_w=3000.0,
            heating_setpoint_c=heating_c,
            cooling_setpoint_c=cooling_c,
            priority=1,
        ),
        MSHPHead(
            "h_bed",
            "bedroom",
            rated_shr=0.8,
            fan_power_w=25.0,
            heating_capacity_w=2500.0,
            cooling_capacity_w=2500.0,
            heating_setpoint_c=heating_c,
            cooling_setpoint_c=cooling_c,
            priority=2,
        ),
    ]


def _composite(
    *,
    name: str = "Programmatic-MSH",
    outdoor: MSHPOutdoorUnit | None = None,
    heads: list[MSHPHead] | None = None,
) -> MultiHeadMiniSplit:
    return MultiHeadMiniSplit(name, outdoor or _vrf_outdoor(), heads or _heads())


def _built_dwelling(
    *,
    start_time: str = "2023-01-01T00:00:00",
    manifest: ZoneManifestDict | None = None,
    outdoor: MSHPOutdoorUnit | None = None,
    heads: list[MSHPHead] | None = None,
) -> Dwelling:
    bp = _blueprint(
        manifest=manifest,
        config=_config(
            start_time,
            reports=[
                ReportSpec("frame", Selection.verbosity(8), Destination.memory()),
                _named_report(EQUIPMENT),
            ],
        ),
    )
    bp.add_equipment(_composite(name=EQUIPMENT, outdoor=outdoor, heads=heads))
    dwelling = bp.build()
    dwelling.initialize()
    return dwelling


def _metrics(result: RunResult) -> RunMetrics:
    metrics = result.metrics
    assert metrics is not None
    return metrics


class TestMultiHeadApiConstruction:
    def test_three_object_api_is_exported(self) -> None:
        for name in ("MSHPOutdoorUnit", "MSHPHead", "MultiHeadMiniSplit"):
            assert name in hares.__all__
            assert getattr(hares, name) is getattr(hares._hares, name)

    def test_outdoor_axis_models_and_properties(self) -> None:
        cr_curve: MshpCombinationRatioCurve = {
            "coeffs": [0.618055, 0.381945, 0.0, 0.0],
            "output_min": 1.0,
            "output_max": 1.2,
        }
        outdoor = MSHPOutdoorUnit(
            cooling={"rating": {"kind": "SEER2", "value": 18.0}, "rated_capacity_w": 8000.0},
            heating={"rating": {"kind": "HSPF2", "value": 9.0}, "rated_capacity_w": 8000.0},
            mode_priority="master_zone",
            master_head_id="h_liv",
            min_mode_switch_time_s=120.0,
            capacity_allocation="priority_order",
            defrost_control="timed",
            defrost_strategy="resistive",
            defrost_time_fraction=0.1,
            defrost_max_oat_c=3.0,
            defrost_capacity_reduction_factor=0.9,
            defrost_power_w=0.0,
            defrost_eir_coeffs=[1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            defrost_resistive_capacity_w=4000.0,
            defrost_resistive_zone_fraction=0.0,
            defrost_discrete_cycle=True,
            crankcase_heater_w=12.0,
            crankcase_max_temp_c=-2.0,
            crankcase_capacity_curve_coeffs=[1.0, 0.0, 0.0],
            pan_heater_w=120.0,
            pan_heater_temp_c=-1.0,
            design_combination_ratio=1.1,
            cr_curve_cooling=cr_curve,
            min_oat_compressor_cooling_c=-10.0,
            max_oat_heating_c=15.0,
        )
        assert outdoor.cooling == {
            "rating": {"kind": "SEER2", "value": 18.0},
            "rated_capacity_w": 8000.0,
        }
        assert outdoor.heating.get("rating") == {"kind": "HSPF2", "value": 9.0}
        assert outdoor.mode_priority == "master_zone"
        assert outdoor.master_head_id == "h_liv"
        assert outdoor.min_mode_switch_time_s == 120.0
        assert outdoor.capacity_allocation == "priority_order"
        assert outdoor.defrost_control == "timed"
        assert outdoor.defrost_strategy == "resistive"
        assert outdoor.defrost_time_fraction == 0.1
        assert outdoor.defrost_max_oat_c == 3.0
        assert outdoor.defrost_capacity_reduction_factor == 0.9
        assert outdoor.defrost_power_w == 0.0
        assert outdoor.defrost_eir_coeffs == [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        assert outdoor.defrost_resistive_capacity_w == 4000.0
        assert outdoor.defrost_resistive_zone_fraction == 0.0
        assert outdoor.defrost_discrete_cycle is True
        assert outdoor.crankcase_heater_w == 12.0
        assert outdoor.crankcase_max_temp_c == -2.0
        assert outdoor.crankcase_capacity_curve_coeffs == [1.0, 0.0, 0.0]
        assert outdoor.pan_heater_w == 120.0
        assert outdoor.pan_heater_temp_c == -1.0
        assert outdoor.design_combination_ratio == 1.1
        assert outdoor.cr_curve_cooling == {
            "coeffs": [0.618055, 0.381945, 0.0, 0.0],
            "input_min": 0.5,
            "input_max": 1.5,
            "output_min": 1.0,
            "output_max": 1.2,
        }
        assert outdoor.cr_curve_heating is None
        assert outdoor.min_oat_compressor_cooling_c == -10.0
        assert outdoor.max_oat_heating_c == 15.0

        vrf = _vrf_outdoor()
        vrf_cooling = vrf.cooling.get("vrf_sys_curve")
        assert vrf_cooling is not None
        assert vrf_cooling["rated_capacity_w"] == 8000.0
        assert vrf_cooling.get("eir_ft") == [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        vrf_heating = vrf.heating.get("vrf_sys_curve")
        assert vrf_heating is not None
        assert vrf_heating["rated_eir"] == 0.35

        stages = MSHPOutdoorUnit(
            cooling={
                "multispeed_stages": {
                    "stage_capacities_w": [2000.0, 4000.0, 6000.0, 8000.0],
                    "stage_eirs": [0.22, 0.24, 0.26, 0.28],
                    "speed_control_mode": "multi_speed_interpolated",
                }
            },
            heating={
                "multispeed_stages": {
                    "stage_capacities_w": [2000.0, 4000.0, 6000.0, 8000.0],
                    "stage_eirs": [0.3, 0.32, 0.34, 0.36],
                }
            },
        )
        cooling_stages = stages.cooling.get("multispeed_stages")
        assert cooling_stages is not None
        assert cooling_stages["stage_capacities_w"] == [2000.0, 4000.0, 6000.0, 8000.0]
        assert cooling_stages.get("speed_control_mode") == "multi_speed_interpolated"
        heating_stages = stages.heating.get("multispeed_stages")
        assert heating_stages is not None
        assert heating_stages.get("speed_control_mode") == "multi_speed_interpolated"

    def test_head_and_composite_properties(self) -> None:
        head = MSHPHead(
            "h_liv",
            "living",
            zone_id=2,
            rated_shr=0.8,
            fan_power_w=30.0,
            heating_capacity_w=3000.0,
            cooling_capacity_w=3000.0,
            airflow_m3_s=0.15,
            fraction_heat_load_served=1.0,
            fraction_cool_load_served=1.0,
            heating_setpoint_c=20.0,
            cooling_setpoint_c=25.0,
            deadband_c=1.5,
            min_cycle_time_s=60.0,
            min_on_time_s=30.0,
            min_off_time_s=20.0,
            priority=1,
            latent_degradation_gamma=0.1,
        )
        assert head.head_id == "h_liv"
        assert head.zone == "living"
        assert head.zone_id == 2
        assert head.rated_shr == 0.8
        assert head.fan_power_w == 30.0
        assert head.heating_capacity_w == 3000.0
        assert head.cooling_capacity_w == 3000.0
        assert head.airflow_m3_s == 0.15
        assert head.heating_setpoint_c == 20.0
        assert head.cooling_setpoint_c == 25.0
        assert head.deadband_c == 1.5
        assert head.min_cycle_time_s == 60.0
        assert head.min_on_time_s == 30.0
        assert head.min_off_time_s == 20.0
        assert head.priority == 1
        assert head.latent_degradation_gamma == 0.1

        composite = MultiHeadMiniSplit(
            "My MSH", _vrf_outdoor(), [head, _heads()[1]], electrical_bus_id=0
        )
        assert composite.name == "My MSH"
        assert composite.electrical_bus_id == 0
        assert len(composite.heads) == 2
        assert composite.outdoor.mode_priority == "master_zone"
        assert composite.heads[0].head_id == "h_liv"

    @pytest.mark.parametrize(
        ("factory", "match"),
        [
            (lambda: MultiHeadMiniSplit("M", _rating_outdoor(), [_heads()[0]]), "at least two"),
            (
                lambda: MultiHeadMiniSplit(
                    "M",
                    _rating_outdoor(),
                    [
                        MSHPHead(
                            "h",
                            "living",
                            rated_shr=0.8,
                            fan_power_w=1.0,
                            heating_capacity_w=1.0,
                            cooling_capacity_w=1.0,
                        )
                    ],
                ),
                "at least two",
            ),
            (
                lambda: MultiHeadMiniSplit(
                    "M",
                    _rating_outdoor(),
                    [
                        MSHPHead(
                            "h",
                            "living",
                            rated_shr=0.8,
                            fan_power_w=1.0,
                            heating_capacity_w=1.0,
                            cooling_capacity_w=1.0,
                        ),
                        MSHPHead(
                            "h",
                            "bedroom",
                            rated_shr=0.8,
                            fan_power_w=1.0,
                            heating_capacity_w=1.0,
                            cooling_capacity_w=1.0,
                        ),
                    ],
                ),
                "duplicate head id",
            ),
            (
                lambda: MultiHeadMiniSplit(
                    "M",
                    _rating_outdoor(),
                    [
                        MSHPHead(
                            "h1",
                            "living",
                            rated_shr=0.8,
                            fan_power_w=1.0,
                            heating_capacity_w=1.0,
                            cooling_capacity_w=1.0,
                        ),
                        MSHPHead(
                            "h2",
                            "living",
                            rated_shr=0.8,
                            fan_power_w=1.0,
                            heating_capacity_w=1.0,
                            cooling_capacity_w=1.0,
                        ),
                    ],
                ),
                "duplicate head zone",
            ),
            (
                lambda: MultiHeadMiniSplit(
                    "M",
                    _rating_outdoor(),
                    [
                        MSHPHead(
                            "h1",
                            "living",
                            rated_shr=0.8,
                            fan_power_w=1.0,
                            heating_capacity_w=1.0,
                            cooling_capacity_w=1.0,
                            fraction_heat_load_served=0.5,
                        ),
                        MSHPHead(
                            "h2",
                            "bedroom",
                            rated_shr=0.8,
                            fan_power_w=1.0,
                            heating_capacity_w=1.0,
                            cooling_capacity_w=1.0,
                        ),
                    ],
                ),
                "fraction_heat_load_served",
            ),
            (
                lambda: MSHPHead("h", "living", rated_shr=0.0, fan_power_w=1.0),
                "rated_shr",
            ),
            (
                lambda: MSHPHead("h", "living", rated_shr=0.8, fan_power_w=-1.0),
                "fan_power_w",
            ),
            (
                lambda: MSHPHead(
                    "h", "living", rated_shr=0.8, fan_power_w=1.0, heating_capacity_w=-5.0
                ),
                "heating_capacity_w",
            ),
            (
                lambda: MSHPHead("h", "living", rated_shr=0.8, fan_power_w=1.0, deadband_c=0.0),
                "deadband_c",
            ),
            (
                lambda: MSHPOutdoorUnit(
                    cooling={"rating": {"kind": "SEER2", "value": 18.0}},
                    heating={"rating": {"kind": "HSPF2", "value": 9.0}},
                    capacity_allocation=BAD_ALLOCATION,
                ),
                "capacity_allocation",
            ),
            (
                lambda: MSHPOutdoorUnit(
                    cooling={"rating": {"kind": "SEER2", "value": 18.0}},
                    heating={"rating": {"kind": "HSPF2", "value": 9.0}},
                    mode_priority="master_zone",
                ),
                "master_head_id",
            ),
            (
                lambda: MSHPOutdoorUnit(
                    cooling={"rating": {"kind": "SEER2", "value": 18.0}},
                    heating={"rating": {"kind": "HSPF2", "value": 9.0}},
                    mode_priority="load_priority",
                    master_head_id="h_liv",
                ),
                "master_head_id",
            ),
            (
                lambda: MSHPOutdoorUnit(
                    cooling={"rating": {"kind": "SEER2", "value": 18.0}},
                    heating={"rating": {"kind": "HSPF2", "value": 9.0}},
                    defrost_control=BAD_DEFROST_CONTROL,
                ),
                "defrost_control",
            ),
            (
                lambda: MSHPOutdoorUnit(
                    cooling={"rating": {"kind": "SEER2", "value": 18.0}},
                    heating={"rating": {"kind": "HSPF2", "value": 9.0}},
                    defrost_strategy="resistive",
                    defrost_resistive_capacity_w=0.0,
                ),
                "resistive_defrost_capacity_w",
            ),
            (
                lambda: MSHPOutdoorUnit(
                    cooling={"rating": {"kind": "SEER2", "value": 18.0}},
                    heating={"rating": {"kind": "HSPF2", "value": 9.0}},
                    design_combination_ratio=2.0,
                ),
                "design_combination_ratio",
            ),
            (
                lambda: MSHPOutdoorUnit(
                    cooling={"rating": {"kind": "SEER2", "value": 18.0}},
                    heating={"rating": {"kind": "SEER2", "value": 18.0}},
                ),
                "not supported for this axis",
            ),
            (
                lambda: MSHPOutdoorUnit(
                    cooling={
                        "multispeed_stages": {
                            "stage_capacities_w": [2000.0, 4000.0, 6000.0],
                            "stage_eirs": [0.2, 0.25, 0.3],
                            "speed_control_mode": BAD_SPEED_CONTROL_MODE,
                        }
                    },
                    heating={"rating": {"kind": "HSPF2", "value": 9.0}},
                ),
                "1-speed/2-speed",
            ),
            (
                lambda: MSHPOutdoorUnit(
                    cooling={"rating": {"kind": "SEER2", "value": 18.0}},
                    heating={"rating": {"kind": "HSPF2", "value": 9.0}},
                    defrost_eir_coeffs=[1.0, 0.0],
                ),
                "defrost_eir_coeffs",
            ),
        ],
        ids=[
            "single-head",
            "single-head-with-model",
            "duplicate-id",
            "duplicate-zone",
            "partial-fraction",
            "head-shr",
            "head-fan",
            "head-capacity",
            "head-deadband",
            "allocation-token",
            "master-missing",
            "master-unexpected",
            "defrost-control-token",
            "resistive-without-capacity",
            "design-cr",
            "heating-rating-kind",
            "single-speed-stages",
            "defrost-coeff-length",
        ],
    )
    def test_invalid_declarations_raise_value_error(self, factory, match) -> None:
        with pytest.raises(ValueError, match=match):
            factory()

    def test_mismatched_zone_id_raises_value_error_at_assembly(self) -> None:
        bp = _blueprint()
        bad_head = MSHPHead(
            "h_bed",
            "bedroom",
            zone_id=99,
            rated_shr=0.8,
            fan_power_w=25.0,
            heating_capacity_w=2500.0,
            cooling_capacity_w=2500.0,
        )
        composite = MultiHeadMiniSplit("BadZoneId", _vrf_outdoor(), [bad_head, _heads()[0]])
        with pytest.raises(ValueError, match="zone_id 99"):
            bp.add_equipment(composite)

    def test_zone_ids_and_electrical_bus_reach_assembled_equipment(self) -> None:
        heads = [
            MSHPHead(
                "h_liv",
                "living",
                zone_id=2,
                rated_shr=0.8,
                fan_power_w=30.0,
                heating_capacity_w=3000.0,
                cooling_capacity_w=3000.0,
            ),
            MSHPHead(
                "h_bed",
                "bedroom",
                zone_id=1,
                rated_shr=0.8,
                fan_power_w=25.0,
                heating_capacity_w=2500.0,
                cooling_capacity_w=2500.0,
            ),
        ]
        bp = _blueprint()
        bp.add_equipment(
            MultiHeadMiniSplit(EQUIPMENT, _vrf_outdoor(), heads, electrical_bus_id=1)
        )

        dwelling = bp.build()

        equipment = next(eq for eq in dwelling.equipment() if eq.name == EQUIPMENT)
        assert equipment.electrical_bus_id == 1
        table = dwelling.multi_head_stage_table(EQUIPMENT)
        assert table is not None
        assert [head["zone_key"] for head in table["heads"]] == ["bedroom", "living"]

    def test_unknown_head_zone_raises_value_error_at_assembly(self) -> None:
        missing = MSHPHead(
            "h_missing",
            "missing",
            rated_shr=0.8,
            fan_power_w=25.0,
            heating_capacity_w=2500.0,
            cooling_capacity_w=2500.0,
        )
        bp = _blueprint()

        with pytest.raises(ValueError, match="unknown zone 'missing'"):
            bp.add_equipment(MultiHeadMiniSplit("BadZone", _vrf_outdoor(), [_heads()[0], missing]))

    @pytest.mark.parametrize("kind", ["indoor", "attic"], ids=["unconditioned", "non-indoor"])
    def test_head_zone_must_be_conditioned_and_indoor(self, kind: SpaceKindName) -> None:
        manifest = multi_head_manifest()
        zones = manifest.get("zones")
        assert zones is not None
        zones[0]["floor_area_m2"] = 35.0
        zones[1]["floor_area_m2"] = 25.0
        zones.append(
            {
                "key": "spare",
                "kind": kind,
                "conditioning": "unconditioned",
                "display_name": "Spare",
                "floor_area_m2": 10.0,
                "volume_m3": 25.0,
            }
        )
        spare = MSHPHead(
            "h_spare",
            "spare",
            rated_shr=0.8,
            fan_power_w=25.0,
            heating_capacity_w=2500.0,
            cooling_capacity_w=2500.0,
        )
        bp = _blueprint(manifest=manifest)

        with pytest.raises(ValueError, match="requires a conditioned indoor zone"):
            bp.add_equipment(
                MultiHeadMiniSplit("BadZone", _vrf_outdoor(), [_heads()[0], spare])
            )

    def test_non_finite_resistive_defrost_capacity_raises_value_error(self) -> None:
        with pytest.raises(ValueError, match="resistive_defrost_capacity_w"):
            MSHPOutdoorUnit(
                cooling={"rating": {"kind": "SEER2", "value": 18.0}},
                heating={"rating": {"kind": "HSPF2", "value": 9.0}},
                defrost_resistive_capacity_w=float("nan"),
            )


class TestMultiHeadStageTable:
    def test_programmatic_autosized_stage_table_pre_and_post(self) -> None:
        bp = _blueprint()
        bp.add_equipment(
            MultiHeadMiniSplit(
                "Auto MSH",
                _rating_outdoor(autosize=True),
                _heads(autosize=True),
            )
        )
        pre = bp.multi_head_stage_table("Auto MSH")
        assert pre is not None
        for axis in ("cooling", "heating"):
            summary = pre[axis]
            assert summary["model"] == "multispeed_stages"
            assert summary["autosize"] is True
            assert summary["stage_capacities_w"] == []
            assert len(summary["capacity_ratios"]) == 4
            assert len(summary["stage_eirs"]) == 4
            assert summary["speed_control_mode"] == "multi_speed_interpolated"
            assert summary["curve_summary"] is None
        assert [head["head_id"] for head in pre["heads"]] == ["h_bed", "h_liv"]
        assert [head["zone_key"] for head in pre["heads"]] == ["bedroom", "living"]
        assert all(head["cooling_capacity_w"] == 0.0 for head in pre["heads"])
        assert bp.multi_head_stage_table("missing") is None

        dwelling = bp.build()
        post = dwelling.multi_head_stage_table("Auto MSH")
        assert post is not None
        for head in post["heads"]:
            assert head["heating_capacity_w"] > 0.0
            assert head["cooling_capacity_w"] > 0.0
        cooling_summary = post["cooling"]
        assert cooling_summary["autosize"] is True
        assert len(cooling_summary["stage_capacities_w"]) == 4
        cooling_head_sum = sum(head["cooling_capacity_w"] for head in post["heads"])
        assert cooling_summary["stage_capacities_w"][-1] == pytest.approx(
            cooling_head_sum, rel=1e-9
        )
        heating_summary = post["heating"]
        assert heating_summary["autosize"] is True
        assert len(heating_summary["stage_capacities_w"]) == 4
        heating_head_sum = sum(head["heating_capacity_w"] for head in post["heads"])
        assert heating_summary["stage_capacities_w"][-1] == pytest.approx(
            heating_head_sum, rel=1e-9
        )
        pre_ref = dwelling.blueprint().multi_head_stage_table("Auto MSH")
        assert pre_ref is not None
        assert pre_ref["cooling"]["stage_capacities_w"] == []
        assert dwelling.blueprint().multi_head_stage_table("missing") is None
        assert dwelling.multi_head_stage_table("missing") is None

    @pytest.mark.parametrize(
        ("outdoor", "cooling_top_w", "heating_top_w"),
        [
            (_rating_outdoor(), 8000.0, 9600.0),
            (_vrf_outdoor(rated_capacity_w=12_000.0), 12_000.0, 12_000.0),
        ],
        ids=["rating-resolved-stages", "vrf-rated"],
    )
    def test_head_autosize_preserves_explicit_outdoor_capacity(
        self, outdoor: MSHPOutdoorUnit, cooling_top_w: float, heating_top_w: float
    ) -> None:
        bp = _blueprint()
        bp.add_equipment(MultiHeadMiniSplit("Head Autosize", outdoor, _heads(autosize=True)))

        pre = bp.multi_head_stage_table("Head Autosize")
        assert pre is not None
        for axis, expected_top_w in (("cooling", cooling_top_w), ("heating", heating_top_w)):
            assert pre[axis]["autosize"] is True
            assert pre[axis]["rated_capacity_w"] == expected_top_w
            assert pre[axis]["stage_capacities_w"][-1] == expected_top_w

        dwelling = bp.build()
        post = dwelling.multi_head_stage_table("Head Autosize")
        assert post is not None
        for axis in ("cooling", "heating"):
            assert post[axis] == pre[axis]
        assert all(
            head["heating_capacity_w"] > 0.0 and head["cooling_capacity_w"] > 0.0
            for head in post["heads"]
        )

    def test_programmatic_vrf_stage_table_fields_pre_and_post(self) -> None:
        bp = _blueprint()
        bp.add_equipment(_composite(name="VRF MSH"))
        pre = bp.multi_head_stage_table("VRF MSH")
        assert pre is not None
        cooling = pre["cooling"]
        assert cooling["model"] == "vrf_sys_curve"
        assert cooling["autosize"] is False
        assert cooling["rated_capacity_w"] == 8000.0
        assert cooling["rated_eir"] == 0.3
        assert cooling["stage_capacities_w"] == [8000.0]
        assert cooling["capacity_ratios"] == [1.0]
        assert cooling["stage_eirs"] == [0.3]
        assert cooling["speed_control_mode"] is None
        curve = cooling["curve_summary"]
        assert curve is not None
        assert curve["cap_ft"] == [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        assert curve["eir_fplr_low"] == [1.0, 0.0, 0.0, 0.0]
        assert curve["plf_fplr"] == [0.85, 0.15, 0.0]
        assert curve["min_plr"] == 0.25
        assert curve["cap_ft_high"] is None
        assert pre["heating"]["rated_eir"] == 0.35
        assert pre["heads"] == [
            {
                "head_id": "h_bed",
                "zone_key": "bedroom",
                "heating_capacity_w": 2500.0,
                "cooling_capacity_w": 2500.0,
                "rated_shr": 0.8,
                "fan_power_w": 25.0,
                "priority": 2,
            },
            {
                "head_id": "h_liv",
                "zone_key": "living",
                "heating_capacity_w": 3000.0,
                "cooling_capacity_w": 3000.0,
                "rated_shr": 0.8,
                "fan_power_w": 30.0,
                "priority": 1,
            },
        ]
        dwelling = bp.build()
        assert dwelling.multi_head_stage_table("VRF MSH") == pre

    def test_optional_combination_ratio_curve_bounds_survive_blueprint_assembly(self) -> None:
        def outdoor(with_cr_curves: bool) -> MSHPOutdoorUnit:
            cr_kwargs: dict[str, Any] = {}
            if with_cr_curves:
                cr_kwargs["cr_curve_cooling"] = {
                    "coeffs": [0.618055, 0.381945, 0.0, 0.0]
                }
                cr_kwargs["cr_curve_heating"] = {
                    "coeffs": [0.96034, 0.03966, 0.0, 0.0]
                }
            return MSHPOutdoorUnit(
                cooling={
                    "vrf_sys_curve": {"rated_capacity_w": 4000.0, "rated_eir": 0.3}
                },
                heating={
                    "vrf_sys_curve": {"rated_capacity_w": 4000.0, "rated_eir": 0.35}
                },
                **cr_kwargs,
            )

        def high_cr_heads() -> list[MSHPHead]:
            return [
                MSHPHead(
                    "h_liv",
                    "living",
                    rated_shr=0.8,
                    fan_power_w=30.0,
                    heating_capacity_w=3000.0,
                    cooling_capacity_w=3000.0,
                    heating_setpoint_c=5.0,
                    cooling_setpoint_c=10.0,
                    priority=1,
                ),
                MSHPHead(
                    "h_bed",
                    "bedroom",
                    rated_shr=0.8,
                    fan_power_w=25.0,
                    heating_capacity_w=2500.0,
                    cooling_capacity_w=2500.0,
                    heating_setpoint_c=5.0,
                    cooling_setpoint_c=10.0,
                    priority=2,
                ),
            ]

        manifest = multi_head_manifest(heating_c=5.0, cooling_c=10.0)
        baseline = _built_dwelling(
            start_time="2023-07-01T12:00:00",
            manifest=manifest,
            outdoor=outdoor(False),
            heads=high_cr_heads(),
        )
        curved = _built_dwelling(
            start_time="2023-07-01T12:00:00",
            manifest=manifest,
            outdoor=outdoor(True),
            heads=high_cr_heads(),
        )
        baseline_steps = [baseline.step() for _ in range(8)]
        curved_steps = [curved.step() for _ in range(8)]
        baseline_cooling = max(step["hvac_cooling_w"] for step in baseline_steps)
        curved_cooling = max(step["hvac_cooling_w"] for step in curved_steps)
        assert baseline_cooling > 0.0
        assert curved_cooling > baseline_cooling * 1.01, (
            "a high-CR cooling combination-ratio curve must raise delivered capacity: "
            f"curved={curved_cooling} baseline={baseline_cooling}"
        )

    def test_explicit_multispeed_axes_survive_blueprint_assembly(self) -> None:
        outdoor = MSHPOutdoorUnit(
            cooling={
                "multispeed_stages": {
                    "stage_capacities_w": [2000.0, 4000.0, 6000.0, 8000.0],
                    "stage_eirs": [0.22, 0.24, 0.26, 0.28],
                    "speed_control_mode": "variable_speed",
                    "plf_cd": 0.2,
                    "min_plr": 0.3,
                }
            },
            heating={
                "multispeed_stages": {
                    "stage_capacities_w": [2000.0, 4000.0, 6000.0, 8000.0],
                    "stage_eirs": [0.3, 0.32, 0.34, 0.36],
                    "speed_control_mode": "multi_speed_interpolated",
                }
            },
        )
        bp = _blueprint()
        bp.add_equipment(MultiHeadMiniSplit(EQUIPMENT, outdoor, _heads()))

        pre = bp.multi_head_stage_table(EQUIPMENT)
        assert pre is not None
        assert pre["cooling"]["model"] == "multispeed_stages"
        assert pre["cooling"]["speed_control_mode"] == "variable_speed"
        assert pre["cooling"]["stage_capacities_w"] == [2000.0, 4000.0, 6000.0, 8000.0]
        assert pre["heating"]["speed_control_mode"] == "multi_speed_interpolated"

        dwelling = bp.build()
        assert dwelling.multi_head_stage_table(EQUIPMENT) == pre

    def test_non_multi_head_and_missing_names_return_none(self) -> None:
        blueprint = DwellingBlueprint.from_hpxml(
            BASE_HPXML,
            SCHEDULE,
            WEATHER,
            config=_config("2019-01-01T00:00:00", duration_s=900),
            defaults=str(HARES_DEFAULTS),
        )
        assert blueprint.multi_head_stage_table("Gas Furnace") is None
        assert blueprint.multi_head_stage_table("missing") is None
        dwelling = blueprint.build()
        assert dwelling.multi_head_stage_table("Gas Furnace") is None
        assert dwelling.blueprint().multi_head_stage_table("Gas Furnace") is None


class TestMultiHeadSimulation:
    def test_heating_run_delivers_per_zone_temperatures_power_closure_and_metrics(
        self,
    ) -> None:
        dwelling = _built_dwelling()
        results = [dwelling.step() for _ in range(8)]
        result = dwelling.finish()
        assert any(step["hvac_heating_w"] > 0.0 for step in results)
        assert results[-1]["hvac_cooling_w"] == 0.0

        metrics = _metrics(result)
        assert set(metrics.zone_metrics) == {"bedroom", "living"}
        for zone in metrics.zone_metrics.values():
            assert zone.hvac_electric_kwh is not None and zone.hvac_electric_kwh > 0.0
            assert (
                zone.hvac_heating_delivered_kwh is not None
                and zone.hvac_heating_delivered_kwh > 0.0
            )
            assert zone.hvac_cooling_delivered_kwh == 0.0
            assert zone.unmet_heating_kwh is not None and zone.unmet_heating_kwh >= 0.0
            assert zone.unmet_cooling_kwh == 0.0
            assert zone.mean_temp_c is not None and -20.0 < zone.mean_temp_c < 40.0
        assert metrics.efficiency.hvac_heating_cop is not None
        assert metrics.efficiency.hvac_heating_cop > 0.0
        assert metrics.total_energy_kwh.per_end_use["hvac_heating"] > 0.0
        assert metrics.total_energy_kwh.per_end_use["hvac_cooling"] == 0.0

        frame = result.reports[0].table()
        for zone_key, label in (("bedroom", "Bedroom"), ("living", "Living")):
            temperatures = frame[f"Temperature - {label} (C)"]
            assert temperatures.null_count() == 0
            assert all(
                value is not None and -20.0 < float(value) < 40.0
                for value in temperatures.to_list()
            )
            zone_mean = metrics.zone_metrics[zone_key].mean_temp_c
            assert zone_mean == pytest.approx(
                as_float(temperatures.mean(), "zone mean temperature"), abs=1e-9
            )

        named = result.reports[1].table()
        meter = named[f"{EQUIPMENT} Electric Power (kW)"]
        heating = named["HVAC Heating End Use Electric Power (kW)"]
        cooling = named["HVAC Cooling End Use Electric Power (kW)"]
        living = named["Multi-Head HVAC Electric Power - Living (W)"]
        bedroom = named["Multi-Head HVAC Electric Power - Bedroom (W)"]
        assert meter.to_list() == pytest.approx(heating.to_list(), abs=1e-12)
        assert cooling.to_list() == pytest.approx([0.0] * 8, abs=1e-12)
        assert any(value is not None and value > 0.0 for value in meter.to_list())
        for row in range(named.height):
            assert float(living[row]) + float(bedroom[row]) == pytest.approx(
                float(meter[row]) * 1000.0, abs=1e-6
            )
        assert results[-1]["net_electric_power_w"] == pytest.approx(
            float(meter[-1]) * 1000.0, rel=1e-9
        )

    def test_cooling_run_populates_cooling_metrics_and_power_split(self) -> None:
        dwelling = _built_dwelling(
            start_time="2023-07-01T12:00:00",
            manifest=multi_head_manifest(heating_c=10.0, cooling_c=18.0),
            heads=_heads_with_setpoints(10.0, 15.0),
        )
        results = [dwelling.step() for _ in range(8)]
        result = dwelling.finish()
        assert any(step["hvac_cooling_w"] > 0.0 for step in results)
        metrics = _metrics(result)
        assert metrics.efficiency.hvac_cooling_cop is not None
        assert metrics.efficiency.hvac_cooling_cop > 0.0
        assert metrics.total_energy_kwh.per_end_use["hvac_cooling"] > 0.0
        assert metrics.total_energy_kwh.per_end_use["hvac_heating"] == 0.0
        for zone in metrics.zone_metrics.values():
            assert zone.hvac_electric_kwh is not None and zone.hvac_electric_kwh > 0.0
            assert (
                zone.hvac_cooling_delivered_kwh is not None
                and zone.hvac_cooling_delivered_kwh > 0.0
            )
            assert zone.hvac_heating_delivered_kwh == 0.0

        named = result.reports[1].table()
        meter = named[f"{EQUIPMENT} Electric Power (kW)"]
        heating = named["HVAC Heating End Use Electric Power (kW)"]
        cooling = named["HVAC Cooling End Use Electric Power (kW)"]
        assert cooling.to_list() == pytest.approx(meter.to_list(), abs=1e-12)
        assert heating.to_list() == pytest.approx([0.0] * 8, abs=1e-12)

    def test_hpxml_composite_exposes_stage_table_and_multi_head_metrics(self) -> None:
        bp = DwellingBlueprint.from_hpxml(
            str(MULTI_HEAD_HPXML),
            SCHEDULE,
            WEATHER,
            config=_config("2023-01-01T00:00:00", duration_s=4 * 900),
            defaults=str(HARES_DEFAULTS),
            zone_manifest=multi_head_manifest(),
        )
        pre = bp.multi_head_stage_table(NAME)
        assert pre is not None
        assert len(pre["heads"]) == 2
        dwelling = bp.build()
        post = dwelling.multi_head_stage_table(NAME)
        assert post is not None
        assert [head["head_id"] for head in post["heads"]] == ["HeadBedroom", "HeadLiving"]
        dwelling.initialize()
        for _ in range(4):
            dwelling.step()
        result = dwelling.finish()
        metrics = _metrics(result)
        for zone in metrics.zone_metrics.values():
            assert zone.hvac_electric_kwh is not None


class TestMultiHeadControls:
    def test_zone_scoped_setpoints_deltas_and_mode_overrides_reach_their_head(
        self,
    ) -> None:
        dwelling = _built_dwelling()
        bedroom_id = next(zone["id"] for zone in dwelling.zones if zone["key"] == "bedroom")
        living_id = next(zone["id"] for zone in dwelling.zones if zone["key"] == "living")
        dwelling.step()
        initial = dwelling.telemetry().zone()
        bedroom_index = initial["ids"].index(bedroom_id)
        living_index = initial["ids"].index(living_id)
        living_before = (
            initial["setpoint_heat_c"][living_index],
            initial["setpoint_cool_c"][living_index],
        )
        bedroom_before = (
            initial["setpoint_heat_c"][bedroom_index],
            initial["setpoint_cool_c"][bedroom_index],
        )

        setpoint = ControlSignal.from_dict(
            ControlSignal.zone_thermal_setpoint(
                bedroom_id,
                heat_c=bedroom_before[0] - 1.0,
                cool_c=bedroom_before[1],
                deadband_c=1.5,
            ).to_dict()
        )
        assert dwelling.validate_control(EQUIPMENT, setpoint) is True
        dwelling.apply_control(EQUIPMENT, setpoint)
        dwelling.step()
        telemetry = dwelling.telemetry().zone()
        assert telemetry["setpoint_heat_c"][living_index] == living_before[0]
        assert telemetry["setpoint_cool_c"][living_index] == living_before[1]
        assert telemetry["setpoint_heat_c"][bedroom_index] == bedroom_before[0] - 1.0
        assert telemetry["setpoint_cool_c"][bedroom_index] == bedroom_before[1]

        dwelling.apply_control(
            EQUIPMENT,
            ControlSignal.zone_thermal_setpoint_delta(
                bedroom_id, heating_delta_c=-1.0, cooling_delta_c=-1.0
            ),
        )
        dwelling.step()
        telemetry = dwelling.telemetry().zone()
        assert telemetry["setpoint_heat_c"][living_index] == living_before[0]
        assert telemetry["setpoint_cool_c"][living_index] == living_before[1]
        assert telemetry["setpoint_heat_c"][bedroom_index] == bedroom_before[0] - 1.0
        assert telemetry["setpoint_cool_c"][bedroom_index] == bedroom_before[1] - 1.0

        dwelling.apply_control(EQUIPMENT, ControlSignal.zone_mode_override(living_id, Mode.Off))
        dwelling.apply_control(EQUIPMENT, ControlSignal.zone_mode_override(bedroom_id, Mode.Off))
        off_step = dwelling.step()
        assert off_step["hvac_heating_w"] == 0.0
        dwelling.apply_control(EQUIPMENT, ControlSignal.zone_mode_override(living_id, None))
        dwelling.apply_control(EQUIPMENT, ControlSignal.zone_mode_override(bedroom_id, None))
        restarted = [dwelling.step() for _ in range(2)]
        assert any(step["hvac_heating_w"] > 0.0 for step in restarted)

    def test_unknown_zone_and_legacy_equipment_fail_closed(self) -> None:
        dwelling = _built_dwelling()
        with pytest.raises(ValueError):
            dwelling.apply_control(EQUIPMENT, ControlSignal.zone_thermal_setpoint(999, heat_c=20.0))

        legacy = Dwelling.from_hpxml(
            BASE_HPXML,
            SCHEDULE,
            WEATHER,
            config=_config("2019-01-01T00:00:00", duration_s=900),
            defaults=str(HARES_DEFAULTS),
        )
        signal = ControlSignal.zone_thermal_setpoint(1, heat_c=18.0)
        assert legacy.validate_control("Gas Furnace", signal) is False
        with pytest.raises(ValueError, match="unsupported control signal"):
            legacy.apply_control("Gas Furnace", signal)


class TestMultiHeadLiveMutation:
    def test_inert_stage_shrs_and_flow_fraction_curves_are_rejected(self) -> None:
        stage_shrs_cooling: Any = {
            "multispeed_stages": {
                "stage_capacities_w": [2000.0, 4000.0, 6000.0],
                "stage_eirs": [0.22, 0.24, 0.28],
                "stage_shrs": [0.85, 0.8, 0.75],
            }
        }
        with pytest.raises(ValueError, match="stage_shrs"):
            MSHPOutdoorUnit(
                cooling=stage_shrs_cooling,
                heating={
                    "multispeed_stages": {
                        "stage_capacities_w": [2000.0, 4000.0, 6000.0],
                        "stage_eirs": [0.3, 0.32, 0.36],
                    }
                },
            )

        flow_curves: Any = {
            "stages": [
                {
                    "capacity_ff": [1.0, 0.0, 0.0],
                    "eir_ff": [1.0, 0.0, 0.0],
                }
                for _ in range(3)
            ]
        }
        with pytest.raises(ValueError, match="flow-fraction"):
            MSHPOutdoorUnit(
                cooling={
                    "multispeed_stages": {
                        "stage_capacities_w": [2000.0, 4000.0, 6000.0],
                        "stage_eirs": [0.22, 0.24, 0.28],
                        "curves": flow_curves,
                    }
                },
                heating={
                    "multispeed_stages": {
                        "stage_capacities_w": [2000.0, 4000.0, 6000.0],
                        "stage_eirs": [0.3, 0.32, 0.36],
                    }
                },
            )

    def test_legacy_fixed_defrost_power_is_rejected(self) -> None:
        with pytest.raises(ValueError, match="defrost_power_w"):
            MSHPOutdoorUnit(
                cooling={
                    "vrf_sys_curve": {"rated_capacity_w": 8000.0, "rated_eir": 0.3}
                },
                heating={
                    "vrf_sys_curve": {"rated_capacity_w": 8000.0, "rated_eir": 0.35}
                },
                defrost_power_w=50.0,
            )

    def test_resistive_defrost_zone_heat_fraction_is_rejected(self) -> None:
        with pytest.raises(ValueError, match="resistive_defrost_zone_fraction"):
            MSHPOutdoorUnit(
                cooling={
                    "vrf_sys_curve": {"rated_capacity_w": 8000.0, "rated_eir": 0.3}
                },
                heating={
                    "vrf_sys_curve": {"rated_capacity_w": 8000.0, "rated_eir": 0.35}
                },
                defrost_strategy="resistive",
                defrost_resistive_capacity_w=4000.0,
                defrost_resistive_zone_fraction=0.25,
            )

    def test_live_add_and_replace_fail_closed_and_remove_succeeds(self) -> None:
        bp = _blueprint(
            config=_config("2023-01-01T00:00:00", reports=[]),
        )
        bp.add_equipment(_composite(name=EQUIPMENT))
        dwelling = bp.build()
        before_names = dwelling.equipment_names()
        before_model = dwelling.resolved_model()
        replacement = _composite(name="Live MSH")
        with pytest.raises(
            HaresEquipmentError, match="live add/replace of a Multi Head Mini Split"
        ):
            # Blueprint-only input: exercise the live API's runtime rejection too.
            dwelling.add_equipment(replacement)  # type: ignore[arg-type]
        assert dwelling.equipment_names() == before_names
        assert dwelling.resolved_model() == before_model

        with pytest.raises(
            HaresEquipmentError, match="live add/replace of a Multi Head Mini Split"
        ):
            # Blueprint-only input: exercise the live API's runtime rejection too.
            dwelling.replace_equipment(EQUIPMENT, replacement)  # type: ignore[arg-type]
        assert dwelling.equipment_names() == before_names
        assert dwelling.resolved_model() == before_model

        dwelling.remove_equipment(EQUIPMENT)
        assert dwelling.equipment_names() == []
