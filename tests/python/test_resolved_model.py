"""The resolved-parameter read-back's Python surface: the parameters the
physics actually uses, readable from the built dwelling as a dict of SI
floats and strings, before any step runs."""

import csv
import io
import math
import shutil
from collections import defaultdict
from pathlib import Path
from typing import get_type_hints

import pytest
from conftest import (
    HARES_DEFAULTS,
    HPXML,
    MULTI_HEAD_HPXML,
    ROOT,
    SCHEDULE,
    WEATHER,
    make_dwelling,
    multi_head_manifest,
    multizone_hpxml,
    multizone_manifest,
)

from hares import Dwelling, DwellingBlueprint, NaturalVentilationConfig, SimulationConfig
from hares._hares import HaresConfigError
from hares._hares_types import (
    PhysicsProfileName,
    ResolvedDer1547Dict,
    ResolvedElectricalServiceDict,
    ResolvedEquipmentDict,
    ResolvedHvacControllerDict,
    ResolvedOverhangDict,
    ResolvedParameterDict,
    ResolvedPhysicsDict,
    ResolvedZoneDict,
    TelemetryZoneDict,
    VoltVarCurveDict,
    VoltWattCurveDict,
)


def _csv_row_prefix(boundary_name: str, boundary_type: str) -> str:
    """The two leading CSV fields of a row for that key, quoted as the csv
    module quotes them (a boundary type containing a comma is quoted)."""
    buffer = io.StringIO()
    csv.writer(buffer).writerow([boundary_name, boundary_type])
    return buffer.getvalue().rstrip("\r\n")


def read_back() -> dict:
    dwelling = make_dwelling(duration_s=300, time_res_s=60)
    return dwelling.resolved_model()


def names(model: dict) -> dict[str, dict]:
    return {eq["name"]: eq for eq in model["equipment"]}


def _build_dwelling(hpxml: str, defaults: str) -> Dwelling:
    return Dwelling.from_hpxml(
        hpxml,
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60
        ),
        defaults=defaults,
    )


def _wall1_with_assembly_r(replacement: str) -> str:
    """The base HPXML with only Wall1's assembly-R element replaced."""
    wall_id = "<SystemIdentifier id='Wall1'/>"
    before, wall = Path(HPXML).read_text().split(wall_id, 1)
    return before + wall_id + wall.replace(
        "<AssemblyEffectiveRValue>23.0</AssemblyEffectiveRValue>", replacement, 1
    )


def _defaults_with_added_lut_rows(
    tmp_path: Path, boundary_rows: str, material_rows: str = ""
) -> Path:
    """A real defaults directory with coherent construction-table rows appended."""
    defaults = tmp_path / "defaults"
    shutil.copytree(HARES_DEFAULTS, defaults)
    with (defaults / "envelope/Envelope Boundary Types.csv").open("a") as table:
        table.write(boundary_rows)
    if material_rows:
        with (defaults / "envelope/Envelope Materials.csv").open("a") as materials:
            materials.write(material_rows)
    return defaults


def test_resolved_model_reads_back_the_input_values():
    model = read_back()
    furnace = names(model)["Gas Furnace"]
    parameters = {p["name"]: p for p in furnace["parameters"]}
    assert parameters["afue"]["value"] == pytest.approx(0.92)
    assert parameters["afue"]["unit"] == "fraction"
    # The declared HeatingCapacity is a Btu/h input; the read-back is the
    # SI watts the physics uses (36000 Btu/h = 10550.55852 W).
    assert parameters["rated_capacity_w"]["value"] == pytest.approx(10_550.55852, rel=1e-9)
    assert parameters["rated_capacity_w"]["unit"] == "W"
    # The declared HPXML setpoints read back as the input's source.
    assert furnace["heating_setpoint"] is not None
    assert "HPXML" in furnace["heating_setpoint"]


def test_resolved_model_reports_each_windows_geometric_overhang():
    """The resolved window read-back carries each window's effective geometric
    overhang as a ``ResolvedOverhangDict`` on a shaded window and ``None`` on a
    window with no ``<Overhangs>``."""
    cz4a = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
    shaded = Dwelling.from_hpxml(
        str(cz4a / "building.xml"),
        str(cz4a / "schedule.csv"),
        WEATHER,
        config=SimulationConfig(
            start_time="2023-01-15T10:00:00", duration=300, time_res=60
        ),
        defaults=str(HARES_DEFAULTS),
    )
    model = shaded.resolved_model()
    assert model["windows"], "the fixture declares windows"
    overhangs = [w["overhang"] for w in model["windows"] if w["overhang"] is not None]
    assert len(overhangs) == 6, "the fixture declares six overhung windows"
    expected_keys = set(get_type_hints(ResolvedOverhangDict))
    for overhang in overhangs:
        assert set(overhang) == expected_keys
        assert all(isinstance(value, float) for value in overhang.values())
        assert overhang["depth_m"] > 0.0
        assert overhang["top_offset_m"] >= 0.0
        assert overhang["height_m"] > 0.0
        assert 0.0 < overhang["sky_dome_factor"] <= 1.0
        h_bot = overhang["top_offset_m"] + overhang["height_m"]
        expected_sky_dome = (overhang["top_offset_m"] + h_bot) / (
            math.hypot(overhang["depth_m"], overhang["top_offset_m"])
            + math.hypot(overhang["depth_m"], h_bot)
        )
        assert overhang["sky_dome_factor"] == pytest.approx(
            expected_sky_dome, rel=1e-12
        )

    unshaded = read_back()
    assert unshaded["windows"], "the base fixture declares windows"
    assert all(w["overhang"] is None for w in unshaded["windows"])


def test_resolved_model_reports_the_multizone_doorway():
    dwelling = Dwelling.from_hpxml(
        multizone_hpxml(),
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        zone_manifest=multizone_manifest(),
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60, warmup=None
        ),
    )
    model = dwelling.resolved_model()
    assert model["doorways"] == [
        {
            "connection_id": "living-sunroom-door",
            "zone_a": 1,
            "zone_b": 2,
            "sizing_open_fraction": 0.0,
        }
    ]


def test_resolved_model_is_a_dict_of_si_floats_and_strings():
    model = read_back()
    assert model["equipment"], "the read-back carries the resolved equipment"
    for eq in model["equipment"]:
        assert isinstance(eq["name"], str)
        assert isinstance(eq["end_use"], str)
        for parameter in eq["parameters"]:
            assert isinstance(parameter["name"], str)
            assert isinstance(parameter["value"], float)
            assert isinstance(parameter["unit"], str)
    for boundary in model["boundaries"]:
        assert isinstance(boundary["id"], str)
        assert isinstance(boundary["kind"], str)
        assert isinstance(boundary["same_zone"], bool)
        for key in ("area_m2", "r_effective_m2k_w", "films_m2k_w", "c_j_k"):
            assert isinstance(boundary[key], float)
        for layer in boundary["layers"]:
            assert isinstance(layer["r_m2k_w"], float)
            assert isinstance(layer["c_j_m2k"], float)
    for window in model["windows"]:
        for key in ("area_m2", "u_w_m2k", "shgc"):
            assert isinstance(window[key], float)
    assert model["doorways"] == [], "the legacy single-zone home declares no doorways"
    infiltration = model["infiltration"]
    for key in ("ach50", "ela_m2", "constant_ach"):
        assert infiltration[key] is None or isinstance(infiltration[key], float)
    site = model["site"]
    for key in ("latitude_deg", "longitude_deg", "elevation_m", "utc_offset_h"):
        assert isinstance(site[key], float)


