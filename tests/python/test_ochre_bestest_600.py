"""Integration test: OCHRE BESTEST Case 600 runner script.

Runs the completed OCHRE BESTEST runner and verifies that:
  1. The script produces a time-series CSV with the expected columns.
  2. Zone temperature stays within the thermostat setpoints (20-27 C).
  3. Annual heating and cooling loads match their recorded reference values
     and the documented band comparison status: on the conformant input
     identity OCHRE's reference heating load is above the ASHRAE 140-2023
     Annex B8 Case 600 band ceiling while its reference cooling load is
     inside the band. OCHRE is a reference comparator, not an acceptance
     oracle for the bands; see docs/ochre-bestest-600-comparison-diagnosis.md.

Requires the OCHRE dependency group::

    uv sync --group ochre
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest
from ochre_records import check_record

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = ROOT / "scripts"

# Ensure the scripts directory is importable
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

# The runner's measured annual heating and cooling loads on the conformant
# 600.toml input identity (mass_multiplier = 1.0, raised floor, underfloor
# 0/0 insulation, non-leap 2023 year). OCHRE's reference heating load is
# above the ASHRAE 140-2023 Annex B8 Case 600 band ceiling [3993, 4504] kWh
# by 36.27 kWh, while its reference cooling load is inside [5432, 6162] kWh.
# The record checks keep both reference measurements from drifting silently;
# they are OCHRE comparison records, not HARES conformance evidence.
BESTEST_600_MEASURED_HEATING_KWH = 4540.268903721844
BESTEST_600_MEASURED_COOLING_KWH = 5614.803577254101


@pytest.fixture(scope="module")
def bestest_600_run(tmp_path_factory: pytest.TempPathFactory) -> tuple[dict, Path]:
    """The runner's metrics and output directory, shared within each worker.

    The comparison is a multi-second OCHRE simulation with deterministic
    output, so tests scheduled on one worker share that worker's run.
    """
    from ochre_bestest_600 import run_bestest_600

    output_dir = tmp_path_factory.mktemp("ochre_bestest_600")
    return run_bestest_600(output_dir=output_dir), output_dir


@pytest.mark.slow
@pytest.mark.ochre
def test_ochre_bestest_600_produces_valid_results(
    bestest_600_run: tuple[dict, Path],
) -> None:
    """Run the OCHRE BESTEST 600 runner and validate output."""
    metrics, output_dir = bestest_600_run

    # 1. CSV file was produced
    csv_path = output_dir / "ochre_bestest_600_results.csv"
    assert csv_path.exists(), "Results CSV was not produced"

    # 2. Annual loads are positive and finite
    heating = metrics["annual_heating_load_kwh"]
    cooling = metrics["annual_cooling_load_kwh"]
    assert heating > 0, f"Heating load must be positive, got {heating}"
    assert cooling > 0, f"Cooling load must be positive, got {cooling}"
    assert heating < 100000, f"Heating load implausibly high: {heating}"
    assert cooling < 100000, f"Cooling load implausibly high: {cooling}"

    # 3. Zone temperature stayed within thermostat bounds
    peak = metrics["peak_zone_temp_c"]
    mn = metrics["min_zone_temp_c"]
    assert mn >= 19.9, f"Zone temp dropped below heating setpoint: {mn}"
    assert peak <= 27.1, f"Zone temp exceeded cooling setpoint: {peak}"

    # 4. The dedicated reference-outcome test below pins the measured loads
    # and asserts their documented band comparison status.

    # 5. The time-series CSV carries the expected columns and complete year.
    import pandas as pd

    df = pd.read_csv(csv_path, index_col="Time", parse_dates=True)
    expected_cols = {
        "Temperature - Indoor (C)",
        "Heating Load (W)",
        "Cooling Load (W)",
        "Outdoor Temperature (C)",
    }
    assert expected_cols.issubset(set(df.columns)), (
        f"CSV missing columns. Expected {expected_cols}, got {set(df.columns)}"
    )
    assert len(df) == 8736, f"Expected 8736 timesteps, got {len(df)}"
    for col in expected_cols:
        assert not df[col].isna().any(), f"NaN values in column {col}"


@pytest.mark.slow
@pytest.mark.ochre
def test_ochre_bestest_600_reference_loads_match_recorded_outcome(
    bestest_600_run: tuple[dict, Path],
) -> None:
    """The runner matches its recorded reference loads and band comparison.

    OCHRE is a reference comparator, not an acceptance oracle: its known
    simplifications (internal gains at 0% radiant, one-hour weather
    alignment, convection-only films, solar transposition, fixed 24 h
    warmup) leave the conformant reference heating load above the Annex B8
    ceiling while cooling stays inside its band. Both measurements are held
    to their records and that documented comparison outcome is asserted
    directly, without claiming HARES conformance depends on OCHRE.
    """
    from ochre_bestest_600 import ASHRAE_140_BANDS

    metrics, _ = bestest_600_run
    heating = metrics["annual_heating_load_kwh"]
    cooling = metrics["annual_cooling_load_kwh"]
    check_record(
        "OCHRE BESTEST 600 annual heating load (kWh)",
        heating,
        BESTEST_600_MEASURED_HEATING_KWH,
    )
    check_record(
        "OCHRE BESTEST 600 annual cooling load (kWh)",
        cooling,
        BESTEST_600_MEASURED_COOLING_KWH,
    )

    _, h_max = ASHRAE_140_BANDS["annual_heating_load_kwh"]
    c_min, c_max = ASHRAE_140_BANDS["annual_cooling_load_kwh"]
    assert heating > h_max, (
        f"OCHRE reference heating {heating:.2f} kWh is expected above the "
        f"ASHRAE 140 band ceiling {h_max} kWh; its known model simplifications "
        "move the load and HARES conformance does not depend on OCHRE"
    )
    assert c_min <= cooling <= c_max, (
        f"OCHRE reference cooling {cooling:.2f} kWh is expected inside "
        f"ASHRAE 140 band [{c_min}, {c_max}] kWh"
    )
    assert not metrics["heating_in_band"]
    assert metrics["cooling_in_band"]


# ---------------------------------------------------------------------------
# Preflight witnesses: the comparison's declared inputs, pinned so the runner
# and any factor study over it cannot silently change calendar, duration,
# weather identity, raised-floor optics, or gains representation. These are
# contracts of the current construction; the measured attribution lives in
# docs/ochre-bestest-600-comparison-diagnosis.md.
# ---------------------------------------------------------------------------


def _load_script():
    scripts_dir = ROOT / "scripts"
    if str(scripts_dir) not in sys.path:
        sys.path.insert(0, str(scripts_dir))
    import ochre_bestest_600

    return ochre_bestest_600


def _load_fixture() -> dict:
    import tomllib

    fixture_path = ROOT / "tests" / "fixtures" / "bestest" / "600.toml"
    with open(fixture_path, "rb") as fh:
        return tomllib.load(fh)


@pytest.mark.ochre
def test_bands_stay_the_annex_b8_byte_pinned_values() -> None:
    """The reference bands are the standard's published values, untouched."""
    from ochre_bestest_600 import ASHRAE_140_BANDS

    assert ASHRAE_140_BANDS == {
        "annual_heating_load_kwh": (3993.0, 4504.0),
        "annual_cooling_load_kwh": (5432.0, 6162.0),
    }, (
        "the Annex B8 Case 600 bands moved: every moved value needs its named discrepancy"
    )


