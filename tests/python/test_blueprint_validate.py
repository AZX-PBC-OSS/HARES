"""The `DwellingBlueprint.validate()` and `.catalogue()` acceptance:
every assembly-time check runs, the resolved model reads back as a dict,
and the catalogue equals the built dwelling's, all without running a
step."""

from pathlib import Path
from typing import get_type_hints

import pytest
from conftest import (
    HARES_DEFAULTS,
    HPXML,
    ROOT,
    SCHEDULE,
    WEATHER,
    multizone_hpxml,
    multizone_manifest,
    multizone_manifest_toml,
)

from hares import (
    DwellingBlueprint,
    ElectricResistanceWH,
    EndUse,
    GasWaterHeater,
    GridServiceConfig,
    GSHPCooler,
    GSHPHeater,
    HeatPumpWH,
    NaturalVentilationConfig,
    SimulationConfig,
)
from hares._hares import HaresEquipmentError
from hares._hares_types import (
    PhysicsProfileName,
    ResolvedElectricalServiceDict,
    ResolvedPhysicsDict,
)


def _blueprint(
    duration_s=48 * 3600,
    time_res=3600,
    overrides=None,
    start_time="2023-01-01T00:00:00",
):
    return DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            duration=duration_s, time_res=time_res, start_time=start_time
        ),
        overrides=overrides,
    )


def test_blueprint_catalogue_in_python():
    """The blueprint's catalogue equals the built dwelling's."""
    blueprint = _blueprint()
    from_blueprint = blueprint.catalogue()
    dwelling = _blueprint().build()
    from_dwelling = dwelling.catalogue()
    assert from_blueprint == from_dwelling
    assert len(from_blueprint) > 0


def test_validate_returns_the_resolved_model_dict():
    """`validate()` reads the resolved model back as a dict: the site with
    its per-field sources, the clock, and every boundary's layers."""
    model = _blueprint().validate()
    assert set(model["site"]) >= {
        "latitude_deg",
        "longitude_deg",
        "elevation_m",
        "utc_offset_h",
    }
    for key in ("latitude_deg", "longitude_deg", "elevation_m", "utc_offset_h"):
        assert isinstance(model["site"][f"{key}_source"], str)

    clock = model["clock"]
    assert clock["steps"] == 48
    assert clock["time_res_s"] == 3600
    assert clock["utc_offset_s"] == -25200
    assert clock["start"] == "2023-01-01T00:00:00"

    boundaries = model["boundaries"]
    assert len(boundaries) > 0
    for boundary in boundaries:
        assert set(boundary) >= {
            "id",
            "kind",
            "area_m2",
            "r_effective_m2k_w",
            "films_m2k_w",
            "c_j_k",
            "layers",
        }
        for layer in boundary["layers"]:
            assert set(layer) == {"r_m2k_w", "c_j_m2k"}


def test_validate_reports_the_effective_physics_for_both_profiles():
    """`validate()` carries the built physics read-back under `"physics"`
    for both profiles, matches the built dwelling's read-back, and keeps no
    duplicate top-level `"physics_profile"` key."""
    expected_keys = set(get_type_hints(ResolvedPhysicsDict))
    expected: dict[PhysicsProfileName, dict[str, str]] = {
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
    for profile, physics in expected.items():
        blueprint = DwellingBlueprint.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=1,
            config=SimulationConfig(
                start_time="2023-01-01T00:00:00",
                duration=300,
                time_res=60,
                physics_profile=profile,
            ),
        )
        model = blueprint.validate()
        assert "physics_profile" not in model
        assert set(model["physics"]) == expected_keys
        assert model["physics"] == physics
        assert blueprint.build().resolved_model()["physics"] == physics


def test_validate_exposes_lut_provenance_with_pascal_case_kind():
    """`validate()` exposes each LUT-backed boundary's provenance under
    `"lut"` and keeps the PascalCase `kind` spelling the blueprint read-back
    already carried. The provenance dict is the same one
    `Dwelling.resolved_model()` returns for the same boundary, since both
    surfaces serialize it through one helper."""
    blueprint = _blueprint()
    model = blueprint.validate()
    kinds = {b["kind"] for b in model["boundaries"]}
    assert "Wall" in kinds and "Window" in kinds, (
        "the blueprint read-back keeps the PascalCase kind spelling"
    )
    wall = next(b for b in model["boundaries"] if b["id"] == "Wall1")
    lut = wall["lut"]
    assert lut is not None
    assert set(lut) == {"row", "selection", "filter_outcomes"}
    windows = [b for b in model["boundaries"] if b["kind"] == "Window"]
    assert windows and all(b["lut"] is None for b in windows)
    dwelling_lut = next(
        b["lut"]
        for b in blueprint.build().resolved_model()["boundaries"]
        if b["id"] == "Wall1"
    )
    assert lut == dwelling_lut, (
        "both surfaces serialize the one LUT provenance shape"
    )