def test_resolved_model_reports_the_built_physics_for_both_profiles():
    """The nested ``physics`` read-back names the effective profile and
    interior-exchange models the built solver runs, for both the exact
    default and the explicit fast profile, with no duplicate top-level
    ``physics_profile`` key."""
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
        dwelling = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=300,
                time_res=60,
                physics_profile=profile,
            ),
            defaults=str(HARES_DEFAULTS),
        )
        model = dwelling.resolved_model()
        assert "physics_profile" not in model, (
            "the profile is read only through the nested physics dict"
        )
        assert set(model["physics"]) == expected_keys
        assert model["physics"] == physics


def test_resolved_model_zero_eligible_window_category_reports_static_film():
    """A dwelling with no exterior windows has no eligible dynamic-window
    category, so both profiles truthfully report the effective static
    U-factor film."""
    for profile in ("accurate", "fast"):
        dwelling = Dwelling.from_hpxml(
            str(MULTI_HEAD_HPXML),
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            zone_manifest=multi_head_manifest(),
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=300,
                time_res=60,
                physics_profile=profile,
            ),
        )
        physics = dwelling.resolved_model()["physics"]
        assert physics["profile"] == profile
        assert physics["window_interior_convection"] == "static_u_factor_film"
        assert physics["interior_convection"] == (
            "tarp_per_step" if profile == "accurate" else "ashrae_simple_frozen"
        )
        assert physics["interior_longwave"] == (
            "star_mesh_exact_t4" if profile == "accurate" else "star_mesh_linearized_293k"
        )


def test_resolved_model_weather_file_site_provenance(tmp_path: Path) -> None:
    """Undeclared HPXML site coordinates report the weather header source."""
    hpxml = tmp_path / "weather-site.xml"
    original = Path(HPXML).read_text()
    stripped = original.replace("      <Latitude>40.01</Latitude>\n", "").replace(
        "      <Longitude>-105.27</Longitude>\n", ""
    )
    assert stripped != original
    hpxml.write_text(stripped)
    dwelling = Dwelling.from_hpxml(
        str(hpxml),
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2023-01-01T00:00:00", duration=300, time_res=60
        ),
        defaults=str(HARES_DEFAULTS),
    )
    site = dwelling.resolved_model()["site"]
    assert site["latitude_deg"] == pytest.approx(39.83)
    assert site["longitude_deg"] == pytest.approx(-104.65)
    assert site["elevation_m"] == pytest.approx(1650.0)
    assert site["utc_offset_h"] == pytest.approx(-7.0)
    assert site["latitude_deg_source"] == "weather file"
    assert site["longitude_deg_source"] == "weather file"
    assert site["elevation_m_source"] == "weather file"
    assert site["utc_offset_h_source"] == "weather file"


def test_resolved_model_boundaries_layers_sum_to_the_effective_resistance():
    model = read_back()
    checked = 0
    for boundary in model["boundaries"]:
        if boundary["kind"] in ("Window", "Skylight"):
            continue
        layers = sum(layer["r_m2k_w"] for layer in boundary["layers"])
        # The read-back reports the effective resistance uniformly as the
        # layer series plus the films, including the Kiva-coupled slab and
        # below-grade foundation wall's real construction stacks.
        expected = layers + boundary["films_m2k_w"]
        relative = abs(expected - boundary["r_effective_m2k_w"]) / boundary["r_effective_m2k_w"]
        assert relative <= 1e-12, (
            f"boundary {boundary['id']!r}: the read-back's layer series plus films "
            f"must equal the effective resistance to 1e-12 relative, got {relative}"
        )
        checked += 1
    assert checked > 0, "the base dwelling's opaque boundaries must be checked"


def test_resolved_model_reads_identical_twice():
    dwelling = make_dwelling(duration_s=300, time_res_s=60)
    first = dwelling.resolved_model()
    second = dwelling.resolved_model()
    assert first == second, "the read-back's dict builds identically on every read"


def test_resolved_model_carries_the_assembly_warnings(tmp_path: Path) -> None:
    """The read-back's ``warnings`` are the assembly's construction-time
    warnings as ``"{source}: {message}"`` strings: the same list
    ``DwellingBlueprint.validate()`` returns, equal across repeated reads,
    and a non-destructive snapshot of what ``take_warnings()`` drains."""
    hpxml = tmp_path / "window_above_the_guideline.xml"
    # 1.4 Btu/(h*ft2*F) is above the EnergyPlus flat-glazing guideline and
    # below the ceiling, so the build succeeds and records the window
    # warning.
    hpxml.write_text(
        Path(HPXML)
        .read_text()
        .replace("<UFactor>0.33</UFactor>", "<UFactor>1.4</UFactor>", 1)
    )
    blueprint = DwellingBlueprint.from_hpxml(
        str(hpxml),
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            start_time="2023-01-01T00:00:00",
            duration=3600,
            time_res=3600,
            warmup=None,
        ),
    )
    validated = blueprint.validate()["warnings"]

    dwelling = blueprint.build()
    model = dwelling.resolved_model()

    assert isinstance(model["warnings"], list)
    assert all(isinstance(entry, str) for entry in model["warnings"])
    assert any("WindowUFactor" in entry for entry in model["warnings"]), (
        "the guideline-band window must warn, so the comparison is not vacuous"
    )
    assert model["warnings"] == validated, (
        "the built dwelling's read-back and DwellingBlueprint.validate() "
        "must carry the same assembly warnings"
    )
    assert dwelling.resolved_model()["warnings"] == model["warnings"], (
        "the read-back's warnings build identically on every read"
    )
    assert dwelling.take_warnings() == model["warnings"], (
        "the read-back is a snapshot, not a drain: the dwelling's own "
        "take_warnings() still returns every assembly warning"
    )


def test_resolved_model_carries_the_run_clock():
    """The dwelling's read-back carries the run's clock: the first step's
    local wall clock, the site offset, the step and the simulated step
    count of the configured horizon - the number a caller checks a
    report's row count against (`validate()` carries the same read-back;
    the built dwelling's must carry it too)."""
    model = read_back()
    clock = model["clock"]
    assert clock["steps"] == 5
    assert clock["time_res_s"] == 60
    assert clock["start"] == "2019-01-01T00:00:00"
    assert clock["utc_offset_s"] == -25200


def test_resolved_model_exposes_lut_provenance():
    """A LUT-backed opaque boundary carries its selected construction row's
    provenance under ``"lut"``: the row identity, the selection label, and
    each supplied filter's outcome, in the documented dict shape."""
    model = read_back()
    wall = next(b for b in model["boundaries"] if b["id"] == "Wall1")
    lut = wall["lut"]
    assert lut is not None, "the declared-R exterior wall takes the LUT path"
    assert set(lut) == {"row", "selection", "filter_outcomes"}
    assert set(lut["row"]) == {
        "csv_line",
        "boundary_name",
        "boundary_type",
        "assembly_r_value_m2_k_w",
    }
    assert isinstance(lut["row"]["csv_line"], int)
    assert isinstance(lut["row"]["boundary_name"], str)
    assert isinstance(lut["row"]["boundary_type"], str)
    assert isinstance(lut["row"]["assembly_r_value_m2_k_w"], float)
    assert lut["selection"] in {
        "exact_single_row",
        "overlay_last_row",
        "nearest_r",
        "ambiguous_last_row",
        "ambiguous_r_tie",
        "high_r_minimal_fallback",
    }
    assert lut["filter_outcomes"], "the wall's supplied filters are recorded"
    for outcome in lut["filter_outcomes"]:
        assert set(outcome) == {"column", "status", "value"}
        assert outcome["column"] in {
            "construction_type",
            "finish_type",
            "insulation_details",
        }
        assert outcome["status"] in {"matched", "column_unused", "no_match"}
        assert isinstance(outcome["value"], str)

    assert lut["selection"] == "nearest_r"
    interior = next(b for b in model["boundaries"] if b["id"] == "interior_wall")
    assert interior["lut"]["selection"] == "exact_single_row"