@pytest.mark.ochre
def test_input_identity_against_the_fixture_toml() -> None:
    """The script's OCHRE construction matches 600.toml item by item."""
    import csv as csv_mod
    import io as io_mod

    script = _load_script()
    fixture = _load_fixture()

    # Gains, setpoints, deadband, infiltration, timestep, duration, volume.
    assert fixture["internal_gains_w"] == script.INTERNAL_GAINS_W
    assert fixture["internal_gains_sensible_fraction"] == 1.0
    assert fixture["internal_gains_radiant_fraction"] == 0.6
    assert fixture["setpoints"]["heating_c"] == script.HEATING_SETPOINT_C
    assert fixture["setpoints"]["cooling_c"] == script.COOLING_SETPOINT_C
    assert fixture["simulation"]["setpoint_deadband_c"] == script.DEADBAND_C
    assert fixture["hvac"]["deadband_c"] == script.DEADBAND_C
    assert fixture["infiltration"]["ach"] == script.INFILTRATION_ACH
    assert fixture["simulation"]["time_res"] == script.TIMESTEP_S
    assert fixture["simulation"]["duration"] == 8760 * script.TIMESTEP_S
    assert fixture["simulation"]["start_time"].startswith(f"{script.SIM_YEAR}-01-01")
    # The script's volume is the case geometry's product 8 x 6 x 2.7; the
    # fixture rounds the same quantity to 129.6.
    assert script.ZONE_VOLUME_M3 == pytest.approx(
        fixture["geometry"]["zone_volume_m3"], rel=1e-9
    )
    assert fixture["geometry"]["mass_multiplier"] == script.THERMAL_MASS_MULTIPLIER

    # Surface optics: the stored absorptance and emittance pair is the
    # interior face optics (the raised floor keeps interior absorptance 0.6
    # and the case emittance); the raised floor carries a separate exterior
    # face with zero underside solar absorptance and the same emittance.
    for boundary in fixture["boundaries"]:
        assert "solar_absorptance" in boundary, (
            f"boundary {boundary['id']} omits solar_absorptance; every"
            " BESTEST boundary declares the standard's optics pair"
        )
        assert boundary["solar_absorptance"] == script.SOLAR_ABSORPTANCE
        assert boundary["emittance"] == script.EMITTANCE
    floor = next(b for b in fixture["boundaries"] if b["id"] == "floor")
    assert floor["exterior_zone"] == "Outdoor"
    assert floor["exterior_solar_absorptance"] == 0.0
    assert floor["exterior_emittance"] == script.EMITTANCE
    ochre_floor = script._build_boundaries()["Floor"]
    assert ochre_floor["Exterior Zone"] == "Outdoor"
    assert ochre_floor["Exterior Solar Absorptivity (-)"] == 0.0
    assert ochre_floor["Interior Solar Absorptivity (-)"] == script.SOLAR_ABSORPTANCE
    assert ochre_floor["Exterior Emissivity (-)"] == script.EMITTANCE
    assert ochre_floor["Interior Emissivity (-)"] == script.EMITTANCE

    # Boundary areas and orientations: four walls, the roof, the floor. The
    # fixture declares each wall's gross area; the attached south windows
    # deduct 12.0 m2 from the 21.6 m2 gross wall, leaving the 9.6 m2 net opaque
    # south wall the OCHRE construction carries.
    walls = {b["id"]: b for b in fixture["boundaries"] if b["boundary_type"] == "Wall"}
    expected_walls = {
        "south-wall": 21.6,
        "north-wall": 21.6,
        "east-wall": 16.2,
        "west-wall": 16.2,
    }
    assert {k: v["area_m2"] for k, v in walls.items()} == expected_walls
    south_windows_area = sum(
        window["area_m2"]
        for window in fixture["windows"]
        if window.get("attached_to_wall_id") == "south-wall"
    )
    assert walls["south-wall"]["area_m2"] - south_windows_area == pytest.approx(
        script.WALL_AREAS_M2[0]
    )
    assert [walls[k]["azimuth_deg"] for k in expected_walls] == [
        float(a) for a in script.WALL_AZIMUTHS_DEG
    ]
    roof = next(b for b in fixture["boundaries"] if b["boundary_type"] == "Roof")
    floor = next(b for b in fixture["boundaries"] if b["boundary_type"] == "Floor")
    assert (
        roof["area_m2"] == script.ROOF_AREA_M2
        and roof["tilt_deg"] == script.ROOF_TILT_DEG
    )
    assert (
        floor["area_m2"] == script.FLOOR_AREA_M2
        and floor["tilt_deg"] == script.FLOOR_TILT_DEG
    )

    # Windows: two 6 m2 south windows at U 3.0 and SHGC 0.769.
    assert len(fixture["windows"]) == len(script.WINDOW_AREAS_M2)
    for window in fixture["windows"]:
        assert window["area_m2"] in script.WINDOW_AREAS_M2
        assert window["azimuth_deg"] == 180.0
        assert window["u_factor_w_m2_k"] == script.WINDOW_U_FACTOR
        assert window["shgc"] == script.WINDOW_SHGC

    # Material layers: the CSV's resistances are the TOML layers' thickness
    # over conductivity, and the CSV's capacitances are the volumetric
    # heat capacity, boundary by boundary.
    csv_rows = list(csv_mod.DictReader(io_mod.StringIO(script._MATERIALS_CSV)))
    csv_by_boundary = {
        "Exterior Wall": walls["south-wall"],
        "Roof": roof,
        "Floor": floor,
    }
    for boundary_name, toml_boundary in csv_by_boundary.items():
        rows = [r for r in csv_rows if r["Boundary Name"] == boundary_name]
        layers = toml_boundary["material_layers"]
        assert len(rows) == len(layers), boundary_name
        for row, layer in zip(rows, layers, strict=True):
            assert float(row["Thickness (m)"]) == layer["thickness_m"]
            assert float(row["Conductivity (W/m-K)"]) == layer["conductivity_w_m_k"]
            assert float(row["Density (kg/m^3)"]) == layer["density_kg_m3"]
            assert float(row["Specific Heat (J/kg-K)"]) == layer["specific_heat_j_kg_k"]

    # The boundary types' assembly R values are the layers' R sums.
    type_rows = list(csv_mod.DictReader(io_mod.StringIO(script._BOUNDARY_TYPES_CSV)))
    r_by_name = {r["Boundary Name"]: float(r["Assembly R Value"]) for r in type_rows}
    for boundary_name, toml_boundary in csv_by_boundary.items():
        r_sum = sum(
            layer["thickness_m"] / layer["conductivity_w_m_k"]
            for layer in toml_boundary["material_layers"]
        )
        assert r_by_name[boundary_name] == pytest.approx(r_sum, abs=1e-3), boundary_name