def test_validate_accepts_the_iso_foundation_wall_under_strict_envelope_lut():
    """`strict_envelope_lut=True` validates the base fixture: its ground-coupled
    foundation wall bypasses the construction table, so no relaxed filter miss
    remains to reject."""
    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            duration=300,
            time_res=60,
            start_time="2019-01-01T00:00:00",
            strict_envelope_lut=True,
        ),
    )
    validated = blueprint.validate()
    foundation = next(
        b for b in validated["boundaries"] if b["id"] == "FoundationWall1"
    )
    assert foundation["lut"] is None, (
        "the ISO foundation wall bypasses the construction table"
    )


def test_validate_readback_names_each_equipments_end_use():
    """The read-back's equipment entries are the built dwelling's own: the
    name, the id, the end use's contract string (the ``EndUse`` key, e.g.
    ``water_heating``) and the typed parameters, entry for entry. The
    ``end_use`` is the string the dwelling's read-back carries, never the
    type's Rust Debug rendering."""
    reference = {
        e["name"]: e for e in _blueprint().build().resolved_model()["equipment"]
    }
    entries = {e["name"]: e for e in _blueprint().validate()["equipment"]}
    assert entries, "the read-back must carry the assembled equipment"
    assert set(entries) == set(reference)
    for name, entry in entries.items():
        assert entry["end_use"] == reference[name]["end_use"], (
            f"the blueprint read-back's end_use for '{name}' must be the "
            f"dwelling read-back's contract string, got '{entry['end_use']}'"
        )
        assert entry["id"] == reference[name]["id"]
        assert entry["parameters"] == reference[name]["parameters"]


def test_validate_readback_carries_the_active_setpoint_sources():
    """The resolved model's dict carries each side's active setpoint source
    (`SetpointSource`, the setpoint-source rule): the fixture home's schedule
    carries no setpoint column, so both sides resolve from the HPXML thermostat
    elements."""
    model = _blueprint().validate()
    heating = model["setpoints"]["heating"]
    cooling = model["setpoints"]["cooling"]
    assert heating["source"] == "hpxml" and cooling["source"] == "hpxml"
    assert len(heating["weekday_c"]) == 24 and len(heating["weekend_c"]) == 24


def test_blueprint_set_natural_ventilation_reaches_the_built_dwelling():
    """`set_natural_ventilation` mutates the builder's settings before freeze,
    so the built dwelling resolves the policy and reports it in the read-back."""
    blueprint = _blueprint()
    blueprint.set_natural_ventilation(
        NaturalVentilationConfig(mode="forced_open", open_fraction=1.0, close_on_hvac=False)
    )
    dwelling = blueprint.build()
    nv = dwelling.resolved_model()["natural_ventilation"]
    assert nv is not None
    assert nv["mode"] == "forced_open"
    assert nv["open_fraction"] == 1.0
    assert nv["close_on_hvac"] is False


def test_blueprint_set_natural_ventilation_none_clears_the_override():
    """Clearing the policy removes the override, so the built dwelling falls
    back to the assembled default comfort policy."""
    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            duration=300, time_res=60, start_time="2023-01-01T00:00:00"
        ),
        natural_ventilation=NaturalVentilationConfig(mode="forced_open"),
    )
    blueprint.set_natural_ventilation(None)
    nv = blueprint.build().resolved_model()["natural_ventilation"]
    assert nv is not None
    assert nv["mode"] == "automatic_comfort"


def test_validate_rejects_an_infeasible_override():
    """An infeasible override fails `validate()` naming the cause, the
    same message the build fails with."""
    infeasible = {"Gas Furnace": {"afue": 1.33}}
    with pytest.raises(HaresEquipmentError, match="afue"):
        _blueprint(overrides=infeasible).validate()
    with pytest.raises(HaresEquipmentError, match="afue"):
        _blueprint(overrides=infeasible).build()