def test_resolved_model_ground_foundation_wall_bypasses_the_lut():
    """A ground-coupled foundation wall resolves through the Kiva 2D ground
    model rather than the construction table: it carries no LUT provenance,
    names ``Kiva 2D foundation wall`` as its resistance source, and keeps its
    real construction layers. Its above-grade sibling is emitted as a separate
    outdoor boundary."""
    model = read_back()
    foundation = next(b for b in model["boundaries"] if b["id"] == "FoundationWall1")
    assert foundation["lut"] is None, "the Kiva wall takes no LUT row"
    assert foundation["r_source"] == "Kiva 2D foundation wall"
    assert foundation["layers"] != []
    assert foundation["r_effective_m2k_w"] > 0.0
    sibling = next(
        b for b in model["boundaries"] if b["id"] == "FoundationWall1__above_grade"
    )
    assert sibling["lut"] is None
    assert sibling["r_source"] != "Kiva 2D foundation wall"


def test_resolved_model_lut_is_none_for_non_lut_boundaries():
    """Boundaries that take no LUT row carry ``"lut": None``: fenestration
    and the Kiva-coupled slab. At least one opaque boundary carries provenance,
    so the ``None`` assertions are not vacuous."""
    model = read_back()
    windows = [b for b in model["boundaries"] if b["kind"] == "Window"]
    slabs = [b for b in model["boundaries"] if b["kind"] == "Slab"]
    assert windows, "the fixture has windows"
    assert slabs, "the fixture has a slab"
    assert all(b["lut"] is None for b in windows + slabs)
    assert any(b["lut"] is not None for b in model["boundaries"])


def test_resolved_model_slab_reports_the_kiva_r_source():
    """A slab's read-back names the Kiva 2D ground model as its resistance
    source with its real concrete/carpet layers, and carries the concrete
    slab's own capacitance."""
    model = read_back()
    slabs = [b for b in model["boundaries"] if b["kind"] == "Slab"]
    assert slabs, "the fixture has a slab"
    for slab in slabs:
        assert slab["r_source"] == "Kiva 2D slab"
        assert slab["lut"] is None
        assert slab["layers"] != []
        assert slab["c_j_k"] > 0.0, "the concrete slab carries its own capacitance"


def test_resolved_model_lut_is_none_for_explicit_material_layers(tmp_path: Path) -> None:
    """A boundary whose resistance comes from explicit HPXML material layers
    takes the material path, not the LUT, and carries no LUT provenance."""
    hpxml = tmp_path / "explicit_material_layer.xml"
    explicit_layer = (
        '<Layer><Thickness units="m">0.09</Thickness>'
        '<Conductivity units="W/m-K">0.05</Conductivity>'
        '<Density units="kg/m3">500.0</Density>'
        '<SpecificHeat units="J/kg-K">900.0</SpecificHeat></Layer>'
    )
    hpxml.write_text(
        Path(HPXML)
        .read_text()
        .replace(
            "<AssemblyEffectiveRValue>4.0</AssemblyEffectiveRValue>",
            explicit_layer,
            1,
        )
    )
    dwelling = Dwelling.from_hpxml(
        str(hpxml),
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60
        ),
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
    )
    wall = next(
        b for b in dwelling.resolved_model()["boundaries"] if b["id"] == "Wall2"
    )
    assert wall["r_source"] == "material layers"
    assert wall["lut"] is None


def test_resolved_model_lut_marks_an_appended_overlay_row(tmp_path: Path) -> None:
    """An appended same-key construction row wins and reads back as an overlay."""
    defaults = _defaults_with_added_lut_rows(
        tmp_path, "Interior Wall,Standard,,,,overlay,3.0\n"
    )

    model = _build_dwelling(HPXML, str(defaults)).resolved_model()

    lut = next(b for b in model["boundaries"] if b["id"] == "interior_wall")["lut"]
    assert lut["selection"] == "overlay_last_row"
    assert lut["row"]["boundary_type"] == "Standard"
    assert lut["row"]["assembly_r_value_m2_k_w"] == 3.0


def test_resolved_model_lut_marks_ambiguity_without_an_r_hint(tmp_path: Path) -> None:
    """Several matching constructions without an R hint read back as ambiguous."""
    hpxml = tmp_path / "wall_without_assembly_r.xml"
    hpxml.write_text(_wall1_with_assembly_r(""))
    dwelling = _build_dwelling(str(hpxml), str(HARES_DEFAULTS))

    lut = next(
        b for b in dwelling.resolved_model()["boundaries"] if b["id"] == "Wall1"
    )["lut"]
    assert lut["selection"] == "ambiguous_last_row"
    assert lut["row"]["boundary_name"] == "Exterior Wall"


def test_resolved_model_lut_marks_a_physically_different_nearest_r_tie(
    tmp_path: Path,
) -> None:
    """An equidistant but physically different custom row reads back as an R tie."""
    original_type = "WoodStud, wood siding, R-19"
    tied_type = "WoodStud, wood siding, R-19 copy"
    boundary_rows = (
        f'Exterior Wall,"{tied_type}",wood siding,WoodStud,R-19,'
        "ambiguous copy,2.8031841881\n"
    )
    original_prefix = f'Exterior Wall,"{original_type}"'
    tied_prefix = f'Exterior Wall,"{tied_type}"'
    material_path = HARES_DEFAULTS / "envelope/Envelope Materials.csv"
    copied_layers = [
        line.replace(original_prefix, tied_prefix, 1)
        for line in material_path.read_text().splitlines()
        if line.startswith(original_prefix)
    ]
    assert copied_layers, "the original construction has a material block to copy"
    # The extra layer makes the tied construction physically different. The
    # original row remains first and wins the relaxed tie.
    material_rows = "\n".join(copied_layers + copied_layers[:1]) + "\n"
    defaults = _defaults_with_added_lut_rows(tmp_path, boundary_rows, material_rows)

    model = _build_dwelling(HPXML, str(defaults)).resolved_model()

    lut = next(b for b in model["boundaries"] if b["id"] == "Wall1")["lut"]
    assert lut["selection"] == "ambiguous_r_tie", lut
    assert lut["row"]["boundary_type"] == original_type


def test_resolved_model_lut_marks_the_high_r_minimal_fallback(tmp_path: Path) -> None:
    """A declared R at the minimal-R threshold reads back with that selection."""
    hpxml = tmp_path / "wall_at_minimal_r_threshold.xml"
    hpxml.write_text(
        _wall1_with_assembly_r("<AssemblyEffectiveRValue>100.0</AssemblyEffectiveRValue>")
    )

    dwelling = _build_dwelling(str(hpxml), str(HARES_DEFAULTS))

    lut = next(
        b for b in dwelling.resolved_model()["boundaries"] if b["id"] == "Wall1"
    )["lut"]
    assert lut["selection"] == "high_r_minimal_fallback"


