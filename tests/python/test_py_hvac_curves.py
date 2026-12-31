"""Behavioural tests for the Python DX and mini-split HVAC API.

Covers the typed ``curves``/``rating``/stage-table constructors, the
``is_mini_split`` class-routing repair, the dual pre-build/post-autosize
stage-table inspection surface, and an end-to-end assembled run with custom
curves, warnings, and checkpoint continuity. Every assertion reads observable
behaviour through the real production entry point: constructing an
``EquipmentSpec``, adding it to a ``DwellingBlueprint``, inspecting the
composition-resolved and post-autosize stage tables, and stepping a built
``Dwelling``.
"""

# The negative constructor calls below must need their narrow suppressions.
# pyright: reportUnnecessaryTypeIgnoreComment=true

from __future__ import annotations

from typing import Any

import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER

import hares
from hares import (
    AirConditioner,
    ASHPCooler,
    ASHPHeater,
    Dwelling,
    DwellingBlueprint,
    ElectricBaseboard,
    ElectricBoiler,
    ElectricFurnace,
    EndUse,
    GasFurnace,
    HvacCurveSet,
    HvacRating,
    MSHPCooler,
    MSHPHeater,
    RoomAC,
    SimulationConfig,
)

# A two-stage custom curve set with explicit per-stage flow bounds. The
# temperature polynomials are flat so the resolved ladder is exactly the
# caller's stage count, and the flow bounds exercise the per-stage bound
# storage.
TWO_STAGE_CURVES: HvacCurveSet = {
    "stages": [
        {
            "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "eir_ft": [0.25, 0.0, 0.0, 0.0, 0.0, 0.0],
            "bounds": {"ff_min": 0.7, "ff_max": 1.1},
        },
        {
            "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "eir_ft": [0.25, 0.0, 0.0, 0.0, 0.0, 0.0],
            "bounds": {"ff_min": 0.7, "ff_max": 1.1},
        },
    ],
}

SEER_RATING: HvacRating = {"kind": "SEER", "value": 16.0}
HSPF_RATING: HvacRating = {"kind": "HSPF", "value": 9.5}
EER_RATING: HvacRating = {"kind": "EER", "value": 11.0}
CSPF_RATING: HvacRating = {"kind": "CSPF", "value": 5.0}
BROADCAST_CURVES: HvacCurveSet = {
    "stages": [
        {
            "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        }
    ]
}


def _blueprint(
    duration_s: int = 3600,
    time_res_s: int = 60,
    start_time: str = "2019-01-01T00:00:00",
    overrides: dict[str, Any] | None = None,
) -> DwellingBlueprint:
    return DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            duration=duration_s,
            time_res=time_res_s,
            start_time=start_time,
        ),
        overrides=overrides,
    )


def _replace_hvac(
    bp: DwellingBlueprint,
    *,
    heating: hares.BlueprintEquipmentInput | None = None,
    cooling: hares.BlueprintEquipmentInput | None = None,
) -> DwellingBlueprint:
    """Remove the base HPXML's HVAC on the replaced sides, then add the given
    equipment. The base fixture's heating and cooling classes differ from the
    programmatic ones, so both are dropped before the custom units attach."""
    uses = []
    if heating is not None:
        uses.append(EndUse.HVAC_HEATING)
    if cooling is not None:
        uses.append(EndUse.HVAC_COOLING)
    if uses:
        bp.remove_equipment_by_end_use(uses)
    if heating is not None:
        bp.add_equipment(heating)
    if cooling is not None:
        bp.add_equipment(cooling)
    return bp


# ---------------------------------------------------------------------------
# Constructor surface and validation
# ---------------------------------------------------------------------------