def test_validate_surfaces_uncovered_explicit_schedule_warning(tmp_path: Path) -> None:
    """An uncovered explicitly timestamped schedule surfaces its `schedule`
    coverage warning directly on `validate()["warnings"]` as a caller-readable
    value with no tracing subscriber installed."""
    lines = Path(SCHEDULE).read_text().splitlines()
    short_schedule = tmp_path / "short_timestamped_schedule.csv"
    short_schedule.write_text(
        f"timestamp,{lines[0]}\n"
        f"2023-07-01T00:00:00-07:00,{lines[1]}\n"
        f"2023-07-01T01:00:00-07:00,{lines[2]}\n"
    )
    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        str(short_schedule),
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            duration=48 * 3600,
            time_res=3600,
            start_time="2023-07-01T00:00:00",
            warmup=None,
        ),
    )

    model = blueprint.validate()

    assert "warnings" in model, (
        "validate() must surface assembly warnings under 'warnings', "
        f"got keys {sorted(model)}"
    )
    warnings = model["warnings"]
    assert isinstance(warnings, list)
    assert all(isinstance(entry, str) for entry in warnings)
    coverage = [
        entry
        for entry in warnings
        if entry.startswith("schedule:") and "the schedule covers" in entry
    ]
    assert len(coverage) == 1, (
        f"expected exactly one schedule coverage warning on validate(), got {warnings!r}"
    )
    assert blueprint.validate()["warnings"] == warnings, (
        "validating the same blueprint again must return the same warning values"
    )


def test_validate_reports_hpxml_panel_and_explicit_service_precedence():
    """An explicit grid service wins wholesale over the HPXML panel: the
    validated service keeps the HPXML ampacity when no service is declared,
    and switches to the declared preset with no field merged from HPXML."""
    resstock = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "resstock" / "2025.1"
    config = SimulationConfig(
        start_time="2019-01-01T00:00:00", duration=300, time_res=60
    )
    hpxml_panel = DwellingBlueprint.from_hpxml(
        str(resstock / "bldg0176227" / "home.xml"),
        str(resstock / "bldg0176227" / "in.schedules.csv"),
        str(resstock / "weather" / "G0600770_2018.csv"),
        config=config,
        bldg_id=176227,
    ).validate()["electrical_service"]
    expected_keys = set(get_type_hints(ResolvedElectricalServiceDict))
    assert set(hpxml_panel) == expected_keys
    assert hpxml_panel["main_breaker_a"] == 200
    assert hpxml_panel["busbar_rating_a"] is None

    explicit = DwellingBlueprint.from_hpxml(
        str(resstock / "bldg0176227" / "home.xml"),
        str(resstock / "bldg0176227" / "in.schedules.csv"),
        str(resstock / "weather" / "G0600770_2018.csv"),
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=300,
            time_res=60,
            grid=GridServiceConfig(service="iec_single_phase_230v"),
        ),
        bldg_id=176227,
    ).validate()["electrical_service"]
    assert set(explicit) == expected_keys
    assert explicit == {
        "phase": "single_phase",
        "line_to_neutral_v": 230.0,
        "line_to_line_v": None,
        "standard": "iec",
        "busbar_rule": "service_rated",
        "main_breaker_a": None,
        "busbar_rating_a": None,
    }