# The appended construction the end-to-end overlay journey runs on: the same
# (Boundary Name, Boundary Type) key the fixture's attic wall resolves to, with
# a material stack distinct from the shipped row it replaces. The attic wall's
# filter scope is a single shipped row, so the same-key dedup hands the appended
# row the selection, and the wall assembles the overlay's layer proportions.
_OVERLAY_BOUNDARY_NAME = "Attic Wall"
_OVERLAY_BOUNDARY_TYPE = "WoodStud, wood siding, Est. R-3.1"
_OVERLAY_ASSEMBLY_R = 2.0
_OVERLAY_LAYERS = (0.25, 0.55)


def _strict_clean_base_xml(tmp_path: Path) -> str:
    """The base fixture, which assembles under ``strict_envelope_lut=True``
    now that its ground-coupled foundation wall bypasses the construction
    table."""
    hpxml = tmp_path / "strict_clean.xml"
    hpxml.write_text(Path(HPXML).read_text())
    return str(hpxml)


def _defaults_with_overlaid_construction(
    tmp_path: Path,
    boundary_name: str,
    boundary_type: str,
    boundary_row: str,
    material_rows: str,
) -> tuple[Path, int]:
    """A real defaults directory with one construction overlaid.

    The appended boundary row reuses the shipped ``(Boundary Name, Boundary
    Type)`` key, so the same-key dedup hands it the selection. The materials
    block for that key is rewritten rather than appended to, because material
    rows sharing a key stack into one layer list. Returns the directory and
    the appended row's 1-based CSV line.
    """
    defaults = tmp_path / "defaults"
    shutil.copytree(HARES_DEFAULTS, defaults)
    types_path = defaults / "envelope/Envelope Boundary Types.csv"
    materials_path = defaults / "envelope/Envelope Materials.csv"

    types_lines = types_path.read_text().splitlines()
    materials_lines = materials_path.read_text().splitlines()
    key_prefix = _csv_row_prefix(boundary_name, boundary_type)
    kept = [line for line in materials_lines if not line.startswith(key_prefix)]
    assert len(kept) < len(materials_lines), (
        "the overlaid construction has a materials block to replace"
    )

    with types_path.open("a") as table:
        table.write(boundary_row)
    materials_path.write_text("\n".join(kept + material_rows.splitlines()) + "\n")
    return defaults, len(types_lines) + 1


def test_overlay_construction_drives_the_strict_end_to_end_journey(
    tmp_path: Path,
) -> None:
    """A custom same-key overlay row drives the full assembled journey under
    ``strict_envelope_lut=True``: ``DwellingBlueprint.from_hpxml`` ->
    ``validate()`` -> ``build()`` -> ``resolved_model()`` -> ``step()`` all
    report the overlay as the selected row at its exact appended CSV line,
    the assembled wall's layers are the overlay's material stack, and the
    built dwelling steps cleanly."""
    material_rows = "\n".join(
        f'{_OVERLAY_BOUNDARY_NAME},"{_OVERLAY_BOUNDARY_TYPE}",wood siding,WoodStud,R-19,'
        f"{name},0.05,0.2,100.0,,{r},6.0,overlay,"
        for name, r in zip(
            ("OVERLAY CONCRETE", "OVERLAY INSULATION"),
            _OVERLAY_LAYERS,
            strict=True,
        )
    )
    defaults, overlay_csv_line = _defaults_with_overlaid_construction(
        tmp_path,
        _OVERLAY_BOUNDARY_NAME,
        _OVERLAY_BOUNDARY_TYPE,
        f'{_OVERLAY_BOUNDARY_NAME},"{_OVERLAY_BOUNDARY_TYPE}",wood siding,WoodStud,R-19,'
        f"overlay,{_OVERLAY_ASSEMBLY_R}\n",
        material_rows + "\n",
    )
    blueprint = DwellingBlueprint.from_hpxml(
        _strict_clean_base_xml(tmp_path),
        SCHEDULE,
        WEATHER,
        defaults=str(defaults),
        bldg_id=1,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=300,
            time_res=60,
            strict_envelope_lut=True,
        ),
    )

    validated = blueprint.validate()
    assert validated["warnings"] == [], (
        "the fixture assembles warning-free in strict mode"
    )
    validated_wall = next(
        b for b in validated["boundaries"] if b["id"] == "Wall2"
    )
    assert validated_wall["lut"] == {
        "row": {
            "csv_line": overlay_csv_line,
            "boundary_name": _OVERLAY_BOUNDARY_NAME,
            "boundary_type": _OVERLAY_BOUNDARY_TYPE,
            "assembly_r_value_m2_k_w": _OVERLAY_ASSEMBLY_R,
        },
        "selection": "overlay_last_row",
        "filter_outcomes": [
            {
                "column": "construction_type",
                "status": "matched",
                "value": "WoodStud",
            },
            {"column": "finish_type", "status": "matched", "value": "wood siding"},
        ],
    }

    dwelling = blueprint.build()
    model = dwelling.resolved_model()
    wall = next(b for b in model["boundaries"] if b["id"] == "Wall2")
    assert wall["lut"] == validated_wall["lut"], (
        "both surfaces report the same overlay provenance"
    )
    resolved_layers = [layer["r_m2k_w"] for layer in wall["layers"]]
    assert len(resolved_layers) == len(_OVERLAY_LAYERS), (
        "the assembled wall's layers are the overlay's material stack"
    )
    ratio = resolved_layers[0] / _OVERLAY_LAYERS[0]
    assert all(
        abs(resolved / expected - ratio) < 1e-9
        for resolved, expected in zip(resolved_layers, _OVERLAY_LAYERS, strict=True)
    ), "the overlay's layer proportions drive the assembled wall"
    assert wall["r_effective_m2k_w"] == pytest.approx(
        sum(resolved_layers) + wall["films_m2k_w"]
    )

    dwelling.initialize()
    result = dwelling.step()
    assert "timestamp" in result, "the overlaid dwelling steps cleanly"


def test_construction_warning_parity_across_validate_read_back_and_drain():
    """On base.xml under the default policy the Kiva foundation wall raises
    no construction-table warning, and the empty warning list surfaces
    identically from ``validate()``, ``resolved_model()``, and
    ``take_warnings()``."""
    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60
        ),
    )
    validated = blueprint.validate()
    misses = [
        w for w in validated["warnings"] if "envelope_lut.unmatched_filter" in w
    ]
    assert misses == [], f"the Kiva foundation wall raises no LUT miss, got {misses!r}"

    dwelling = blueprint.build()
    assert dwelling.resolved_model()["warnings"] == validated["warnings"]
    assert dwelling.take_warnings() == validated["warnings"]
    assert dwelling.take_warnings() == [], "the warnings drain exactly once"