class TestConstructorSurface:
    def test_new_classes_are_exported(self) -> None:
        for name in ("RoomAC", "MSHPCooler", "MSHPHeater"):
            assert name in hares.__all__
            assert getattr(hares, name) is not None

    def test_existing_positional_signatures_are_preserved(self) -> None:
        # The pre-extension positional order still binds without keyword names.
        ac = AirConditioner("AC", False, 10000.0, 0.25, 14.0)
        assert ac.name == "AC"
        assert ac.capacity_w == 10000.0
        assert ac.eir == 0.25
        assert ac.seer == 14.0
        cooler = ASHPCooler("C", False, 9000.0, 16.0, 1, True, 0.75, 100.0)
        assert cooler.is_mini_split is True
        heater = ASHPHeater("H", False, 9000.0, 9.0, 1, False, 5000.0, "electric")
        assert heater.backup_capacity_w == 5000.0

    def test_room_ac_has_no_fan_power_parameter(self) -> None:
        # RoomAcConfig has no fan-power field, so the constructor must reject
        # the keyword rather than silently ignore it. ``Any`` lets the call
        # through Pyright's known-signature check: the rejection is the point.
        constructor: Any = RoomAC
        with pytest.raises(TypeError):
            constructor("R", capacity_w=12000.0, fan_power_w=100.0)

    def test_room_ac_rejects_multi_stage_curves(self) -> None:
        with pytest.raises(ValueError, match="single stage"):
            RoomAC("R", autosize=True, curves=TWO_STAGE_CURVES)

    @pytest.mark.parametrize(
        ("factory", "conflict_kwargs"),
        [
            (AirConditioner, {"seer": 16.0}),
            (AirConditioner, {"eir": 0.25}),
            (RoomAC, {"eer": 11.0}),
            (RoomAC, {"eir": 0.25}),
            (ASHPCooler, {"seer": 16.0}),
            (ASHPHeater, {"hspf": 9.0}),
            (MSHPCooler, {"seer": 16.0}),
            (MSHPHeater, {"hspf": 9.0}),
        ],
        ids=[
            "central-ac-seer",
            "central-ac-eir",
            "room-ac-eer",
            "room-ac-eir",
            "ashp-cooler",
            "ashp-heater",
            "mshp-cooler",
            "mshp-heater",
        ],
    )
    def test_rating_conflicts_with_explicit_efficiency(
        self, factory, conflict_kwargs
    ) -> None:
        with pytest.raises(ValueError, match="conflicts"):
            factory(
                "X",
                autosize=True,
                rating=SEER_RATING,
                **conflict_kwargs,
            )

    def test_empty_measured_capacity_ladder_fails_closed(self) -> None:
        equipment = AirConditioner(
            "Empty Ladder",
            autosize=False,
            stage_capacities_w=[],
            stage_eirs=[0.25],
        )

        with pytest.raises(ValueError, match="capacity"):
            _replace_hvac(_blueprint(), cooling=equipment)

    def test_curves_rejects_unknown_key(self) -> None:
        # The extra key is deliberately outside the schema; ``Any`` lets the
        # call reach the strict deserializer that rejects it.
        curves: Any = {"stages": [{"capacity_ft": [1.0, 0, 0, 0, 0, 0]}], "bogus": 1}
        with pytest.raises(ValueError, match="unknown field"):
            AirConditioner("X", autosize=True, curves=curves)

    def test_rating_rejects_unknown_key(self) -> None:
        # Unknown keys in ``rating`` are rejected just like ``curves``.
        rating: Any = {"kind": "SEER", "value": 16.0, "bogus": 1}
        with pytest.raises(ValueError, match="unknown field"):
            AirConditioner("X", autosize=True, rating=rating)

    def test_curves_rejects_wrong_array_length(self) -> None:
        with pytest.raises(ValueError, match="invalid curve set"):
            AirConditioner(
                "X",
                autosize=True,
                curves={"stages": [{"capacity_ft": [1.0, 0.0]}]},
            )

    def test_speed_control_mode_rejects_unknown_token(self) -> None:
        # The invalid token is deliberately outside the Literal; ``Any`` lets
        # the call reach the runtime validation that rejects it.
        mode: Any = "ludicrous"
        with pytest.raises(ValueError, match="unrecognized mode"):
            AirConditioner("X", autosize=True, speed_control_mode=mode)

    def test_declared_properties_round_trip(self) -> None:
        rating = SEER_RATING
        ac = AirConditioner(
            "AC",
            autosize=True,
            curves=TWO_STAGE_CURVES,
            rating=rating,
            stage_eirs=[0.2, 0.18],
            stage_shrs=[0.8, 0.75],
            speed_control_mode="two_speed_setpoint",
            plf_cd=0.25,
        )
        assert ac.curves == TWO_STAGE_CURVES
        assert ac.rating == SEER_RATING
        assert ac.stage_eirs == [0.2, 0.18]
        assert ac.stage_shrs == [0.8, 0.75]
        assert ac.speed_control_mode == "two_speed_setpoint"
        assert ac.plf_cd == 0.25

        heater = MSHPHeater(
            "H",
            autosize=True,
            rating=HSPF_RATING,
            stage_eirs=[0.3, 0.28],
            min_compressor_fraction=0.4,
        )
        assert heater.rating == HSPF_RATING
        assert heater.stage_eirs == [0.3, 0.28]
        assert heater.min_compressor_fraction == 0.4
        assert heater.curves is None

    def test_room_ac_declared_properties(self) -> None:
        rac = RoomAC("R", autosize=True, rating=EER_RATING, plf_cd=0.25)
        assert rac.rating == EER_RATING
        assert rac.plf_cd == 0.25
        assert rac.curves is None


# ---------------------------------------------------------------------------
# Single-speed air-source 47 F rated COP
# ---------------------------------------------------------------------------


def _rated_eir(dw: Dwelling, name: str) -> float:
    """The resolved rated EIR of the named equipment from the built dwelling's
    read-back, after autosizing and defaults resolution."""
    resolved = next(entry for entry in dw.resolved_model()["equipment"] if entry["name"] == name)
    parameters = {parameter["name"]: parameter["value"] for parameter in resolved["parameters"]}
    return float(parameters["rated_eir"])


class TestSingleSpeedHeatPumpRatedCop:
    """A single-speed air-source heat pump maps its seasonal HSPF to the
    OpenStudio-HPXML 47 F gross rated COP, so the default HSPF 8.2 and an
    explicit ``hspf=8.2`` land on the same rated EIR through the real
    autosize and resolution path rather than the inflated seasonal
    3.412/HSPF reciprocal."""

    # The 47 F gross rated EIR at the default HSPF 8.2.
    EIR_47_AT_8_2 = 0.278575
    SEASONAL_RECIPROCAL_AT_8_2 = 3.412141633 / 8.2

    def test_default_and_explicit_hspf_resolve_the_same_rated_eir(self) -> None:
        # A central ASHP needs a backup capacity to build; it does not affect
        # the compressor rated EIR.
        default = _replace_hvac(
            _blueprint(),
            heating=ASHPHeater("HP", capacity_w=10_000.0, backup_capacity_w=5_000.0),
        )
        explicit = _replace_hvac(
            _blueprint(),
            heating=ASHPHeater("HP", capacity_w=10_000.0, hspf=8.2, backup_capacity_w=5_000.0),
        )

        default_eir = _rated_eir(default.build(), "HP")
        explicit_eir = _rated_eir(explicit.build(), "HP")

        assert default_eir == pytest.approx(self.EIR_47_AT_8_2, abs=1e-6)
        assert explicit_eir == pytest.approx(self.EIR_47_AT_8_2, abs=1e-6)
        assert default_eir == pytest.approx(explicit_eir, rel=1e-9)
        # The 47 F rated point is not the seasonal HSPF reciprocal.
        assert abs(default_eir - self.SEASONAL_RECIPROCAL_AT_8_2) > 0.05

    def test_mshp_default_hspf_resolves_the_47f_rated_eir(self) -> None:
        bp = _replace_hvac(_blueprint(), heating=MSHPHeater("MH", capacity_w=10_000.0))
        assert _rated_eir(bp.build(), "MH") == pytest.approx(self.EIR_47_AT_8_2, abs=1e-6)

    @pytest.mark.parametrize("factory", [ASHPHeater, MSHPHeater], ids=["ashp", "mshp"])
    def test_single_speed_hspf_entry_points_agree(self, factory) -> None:
        rating: HvacRating = {"kind": "HSPF", "value": 8.2}
        default = factory(
            "HP",
            capacity_w=10_000.0,
            backup_capacity_w=5_000.0,
            speed_control_mode="single_speed",
        )
        scalar = factory(
            "HP",
            capacity_w=10_000.0,
            hspf=8.2,
            backup_capacity_w=5_000.0,
            speed_control_mode="single_speed",
        )
        declared = factory(
            "HP",
            capacity_w=10_000.0,
            rating=rating,
            backup_capacity_w=5_000.0,
            speed_control_mode="single_speed",
        )

        default_eir = _rated_eir(_replace_hvac(_blueprint(), heating=default).build(), "HP")
        scalar_eir = _rated_eir(_replace_hvac(_blueprint(), heating=scalar).build(), "HP")
        declared_eir = _rated_eir(_replace_hvac(_blueprint(), heating=declared).build(), "HP")

        assert default_eir == pytest.approx(self.EIR_47_AT_8_2, abs=1e-6)
        assert scalar_eir == pytest.approx(default_eir, rel=1e-9)
        assert declared_eir == pytest.approx(default_eir, rel=1e-9)

    @pytest.mark.parametrize("factory", [ASHPHeater, MSHPHeater], ids=["ashp", "mshp"])
    @pytest.mark.parametrize("hspf", [0.0, -5.0, float("nan"), float("inf")])
    def test_invalid_hspf_raises_value_error(self, factory, hspf: float) -> None:
        with pytest.raises(ValueError, match="hspf"):
            factory("HP", capacity_w=10_000.0, hspf=hspf)