def test_validate_matches_resolved_model_on_der_metadata_and_full_readback():
    """A blueprint carrying configured DERs validates to the same read-back
    the built dwelling reports, including every equipment's live DER
    metadata, so the blueprint preflight sees the assemblies' DER surface."""
    blueprint = DwellingBlueprint.from_hpxml(
        str(ROOT / "tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml"),
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            start_time="2019-07-15T12:00:00", duration=300, time_res=60
        ),
        overrides={
            "PV": {
                "inverter_capacity_va": 7000.0,
                "der_1547": {
                    "category": "III",
                    "volt_var": {"open_loop_response_time_s": 0.0},
                },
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

    validated = blueprint.validate()
    built = blueprint.build().resolved_model()
    assert validated == built, (
        "validate() and resolved_model() serialize the same resolved model"
    )

    entries = {entry["name"]: entry for entry in validated["equipment"]}
    for name in ("PV #1", "PV #2", "Battery"):
        assert entries[name]["inverter_capacity_va"] == 7000.0, name
        der = entries[name]["der_1547"]
        assert der is not None, name
        assert der["grid_code"] == "ieee_1547_cat_iii", name
        assert der["volt_var"] is not None, name
    assert entries["Battery"]["der_1547"]["technology"] == "energy_storage"
    assert entries["Battery"]["der_1547"]["volt_watt"] is not None
    assert entries["Gas Furnace"]["inverter_capacity_va"] is None
    assert entries["Gas Furnace"]["der_1547"] is None


def test_validate_exposes_connected_device_controller_metadata():
    """`validate()` exposes each HVAC unit's `<ConnectedDevice>` controller
    metadata as a `ResolvedHvacControllerDict`, matching the built dwelling's
    live accessor and `resolved_model()` entry, and `None` on non-HVAC."""
    connected = Path(HPXML).with_name("base-hvac-connected-device.xml")
    blueprint = DwellingBlueprint.from_hpxml(
        str(connected),
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60
        ),
    )
    expected = {
        "smart_thermostat": True,
        "line_voltage_controller": None,
        "deadband_precision_c": 1.0,
        "remote_dr_addressable": True,
    }
    validated = blueprint.validate()
    entries = {entry["name"]: entry for entry in validated["equipment"]}
    for name in ("Gas Furnace", "Air Conditioner"):
        assert entries[name]["hvac_controller"] == expected, name
    assert any(
        entry["hvac_controller"] is None
        for name, entry in entries.items()
        if name not in ("Gas Furnace", "Air Conditioner")
    ), "non-HVAC equipment exposes no controller"

    dwelling = blueprint.build()
    for name, entry in entries.items():
        assert entry["hvac_controller"] == dwelling.hvac_controller(name), name
        model_entry = next(
            candidate
            for candidate in dwelling.resolved_model()["equipment"]
            if candidate["name"] == name
        )
        assert model_entry["hvac_controller"] == entry["hvac_controller"], name


def _resolved_parameters(model: dict, name: str) -> dict[str, float]:
    entry = next(entry for entry in model["equipment"] if entry["name"] == name)
    return {parameter["name"]: parameter["value"] for parameter in entry["parameters"]}


@pytest.mark.parametrize(
    ("factory", "extra"),
    [
        (
            GasWaterHeater,
            {"uniform_energy_factor": 0.65, "heating_capacity_w": 40_000.0},
        ),
        (
            ElectricResistanceWH,
            {"uniform_energy_factor": 0.95, "heating_capacity_w": 4_500.0},
        ),
        (HeatPumpWH, {"cop": 3.5, "backup_capacity_w": 4_500.0}),
    ],
    ids=["gas", "electric", "heat-pump"],
)
@pytest.mark.parametrize("autosize", [False, True], ids=["direct", "autosized"])
def test_water_heater_ua_and_jacket_reach_resolved_parameters(
    factory, extra, autosize: bool
) -> None:
    blueprint = _blueprint(duration_s=3600, time_res=3600)
    blueprint.remove_equipment_by_end_use([EndUse.WATER_HEATING])
    blueprint.add_equipment(
        factory(
            "WH",
            autosize=autosize,
            tank_volume_m3=0.19,
            avg_water_draw_l_per_day=200.0,
            zone_id=1,
            ua_w_per_k=2.5,
            jacket_r_value_m2_k_w=1.5,
            **extra,
        )
    )

    parameters = _resolved_parameters(blueprint.validate(), "WH")
    assert parameters["ua_w_per_k"] == pytest.approx(2.5)
    assert parameters["jacket_r_value_m2_k_w"] == pytest.approx(1.5)
    assert 0.0 < parameters["ua_w_k"] < 2.5


@pytest.mark.parametrize("autosize", [False, True], ids=["direct", "autosized"])
@pytest.mark.parametrize(
    ("start_time", "active_unit"),
    [
        ("2023-01-01T00:00:00", "GH"),
        ("2023-07-15T12:00:00", "GC"),
    ],
    ids=["heating", "cooling"],
)
def test_gshp_wrappers_validate_build_and_step(
    autosize: bool, start_time: str, active_unit: str
) -> None:
    blueprint = _blueprint(duration_s=6 * 3600, time_res=3600, start_time=start_time)
    blueprint.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING])
    blueprint.add_equipment(
        GSHPHeater(
            "GH",
            autosize=autosize,
            capacity_w=None if autosize else 12_000.0,
            cop=3.6,
            zone_id=1,
        )
    )
    blueprint.add_equipment(
        GSHPCooler(
            "GC",
            autosize=autosize,
            capacity_w=None if autosize else 10_000.0,
            eer=20.0,
            zone_id=1,
        )
    )

    model = blueprint.validate()
    heater = _resolved_parameters(model, "GH")
    cooler = _resolved_parameters(model, "GC")
    assert heater["rated_capacity_w"] > 0.0
    assert heater["rated_eir"] == pytest.approx(1.0 / 3.6)
    assert cooler["rated_capacity_w"] > 0.0
    assert cooler["rated_eir"] == pytest.approx(3.412_141_633 / 20.0)

    dwelling = blueprint.build()
    dwelling.initialize()
    descriptors = {d.name: d for d in dwelling.equipment_descriptors()}
    assert descriptors["GH"].equipment_type == "GSHP Heater"
    assert descriptors["GC"].equipment_type == "GSHP Cooler"
    active_samples = []
    for _ in dwelling.timesteps():
        result = dwelling.step()
        assert abs(result["net_electric_power_w"]) < 1e9
        unit = next(eq for eq in dwelling.equipment() if eq.name == active_unit)
        telemetry = unit.telemetry()
        power = (
            telemetry["hp_capacity_w"]
            if active_unit == "GH"
            else telemetry["compressor_kw"]
        )
        if power > 0.0:
            active_samples.append(telemetry)
    assert active_samples, f"{active_unit} never ran its compressor"
    if active_unit == "GC":
        assert active_samples[0]["pump_power_kw"] > 0.0