def test_lut_warning_parity_across_validate_read_back_and_drain():
    """A real unmatched LUT filter warns identically from validation and the
    built model, then drains once from the dwelling."""
    home = ROOT / "tests/fixtures/resstock/2025.1/bldg0176227"
    blueprint = DwellingBlueprint.from_hpxml(
        str(home / "home.xml"),
        str(home / "in.schedules.csv"),
        str(ROOT / "tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv"),
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            start_time="2018-01-01T00:00:00", duration=300, time_res=60
        ),
    )
    validated = blueprint.validate()
    misses = [
        w for w in validated["warnings"] if "envelope_lut.unmatched_filter" in w
    ]
    assert len(misses) == 1, f"exactly the roof filter miss, got {misses!r}"
    assert "'Roof1'" in misses[0]
    assert "'Flat'" in misses[0]

    dwelling = blueprint.build()
    assert dwelling.resolved_model()["warnings"] == validated["warnings"]
    assert dwelling.take_warnings() == validated["warnings"]
    assert dwelling.take_warnings() == [], "the LUT warning drains exactly once"


def test_strict_envelope_lut_accepts_the_iso_foundation_wall_and_rejects_a_lut_miss():
    """``strict_envelope_lut=True`` accepts base.xml now that its ground-coupled
    foundation wall bypasses the construction table, while a LUT-backed
    boundary with an unmatched filter still fails closed naming the boundary
    and the filter value."""
    make_dwelling(
        duration_s=300,
        time_res_s=60,
        sim_config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=300,
            time_res=60,
            strict_envelope_lut=True,
        ),
    )

    home = ROOT / "tests/fixtures/resstock/2025.1/bldg0176227"
    with pytest.raises(HaresConfigError, match=r"Roof1") as exc:
        Dwelling.from_hpxml(
            str(home / "home.xml"),
            str(home / "in.schedules.csv"),
            str(ROOT / "tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv"),
            config=SimulationConfig(
                start_time="2018-01-01T00:00:00",
                duration=300,
                time_res=60,
                strict_envelope_lut=True,
            ),
            defaults=str(HARES_DEFAULTS),
            bldg_id=1,
        )
    assert "Flat" in str(exc.value)
    assert "available values" in str(exc.value)


# ---------------------------------------------------------------------------
# Resolved natural ventilation
# ---------------------------------------------------------------------------


def _build_fixture(hpxml: Path | str, schedule: Path | str, weather: Path | str) -> Dwelling:
    """Build a dwelling from a fixture's own HPXML, schedule and weather."""
    return Dwelling.from_hpxml(
        str(hpxml),
        str(schedule),
        str(weather),
        config=SimulationConfig(
            start_time="2023-01-01T00:00:00", duration=3600, time_res=3600
        ),
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
    )


def test_resolved_model_exposes_natural_ventilation_openings():
    """A single-storey dwelling's read-back carries the resolved AFN
    configuration and one aperture per operable window: the default 4 ft
    height, the neutral side-ratio fallback, the exact OpenStudio-HPXML
    ``area * 0.67 * 0.5`` openable area and the centred sill."""
    nv = read_back()["natural_ventilation"]
    assert nv is not None, "the base dwelling declares operable windows"
    assert set(nv) == {
        "mode",
        "terrain",
        "open_fraction",
        "close_on_hvac",
        "t_base_c",
        "min_outdoor_temp_c",
        "max_outdoor_temp_c",
        "max_outdoor_humidity_ratio",
        "max_ach",
        "schedule_kind",
        "openings",
    }
    assert nv["mode"] == "automatic_comfort"
    assert nv["close_on_hvac"] is True
    assert nv["min_outdoor_temp_c"] is None
    assert nv["max_outdoor_temp_c"] is None
    assert nv["schedule_kind"] is None
    assert nv["terrain"] == "suburban"
    assert nv["open_fraction"] == pytest.approx(0.20)
    assert nv["t_base_c"] == pytest.approx(22.778)
    assert nv["max_outdoor_humidity_ratio"] == pytest.approx(0.0115)
    assert nv["max_ach"] == pytest.approx(20.0)
    assert len(nv["openings"]) == 4

    by_azimuth = {opening["azimuth_deg"]: opening for opening in nv["openings"]}
    assert set(by_azimuth) == {0.0, 90.0, 180.0, 270.0}
    for opening in nv["openings"]:
        assert set(opening) == {
            "azimuth_deg",
            "openable_area_m2",
            "height_m",
            "height_source",
            "z_bot_m",
            "side_ratio",
            "side_ratio_source",
            "discharge_coefficient",
        }
        assert isinstance(opening["azimuth_deg"], float)
        assert isinstance(opening["openable_area_m2"], float)
        assert opening["height_m"] == pytest.approx(1.2192)
        assert opening["height_source"] == "default"
        assert opening["side_ratio"] == pytest.approx(1.0)
        assert opening["side_ratio_source"] == "fallback"
        assert opening["discharge_coefficient"] == pytest.approx(0.6)
        # The base fixture's 8 ft storey on a 1 ft foundation top centres
        # every equal-height aperture at 0.3048 + (2.4384 - 1.2192) / 2.
        assert opening["z_bot_m"] == pytest.approx(0.9144, abs=1e-6)

    assert by_azimuth[0.0]["openable_area_m2"] == pytest.approx(
        108.0 * 0.09290304 * 0.67 * 0.5
    )
    assert by_azimuth[90.0]["openable_area_m2"] == pytest.approx(
        72.0 * 0.09290304 * 0.67 * 0.5
    )


def test_resolved_model_natural_ventilation_gross_wall_geometry():
    """The Python mirror carries the exact gross-wall side ratios and keeps
    declared 4 ft overhang heights distinct from the numerically equal default."""
    fixture = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
    dwelling = _build_fixture(
        fixture / "building.xml",
        fixture / "schedule.csv",
        WEATHER,
    )

    nv = dwelling.resolved_model()["natural_ventilation"]
    assert nv is not None
    assert len(nv["openings"]) == 6
    expected_ratios = {0.0: 4.0 / 3.0, 90.0: 0.75, 180.0: 4.0 / 3.0, 270.0: 0.75}
    for opening in nv["openings"]:
        assert opening["height_m"] == pytest.approx(1.2192)
        assert opening["height_source"] == "overhang"
        assert opening["side_ratio_source"] == "gross_wall_area"
        assert opening["side_ratio"] == pytest.approx(
            expected_ratios[opening["azimuth_deg"]]
        )


@pytest.mark.parametrize("site_type", ["rural", "urban"])
def test_resolved_model_natural_ventilation_terrain_label(
    tmp_path: Path, site_type: str
) -> None:
    """Every non-default HPXML site type reaches its matching Python label."""
    original = Path(HPXML).read_text()
    assert original.count("<SiteType>suburban</SiteType>") == 1
    hpxml = tmp_path / f"{site_type}.xml"
    hpxml.write_text(
        original.replace(
            "<SiteType>suburban</SiteType>", f"<SiteType>{site_type}</SiteType>", 1
        )
    )

    dwelling = _build_dwelling(str(hpxml), str(HARES_DEFAULTS))

    nv = dwelling.resolved_model()["natural_ventilation"]
    assert nv is not None
    assert nv["terrain"] == site_type