# ---------------------------------------------------------------------------
# is_mini_split routing repair
# ---------------------------------------------------------------------------


def _cooler_crankcase_kw(dw, name: str) -> float:
    for eq in dw.equipment():
        if eq.name == name:
            return float(eq.telemetry()["crankcase_kw"])
    raise AssertionError(f"equipment {name!r} not found")


class TestMiniSplitRouting:
    @pytest.mark.parametrize("autosize", [True, False], ids=["autosized", "fixed-capacity"])
    def test_ashp_cooler_with_is_mini_split_routes_to_mshp(self, autosize: bool) -> None:
        bp = _replace_hvac(
            _blueprint(),
            cooling=ASHPCooler(
                "MiniC",
                is_mini_split=True,
                autosize=autosize,
                capacity_w=None if autosize else 9_000.0,
                seer=18.0 if autosize else None,
            ),
        )
        # The pre-build table proves the spec name routed to the MSHP class:
        # the mini-split four-speed ladder, not the two-speed ASHP threshold
        # inference a SEER 18 air-source cooler would take.
        pre = bp.hvac_stage_table("MiniC")
        assert pre is not None
        assert len(pre.get("stage_capacity_ratios", [])) == 4
        assert pre.get("speed_control_mode") == "variable_speed"
        dw = bp.build()
        dw.initialize()
        dw.step()
        descriptor = next(d for d in dw.equipment_descriptors() if d.name == "MiniC")
        assert descriptor.equipment_type == "MSHP Cooler"
        # A directly constructed cooler cannot know whether a paired heater owns
        # the crankcase load, so it defaults to 0 W to avoid double-counting;
        # cooling-only direct configs enable it explicitly with crankcase_heater_w.
        assert _cooler_crankcase_kw(dw, "MiniC") == pytest.approx(0.0)

    @pytest.mark.parametrize("autosize", [True, False], ids=["autosized", "fixed-capacity"])
    def test_ashp_heater_with_is_mini_split_routes_to_mshp_without_backup(
        self, autosize: bool
    ) -> None:
        # A mini-split heater needs no backup capacity; routing it as a
        # central ASHP would raise "backup_capacity_w required".
        bp = _replace_hvac(
            _blueprint(),
            heating=ASHPHeater(
                "MiniH",
                is_mini_split=True,
                autosize=autosize,
                capacity_w=None if autosize else 9_000.0,
                hspf=9.5 if autosize else None,
            ),
        )
        dw = bp.build()
        dw.initialize()
        dw.step()
        descriptor = next(d for d in dw.equipment_descriptors() if d.name == "MiniH")
        assert descriptor.equipment_type == "MSHP Heater"
        for eq in dw.equipment():
            if eq.name == "MiniH":
                assert eq.telemetry()["backup_capacity_w"] == 0.0

    def test_mshp_constructors_route_to_mshp(self) -> None:
        bp = _replace_hvac(
            _blueprint(),
            heating=MSHPHeater("MH", autosize=True, hspf=9.5),
            cooling=MSHPCooler("MC", autosize=True, seer=18.0),
        )
        dw = bp.build()
        dw.initialize()
        types = {d.name: d.equipment_type for d in dw.equipment_descriptors()}
        assert types["MH"] == "MSHP Heater"
        assert types["MC"] == "MSHP Cooler"

    def test_plain_ashp_cooler_stays_ashp(self) -> None:
        bp = _replace_hvac(
            _blueprint(), cooling=ASHPCooler("C", autosize=True, seer=18.0)
        )
        dw = bp.build()
        dw.initialize()
        descriptor = next(d for d in dw.equipment_descriptors() if d.name == "C")
        assert descriptor.equipment_type == "ASHP Cooler"


# ---------------------------------------------------------------------------
# Dual stage-table inspection
# ---------------------------------------------------------------------------