@pytest.mark.ochre
def test_envelope_zone_uses_fixture_thermal_mass_multiplier(tmp_path: Path) -> None:
    """The assembled zone capacitance carries 600.toml mass_multiplier."""
    from ochre.Models.Envelope import cp_air, rho_air

    script = _load_script()
    fixture = _load_fixture()
    schedule, loc_for_envelope, sim_start, duration, time_res = (
        script._build_schedule_for_year()
    )
    envelope = script._build_envelope(
        schedule, loc_for_envelope, sim_start, duration, time_res, tmp_path
    )

    expected = (
        script.ZONE_VOLUME_M3
        * rho_air
        * cp_air
        * fixture["geometry"]["mass_multiplier"]
    )
    assert envelope.indoor_zone.capacitance == pytest.approx(expected, rel=1e-12), (
        "the assembled zone does not use the fixture's mass_multiplier "
        "(OCHRE's Envelope defaults Thermal Mass Multiplier to 7 when the "
        "key is omitted)"
    )


@pytest.mark.ochre
def test_weather_file_is_byte_identical_to_the_fixture_weather() -> None:
    """The script's EPW and the fixture's epw_path are the same file."""
    import hashlib

    script = _load_script()
    fixture = _load_fixture()

    fixture_epw = (
        ROOT / "tests" / "fixtures" / "bestest" / fixture["weather"]["epw_path"]
    ).resolve()
    assert fixture_epw.is_file(), f"fixture weather missing: {fixture_epw}"

    def digest(path: Path) -> str:
        return hashlib.md5(path.read_bytes()).hexdigest()

    assert digest(Path(script.EPW_PATH)) == digest(fixture_epw), (
        "the runner's weather file differs from the fixture's"
    )