def test_resolved_model_natural_ventilation_multi_storey_bands():
    """A two-storey dwelling's read-back reports each window's
    overhang-derived height and gross-wall side ratio, split across two storey
    bands whose lower sill is centred in the first storey."""
    resstock = ROOT / "tests/fixtures/resstock/2025.1"
    building = resstock / "bldg0000022"
    dwelling = _build_fixture(
        building / "home.xml",
        building / "in.schedules.csv",
        resstock / "weather/G1500030_2018.csv",
    )
    nv = dwelling.resolved_model()["natural_ventilation"]
    assert nv is not None
    assert len(nv["openings"]) == 20, "10 windows split across 2 storeys"

    heights_ft = set()
    for opening in nv["openings"]:
        assert opening["height_source"] == "overhang"
        assert opening["side_ratio_source"] == "gross_wall_area"
        heights_ft.add(round(opening["height_m"] / 0.3048, 3))
    assert {3.5, 3.1, 3.3} <= heights_ft

    bands: dict[tuple[float, float, float, float], list[float]] = defaultdict(list)
    for opening in nv["openings"]:
        key = (
            opening["azimuth_deg"],
            opening["height_m"],
            opening["side_ratio"],
            opening["openable_area_m2"],
        )
        bands[key].append(opening["z_bot_m"])
    assert bands
    for (_, height_m, _, _), sills in bands.items():
        assert len(sills) % 2 == 0, "each window contributes one band per storey"
        lower = min(sills)
        upper = max(sills)
        lower_count = sum(abs(sill - lower) < 1e-9 for sill in sills)
        upper_count = sum(abs(sill - upper) < 1e-9 for sill in sills)
        assert lower_count == upper_count
        assert lower_count + upper_count == len(sills)
        ceiling_m = (upper - lower) - 0.1524
        assert lower == pytest.approx((ceiling_m - height_m) / 2.0, abs=1e-9)


def test_resolved_model_natural_ventilation_is_none_without_operable_windows(
    tmp_path: Path,
) -> None:
    """A dwelling whose windows declare no operable fraction reports ``None``
    for its resolved natural ventilation rather than an empty configuration."""
    hpxml = tmp_path / "closed_windows.xml"
    hpxml.write_text(
        Path(HPXML)
        .read_text()
        .replace(
            "<FractionOperable>0.67</FractionOperable>",
            "<FractionOperable>0.0</FractionOperable>",
        )
    )
    dwelling = _build_dwelling(str(hpxml), str(HARES_DEFAULTS))
    assert dwelling.resolved_model()["natural_ventilation"] is None


def _build_with_override(config: NaturalVentilationConfig) -> Dwelling:
    return Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60
        ),
        defaults=str(HARES_DEFAULTS),
        natural_ventilation=config,
    )


def test_resolved_model_natural_ventilation_reports_the_scheduled_policy():
    """A scheduled override's read-back carries the mode, the stateless
    schedule's provenance and the declared cutoffs, with the comfort-gate
    fields off."""
    dwelling = _build_with_override(
        NaturalVentilationConfig(
            mode="scheduled",
            schedule={"kind": "daily_profile", "weekday": [0.5] * 24, "weekend": [0.5] * 24},
            min_outdoor_temp_c=10.0,
            max_outdoor_temp_c=30.0,
        )
    )
    nv = dwelling.resolved_model()["natural_ventilation"]
    assert nv is not None
    assert nv["mode"] == "scheduled"
    assert nv["schedule_kind"] == "daily profile"
    assert nv["min_outdoor_temp_c"] == pytest.approx(10.0)
    assert nv["max_outdoor_temp_c"] == pytest.approx(30.0)
    assert nv["t_base_c"] is None
    assert nv["max_outdoor_humidity_ratio"] is None
    assert nv["openings"]


def test_resolved_model_natural_ventilation_reports_forced_open():
    dwelling = _build_with_override(
        NaturalVentilationConfig(mode="forced_open", open_fraction=1.0, close_on_hvac=False)
    )
    nv = dwelling.resolved_model()["natural_ventilation"]
    assert nv is not None
    assert nv["mode"] == "forced_open"
    assert nv["open_fraction"] == pytest.approx(1.0)
    assert nv["close_on_hvac"] is False
    assert nv["schedule_kind"] is None


def test_resolved_model_no_vent_without_operable_windows_is_not_none(tmp_path: Path):
    """An explicit ``no_vent`` override reports a distinct entry with no
    apertures, rather than the ``None`` a dwelling with no operable windows
    and no override reports."""
    hpxml = tmp_path / "closed_windows.xml"
    hpxml.write_text(
        Path(HPXML)
        .read_text()
        .replace(
            "<FractionOperable>0.67</FractionOperable>",
            "<FractionOperable>0.0</FractionOperable>",
        )
    )
    dwelling = Dwelling.from_hpxml(
        str(hpxml),
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60
        ),
        defaults=str(HARES_DEFAULTS),
        natural_ventilation=NaturalVentilationConfig(mode="no_vent"),
    )
    nv = dwelling.resolved_model()["natural_ventilation"]
    assert nv is not None
    assert nv["mode"] == "no_vent"
    assert nv["openings"] == []


def test_resolved_model_natural_ventilation_explicit_humidity_null_clears_the_gate():
    dwelling = _build_with_override(
        NaturalVentilationConfig(mode="automatic_comfort", max_outdoor_humidity_ratio=None)
    )
    nv = dwelling.resolved_model()["natural_ventilation"]
    assert nv is not None
    assert nv["mode"] == "automatic_comfort"
    assert nv["t_base_c"] == pytest.approx(22.778)
    assert nv["max_outdoor_humidity_ratio"] is None


# ---------------------------------------------------------------------------
# Zone conditioned / unconditioned metadata
# ---------------------------------------------------------------------------

OCHRE_SAMPLES = ROOT / "tests/fixtures/hpxml/ochre_samples"


def _build_from(hpxml: str) -> Dwelling:
    """A dwelling built from the given HPXML over the shared schedule,
    weather and defaults, with the tests' short config."""
    return Dwelling.from_hpxml(
        hpxml,
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60
        ),
        defaults=str(HARES_DEFAULTS),
    )


def _blueprint_from(hpxml: str) -> DwellingBlueprint:
    """A blueprint over the shared inputs and the tests' short config."""
    return DwellingBlueprint.from_hpxml(
        hpxml,
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60
        ),
        defaults=str(HARES_DEFAULTS),
    )


def _zone_signature(model: dict) -> list[tuple[int, str, str, bool]]:
    """The zone id, canonical name, zone-type label and conditioned flag of
    every resolved zone, in the read-back's order."""
    return [
        (zone["id"], zone["name"], zone["zone_type"], zone["is_conditioned"])
        for zone in model["zones"]
    ]


def _assert_telemetry_matches_model(model: dict, zone: TelemetryZoneDict) -> None:
    """Telemetry carries the resolved zone identity in the same order."""
    assert set(zone) == set(get_type_hints(TelemetryZoneDict))
    assert zone["names"] == [z["name"] for z in model["zones"]]
    assert zone["ids"] == [z["id"] for z in model["zones"]]
    assert zone["zone_types"] == [z["zone_type"] for z in model["zones"]]
    assert zone["is_conditioned"] == [z["is_conditioned"] for z in model["zones"]]
    assert len(zone["temperature_c"]) == len(model["zones"])


