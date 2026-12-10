"""The resolved-parameter read-back's Python surface: the parameters the
physics actually uses, readable from the built dwelling as a dict of SI
floats and strings, before any step runs."""

import shutil
from pathlib import Path

import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER, make_dwelling

from hares import Dwelling, DwellingBlueprint, SimulationConfig
from hares._hares import HaresConfigError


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
    infiltration = model["infiltration"]
    for key in ("ach50", "ela_m2", "constant_ach"):
        assert infiltration[key] is None or isinstance(infiltration[key], float)
    site = model["site"]
    for key in ("latitude_deg", "longitude_deg", "elevation_m", "utc_offset_h"):
        assert isinstance(site[key], float)


def test_resolved_model_boundaries_layers_sum_to_the_effective_resistance():
    model = read_back()
    checked = 0
    for boundary in model["boundaries"]:
        if boundary["kind"] in ("slab", "window", "skylight"):
            continue
        layers = sum(layer["r_m2k_w"] for layer in boundary["layers"])
        # The read-back reports the effective resistance uniformly as the
        # layer series plus the films: an outside-facing boundary's full
        # layer stack, a same-zone fin's EnergyPlus adiabatic zero-flux
        # cut's kept-layer series (the cut layer scaled by its kept
        # fraction), with no dropped half-resistor.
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


def test_resolved_model_lut_records_a_relaxed_filter_miss():
    """The fixture's Foundation Wall declares an R9 insulation the table does
    not carry: the relaxed lookup still selects a row, and its provenance
    records the unmatched filter and the selected row rather than dropping
    the miss."""
    model = read_back()
    foundation = next(b for b in model["boundaries"] if b["id"] == "FoundationWall1")
    lut = foundation["lut"]
    assert lut is not None, "the relaxed miss still selects a row"
    assert any(
        outcome["column"] == "insulation_details"
        and outcome["status"] == "no_match"
        and outcome["value"] == "R9"
        for outcome in lut["filter_outcomes"]
    ), f"the R9 miss is recorded, got {lut['filter_outcomes']!r}"
    assert lut["row"]["boundary_type"] == "FB, R5", (
        "the selected row is the legacy relaxed fallback"
    )


def test_resolved_model_lut_is_none_for_non_lut_boundaries():
    """Boundaries that take no LUT row carry ``"lut": None``: fenestration
    and the F-factor slab. At least one opaque boundary carries provenance,
    so the ``None`` assertions are not vacuous."""
    model = read_back()
    windows = [b for b in model["boundaries"] if b["kind"] == "window"]
    slabs = [b for b in model["boundaries"] if b["kind"] == "slab"]
    assert windows, "the fixture has windows"
    assert slabs, "the fixture has a slab"
    assert all(b["lut"] is None for b in windows + slabs)
    assert any(b["lut"] is not None for b in model["boundaries"])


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


def test_strict_envelope_lut_rejects_the_base_fixture():
    """``strict_envelope_lut=True`` fails the fixture's assembly naming the
    Foundation Wall whose declared R9 insulation matches no row, instead of
    relaxing to the fallback the default mode selects."""
    with pytest.raises(HaresConfigError, match=r"FoundationWall1.*R9") as exc:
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
    assert "FoundationWall1" in str(exc.value)