class TestStageTableInspection:
    def test_absent_equipment_returns_none(self) -> None:
        bp = _replace_hvac(_blueprint(), cooling=MSHPCooler("MC", autosize=True, seer=18.0))
        assert bp.hvac_stage_table("No Such Equipment") is None
        dw = bp.build()
        assert dw.hvac_stage_table("No Such Equipment") is None

    def test_non_dx_equipment_returns_none(self) -> None:
        bp = _blueprint()
        # The base fixture's gas furnace is not a DX spec.
        assert bp.hvac_stage_table("Gas Furnace") is None

    def test_prebuild_autosize_reports_ratios_without_capacities(self) -> None:
        bp = _replace_hvac(_blueprint(), cooling=MSHPCooler("MC", autosize=True, seer=18.0))
        table = bp.hvac_stage_table("MC")
        assert table is not None
        assert table["autosize"] is True
        assert table["stage_capacities_w"] is None
        assert len(table.get("stage_capacity_ratios", [])) == len(table["stage_eirs"])
        assert table.get("speed_control_mode") == "variable_speed"
        assert table.get("stage_shrs")

    def test_postbuild_autosize_reports_capacities(self) -> None:
        bp = _replace_hvac(_blueprint(), cooling=MSHPCooler("MC", autosize=True, seer=18.0))
        dw = bp.build()
        table = dw.hvac_stage_table("MC")
        assert table is not None
        assert table["autosize"] is True
        capacities = table["stage_capacities_w"]
        assert capacities is not None
        assert len(capacities) == len(table.get("stage_capacity_ratios", []))
        assert all(c > 0.0 for c in capacities)

    def test_fixed_capacity_prebuild_reports_capacities(self) -> None:
        bp = _replace_hvac(
            _blueprint(),
            cooling=MSHPCooler("MC", autosize=False, capacity_w=9000.0, seer=18.0),
        )
        table = bp.hvac_stage_table("MC")
        assert table is not None
        assert table["autosize"] is False
        assert table["stage_capacities_w"] is not None

    @pytest.mark.parametrize(
        ("factory", "side", "extra_kwargs"),
        [
            (AirConditioner, "cooling", {}),
            (ASHPCooler, "cooling", {}),
            (ASHPHeater, "heating", {"backup_capacity_w": 5_000.0}),
            (MSHPCooler, "cooling", {}),
            (MSHPHeater, "heating", {}),
        ],
        ids=["central-ac", "ashp-cooler", "ashp-heater", "mshp-cooler", "mshp-heater"],
    )
    def test_measured_ladder_supplies_omitted_scalar_capacity(
        self, factory, side: str, extra_kwargs
    ) -> None:
        equipment = factory(
            "Measured",
            autosize=False,
            stage_capacities_w=[6_000.0, 9_000.0],
            stage_eirs=[0.30, 0.25],
            **extra_kwargs,
        )
        assert equipment.stage_capacities_w == [6_000.0, 9_000.0]
        bp = _replace_hvac(
            _blueprint(),
            heating=equipment if side == "heating" else None,
            cooling=equipment if side == "cooling" else None,
        )

        table = bp.hvac_stage_table("Measured")

        assert table is not None
        assert table["stage_capacities_w"] == [6_000.0, 9_000.0]
        assert table["stage_eirs"] == [0.30, 0.25]
        resolved = next(
            entry for entry in bp.validate()["equipment"] if entry["name"] == "Measured"
        )
        parameters = {
            parameter["name"]: parameter["value"] for parameter in resolved["parameters"]
        }
        assert parameters["rated_capacity_w"] == 9_000.0
        assert parameters["rated_eir"] == 0.25

    def test_frozen_blueprint_ref_exposes_stage_table(self) -> None:
        bp = _replace_hvac(_blueprint(), cooling=MSHPCooler("MC", autosize=True, seer=18.0))
        dw = bp.build()
        # The frozen blueprint ref reads the pre-build, composition-resolved
        # table: capacities are still deferred to autosizing, the ratios are
        # already populated.
        table = dw.blueprint().hvac_stage_table("MC")
        assert table is not None
        assert table["stage_capacities_w"] is None
        assert table.get("stage_capacity_ratios")

    def test_custom_curves_rating_and_mode_surface(self) -> None:
        bp = _replace_hvac(
            _blueprint(),
            cooling=AirConditioner(
                "Custom AC",
                autosize=True,
                curves=TWO_STAGE_CURVES,
                rating=SEER_RATING,
                speed_control_mode="two_speed_setpoint",
            ),
        )
        table = bp.hvac_stage_table("Custom AC")
        assert table is not None
        assert table.get("curves") == TWO_STAGE_CURVES
        assert table.get("rating") == SEER_RATING
        assert table.get("speed_control_mode") == "two_speed_setpoint"
        assert table["stage_capacities_w"] is None
        assert table.get("stage_capacity_ratios") == [0.72, 1.0]

    def test_fixed_speed_cspf_table_carries_iso_cycling_coefficient(self) -> None:
        bp = _replace_hvac(
            _blueprint(),
            cooling=AirConditioner(
                "Fixed CSPF",
                autosize=True,
                curves=BROADCAST_CURVES,
                rating=CSPF_RATING,
                speed_control_mode="single_speed",
            ),
        )

        table = bp.hvac_stage_table("Fixed CSPF")

        assert table is not None
        assert table.get("plf_cd") == 0.25
        curves = table.get("curves")
        assert curves is not None
        assert all("plf_fplr" not in stage for stage in curves["stages"])

    def test_room_ac_scalar_table(self) -> None:
        bp = _replace_hvac(
            _blueprint(), cooling=RoomAC("R", autosize=False, capacity_w=12000.0, eer=11.0)
        )
        table = bp.hvac_stage_table("R")
        assert table is not None
        assert table.get("speed_control_mode") == "single_speed"
        assert len(table["stage_capacities_w"] or []) == 1


# ---------------------------------------------------------------------------
# End-to-end assembled run
# ---------------------------------------------------------------------------