def _assert_zone_read_backs(
    hpxml: str, expected: list[tuple[int, str, str, bool]]
) -> Dwelling:
    """Every public read-back reports the expected zone identity and flags."""
    blueprint = _blueprint_from(hpxml)
    validated = blueprint.validate()
    dwelling = blueprint.build()
    model = dwelling.resolved_model()

    assert _zone_signature(model) == expected
    assert model["zones"] == validated["zones"]
    env_zones = dwelling.latest_env()["zones"]
    assert [(z["id"], z["zone_type"], z["is_conditioned"]) for z in env_zones] == [
        (zone_id, zone_type, is_conditioned)
        for zone_id, _, zone_type, is_conditioned in expected
    ]
    _assert_telemetry_matches_model(model, dwelling.telemetry().zone())
    return dwelling


def _modified_fixture(tmp_path: Path, name: str, *replacements: tuple[str, str]) -> str:
    """The named ochre fixture with each exact-text replacement applied,
    written to a temp file. Every replacement must match, so a fixture edit
    fails the test instead of silently changing nothing."""
    xml = (OCHRE_SAMPLES / name).read_text()
    for old, new in replacements:
        assert old in xml, f"{name} does not contain {old!r}"
        xml = xml.replace(old, new)
    path = tmp_path / "modified.xml"
    path.write_text(xml)
    return str(path)


def test_single_zone_dwelling_reports_one_conditioned_zone():
    dwelling = _assert_zone_read_backs(
        str(OCHRE_SAMPLES / "base-bldgtype-multifamily.xml"),
        [(1, "Indoor", "Conditioned", True)],
    )
    zones = dwelling.resolved_model()["zones"]
    assert zones[0]["volume_m3"] > 0.0
    assert zones[0]["floor_area_m2"] is not None and zones[0]["floor_area_m2"] > 0.0


def test_resolved_zones_match_the_declared_typed_dict():
    dwelling = _build_from(str(OCHRE_SAMPLES / "base-foundation-basement-garage.xml"))
    expected_keys = set(get_type_hints(ResolvedZoneDict))
    for zone in dwelling.resolved_model()["zones"]:
        assert set(zone) == expected_keys
        assert isinstance(zone["id"], int)
        assert isinstance(zone["name"], str)
        assert isinstance(zone["zone_type"], str)
        assert isinstance(zone["is_conditioned"], bool)
        assert isinstance(zone["volume_m3"], float)
        assert zone["floor_area_m2"] is None or isinstance(zone["floor_area_m2"], float)


def test_multi_zone_metadata_matches_across_every_read_back():
    """A conditioned basement merges while the attic and garage stay separate."""
    dwelling = _assert_zone_read_backs(
        str(OCHRE_SAMPLES / "base-foundation-basement-garage.xml"),
        [
            (1, "Indoor", "Conditioned", True),
            (2, "Zone2", "Attic", False),
            (3, "Zone3", "Garage", False),
        ],
    )

    dwelling.initialize()
    dwelling.step()
    _assert_telemetry_matches_model(dwelling.resolved_model(), dwelling.telemetry().zone())


def test_a_conditioned_garage_reports_no_garage_zone(tmp_path: Path):
    hpxml = _modified_fixture(
        tmp_path,
        "base-foundation-basement-garage.xml",
        (
            "<InteriorAdjacentTo>garage</InteriorAdjacentTo>",
            "<InteriorAdjacentTo>garage - conditioned</InteriorAdjacentTo>",
        ),
        (
            "<ExteriorAdjacentTo>garage</ExteriorAdjacentTo>",
            "<ExteriorAdjacentTo>garage - conditioned</ExteriorAdjacentTo>",
        ),
    )
    _assert_zone_read_backs(
        hpxml,
        [
            (1, "Indoor", "Conditioned", True),
            (2, "Zone2", "Attic", False),
        ],
    )


def test_a_conditioned_attic_reports_no_attic_zone(tmp_path: Path):
    hpxml = _modified_fixture(
        tmp_path,
        "base.xml",
        (
            "<Attic>\n                <Vented>false</Vented>\n              </Attic>",
            "<Attic><Conditioned>true</Conditioned></Attic>",
        ),
        ("attic - unvented", "conditioned space"),
    )
    _assert_zone_read_backs(hpxml, [(1, "Indoor", "Conditioned", True)])


def test_an_unconditioned_foundation_reports_an_unconditioned_zone(tmp_path: Path):
    hpxml = _modified_fixture(
        tmp_path,
        "base.xml",
        (
            "<Basement>\n"
            "                <Conditioned>true</Conditioned>\n"
            "              </Basement>",
            "<Crawlspace><Vented>true</Vented></Crawlspace>",
        ),
        ("basement - conditioned", "crawlspace - vented"),
    )
    _assert_zone_read_backs(
        hpxml,
        [
            (1, "Indoor", "Conditioned", True),
            (2, "Zone2", "Attic", False),
            (3, "Zone3", "Foundation", False),
        ],
    )


def _resstock_dwelling(config: SimulationConfig) -> Dwelling:
    return Dwelling.from_hpxml(
        str(ROOT / "tests/fixtures/resstock/2025.1/bldg0176227/home.xml"),
        str(ROOT / "tests/fixtures/resstock/2025.1/bldg0176227/in.schedules.csv"),
        str(ROOT / "tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv"),
        config=config,
        bldg_id=176227,
    )


def test_resolved_electrical_service_reads_the_resstock_hpxml_panel():
    """The HPXML <ElectricPanel> ampacity reaches the read-back as the
    uniform seven-key table, with ``busbar_rating_a`` left unset because
    HPXML declares no busbar rating."""
    dwelling = _resstock_dwelling(
        SimulationConfig(start_time="2019-01-01T00:00:00", duration=300, time_res=60)
    )
    service = dwelling.resolved_model()["electrical_service"]
    assert set(service) == set(get_type_hints(ResolvedElectricalServiceDict))
    assert service == {
        "phase": "split_phase",
        "line_to_neutral_v": 120.0,
        "line_to_line_v": 240.0,
        "standard": "nec",
        "busbar_rule": "nec120_percent_opposite_ends",
        "main_breaker_a": 200,
        "busbar_rating_a": None,
    }


def test_validate_and_resolved_model_share_the_uniform_electrical_service_shape():
    """A preset-matching service is still emitted as the full seven-key
    table, never collapsed to a bare preset string, and both read-backs
    agree entry for entry."""
    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=300, time_res=60
        ),
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
    )
    validated = blueprint.validate()["electrical_service"]
    built = blueprint.build().resolved_model()["electrical_service"]
    expected_keys = set(get_type_hints(ResolvedElectricalServiceDict))
    assert set(validated) == expected_keys
    assert validated == built
    assert validated["phase"] == "split_phase"
    assert validated["line_to_neutral_v"] == 120.0
    assert validated["line_to_line_v"] == 240.0
    assert validated["standard"] == "nec"
    assert validated["busbar_rule"] == "nec120_percent_opposite_ends"
    assert validated["main_breaker_a"] is None
    assert validated["busbar_rating_a"] is None


def test_resolved_electrical_service_updates_live_after_mutations():
    dwelling = _resstock_dwelling(
        SimulationConfig(start_time="2019-01-01T00:00:00", duration=300, time_res=60)
    )
    dwelling.upgrade_panel(300, busbar_rating_a=325)
    upgraded = dwelling.resolved_model()["electrical_service"]
    assert upgraded["main_breaker_a"] == 300
    assert upgraded["busbar_rating_a"] == 325
    assert upgraded["phase"] == "split_phase"

    dwelling.set_electrical_service("iec_three_phase_400v")
    replaced = dwelling.resolved_model()["electrical_service"]
    assert replaced == {
        "phase": "three_phase_wye",
        "line_to_neutral_v": 230.0,
        "line_to_line_v": 400.0,
        "standard": "iec",
        "busbar_rule": "service_rated",
        "main_breaker_a": None,
        "busbar_rating_a": None,
    }
    assert set(replaced) == set(get_type_hints(ResolvedElectricalServiceDict))