@pytest.mark.ochre
def test_ochre_annual_weather_index_cannot_represent_a_leap_year() -> None:
    """OCHRE raises on a leap start; the conformant fixture now starts in 2023."""
    import datetime as dt

    from ochre.utils.schedule import import_weather

    script = _load_script()

    with pytest.raises(Exception, match="Cannot parse data for a leap year"):
        import_weather(weather_file=script.EPW_PATH, start_time=dt.datetime(2024, 1, 1))


@pytest.mark.ochre
def test_schedule_alignment_is_ochre_one_hour_lag() -> None:
    """The schedule's step n carries EPW row n-1: row 0 doubled, row 8759 dropped.

    OCHRE's set_annual_index stamps the hour-ending rows at :30 and
    resample_and_reindex bins them to the next hour; the engine and the
    EPW convention read row n at step n. The lag is the runner's declared
    weather_alignment limitation.
    """
    import pandas as pd

    script = _load_script()
    schedule, _, _, _, _ = script._build_schedule_for_year()

    raw = pd.read_csv(script.EPW_PATH, skiprows=8, header=None, nrows=8760)
    epw_db = raw.iloc[:, 6].astype(float).to_numpy()
    sched_db = schedule["Ambient Dry Bulb (C)"].to_numpy()

    assert len(sched_db) == 8760
    assert sched_db[0] == epw_db[0], "step 0 must be the EPW's first row"
    assert sched_db[1] == epw_db[0], "EPW row 0 must double at step 1"
    assert (sched_db[1:] == epw_db[:-1]).all(), (
        "steps 1..8759 must carry EPW rows 0..8758 (the one-hour lag)"
    )
    assert sched_db[-1] == epw_db[-2], (
        "the reported year ends at the EPW's second-to-last row: the "
        "final row never enters the schedule"
    )