def test_multizone_fixture_manifest_geometry_matches_canonical_ceiling_height() -> None:
    """The Python multi-zone fixture zones obey the canonical cz2a geometry."""
    zones = multizone_manifest().get("zones")
    assert zones, "the fixture manifest declares zones"
    for zone in zones:
        area = zone.get("floor_area_m2")
        volume = zone.get("volume_m3")
        assert area is not None and volume is not None, (
            f"{zone['key']}: the fixture zone declares floor area and volume"
        )
        expected = area * 2.4384
        assert abs(volume - expected) <= 1e-3 * max(expected, volume), (
            f"{zone['key']}: volume {volume} must match area {area} * 2.4384 = {expected}"
        )


def test_blueprint_from_hpxml_zone_manifest_builds_the_same_multi_zone_home() -> None:
    """``DwellingBlueprint.from_hpxml`` accepts an inline or mapping manifest
    and its built dwelling exposes the same zone read-back and step keys."""
    blueprint = DwellingBlueprint.from_hpxml(
        multizone_hpxml(),
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=600,
            time_res=600,
            warmup=None,
        ),
        defaults=str(HARES_DEFAULTS),
        bldg_id=7,
        zone_manifest=multizone_manifest_toml(),
    )
    model = blueprint.validate()
    manifest = multizone_manifest()
    manifest_zones = manifest.get("zones")
    assert manifest_zones is not None
    living_volume = manifest_zones[0].get("volume_m3")
    sunroom_volume = manifest_zones[1].get("volume_m3")
    assert living_volume is not None and sunroom_volume is not None
    assert [(zone["id"], zone["name"], zone["volume_m3"]) for zone in model["zones"]] == [
        (1, "Indoor", living_volume),
        (2, "Zone2", sunroom_volume),
        (3, "Zone3", 127.425816075048),
    ]

    dwelling = blueprint.build()
    assert [zone["display_name"] for zone in dwelling.zones] == [
        "Living",
        "Sunroom",
        "attic",
    ]
    assert dwelling.zones[0]["key"] == "living"
    dwelling.initialize()
    step = dwelling.step()
    assert [key for key in step if key.startswith("Temperature - ")] == [
        "Temperature - Living (C)",
        "Temperature - Sunroom (C)",
        "Temperature - attic (C)",
    ]

    blueprint_mapping = DwellingBlueprint.from_hpxml(
        multizone_hpxml(),
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=600,
            time_res=600,
            warmup=None,
        ),
        defaults=str(HARES_DEFAULTS),
        bldg_id=7,
        zone_manifest=multizone_manifest(),
    )
    assert blueprint_mapping.validate() == model