# ---------------------------------------------------------------------------
# Resolved DER metadata
# ---------------------------------------------------------------------------


def test_resolved_model_exposes_live_der_metadata():
    """Every equipment entry carries the live DER read-back: the apparent
    rating and the resolved grid-code profile, both ``None`` for equipment
    that models no DER."""
    from hares import PV, Battery

    dwelling = make_dwelling(duration_s=300, time_res_s=60)
    dwelling.add_pv(
        PV(
            "TestPV",
            capacity_w=5000,
            tilt=30.0,
            azimuth=180.0,
            inverter_capacity_va=5550,
            der_1547={
                "category": "III",
                "volt_var": {"open_loop_response_time_s": 2.0},
                "volt_watt": {"open_loop_response_time_s": 3.0},
            },
        )
    )
    dwelling.add_battery(
        Battery(
            "TestBattery",
            capacity_j=36_000_000,
            max_charge_w=5000,
            max_discharge_w=5000,
            inverter_capacity_va=7000,
            der_1547={"category": "III", "volt_var": {}},
        )
    )

    model = dwelling.resolved_model()
    entries = names(model)
    equipment_keys = set(get_type_hints(ResolvedEquipmentDict))
    der_keys = set(get_type_hints(ResolvedDer1547Dict))
    volt_var_keys = set(get_type_hints(VoltVarCurveDict))
    volt_watt_keys = set(get_type_hints(VoltWattCurveDict))
    parameter_keys = set(get_type_hints(ResolvedParameterDict))
    for entry in model["equipment"]:
        assert set(entry) == equipment_keys, entry["name"]
        for parameter in entry["parameters"]:
            assert set(parameter) == parameter_keys, entry["name"]

    pv = entries["TestPV"]
    assert pv["inverter_capacity_va"] == 5550.0
    pv_der = pv["der_1547"]
    assert pv_der is not None
    assert set(pv_der) == der_keys
    assert pv_der["grid_code"] == "ieee_1547_cat_iii"
    assert pv_der["technology"] == "non_synchronous"
    assert pv_der["inverter_priority"] == "Var"
    assert pv_der["volt_var"] is not None
    assert set(pv_der["volt_var"]) == volt_var_keys
    assert pv_der["volt_var"]["v4_pu"] == pytest.approx(1.08)
    assert pv_der["volt_var"]["q4_pu"] == pytest.approx(-0.44)
    assert pv_der["volt_var"]["open_loop_response_time_s"] == 2.0
    assert pv_der["volt_var"]["q_at_night"] is False
    assert pv_der["volt_watt"] is not None
    assert set(pv_der["volt_watt"]) == volt_watt_keys
    assert pv_der["volt_watt"]["p2_pu"] == pytest.approx(0.0)
    assert pv_der["volt_watt"]["open_loop_response_time_s"] == 3.0

    battery = entries["TestBattery"]
    assert battery["inverter_capacity_va"] == 7000.0
    battery_der = battery["der_1547"]
    assert battery_der is not None
    assert battery_der["technology"] == "energy_storage"
    assert battery_der["inverter_priority"] == "Var"
    assert battery_der["volt_var"]["q_at_night"] is True
    assert battery_der["volt_watt"] is None

    furnace = entries["Gas Furnace"]
    assert furnace["inverter_capacity_va"] is None
    assert furnace["der_1547"] is None


def test_resolved_model_tracks_runtime_inverter_priority():
    """The live DER read-back follows a priority pin applied by control
    dispatch, not just the profile priority captured at assembly."""
    from hares import Battery, ControlSignal, InverterPriority

    dwelling = make_dwelling(duration_s=300, time_res_s=60)
    dwelling.add_battery(
        Battery(
            "TestBattery",
            capacity_j=36_000_000,
            max_charge_w=5000,
            max_discharge_w=5000,
            inverter_capacity_va=7000,
            bms_mode="Manual",
            der_1547={
                "category": "III",
                "volt_var": {},
                "priority": "Watt",
            },
        )
    )
    initial = names(dwelling.resolved_model())["TestBattery"]["der_1547"]
    assert initial is not None
    assert initial["inverter_priority"] == "Watt"

    dwelling.apply_control(
        "TestBattery",
        ControlSignal.inverter_priority_mode(InverterPriority.Var),
    )
    dwelling.step()

    pinned = names(dwelling.resolved_model())["TestBattery"]["der_1547"]
    assert pinned is not None
    assert pinned["inverter_priority"] == "Var"


# ---------------------------------------------------------------------------
# Resolved HVAC controller metadata
# ---------------------------------------------------------------------------


def test_resolved_model_reports_the_live_hvac_controller_shape():
    """Every HVAC unit entry carries a ``hvac_controller`` dict with exactly
    the strict ``ResolvedHvacControllerDict`` keys, and non-HVAC entries
    carry ``None``."""
    model = read_back()
    entries = names(model)
    controller_keys = set(get_type_hints(ResolvedHvacControllerDict))
    for name, entry in entries.items():
        controller = entry["hvac_controller"]
        if name in ("Gas Furnace", "Air Conditioner"):
            assert controller is not None, name
            assert set(controller) == controller_keys, name
            assert controller["smart_thermostat"] is None, name
            assert controller["line_voltage_controller"] is None, name
            assert isinstance(controller["deadband_precision_c"], float), name
            assert controller["deadband_precision_c"] == pytest.approx(1.0), name
            assert controller["remote_dr_addressable"] is None, name
        else:
            assert controller is None, name


def test_connected_device_controller_metadata_reaches_resolved_model_and_lookup():
    """HPXML ``<ConnectedDevice>`` metadata reaches the resolved model, the
    built dwelling's live accessor, and no non-HVAC equipment."""
    dwelling = Dwelling.from_hpxml(
        str(Path(HPXML).with_name("base-hvac-connected-device.xml")),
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
    entries = names(dwelling.resolved_model())
    hvac_names = {"Gas Furnace", "Air Conditioner"}
    for name, entry in entries.items():
        controller = entry["hvac_controller"]
        if name in hvac_names:
            assert controller == expected, name
            assert dwelling.hvac_controller(name) == expected, name
        else:
            assert controller is None, name
            assert dwelling.hvac_controller(name) is None, name


def test_hvac_controller_readback_is_shared_across_every_readback_surface():
    """``Dwelling.hvac_controller()``, ``Dwelling.resolved_model()`` and
    ``DwellingBlueprint.validate()`` emit the identical controller dict."""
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
    validated = blueprint.validate()
    dwelling = blueprint.build()
    dwelling_model = dwelling.resolved_model()
    validated_entries = {entry["name"]: entry for entry in validated["equipment"]}
    dwelling_entries = {entry["name"]: entry for entry in dwelling_model["equipment"]}
    assert set(validated_entries) == set(dwelling_entries)
    for name, entry in validated_entries.items():
        assert entry["hvac_controller"] == dwelling_entries[name]["hvac_controller"], name
        assert entry["hvac_controller"] == dwelling.hvac_controller(name), name