class TestEndToEnd:
    def _build_custom_ac_dwelling(self):
        bp = _replace_hvac(
            _blueprint(duration_s=3600),
            cooling=AirConditioner(
                "Custom AC",
                autosize=True,
                curves=TWO_STAGE_CURVES,
                rating=SEER_RATING,
                speed_control_mode="two_speed_setpoint",
            ),
        )
        dw = bp.build()
        dw.initialize()
        return dw

    def test_custom_curve_dx_steps_and_reports_warnings(self) -> None:
        dw = self._build_custom_ac_dwelling()
        result = dw.step()
        assert "timestamp" in result
        # The custom EIR curve is deliberately not normalized at the rated
        # point, so the equipment emits its bounded normalization warning.
        warnings = dw.take_warnings()
        assert any("Custom AC" in w and "eir_ft" in w for w in warnings)

    def test_room_ac_custom_curves_resolve_and_step(self) -> None:
        bp = _replace_hvac(
            _blueprint(),
            cooling=RoomAC(
                "Custom Room AC",
                autosize=True,
                curves=BROADCAST_CURVES,
                rating=EER_RATING,
            ),
        )
        pre = bp.hvac_stage_table("Custom Room AC")
        assert pre is not None
        assert pre.get("curves") == BROADCAST_CURVES
        assert pre.get("rating") == EER_RATING

        dw = bp.build()
        dw.initialize()
        result = dw.step()

        assert "timestamp" in result
        post = dw.hvac_stage_table("Custom Room AC")
        assert post is not None
        assert len(post["stage_capacities_w"] or []) == 1

    def test_mini_split_heater_custom_curves_resolve_and_step(self) -> None:
        bp = _replace_hvac(
            _blueprint(),
            heating=MSHPHeater(
                "Custom Mini Heater",
                autosize=True,
                curves=BROADCAST_CURVES,
                rating=HSPF_RATING,
            ),
        )
        pre = bp.hvac_stage_table("Custom Mini Heater")
        assert pre is not None
        assert pre.get("curves") == BROADCAST_CURVES
        assert pre.get("rating") == HSPF_RATING

        dw = bp.build()
        dw.initialize()
        result = dw.step()

        assert "timestamp" in result
        post = dw.hvac_stage_table("Custom Mini Heater")
        assert post is not None
        assert len(post["stage_capacities_w"] or []) == 4

    def test_mini_split_cspf_custom_curves_resolve_and_step(self) -> None:
        bp = _replace_hvac(
            _blueprint(),
            cooling=MSHPCooler(
                "CSPF Mini",
                autosize=True,
                curves=BROADCAST_CURVES,
                rating=CSPF_RATING,
            ),
        )
        pre = bp.hvac_stage_table("CSPF Mini")
        assert pre is not None
        assert pre.get("rating") == CSPF_RATING
        assert pre.get("curves") == BROADCAST_CURVES
        assert len(pre.get("stage_capacity_ratios", [])) == 4

        dw = bp.build()
        dw.initialize()
        result = dw.step()

        assert "timestamp" in result
        assert any("Park" in warning for warning in dw.take_warnings())
        post = dw.hvac_stage_table("CSPF Mini")
        assert post is not None
        assert len(post["stage_capacities_w"] or []) == 4

    def test_custom_curve_dx_checkpoint_is_continuous(self) -> None:
        dw = self._build_custom_ac_dwelling()
        for _ in range(3):
            dw.step()
        state = bytes(dw.save_state())

        restored = self._build_custom_ac_dwelling()
        restored.load_state(state)
        result = restored.step()
        expected = dw.step()

        assert result == expected
        # The restored run keeps the custom ladder.
        table = restored.hvac_stage_table("Custom AC")
        assert table is not None
        assert table.get("curves") == TWO_STAGE_CURVES

    def test_positional_ac_measured_eir_wins_over_seer(self) -> None:
        # Preserved positional constructor passing both measured EIR (0.30)
        # and SEER (16.0): the measured scalar EIR must win at composition and
        # runtime rather than being overwritten by SEER-derived stage EIRs.
        bp_both = _replace_hvac(
            _blueprint(start_time="2019-07-15T12:00:00", duration_s=7200),
            cooling=AirConditioner("AC", False, 24000.0, 0.30, 16.0),
        )
        table = bp_both.hvac_stage_table("AC")
        assert table is not None
        assert table["stage_capacities_w"] == [24000.0]
        assert table["stage_eirs"] == []
        assert "speed_control_mode" not in table

        resolved = next(
            entry for entry in bp_both.validate()["equipment"] if entry["name"] == "AC"
        )
        parameters = {
            parameter["name"]: parameter["value"] for parameter in resolved["parameters"]
        }
        assert parameters["rated_eir"] == pytest.approx(0.30)

        bp_eir_only = _replace_hvac(
            _blueprint(start_time="2019-07-15T12:00:00", duration_s=7200),
            cooling=AirConditioner("AC", False, 24000.0, 0.30),
        )
        dw_both = bp_both.build()
        dw_eir_only = bp_eir_only.build()
        dw_both.initialize()
        dw_eir_only.initialize()
        both_power = 0.0
        eir_only_power = 0.0
        for _ in range(120):
            both_power += dw_both.step()["net_electric_power_w"]
            eir_only_power += dw_eir_only.step()["net_electric_power_w"]
        assert both_power == pytest.approx(eir_only_power, rel=1e-9)

    def test_dwelling_hvac_stage_table_reflects_curves_override(self) -> None:
        custom: HvacCurveSet = {
            "stages": [
                {
                    "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "bounds": {"ff_min": 0.50, "ff_max": 1.50},
                },
                {
                    "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "bounds": {"ff_min": 0.55, "ff_max": 1.45},
                },
                {
                    "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "bounds": {"ff_min": 0.60, "ff_max": 1.40},
                },
                {
                    "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "bounds": {"ff_min": 0.65, "ff_max": 1.35},
                },
            ]
        }
        bp = DwellingBlueprint.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                duration=3600,
                time_res=60,
                start_time="2019-07-15T12:00:00",
            ),
            overrides={"MSHP Cooler": {"curves": custom}},
        )
        _replace_hvac(
            bp,
            cooling=MSHPCooler(
                "MSHP Cooler", autosize=False, capacity_w=9000.0, seer=18.0
            ),
        )
        pre_table = bp.hvac_stage_table("MSHP Cooler")
        assert pre_table is not None
        assert pre_table.get("curves") != custom

        dw = bp.build()
        post_table = dw.hvac_stage_table("MSHP Cooler")
        assert post_table is not None
        assert post_table.get("curves") == custom


def _resolved_parameters(dwelling, name: str) -> dict[str, object]:
    """The named equipment's resolved parameter map from ``resolved_model``."""
    for entry in dwelling.resolved_model()["equipment"]:
        if entry["name"] == name:
            return {
                parameter["name"]: parameter["value"]
                for parameter in entry["parameters"]
            }
    raise AssertionError(f"equipment {name!r} is absent from the resolved model")