@pytest.mark.ochre
def test_raised_floor_zero_wind_film_reaches_the_envelope(tmp_path: Path) -> None:
    """The assembled floor uses OCHRE's zero-wind natural-convection film."""
    script = _load_script()
    schedule, loc_for_envelope, sim_start, duration, time_res = (
        script._build_schedule_for_year()
    )
    envelope = script._build_envelope(
        schedule, loc_for_envelope, sim_start, duration, time_res, tmp_path
    )

    floor = next(boundary for boundary in envelope.boundaries if boundary.name == "Floor")
    expected = script.env_utils.calculate_film_resistances(
        "Floor",
        {
            "Exterior Zone Label": "EXT",
            "Interior Zone Label": "LIV",
            **script._build_boundaries()["Floor"],
        },
        {**loc_for_envelope, "Average Wind Speed (m/s)": 0.0},
    )["Exterior Film Resistance (m^2-K/W)"]
    wind_driven = script.env_utils.calculate_film_resistances(
        "Floor",
        {
            "Exterior Zone Label": "EXT",
            "Interior Zone Label": "LIV",
            **script._build_boundaries()["Floor"],
        },
        loc_for_envelope,
    )["Exterior Film Resistance (m^2-K/W)"]
    assert wind_driven != expected
    assert floor.ext_surface.res_film == pytest.approx(expected, rel=1e-12)


@pytest.mark.ochre
def test_internal_gains_enter_at_the_air_node_with_no_radiant_surface_term(
    tmp_path: Path,
) -> None:
    """OCHRE's gains path is the 0%-radiant representation the metadata declares.

    The schedule's Internal Gains (W) lands in zone.internal_sens_gain and
    no surface carries an internal-gain term: the case's 60/40 split has
    no input to travel on.
    """
    script = _load_script()
    schedule, loc_for_envelope, sim_start, duration, time_res = (
        script._build_schedule_for_year()
    )
    envelope = script._build_envelope(
        schedule, loc_for_envelope, sim_start, duration, time_res, tmp_path
    )

    envelope.update_inputs(schedule.iloc[0].to_dict())
    zone = envelope.indoor_zone
    assert zone.internal_sens_gain == script.INTERNAL_GAINS_W, (
        "the schedule's internal gains must reach the zone air node"
    )
    for surface in zone.surfaces:
        assert surface.internal_gain == 0, (
            "a surface carried an internal-gain term: OCHRE gained a "
            "radiant path and the 0%-radiant framing must be re-examined"
        )


@pytest.mark.ochre
def test_comparison_limitations_declare_the_mismatches() -> None:
    """The comparison's limitation metadata declares the diagnosed set."""
    from ochre_bestest_600 import COMPARISON_LIMITATIONS

    assert set(COMPARISON_LIMITATIONS) == {
        "internal_gains_radiant_fraction",
        "weather_alignment",
        "warmup_treatment",
        "raised_floor_representation",
        "verdict",
    }
    assert "0% radiant" in COMPARISON_LIMITATIONS["internal_gains_radiant_fraction"]
    verdict = COMPARISON_LIMITATIONS["verdict"]
    assert "not an acceptance oracle" in verdict
    assert "mass_multiplier = 1.0" in verdict
    assert "4540.27" in verdict and "above [3993, 4504]" in verdict
    assert "5614.80" in verdict and "inside [5432, 6162]" in verdict