class TestTwoStageMultiResolution:
    DURATION_S = 6 * 3600
    HEATING_START = "2019-01-01T00:00:00"
    # Late-afternoon local start places the 6-hour cooling window across the
    # July design peak so the two-stage cooler reaches its high stage and lands
    # its low stage mid-bracket at every resolution.
    COOLING_START = "2019-07-15T16:00:00"
    # The unified two-sided StarMesh TARP interior convection and the
    # exact-T^4 interior longwave with dynamic ISO 15099 window convection
    # lowered the design loads; the stage capacities are calibrated to the
    # current physics so the high stage is still exercised across all three
    # resolutions.
    HEATING_STAGE_CAPACITIES_W = [5_500.0, 9_000.0]
    COOLING_STAGE_CAPACITIES_W = [800.0, 1_400.0]

    @pytest.mark.parametrize(
        "time_res_s", [60, 900, 3600], ids=["60s", "900s", "3600s"]
    )
    def test_two_stage_heating_uses_the_high_stage_without_premature_er(
        self, time_res_s: int
    ) -> None:
        heater = ASHPHeater(
            "Two Stage Heater",
            autosize=False,
            stage_capacities_w=self.HEATING_STAGE_CAPACITIES_W,
            stage_eirs=[0.40, 0.35],
            backup_capacity_w=10_000.0,
            speed_control_mode="two_speed_setpoint",
        )
        bp = _replace_hvac(
            _blueprint(
                duration_s=self.DURATION_S,
                time_res_s=time_res_s,
                start_time=self.HEATING_START,
                overrides={"ASHP Heater": {"er_lockout_temp_c": 100.0}},
            ),
            heating=heater,
        )
        dw = bp.build()
        dw.initialize()

        params = _resolved_parameters(dw, "Two Stage Heater")
        assert params["rated_capacity_w"] == pytest.approx(
            self.HEATING_STAGE_CAPACITIES_W[-1]
        )
        assert params["rated_eir"] == pytest.approx(0.35)

        observations: list[tuple[float, float, float, float, float, float, float]] = []
        for _ in range(self.DURATION_S // time_res_s):
            result = dw.step()
            telemetry = next(
                eq for eq in dw.equipment() if eq.name == "Two Stage Heater"
            ).telemetry()
            observations.append(
                (
                    result["hvac_heating_w"],
                    telemetry["speed_index"],
                    telemetry["speed_frac"],
                    telemetry["part_load_ratio"],
                    telemetry["part_load_factor"],
                    telemetry["runtime_fraction"],
                    telemetry["er_capacity_w"],
                )
            )
        active = [row for row in observations if row[0] > 0.0]
        assert active, f"the {time_res_s} s heating run must deliver heat"
        assert any(row[1] == 1.0 for row in active), (
            f"the {time_res_s} s heating run must use the high stage"
        )
        if time_res_s >= 300:
            mid_bracket = [
                row for row in active if row[1] == 0.0 and 0.0 < row[2] < 1.0
            ]
            assert mid_bracket, (
                f"the {time_res_s} s ideal heating run must land mid-bracket"
            )
            assert all(row[6] == 0.0 for row in mid_bracket), (
                f"the {time_res_s} s ideal heating run must not fire emergency resistance "
                "on mid-bracket steps below top-stage capacity"
            )
            assert all(
                row[3] == 1.0 and row[4] == 1.0 and row[5] == 1.0
                for row in mid_bracket
            ), f"the {time_res_s} s ideal mid-bracket steps must run full-on"
        else:
            low_stage = [
                row for row in active if row[1] == 0.0 and 0.0 < row[2] < 1.0
            ]
            assert low_stage, (
                "the 60 s fine-cycling heating run must keep its low-stage cycles"
            )

    @pytest.mark.parametrize(
        "time_res_s", [60, 900, 3600], ids=["60s", "900s", "3600s"]
    )
    def test_two_stage_cooling_blends_the_high_stage(self, time_res_s: int) -> None:
        cooler = ASHPCooler(
            "Two Stage Cooler",
            autosize=False,
            stage_capacities_w=self.COOLING_STAGE_CAPACITIES_W,
            stage_eirs=[0.40, 0.35],
            speed_control_mode="two_speed_setpoint",
        )
        bp = _replace_hvac(
            _blueprint(
                duration_s=self.DURATION_S,
                time_res_s=time_res_s,
                start_time=self.COOLING_START,
            ),
            cooling=cooler,
        )
        dw = bp.build()
        dw.initialize()

        params = _resolved_parameters(dw, "Two Stage Cooler")
        assert params["rated_capacity_w"] == pytest.approx(
            self.COOLING_STAGE_CAPACITIES_W[-1]
        )
        assert params["rated_eir"] == pytest.approx(0.35)

        observations: list[tuple[float, float, float, float, float, float]] = []
        for _ in range(self.DURATION_S // time_res_s):
            result = dw.step()
            telemetry = next(
                eq for eq in dw.equipment() if eq.name == "Two Stage Cooler"
            ).telemetry()
            observations.append(
                (
                    result["hvac_cooling_w"],
                    telemetry["speed_index"],
                    telemetry["speed_frac"],
                    telemetry["part_load_ratio"],
                    telemetry["part_load_factor"],
                    telemetry["runtime_fraction"],
                )
            )
        active = [row for row in observations if row[0] > 0.0]
        assert active, f"the {time_res_s} s cooling run must deliver cooling"
        assert any(row[1] == 1.0 for row in active), (
            f"the {time_res_s} s cooling run must use the high stage"
        )
        if time_res_s >= 300:
            mid_bracket = [
                row for row in active if row[1] == 0.0 and 0.0 < row[2] < 1.0
            ]
            assert mid_bracket, (
                f"the {time_res_s} s ideal cooling run must land mid-bracket"
            )
            assert all(
                row[3] == 1.0 and row[4] == 1.0 and row[5] == 1.0
                for row in mid_bracket
            ), f"the {time_res_s} s ideal mid-bracket cooling steps must run full-on"
        else:
            low_stage = [
                row for row in active if row[1] == 0.0 and 0.0 < row[2] < 1.0
            ]
            assert low_stage, (
                "the 60 s fine-cycling cooling run must keep its low-stage cycles"
            )


class TestElectricResistanceEir:
    """An explicit ``eir`` on the three electric resistance classes survives
    real Dwelling assembly without double-inversion, on both the fixed-capacity
    and autosized paths, and the resolved model reads the exact ratio back."""

    @pytest.mark.parametrize(
        "factory",
        [ElectricBaseboard, ElectricBoiler, ElectricFurnace],
        ids=["baseboard", "boiler", "furnace"],
    )
    def test_explicit_eir_survives_fixed_capacity_assembly(self, factory) -> None:
        bp = _blueprint()
        bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
        bp.add_equipment(
            factory("Resistive", autosize=False, capacity_w=10_000.0, eir=1.15)
        )

        resolved = _resolved_parameters(bp.build(), "Resistive")

        assert resolved["rated_eir"] == pytest.approx(1.15)
        assert resolved["efficiency"] == pytest.approx(1.0 / 1.15)

    @pytest.mark.parametrize(
        "factory",
        [ElectricBaseboard, ElectricBoiler, ElectricFurnace],
        ids=["baseboard", "boiler", "furnace"],
    )
    def test_explicit_eir_survives_autosized_assembly(self, factory) -> None:
        bp = _blueprint()
        bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
        bp.add_equipment(factory("Resistive", autosize=True, eir=1.15))

        resolved = _resolved_parameters(bp.build(), "Resistive")

        assert resolved["rated_eir"] == pytest.approx(1.15)
        assert resolved["efficiency"] == pytest.approx(1.0 / 1.15)


class TestFurnaceSpecificFanPower:
    """The keyword-only ``fan_power_w_per_m3_s`` surface on both furnaces:
    the getter round-trips it, construction fails closed on an invalid value,
    and the value reaches a real assembled dwelling's blower draw."""

    def test_specific_fan_power_round_trips_on_both_furnaces(self) -> None:
        gas = GasFurnace(
            "Gas", autosize=False, capacity_w=10_000.0, fan_power_w_per_m3_s=1_000.0
        )
        assert gas.fan_power_w_per_m3_s == 1_000.0
        electric = ElectricFurnace(
            "Electric",
            autosize=False,
            capacity_w=10_000.0,
            fan_power_w_per_m3_s=900.0,
        )
        assert electric.fan_power_w_per_m3_s == 900.0
        for furnace in (gas, electric):
            with pytest.raises(AttributeError):
                setattr(  # noqa: B010  # deliberate write to a read-only property
                    furnace, "fan_power_w_per_m3_s", 0.0
                )

    def test_absent_specific_fan_power_reads_none(self) -> None:
        assert GasFurnace("Gas", autosize=True).fan_power_w_per_m3_s is None
        assert ElectricFurnace("Electric", autosize=True).fan_power_w_per_m3_s is None

    def test_specific_fan_power_is_keyword_only(self) -> None:
        with pytest.raises(TypeError):
            GasFurnace(
                "Gas",
                True,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                1_000.0,  # pyright: ignore[reportCallIssue]  # positional is invalid
            )
        with pytest.raises(TypeError):
            ElectricFurnace(
                "Electric",
                True,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                1_000.0,  # pyright: ignore[reportCallIssue]  # positional is invalid
            )

    @pytest.mark.parametrize("value", [-1.0, float("nan"), float("inf"), float("-inf")])
    def test_invalid_specific_fan_power_is_rejected(self, value: float) -> None:
        with pytest.raises(ValueError, match="fan_power_w_per_m3_s"):
            GasFurnace(
                "Gas", autosize=False, capacity_w=10_000.0, fan_power_w_per_m3_s=value
            )
        with pytest.raises(ValueError, match="fan_power_w_per_m3_s"):
            ElectricFurnace(
                "Electric",
                autosize=False,
                capacity_w=10_000.0,
                fan_power_w_per_m3_s=value,
            )

    @pytest.mark.parametrize("value", [-1.0, float("nan"), float("inf"), float("-inf")])
    def test_invalid_absolute_fan_power_is_rejected(self, value: float) -> None:
        with pytest.raises(ValueError, match="fan_power_w"):
            GasFurnace("Gas", autosize=False, capacity_w=10_000.0, fan_power_w=value)
        with pytest.raises(ValueError, match="fan_power_w"):
            ElectricFurnace(
                "Electric", autosize=False, capacity_w=10_000.0, fan_power_w=value
            )

    def test_zero_absolute_fan_power_is_accepted(self) -> None:
        assert (
            GasFurnace("Gas", autosize=False, capacity_w=10_000.0, fan_power_w=0.0)
            .fan_power_w
            == 0.0
        )
        assert (
            ElectricFurnace(
                "Electric", autosize=False, capacity_w=10_000.0, fan_power_w=0.0
            ).fan_power_w
            == 0.0
        )

    @pytest.mark.parametrize(
        ("factory", "autosize"),
        [
            (GasFurnace, True),
            (GasFurnace, False),
            (ElectricFurnace, True),
            (ElectricFurnace, False),
        ],
        ids=["gas-autosized", "gas-fixed", "electric-autosized", "electric-fixed"],
    )
    def test_specific_fan_power_scales_the_assembled_blower_draw(
        self, factory, autosize: bool
    ) -> None:
        def first_step_electric_power(specific: float) -> float:
            if factory is GasFurnace:
                equipment = GasFurnace(
                    "Furnace",
                    autosize=autosize,
                    capacity_w=None if autosize else 10_000.0,
                    afue=0.8,
                    heating_setpoint_c=30.0,
                    fan_power_w_per_m3_s=specific,
                )
            else:
                equipment = ElectricFurnace(
                    "Furnace",
                    autosize=autosize,
                    capacity_w=None if autosize else 10_000.0,
                    heating_setpoint_c=30.0,
                    fan_power_w_per_m3_s=specific,
                )
            bp = _replace_hvac(_blueprint(duration_s=3600), heating=equipment)
            dw = bp.build()
            dw.initialize()
            return float(dw.step()["net_electric_power_w"])

        without_blower = first_step_electric_power(0.0)
        single = first_step_electric_power(1_000.0)
        double = first_step_electric_power(2_000.0)

        # The thermostat's feedback on the blower's waste heat keeps the
        # increase from being exactly linear, but the blower draw must rise
        # with the specific fan power, proving the value reached the runtime.
        assert single > without_blower, "the blower draw must rise above zero fan power"
        assert double > single, "a larger specific fan power must draw more"
        assert single - without_blower > 1.0, "the specific fan power must draw real power"
        assert double - single > 1.0


class TestSecondaryMotorPf:
    """The keyword-only ``secondary_pf`` override across the 8 applicable
    HVAC classes: the getter round-trips it, and construction fails closed on
    an inapplicable component, an out-of-range value, or an unknown key."""

    def test_fan_override_round_trips_on_fan_only_classes(self) -> None:
        for factory in (
            AirConditioner,
            RoomAC,
            ASHPHeater,
            ASHPCooler,
            MSHPCooler,
            MSHPHeater,
        ):
            unit = factory("Unit", autosize=True, secondary_pf={"fan": 0.5})
            assert unit.secondary_pf == {"fan": 0.5}

    def test_pump_override_round_trips_on_electric_boiler(self) -> None:
        boiler = ElectricBoiler("Boiler", autosize=True, secondary_pf={"pump": 0.9})
        assert boiler.secondary_pf == {"pump": 0.9}

    def test_fan_override_round_trips_on_electric_furnace(self) -> None:
        furnace = ElectricFurnace("Furnace", autosize=True, secondary_pf={"fan": 0.9})
        assert furnace.secondary_pf == {"fan": 0.9}

    def test_absent_override_reads_none(self) -> None:
        assert AirConditioner("Unit", autosize=True).secondary_pf is None

    def test_override_is_keyword_only_on_every_applicable_class(self) -> None:
        import inspect

        for name in (
            "AirConditioner",
            "RoomAC",
            "ASHPHeater",
            "ASHPCooler",
            "MSHPHeater",
            "MSHPCooler",
            "ElectricFurnace",
            "ElectricBoiler",
        ):
            parameter = inspect.signature(getattr(hares, name)).parameters["secondary_pf"]
            assert parameter.kind is inspect.Parameter.KEYWORD_ONLY, name

        with pytest.raises(TypeError):
            ElectricBoiler(
                "Boiler",
                True,
                1000.0,
                1.0,
                None,
                None,
                None,
                None,
                {"pump": 0.9},  # pyright: ignore[reportCallIssue]  # positional is invalid
            )
        with pytest.raises(TypeError):
            ElectricFurnace(
                "Furnace",
                True,
                1000.0,
                1.0,
                None,
                None,
                None,
                None,
                None,
                {"fan": 0.9},  # pyright: ignore[reportCallIssue]  # positional is invalid
            )

    @pytest.mark.parametrize(
        ("factory_name", "override"),
        [
            ("AirConditioner", {"pump": 0.9}),
            ("RoomAC", {"pump": 0.9}),
            ("ASHPCooler", {"pump": 0.9}),
            ("MSHPHeater", {"pump": 0.9}),
            ("ElectricBoiler", {"fan": 0.9}),
        ],
        ids=[
            "ac-pump",
            "room-ac-pump",
            "ashp-cooler-pump",
            "mshp-heater-pump",
            "boiler-fan",
        ],
    )
    def test_inapplicable_component_is_rejected(self, factory_name, override) -> None:
        factory: Any = getattr(hares, factory_name)
        with pytest.raises(ValueError, match="secondary_pf"):
            factory("Unit", autosize=True, secondary_pf=override)

    @pytest.mark.parametrize(
        "override",
        [
            {"fan": 0.0},
            {"fan": -0.1},
            {"fan": 1.5},
            {"fan": float("nan")},
            {"fan": float("inf")},
        ],
        ids=["zero", "negative", "above-one", "nan", "infinite"],
    )
    def test_out_of_range_value_is_rejected(self, override) -> None:
        # A finite out-of-range value is rejected by the config validator; a
        # non-finite value is rejected at the Python-to-JSON boundary. Both
        # fail closed with a clear message.
        with pytest.raises(ValueError, match="secondary_pf|non-finite"):
            AirConditioner("Unit", autosize=True, secondary_pf=override)

    def test_unknown_nested_key_is_rejected(self) -> None:
        override: Any = {"fan": 0.5, "bogus": 1}
        with pytest.raises(ValueError, match="secondary_pf"):
            AirConditioner("Unit", autosize=True, secondary_pf=override)

    def test_programmatic_autosized_rating_reaches_runtime_reactive_power(self) -> None:
        from hares import ControlSignal

        def run(secondary_pf: Any) -> tuple[float, float]:
            bp = _replace_hvac(
                _blueprint(
                    duration_s=600,
                    start_time="2019-07-15T12:00:00",
                ),
                cooling=AirConditioner(
                    "Programmatic AC",
                    autosize=True,
                    rating=SEER_RATING,
                    secondary_pf=secondary_pf,
                ),
            )
            dw = bp.build()
            dw.initialize()
            dw.apply_control(
                "Programmatic AC",
                ControlSignal.thermal_setpoint(heat_c=15.0, cool_c=18.0),
            )
            equipment = next(
                eq for eq in dw.equipment() if eq.name == "Programmatic AC"
            )
            for _ in range(10):
                dw.step()
                equipment = next(
                    eq for eq in dw.equipment() if eq.name == "Programmatic AC"
                )
                if equipment.telemetry()["compressor_kw"] > 0.0:
                    break
            assert equipment.telemetry()["compressor_kw"] > 0.0
            output = equipment.core_output
            assert output.electric_w is not None
            assert output.reactive_power_var is not None
            return output.electric_w, output.reactive_power_var

        baseline_p, baseline_q = run(None)
        overridden_p, overridden_q = run({"fan": 0.5})

        assert overridden_p == baseline_p
        assert overridden_q > baseline_q


class TestHeatPumpHeaterCopAndLockouts:
    @pytest.mark.parametrize("factory", [ASHPHeater, MSHPHeater], ids=["ashp", "mshp"])
    @pytest.mark.parametrize("autosize", [False, True], ids=["direct", "autosized"])
    def test_cop_maps_to_the_cop_rating_and_lockouts_reach_runtime(
        self, factory, autosize: bool
    ) -> None:
        unit = factory(
            "Cop HP",
            autosize=autosize,
            capacity_w=None if autosize else 10_000.0,
            cop=4.0,
            backup_capacity_w=5_000.0,
            hp_lockout_temp_c=9.0,
            er_lockout_temp_c=2.0,
        )
        rating_unit = factory(
            "Rating HP",
            autosize=autosize,
            capacity_w=None if autosize else 10_000.0,
            rating={"kind": "COP", "value": 4.0},
            backup_capacity_w=5_000.0,
        )
        bp_cop = _replace_hvac(_blueprint(duration_s=3600, time_res_s=3600), heating=unit)
        bp_rating = _replace_hvac(
            _blueprint(duration_s=3600, time_res_s=3600), heating=rating_unit
        )

        dw = bp_cop.build()
        cop_eir = _resolved_parameters(dw, "Cop HP")["rated_eir"]
        rating_eir = _resolved_parameters(bp_rating.build(), "Rating HP")["rated_eir"]
        assert cop_eir == pytest.approx(1.0 / 4.0)
        assert cop_eir == pytest.approx(rating_eir)

        dw.initialize()
        dw.step()
        locked_out = next(eq for eq in dw.equipment() if eq.name == "Cop HP").telemetry()
        assert locked_out["hp_capacity_w"] == 0.0, (
            "hp_lockout_temp_c above the winter outdoor temperature must lock out the compressor"
        )
        assert locked_out["backup_er_kw"] > 0.0, (
            "an allowed ER backup must carry the heating call below the HP lockout"
        )

        # Reversing the two lockouts lets the compressor carry the call and
        # holds the backup element off, proving both configured temperatures
        # reached the runtime controller.
        unlocked_unit = factory(
            "Unlocked HP",
            autosize=autosize,
            capacity_w=None if autosize else 10_000.0,
            cop=4.0,
            backup_capacity_w=5_000.0,
            hp_lockout_temp_c=-100.0,
            er_lockout_temp_c=-100.0,
        )
        unlocked_bp = _replace_hvac(
            _blueprint(duration_s=3600, time_res_s=3600), heating=unlocked_unit
        )
        unlocked = unlocked_bp.build()
        unlocked.initialize()
        unlocked.step()
        running = next(eq for eq in unlocked.equipment() if eq.name == "Unlocked HP").telemetry()
        assert running["hp_capacity_w"] > 0.0, (
            "a low HP lockout must allow the compressor to deliver heating"
        )
        assert running["backup_er_kw"] == 0.0, (
            "er_lockout_temp_c below the outdoor temperature must hold the backup element off"
        )
